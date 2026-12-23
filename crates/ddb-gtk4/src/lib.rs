//! GTK front end. Only commands and immutable state cross into the player.
#![forbid(unsafe_code)]

mod abx;
pub mod abx_control;
mod adwaita_theme;
mod appearance;
mod artwork;
mod batch_three_ui;
mod batch_two_ui;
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
mod file_browser;
pub mod files;
mod flac_verification;
mod header_sort;
mod history;
mod hotkey_preferences;
pub mod hotkeys;
mod incoming_files_preferences;
mod keyboard_nav;
pub mod layout;
mod library;
pub use library::write_preview_thumbnail;
mod live_visual;
mod lyrics;
mod migration;
mod modal;
pub mod model;
mod modern_player_bar;
mod modern_ui;
mod notification_preferences;
mod overlay_dialog;
mod pcm_precision_preferences;
mod pcm_rate_preferences;
mod playback_follow;
pub mod playlist;
mod playlist_clipboard;
mod playlist_edit;
mod plugins;
mod preferences;
mod presentation;
mod queue_manager;
mod release_preferences;
mod release_rack;
mod release_ui;
mod relocate;
mod runtime_notice;
mod signal_path;
mod smart_playlists;
mod spectrogram;
mod tab_context;
mod track_analysis;
mod track_gain_batch;
mod track_properties;
mod trash;
mod waveform_seek;
pub mod window_title;

use adw::prelude::*;
use ddb_core::{Command, Control, Event, PlaybackStatus};
use gtk::{gio, glib};
use model::PlaylistModel;
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

pub const APPLICATION_ID: &str = "io.github.deadbeef_ng";
pub(crate) const DISPLAY_NAME: &str = "DeaDBeeF-ng";

pub fn initialize() -> Result<(), glib::BoolError> {
    adw::init()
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

fn session_notice_banner(notice: SessionStartupNotice) -> adw::Banner {
    let text = match notice {
        SessionStartupNotice::Unreadable => {
            "The saved session could not be opened. Session autosave is disabled for this run. The saved session will not be replaced."
        }
        SessionStartupNotice::LocationUnavailable => {
            "The session location is unavailable. Session autosave is disabled for this run."
        }
    };
    adw::Banner::builder()
        .title(&format!(
            "{text} To keep a playlist, use File → Save Playlist As…"
        ))
        .revealed(true)
        .use_markup(false)
        .build()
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
    run_with_window_commands(
        control,
        stop,
        raise,
        files,
        appearance,
        shortcuts,
        session_notice,
        Arc::new(AtomicU8::new(0)),
    )
}

/// Process CLI window events without raising on unrelated control requests.
/// Commands: 0 = none, 1 = hide, 2 = toggle visibility.
#[allow(clippy::too_many_arguments)]
pub fn run_with_window_commands(
    control: Arc<dyn Control>,
    stop: Arc<AtomicBool>,
    raise: Arc<AtomicBool>,
    files: Option<Arc<dyn files::FileControl>>,
    appearance: files::AppearanceSettings,
    shortcuts: Vec<hotkeys::HotkeyBinding>,
    session_notice: Option<SessionStartupNotice>,
    commands: Arc<AtomicU8>,
) -> glib::ExitCode {
    if let Err(error) = adw::init() {
        eprintln!("deadbeef-ng: cannot initialize GTK/libadwaita: {error}");
        return glib::ExitCode::FAILURE;
    }
    let app = adw::Application::builder()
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
        let appearance_runtime = appearance::decorate(&panel, appearance);
        let model = PlaylistModel::default();
        let adw_window = adw::ApplicationWindow::builder()
            .application(app)
            .title(DISPLAY_NAME)
            .default_width(1240)
            .default_height(760)
            .build();
        let window: gtk::ApplicationWindow = adw_window.clone().upcast();
        let toolbar_view = adw::ToolbarView::new();
        toolbar_view.set_content(Some(&panel));
        let root_overlay = overlay_dialog::OverlayHost::install(&window, &toolbar_view);
        adw_window.set_content(Some(&root_overlay));
        chrome::style(&window);
        adwaita_theme::install(&window);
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
        let status_bar = gtk::Box::new(gtk::Orientation::Horizontal, 5);
        let runtime_notice = runtime_notice::RuntimeNotice::new(&status_bar, &notice);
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
                &runtime_notice,
                file_work.clone(),
            );
            if files.can_relocate_local() {
                relocate::install(&window, files.clone());
            }
            let equalizer = equalizer::install(&window, files.clone(), appearance_runtime.bars());
            preferences::install(
                &window,
                files.clone(),
                &notice,
                hotkeys.clone(),
                window_titles.clone(),
                equalizer,
                appearance_runtime.clone(),
            );
            if files.can_migrate_legacy() {
                migration::install(&window, files.clone(), window_titles.clone());
            }
            if files.can_edit_smart_playlists() {
                smart_playlists::install(&window, control.clone(), files.clone(), &notice);
            }
        }
        let presentation = files
            .as_ref()
            .map(|service| presentation::Runtime::install(&window, service.clone()))
            .unwrap_or_default();
        queue_manager::install(&window, control.clone());
        let recent = files
            .as_ref()
            .map(|service| batch_three_ui::install_recent(&window, service.clone(), &notice));
        let (classic_menu_bar, primary_menu) = chrome::menu_with_model(
            &window,
            &control,
            files.as_deref(),
            recent.as_ref(),
        );
        let signal_path = signal_path::SignalPathView::new(&window);
        let classic_top = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let classic_footer_wrap = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let classic_top_revealer = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideDown)
            .transition_duration(200)
            .reveal_child(false)
            .visible(false)
            .child(&classic_top)
            .build();
        classic_top_revealer.connect_child_revealed_notify(|rev| {
            if !rev.reveals_child() && !rev.is_child_revealed() {
                rev.set_visible(false);
            }
        });
        let classic_footer_revealer = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideUp)
            .transition_duration(180)
            .reveal_child(false)
            .visible(false)
            .child(&classic_footer_wrap)
            .build();
        classic_footer_revealer.connect_child_revealed_notify(|rev| {
            if !rev.reveals_child() && !rev.is_child_revealed() {
                rev.set_visible(false);
            }
        });
        let modern_shell = modern_ui::ModernShell::new(
            &window,
            control.clone(),
            files.clone(),
            &notice,
            primary_menu,
            signal_path.button.clone(),
            classic_top_revealer.clone(),
            classic_footer_revealer.clone(),
        );
        toolbar_view.add_top_bar(&modern_shell.titlebar);
        {
            let weak_shell = Rc::downgrade(&modern_shell);
            adw::StyleManager::default().connect_dark_notify(move |_| {
                if let Some(shell) = weak_shell.upgrade() {
                    shell.refresh_theme();
                }
            });
        }
        classic_top.append(&classic_menu_bar);
        panel.append(&classic_top_revealer);
        if let Some(notice) = session_notice {
            panel.append(&session_notice_banner(notice));
        }
        hotkeys.install(&window, control.clone());
        keyboard_nav::install(&window, control.clone());
        let transport = chrome::Transport::new(control.clone());
        classic_top.append(&transport.widget);
        let tab_context = tab_context::TabContext::new(&window, control.clone(), files.clone());
        let (tab_strip, tabs) = chrome::tabs(&tab_context);
        if let Some(service) = &files {
            let service = service.clone();
            let notice = notice.downgrade();
            batch_two_ui::file_drop(&tab_strip, move |paths| {
                let Some(notice) = notice.upgrade() else {
                    return false;
                };
                batch_two_ui::start_import(
                    service.clone(),
                    files::BrowserImportTarget::New,
                    paths,
                    files::BrowserImportDisposition::Add,
                    &notice,
                );
                true
            });
        }
        classic_top.append(&tab_strip);
        let (layout, track_follow) = design::surface(
            &window,
            &model,
            control.clone(),
            files.clone(),
            &notice,
            appearance_runtime.text_palette(),
            (appearance_runtime.visual(), file_work),
        );
        modern_shell.tracks_slot.append(&layout);
        panel.append(&modern_shell.body);
        panel.append(runtime_notice.widget());
        panel.append(&modern_shell.player_bar_revealer);
        status_bar.add_css_class("ddb-status");
        status_bar.append(&status);
        status_bar.append(&gtk::Label::new(Some("|")));
        status_bar.append(&totals);
        let playback_flags = gtk::Label::new(None);
        playback_flags.add_css_class("accent");
        playback_flags.set_visible(false);
        status_bar.append(&playback_flags);
        let status_actions = gtk::Box::new(gtk::Orientation::Horizontal, 3);
        status_actions.set_margin_start(8);
        if let Some(service) = &files {
            let presets = release_rack::install_named(&window, service.clone());
            presets.add_css_class("flat");
            status_actions.append(&presets);
        }
        status_actions.append(&signal_path.button);
        status_bar.append(&status_actions);
        status_bar.append(&notice);
        classic_footer_wrap.append(&status_bar);
        panel.append(&classic_footer_revealer);
        classic_chrome::install(&window, &status_bar, &notice, files.clone());
        chrome::track_totals(&model, &totals);
        let player = control.clone();
        let stop = stop.clone();
        let raise = raise.clone();
        let commands = commands.clone();
        let weak_app = app.downgrade();
        let weak_window = window.downgrade();
        let events = player.subscribe(64);
        let mut version = None;
        let mut previous_tabs = Vec::new();
        let mut playing_tab = appearance_runtime.playing_tab_marker();
        let mut last_idle_refresh = Instant::now();
        let mut last_totals = String::new();
        let tick: Rc<RefCell<Box<dyn FnMut() -> Option<Duration>>>> =
            Rc::new(RefCell::new(Box::new(move || -> Option<Duration> {
            let window = weak_window.upgrade()?;
            if stop.load(Ordering::Relaxed) {
                if let Some(app) = weak_app.upgrade() {
                    app.quit();
                }
                return None;
            }
            if raise.swap(false, Ordering::Relaxed) {
                window.present();
            }
            match commands.swap(0, Ordering::AcqRel) {
                1 => window.set_visible(false),
                2 if window.is_visible() => window.set_visible(false),
                2 => window.present(),
                _ => {}
            }
            for event in events.try_iter().take(64) {
                if let Event::Failure { reason, .. } = event {
                    runtime_notice.report(&reason);
                }
            }
            let state = player.snapshot();
            let active_playback = matches!(
                state.playhead.status,
                PlaybackStatus::Playing | PlaybackStatus::Buffering
            );
            let next_delay = if active_playback && window.is_visible() {
                Duration::from_millis(33)
            } else {
                Duration::from_millis(200)
            };
            let totals_text = totals.label().to_string();
            if version == Some(state.version) {
                // Palette policy can change after Save even with identical
                // player state. Refresh occasionally when idle instead of 30 Hz.
                if totals_text != last_totals
                    || last_idle_refresh.elapsed() >= Duration::from_millis(500)
                {
                    last_totals = totals_text;
                    last_idle_refresh = Instant::now();
                    window_titles.refresh(&window, &state);
                    let text = presentation
                        .text(&state)
                        .unwrap_or_else(|| chrome::playback_status(&state.playhead));
                    if status.label() != text {
                        status.set_label(&text);
                    }
                    playing_tab.refresh(
                        &state,
                        &tabs,
                        previous_tabs.iter().map(|(id, _, _)| *id),
                        false,
                    );
                    modern_shell.refresh_tick(&state, &last_totals);
                }
                return Some(next_delay);
            }
            version = Some(state.version);
            last_totals = totals_text;
            last_idle_refresh = Instant::now();
            window_titles.refresh(&window, &state);
            track_follow(&state);
            let text = presentation
                .text(&state)
                .unwrap_or_else(|| chrome::playback_status(&state.playhead));
            if status.label() != text {
                status.set_label(&text);
            }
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
            playing_tab.refresh(
                &state,
                &tabs,
                previous_tabs.iter().map(|(id, _, _)| *id),
                !same,
            );
            if let Some(tab) = state.tabs.iter().find(|t| Some(t.id) == state.active) {
                model.replace_tab(tab);
            } else {
                model.replace_named(Arc::from([]), "");
            }
            model.reflect_playback(&state.playhead, &state.queue);
            let flags = chrome::playback_flags(&state);
            playback_flags.set_visible(!flags.is_empty());
            if playback_flags.text() != flags {
                playback_flags.set_text(&flags);
            }
            signal_path.update(signal_path::Readout::from_snapshot(&state));
            chrome::reflect_modes(&window, &state);
            transport.refresh(&state);
            modern_shell.refresh(
                &state,
                &totals.label(),
                &playback_flags.text(),
                &tab_context,
                &player,
            );
            Some(next_delay)
            })));
        fn schedule_ui_tick(
            tick: Rc<RefCell<Box<dyn FnMut() -> Option<Duration>>>>,
            delay: Duration,
        ) {
            glib::timeout_add_local_once(delay, move || {
                let next = (tick.borrow_mut())();
                if let Some(delay) = next {
                    schedule_ui_tick(tick, delay);
                }
            });
        }
        schedule_ui_tick(tick, Duration::from_millis(33));
        window.present();
    });
    app.run_with_args::<&str>(&[])
}
