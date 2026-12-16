use crate::playlist::{Alignment, Column, COLUMN_FORMAT_LIMIT, COLUMN_TITLE_LIMIT};
use gtk::{gdk, glib, prelude::*};
use std::{cell::RefCell, rc::Rc};

type SaveColumn = dyn Fn(usize, &Column, Column) -> Result<(), &'static str>;

// Textual column types all use the same renderer as the custom expression.
// Artwork and the playback icon cannot be represented by a text preset.
const TEXT_TYPES: [(&str, &str); 11] = [
    ("Item Index", "%list_index%"),
    (
        "Artist / Album",
        "$if2(%artist%,'Unknown Artist')[ ' / '%album%]",
    ),
    ("Artist", "$if2(%artist%,'Unknown Artist')"),
    ("Album", "%album%"),
    ("Title", "%title%"),
    ("Year", "%year%"),
    ("Duration", "%length%"),
    ("Track Number", "%track number%"),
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

pub(crate) fn install(
    header: &gtk::Box,
    columns: &[Column],
    save: impl Fn(usize, &Column, Column) -> Result<(), &'static str> + 'static,
) {
    let save: Rc<SaveColumn> = Rc::new(save);
    let mut child = header.first_child();
    for (index, column) in columns.iter().enumerate() {
        let Some(widget) = child else {
            break;
        };
        child = widget.next_sibling();
        if column.is_playback_marker() {
            continue;
        }

        widget.set_focusable(true);
        widget.set_tooltip_text(Some(&format!(
            "{}\nRight-click or press Shift+F10 to edit this column.",
            column.title
        )));
        let popup = {
            let expected = column.clone();
            let save = save.clone();
            Rc::new(move |widget: &gtk::Widget, point| {
                let Some(parent) = widget.root().and_downcast::<gtk::Window>() else {
                    return;
                };
                let button = gtk::Button::with_label("Edit column");
                button.add_css_class("flat");
                let menu = gtk::Popover::builder()
                    .has_arrow(false)
                    .pointing_to(&point)
                    .child(&button)
                    .build();
                menu.set_parent(widget);
                menu.connect_closed(gtk::prelude::WidgetExt::unparent);
                let menu_ref = menu.downgrade();
                let parent = parent.downgrade();
                let expected = expected.clone();
                let save = save.clone();
                button.connect_clicked(move |_| {
                    if let Some(menu) = menu_ref.upgrade() {
                        menu.popdown();
                    }
                    if let Some(parent) = parent.upgrade() {
                        dialog(&parent, index, expected.clone(), save.clone());
                    }
                });
                menu.popup();
                button.grab_focus();
            })
        };

        let right = gtk::GestureClick::builder().button(3).build();
        let open = popup.clone();
        right.connect_pressed(move |gesture, _, x, y| {
            if let Some(widget) = gesture.widget() {
                open(&widget, gdk::Rectangle::new(x as i32, y as i32, 1, 1));
                gesture.set_state(gtk::EventSequenceState::Claimed);
            }
        });
        widget.add_controller(right);

        let keys = gtk::EventControllerKey::new();
        keys.connect_key_pressed(move |keys, key, _, modifiers| {
            let shortcut = key == gdk::Key::Menu
                || key == gdk::Key::F10 && modifiers.contains(gdk::ModifierType::SHIFT_MASK);
            if shortcut {
                if let Some(widget) = keys.widget() {
                    popup(
                        &widget,
                        gdk::Rectangle::new(widget.width() / 2, widget.height() - 1, 1, 1),
                    );
                    return glib::Propagation::Stop;
                }
            }
            glib::Propagation::Proceed
        });
        widget.add_controller(keys);
    }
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

fn dialog(parent: &gtk::Window, index: usize, current: Column, save: Rc<SaveColumn>) {
    let dialog = gtk::Window::builder()
        .title("Edit column")
        .transient_for(parent)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(480)
        .default_height(328)
        .build();
    let cancel = gtk::Button::with_mnemonic("_Cancel");
    let confirm = gtk::Button::with_mnemonic("_Save");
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
    kind.connect_selected_notify(move |kind| {
        if let Some(format) = weak_format.upgrade() {
            if let Some(expression) = draft.borrow_mut().select(kind.selected(), &format.text()) {
                format.set_editable(kind.selected() == CUSTOM_TYPE);
                format.set_text(expression);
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
    let alignment = gtk::DropDown::from_strings(&["Left", "Right", "Center"]);
    alignment.set_selected(match current.alignment() {
        Alignment::Left => 0,
        Alignment::Right => 1,
        Alignment::Center => 2,
    });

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
    grid.attach(&details, 0, 5, 2, 1);
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    actions.set_halign(gtk::Align::End);
    actions.append(&cancel);
    actions.append(&confirm);
    grid.attach(&actions, 0, 6, 2, 1);
    dialog.set_child(Some(&grid));

    let read = {
        let refs = (
            title.downgrade(),
            format.downgrade(),
            alignment.downgrade(),
            sort_format.downgrade(),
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
            current
                .edited(&title.text(), &format.text(), align)?
                .with_sort_format(&sort_format.text())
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
        match read().and_then(|column| save(index, &current, column)) {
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
                ("track".into(), vec!["07".into()]),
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
