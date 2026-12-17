use crate::{
    layout::ColumnChange,
    playlist::{
        Alignment, Column, PlaylistPane, ARTIST_ALBUM_FORMAT, COLUMN_FORMAT_LIMIT,
        COLUMN_TITLE_LIMIT, MAX_COLUMNS, TRACK_NUMBER_FORMAT,
    },
};
use gtk::{gdk, glib, prelude::*};
use std::{cell::RefCell, rc::Rc};

type SaveColumn = dyn Fn(&[Column], ColumnChange) -> Result<(), &'static str>;

// Textual column types all use the same renderer as the custom expression.
// Artwork and the playback icon cannot be represented by a text preset.
const TEXT_TYPES: [(&str, &str); 11] = [
    ("Item Index", "%list_index%"),
    ("Artist / Album", ARTIST_ALBUM_FORMAT),
    ("Artist", "$if2(%artist%,'Unknown Artist')"),
    ("Album", "%album%"),
    ("Title", "%title%"),
    ("Year", "%year%"),
    ("Duration", "%length%"),
    ("Track Number", TRACK_NUMBER_FORMAT),
    (
        "Band / Album Artist",
        "$if2(%album artist%,'Unknown Artist')",
    ),
    ("Codec", "%codec%"),
    ("Bitrate", "%bitrate%"),
];
const CUSTOM_TYPE: u32 = TEXT_TYPES.len() as u32;

struct FormatDraft {
    selected: u32,
    custom: String,
}

impl FormatDraft {
    fn new(format: &str) -> Self {
        let selected = TEXT_TYPES
            .iter()
            .position(|(_, expression)| *expression == format)
            .map_or(CUSTOM_TYPE, |index| index as u32);
        Self {
            selected,
            custom: format.into(),
        }
    }

    fn select(&mut self, new: u32, displayed: &str) -> Option<&str> {
        if new > CUSTOM_TYPE || new == self.selected {
            return None;
        }
        if self.selected == CUSTOM_TYPE {
            self.custom = displayed.into();
        }
        self.selected = new;
        if new == CUSTOM_TYPE {
            Some(&self.custom)
        } else {
            Some(TEXT_TYPES[new as usize].1)
        }
    }
}

struct ColumnMenu {
    columns: Rc<RefCell<Vec<Column>>>,
    save: Rc<SaveColumn>,
    notice: glib::WeakRef<gtk::Label>,
}

fn close_menu(menu: &glib::WeakRef<gtk::Popover>) {
    if let Some(menu) = menu.upgrade() {
        menu.popdown();
        if menu.parent().is_some() {
            menu.unparent();
        }
    }
}

impl ColumnMenu {
    fn open(self: &Rc<Self>, widget: &gtk::Widget, position: gdk::Rectangle, index: Option<usize>) {
        let Some(parent) = widget.root().and_downcast::<gtk::Window>() else {
            return;
        };
        // Resizing does not rebuild the pane. Capture its current column
        // revision when this menu opens, not when controllers are installed.
        let columns = Rc::new(self.columns.borrow().clone());
        let at = index.unwrap_or(columns.len());
        let column = index.and_then(|idx| columns.get(idx)).cloned();
        let can_edit = column
            .as_ref()
            .is_some_and(|column| !column.is_playback_marker());
        let text_count = columns
            .iter()
            .filter(|column| !column.is_playback_marker())
            .count();
        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let add = gtk::Button::with_label("Add column");
        let edit = gtk::Button::with_label("Edit column");
        let remove = gtk::Button::with_label("Remove column");
        add.set_sensitive(columns.len() < MAX_COLUMNS);
        edit.set_sensitive(can_edit);
        remove.set_sensitive(can_edit && text_count > 1);
        for button in [&add, &edit, &remove] {
            button.add_css_class("flat");
            box_.append(button);
        }
        let menu = gtk::Popover::builder()
            .has_arrow(false)
            .pointing_to(&position)
            .child(&box_)
            .build();
        menu.set_parent(widget);
        menu.connect_closed(|popover| {
            if popover.parent().is_some() {
                popover.unparent();
            }
        });

        let weak_menu = menu.downgrade();
        let weak_parent = parent.downgrade();
        let actions = self.clone();
        let expected = columns.clone();
        add.connect_clicked(move |_| {
            close_menu(&weak_menu);
            if let Some(parent) = weak_parent.upgrade() {
                let actions = actions.clone();
                let expected = expected.clone();
                dialog(&parent, true, default_column(), move |column| {
                    (actions.save)(&expected, ColumnChange::Insert(at, column))
                });
            }
        });
        let weak_menu = menu.downgrade();
        let weak_parent = parent.downgrade();
        let actions = self.clone();
        let expected = columns.clone();
        edit.connect_clicked(move |_| {
            close_menu(&weak_menu);
            if let (Some(parent), Some(column)) = (weak_parent.upgrade(), column.clone()) {
                let actions = actions.clone();
                let expected = expected.clone();
                dialog(&parent, false, column, move |column| {
                    (actions.save)(&expected, ColumnChange::Replace(at, column))
                });
            }
        });
        let weak_menu = menu.downgrade();
        let actions = self.clone();
        remove.connect_clicked(move |_| {
            close_menu(&weak_menu);
            if let Err(error) = (actions.save)(&columns, ColumnChange::Remove(at)) {
                if let Some(notice) = actions.notice.upgrade() {
                    notice.set_label(error);
                }
            }
        });
        menu.popup();
        if can_edit {
            edit.grab_focus();
        } else {
            add.grab_focus();
        }
    }
}

fn default_column() -> Column {
    let (title, format) = TEXT_TYPES[0];
    Column {
        title: title.into(),
        format: format.into(),
        sort_format: None,
        playback_marker: false,
        right_aligned: true,
        center_aligned: false,
        expand: false,
        width_chars: Some(12),
        lock_width: false,
        lock_sorting: false,
    }
}

pub(crate) fn install(
    pane: &PlaylistPane,
    notice: Option<&gtk::Label>,
    save: impl Fn(&[Column], ColumnChange) -> Result<(), &'static str> + 'static,
) {
    let menu = Rc::new(ColumnMenu {
        columns: pane.column_snapshot(),
        save: Rc::new(save),
        notice: notice.map_or_else(glib::WeakRef::new, |notice| notice.downgrade()),
    });
    let columns = menu.columns.borrow().clone();
    for (index, (widget, column)) in pane.headings().iter().zip(columns).enumerate() {
        widget.set_focusable(true);
        widget.set_tooltip_text(Some(&format!(
            "{}\nRight-click or press Shift+F10 for column options.",
            column.title
        )));
        let right = gtk::GestureClick::builder().button(3).build();
        let actions = menu.clone();
        right.connect_pressed(move |gesture, _, x, y| {
            if let Some(widget) = gesture.widget() {
                actions.open(
                    &widget,
                    gdk::Rectangle::new(x as i32, y as i32, 1, 1),
                    Some(index),
                );
                gesture.set_state(gtk::EventSequenceState::Claimed);
            }
        });
        widget.add_controller(right);
        let keys = gtk::EventControllerKey::new();
        let actions = menu.clone();
        keys.connect_key_pressed(move |keys, key, _, modifiers| {
            let shortcut = key == gdk::Key::Menu
                || key == gdk::Key::F10 && modifiers.contains(gdk::ModifierType::SHIFT_MASK);
            if shortcut {
                if let Some(widget) = keys.widget() {
                    actions.open(
                        &widget,
                        gdk::Rectangle::new(widget.width() / 2, widget.height() - 1, 1, 1),
                        Some(index),
                    );
                    return glib::Propagation::Stop;
                }
            }
            glib::Propagation::Proceed
        });
        widget.add_controller(keys);
    }

    let blank = gtk::GestureClick::builder().button(3).build();
    blank.connect_pressed(move |gesture, _, x, y| {
        if let Some(widget) = gesture.widget() {
            if widget.pick(x, y, gtk::PickFlags::DEFAULT).as_ref() == Some(&widget) {
                menu.open(&widget, gdk::Rectangle::new(x as i32, y as i32, 1, 1), None);
                gesture.set_state(gtk::EventSequenceState::Claimed);
            }
        }
    });
    pane.header().add_controller(blank);
}

fn field(grid: &gtk::Grid, row: i32, text: &str, widget: &impl IsA<gtk::Widget>) {
    let label = gtk::Label::builder()
        .label(text)
        .use_underline(true)
        .mnemonic_widget(widget)
        .xalign(0.0)
        .build();
    grid.attach(&label, 0, row, 1, 1);
    grid.attach(widget, 1, row, 1, 1);
}

fn dialog(
    parent: &gtk::Window,
    adding: bool,
    current: Column,
    save: impl Fn(Column) -> Result<(), &'static str> + 'static,
) {
    let dialog = gtk::Window::builder()
        .title(if adding { "Add column" } else { "Edit column" })
        .transient_for(parent)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(480)
        .default_height(328)
        .build();
    let cancel = gtk::Button::with_mnemonic("_Cancel");
    let confirm = gtk::Button::with_mnemonic(if adding { "_Add" } else { "_Save" });
    confirm.add_css_class("suggested-action");
    dialog.set_default_widget(Some(&confirm));

    let title = gtk::Entry::builder()
        .text(&current.title)
        .hexpand(true)
        .activates_default(true)
        .max_length((COLUMN_TITLE_LIMIT + 1) as i32)
        .build();
    let format = gtk::Entry::builder()
        .text(&current.format)
        .hexpand(true)
        .activates_default(true)
        .max_length((COLUMN_FORMAT_LIMIT + 1) as i32)
        .build();
    let draft = RefCell::new(FormatDraft::new(&current.format));
    let mut type_names: Vec<_> = TEXT_TYPES.iter().map(|(name, _)| *name).collect();
    type_names.push("Custom");
    let kind = gtk::DropDown::from_strings(&type_names);
    kind.set_hexpand(true);
    kind.set_selected(draft.borrow().selected);
    format.set_editable(kind.selected() == CUSTOM_TYPE);
    let weak_format = format.downgrade();
    let weak_title = title.downgrade();
    let suggested = RefCell::new(adding.then(|| current.title.clone()));
    kind.connect_selected_notify(move |kind| {
        if let Some(format) = weak_format.upgrade() {
            if let Some(expression) = draft.borrow_mut().select(kind.selected(), &format.text()) {
                format.set_editable(kind.selected() == CUSTOM_TYPE);
                format.set_text(expression);
            }
        }
        if let (Some(title), Some((name, _))) = (
            weak_title.upgrade(),
            TEXT_TYPES.get(kind.selected() as usize),
        ) {
            if suggested.borrow().as_deref() == Some(title.text().as_str()) {
                title.set_text(name);
                suggested.replace(Some((*name).into()));
            } else {
                suggested.replace(None);
            }
        }
    });
    let sort_format = gtk::Entry::builder()
        .text(current.sort_format.as_deref().unwrap_or_default())
        .placeholder_text("Use display format")
        .hexpand(true)
        .activates_default(true)
        .max_length((COLUMN_FORMAT_LIMIT + 1) as i32)
        .build();
    let alignment = gtk::DropDown::from_strings(&["Left", "Right", "Middle"]);
    alignment.set_selected(match current.alignment() {
        Alignment::Left => 0,
        Alignment::Right => 1,
        Alignment::Center => 2,
    });

    let lock_width = gtk::CheckButton::builder()
        .label("Lock Width")
        .active(current.lock_width)
        .build();
    let lock_sorting = gtk::CheckButton::builder()
        .label("Lock Sorting")
        .active(current.lock_sorting)
        .build();
    let grid = gtk::Grid::builder()
        .valign(gtk::Align::Start)
        .margin_start(12)
        .margin_end(12)
        .margin_top(12)
        .margin_bottom(12)
        .row_spacing(8)
        .column_spacing(12)
        .build();
    field(&grid, 0, "_Title:", &title);
    field(&grid, 1, "T_ype:", &kind);
    field(&grid, 2, "_Format:", &format);
    field(&grid, 3, "_Sort format:", &sort_format);
    field(&grid, 4, "_Alignment:", &alignment);
    let details = gtk::Label::builder().wrap(true).xalign(0.0).build();
    grid.attach(&lock_width, 0, 5, 1, 1);
    grid.attach(&lock_sorting, 1, 5, 1, 1);
    grid.attach(&details, 0, 6, 2, 1);
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    actions.set_halign(gtk::Align::End);
    actions.append(&cancel);
    actions.append(&confirm);
    grid.attach(&actions, 0, 7, 2, 1);
    dialog.set_child(Some(&grid));

    let read = {
        let refs = (
            title.downgrade(),
            format.downgrade(),
            alignment.downgrade(),
            sort_format.downgrade(),
            lock_width.downgrade(),
            lock_sorting.downgrade(),
        );
        let current = current.clone();
        Rc::new(move || {
            let title = refs.0.upgrade().ok_or("The editor has closed.")?;
            let format = refs.1.upgrade().ok_or("The editor has closed.")?;
            let alignment = refs.2.upgrade().ok_or("The editor has closed.")?;
            let align = match alignment.selected() {
                0 => Alignment::Left,
                1 => Alignment::Right,
                2 => Alignment::Center,
                _ => return Err("Choose a column alignment."),
            };
            let sort_format = refs.3.upgrade().ok_or("The editor has closed.")?;
            let mut column = current
                .edited(&title.text(), &format.text(), align)?
                .with_sort_format(&sort_format.text())?;
            column.lock_width = refs.4.upgrade().is_some_and(|field| field.is_active());
            column.lock_sorting = refs.5.upgrade().is_some_and(|field| field.is_active());
            Ok(column)
        })
    };
    let update = {
        let confirm = confirm.downgrade();
        let details = details.downgrade();
        let read = read.clone();
        Rc::new(move || {
            if let (Some(confirm), Some(details)) = (confirm.upgrade(), details.upgrade()) {
                let valid = read();
                match &valid {
                    Ok(_) => {
                        details.remove_css_class("error");
                        details.set_label("Choose Custom to enter your own format.");
                    }
                    Err(message) => {
                        details.add_css_class("error");
                        details.set_label(message);
                    }
                }
                confirm.set_sensitive(valid.is_ok());
            }
        })
    };
    update();
    for entry in [&title, &format, &sort_format] {
        let refresh = update.clone();
        entry.connect_changed(move |_| refresh());
    }
    alignment.connect_selected_notify(move |_| update());
    let weak = dialog.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(dialog) = weak.upgrade() {
            dialog.close();
        }
    });
    let keys = gtk::EventControllerKey::new();
    let weak = dialog.downgrade();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gdk::Key::Escape {
            if let Some(dialog) = weak.upgrade() {
                dialog.close();
            }
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    dialog.add_controller(keys);
    let weak = dialog.downgrade();
    confirm.connect_clicked(move |confirm| {
        let Some(dialog) = weak.upgrade() else {
            return;
        };
        match read().and_then(&save) {
            Ok(()) => dialog.close(),
            Err(message) => {
                details.add_css_class("error");
                details.set_label(message);
                confirm.set_sensitive(false);
            }
        }
    });
    gtk::prelude::GtkWindowExt::set_focus(&dialog, Some(&title));
    dialog.present();
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_core::tf::{Context, Program};

    #[test]
    fn column_type_presets_render_real_values_and_keep_custom_drafts() {
        use ddb_plugin_api::{Track, TrackKey};
        use std::collections::BTreeMap;

        let track = Track {
            key: TrackKey {
                uri: "/synthetic/first-light.flac".into(),
                stream: None,
                range: Default::default(),
            },
            sample_rate: Some(48_000),
            tags: BTreeMap::from([
                ("artist".into(), vec!["Aster Trio".into()]),
                ("album".into(), vec!["North Studies".into()]),
                ("album artist".into(), vec!["Aster Ensemble".into()]),
                ("title".into(), vec!["First Light".into()]),
                ("date".into(), vec!["2025-02-18".into()]),
                ("track".into(), vec!["7".into()]),
                ("duration_ms".into(), vec!["65000".into()]),
                ("codec".into(), vec!["FLAC".into()]),
                ("bitrate".into(), vec!["964".into()]),
            ]),
            cue: None,
        };
        let context = Context {
            track: Some(&track),
            list_index: Some(7),
            list_total: Some(10),
            ..Context::default()
        };
        let expected = [
            "07",
            "Aster Trio / North Studies",
            "Aster Trio",
            "North Studies",
            "First Light",
            "2025",
            "1:05",
            "07",
            "Aster Ensemble",
            "FLAC",
            "964",
        ];
        for ((name, expression), value) in TEXT_TYPES.into_iter().zip(expected) {
            let output = Program::compile(expression)
                .unwrap()
                .render(&context)
                .unwrap();
            assert_eq!(output.text, value, "{name}");
        }

        let mut without_album = track;
        without_album.tags.remove("album");
        let output = Program::compile(ARTIST_ALBUM_FORMAT)
            .unwrap()
            .render(&Context {
                track: Some(&without_album),
                ..Context::default()
            })
            .unwrap();
        assert_eq!(output.text, "Aster Trio");

        let mut draft = FormatDraft::new("%track number%");
        assert_eq!(draft.selected, CUSTOM_TYPE);
        assert_eq!(draft.select(7, "%track number%"), Some(TRACK_NUMBER_FORMAT));
        assert_eq!(
            draft.select(CUSTOM_TYPE, TRACK_NUMBER_FORMAT),
            Some("%track number%")
        );

        let mut draft = FormatDraft::new("%artist% / %title%");
        assert_eq!(draft.selected, CUSTOM_TYPE);
        assert_eq!(draft.select(3, "Edited %album%"), Some("%album%"));
        assert_eq!(draft.select(6, "%album%"), Some("%length%"));
        assert_eq!(
            draft.select(CUSTOM_TYPE, "%length%"),
            Some("Edited %album%")
        );
        let mut draft = FormatDraft::new("%title%");
        assert_eq!(draft.selected, 4);
        assert_eq!(draft.select(CUSTOM_TYPE, "%title%"), Some("%title%"));
        assert_eq!(draft.select(u32::MAX, ""), None);
    }
}
