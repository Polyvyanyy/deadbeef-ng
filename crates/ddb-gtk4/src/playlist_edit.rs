//! Edit menu commands act on the displayed playlist, not on file-manager selection.
#[path = "custom_sort.rs"]
mod custom_sort;
use crate::{chrome, playlist::SelectionEdit};
use ddb_core::{
    Command, Control, PlaylistSelectionDisposition, PlaylistSort, SortDirection, TabSnapshot,
};
use ddb_plugin_api::EntryId;
use gtk::{gio, glib, prelude::*};
use std::{rc::Rc, sync::Arc};

const SORTS: [(&str, &str); 6] = [
    ("Title", "title"),
    ("Artist / Album", "artist"),
    ("Album / Track", "album"),
    ("Track Number", "track"),
    ("Duration", "length"),
    ("Original Order", "original"),
];

fn sort(value: &str) -> Option<PlaylistSort> {
    let expression = match value {
        "title" => "%title%",
        "artist" => "$if2(%artist%,%album artist%)' | '%album%' | '$num(%tracknumber%,5)",
        "album" => "%album%' | '$num(%tracknumber%,5)",
        "track" => "$num(%tracknumber%,5)",
        "length" => "$num($replace(%length_seconds_fp%,'.',),12)",
        "original" => return Some(PlaylistSort::OriginalOrder),
        _ => return None,
    };
    Some(PlaylistSort::TitleFormat {
        expression: expression.to_owned(),
        direction: SortDirection::Ascending,
    })
}

pub(crate) fn append_selection(parent: &gio::Menu, playlist_clipboard: bool) {
    let options = gio::Menu::new();
    let edits = gio::Menu::new();
    edits.append(
        Some("Remove Marked Tracks…"),
        Some("win.remove-marked-tracks"),
    );
    edits.append(
        Some("Crop to Marked Tracks…"),
        Some("win.crop-marked-tracks"),
    );
    options.append_section(None, &edits);
    if playlist_clipboard {
        let clipboard = gio::Menu::new();
        clipboard.append(Some("Copy Playlist Track"), Some("win.playlist-copy"));
        clipboard.append(
            Some("Paste Tracks Before Selected"),
            Some("win.playlist-paste-before"),
        );
        clipboard.append(Some("Paste Tracks at End"), Some("win.playlist-paste-end"));
        options.append_section(None, &clipboard);
        let analysis = gio::Menu::new();
        analysis.append(Some("Scan ReplayGain…"), Some("win.track-gain-batch"));
        options.append_section(None, &analysis);
    }
    parent.append_submenu(Some("Selection"), &options);
}

pub(crate) fn append_sort(parent: &gio::Menu) {
    let options = gio::Menu::new();
    for (caption, key) in SORTS {
        let item = gio::MenuItem::new(Some(caption), None);
        item.set_action_and_target_value(Some("win.sort-playlist"), Some(&key.to_variant()));
        options.append_item(&item);
    }
    for (caption, action) in [
        ("Date Added (Oldest First)", "win.sort-playlist-date"),
        ("Date Added (Newest First)", "win.sort-playlist-date-newest"),
        ("File Modified (Oldest First)", "win.sort-playlist-mtime"),
        (
            "File Modified (Newest First)",
            "win.sort-playlist-mtime-newest",
        ),
        ("Random", "win.sort-playlist-random"),
        ("Custom…", "win.sort-playlist-custom"),
    ] {
        options.append(Some(caption), Some(action));
    }
    parent.append_submenu(Some("Sort by"), &options);
}

fn confirm_clear(window: &gtk::ApplicationWindow, notice: &gtk::Label, player: Arc<dyn Control>) {
    let state = player.snapshot();
    let Some(active) = state.tabs.iter().find(|tab| Some(tab.id) == state.active) else {
        notice.set_label("No active playlist.");
        return;
    };
    if active.entries.is_empty() {
        notice.set_label("The active playlist is already empty.");
        return;
    }
    let command = Command::ClearPlaylist {
        tab: active.id,
        revision: active.revision,
    };
    let question = format!(
        "Remove all {} entries from “{}”? No media files will be deleted. You can undo this.",
        active.entries.len(),
        active.title,
    );
    confirm_edit(
        window,
        notice,
        player,
        command,
        "Clear Playlist?",
        &question,
        "Clear Playlist",
    );
}

fn confirm_edit(
    window: &gtk::ApplicationWindow,
    notice: &gtk::Label,
    player: Arc<dyn Control>,
    command: Command,
    title: &str,
    question: &str,
    action: &str,
) {
    let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
    body.set_margin_top(14);
    body.set_margin_bottom(14);
    body.set_margin_start(14);
    body.set_margin_end(14);
    let explanation = gtk::Label::new(Some(question));
    explanation.set_wrap(true);
    explanation.set_xalign(0.0);
    body.append(&explanation);
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    buttons.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    buttons.append(&cancel);
    let confirm = gtk::Button::with_label(action);
    confirm.add_css_class("destructive-action");
    buttons.append(&confirm);
    body.append(&buttons);
    let dialog = gtk::Window::builder()
        .title(title)
        .transient_for(window)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(420)
        .child(&body)
        .build();
    dialog.set_default_widget(Some(&cancel));
    let close = dialog.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(dialog) = close.upgrade() {
            dialog.close();
        }
    });
    let close = dialog.downgrade();
    let keys = gtk::EventControllerKey::new();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gtk::gdk::Key::Escape {
            if let Some(dialog) = close.upgrade() {
                dialog.close();
            }
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    dialog.add_controller(keys);
    let close = dialog.downgrade();
    let notice = notice.downgrade();
    confirm.connect_clicked(move |confirm| {
        confirm.set_sensitive(false);
        if player.try_command(command.clone()).is_err() {
            if let Some(notice) = notice.upgrade() {
                notice.set_label("The playlist is busy. Open the action again to review it.");
            }
        }
        if let Some(dialog) = close.upgrade() {
            dialog.close();
        }
    });
    dialog.present();
    cancel.grab_focus();
}

pub(crate) fn install(
    window: &gtk::ApplicationWindow,
    notice: &gtk::Label,
    player: Arc<dyn Control>,
    files: Option<Arc<dyn crate::files::FileControl>>,
    adjust_selection: impl Fn(SelectionEdit) -> Result<(), String> + 'static,
    marked_scope: impl Fn() -> Result<(TabSnapshot, Vec<EntryId>), String> + 'static,
) {
    custom_sort::install(window, notice, player.clone(), files);
    let parent = window.downgrade();
    let clear_notice = notice.downgrade();
    let clear_player = player.clone();
    chrome::action(window, "clear-playlist", move || {
        if let (Some(window), Some(notice)) = (parent.upgrade(), clear_notice.upgrade()) {
            confirm_clear(&window, &notice, clear_player.clone());
        }
    });
    let marked_scope = Rc::new(marked_scope);
    for (name, disposition, question, confirm) in [
        (
            "remove-marked-tracks",
            PlaylistSelectionDisposition::RemoveMarked,
            "Remove Marked Tracks?",
            "Remove Marked",
        ),
        (
            "crop-marked-tracks",
            PlaylistSelectionDisposition::KeepMarked,
            "Crop to Marked Tracks?",
            "Keep Marked Only",
        ),
    ] {
        let parent = window.downgrade();
        let notice = notice.downgrade();
        let marked_scope = marked_scope.clone();
        let player = player.clone();
        chrome::action(window, name, move || {
            let (Some(window), Some(notice)) = (parent.upgrade(), notice.upgrade()) else {
                return;
            };
            let (tab, marked) = match marked_scope() {
                Ok(scope) => scope,
                Err(error) => {
                    notice.set_label(&error);
                    return;
                }
            };
            let removing = match disposition {
                PlaylistSelectionDisposition::RemoveMarked => marked.len(),
                PlaylistSelectionDisposition::KeepMarked => {
                    tab.entries.len().saturating_sub(marked.len())
                }
            };
            if removing == 0 {
                notice.set_label("There are no unmarked tracks to remove.");
                return;
            }
            let message = format!(
                "Remove {} entries from “{}”? Only the playlist changes. You can undo this.",
                removing, tab.title
            );
            let command = Command::EditPlaylistSelection {
                tab: tab.id,
                revision: tab.revision,
                marked,
                disposition,
            };
            confirm_edit(
                &window,
                &notice,
                player.clone(),
                command,
                question,
                &message,
                confirm,
            );
        });
    }
    let adjust_selection = Rc::new(adjust_selection);
    for (action, edit) in [
        ("playlist-select-all", SelectionEdit::All),
        ("playlist-deselect-all", SelectionEdit::None),
        ("playlist-invert-selection", SelectionEdit::Invert),
    ] {
        let adjust_selection = adjust_selection.clone();
        let notice = notice.downgrade();
        chrome::action(window, action, move || {
            if let Err(error) = adjust_selection(edit) {
                if let Some(notice) = notice.upgrade() {
                    notice.set_label(&error);
                }
            }
        });
    }
    for (name, sort) in [
        (
            "sort-playlist-date",
            PlaylistSort::DateAdded(SortDirection::Ascending),
        ),
        (
            "sort-playlist-date-newest",
            PlaylistSort::DateAdded(SortDirection::Descending),
        ),
        ("sort-playlist-random", PlaylistSort::Random),
    ] {
        let notice = notice.downgrade();
        let player = player.clone();
        chrome::action(window, name, move || {
            sort_current(player.as_ref(), &notice, sort.clone())
        });
    }
    let action = gio::SimpleAction::new("sort-playlist", Some(glib::VariantTy::STRING));
    let notice = notice.downgrade();
    action.connect_activate(move |_, value| {
        if let Some(sort) = value.and_then(|value| value.str()).and_then(sort) {
            sort_current(player.as_ref(), &notice, sort);
        }
    });
    window.add_action(&action);
}

fn sort_current(player: &dyn Control, notice: &glib::WeakRef<gtk::Label>, sort: PlaylistSort) {
    let state = player.snapshot();
    let Some(tab) = state.tabs.iter().find(|tab| Some(tab.id) == state.active) else {
        if let Some(notice) = notice.upgrade() {
            notice.set_label("No active playlist.");
        }
        return;
    };
    let result = player.sort_playlist_matching(tab.id, tab.revision, sort);
    if let Some(notice) = notice.upgrade() {
        match result {
            Ok(_) => notice.set_label(""),
            Err(error) => notice.set_label(&format!("Could not sort this playlist: {error}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_core::tf::{Context, Program};
    use ddb_plugin_api::{Track, TrackKey};

    #[test]
    fn clipboard_actions_share_the_selection_submenu_instead_of_expanding_edit() {
        let edit = gio::Menu::new();
        append_selection(&edit, true);
        assert_eq!(edit.n_items(), 1);
        let options = edit.item_link(0, "submenu").unwrap();
        assert_eq!(options.n_items(), 3);
        let analysis = options.item_link(2, "section").unwrap();
        assert_eq!(
            analysis
                .item_attribute_value(0, "action", Some(glib::VariantTy::STRING))
                .unwrap()
                .str(),
            Some("win.track-gain-batch"),
        );
        let edits = options.item_link(0, "section").unwrap();
        assert_eq!(edits.n_items(), 2);
        let clipboard = options.item_link(1, "section").unwrap();
        let actions = (0..clipboard.n_items())
            .map(|item| {
                clipboard
                    .item_attribute_value(item, "action", Some(glib::VariantTy::STRING))
                    .unwrap()
                    .get::<String>()
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            actions,
            [
                "win.playlist-copy",
                "win.playlist-paste-before",
                "win.playlist-paste-end"
            ]
        );
        let edit_without_clipboard = gio::Menu::new();
        append_selection(&edit_without_clipboard, false);
        assert_eq!(
            edit_without_clipboard
                .item_link(0, "submenu")
                .unwrap()
                .n_items(),
            1
        );
    }

    #[test]
    fn all_menu_targets_sort_by_real_fields_or_the_original_order() -> std::io::Result<()> {
        let mut track = Track {
            key: TrackKey {
                uri: "track.wav".into(),
                stream: None,
                range: Default::default(),
            },
            sample_rate: None,
            cue: None,
            tags: Default::default(),
        };
        for (key, value) in [
            ("title", "Example"),
            ("artist", "Artist"),
            ("album", "Album"),
            ("track", "2"),
            ("duration_ms", "12100"),
        ] {
            track.tags.insert(key.into(), vec![value.into()]);
        }
        let context = Context {
            track: Some(&track),
            ..Context::default()
        };
        let expected = [
            "Example",
            "Artist | Album | 00002",
            "Album | 00002",
            "00002",
            "000000012100",
        ];
        for ((_, key), expected) in SORTS.into_iter().zip(expected) {
            let Some(PlaylistSort::TitleFormat {
                expression,
                direction,
            }) = sort(key)
            else {
                panic!("missing real sort for {key}");
            };
            assert_eq!(direction, SortDirection::Ascending);
            assert_eq!(
                Program::compile(&expression)?.render(&context)?.text,
                expected
            );
        }
        assert!(matches!(
            sort("original"),
            Some(PlaylistSort::OriginalOrder)
        ));
        assert!(sort("unrecognized").is_none());
        Ok(())
    }
}
