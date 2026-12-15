//! Edit menu commands act on the displayed playlist, not on file-manager selection.
use crate::{chrome, playlist::SelectionEdit};
use ddb_core::{Command, Control, PlaylistSort, SortDirection};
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

pub(crate) fn append_sort(parent: &gio::Menu) {
    let options = gio::Menu::new();
    for (caption, key) in SORTS {
        let item = gio::MenuItem::new(Some(caption), None);
        item.set_action_and_target_value(Some("win.sort-playlist"), Some(&key.to_variant()));
        options.append_item(&item);
    }
    parent.append_submenu(Some("Sort by"), &options);
}

pub(crate) fn install(
    window: &gtk::ApplicationWindow,
    notice: &gtk::Label,
    player: Arc<dyn Control>,
    adjust_selection: impl Fn(SelectionEdit) -> Result<(), String> + 'static,
) {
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
    let action = gio::SimpleAction::new("sort-playlist", Some(glib::VariantTy::STRING));
    let notice = notice.downgrade();
    action.connect_activate(move |_, value| {
        let Some(sort) = value.and_then(|value| value.str()).and_then(sort) else {
            return;
        };
        let Some(tab) = player.snapshot().active else {
            return;
        };
        if player
            .try_command(Command::SortPlaylist { tab, sort })
            .is_err()
        {
            if let Some(notice) = notice.upgrade() {
                notice.set_label("The playlist is busy; try sorting again.");
            }
        }
    });
    window.add_action(&action);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_core::tf::{Context, Program};
    use ddb_plugin_api::{Track, TrackKey};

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
