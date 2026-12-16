//! GTK front end. Only commands and immutable state cross into the player.
#![forbid(unsafe_code)]

mod abx;
pub mod abx_control;
mod appearance;
mod artwork;
mod bookmarks;
mod chrome;
mod classic_chrome;
mod column_editor;
mod converter;
mod cue_reload;
mod cue_settings;
mod design;
mod device_profile;
mod dsd_fir;
mod dsp_preferences;
mod equalizer;
pub mod files;
mod flac_verification;
mod header_sort;
mod history;
mod hotkey_preferences;
pub mod hotkeys;
mod incoming_files_preferences;
pub mod layout;
mod library;
mod live_visual;
mod migration;
pub mod model;
mod notification_preferences;
mod pcm_precision_preferences;
mod pcm_rate_preferences;
mod playback_follow;
pub mod playlist;
mod playlist_clipboard;
mod playlist_edit;
mod plugins;
mod preferences;
mod relocate;
mod signal_path;
mod smart_playlists;
mod spectrogram;
mod tab_context;
mod track_analysis;
mod track_gain_batch;
mod track_properties;
mod trash;
pub mod window_title;

use ddb_core::{Command, Control, Event};
use gtk::{gio, glib, prelude::*};
use model::PlaylistModel;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

pub const APPLICATION_ID: &str = "io.github.deadbeef_rs";
pub(crate) const DISPLAY_NAME: &str = "DeadBeeF-rs";

pub fn initialize() -> Result<(), glib::BoolError> {
    gtk::init()
}

pub fn run(
    control: Arc<dyn Control>,
    stop: Arc<AtomicBool>,
    raise: Arc<AtomicBool>,
) -> glib::ExitCode {
    run_with_files(control, stop, raise, None)
}

pub fn run_with_files(
    control: Arc<dyn Control>,
    stop: Arc<AtomicBool>,
    raise: Arc<AtomicBool>,
    files: Option<Arc<dyn files::FileControl>>,
) -> glib::ExitCode {
    run_with_files_and_appearance(
        control,
        stop,
        raise,
        files,
        files::AppearanceSettings::default(),
    )
}

pub fn run_with_files_and_appearance(
    control: Arc<dyn Control>,
    stop: Arc<AtomicBool>,
    raise: Arc<AtomicBool>,
    files: Option<Arc<dyn files::FileControl>>,
    appearance: files::AppearanceSettings,
) -> glib::ExitCode {
    run_with_desktop_settings(control, stop, raise, files, appearance, hotkeys::defaults())
}

pub fn run_with_desktop_settings(
    control: Arc<dyn Control>,
    stop: Arc<AtomicBool>,
    raise: Arc<AtomicBool>,
    files: Option<Arc<dyn files::FileControl>>,
    appearance: files::AppearanceSettings,
    shortcuts: Vec<hotkeys::HotkeyBinding>,
) -> glib::ExitCode {
    run_with_session_notice(control, stop, raise, files, appearance, shortcuts, None)
}

/// Why this run cannot automatically save a session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionStartupNotice {
    Unreadable,
    LocationUnavailable,
}

fn session_notice_banner(notice: SessionStartupNotice) -> gtk::Box {
    let text = match notice {
        SessionStartupNotice::Unreadable => {
            "The saved session could not be opened. Session autosave is disabled for this run. The saved session will not be replaced."
        }
        SessionStartupNotice::LocationUnavailable => {
            "The session location is unavailable. Session autosave is disabled for this run."
        }
    };
    let banner = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    banner.add_css_class("warning");
    banner.set_margin_start(8);
    banner.set_margin_end(8);
    banner.set_margin_top(4);
    banner.set_margin_bottom(4);
    let icon = gtk::Image::from_icon_name("dialog-warning-symbolic");
    icon.set_valign(gtk::Align::Start);
    let label = gtk::Label::new(Some(&format!(
        "{text} To keep a playlist, use File → Save playlist as…"
    )));
    label.set_wrap(true);
    label.set_xalign(0.0);
    label.set_hexpand(true);
    banner.append(&icon);
    banner.append(&label);
    banner
}

/// Run the desktop with a persistent warning for a temporary startup session.
pub fn run_with_session_notice(
    control: Arc<dyn Control>,
    stop: Arc<AtomicBool>,
    raise: Arc<AtomicBool>,
    files: Option<Arc<dyn files::FileControl>>,
    appearance: files::AppearanceSettings,
    shortcuts: Vec<hotkeys::HotkeyBinding>,
    session_notice: Option<SessionStartupNotice>,
) -> glib::ExitCode {
    if let Err(error) = gtk::init() {
        eprintln!("deadbeef-rs: cannot initialize GTK: {error}");
        return glib::ExitCode::FAILURE;
    }
    let app = gtk::Application::builder()
        .application_id(APPLICATION_ID)
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_activate(move |app| {
        if let Some(window) = app.active_window() {
            window.present();
            return;
        }
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 0);
        panel.add_css_class("ddb-window");
        appearance::decorate(&panel, appearance);
        let model = PlaylistModel::default();
        let window = gtk::ApplicationWindow::builder()
            .application(app)
            .title(DISPLAY_NAME)
            .default_width(1142)
            .default_height(560)
            .child(&panel)
            .build();
        chrome::style(&window);
        let status = gtk::Label::builder()
            .label("Stopped")
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        let totals = gtk::Label::builder()
            .label("0 tracks | 0:00:00 total playtime")
            .xalign(0.0)
            .build();
        let notice = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .hexpand(true)
            .build();
        let hotkeys = hotkeys::Runtime::new(shortcuts.clone());
        let window_titles = window_title::Runtime::default();
        let file_work = std::rc::Rc::new(files::WindowFileWork::default());
        if let Some(files) = &files {
            window_titles.load(files.clone());
            files::install(
                &window,
                control.clone(),
                files.clone(),
                &notice,
                file_work.clone(),
            );
            if files.can_relocate_local() {
                relocate::install(&window, files.clone());
            }
            let equalizer = equalizer::install(&window, files.clone(), appearance.bar_palette);
            preferences::install(
                &window,
                files.clone(),
                &notice,
                hotkeys.clone(),
                window_titles.clone(),
                equalizer,
            );
            if files.can_migrate_legacy() {
                migration::install(&window, files.clone(), window_titles.clone());
            }
            if files.can_edit_smart_playlists() {
                smart_playlists::install(&window, control.clone(), files.clone(), &notice);
            }
        }
        panel.append(&chrome::menu(&window, &control, files.as_deref()));
        if let Some(notice) = session_notice {
            panel.append(&session_notice_banner(notice));
        }
        hotkeys.install(&window, control.clone());
        let transport = chrome::Transport::new(control.clone());
        panel.append(&transport.widget);
        let tab_context = tab_context::TabContext::new(&window, control.clone(), files.clone());
        let (tab_strip, tabs) = chrome::tabs(&tab_context);
        panel.append(&tab_strip);
        let (layout, track_follow) = design::surface(
            &window,
            &model,
            control.clone(),
            files.clone(),
            &notice,
            appearance.into(),
            (appearance.visualization_palette, file_work),
        );
        panel.append(&layout);
        let status_bar = gtk::Box::new(gtk::Orientation::Horizontal, 5);
        status_bar.add_css_class("ddb-status");
        status_bar.append(&status);
        status_bar.append(&gtk::Label::new(Some("|")));
        status_bar.append(&totals);
        let signal_path = signal_path::SignalPathView::new(&window);
        status_bar.append(&signal_path.button);
        status_bar.append(&notice);
        panel.append(&status_bar);
        classic_chrome::install(&window, &status_bar, &notice, files.clone());
        chrome::track_totals(&model, &totals);
        let player = control.clone();
        let stop = stop.clone();
        let raise = raise.clone();
        let weak_app = app.downgrade();
        let weak_window = window.downgrade();
        let events = player.subscribe(64);
        let mut version = None;
        let mut previous_tabs = Vec::new();
        let mut playing_tab = appearance
            .tab_palette
            .has_playing_color()
            .then(appearance::tabs_palette::PlayingTab::default);
        glib::timeout_add_local(Duration::from_millis(33), move || {
            let Some(window) = weak_window.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if stop.load(Ordering::Relaxed) {
                if let Some(app) = weak_app.upgrade() {
                    app.quit();
                }
                return glib::ControlFlow::Break;
            }
            if raise.swap(false, Ordering::Relaxed) {
                window.present();
            }
            for event in events.try_iter().take(64) {
                if let Event::Failure { reason, .. } = event {
                    notice.set_label(&reason);
                }
            }
            let state = player.snapshot();
            window_titles.refresh(&window, &state);
            track_follow(&state);
            if version == Some(state.version) {
                return glib::ControlFlow::Continue;
            }
            version = Some(state.version);
            let descriptors: Vec<_> = state
                .tabs
                .iter()
                .map(|tab| (tab.id, tab.title.as_str(), state.active == Some(tab.id)))
                .collect();
            let same = descriptors.len() == previous_tabs.len()
                && descriptors.iter().zip(&previous_tabs).all(
                    |(&(id, title, active), (old_id, old_title, old_active))| {
                        id == *old_id && title == old_title && active == *old_active
                    },
                );
            if !same {
                tab_context.dismiss_popup();
                while let Some(old) = tabs.first_child() {
                    tabs.remove(&old);
                }
                for &(id, title, active) in &descriptors {
                    let button = gtk::Button::with_label(title);
                    button.add_css_class("flat");
                    button.add_css_class("ddb-tab");
                    if active {
                        button.add_css_class("active");
                    }
                    let control = player.clone();
                    button.connect_clicked(move |_| {
                        let state = control.snapshot();
                        if let Some(tab) = state.tabs.iter().find(|tab| tab.id == id) {
                            let _ = control.try_command(Command::Select {
                                tab: id,
                                entries: tab.selected.to_vec(),
                            });
                        }
                    });
                    tab_context.attach(&button, Some(id), true);
                    tabs.append(&button);
                }
                previous_tabs = descriptors
                    .into_iter()
                    .map(|(id, label, active)| (id, label.to_owned(), active))
                    .collect();
            }
            if let Some(playing_tab) = &mut playing_tab {
                let before = playing_tab.current();
                let owner = playing_tab.refresh(&state);
                if !same || before != owner {
                    // Keep existing buttons and their focus when only playback
                    // changes. The marker does not activate or select any tab.
                    let mut next = tabs.first_child();
                    for (id, _, _) in &previous_tabs {
                        let Some(tab) = next.take() else { break };
                        next = tab.next_sibling();
                        let class = appearance::tabs_palette::PLAYING_TAB_CLASS;
                        if owner == Some(*id) {
                            tab.add_css_class(class);
                        } else {
                            tab.remove_css_class(class);
                        }
                    }
                }
            }
            if let Some(tab) = state.tabs.iter().find(|t| Some(t.id) == state.active) {
                model.replace_tab(tab);
            } else {
                model.replace_named(Arc::from([]), "");
            }
            model.reflect_playback(&state.playhead, &state.queue);
            let text = chrome::playback_status(&state.playhead);
            if status.label() != text {
                status.set_label(&text);
            }
            signal_path.update(signal_path::Readout::from_snapshot(&state));
            chrome::reflect_modes(&window, &state);
            transport.refresh(&state);
            glib::ControlFlow::Continue
        });
        window.present();
    });
    app.run_with_args::<&str>(&[])
}
