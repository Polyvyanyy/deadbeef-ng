//! Playlist routing for media that arrives from outside the player window.
use crate::{
    files::{IncomingFilesSettings, IncomingFilesTarget},
    preferences::{heading, note, row},
};
use gtk::prelude::*;

const MAX_NAME_BYTES: usize = 4096;
const NAME_ERROR: &str =
    "Enter a playlist name with at least one non-space character, no control characters and at most 4096 bytes.";

#[derive(Clone, Copy, Eq, PartialEq)]
enum Destination {
    Active,
    Named,
    New,
}

impl Destination {
    fn read(widget: &gtk::DropDown) -> Self {
        match widget.selected() {
            1 => Self::Named,
            2 => Self::New,
            _ => Self::Active,
        }
    }

    fn index(self) -> u32 {
        match self {
            Self::Active => 0,
            Self::Named => 1,
            Self::New => 2,
        }
    }
}

pub(crate) struct InvalidName(gtk::Entry);

impl InvalidName {
    pub(crate) fn reveal(self) -> &'static str {
        self.0.add_css_class("error");
        self.0.grab_focus();
        NAME_ERROR
    }
}

pub(crate) struct IncomingEditor {
    pub widget: gtk::Box,
    destination: gtk::DropDown,
    name: gtk::Entry,
    append: gtk::CheckButton,
    add_in_new_playlist: gtk::CheckButton,
    autoplay: gtk::DropDown,
    warning: gtk::Label,
}

impl IncomingEditor {
    pub(crate) fn new(initial: &IncomingFilesSettings, warning: Option<&str>) -> Self {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 8);
        widget.set_widget_name("incoming-files-settings");
        widget.append(&heading("Incoming Files"));

        let grid = gtk::Grid::builder()
            .column_spacing(16)
            .row_spacing(8)
            .build();
        let (initial_destination, initial_name) = match &initial.target {
            IncomingFilesTarget::Active => (Destination::Active, "Default"),
            IncomingFilesTarget::Named(name) => (Destination::Named, name.as_str()),
            IncomingFilesTarget::New => (Destination::New, "Default"),
        };
        let destination = gtk::DropDown::from_strings(&[
            "Active playlist",
            "Named playlist",
            "New playlist per request",
        ]);
        destination.set_selected(initial_destination.index());
        let name = gtk::Entry::builder()
            .placeholder_text("Default")
            .width_chars(16)
            .build();
        name.set_text(initial_name);
        name.connect_changed(|field| field.remove_css_class("error"));
        row(&grid, 0, "Destination playlist", &destination);
        row(&grid, 1, "Playlist name", &name);
        widget.append(&grid);
        let target_note = note("");
        widget.append(&target_note);
        update_destination(initial_destination, &name, &target_note);
        let weak_name = name.downgrade();
        let weak_target_note = target_note.downgrade();
        destination.connect_selected_notify(move |picker| {
            if let (Some(name), Some(guidance)) = (weak_name.upgrade(), weak_target_note.upgrade())
            {
                update_destination(Destination::read(picker), &name, &guidance);
            }
        });

        let append =
            gtk::CheckButton::with_label("Append incoming media without starting playback");
        append.set_active(initial.enqueue_by_default);
        widget.append(&append);
        let action_note = note(action_description(append.is_active()));
        widget.append(&action_note);
        let weak_action_note = action_note.downgrade();
        append.connect_toggled(move |append| {
            if let Some(guidance) = weak_action_note.upgrade() {
                guidance.set_label(action_description(append.is_active()));
            }
        });

        widget.append(&note(
            "The destination and append settings apply to external media opens. Explicit --queue always appends without starting playback, not to the play queue.",
        ));
        let add_in_new_playlist =
            gtk::CheckButton::with_label("Add files and folders to a new playlist");
        add_in_new_playlist.set_active(initial.add_in_new_playlist);
        widget.append(&add_in_new_playlist);
        let autoplay = gtk::DropDown::from_strings(&[
            "Default behavior",
            "Start playback",
            "Only open the playlist",
        ]);
        autoplay.set_selected(match initial.autoplay_playlist_on_open {
            None => 0,
            Some(true) => 1,
            Some(false) => 2,
        });
        row(&grid, 2, "When opening a playlist", &autoplay);

        let warning_label = note(warning.unwrap_or_default());
        warning_label.remove_css_class("dim-label");
        warning_label.add_css_class("warning");
        warning_label.set_visible(warning.is_some_and(|text| !text.is_empty()));
        widget.append(&warning_label);

        Self {
            widget,
            destination,
            name,
            append,
            add_in_new_playlist,
            autoplay,
            warning: warning_label,
        }
    }

    pub(crate) fn has_warning(&self) -> bool {
        self.warning.is_visible()
    }

    pub(crate) fn clear_warning(&self) {
        self.warning.set_visible(false);
    }

    pub(crate) fn value(&self) -> Result<IncomingFilesSettings, InvalidName> {
        let target = match Destination::read(&self.destination) {
            Destination::Active => IncomingFilesTarget::Active,
            Destination::Named => {
                let name = self.name.text();
                if !valid_name(&name) {
                    return Err(InvalidName(self.name.clone()));
                }
                IncomingFilesTarget::Named(name.into())
            }
            Destination::New => IncomingFilesTarget::New,
        };
        Ok(IncomingFilesSettings {
            target,
            enqueue_by_default: self.append.is_active(),
            add_in_new_playlist: self.add_in_new_playlist.is_active(),
            autoplay_playlist_on_open: match self.autoplay.selected() {
                1 => Some(true),
                2 => Some(false),
                _ => None,
            },
        })
    }
}

fn valid_name(name: &str) -> bool {
    name.len() <= MAX_NAME_BYTES && !name.trim().is_empty() && !name.chars().any(char::is_control)
}

fn update_destination(destination: Destination, name: &gtk::Entry, guidance: &gtk::Label) {
    name.set_sensitive(destination == Destination::Named);
    guidance.set_label(match destination {
        Destination::Active => "Use the currently active playlist.",
        Destination::Named => "Match the playlist name exactly. If it does not exist, create it.",
        Destination::New => {
            "Create one playlist for each request, even when it contains multiple tracks."
        }
    });
}

fn action_description(append: bool) -> &'static str {
    if append {
        "Append to the destination without changing what is playing."
    } else {
        "An external media open replaces the destination's contents and starts playback."
    }
}

#[cfg(test)]
mod tests {
    use super::valid_name;

    #[test]
    fn accepts_exact_names_and_rejects_control_or_oversized_bytes() {
        for good in ["Default", "  Incoming μ  ", &"é".repeat(2048)] {
            assert!(valid_name(good), "{good:?}");
        }
        for bad in ["", " \u{a0} ", "A\nB", "A\u{7f}B", &"é".repeat(2049)] {
            assert!(!valid_name(bad), "{bad:?}");
        }
    }
}
