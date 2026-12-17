//! Menu, transport, tabs, and status around the configurable central layout.
use crate::{playlist::TrackLength, DISPLAY_NAME};
use ddb_core::{
    Command, Control, LoopMode, PlaybackStatus, Playhead, SeekTarget, ShuffleMode, Snapshot,
    StopAfter,
};
use ddb_plugin_api::{Encoding, Entry};
use gtk::{gio, glib, prelude::*};
use std::{cell::Cell, fmt::Write, rc::Rc, sync::Arc};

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

pub fn menu(
    window: &gtk::ApplicationWindow,
    control: &Arc<dyn Control>,
    files: Option<&dyn crate::files::FileControl>,
) -> gtk::PopoverMenuBar {
    let can_convert = files.is_some_and(|service| service.can_convert());
    let playlist_clipboard = files.is_some();
    let smart_playlists = files.is_some_and(|service| service.can_edit_smart_playlists());
    let legacy_migration = files.is_some_and(|service| service.can_migrate_legacy());
    let blind_comparison = files.and_then(|service| service.abx()).is_some();
    let weak = window.downgrade();
    action(window, "quit-player", move || {
        if let Some(window) = weak.upgrade() {
            window.close();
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
    let weak = window.downgrade();
    action(window, "about-player", move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let about = gtk::AboutDialog::builder()
            .transient_for(&window)
            .modal(true)
            .program_name(DISPLAY_NAME)
            .version(env!("CARGO_PKG_VERSION"))
            .comments("A modular music player for Linux")
            .build();
        about.present();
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
    section(&file, &[("Quit", "win.quit-player")]);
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
    if files.is_some_and(|service| service.can_edit_legacy_replaygain()) {
        let replaygain = gio::Menu::new();
        replaygain.append(
            Some(crate::track_gain_batch::SCAN_UNSCANNED),
            Some("win.legacy-scan-unscanned"),
        );
        replaygain.append(
            Some(crate::track_gain_batch::REMOVE_INFORMATION),
            Some("win.legacy-remove-replaygain"),
        );
        edit.append_submenu(Some("ReplayGain"), &replaygain);
    }
    let mut track_actions = vec![
        ("Track Properties…", "win.track-properties"),
        ("Track Spectrogram…", "win.track-spectrogram"),
    ];
    if can_convert {
        track_actions.push(("Convert to WAV…", "win.convert-selection"));
    }
    if blind_comparison {
        track_actions.push(("Blind Comparison…", "win.blind-comparison"));
    }
    track_actions.push(("Preferences…", "win.preferences"));
    section(&edit, &track_actions);
    section(
        &edit,
        &[(crate::trash::MENU_LABEL, "win.move-files-to-trash")],
    );
    let view = gio::Menu::new();
    section(
        &view,
        &[
            ("Status Bar", "win.toggle-status-bar"),
            ("Group playlist", "win.group-playlist"),
            ("Design Mode", "win.design-mode"),
            ("Last Played…", "win.last-played"),
            ("Log…", "win.view-log"),
        ],
    );
    if window.lookup_action("equalizer").is_some() {
        section(&view, &[("Equalizer…", "win.equalizer")]);
    }
    let layout = gio::Menu::new();
    for (label, value) in [
        ("Classic", "classic"),
        ("Compact", "compact"),
        ("Media Library", "library"),
        ("Audiophile", "audiophile"),
    ] {
        choose(&layout, label, "win.layout-preset", value);
    }
    view.append_submenu(Some("Layouts"), &layout);
    section(
        &view,
        &[
            ("Open layout…", "win.open-layout"),
            ("Export layout…", "win.export-layout"),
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
    let repeat = gio::Menu::new();
    for (label, value) in [
        ("Off", "none"),
        ("Track", "track"),
        ("Album", "album"),
        ("Playlist", "playlist"),
    ] {
        choose(&repeat, label, "win.repeat", value);
    }
    playback.append_submenu(Some("Repeat"), &repeat);
    let shuffle = gio::Menu::new();
    for (label, value) in [
        ("Off", "none"),
        ("Tracks", "tracks"),
        ("Albums", "albums"),
        ("Folders", "folders"),
        ("Random Tracks", "random-tracks"),
    ] {
        choose(&shuffle, label, "win.shuffle", value);
    }
    playback.append_submenu(Some("Shuffle"), &shuffle);
    section(
        &playback,
        &[
            ("Scroll follows playback", "win.scroll-follows-playback"),
            ("Cursor follows playback", "win.cursor-follows-playback"),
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
    bar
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
    volume: gtk::Scale,
    time: gtk::Label,
    updating: Rc<Cell<bool>>,
}

impl Transport {
    pub fn new(player: Arc<dyn Control>) -> Self {
        let widget = gtk::Box::new(gtk::Orientation::Horizontal, 3);
        widget.add_css_class("ddb-transport");
        playback_buttons(&player, &widget);
        let seek = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.001);
        seek.add_css_class(crate::appearance::palette::SEEK_BAR_CLASS);
        seek.update_property(&[gtk::accessible::Property::Label("Seek position")]);
        seek.set_draw_value(false);
        seek.set_hexpand(true);
        let time = gtk::Label::builder().label("0:00").width_chars(10).build();
        time.add_css_class("numeric");
        let speaker = gtk::Image::from_icon_name("audio-volume-high-symbolic");
        let volume = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.01);
        volume.add_css_class(crate::appearance::palette::VOLUME_BAR_CLASS);
        volume.update_property(&[gtk::accessible::Property::Label("Volume")]);
        volume.set_draw_value(false);
        volume.set_width_request(86);
        for child in [
            seek.clone().upcast::<gtk::Widget>(),
            time.clone().upcast(),
            speaker.upcast(),
            volume.clone().upcast(),
        ] {
            widget.append(&child);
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
                let _ = player.try_command(Command::SetGain(slider.value()));
            }
        });
        Self {
            widget,
            seek,
            volume,
            time,
            updating,
        }
    }

    pub fn refresh(&self, state: &Snapshot) {
        let head = state.playhead;
        self.updating.set(true);
        self.seek.set_sensitive(head.seekable);
        self.seek.set_value(
            head.length_frames
                .filter(|&frames| frames > 0)
                .map_or(0.0, |frames| head.position_frames as f64 / frames as f64),
        );
        self.volume.set_sensitive(head.volume_writable);
        self.volume.set_value(head.linear_gain.clamp(0.0, 1.0));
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
