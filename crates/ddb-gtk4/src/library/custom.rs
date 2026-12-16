//! Editor for the app's named, revisioned library queries.
use super::Panel;
use crate::{
    files::{
        ask, FileReply, FileRequest, LibraryCustomEdit, LibraryCustomPreset, LibraryPresetKey,
        LibraryPresetNode, LibraryViewPreset,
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

fn valid_levels(levels: &[String]) -> bool {
    !levels.is_empty()
        && levels.len() <= MAX_LEVELS
        && levels.iter().all(|expr| {
            !expr.trim().is_empty()
                && expr.len() <= LEVEL_BYTES
                && !expr.contains('\0')
                && !expr.trim().eq_ignore_ascii_case("%folder_tree%")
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
                && valid_levels(&preset.expressions)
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
    Id(u64),
    Name(String),
}

struct Manager {
    panel: Weak<Panel>,
    window: glib::WeakRef<gtk::Window>,
    picker: gtk::DropDown,
    layout: gtk::Label,
    status: gtk::Label,
    add: gtk::Button,
    edit: gtk::Button,
    copy: gtk::Button,
    remove: gtk::Button,
    reset: gtk::Button,
    reload: gtk::Button,
    use_preset: gtk::Button,
    inventory: RefCell<Vec<LibraryCustomPreset>>,
    loaded: Cell<bool>,
    busy: Cell<bool>,
}

impl Manager {
    fn selected(&self) -> Option<LibraryCustomPreset> {
        self.inventory
            .borrow()
            .get(self.picker.selected() as usize)
            .cloned()
    }

    fn set_inventory(&self, entries: Vec<LibraryCustomPreset>, preferred: Preferred) {
        let index = match preferred {
            Preferred::Current => self
                .selected()
                .and_then(|current| entries.iter().position(|preset| preset.id == current.id)),
            Preferred::Id(id) => entries.iter().position(|preset| preset.id == id),
            Preferred::Name(name) => entries.iter().position(|preset| preset.name == name),
        };
        let list = gtk::StringList::new(&[]);
        for preset in &entries {
            list.append(&preset.name);
        }
        self.inventory.replace(entries);
        self.picker.set_model(Some(&list));
        self.picker.set_selected(index.unwrap_or(0) as u32);
        self.loaded.set(true);
        self.sync();
    }

    fn sync(&self) {
        let idle = !self.busy.get();
        let selected = self.selected();
        let has_selection = idle && self.loaded.get() && selected.is_some();
        let room = self.inventory.borrow().len() < MAX_PRESETS;
        self.picker.set_sensitive(has_selection);
        self.add.set_sensitive(idle && self.loaded.get() && room);
        self.edit.set_sensitive(has_selection);
        self.copy.set_sensitive(has_selection && room);
        self.remove.set_sensitive(has_selection);
        self.reset
            .set_sensitive(idle && self.loaded.get() && !self.inventory.borrow().is_empty());
        self.reload.set_sensitive(idle);
        self.use_preset.set_sensitive(has_selection);
        self.layout.set_label(&selected.map_or_else(
            || "There are no custom presets to edit.".into(),
            |entry| format!("Levels: {}", entry.expressions.join("  →  ")),
        ));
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
        self.sync();
        self.status.set_label("Working…");
        let draft = draft.map(Rc::downgrade);
        let service = panel.service.clone();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = match ask(service, request).await {
                Ok(FileReply::LibraryCustomPresets(entries)) => panel
                    .install_inventory(entries.clone())
                    .map(|()| entries)
                    .map_err(str::to_owned),
                Ok(_) => Err("The player did not confirm the query preset inventory.".into()),
                Err(error) => Err(error),
            };
            if let Some(manager) = weak.upgrade() {
                manager.busy.set(false);
                match &result {
                    Ok(entries) => {
                        manager.status.set_label("");
                        manager.set_inventory(entries.clone(), preferred);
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
                    Err(error) => {
                        draft.status.set_label(&error);
                    }
                }
            }
        });
    }

    fn show_draft(self: &Rc<Self>, mode: EditMode) {
        if !self.busy.get() {
            if let Some(owner) = self.window.upgrade() {
                draft(&owner, self, mode).0.present();
            }
        }
    }

    fn confirm(self: &Rc<Self>, edit: LibraryCustomEdit, message: &str, detail: &str) {
        let Some(owner) = self.window.upgrade() else {
            return;
        };
        if self.busy.get() {
            return;
        }
        let dialog = gtk::AlertDialog::builder()
            .modal(true)
            .message(message)
            .detail(detail)
            .buttons(["Cancel", "Remove"])
            .cancel_button(0)
            .default_button(0)
            .build();
        let manager = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            if dialog.choose_future(Some(&owner)).await == Ok(1) {
                if let Some(manager) = manager.upgrade() {
                    manager.request(
                        FileRequest::LibraryCustomEdit(edit),
                        Preferred::Current,
                        None,
                    );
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

fn editor_window(owner: &impl IsA<gtk::Window>, title: &str) -> gtk::Window {
    let (width, height) = preference_size(owner);
    gtk::Window::builder()
        .title(title)
        .transient_for(owner)
        .modal(true)
        .destroy_with_parent(true)
        .default_width(width.min(640))
        .default_height(height.min(450))
        .build()
}

pub(super) fn manager(owner: &gtk::ApplicationWindow, panel: &Rc<Panel>) -> gtk::Window {
    build_manager(owner, panel).0
}

fn build_manager(owner: &gtk::ApplicationWindow, panel: &Rc<Panel>) -> (gtk::Window, Rc<Manager>) {
    let window = editor_window(owner, "Edit Library Query Presets");
    let body = crate::preferences::page();
    body.append(&heading("Custom tree presets"));
    body.append(&note(
        "Built-in views are available in the library and cannot be edited here. Custom presets group the library using ordered Title Formatting expressions.",
    ));
    let picker = gtk::DropDown::from_strings(&[]);
    picker.set_widget_name("library-custom-inventory");
    let grid = gtk::Grid::builder().column_spacing(12).build();
    row(&grid, 0, "Custom preset", &picker);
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
        reload: reload.clone(),
        use_preset: use_preset.clone(),
        inventory: RefCell::default(),
        loaded: Cell::new(false),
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
    for (button, mode) in [
        (
            edit,
            EditMode::Replace as fn(LibraryCustomPreset) -> EditMode,
        ),
        (copy, EditMode::Copy),
    ] {
        let weak = Rc::downgrade(&state);
        button.connect_clicked(move |_| {
            if let Some(state) = weak.upgrade() {
                if let Some(preset) = state.selected() {
                    state.show_draft(mode(preset));
                }
            }
        });
    }
    let weak = Rc::downgrade(&state);
    remove.connect_clicked(move |_| {
        if let Some(state) = weak.upgrade() {
            if let Some(preset) = state.selected() {
                state.confirm(
                    LibraryCustomEdit::Remove {
                        id: preset.id,
                        generation: preset.generation,
                    },
                    "Remove this query preset?",
                    &format!("Remove “{}”. Music files will not be changed.", preset.name),
                );
            }
        }
    });
    let weak = Rc::downgrade(&state);
    reset.connect_clicked(move |_| {
        if let Some(state) = weak.upgrade() {
            let expected = state
                .inventory
                .borrow()
                .iter()
                .map(|preset| (preset.id, preset.generation))
                .collect();
            state.confirm(
                LibraryCustomEdit::Reset { expected },
                "Remove all custom query presets?",
                "Built-in views and music files will not be changed.",
            );
        }
    });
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
            let mode = LibraryViewPreset::Custom(preset.id);
            if panel.custom_shape(mode) != Some((preset.generation, preset.expressions.len())) {
                state
                    .status
                    .set_label("The preset changed. Reload presets before using it.");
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
    window.connect_close_request(move |_| {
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
    window: glib::WeakRef<gtk::Window>,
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
        self.count.set(count);
        for (index, level) in self.levels.iter().enumerate() {
            level.row.set_visible(index < count);
            if let Some(value) = values.get(index) {
                let role = if index + 1 == count {
                    "Track label".into()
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
        if !valid_name(&name) {
            self.status.set_label("Choose a nonempty name up to 256 bytes, without outer spaces or control characters. Built-in names are reserved.");
            self.name.grab_focus();
            return;
        }
        let expressions = self.expressions();
        if !matches!(&self.mode, EditMode::Copy(_)) && !valid_levels(&expressions) {
            self.status.set_label("Enter 1–8 nonempty Title Formatting levels. Each may contain up to 4096 bytes; %folder_tree% is reserved.");
            return;
        }
        let (edit, preferred) = match &self.mode {
            EditMode::Add => (
                LibraryCustomEdit::Add {
                    name: name.clone(),
                    expressions,
                },
                Preferred::Name(name),
            ),
            EditMode::Replace(preset) => (
                LibraryCustomEdit::Replace {
                    id: preset.id,
                    generation: preset.generation,
                    name,
                    expressions,
                },
                Preferred::Id(preset.id),
            ),
            EditMode::Copy(preset) => (
                LibraryCustomEdit::Copy {
                    id: preset.id,
                    generation: preset.generation,
                    name: name.clone(),
                },
                Preferred::Name(name),
            ),
        };
        if let Some(manager) = self.manager.upgrade().filter(|manager| !manager.busy.get()) {
            self.set_busy(true);
            self.status.set_label("Saving…");
            manager.request(FileRequest::LibraryCustomEdit(edit), preferred, Some(self));
        }
    }
}

fn draft(owner: &gtk::Window, manager: &Rc<Manager>, mode: EditMode) -> (gtk::Window, Rc<Draft>) {
    let title = match &mode {
        EditMode::Add => "Add Query Preset",
        EditMode::Replace(_) => "Edit Query Preset",
        EditMode::Copy(_) => "Copy Query Preset",
    };
    let window = editor_window(owner, title);
    let body = crate::preferences::page();
    let grid = gtk::Grid::builder().column_spacing(12).build();
    let name = gtk::Entry::new();
    name.set_widget_name("library-custom-name");
    row(&grid, 0, "Preset name", &name);
    body.append(&grid);
    let copy = matches!(&mode, EditMode::Copy(_));
    let add_level = gtk::Button::with_label("Add Grouping Level");
    let mut levels = Vec::new();
    if !copy {
        body.append(&note("Use one Title Formatting expression per level. The last level labels tracks; earlier levels group them."));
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
        EditMode::Copy(preset) => {
            let suggested = format!("Copy of {}", preset.name);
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
    window.connect_close_request(move |_| {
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
        }

        impl FileControl for Probe {
            fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
                match request {
                    FileRequest::LibraryCustomPresets => Ok(FileReply::LibraryCustomPresets(
                        self.presets.lock().unwrap().clone(),
                    )),
                    FileRequest::LibraryCustomEdit(edit) => {
                        self.edits.lock().unwrap().push(edit.clone());
                        if let LibraryCustomEdit::Add { name, expressions } = edit {
                            let mut current = self.presets.lock().unwrap();
                            current.push(LibraryCustomPreset {
                                id: 9,
                                generation: 1,
                                name,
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
            preset: Cell::new(LibraryViewPreset::Folders),
            inventory: RefCell::default(),
            preset_controls: None,
            preset_editor: glib::WeakRef::new(),
            saving_preset: Cell::new(false),
            pending_preset: Cell::new(None),
            restoring_preset: Cell::new(false),
            offset: Cell::new(0),
            generation: Cell::new(0),
            rendered_revision: Cell::new(None),
            checking_revision: Cell::new(false),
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
        assert!(!manager.edit.is_sensitive());
        let (add_window, editor) = draft(&manager_window, &manager, EditMode::Add);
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
        let old = manager.selected().unwrap();
        let (replace_window, editor) =
            draft(&manager_window, &manager, EditMode::Replace(old.clone()));
        replace_window.present();
        editor.name.set_text("Changed draft");
        editor.save.emit_clicked();
        wait(|| !editor.busy.get());
        assert!(editor.status.label().contains("Preset changed"));
        assert_eq!(manager.selected().as_ref(), Some(&old));
        assert_eq!(
            panel.inventory.borrow().as_slice(),
            std::slice::from_ref(&old)
        );
        assert!(replace_window.is_visible());
        replace_window.close();
        manager_window.close();
        owner.close();
    }
}
