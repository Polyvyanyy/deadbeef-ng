//! Editor for the app's named, revisioned library queries.
use super::{stock, Panel};
use crate::{
    files::{
        ask, FileReply, FileRequest, LibraryCustomEdit, LibraryCustomPreset, LibraryCustomTree,
        LibraryPresetKey, LibraryPresetNode, LibraryStockCatalog, LibraryStockEdit,
        LibraryStockPreset, LibraryViewPreset,
    },
    preferences::{heading, note, preference_size, row},
};
use gtk::{glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    rc::{Rc, Weak},
};

pub(super) const PAGE: usize = 256;
const MAX_PRESETS: usize = 32;
const MAX_LEVELS: usize = 8;
const NAME_BYTES: usize = 256;
const LEVEL_BYTES: usize = 4096;
const STOCK: [&str; 4] = ["Folders", "Artists", "Genres", "Albums"];

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= NAME_BYTES
        && name == name.trim()
        && !name.chars().any(char::is_control)
        && !STOCK.iter().any(|stock| stock.eq_ignore_ascii_case(name))
}

pub(super) fn valid_levels(levels: &[String]) -> bool {
    !levels.is_empty()
        && levels.len() <= MAX_LEVELS
        && levels.iter().all(|expr| {
            !expr.trim().is_empty()
                && expr.len() <= LEVEL_BYTES
                && !expr.contains('\0')
                && !expr.to_ascii_lowercase().contains("%folder_tree%")
        })
}

pub(super) fn valid_inventory(items: &[LibraryCustomPreset]) -> bool {
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    items.len() <= MAX_PRESETS
        && items.iter().all(|preset| {
            preset.id != 0
                && preset.generation != 0
                && ids.insert(preset.id)
                && valid_name(&preset.name)
                && names.insert(preset.name.to_ascii_lowercase())
                && match preset.tree {
                    LibraryCustomTree::TitleFormat => valid_levels(&preset.expressions),
                    LibraryCustomTree::FolderTree => {
                        stock::valid_folder_levels(&preset.expressions)
                    }
                }
        })
}

pub(super) fn child_of(
    generation: u64,
    levels: usize,
    parent: Option<&LibraryPresetKey>,
    node: &LibraryPresetNode,
) -> bool {
    let Some(groups) = levels.checked_sub(1).filter(|&groups| groups < MAX_LEVELS) else {
        return false;
    };
    let base = match parent {
        None => &[][..],
        Some(LibraryPresetKey::Custom {
            generation: current,
            parts,
            track: None,
        }) if *current == generation && !parts.is_empty() && parts.len() <= groups => parts,
        _ => return false,
    };
    let LibraryPresetKey::Custom {
        generation: current,
        parts,
        track,
    } = &node.key
    else {
        return false;
    };
    if *current != generation
        || node.track_count == 0
        || !parts.starts_with(base)
        || parts.iter().flatten().any(|label| {
            label.len() > 1024
                || label.chars().any(char::is_control)
                || label.bytes().any(|byte| byte.is_ascii_uppercase())
        })
    {
        return false;
    }
    if base.len() < groups {
        track.is_none() && node.expandable && parts.len() == base.len() + 1
    } else {
        track.is_some() && !node.expandable && parts.len() == groups && node.track_count == 1
    }
}

enum Preferred {
    Current,
    View(LibraryViewPreset),
    Name(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ManagedPreset {
    Stock(LibraryStockPreset),
    Custom(LibraryCustomPreset),
}

impl ManagedPreset {
    fn view(&self) -> LibraryViewPreset {
        match self {
            Self::Stock(row) => row.view,
            Self::Custom(row) => LibraryViewPreset::Custom(row.id),
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Stock(row) if row.visible => format!("{} (built-in)", row.name),
            Self::Stock(row) => format!("{} (hidden built-in)", row.name),
            Self::Custom(row) => row.name.clone(),
        }
    }

    fn can_use(&self) -> bool {
        match self {
            Self::Stock(row) => stock::can_browse(row),
            Self::Custom(_) => true,
        }
    }
}

struct Manager {
    panel: Weak<Panel>,
    window: crate::overlay_dialog::WeakSheet,
    picker: gtk::DropDown,
    layout: gtk::Label,
    status: gtk::Label,
    add: gtk::Button,
    edit: gtk::Button,
    copy: gtk::Button,
    remove: gtk::Button,
    reset: gtk::Button,
    reset_stock: gtk::Button,
    restore_stock: gtk::Button,
    up: gtk::Button,
    down: gtk::Button,
    reload: gtk::Button,
    use_preset: gtk::Button,
    entries: RefCell<Vec<ManagedPreset>>,
    custom_loaded: Cell<bool>,
    busy: Cell<bool>,
}

impl Manager {
    fn selected(&self) -> Option<ManagedPreset> {
        self.entries
            .borrow()
            .get(self.picker.selected() as usize)
            .cloned()
    }

    fn catalog(&self) -> Option<LibraryStockCatalog> {
        self.panel.upgrade()?.stock_catalog.borrow().clone()
    }

    fn rebuild(&self, preferred: Preferred) {
        let Some(panel) = self.panel.upgrade() else {
            return;
        };
        let mut entries: Vec<_> = panel
            .stock_catalog
            .borrow()
            .as_ref()
            .map(|catalog| {
                catalog
                    .rows
                    .iter()
                    .cloned()
                    .map(ManagedPreset::Stock)
                    .collect()
            })
            .unwrap_or_default();
        entries.extend(
            panel
                .inventory
                .borrow()
                .iter()
                .cloned()
                .map(ManagedPreset::Custom),
        );
        let index = match preferred {
            Preferred::Current => self
                .selected()
                .and_then(|row| entries.iter().position(|entry| row.view() == entry.view())),
            Preferred::View(view) => entries.iter().position(|row| row.view() == view),
            Preferred::Name(name) => entries
                .iter()
                .position(|row| matches!(row, ManagedPreset::Custom(value) if value.name == name)),
        };
        let labels = gtk::StringList::new(&[]);
        for entry in &entries {
            labels.append(&entry.label());
        }
        self.entries.replace(entries);
        self.picker.set_model(Some(&labels));
        self.picker.set_selected(index.unwrap_or(0) as u32);
        self.sync();
    }

    fn sync(&self) {
        let idle = !self.busy.get();
        let item = self.selected();
        let stock_catalog = self.catalog();
        let stock_position = match (&item, &stock_catalog) {
            (Some(ManagedPreset::Stock(row)), Some(catalog)) => {
                catalog.rows.iter().position(|slot| slot.view == row.view)
            }
            _ => None,
        };
        let has_selection = idle && item.is_some();
        let custom_count = self
            .entries
            .borrow()
            .iter()
            .filter(|item| matches!(item, ManagedPreset::Custom(_)))
            .count();
        let room = self.custom_loaded.get() && custom_count < MAX_PRESETS;
        self.picker.set_sensitive(has_selection);
        self.add.set_sensitive(idle && room);
        self.edit.set_sensitive(
            has_selection
                && match &item {
                    Some(ManagedPreset::Stock(row)) => row.visible,
                    Some(ManagedPreset::Custom(_)) => true,
                    None => false,
                },
        );
        self.copy.set_sensitive(
            has_selection
                && room
                && match &item {
                    Some(ManagedPreset::Stock(row)) => row.visible,
                    Some(ManagedPreset::Custom(_)) => true,
                    None => false,
                },
        );
        self.remove.set_sensitive(
            has_selection
                && match &item {
                    Some(ManagedPreset::Stock(row)) => row.visible,
                    Some(ManagedPreset::Custom(_)) => true,
                    None => false,
                },
        );
        self.reset
            .set_sensitive(idle && self.custom_loaded.get() && custom_count > 0);
        self.reset_stock
            .set_sensitive(idle && stock_catalog.is_some());
        self.restore_stock.set_sensitive(
            idle && matches!(&item, Some(ManagedPreset::Stock(row)) if stock::has_default(row)),
        );
        self.up
            .set_sensitive(idle && stock_position.is_some_and(|position| position > 0));
        self.down.set_sensitive(
            idle && stock_position.is_some_and(|position| position + 1 < super::PRESETS.len()),
        );
        self.reload.set_sensitive(idle);
        self.use_preset
            .set_sensitive(idle && item.as_ref().is_some_and(ManagedPreset::can_use));
        self.layout.set_label(&match item {
            Some(ManagedPreset::Custom(row)) if row.tree == LibraryCustomTree::FolderTree => {
                format!("Custom folder tree: {}. Physical folders stay intact; later levels sort tracks within each directory and the final level labels them.", row.expressions.join("  →  "))
            }
            Some(ManagedPreset::Custom(row)) => format!("Levels: {}", row.expressions.join("  →  ")),
            Some(ManagedPreset::Stock(row)) if stock::folder_tree(&row) => format!(
                "Folder tree · {}. Physical folders stay intact. Remaining expressions sort tracks within each directory; the last labels them. Duplicate to keep a separate folder recipe.",
                if row.visible { "shown" } else { "hidden" },
            ),
            Some(ManagedPreset::Stock(row)) => {
                let help = if stock::has_default(&row) { "" } else {
                    " This name has no individual default. Reset Built-ins restores the shipped catalog."
                };
                format!("Levels: {}.{help}", row.expressions.join("  →  "))
            },
            None => "There are no query presets available to edit.".into(),
        });
    }

    fn request(
        self: &Rc<Self>,
        request: FileRequest,
        preferred: Preferred,
        draft: Option<&Rc<Draft>>,
    ) {
        let Some(panel) = self.panel.upgrade() else {
            return;
        };
        if self.busy.replace(true) {
            return;
        }
        let preferred = match preferred {
            Preferred::Current => self
                .selected()
                .map_or(Preferred::Current, |row| Preferred::View(row.view())),
            selected => selected,
        };
        self.sync();
        self.status.set_label("Working…");
        let draft = draft.map(Rc::downgrade);
        let service = panel.service.clone();
        let weak = Rc::downgrade(self);
        let reload_both = matches!(&request, FileRequest::LibraryCustomPresets);
        let stock_duplicate = matches!(
            &request,
            FileRequest::LibraryStockEdit {
                edit: LibraryStockEdit::Duplicate { .. },
                ..
            }
        );
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(service.clone(), request).await;
            let mut loaded_custom = false;
            let result = match reply {
                Ok(FileReply::LibraryCustomPresets(entries)) => {
                    let result = panel.install_inventory(entries).map_err(str::to_owned);
                    loaded_custom = result.is_ok();
                    result.map(|()| None)
                }
                Ok(FileReply::LibraryStockCatalog(catalog)) => panel.install_stock(catalog).await,
                Ok(_) => Err("The player did not confirm the query preset inventory.".into()),
                Err(error) => Err(error),
            };
            let result = if reload_both {
                let second = match ask(service.clone(), FileRequest::LibraryStockCatalog).await {
                    Ok(FileReply::LibraryStockCatalog(catalog)) => {
                        panel.install_stock(catalog).await
                    }
                    Ok(_) => Err("The player did not return its built-in presets.".into()),
                    Err(error) => Err(error),
                };
                // Both reads are independent; one invalid inventory must not
                // make a confirmed catalog unavailable.
                Ok(result.err().or(match second {
                    Ok(warning) => warning,
                    Err(error) => Some(format!("Could not load built-in presets: {error}")),
                }))
            } else if stock_duplicate && result.is_ok() {
                // Duplicate commits once. A failed inventory refresh is not
                // a failed write and must not invite resubmitting the copy.
                let readback = match ask(service, FileRequest::LibraryCustomPresets).await {
                    Ok(FileReply::LibraryCustomPresets(entries)) => {
                        panel.install_inventory(entries).map_err(str::to_owned)
                    }
                    Ok(_) => Err("The player did not return its custom presets.".into()),
                    Err(error) => Err(error),
                };
                loaded_custom = readback.is_ok();
                Ok(readback
                    .err()
                    .map(|error| {
                        format!("Copied the preset, but could not reload custom presets: {error}")
                    })
                    .or(result.ok().flatten()))
            } else {
                result
            };
            if let Some(manager) = weak.upgrade() {
                manager.busy.set(false);
                if loaded_custom {
                    manager.custom_loaded.set(true);
                }
                match &result {
                    Ok(warning) => {
                        manager
                            .status
                            .set_label(warning.as_deref().unwrap_or_default());
                        manager.rebuild(preferred);
                    }
                    Err(error) => {
                        manager.status.set_label(error);
                        manager.sync();
                    }
                }
            }
            if let Some(draft) = draft.and_then(|draft| draft.upgrade()) {
                draft.set_busy(false);
                match result {
                    Ok(_) => {
                        if let Some(window) = draft.window.upgrade() {
                            window.close();
                        }
                    }
                    Err(error) => draft.status.set_label(&error),
                }
            }
        });
    }

    fn stock_edit(self: &Rc<Self>, edit: LibraryStockEdit, preferred: Preferred) {
        if let Some(catalog) = self.catalog() {
            self.request(
                FileRequest::LibraryStockEdit {
                    expected_revision: catalog.revision,
                    edit,
                },
                preferred,
                None,
            );
        }
    }

    fn move_stock(self: &Rc<Self>, delta: isize) {
        let (Some(ManagedPreset::Stock(row)), Some(catalog)) = (self.selected(), self.catalog())
        else {
            return;
        };
        let Some(rows) = stock::reorder(&catalog, row.view, delta) else {
            return;
        };
        self.stock_edit(
            LibraryStockEdit::Reorder { rows },
            Preferred::View(row.view),
        );
    }

    fn show_draft(self: &Rc<Self>, mode: EditMode) {
        if !self.busy.get() {
            if let Some(owner) = self.window.upgrade().and_then(|s| s.host_window()) {
                draft(&owner, self, mode).0.present();
            }
        }
    }

    fn confirm(self: &Rc<Self>, request: FileRequest, message: &str, detail: &str) {
        let Some(owner) = self.window.upgrade().and_then(|s| s.host_window()) else {
            return;
        };
        if self.busy.get() {
            return;
        }
        let action = match &request {
            FileRequest::LibraryStockEdit {
                edit: LibraryStockEdit::RestoreDefault { .. },
                ..
            } => "Restore",
            FileRequest::LibraryStockEdit {
                edit: LibraryStockEdit::Remove { .. },
                ..
            } => "Hide",
            FileRequest::LibraryStockEdit {
                edit: LibraryStockEdit::ResetAll,
                ..
            } => "Reset",
            _ => "Remove",
        };
        let dialog = adw::AlertDialog::builder()
            .heading(message)
            .body(detail)
            .close_response("cancel")
            .default_response("cancel")
            .build();
        adw::prelude::AlertDialogExt::add_response(&dialog, "cancel", "Cancel");
        adw::prelude::AlertDialogExt::add_response(&dialog, "confirm", action);
        adw::prelude::AlertDialogExt::set_response_appearance(
            &dialog,
            "confirm",
            adw::ResponseAppearance::Destructive,
        );
        let manager = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            if adw::prelude::AlertDialogExtManual::choose_future(dialog, &owner).await == "confirm" {
                if let Some(manager) = manager.upgrade() {
                    manager.request(request, Preferred::Current, None);
                }
            }
        });
    }
}

fn toolbar(buttons: &[&gtk::Button]) -> gtk::FlowBox {
    let row = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .column_spacing(6)
        .row_spacing(6)
        .max_children_per_line(6)
        .build();
    for button in buttons {
        row.insert(*button, -1);
    }
    row
}

fn editor_window(owner: &impl IsA<gtk::Window>, title: &str) -> crate::overlay_dialog::Sheet {
    let (width, height) = preference_size(owner);
    crate::overlay_dialog::Sheet::new(
        owner.upcast_ref::<gtk::Window>().upcast_ref::<gtk::Widget>(),
        title,
        width.min(640),
        height.min(450),
        false,
    )
}

pub(super) fn manager(owner: &gtk::ApplicationWindow, panel: &Rc<Panel>) -> crate::overlay_dialog::Sheet {
    build_manager(owner, panel).0
}

fn build_manager(
    owner: &gtk::ApplicationWindow,
    panel: &Rc<Panel>,
) -> (crate::overlay_dialog::Sheet, Rc<Manager>) {
    let window = editor_window(owner, "Edit Library Query Presets");
    let body = crate::preferences::page();
    body.append(&heading("Library Query Presets"));
    body.append(&note(
        "Edit built-in or custom query presets. Removing a built-in hides it; restore its default to show it again. Saved order here affects the built-in choices in the library.",
    ));
    let picker = gtk::DropDown::from_strings(&[]);
    picker.set_widget_name("library-custom-inventory");
    let grid = gtk::Grid::builder().column_spacing(12).build();
    row(&grid, 0, "Query preset", &picker);
    body.append(&grid);
    let layout = note("");
    layout.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    body.append(&layout);
    let buttons = [
        "Add…",
        "Edit…",
        "Copy…",
        "Remove…",
        "Reset Custom Presets…",
        "Reload",
    ]
    .map(gtk::Button::with_label);
    let [add, edit, copy, remove, reset, reload] = &buttons;
    body.append(&toolbar(&[add, edit, copy, remove, reset, reload]));
    let [up, down, restore_stock, reset_stock] = [
        "Move Built-in Up",
        "Move Built-in Down",
        "Restore Selected Default…",
        "Reset Built-ins…",
    ]
    .map(gtk::Button::with_label);
    body.append(&toolbar(&[&up, &down, &restore_stock, &reset_stock]));
    let status = note("");
    status.set_selectable(true);
    body.append(&status);
    let close = gtk::Button::with_label("Close");
    let use_preset = gtk::Button::with_label("Use Selected");
    use_preset.add_css_class("suggested-action");
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    footer.set_halign(gtk::Align::End);
    footer.set_margin_end(18);
    footer.set_margin_bottom(12);
    footer.append(&close);
    footer.append(&use_preset);
    let root = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let scroll = crate::preferences::scroll_page(&body);
    scroll.set_vexpand(true);
    root.append(&scroll);
    root.append(&footer);
    window.set_child(Some(&root));

    let state = Rc::new(Manager {
        panel: Rc::downgrade(panel),
        window: window.downgrade(),
        picker: picker.clone(),
        layout,
        status,
        add: add.clone(),
        edit: edit.clone(),
        copy: copy.clone(),
        remove: remove.clone(),
        reset: reset.clone(),
        reset_stock: reset_stock.clone(),
        restore_stock: restore_stock.clone(),
        up: up.clone(),
        down: down.clone(),
        reload: reload.clone(),
        use_preset: use_preset.clone(),
        entries: RefCell::default(),
        custom_loaded: Cell::new(false),
        busy: Cell::new(false),
    });
    let weak = Rc::downgrade(&state);
    picker.connect_selected_notify(move |_| {
        if let Some(state) = weak.upgrade() {
            state.sync();
        }
    });
    let weak = Rc::downgrade(&state);
    add.connect_clicked(move |_| {
        if let Some(state) = weak.upgrade() {
            state.show_draft(EditMode::Add);
        }
    });
    for (button, copying) in [(edit, false), (copy, true)] {
        let weak = Rc::downgrade(&state);
        button.connect_clicked(move |_| {
            let Some(state) = weak.upgrade() else {
                return;
            };
            let mode = match state.selected() {
                Some(ManagedPreset::Stock(row)) => {
                    let Some(catalog) = state.catalog() else {
                        return;
                    };
                    if copying {
                        EditMode::CopyStock(row, catalog.revision)
                    } else {
                        EditMode::ReplaceStock(row, catalog.revision)
                    }
                }
                Some(ManagedPreset::Custom(row)) if copying => EditMode::Copy(row),
                Some(ManagedPreset::Custom(row)) => EditMode::Replace(row),
                None => return,
            };
            state.show_draft(mode);
        });
    }
    let weak = Rc::downgrade(&state);
    remove.connect_clicked(move |_| {
        let Some(state) = weak.upgrade() else {
            return;
        };
        match state.selected() {
            Some(ManagedPreset::Stock(row)) => {
                let Some(catalog) = state.catalog() else {
                    return;
                };
                state.confirm(
                    FileRequest::LibraryStockEdit {
                        expected_revision: catalog.revision,
                        edit: LibraryStockEdit::Remove {
                            view: row.view,
                            generation: row.generation,
                        },
                    },
                    "Hide this built-in query preset?",
                    &format!(
                        "Hide “{}” from the library choices. {}",
                        row.name,
                        if stock::has_default(&row) {
                            "Restore its default to show it again."
                        } else {
                            "This name has no individual default. Reset Built-ins restores the shipped catalog."
                        }
                    ),
                );
            }
            Some(ManagedPreset::Custom(row)) => state.confirm(
                FileRequest::LibraryCustomEdit(LibraryCustomEdit::Remove {
                    id: row.id,
                    generation: row.generation,
                }),
                "Remove this query preset?",
                &format!("Remove “{}”. Music files will not be changed.", row.name),
            ),
            None => {}
        }
    });
    let weak = Rc::downgrade(&state);
    reset.connect_clicked(move |_| {
        let Some(state) = weak.upgrade() else {
            return;
        };
        let Some(panel) = state.panel.upgrade() else {
            return;
        };
        let expected = panel
            .inventory
            .borrow()
            .iter()
            .map(|preset| (preset.id, preset.generation))
            .collect();
        state.confirm(
            FileRequest::LibraryCustomEdit(LibraryCustomEdit::Reset { expected }),
            "Remove all custom query presets?",
            "Built-in views and music files will not be changed.",
        );
    });
    let weak = Rc::downgrade(&state);
    reset_stock.connect_clicked(move |_| {
        let Some(state) = weak.upgrade() else { return; };
        if let Some(catalog) = state.catalog() {
            state.confirm(
                FileRequest::LibraryStockEdit { expected_revision: catalog.revision, edit: LibraryStockEdit::ResetAll },
                "Reset all built-in query presets?",
                "Restore original built-in names, expressions, visibility and order. Custom presets are not removed.",
            );
        }
    });
    let weak = Rc::downgrade(&state);
    restore_stock.connect_clicked(move |_| {
        let Some(state) = weak.upgrade() else {
            return;
        };
        if let (Some(ManagedPreset::Stock(row)), Some(catalog)) =
            (state.selected(), state.catalog())
        {
            state.confirm(
                FileRequest::LibraryStockEdit {
                    expected_revision: catalog.revision,
                    edit: LibraryStockEdit::RestoreDefault {
                        view: row.view,
                        generation: row.generation,
                    },
                },
                "Restore the selected built-in default?",
                "Restore the shipped recipe matching its name and show this view again.",
            );
        }
    });
    for (button, delta) in [(&up, -1), (&down, 1)] {
        let weak = Rc::downgrade(&state);
        button.connect_clicked(move |_| {
            if let Some(state) = weak.upgrade() {
                state.move_stock(delta);
            }
        });
    }
    let weak = Rc::downgrade(&state);
    reload.connect_clicked(move |_| {
        if let Some(state) = weak.upgrade() {
            state.request(FileRequest::LibraryCustomPresets, Preferred::Current, None);
        }
    });
    let weak = Rc::downgrade(&state);
    use_preset.connect_clicked(move |_| {
        let Some(state) = weak.upgrade() else {
            return;
        };
        if let (Some(panel), Some(preset)) = (state.panel.upgrade(), state.selected()) {
            let mode = preset.view();
            let current = match &preset {
                ManagedPreset::Stock(row) => panel
                    .stock_scope(mode)
                    .is_some_and(|scope| scope.generation == row.generation),
                ManagedPreset::Custom(row) => {
                    panel.custom_shape(mode) == Some((row.generation, row.expressions.len()))
                }
            };
            if !current || !preset.can_use() {
                state.status.set_label(
                    "The preset changed or is unavailable. Reload presets before using it.",
                );
                return;
            }
            panel.use_preset(mode, false);
            panel.sync_picker(false);
            panel.pending_preset.set(Some(mode));
            panel.save_preset();
            if let Some(window) = state.window.upgrade() {
                window.close();
            }
        }
    });
    let weak_window = window.downgrade();
    close.connect_clicked(move |_| {
        if let Some(window) = weak_window.upgrade() {
            window.close();
        }
    });
    let active = state.clone();
    window.connect_close_request(move || {
        if active.busy.get() {
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    state.request(FileRequest::LibraryCustomPresets, Preferred::Current, None);
    (window, state)
}

enum EditMode {
    Add,
    Replace(LibraryCustomPreset),
    Copy(LibraryCustomPreset),
    ReplaceStock(LibraryStockPreset, u64),
    CopyStock(LibraryStockPreset, u64),
}

impl EditMode {
    fn copies(&self) -> bool {
        matches!(self, Self::Copy(_) | Self::CopyStock(..))
    }
}

struct Level {
    row: gtk::Box,
    entry: gtk::Entry,
    label: gtk::Label,
    up: gtk::Button,
    down: gtk::Button,
    remove: gtk::Button,
}

struct Draft {
    window: crate::overlay_dialog::WeakSheet,
    manager: Weak<Manager>,
    body: gtk::Box,
    mode: EditMode,
    name: gtk::Entry,
    levels: Vec<Level>,
    count: Cell<usize>,
    status: gtk::Label,
    save: gtk::Button,
    add_level: gtk::Button,
    busy: Cell<bool>,
}

impl Draft {
    fn set_busy(&self, busy: bool) {
        self.busy.set(busy);
        self.body.set_sensitive(!busy);
        self.save.set_sensitive(!busy);
    }

    fn expressions(&self) -> Vec<String> {
        self.levels
            .iter()
            .take(self.count.get())
            .map(|level| level.entry.text().into())
            .collect()
    }

    fn set_levels(&self, values: &[String]) {
        let count = values.len();
        let physical = values.first().is_some_and(|level| level == "%folder_tree%");
        self.count.set(count);
        for (index, level) in self.levels.iter().enumerate() {
            level.row.set_visible(index < count);
            if let Some(value) = values.get(index) {
                let role = if physical && index == 0 {
                    "Folder tree".into()
                } else if index + 1 == count {
                    "Track label".into()
                } else if physical {
                    format!("Sort {index}")
                } else {
                    format!("Group {}", index + 1)
                };
                level.label.set_label(&role);
                level
                    .entry
                    .update_property(&[gtk::accessible::Property::Label(&role)]);
                level.entry.set_text(value);
                level.up.set_sensitive(index > 0);
                level.down.set_sensitive(index + 1 < count);
                level.remove.set_sensitive(count > 1);
            }
        }
        self.add_level.set_sensitive(count < MAX_LEVELS);
    }

    fn submit(self: &Rc<Self>) {
        if self.busy.get() {
            return;
        }
        let name = self.name.text().to_string();
        let is_stock_edit = matches!(&self.mode, EditMode::ReplaceStock(..));
        if !(if is_stock_edit {
            stock::valid_stock_name(&name)
        } else {
            valid_name(&name)
        }) {
            let problem = if is_stock_edit {
                "Choose a nonempty name up to 256 bytes, without outer spaces or control characters."
            } else {
                "Choose a nonempty name up to 256 bytes, without outer spaces or control characters. Built-in names are reserved."
            };
            self.status.set_label(problem);
            self.name.grab_focus();
            return;
        }
        let expressions = self.expressions();
        if !self.mode.copies()
            && !valid_levels(&expressions)
            && !stock::valid_folder_levels(&expressions)
        {
            self.status.set_label(if stock::has_folder_tree(&expressions) {
                "For a physical folder tree, use exactly %folder_tree% as the first level. Optional following levels sort tracks within each folder; the last labels tracks."
            } else {
                "Enter 1–8 nonempty Title Formatting levels, at most 4096 bytes each. For a physical folder tree, put exactly %folder_tree% first."
            });
            return;
        }
        let (request, preferred) = match &self.mode {
            EditMode::Add => (
                FileRequest::LibraryCustomEdit(LibraryCustomEdit::Add {
                    name: name.clone(),
                    expressions,
                }),
                Preferred::Name(name),
            ),
            EditMode::Replace(preset) => (
                FileRequest::LibraryCustomEdit(LibraryCustomEdit::Replace {
                    id: preset.id,
                    generation: preset.generation,
                    name,
                    expressions,
                }),
                Preferred::View(LibraryViewPreset::Custom(preset.id)),
            ),
            EditMode::Copy(preset) => (
                FileRequest::LibraryCustomEdit(LibraryCustomEdit::Copy {
                    id: preset.id,
                    generation: preset.generation,
                    name: name.clone(),
                }),
                Preferred::Name(name),
            ),
            EditMode::ReplaceStock(row, expected_revision) => (
                FileRequest::LibraryStockEdit {
                    expected_revision: *expected_revision,
                    edit: LibraryStockEdit::Replace {
                        view: row.view,
                        generation: row.generation,
                        name,
                        expressions,
                    },
                },
                Preferred::View(row.view),
            ),
            EditMode::CopyStock(row, expected_revision) => (
                FileRequest::LibraryStockEdit {
                    expected_revision: *expected_revision,
                    edit: LibraryStockEdit::Duplicate {
                        view: row.view,
                        generation: row.generation,
                        name: name.clone(),
                    },
                },
                Preferred::Name(name),
            ),
        };
        if let Some(manager) = self.manager.upgrade().filter(|manager| !manager.busy.get()) {
            self.set_busy(true);
            self.status.set_label("Saving…");
            manager.request(request, preferred, Some(self));
        }
    }
}

fn draft(
    owner: &gtk::Window,
    manager: &Rc<Manager>,
    mode: EditMode,
) -> (crate::overlay_dialog::Sheet, Rc<Draft>) {
    let title = match &mode {
        EditMode::Add => "Add Query Preset",
        EditMode::Replace(_) => "Edit Query Preset",
        EditMode::Copy(_) => "Copy Query Preset",
        EditMode::ReplaceStock(..) => "Edit Built-in Query Preset",
        EditMode::CopyStock(..) => "Duplicate Built-in Query Preset",
    };
    let window = editor_window(owner, title);
    let body = crate::preferences::page();
    let grid = gtk::Grid::builder().column_spacing(12).build();
    let name = gtk::Entry::new();
    name.set_widget_name("library-custom-name");
    row(&grid, 0, "Preset name", &name);
    body.append(&grid);
    let copy = mode.copies();
    let add_level = gtk::Button::with_label("Add Level");
    let mut levels = Vec::new();
    if !copy {
        body.append(&note("The last expression labels tracks. Earlier expressions normally group them. With %folder_tree% first, physical folders group the files and remaining expressions sort the tracks inside each folder."));
        for index in 0..MAX_LEVELS {
            let line = gtk::Box::new(gtk::Orientation::Horizontal, 5);
            let caption = gtk::Label::new(None);
            caption.set_width_chars(10);
            caption.set_xalign(0.0);
            let entry = gtk::Entry::builder().hexpand(true).width_chars(12).build();
            entry.set_widget_name(&format!("library-custom-level-{index}"));
            let up = gtk::Button::from_icon_name("go-up-symbolic");
            let down = gtk::Button::from_icon_name("go-down-symbolic");
            let remove = gtk::Button::from_icon_name("list-remove-symbolic");
            for (button, label) in [
                (&up, "Move this level up"),
                (&down, "Move this level down"),
                (&remove, "Remove this level"),
            ] {
                button.set_tooltip_text(Some(label));
                button.update_property(&[gtk::accessible::Property::Label(label)]);
            }
            line.append(&caption);
            line.append(&entry);
            line.append(&up);
            line.append(&down);
            line.append(&remove);
            body.append(&line);
            levels.push(Level {
                row: line,
                entry,
                label: caption,
                up,
                down,
                remove,
            });
        }
        add_level.set_halign(gtk::Align::Start);
        body.append(&add_level);
    }
    let status = note("");
    status.set_selectable(true);
    body.append(&status);
    let close = gtk::Button::with_label("Cancel");
    let save = gtk::Button::with_label("Save Preset");
    save.add_css_class("suggested-action");
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    footer.set_halign(gtk::Align::End);
    footer.set_margin_end(18);
    footer.set_margin_bottom(12);
    footer.append(&close);
    footer.append(&save);
    let root = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let scroll = crate::preferences::scroll_page(&body);
    scroll.set_vexpand(true);
    root.append(&scroll);
    root.append(&footer);
    window.set_child(Some(&root));
    let editor = Rc::new(Draft {
        window: window.downgrade(),
        manager: Rc::downgrade(manager),
        body,
        mode,
        name,
        levels,
        count: Cell::new(0),
        status,
        save: save.clone(),
        add_level: add_level.clone(),
        busy: Cell::new(false),
    });
    match &editor.mode {
        EditMode::Add => {
            editor.set_levels(&["%genre%".into(), "%title%".into()]);
        }
        EditMode::Replace(preset) => {
            editor.name.set_text(&preset.name);
            editor.set_levels(&preset.expressions);
        }
        EditMode::ReplaceStock(row, _) => {
            editor.name.set_text(&row.name);
            editor.set_levels(&row.expressions);
        }
        mode => {
            let name = match mode {
                EditMode::Copy(row) => &row.name,
                EditMode::CopyStock(row, _) => &row.name,
                _ => unreachable!("copy mode"),
            };
            let suggested = format!("Copy of {name}");
            if suggested.len() <= NAME_BYTES {
                editor.name.set_text(&suggested);
            }
        }
    }
    for (index, level) in editor.levels.iter().enumerate() {
        for (button, direction) in [(&level.up, -1), (&level.down, 1), (&level.remove, 0)] {
            let weak = Rc::downgrade(&editor);
            button.connect_clicked(move |_| {
                let Some(editor) = weak.upgrade().filter(|editor| !editor.busy.get()) else {
                    return;
                };
                let mut values = editor.expressions();
                if direction == 0 {
                    if values.len() > 1 && index < values.len() {
                        values.remove(index);
                        editor.set_levels(&values);
                    }
                } else if let Some(other) = index.checked_add_signed(direction) {
                    if index < values.len() && other < values.len() {
                        values.swap(index, other);
                        editor.set_levels(&values);
                    }
                }
            });
        }
    }
    let weak = Rc::downgrade(&editor);
    add_level.connect_clicked(move |_| {
        let Some(editor) = weak.upgrade().filter(|editor| !editor.busy.get()) else {
            return;
        };
        let mut values = editor.expressions();
        if !values.is_empty() && values.len() < MAX_LEVELS {
            values.insert(values.len() - 1, String::new());
            editor.set_levels(&values);
            editor.levels[values.len() - 2].entry.grab_focus();
        }
    });
    let weak = Rc::downgrade(&editor);
    save.connect_clicked(move |_| {
        if let Some(editor) = weak.upgrade() {
            editor.submit();
        }
    });
    let weak = window.downgrade();
    close.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    let active = editor.clone();
    window.connect_close_request(move || {
        if active.busy.get() {
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    (window, editor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::FileControl;
    use ddb_plugin_api::TrackKey;
    use std::{
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    fn preset(name: &str) -> LibraryCustomPreset {
        LibraryCustomPreset {
            id: 9,
            generation: 3,
            name: name.into(),
            expressions: vec!["%genre%".into(), "%title%".into()],
            tree: LibraryCustomTree::TitleFormat,
        }
    }

    #[test]
    fn refuses_invalid_or_ambiguous_inventory() {
        let first = preset("By genre");
        assert!(valid_inventory(std::slice::from_ref(&first)));
        let mut other = first.clone();
        assert!(!valid_inventory(&[first.clone(), other.clone()]));
        other.id = 10;
        assert!(!valid_inventory(&[first.clone(), other.clone()]));
        other.name = "Named".into();
        assert!(valid_inventory(&[first.clone(), other.clone()]));
        other.generation = 0;
        assert!(!valid_inventory(&[first, other]));
        assert!(!valid_inventory(&[preset("aRtIsTs")]));
        assert!(!valid_levels(&["%folder_tree%".into()]));
        let mut folders = preset("Library by folder");
        folders.tree = LibraryCustomTree::FolderTree;
        folders.expressions = vec![
            "%folder_tree%".into(),
            "%tracknumber%".into(),
            "%title%".into(),
        ];
        assert!(valid_inventory(std::slice::from_ref(&folders)));
        folders.tree = LibraryCustomTree::TitleFormat;
        assert!(!valid_inventory(&[folders]));
    }

    #[test]
    fn custom_children_must_match_definition_depth_prefix_and_generation() {
        let branch = |generation, part: Option<&str>| LibraryPresetNode {
            key: LibraryPresetKey::Custom {
                generation,
                parts: vec![part.map(str::to_owned)],
                track: None,
            },
            title: "Genre".into(),
            track_count: 2,
            expandable: true,
        };
        let jazz = branch(3, Some("jazz"));
        let other = branch(3, None);
        let stale = branch(2, Some("jazz"));
        let track = TrackKey {
            uri: "/synthetic/a.flac".into(),
            stream: None,
            range: Default::default(),
        };
        let leaf = |parts| LibraryPresetNode {
            key: LibraryPresetKey::Custom {
                generation: 3,
                parts,
                track: Some(track.clone()),
            },
            title: "Track".into(),
            track_count: 1,
            expandable: false,
        };
        let track_in_jazz = leaf(vec![Some("jazz".into())]);
        assert!(child_of(3, 2, None, &jazz));
        assert!(!child_of(3, 2, None, &stale));
        assert!(!child_of(3, 2, None, &track_in_jazz));
        assert!(child_of(3, 2, Some(&jazz.key), &track_in_jazz));
        assert!(!child_of(3, 2, Some(&other.key), &track_in_jazz));
        assert!(!child_of(3, 2, Some(&stale.key), &track_in_jazz));
        assert!(child_of(3, 1, None, &leaf(Vec::new())));
        assert!(!child_of(3, 1, None, &jazz));
    }

    #[test]
    fn custom_library_editor_submits_real_fields_and_keeps_state_on_stale_edit() {
        if std::env::var("DDB_TEST_LIBRARY_CUSTOM_PRESETS_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();

        #[derive(Default)]
        struct Probe {
            presets: Mutex<Vec<LibraryCustomPreset>>,
            edits: Mutex<Vec<LibraryCustomEdit>>,
            stock: Mutex<Option<LibraryStockCatalog>>,
            stock_edits: Mutex<Vec<(u64, LibraryStockEdit)>>,
        }

        fn stock_fixture() -> LibraryStockCatalog {
            LibraryStockCatalog {
                revision: 1,
                rows: super::super::PRESETS
                    .iter()
                    .map(|&(name, view)| LibraryStockPreset {
                        view,
                        generation: 1,
                        name: name.into(),
                        expressions: if view == LibraryViewPreset::Folders {
                            vec!["%folder_tree%".into(), "%title%".into()]
                        } else {
                            vec!["%album%".into(), "%title%".into()]
                        },
                        visible: true,
                        tree: crate::files::LibraryStockTree::Native(view),
                    })
                    .collect(),
            }
        }

        impl FileControl for Probe {
            fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
                match request {
                    FileRequest::LibraryCustomPresets => Ok(FileReply::LibraryCustomPresets(
                        self.presets.lock().unwrap().clone(),
                    )),
                    FileRequest::LibraryStockCatalog => Ok(FileReply::LibraryStockCatalog(
                        self.stock
                            .lock()
                            .unwrap()
                            .get_or_insert_with(stock_fixture)
                            .clone(),
                    )),
                    FileRequest::LibraryStockEdit {
                        expected_revision,
                        edit,
                    } => {
                        self.stock_edits
                            .lock()
                            .unwrap()
                            .push((expected_revision, edit.clone()));
                        if let LibraryStockEdit::Duplicate {
                            view: LibraryViewPreset::Folders,
                            generation: 1,
                            ref name,
                        } = edit
                        {
                            if expected_revision != 1 {
                                return Err("Stock catalog changed; reload.".into());
                            }
                            self.presets.lock().unwrap().push(LibraryCustomPreset {
                                id: 12,
                                generation: 1,
                                name: name.clone(),
                                expressions: vec!["%folder_tree%".into(), "%title%".into()],
                                tree: LibraryCustomTree::FolderTree,
                            });
                            return Ok(FileReply::LibraryStockCatalog(
                                self.stock.lock().unwrap().as_ref().unwrap().clone(),
                            ));
                        }
                        let LibraryStockEdit::Replace {
                            view,
                            generation,
                            name,
                            expressions,
                        } = edit
                        else {
                            return Err("Unexpected stock edit".into());
                        };
                        let mut stock = self.stock.lock().unwrap();
                        let catalog = stock.as_mut().unwrap();
                        if expected_revision != catalog.revision {
                            return Err("Stock catalog changed; reload.".into());
                        }
                        let row = catalog
                            .rows
                            .iter_mut()
                            .find(|row| row.view == view && row.generation == generation)
                            .ok_or("Stock row changed; reload.")?;
                        row.generation += 1;
                        row.name = name;
                        row.expressions = expressions;
                        row.tree = crate::files::LibraryStockTree::TitleFormat;
                        catalog.revision += 1;
                        Ok(FileReply::LibraryStockCatalog(catalog.clone()))
                    }
                    FileRequest::LibraryCustomEdit(edit) => {
                        self.edits.lock().unwrap().push(edit.clone());
                        if let LibraryCustomEdit::Add { name, expressions } = edit {
                            let mut current = self.presets.lock().unwrap();
                            current.push(LibraryCustomPreset {
                                id: 9,
                                generation: 1,
                                name,
                                tree: if stock::valid_folder_levels(&expressions) {
                                    LibraryCustomTree::FolderTree
                                } else {
                                    LibraryCustomTree::TitleFormat
                                },
                                expressions,
                            });
                            return Ok(FileReply::LibraryCustomPresets(current.clone()));
                        }
                        Err("Preset changed; reload its list.".into())
                    }
                    _ => Err("Unexpected request".into()),
                }
            }
        }

        fn wait(mut condition: impl FnMut() -> bool) {
            let glib = glib::MainContext::default();
            let deadline = Instant::now() + Duration::from_secs(6);
            while !condition() {
                for _ in 0..32 {
                    if !glib.pending() {
                        break;
                    }
                    glib.iteration(false);
                }
                assert!(Instant::now() < deadline, "preset dialog stalled");
                std::thread::sleep(Duration::from_millis(4));
            }
        }

        let probe = Arc::new(Probe::default());
        let panel = Rc::new(Panel {
            service: probe.clone(),
            albums: false,
            cover_size: Cell::new(128),
            preset: Cell::new(LibraryViewPreset::Folders),
            inventory: RefCell::default(),
            stock_catalog: RefCell::default(),
            preset_controls: None,
            preset_editor: RefCell::new(crate::overlay_dialog::WeakSheet::default()),
            saving_preset: Cell::new(false),
            pending_preset: Cell::new(None),
            restoring_preset: Cell::new(false),
            offset: Cell::new(0),
            has_more: Cell::new(false),
            generation: Cell::new(0),
            rendered_revision: Cell::new(None),
            retained_grid: Cell::new(None),
            texture_cache: RefCell::default(),
            runtime: Default::default(),
            runtime_controls: None,
            stopping_scan: Cell::new(false),
            playing_album: RefCell::default(),
            playing_cards: RefCell::default(),
            expansion: RefCell::default(),
            saved_expansion: Rc::default(),
            restoring_branches: Cell::new(false),
            content: glib::WeakRef::new(),
            notice: glib::WeakRef::new(),
            preset_notice: glib::WeakRef::new(),
            search: glib::WeakRef::new(),
        });
        let owner = gtk::ApplicationWindow::builder().build();
        owner.present();
        let (manager_window, manager) = build_manager(&owner, &panel);
        manager_window.present();
        wait(|| manager.add.is_sensitive());
        assert!(manager.edit.is_sensitive(), "a shipped preset is selected");
        assert!(
            manager.copy.is_sensitive(),
            "stock Folders can be duplicated as a structural preset"
        );
        let Some(ManagedPreset::Stock(folders)) = manager.selected() else {
            panic!("expected the built-in Folders slot");
        };
        let (copy_window, copy) = draft(
            manager_window.fallback_window().unwrap(),
            &manager,
            EditMode::CopyStock(folders.clone(), 1),
        );
        copy_window.present();
        copy.name.set_text("Folder Mirror");
        copy.save.emit_clicked();
        wait(|| {
            manager
                .selected()
                .is_some_and(|row| row.view() == LibraryViewPreset::Custom(12))
        });
        assert!(!copy_window.is_visible());
        let scope = panel
            .custom_folder_scope(LibraryViewPreset::Custom(12))
            .unwrap();
        assert_eq!((scope.id, scope.generation), (12, 1));
        assert!(panel.query_shape(LibraryViewPreset::Custom(12)).is_none());
        let (stock_window, editor) = draft(
            manager_window.fallback_window().unwrap(),
            &manager,
            EditMode::ReplaceStock(folders, 1),
        );
        stock_window.present();
        editor.name.set_text("Genres in Folders slot");
        editor.levels[0].entry.set_text("%genre%");
        editor.save.emit_clicked();
        wait(|| !editor.busy.get());
        assert_eq!(
            probe.stock_edits.lock().unwrap().as_slice(),
            &[
                (
                    1,
                    LibraryStockEdit::Duplicate {
                        view: LibraryViewPreset::Folders,
                        generation: 1,
                        name: "Folder Mirror".into(),
                    }
                ),
                (
                    1,
                    LibraryStockEdit::Replace {
                        view: LibraryViewPreset::Folders,
                        generation: 1,
                        name: "Genres in Folders slot".into(),
                        expressions: ["%genre%".into(), "%title%".into()].to_vec(),
                    }
                )
            ]
        );
        assert_eq!(panel.query_shape(LibraryViewPreset::Folders), Some((2, 2)));
        assert!(!panel.uses_folders());
        assert_eq!(
            panel
                .stock_scope(LibraryViewPreset::Folders)
                .unwrap()
                .generation,
            2
        );
        let (add_window, editor) = draft(
            manager_window.fallback_window().unwrap(),
            &manager,
            EditMode::Add,
        );
        add_window.present();
        editor.save.emit_clicked();
        assert!(probe.edits.lock().unwrap().is_empty());
        editor.name.set_text("Library Test");
        editor.add_level.emit_clicked();
        editor.levels[1].entry.set_text("%album%");
        editor.levels[1].up.emit_clicked();
        editor.save.emit_clicked();
        wait(|| manager.selected().is_some() && !editor.busy.get());
        assert_eq!(
            probe.edits.lock().unwrap().as_slice(),
            &[LibraryCustomEdit::Add {
                name: "Library Test".into(),
                expressions: ["%album%", "%genre%", "%title%"]
                    .map(str::to_owned)
                    .to_vec(),
            }]
        );
        let Some(ManagedPreset::Custom(old)) = manager.selected() else {
            panic!("the new custom preset was not selected");
        };
        let (replace_window, editor) = draft(
            manager_window.fallback_window().unwrap(),
            &manager,
            EditMode::Replace(old.clone()),
        );
        replace_window.present();
        editor.name.set_text("Changed draft");
        editor.save.emit_clicked();
        wait(|| !editor.busy.get());
        assert!(editor.status.label().contains("Preset changed"));
        assert_eq!(manager.selected(), Some(ManagedPreset::Custom(old.clone())));
        let inventory = panel.inventory.borrow();
        assert_eq!(inventory.len(), 2);
        assert_eq!(inventory[0].tree, LibraryCustomTree::FolderTree);
        assert_eq!(&inventory[1], &old);
        assert!(replace_window.is_visible());
        replace_window.close();
        manager_window.close();
        owner.close();
    }
}
