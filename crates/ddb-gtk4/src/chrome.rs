//! Menu, transport, tabs, and status around the configurable central layout.
use crate::{playlist::TrackLength, DISPLAY_NAME};
use ddb_core::{
    Command, Control, LoopMode, PlaybackStatus, Playhead, SeekTarget, ShuffleMode,
    SleepTimerAction, SleepTimerLimit, SleepTimerRemaining, SleepTimerSpec, Snapshot, StopAfter,
};
use ddb_plugin_api::{Encoding, Entry};
use gtk::{gio, glib, prelude::*};
use std::{cell::Cell, fmt::Write, num::NonZeroU32, rc::Rc, sync::Arc};

const CSS: &str = "
.ddb-menu { padding: 0 2px; border-bottom: 1px solid alpha(currentColor, 0.12); }
.ddb-menu > item { padding: 2px 8px; min-height: 19px; }
.ddb-transport { padding: 2px 5px; }
.ddb-transport button { min-height: 25px; min-width: 26px; padding: 2px; }
.ddb-transport > button:hover:not(:disabled) {
    background-image: none;
    background-color: alpha(currentColor, 0.17);
}
.ddb-transport > button:active:not(:disabled) {
    background-image: none;
    background-color: alpha(currentColor, 0.32);
}
.ddb-transport > button:focus-visible:not(:disabled) {
    outline-style: solid;
    outline-width: 2px;
    outline-color: alpha(currentColor, 0.82);
    outline-offset: -2px;
}
.ddb-transport scale { padding: 0 4px; }
.ddb-tabs { padding: 0 4px; border-bottom: 1px solid alpha(currentColor, 0.18); }
.ddb-tabs .ddb-tab { min-height: 22px; padding: 1px 10px; border-radius: 5px 5px 0 0; }
.ddb-tabs .ddb-tab.active { background: alpha(currentColor, 0.08); }
.ddb-tabs > button { min-height: 22px; min-width: 22px; padding: 1px 4px; }
.ddb-playlist-header { padding: 3px 7px; border-bottom: 1px solid alpha(currentColor, 0.20); }
.ddb-playlist row { padding: 0; }
.ddb-track-cells { padding: 2px 7px; min-height: 21px; }
.ddb-compact .ddb-track-cells { padding: 1px 7px; min-height: 17px; }
.ddb-relaxed .ddb-track-cells { padding: 4px 7px; min-height: 27px; }
.ddb-alternating row:not(:selected) .ddb-track-cells.ddb-odd:not(.ddb-current-track) {
    background: alpha(currentColor, 0.06);
}
.ddb-track-cells.ddb-current-track { background: alpha(currentColor, 0.14); }
.ddb-playlist-group { padding: 3px 7px; }
.ddb-status { padding: 5px 9px; border-top: 1px solid alpha(currentColor, 0.15); }
";

pub fn style(window: &gtk::ApplicationWindow) {
    let provider = gtk::CssProvider::new();
    provider.load_from_data(CSS);
    gtk::style_context_add_provider_for_display(
        &gtk::prelude::WidgetExt::display(window),
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

pub(crate) fn action(window: &gtk::ApplicationWindow, name: &str, callback: impl Fn() + 'static) {
    let action = gio::SimpleAction::new(name, None);
    action.connect_activate(move |_, _| callback());
    window.add_action(&action);
}

fn section(menu: &gio::Menu, actions: &[(&str, &str)]) {
    let part = gio::Menu::new();
    for (label, action) in actions {
        part.append(Some(label), Some(action));
    }
    menu.append_section(None, &part);
}

fn choose(menu: &gio::Menu, label: &str, action: &str, value: &str) {
    let item = gio::MenuItem::new(Some(label), None);
    item.set_action_and_target_value(Some(action), Some(&value.to_variant()));
    menu.append_item(&item);
}

fn stop_after_choice(mode: &str) -> Option<StopAfter> {
    match mode {
        "off" => Some(StopAfter::Off),
        "track" => Some(StopAfter::Track),
        "album" => Some(StopAfter::Album),
        "queue" => Some(StopAfter::Queue),
        _ => None,
    }
}

fn stop_after_key(mode: StopAfter) -> &'static str {
    match mode {
        StopAfter::Off => "off",
        StopAfter::Track => "track",
        StopAfter::Album => "album",
        StopAfter::Queue => "queue",
        StopAfter::Entry(_) => "entry",
    }
}

pub(crate) const REPEAT_OPTIONS: &[(&str, &str)] = &[
    ("Off", "none"),
    ("Track", "track"),
    ("Album", "album"),
    ("Playlist", "playlist"),
];
pub(crate) const SHUFFLE_OPTIONS: &[(&str, &str)] = &[
    ("Off", "none"),
    ("Tracks", "tracks"),
    ("Albums", "albums"),
    ("Folders", "folders"),
    ("Random Tracks", "random-tracks"),
    ("All Playlists", "all-playlists"),
];

pub(crate) fn mode_menu(action: &str, options: &[(&str, &str)]) -> gio::Menu {
    let menu = gio::Menu::new();
    for &(label, value) in options {
        choose(&menu, label, action, value);
    }
    menu
}

fn stop_after_text(mode: StopAfter) -> Option<&'static str> {
    match mode {
        StopAfter::Off => None,
        StopAfter::Track => Some("Stop After Track"),
        StopAfter::Album => Some("Stop After Album"),
        StopAfter::Queue => Some("Stop After Queue"),
        StopAfter::Entry(_) => Some("Stop After Selected Track"),
    }
}

fn repeat_ab_command(player: &dyn Control, marker: char) {
    let snapshot = player.snapshot();
    let head = snapshot.playhead;
    if match marker {
        'A' | 'B' => !head.seekable,
        _ => snapshot
            .playback_controls
            .repeat_ab
            .is_none_or(|range| range.epoch != head.epoch),
    } {
        return;
    }
    let command = match marker {
        'A' => Command::SetRepeatA {
            epoch: head.epoch,
            frame: head.position_frames,
        },
        'B' => Command::SetRepeatB {
            epoch: head.epoch,
            frame: head.position_frames,
        },
        _ => Command::ClearRepeatAB { epoch: head.epoch },
    };
    let _ = player.try_command(command);
}

fn sleep_dialog(parent: &gtk::ApplicationWindow, player: Arc<dyn Control>) {
    let dialog = crate::modal::Modal::new(parent, "Sleep Timer", 340, 250);
    dialog.add_button("Close", gtk::ResponseType::Close);
    dialog.add_button("Start Timer", gtk::ResponseType::Accept);
    let state = player.snapshot().playback_controls.sleep_timer;
    if state.is_some() {
        dialog.add_button("Cancel Active Timer", gtk::ResponseType::Other(1));
    }
    let area = dialog.content_area();
    area.set_spacing(8);
    area.set_margin_start(12);
    area.set_margin_end(12);
    area.set_margin_top(12);
    area.set_margin_bottom(12);
    if let Some(timer) = state {
        let remaining = match timer.remaining {
            SleepTimerRemaining::Seconds(seconds) => clock_text(seconds),
            SleepTimerRemaining::Tracks(tracks) => format!("{tracks} track(s)"),
        };
        area.append(&gtk::Label::new(Some(&format!(
            "Timer remaining: {remaining}"
        ))));
    }
    let count = gtk::SpinButton::with_range(1.0, 1440.0, 1.0);
    count.set_value(30.0);
    count.update_property(&[gtk::accessible::Property::Label("Timer amount")]);
    let unit = gtk::DropDown::from_strings(&["Minutes", "Tracks"]);
    unit.update_property(&[gtk::accessible::Property::Label("Timer unit")]);
    let behavior = gtk::DropDown::from_strings(&["Stop playback", "Pause playback"]);
    behavior.update_property(&[gtk::accessible::Property::Label("Timer action")]);
    area.append(&count);
    area.append(&unit);
    area.append(&behavior);
    let status = gtk::Label::new(None);
    area.append(&status);
    glib::spawn_future_local(async move {
        loop {
            let command = match dialog.run_future().await {
                gtk::ResponseType::Accept => {
                    let Some(count) = NonZeroU32::new(count.value_as_int() as u32) else {
                        continue;
                    };
                    Command::StartSleepTimer(SleepTimerSpec {
                        limit: if unit.selected() == 0 {
                            SleepTimerLimit::Minutes(count)
                        } else {
                            SleepTimerLimit::Tracks(count)
                        },
                        action: if behavior.selected() == 0 {
                            SleepTimerAction::Stop
                        } else {
                            SleepTimerAction::Pause
                        },
                    })
                }
                gtk::ResponseType::Other(1) => Command::CancelSleepTimer,
                _ => break,
            };
            if player.try_command(command).is_ok() {
                break;
            }
            status.set_label("The player is busy. Try again.");
        }
        dialog.destroy();
    });
}

#[allow(dead_code)]
pub fn menu(
    window: &gtk::ApplicationWindow,
    control: &Arc<dyn Control>,
    files: Option<&dyn crate::files::FileControl>,
    recent: Option<&gio::Menu>,
) -> gtk::PopoverMenuBar {
    menu_with_model(window, control, files, recent).0
}

pub(crate) fn menu_with_model(
    window: &gtk::ApplicationWindow,
    control: &Arc<dyn Control>,
    files: Option<&dyn crate::files::FileControl>,
    recent: Option<&gio::Menu>,
) -> (gtk::PopoverMenuBar, gio::Menu) {
    let can_convert = files.is_some_and(|service| service.can_convert());
    let playlist_clipboard = files.is_some();
    let smart_playlists = files.is_some_and(|service| service.can_edit_smart_playlists());
    let legacy_migration = files.is_some_and(|service| service.can_migrate_legacy());
    let blind_comparison = files.and_then(|service| service.abx()).is_some();
    let weak = window.downgrade();
    action(window, "quit-player", move || {
        if let Some(window) = weak.upgrade() {
            if gtk::prelude::WidgetExt::activate_action(&window, "win.exit-player", None).is_err() {
                window.close();
            }
        }
    });
    for (name, cmd) in [
        ("undo-playlist", Command::Undo),
        ("redo-playlist", Command::Redo),
        ("play-pause", Command::Toggle),
        ("play", Command::Play),
        ("pause", Command::Pause),
        ("stop", Command::Stop),
        ("previous", Command::Prev),
        ("next", Command::Next),
    ] {
        let player = control.clone();
        action(window, name, move || {
            let _ = player.try_command(cmd.clone());
        });
    }
    let player = control.clone();
    let choose_repeat = gio::SimpleAction::new_stateful(
        "repeat",
        Some(glib::VariantTy::STRING),
        &"none".to_variant(),
    );
    choose_repeat.connect_activate(move |action, value| {
        let Some(value) = value.and_then(|arg| arg.str()) else {
            return;
        };
        let mode = match value {
            "none" => LoopMode::None,
            "track" => LoopMode::Track,
            "album" => LoopMode::Album,
            "playlist" => LoopMode::Playlist,
            _ => return,
        };
        if player.try_command(Command::SetLoop(mode)).is_ok() {
            action.set_state(&value.to_variant());
        }
    });
    window.add_action(&choose_repeat);
    let shuffle_player = control.clone();
    let choose_shuffle = gio::SimpleAction::new_stateful(
        "shuffle",
        Some(glib::VariantTy::STRING),
        &"none".to_variant(),
    );
    choose_shuffle.connect_activate(move |action, value| {
        let Some(value) = value.and_then(|arg| arg.str()) else {
            return;
        };
        let mode = match value {
            "none" => ShuffleMode::None,
            "tracks" => ShuffleMode::Tracks,
            "albums" => ShuffleMode::Albums,
            "folders" => ShuffleMode::Folders,
            "random-tracks" => ShuffleMode::RandomTracks,
            "all-playlists" => ShuffleMode::AllPlaylists,
            _ => return,
        };
        if shuffle_player
            .try_command(Command::SetShuffle(mode))
            .is_ok()
        {
            action.set_state(&value.to_variant());
        }
    });
    window.add_action(&choose_shuffle);
    let stop_player = control.clone();
    let choose_stop = gio::SimpleAction::new_stateful(
        "stop-after",
        Some(glib::VariantTy::STRING),
        &"off".to_variant(),
    );
    choose_stop.connect_activate(move |action, value| {
        let Some(mode) = value
            .and_then(|value| value.str())
            .and_then(stop_after_choice)
        else {
            return;
        };
        if stop_player.try_command(Command::SetStopAfter(mode)).is_ok() {
            action.set_state(&stop_after_key(mode).to_variant());
        }
    });
    window.add_action(&choose_stop);
    let follows =
        gio::SimpleAction::new_stateful("playback-follows-cursor", None, &false.to_variant());
    let player = control.clone();
    follows.connect_activate(move |_, _| {
        let follows = player.snapshot().playback_controls.follows_cursor;
        let _ = player.try_command(Command::SetPlaybackFollowsCursor(!follows));
    });
    window.add_action(&follows);
    let player = control.clone();
    action(window, "stop-after-selected", move || {
        let state = player.snapshot();
        if let Some(entry) = state
            .tabs
            .iter()
            .find(|tab| Some(tab.id) == state.active)
            .filter(|tab| tab.selected.len() == 1)
            .and_then(|tab| tab.selected.first())
            .copied()
        {
            let _ = player.try_command(Command::SetStopAfter(StopAfter::Entry(entry)));
        }
    });
    for (name, marker) in [
        ("repeat-set-a", 'A'),
        ("repeat-set-b", 'B'),
        ("repeat-clear-ab", 'C'),
    ] {
        let player = control.clone();
        action(window, name, move || {
            repeat_ab_command(player.as_ref(), marker)
        });
    }
    let parent = window.downgrade();
    let player = control.clone();
    action(window, "sleep-timer", move || {
        if let Some(parent) = parent.upgrade() {
            sleep_dialog(&parent, player.clone());
        }
    });
    let weak = window.downgrade();
    action(window, "about-player", move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        show_about_dialog(&window);
    });
    if let Some(app) = window.application() {
        for (name, accel) in [
            ("undo-playlist", "<Control>z"),
            ("redo-playlist", "<Control><Shift>z"),
            ("quit-player", "<Control>q"),
        ] {
            app.set_accels_for_action(&format!("win.{name}"), &[accel]);
        }
    }
    let file = gio::Menu::new();
    section(
        &file,
        &[
            ("Open File(s)…", "win.open-media"),
            ("Add files…", "win.add-files"),
            ("Add folder…", "win.add-folder"),
            ("Open playlist…", "win.open-playlist"),
        ],
    );
    section(
        &file,
        &[
            ("New playlist", "win.new-playlist"),
            ("Save playlist", "win.save-playlist"),
            ("Save playlist as…", "win.save-playlist-as"),
            ("Close playlist", "win.close-playlist"),
        ],
    );
    if let Some(recent) = recent {
        file.append_submenu(Some("Recent Playlists"), recent);
    }
    if window.lookup_action("relocate-playlist").is_some() {
        section(&file, &[("Relocate…", "win.relocate-playlist")]);
    }
    if smart_playlists {
        section(
            &file,
            &[
                ("New Smart Playlist…", "win.new-smart-playlist"),
                ("Edit Current Smart Playlist…", "win.edit-smart-playlist"),
                ("Rescan Media Library", "win.rescan-smart-library"),
            ],
        );
    }
    if legacy_migration {
        section(&file, &[("Import from DeaDBeeF…", "win.legacy-migration")]);
    }
    section(&file, &[("Exit", "win.quit-player")]);
    let edit = gio::Menu::new();
    section(
        &edit,
        &[
            ("Undo", "win.undo-playlist"),
            ("Redo", "win.redo-playlist"),
            ("Find…", "win.find-playlist-legacy"),
        ],
    );
    section(
        &edit,
        &[
            ("Clear Playlist…", "win.clear-playlist"),
            ("Select All", "win.playlist-select-all"),
            ("Deselect All", "win.playlist-deselect-all"),
            ("Invert Selection", "win.playlist-invert-selection"),
        ],
    );
    crate::playlist_edit::append_selection(&edit, playlist_clipboard);
    crate::playlist_edit::append_sort(&edit);
    let replaygain = files.map(|service| {
        let rg = gio::Menu::new();
        for (name, label, _) in crate::release_ui::RG_ACTIONS {
            rg.append(Some(label), Some(&format!("win.{name}")));
        }
        if service.can_edit_legacy_replaygain() {
            let legacy = gio::Menu::new();
            section(
                &legacy,
                &[
                    (
                        crate::track_gain_batch::SCAN_UNSCANNED,
                        "win.legacy-scan-unscanned",
                    ),
                    (
                        crate::track_gain_batch::REMOVE_INFORMATION,
                        "win.legacy-remove-replaygain",
                    ),
                ],
            );
            rg.append_submenu(Some("Legacy commands"), &legacy);
        }
        edit.append_submenu(Some("ReplayGain"), &rg);
        section(
            &edit,
            &[
                ("Fill Tags from Filename…", "win.fill-tags"),
                ("Rename / Move Files…", "win.rename-move"),
            ],
        );
        rg
    });
    let track_actions = gio::Menu::new();
    track_actions.append(Some("Track Properties…"), Some("win.track-properties"));
    track_actions.append(Some("Track Spectrogram…"), Some("win.track-spectrogram"));
    let convert_menu = can_convert.then(|| {
        let convert = gio::Menu::new();
        convert.append(Some("Choose format…"), Some("win.convert-selection"));
        convert.append(Some("WAV (classic)…"), Some("win.convert-wav-classic"));
        track_actions.append_submenu(Some("Convert"), &convert);
        convert
    });
    if blind_comparison {
        track_actions.append(Some("Blind Comparison…"), Some("win.blind-comparison"));
    }
    track_actions.append(Some("Preferences…"), Some("win.preferences"));
    edit.append_section(None, &track_actions);
    section(
        &edit,
        &[(crate::trash::MENU_LABEL, "win.move-files-to-trash")],
    );
    let view = gio::Menu::new();
    section(
        &view,
        &[
            ("GNOME Adwaita UI", "win.toggle-modern-ui"),
            ("Dark Appearance", "win.toggle-adwaita-theme"),
            ("Status Bar", "win.toggle-status-bar"),
            ("Group playlist", "win.group-playlist"),
            ("Design Mode", "win.design-mode"),
            ("Last Played…", "win.last-played"),
            ("Playback Queue…", "win.playback-queue"),
            ("Log…", "win.view-log"),
        ],
    );
    if files.is_some() {
        section(
            &view,
            &[("Apply Grouping Template…", "win.playlist-named-grouping")],
        );
    }
    if window.lookup_action("equalizer").is_some() {
        section(&view, &[("Equalizer…", "win.equalizer")]);
    }
    let layout = gio::Menu::new();
    for (label, value) in [
        ("Classic", "classic"),
        ("Compact", "compact"),
        ("Media Library", "library"),
        ("Audiophile", "audiophile"),
        ("Minimal", "minimal"),
    ] {
        choose(&layout, label, "win.layout-preset", value);
    }
    view.append_submenu(Some("Layouts"), &layout);
    section(
        &view,
        &[
            ("Layout Quick Setup…", "win.layout-quick-setup"),
            ("Open Layout…", "win.open-layout"),
            ("Export Layout…", "win.export-layout"),
            ("Reset to Classic…", "win.layout-reset-classic"),
        ],
    );
    let playback = gio::Menu::new();
    section(
        &playback,
        &[
            ("Play", "win.play"),
            ("Pause", "win.pause"),
            ("Stop", "win.stop"),
            ("Previous", "win.previous"),
            ("Next", "win.next"),
        ],
    );
    playback.append_submenu(Some("Repeat"), &mode_menu("win.repeat", REPEAT_OPTIONS));
    playback.append_submenu(Some("Shuffle"), &mode_menu("win.shuffle", SHUFFLE_OPTIONS));
    if files.is_some() {
        section(&playback, &[("DSP Rack Presets…", "win.named-dsp-racks")]);
    }
    let repeat_ab = gio::Menu::new();
    section(
        &repeat_ab,
        &[
            ("Set Point A", "win.repeat-set-a"),
            ("Set Point B", "win.repeat-set-b"),
            ("Clear A–B", "win.repeat-clear-ab"),
        ],
    );
    playback.append_submenu(Some("A–B Repeat"), &repeat_ab);
    section(
        &playback,
        &[
            ("Scroll follows playback", "win.scroll-follows-playback"),
            ("Cursor follows playback", "win.cursor-follows-playback"),
            ("Playback follows cursor", "win.playback-follows-cursor"),
            ("Sleep Timer…", "win.sleep-timer"),
        ],
    );
    let stop_after = gio::Menu::new();
    for (label, value) in [
        ("Off", "off"),
        ("Current track", "track"),
        ("Current album", "album"),
        ("End of queue", "queue"),
    ] {
        choose(&stop_after, label, "win.stop-after", value);
    }
    stop_after.append(Some("Selected track"), Some("win.stop-after-selected"));
    playback.append_submenu(Some("Stop After"), &stop_after);
    section(
        &playback,
        &[("Jump to current track", "win.jump-to-current-track")],
    );
    let bookmarks = gio::Menu::new();
    section(
        &bookmarks,
        &[
            ("Set Bookmark Here", "win.bookmark-set"),
            ("Resume From Bookmark", "win.bookmark-resume"),
            ("Clear Bookmark…", "win.bookmark-clear"),
        ],
    );
    playback.append_submenu(Some("Bookmarks"), &bookmarks);
    let help = gio::Menu::new();
    help.append(
        Some(&format!("About {DISPLAY_NAME}")),
        Some("win.about-player"),
    );
    let menus = gio::Menu::new();
    for (label, menu) in [
        ("File", file),
        ("Edit", edit),
        ("View", view),
        ("Playback", playback),
        ("Help", help),
    ] {
        menus.append_submenu(Some(label), &menu);
    }
    let bar = gtk::PopoverMenuBar::from_model(Some(&menus));
    bar.add_css_class("ddb-menu");

    // Clean, concise GNOME HIG Primary Menu for Adwaita mode
    let modern_primary = gio::Menu::new();
    section(
        &modern_primary,
        &[
            ("Open File(s)…", "win.open-media"),
            ("Add Files…", "win.add-files"),
            ("Add Folder…", "win.add-folder"),
            ("Save Playlist", "win.save-playlist"),
            ("Save Playlist As…", "win.save-playlist-as"),
        ],
    );
    if let Some(recent) = recent {
        modern_primary.append_submenu(Some("Recent Playlists"), recent);
    }
    let pl_sub = gio::Menu::new();
    section(
        &pl_sub,
        &[
            ("Find…", "win.find-playlist-legacy"),
            ("Undo", "win.undo-playlist"),
            ("Redo", "win.redo-playlist"),
        ],
    );
    section(&pl_sub, &[("Group Playlist", "win.group-playlist")]);
    if files.is_some() {
        section(&pl_sub, &[("Apply Grouping Template…", "win.playlist-named-grouping")]);
    }
    crate::playlist_edit::append_sort(&pl_sub);
    section(&pl_sub, &[("Clear Playlist…", "win.clear-playlist")]);
    section(&pl_sub, &[("Close Playlist", "win.close-playlist")]);
    if window.lookup_action("relocate-playlist").is_some() {
        section(&pl_sub, &[("Relocate…", "win.relocate-playlist")]);
    }
    if smart_playlists {
        section(&pl_sub, &[("Rescan Media Library", "win.rescan-smart-library")]);
    }
    let pb_sub = gio::Menu::new();
    pb_sub.append_submenu(Some("Stop After"), &stop_after);
    pb_sub.append_submenu(Some("A–B Repeat"), &repeat_ab);
    pb_sub.append_submenu(Some("Bookmarks"), &bookmarks);
    section(
        &pb_sub,
        &[
            ("Sleep Timer…", "win.sleep-timer"),
            ("Jump to Current Track", "win.jump-to-current-track"),
            ("Playback Follows Cursor", "win.playback-follows-cursor"),
        ],
    );
    let tools_sub = gio::Menu::new();
    section(
        &tools_sub,
        &[
            ("Track Properties…", "win.track-properties"),
            ("Track Spectrogram…", "win.track-spectrogram"),
        ],
    );
    if files.is_some() {
        section(&tools_sub, &[("DSP Rack Presets…", "win.named-dsp-racks")]);
    }
    if let Some(ref rg) = replaygain {
        tools_sub.append_submenu(Some("ReplayGain"), rg);
    }
    if let Some(ref conv) = convert_menu {
        tools_sub.append_submenu(Some("Convert"), conv);
    }
    if blind_comparison {
        section(&tools_sub, &[("Blind Comparison…", "win.blind-comparison")]);
    }
    section(&tools_sub, &[("Log…", "win.view-log")]);

    let sub_section = gio::Menu::new();
    sub_section.append_submenu(Some("Playlist"), &pl_sub);
    sub_section.append_submenu(Some("Playback"), &pb_sub);
    sub_section.append_submenu(Some("Tools"), &tools_sub);
    let theme_sub = gio::Menu::new();
    theme_sub.append(Some("System"), Some("win.set-adwaita-scheme::auto"));
    theme_sub.append(Some("Light"), Some("win.set-adwaita-scheme::light"));
    theme_sub.append(Some("Dark"), Some("win.set-adwaita-scheme::dark"));
    sub_section.append_submenu(Some("Appearance"), &theme_sub);
    modern_primary.append_section(None, &sub_section);

    let app_section = gio::Menu::new();
    app_section.append(Some("Preferences…"), Some("win.preferences"));
    if window.lookup_action("shortcuts").is_some() {
        app_section.append(Some("Keyboard Shortcuts"), Some("win.shortcuts"));
    }
    app_section.append(Some("Switch to Classic UI"), Some("win.switch-to-classic-ui"));
    app_section.append(Some(&format!("About {DISPLAY_NAME}")), Some("win.about-player"));
    app_section.append(Some("Quit"), Some("win.quit-player"));
    modern_primary.append_section(None, &app_section);
    (bar, modern_primary)
}

fn show_about_dialog(parent: &gtk::ApplicationWindow) {
    let sheet = crate::overlay_dialog::Sheet::new(
        parent,
        &format!("About {DISPLAY_NAME}"),
        356,
        396,
        false,
    );
    sheet.set_header_title_widget(Some(&gtk::Box::new(gtk::Orientation::Horizontal, 0)));

    let root = gtk::Box::new(gtk::Orientation::Vertical, 10);
    root.set_margin_top(6);
    root.set_margin_bottom(16);
    root.set_margin_start(16);
    root.set_margin_end(16);
    root.set_halign(gtk::Align::Fill);

    let icon_wrap = gtk::Box::new(gtk::Orientation::Vertical, 0);
    icon_wrap.add_css_class("ddb-about-icon");
    icon_wrap.set_halign(gtk::Align::Center);
    let icon = gtk::Image::from_icon_name("audio-x-generic-symbolic");
    icon.set_pixel_size(34);
    icon.set_halign(gtk::Align::Center);
    icon.set_valign(gtk::Align::Center);
    icon.set_vexpand(true);
    icon_wrap.append(&icon);

    let title = gtk::Label::new(Some(DISPLAY_NAME));
    title.add_css_class("ddb-title-1");
    title.set_halign(gtk::Align::Center);

    let subtitle = gtk::Label::new(Some("A modular music player for Linux"));
    subtitle.add_css_class("dim-label");
    subtitle.set_halign(gtk::Align::Center);

    let version = gtk::Label::new(Some(env!("CARGO_PKG_VERSION")));
    version.add_css_class("ddb-about-version");
    version.set_halign(gtk::Align::Center);

    let card = gtk::Box::new(gtk::Orientation::Vertical, 6);
    card.add_css_class("ddb-pref-card");
    card.set_margin_top(6);
    for (key, value) in [
        ("Interface", "GTK4 (Adwaita styling)"),
        ("Audio Engine", "Rust modular PCM & DSD"),
        ("License", "GPL-2.0 / LGPL-2.1"),
    ] {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let k = gtk::Label::builder().label(key).xalign(0.0).hexpand(true).build();
        k.add_css_class("dim-label");
        let v = gtk::Label::builder().label(value).xalign(1.0).build();
        row.append(&k);
        row.append(&v);
        card.append(&row);
    }

    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    footer.set_halign(gtk::Align::End);
    footer.set_margin_top(4);
    if parent.lookup_action("shortcuts").is_some() {
        let shortcuts_btn = gtk::Button::with_label("Keyboard Shortcuts");
        shortcuts_btn.add_css_class("ddb-pill-btn");
        let weak_parent = parent.downgrade();
        let weak_dlg = sheet.downgrade();
        shortcuts_btn.connect_clicked(move |_| {
            if let Some(d) = weak_dlg.upgrade() {
                d.close();
            }
            if let Some(p) = weak_parent.upgrade() {
                let _ = gtk::prelude::WidgetExt::activate_action(&p, "win.shortcuts", None);
            }
        });
        footer.append(&shortcuts_btn);
    }
    let close_btn = gtk::Button::with_label("Close");
    close_btn.add_css_class("ddb-pill-primary");
    let weak_dlg = sheet.downgrade();
    close_btn.connect_clicked(move |_| {
        if let Some(d) = weak_dlg.upgrade() {
            d.close();
        }
    });
    footer.append(&close_btn);

    let weak_dlg = sheet.downgrade();
    sheet.on_escape(move || {
        if let Some(d) = weak_dlg.upgrade() {
            d.close();
        }
    });

    root.append(&icon_wrap);
    root.append(&title);
    root.append(&subtitle);
    root.append(&version);
    root.append(&card);
    root.append(&footer);

    sheet.set_child(Some(&root));
    sheet.present();
    sheet.focus_widget(&close_btn);
}

fn icon_button(icon: &str, label: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(icon);
    button.add_css_class("flat");
    button.set_tooltip_text(Some(label));
    button.update_property(&[gtk::accessible::Property::Label(label)]);
    button
}

pub fn playback_buttons(player: &Arc<dyn Control>, bar: &gtk::Box) {
    for (icon, label, command) in [
        ("media-playback-stop-symbolic", "Stop", Command::Stop),
        ("media-playback-start-symbolic", "Play", Command::Play),
        ("media-playback-pause-symbolic", "Pause", Command::Pause),
        (
            "media-skip-backward-symbolic",
            "Previous track",
            Command::Prev,
        ),
        ("media-skip-forward-symbolic", "Next track", Command::Next),
    ] {
        let player = player.clone();
        let button = icon_button(icon, label);
        button.connect_clicked(move |_| {
            let _ = player.try_command(command.clone());
        });
        bar.append(&button);
    }
}

pub struct Transport {
    pub widget: gtk::Box,
    seek: gtk::Scale,
    markers: Cell<Option<(u64, u64, Option<u64>)>>,
    repeat: gtk::MenuButton,
    shuffle: gtk::MenuButton,
    clear_repeat_ab: gtk::Button,
    volume: gtk::Scale,
    time: gtk::Label,
    updating: Rc<Cell<bool>>,
}

impl Transport {
    pub fn new(player: Arc<dyn Control>) -> Self {
        let widget = gtk::Box::new(gtk::Orientation::Horizontal, 3);
        widget.add_css_class("ddb-transport");
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 3);
        buttons.set_halign(gtk::Align::Start);
        let sliders = gtk::Box::new(gtk::Orientation::Horizontal, 3);
        sliders.set_hexpand(true);
        widget.append(&buttons);
        widget.append(&sliders);
        widget.add_tick_callback(|toolbar, _| {
            let width = toolbar.allocated_width();
            if width > 0 {
                let orientation = if width < 760 {
                    gtk::Orientation::Vertical
                } else {
                    gtk::Orientation::Horizontal
                };
                if toolbar.orientation() != orientation {
                    toolbar.set_orientation(orientation);
                }
            }
            glib::ControlFlow::Continue
        });
        playback_buttons(&player, &buttons);
        let repeat = gtk::MenuButton::builder()
            .icon_name("media-playlist-repeat-symbolic")
            .tooltip_text("Repeat")
            .menu_model(&mode_menu("win.repeat", REPEAT_OPTIONS))
            .build();
        let shuffle = gtk::MenuButton::builder()
            .icon_name("media-playlist-shuffle-symbolic")
            .tooltip_text("Shuffle")
            .menu_model(&mode_menu("win.shuffle", SHUFFLE_OPTIONS))
            .build();
        buttons.append(&repeat);
        buttons.append(&shuffle);
        let repeat_button = |label: &str, action: &str, tip: &str| {
            let button = gtk::Button::builder()
                .label(label)
                .action_name(action)
                .tooltip_text(tip)
                .build();
            button.update_property(&[gtk::accessible::Property::Label(tip)]);
            button
        };
        for (label, action, tip) in [
            ("A", "win.repeat-set-a", "Set A–B start"),
            ("B", "win.repeat-set-b", "Set A–B end"),
        ] {
            buttons.append(&repeat_button(label, action, tip));
        }
        let clear_repeat_ab = repeat_button("×", "win.repeat-clear-ab", "Clear A–B repeat");
        clear_repeat_ab.set_sensitive(false);
        buttons.append(&clear_repeat_ab);
        let seek = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.001);
        seek.add_css_class(crate::appearance::palette::SEEK_BAR_CLASS);
        seek.update_property(&[gtk::accessible::Property::Label("Seek position")]);
        seek.set_draw_value(false);
        seek.set_hexpand(true);
        let time = gtk::Label::builder().label("0:00").width_chars(10).build();
        time.add_css_class("numeric");
        let speaker = gtk::Image::from_icon_name("audio-volume-high-symbolic");
        let volume = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 100.0, 1.0);
        volume.add_css_class(crate::appearance::palette::VOLUME_BAR_CLASS);
        volume.update_property(&[gtk::accessible::Property::Label("Volume")]);
        volume.set_draw_value(false);
        volume.set_width_request(86);
        volume.set_margin_end(6);
        for child in [
            seek.clone().upcast::<gtk::Widget>(),
            time.clone().upcast(),
            speaker.upcast(),
            volume.clone().upcast(),
        ] {
            sliders.append(&child);
        }
        let updating = Rc::new(Cell::new(false));
        let in_update = updating.clone();
        let controller = player.clone();
        seek.connect_value_changed(move |slider| {
            if in_update.get() {
                return;
            }
            let head = controller.snapshot().playhead;
            if head.seekable {
                if let Some(length) = head.length_frames {
                    let target =
                        SeekTarget::AbsoluteFrames((slider.value() * length as f64).round() as u64);
                    let _ = controller.try_command(Command::Seek {
                        epoch: head.epoch,
                        target,
                    });
                }
            }
        });
        let volume_update = updating.clone();
        volume.connect_value_changed(move |slider| {
            if !volume_update.get() && player.snapshot().playhead.volume_writable {
                let _ = player
                    .try_command(Command::SetGain(ddb_dsp::percent_to_linear(slider.value())));
            }
        });
        Self {
            widget,
            seek,
            markers: Cell::new(None),
            repeat,
            shuffle,
            clear_repeat_ab,
            volume,
            time,
            updating,
        }
    }

    pub fn refresh(&self, state: &Snapshot) {
        let playback = crate::model::PlaybackControlsView::from(state);
        let head = playback.playhead;
        let range = playback
            .controls
            .repeat_ab
            .filter(|range| range.epoch == head.epoch);
        self.clear_repeat_ab.set_sensitive(range.is_some());
        let markers = head
            .length_frames
            .filter(|length| *length > 0)
            .zip(range)
            .map(|(length, range)| (length, range.a, range.b));
        if self.markers.replace(markers) != markers {
            self.seek.clear_marks();
            if let Some((length, a, b)) = markers {
                self.seek.add_mark(
                    a as f64 / length as f64,
                    gtk::PositionType::Bottom,
                    Some("A"),
                );
                if let Some(b) = b {
                    self.seek.add_mark(
                        b as f64 / length as f64,
                        gtk::PositionType::Bottom,
                        Some("B"),
                    );
                }
            }
        }
        for (button, active) in [
            (&self.repeat, playback.repeat != LoopMode::None),
            (&self.shuffle, playback.shuffle != ShuffleMode::None),
        ] {
            if active {
                button.add_css_class("suggested-action");
            } else {
                button.remove_css_class("suggested-action");
            }
        }
        self.updating.set(true);
        self.seek.set_sensitive(head.seekable);
        self.seek.set_value(
            head.length_frames
                .filter(|&frames| frames > 0)
                .map_or(0.0, |frames| head.position_frames as f64 / frames as f64),
        );
        self.volume.set_sensitive(head.volume_writable);
        self.volume
            .set_value(ddb_dsp::linear_to_percent(head.linear_gain));
        self.volume.set_tooltip_text(Some(if head.volume_writable {
            "Volume"
        } else {
            "This output does not allow volume changes"
        }));
        self.updating.set(false);
        let unit = u64::from(head.rate_hz.max(1));
        let used = clock_text(head.position_frames / unit);
        if let Some(total) = head.length_frames {
            self.time
                .set_label(&format!("{used} / {}", clock_text(total / unit)));
        } else {
            self.time.set_label(&used);
        }
    }
}

pub fn reflect_modes(window: &gtk::ApplicationWindow, snapshot: &Snapshot) {
    let playback = crate::model::PlaybackControlsView::from(snapshot);
    if let Some(action) = window
        .lookup_action("playback-follows-cursor")
        .and_downcast::<gio::SimpleAction>()
    {
        action.set_state(&playback.controls.follows_cursor.to_variant());
    }
    let range = playback
        .controls
        .repeat_ab
        .filter(|r| r.epoch == playback.playhead.epoch);
    let single_selected = snapshot
        .tabs
        .iter()
        .any(|tab| Some(tab.id) == snapshot.active && tab.selected.len() == 1);
    let status = playback.playhead.status;
    let has_tracks = snapshot
        .tabs
        .iter()
        .any(|tab| Some(tab.id) == snapshot.active && !tab.entries.is_empty());
    let seekable = playback.playhead.seekable;
    for (name, enabled) in [
        ("play", has_tracks || playback.playhead.entry.is_some()),
        (
            "pause",
            matches!(status, PlaybackStatus::Playing | PlaybackStatus::Buffering),
        ),
        ("stop", status != PlaybackStatus::Stopped),
        ("previous", has_tracks || playback.playhead.entry.is_some()),
        ("next", has_tracks || !snapshot.queue.is_empty()),
        ("seek-minus-5", seekable),
        ("seek-plus-5", seekable),
        ("seek-minus-30", seekable),
        ("seek-plus-30", seekable),
        ("seek-minus-60", seekable),
        ("seek-plus-60", seekable),
        ("repeat-set-a", playback.playhead.seekable),
        (
            "repeat-set-b",
            playback.playhead.seekable
                && range.is_some_and(|r| playback.playhead.position_frames > r.a),
        ),
        ("repeat-clear-ab", range.is_some()),
        ("stop-after-selected", single_selected),
    ] {
        if let Some(action) = window
            .lookup_action(name)
            .and_downcast::<gio::SimpleAction>()
        {
            action.set_enabled(enabled);
        }
    }
    for (name, value) in [
        (
            "repeat",
            match snapshot.loop_mode {
                LoopMode::None => "none",
                LoopMode::Track => "track",
                LoopMode::Album => "album",
                LoopMode::Playlist => "playlist",
            },
        ),
        (
            "shuffle",
            match snapshot.shuffle {
                ShuffleMode::None => "none",
                ShuffleMode::Tracks => "tracks",
                ShuffleMode::Albums => "albums",
                ShuffleMode::Folders => "folders",
                ShuffleMode::RandomTracks => "random-tracks",
                ShuffleMode::AllPlaylists => "all-playlists",
            },
        ),
        ("stop-after", stop_after_key(snapshot.stop_after)),
    ] {
        if let Some(action) = window
            .lookup_action(name)
            .and_downcast::<gio::SimpleAction>()
        {
            action.set_state(&value.to_variant());
        }
    }
}

pub(crate) fn tabs(context: &Rc<crate::tab_context::TabContext>) -> (gtk::Box, gtk::Box) {
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    bar.add_css_class("ddb-tabs");
    let tabs = gtk::Box::new(gtk::Orientation::Horizontal, 1);
    // The blank hit area consumes only spare viewport width. It does not
    // intercept input over a clipped tab or over the horizontal scrollbar.
    let contents = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    let blank = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    blank.set_hexpand(true);
    blank.set_can_target(true);
    contents.append(&tabs);
    contents.append(&blank);
    context.attach(&blank, None, false);
    let scroll = gtk::ScrolledWindow::builder()
        .hexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Automatic)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .child(&contents)
        .build();
    bar.append(&scroll);
    let add = icon_button("list-add-symbolic", "New playlist");
    add.add_css_class(crate::appearance::tabs_palette::ADD_TAB_CLASS);
    add.set_action_name(Some("win.new-playlist"));
    // The plus button remains reachable when all viewport space is occupied.
    context.attach(&add, None, true);
    bar.append(&add);
    (bar, tabs)
}

pub(crate) fn playback_flags(snapshot: &Snapshot) -> String {
    let playback = crate::model::PlaybackControlsView::from(snapshot);
    let mut statuses = Vec::new();
    if let Some(status) = stop_after_text(playback.stop_after) {
        statuses.push(status.to_owned());
    }
    if let Some(timer) = playback.controls.sleep_timer {
        let remaining = match timer.remaining {
            SleepTimerRemaining::Seconds(seconds) => clock_text(seconds),
            SleepTimerRemaining::Tracks(tracks) => format!("{tracks} track(s)"),
        };
        statuses.push(format!("Sleep: {remaining}"));
    }
    statuses.join(" | ")
}

pub fn status_name(status: PlaybackStatus) -> &'static str {
    match status {
        PlaybackStatus::Stopped => "Stopped",
        PlaybackStatus::Playing => "Playing",
        PlaybackStatus::Paused => "Paused",
        PlaybackStatus::Buffering => "Buffering",
    }
}

pub fn playback_status(head: &Playhead) -> String {
    let mut text = status_name(head.status).to_owned();
    if head.entry.is_none() || head.status == PlaybackStatus::Stopped {
        return text;
    }
    let format = head
        .source_format
        .filter(|format| format.validate().is_ok());
    if let Some(format) = format {
        if let Some(codec) = head.source_codec {
            _ = write!(text, " | {}", codec.label());
        }
        if let Some(kbps) = head.source_file_kbps {
            _ = write!(text, " | {kbps} kb/s file avg");
        }
        match format.encoding {
            Encoding::S32 { valid_bits } => _ = write!(text, " | {valid_bits}-bit PCM"),
            Encoding::F32 => text.push_str(" | Float PCM (decoded)"),
            Encoding::DsdMsb => text.push_str(" | DSD"),
        }
    }
    // The playback rate is the timebase used by position, not the hardware rate.
    match (format.map(|format| format.rate), head.rate_hz) {
        (Some(source), 0) => _ = write!(text, " | {source} Hz source"),
        (Some(source), playback) if source != playback => {
            _ = write!(text, " | {source} Hz source → {playback} Hz playback");
        }
        (_, playback) if playback != 0 => _ = write!(text, " | {playback} Hz"),
        _ => {}
    }
    if let Some(format) = format {
        match format.channels {
            1 => text.push_str(" | mono"),
            2 => text.push_str(" | stereo"),
            count => _ = write!(text, " | {count} ch"),
        }
    }
    if head.rate_hz != 0 {
        let rate = u64::from(head.rate_hz);
        _ = write!(text, " | {}", clock_text(head.position_frames / rate));
        if let Some(length) = head.length_frames {
            _ = write!(text, " / {}", clock_text(length / rate));
        }
    }
    text
}

pub(crate) fn format_quality_badge(head: &Playhead) -> Option<String> {
    if head.entry.is_none() || head.status == PlaybackStatus::Stopped {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    let format = head
        .source_format
        .filter(|format| format.validate().is_ok());
    if let Some(codec) = head.source_codec {
        parts.push(codec.label().to_owned());
    }
    if let Some(format) = format {
        match format.encoding {
            Encoding::S32 { valid_bits } => {
                if parts.is_empty() {
                    parts.push("PCM".into());
                }
                parts.push(format!("{valid_bits}-bit"));
            }
            Encoding::F32 => {
                if let Some(kbps) = head.source_file_kbps.filter(|&k| k > 0) {
                    parts.push(format!("{kbps} kbps"));
                } else {
                    if parts.is_empty() {
                        parts.push("PCM".into());
                    }
                    parts.push("Float".into());
                }
            }
            Encoding::DsdMsb => {
                if parts.is_empty() {
                    parts.push("DSD".into());
                }
            }
        }
    } else if let Some(kbps) = head.source_file_kbps.filter(|&k| k > 0) {
        parts.push(format!("{kbps} kbps"));
    }
    let rate = format
        .map(|f| f.rate)
        .filter(|&r| r > 0)
        .unwrap_or(head.rate_hz);
    if rate >= 1_000_000 {
        parts.push(format!("{:.1} MHz", f64::from(rate) / 1_000_000.0));
    } else if rate > 0 {
        if rate % 1000 == 0 {
            parts.push(format!("{} kHz", rate / 1000));
        } else {
            parts.push(format!("{:.1} kHz", f64::from(rate) / 1000.0));
        }
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

pub fn clock_text(seconds: u64) -> String {
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}

fn track_summary(entries: &[Entry], length: &TrackLength) -> String {
    let count = entries.len();
    let mut known = 0;
    let mut millisecond = 0_u128;
    for entry in entries {
        if let Some(duration) = length.millis(&entry.track) {
            known += 1;
            millisecond += u128::from(duration);
        }
    }
    let secs = (millisecond + 500) / 1000;
    let tracks = track_count(count);
    let time = format!("{}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60);
    let scope = if known == count {
        "total playtime"
    } else {
        "known playtime"
    };
    format!("{tracks} | {time} {scope}")
}

fn track_count(count: usize) -> String {
    if count == 1 {
        "1 track".into()
    } else {
        format!("{count} tracks")
    }
}

pub fn track_totals(model: &crate::model::PlaylistModel, label: &gtk::Label) {
    let weak = label.downgrade();
    let sequence = Rc::new(Cell::new(0_u64));
    let length = TrackLength::new();
    model.connect_items_changed(move |model, _, _, _| {
        let Some(label) = weak.upgrade() else {
            return;
        };
        let current = sequence.get().wrapping_add(1);
        sequence.set(current);
        let data = model.snapshot();
        let weak = label.downgrade();
        let sequence = sequence.clone();
        let length = length.clone();
        label.set_label(&track_count(data.entries.len()));
        glib::MainContext::default().spawn_local(async move {
            let summary = gio::spawn_blocking(move || track_summary(&data.entries, &length)).await;
            if sequence.get() == current {
                if let (Some(label), Ok(summary)) = (weak.upgrade(), summary) {
                    label.set_label(&summary);
                }
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_core::tf::{Context, Program};
    use ddb_plugin_api::{EntryId, Format, Track, TrackKey, TrackRange};
    use std::collections::BTreeMap;

    fn row(id: u64, range: TrackRange, tags: &[(&str, &str)]) -> Entry {
        Entry {
            id: EntryId(id),
            track: Arc::new(Track {
                key: TrackKey {
                    uri: format!("/synthetic/{id}.wav"),
                    stream: None,
                    range,
                },
                sample_rate: Some(8_000),
                tags: tags
                    .iter()
                    .map(|&(key, value)| (key.to_owned(), vec![value.to_owned()]))
                    .collect::<BTreeMap<_, _>>(),
                cue: None,
            }),
        }
    }

    #[test]
    fn stop_after_menu_round_trips_only_the_supported_choices() {
        for mode in [
            StopAfter::Off,
            StopAfter::Track,
            StopAfter::Album,
            StopAfter::Queue,
        ] {
            assert_eq!(stop_after_choice(stop_after_key(mode)), Some(mode));
        }
        assert_eq!(stop_after_key(StopAfter::Entry(EntryId(7))), "entry");
        assert_eq!(stop_after_choice("entry"), None);
        assert_eq!(stop_after_choice("none"), None);
    }

    #[test]
    fn playback_status_only_reports_known_sample_rate_and_position() {
        let mut head = Playhead {
            entry: Some(EntryId(1)),
            position_frames: 8_000,
            status: PlaybackStatus::Paused,
            ..Default::default()
        };
        assert_eq!(playback_status(&head), "Paused");
        head.rate_hz = 8_000;
        assert_eq!(playback_status(&head), "Paused | 8000 Hz | 0:01");
        head.length_frames = Some(96_000);
        assert_eq!(playback_status(&head), "Paused | 8000 Hz | 0:01 / 0:12");
        head.status = PlaybackStatus::Stopped;
        assert_eq!(playback_status(&head), "Stopped");
    }

    #[test]
    fn playback_status_uses_valid_pcm_bits_and_known_channel_counts() {
        let pcm = Format {
            rate: 96_000,
            channels: 2,
            channel_mask: 3,
            encoding: Encoding::S32 { valid_bits: 24 },
        };
        let mut head = Playhead {
            entry: Some(EntryId(1)),
            rate_hz: pcm.rate,
            source_format: Some(pcm),
            position_frames: 192_000,
            length_frames: Some(1_536_000),
            status: PlaybackStatus::Playing,
            ..Default::default()
        };
        assert_eq!(
            playback_status(&head),
            "Playing | 24-bit PCM | 96000 Hz | stereo | 0:02 / 0:16"
        );
        for (channels, label) in [(1, "mono"), (6, "6 ch")] {
            head.source_format = Some(Format {
                encoding: Encoding::F32,
                channels,
                channel_mask: 0,
                ..pcm
            });
            assert_eq!(
                playback_status(&head),
                format!("Playing | Float PCM (decoded) | 96000 Hz | {label} | 0:02 / 0:16")
            );
        }
    }

    #[test]
    fn playback_status_separates_the_observed_source_codec_and_decoded_format() {
        let mut head = Playhead {
            entry: Some(ddb_plugin_api::EntryId(4)),
            status: PlaybackStatus::Paused,
            rate_hz: 96_000,
            source_format: Some(ddb_plugin_api::Format {
                rate: 96_000,
                channels: 2,
                channel_mask: 3,
                encoding: Encoding::S32 { valid_bits: 24 },
            }),
            source_codec: Some(ddb_core::SourceCodec::Tta),
            ..Playhead::default()
        };
        assert!(playback_status(&head).starts_with("Paused | TTA | 24-bit PCM | 96000 Hz | stereo"));
        head.source_codec = None;
        assert!(playback_status(&head).starts_with("Paused | 24-bit PCM"));
        head.status = PlaybackStatus::Stopped;
        assert_eq!(playback_status(&head), "Stopped");
    }

    #[test]
    fn playback_status_distinguishes_dsd_source_rate_from_the_playback_clock() {
        let mut head = Playhead {
            entry: Some(EntryId(1)),
            source_format: Some(Format {
                rate: 2_822_400,
                channels: 2,
                channel_mask: 3,
                encoding: Encoding::DsdMsb,
            }),
            status: PlaybackStatus::Buffering,
            ..Default::default()
        };
        assert_eq!(
            playback_status(&head),
            "Buffering | DSD | 2822400 Hz source | stereo"
        );
        head.rate_hz = 88_200;
        head.position_frames = 88_200;
        head.length_frames = Some(1_411_200);
        head.status = PlaybackStatus::Paused;
        assert_eq!(
            playback_status(&head),
            "Paused | DSD | 2822400 Hz source → 88200 Hz playback | stereo | 0:01 / 0:16"
        );
        head.status = PlaybackStatus::Stopped;
        assert_eq!(playback_status(&head), "Stopped");
    }

    #[test]
    fn playlist_status_matches_the_duration_column_for_known_and_mixed_rows() {
        let length = TrackLength::new();
        let duration_column = Program::compile("%length%").unwrap();
        let mut entries = [
            row(1, TrackRange::default(), &[("duration", "1")]),
            row(2, TrackRange::default(), &[("DURATION_MS", "1000")]),
            row(
                3,
                TrackRange {
                    start: 8_000,
                    end: Some(16_000),
                },
                &[("duration", "5")],
            ),
        ];
        for entry in &entries {
            let shown = duration_column
                .render(&Context {
                    track: Some(&entry.track),
                    ..Context::default()
                })
                .unwrap();
            assert_eq!(shown.text, "0:01");
        }
        assert_eq!(
            track_summary(&entries, &length),
            "3 tracks | 0:00:03 total playtime"
        );
        entries[1] = row(4, TrackRange::default(), &[]);
        assert_eq!(
            track_summary(&entries, &length),
            "3 tracks | 0:00:02 known playtime"
        );
        assert_eq!(
            track_summary(&entries[..1], &length),
            "1 track | 0:00:01 total playtime"
        );
        assert_eq!(
            track_summary(&[], &length),
            "0 tracks | 0:00:00 total playtime"
        );
    }
}
