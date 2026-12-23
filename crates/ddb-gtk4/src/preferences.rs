//! Persistent application preferences. Requests always go through the player.
use crate::{
    appearance::AppearancePage,
    chrome, device_profile, dsd_fir,
    dsp_preferences::DspPage,
    files::{
        ask, AudioBackend, DeviceChoice, DsdSetting, FileControl, FileReply, FileRequest,
        IncomingFilesSettings, OutputApplyStatus, PcmRateSetting, PluginSettingsPage,
        PreferencesSnapshot, PreferencesValues, ReplayGainProcessingSetting,
        ReplayGainSourceSetting, SavedOutputOffer,
    },
    incoming_files_preferences::IncomingEditor,
    pcm_precision_preferences::PrecisionEditor,
    pcm_rate_preferences::RateEditor,
    plugins,
};
use adw::prelude::*;
use ddb_core::StopAfterPolicy;
use gtk::glib;
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
};

fn backend_label(backend: AudioBackend) -> &'static str {
    match backend {
        AudioBackend::Auto => "Automatic",
        AudioBackend::PipeWire => "PipeWire",
        AudioBackend::Alsa => "ALSA",
        AudioBackend::Null => "Null output",
    }
}

fn effective_audio_backend(chosen: AudioBackend, available: &[AudioBackend]) -> AudioBackend {
    if chosen != AudioBackend::Auto {
        return chosen;
    }
    available
        .iter()
        .copied()
        .find(|&backend| backend != AudioBackend::Auto)
        .unwrap_or(AudioBackend::Auto)
}

const DEFAULT_DEVICE: u32 = 0;
const MANUAL_DEVICE: u32 = 1;
const NAMED_DEVICES: u32 = 2;

fn device_choices() -> gtk::StringList {
    gtk::StringList::new(&["System default", "Explicit Device ID"])
}

fn explicit_dsd_device(backend: AudioBackend, id: &str) -> bool {
    let id = id.trim();
    if id.is_empty() || id.len() > 255 || id.chars().any(char::is_control) {
        return false;
    }
    match backend {
        AudioBackend::PipeWire => {
            !["default", "auto", "sysdefault"]
                .iter()
                .any(|alias| id.eq_ignore_ascii_case(alias))
                && !id.starts_with('@')
                && !id.bytes().all(|byte| byte.is_ascii_digit())
        }
        AudioBackend::Alsa => id
            .strip_prefix("hw:")
            .is_some_and(|card| !card.trim().is_empty()),
        _ => false,
    }
}

pub(crate) fn page() -> gtk::Box {
    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.add_css_class("ddb-pref-page");
    content.set_margin_start(18);
    content.set_margin_end(18);
    content.set_margin_top(14);
    content.set_margin_bottom(18);
    content
}

pub(crate) fn pref_card(title: &str, subtitle: Option<&str>) -> (gtk::Box, gtk::Box) {
    let outer = gtk::Box::new(gtk::Orientation::Vertical, 0);
    if crate::adwaita_theme::is_modern() {
        let _ = adw::init();
        let adw_group = adw::PreferencesGroup::new();
        if !title.is_empty() {
            adw_group.set_title(&glib::markup_escape_text(title));
        }
        if let Some(sub) = subtitle.filter(|s| !s.is_empty()) {
            adw_group.set_description(Some(&glib::markup_escape_text(sub)));
        }
        let card = gtk::Box::new(gtk::Orientation::Vertical, 8);
        card.add_css_class("ddb-pref-card");
        adw_group.add(&card);
        outer.append(&adw_group);
        return (outer, card);
    }
    outer.set_spacing(5);
    if !title.is_empty() {
        let head = gtk::Label::builder().label(title).xalign(0.0).build();
        head.add_css_class("ddb-pref-group-title");
        outer.append(&head);
    }
    if let Some(sub) = subtitle.filter(|s| !s.is_empty()) {
        let sub_lbl = note(sub);
        outer.append(&sub_lbl);
    }
    let card = gtk::Box::new(gtk::Orientation::Vertical, 8);
    card.add_css_class("ddb-pref-card");
    outer.append(&card);
    (outer, card)
}

pub(crate) fn scroll_page(content: &gtk::Box) -> gtk::ScrolledWindow {
    content.set_margin_bottom(content.margin_bottom().max(24));
    gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .min_content_height(0)
        .propagate_natural_height(false)
        .child(content)
        .build()
}

fn fit_preference_size(width: i32, height: i32) -> (i32, i32) {
    // GDK monitor geometry is already in application (logical) pixels.
    (
        width.saturating_sub(32).clamp(1, 690),
        height.saturating_sub(56).clamp(1, 550),
    )
}

fn monitor_size(parent: &impl IsA<gtk::Window>) -> Option<(i32, i32)> {
    let parent: &gtk::Window = parent.as_ref();
    let display = gtk::prelude::WidgetExt::display(parent);
    parent
        .surface()
        .and_then(|surface| display.monitor_at_surface(&surface))
        .or_else(|| {
            display
                .monitors()
                .item(0)
                .and_downcast::<gtk::gdk::Monitor>()
        })
        .map(|monitor| {
            let bounds = monitor.geometry();
            (bounds.width(), bounds.height())
        })
}

pub(crate) fn preference_size(parent: &impl IsA<gtk::Window>) -> (i32, i32) {
    monitor_size(parent)
        .map(|(width, height)| fit_preference_size(width, height))
        .unwrap_or((690, 550))
}

fn settings_window_size(parent: &impl IsA<gtk::Window>) -> (i32, i32) {
    match monitor_size(parent) {
        Some((width, height)) => (
            width.saturating_sub(32).clamp(1, 880),
            height.saturating_sub(56).clamp(1, 590),
        ),
        None => (880, 590),
    }
}

pub(crate) fn heading(title: &str) -> gtk::Label {
    let heading = gtk::Label::builder().label(title).xalign(0.0).build();
    heading.add_css_class("title-4");
    heading
}

pub(crate) fn note(text: &str) -> gtk::Label {
    let label = gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .wrap(true)
        .build();
    label.add_css_class("dim-label");
    label
}

pub(crate) fn row(grid: &gtk::Grid, position: i32, title: &str, value: &impl IsA<gtk::Widget>) {
    let label = gtk::Label::builder()
        .label(title)
        .xalign(0.0)
        .valign(gtk::Align::Center)
        .build();
    let value: &gtk::Widget = value.as_ref();
    value.set_hexpand(true);
    value.update_property(&[gtk::accessible::Property::Label(title)]);
    grid.attach(&label, 0, position, 1, 1);
    grid.attach(value, 1, position, 1, 1);
}

pub(crate) fn align_grid_labels(root: &impl IsA<gtk::Widget>, group: &gtk::SizeGroup) {
    fn walk(widget: &gtk::Widget, group: &gtk::SizeGroup) {
        if let Some(grid) = widget.downcast_ref::<gtk::Grid>() {
            let mut cell = grid.first_child();
            while let Some(child) = cell.take() {
                let (col, _, width, _) = grid.query_child(&child);
                if col == 0 && width == 1 && child.is::<gtk::Label>() {
                    group.add_widget(&child);
                }
                cell = child.next_sibling();
            }
        }
        let mut child = widget.first_child();
        while let Some(item) = child.take() {
            walk(&item, group);
            child = item.next_sibling();
        }
    }
    walk(root.as_ref(), group);
}

const RG_SOURCES: [(ReplayGainSourceSetting, &str); 3] = [
    (ReplayGainSourceSetting::PlaybackOrder, "By playback order"),
    (ReplayGainSourceSetting::Track, "Track"),
    (ReplayGainSourceSetting::Album, "Album"),
];

const RG_PROCESSING: [(ReplayGainProcessingSetting, &str); 6] = [
    (ReplayGainProcessingSetting::None, "None"),
    (ReplayGainProcessingSetting::Gain, "Apply gain"),
    (
        ReplayGainProcessingSetting::PreventClipping,
        "Prevent clipping using tagged peaks",
    ),
    (
        ReplayGainProcessingSetting::GainAndPreventClipping,
        "Apply gain and prevent clipping using tagged peaks",
    ),
    (
        ReplayGainProcessingSetting::PreventClippingWithLimiter,
        "Prevent clipping with the rack limiter (tagged peak if absent)",
    ),
    (
        ReplayGainProcessingSetting::GainAndPreventClippingWithLimiter,
        "Apply gain with the rack limiter (tagged peak if absent)",
    ),
];

pub(crate) fn picker<T: PartialEq + Copy>(choices: &[(T, &str)], current: T) -> gtk::DropDown {
    let labels = choices.iter().map(|&(_, label)| label).collect::<Vec<_>>();
    let picker = gtk::DropDown::from_strings(&labels);
    if let Some(index) = choices.iter().position(|&(value, _)| value == current) {
        picker.set_selected(index as u32);
    }
    picker
}

pub(crate) fn selected<T: Copy>(choices: &[(T, &str)], picker: &gtk::DropDown) -> T {
    choices
        .get(picker.selected() as usize)
        .unwrap_or(&choices[0])
        .0
}

fn gain_scale(value: f64) -> gtk::Scale {
    let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, -12.0, 12.0, 0.1);
    scale.set_digits(1);
    scale.set_draw_value(true);
    scale.set_value_pos(gtk::PositionType::Bottom);
    scale.set_format_value_func(|_, value| format!("{value:.1} dB"));
    scale.add_mark(-12.0, gtk::PositionType::Top, Some("−12 dB"));
    scale.add_mark(0.0, gtk::PositionType::Top, None);
    scale.add_mark(12.0, gtk::PositionType::Top, Some("+12 dB"));
    scale.set_value(if value.is_finite() {
        value.clamp(-12.0, 12.0)
    } else {
        0.0
    });
    scale
}

struct BookmarkPrefs {
    autosave: gtk::CheckButton,
    minimum: gtk::SpinButton,
}

impl BookmarkPrefs {
    fn append(page: &gtk::Box, values: &PreferencesValues) -> Self {
        page.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        page.append(&heading("Bookmarks"));
        let autosave =
            gtk::CheckButton::with_label("Automatically save bookmarks for long local tracks");
        autosave.set_active(values.bookmark_autosave);
        page.append(&autosave);

        let minimum = gtk::SpinButton::with_range(60.0, 86_400.0, 1.0);
        minimum.set_digits(0);
        minimum.set_numeric(true);
        minimum.set_update_policy(gtk::SpinButtonUpdatePolicy::IfValid);
        minimum.set_increments(1.0, 60.0);
        minimum.set_value(values.bookmark_min_duration_seconds.clamp(60, 86_400) as f64);
        minimum.set_sensitive(autosave.is_active());
        let grid = gtk::Grid::builder()
            .column_spacing(16)
            .row_spacing(8)
            .build();
        row(&grid, 0, "Minimum track duration (seconds)", &minimum);
        page.append(&grid);
        page.append(&note("Automatic saving applies only to eligible local tracks (60–86,400 seconds). These changes take effect after restarting. Use Resume From Bookmark to explicitly return to a saved position."));
        let target = minimum.downgrade();
        autosave.connect_toggled(move |button| {
            if let Some(minimum) = target.upgrade() {
                minimum.set_sensitive(button.is_active());
            }
        });
        Self { autosave, minimum }
    }

    fn values(&self) -> (bool, u64) {
        self.minimum.update();
        (
            self.autosave.is_active(),
            self.minimum.value_as_int() as u64,
        )
    }
}

struct PlaybackPage {
    incoming: IncomingEditor,
    resume: gtk::CheckButton,
    pause: gtk::CheckButton,
    bookmarks: Option<BookmarkPrefs>,
    source: gtk::DropDown,
    processing: gtk::DropDown,
    preamp: gtk::Scale,
    missing_preamp: gtk::Scale,
    track_once: gtk::CheckButton,
    album_once: gtk::CheckButton,
    queue_once: gtk::CheckButton,
}

impl PlaybackPage {
    fn new(
        values: &PreferencesValues,
        bookmarks_available: bool,
        incoming_warning: Option<&str>,
    ) -> (gtk::Box, Self) {
        let playback = page();
        let (rg_group, rg_card) = pref_card(
            "ReplayGain",
            Some("Automatic volume normalization from track or album tags"),
        );
        let grid = gtk::Grid::builder()
            .column_spacing(16)
            .row_spacing(8)
            .build();
        let source = picker(&RG_SOURCES, values.rg_source);
        let processing = picker(&RG_PROCESSING, values.rg_processing);
        let preamp = gain_scale(values.rg_preamp_db);
        let missing_preamp = gain_scale(values.rg_missing_preamp_db);
        row(&grid, 0, "Source mode", &source);
        row(&grid, 1, "Processing", &processing);
        row(&grid, 2, "Preamp with ReplayGain tags", &preamp);
        row(&grid, 3, "Preamp without ReplayGain tags", &missing_preamp);
        rg_card.append(&grid);
        playback.append(&rg_group);

        let (sess_group, sess_card) = pref_card("Session", None);
        let resume = gtk::CheckButton::with_label("Resume the previous session on startup");
        let pause = gtk::CheckButton::with_label("Always resume in a paused state");
        resume.set_active(values.resume_previous);
        pause.set_active(values.resume_paused);
        pause.set_sensitive(resume.is_active());
        pause.set_margin_start(20);
        let weak_pause = pause.downgrade();
        resume.connect_toggled(move |resume| {
            if let Some(pause) = weak_pause.upgrade() {
                pause.set_sensitive(resume.is_active());
            }
        });
        sess_card.append(&resume);
        sess_card.append(&pause);
        let bookmarks = bookmarks_available.then(|| BookmarkPrefs::append(&sess_card, values));
        playback.append(&sess_group);

        let (inc_group, inc_card) = pref_card("", None);
        let incoming = IncomingEditor::new(&values.incoming_files, incoming_warning);
        inc_card.append(&incoming.widget);
        playback.append(&inc_group);

        let (stop_group, stop_card) = pref_card("Stop After", None);
        let track_once = gtk::CheckButton::with_label("Reset after stopping at the current track");
        let album_once = gtk::CheckButton::with_label("Reset after stopping at the current album");
        let queue_once =
            gtk::CheckButton::with_label("Reset after stopping at the end of the queue");
        track_once.set_active(values.stop_after_policy.track_once);
        album_once.set_active(values.stop_after_policy.album_once);
        queue_once.set_active(values.stop_after_policy.queue_once);
        stop_card.append(&track_once);
        stop_card.append(&album_once);
        stop_card.append(&queue_once);
        playback.append(&stop_group);
        let playback_labels = gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal);
        align_grid_labels(&playback, &playback_labels);
        (
            playback,
            Self {
                incoming,
                resume,
                pause,
                bookmarks,
                source,
                processing,
                preamp,
                missing_preamp,
                track_once,
                album_once,
                queue_once,
            },
        )
    }

    fn stop_after_policy(&self) -> StopAfterPolicy {
        StopAfterPolicy {
            track_once: self.track_once.is_active(),
            album_once: self.album_once.is_active(),
            queue_once: self.queue_once.is_active(),
        }
    }
}

struct FolderList {
    paths: RefCell<Vec<PathBuf>>,
    labels: gtk::StringList,
    selection: gtk::SingleSelection,
}

impl FolderList {
    fn new(paths: Vec<PathBuf>) -> Self {
        let labels = gtk::StringList::new(&[]);
        for path in &paths {
            labels.append(&path.to_string_lossy());
        }
        let selection = gtk::SingleSelection::builder()
            .model(&labels)
            .autoselect(false)
            .can_unselect(true)
            .build();
        selection.set_selected(gtk::INVALID_LIST_POSITION);
        Self {
            paths: RefCell::new(paths),
            labels,
            selection,
        }
    }

    fn append(&self, path: PathBuf) -> bool {
        let position = {
            let mut paths = self.paths.borrow_mut();
            if paths.contains(&path) {
                return false;
            }
            let position = paths.len() as u32;
            paths.push(path.clone());
            position
        };
        self.labels.append(&path.to_string_lossy());
        self.selection.set_selected(position);
        true
    }

    fn remove_selected(&self) -> bool {
        let selected = self.selection.selected();
        if selected >= self.labels.n_items() {
            return false;
        }
        self.paths.borrow_mut().remove(selected as usize);
        self.labels.remove(selected);
        self.selection.set_selected(gtk::INVALID_LIST_POSITION);
        true
    }

    fn view(&self) -> gtk::ListView {
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(|_, item| {
            if let Some(item) = item.downcast_ref::<gtk::ListItem>() {
                let label = gtk::Label::builder()
                    .xalign(0.0)
                    .single_line_mode(true)
                    .ellipsize(gtk::pango::EllipsizeMode::Middle)
                    .margin_start(6)
                    .margin_end(6)
                    .margin_top(3)
                    .margin_bottom(3)
                    .build();
                item.set_child(Some(&label));
            }
        });
        factory.connect_bind(|_, item| {
            let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            if let (Some(label), Some(path)) = (
                item.child().and_downcast::<gtk::Label>(),
                item.item().and_downcast::<gtk::StringObject>(),
            ) {
                label.set_label(&path.string());
                label.set_tooltip_text(Some(&path.string()));
            }
        });
        gtk::ListView::new(Some(self.selection.clone()), Some(factory))
    }
}

struct LibraryPage {
    enabled: gtk::CheckButton,
    folders: Rc<FolderList>,
    scan: gtk::CheckButton,
    links: gtk::CheckButton,
}

impl LibraryPage {
    fn new(window: &gtk::Window, values: &PreferencesValues) -> (gtk::Box, Self) {
        let library = page();
        let (lib_group, lib_card) = pref_card(
            "Music folders & indexing",
            Some("Choose local music folders watched by the media library"),
        );
        let enabled = gtk::CheckButton::with_label("Enable Media Library");
        enabled.set_active(values.library_enabled);
        lib_card.append(&enabled);
        lib_card.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let folders = Rc::new(FolderList::new(values.library_roots.clone()));
        let scroll = gtk::ScrolledWindow::builder()
            .has_frame(true)
            .vexpand(true)
            .min_content_height(140)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&folders.view())
            .build();
        lib_card.append(&scroll);
        let folder_buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let add = gtk::Button::with_label("Add Folder…");
        let remove = gtk::Button::with_label("Remove");
        let feedback = note("");
        feedback.set_hexpand(true);
        folder_buttons.append(&add);
        folder_buttons.append(&remove);
        folder_buttons.append(&feedback);
        lib_card.append(&folder_buttons);
        lib_card.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let flags = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let scan = gtk::CheckButton::with_label("Scan music folders on startup");
        scan.set_active(values.scan_library_on_startup);
        let links = gtk::CheckButton::with_label("Follow symbolic links within music folders");
        links.set_active(values.follow_library_links);
        flags.append(&scan);
        flags.append(&links);
        lib_card.append(&flags);
        lib_card.append(&note(
            "Removed folders leave the index after it refreshes. Music files are not deleted.",
        ));
        library.append(&lib_group);

        let enabled_weak = enabled.downgrade();
        let remove_weak = remove.downgrade();
        folders.selection.connect_selected_notify(move |selection| {
            if let (Some(enabled), Some(remove)) = (enabled_weak.upgrade(), remove_weak.upgrade()) {
                remove.set_sensitive(enabled.is_active() && selection.selected_item().is_some());
            }
        });
        let initial = enabled.is_active();
        add.set_sensitive(initial);
        remove.set_sensitive(initial && folders.selection.selected_item().is_some());
        flags.set_sensitive(initial);
        let select = folders.selection.clone();
        let add_weak = add.downgrade();
        let remove_weak = remove.downgrade();
        enabled.connect_toggled(move |enabled| {
            let active = enabled.is_active();
            if let Some(add) = add_weak.upgrade() {
                add.set_sensitive(active);
            }
            if let Some(remove) = remove_weak.upgrade() {
                remove.set_sensitive(active && select.selected_item().is_some());
            }
            flags.set_sensitive(active);
        });

        let chosen = folders.clone();
        let owner = window.downgrade();
        let enabled_weak = enabled.downgrade();
        let add_feedback = feedback.clone();
        add.connect_clicked(move |button| {
            let Some(window) = owner.upgrade() else {
                return;
            };
            button.set_sensitive(false);
            let button = button.downgrade();
            let enabled = enabled_weak.clone();
            let folder_list = chosen.clone();
            let feedback = add_feedback.clone();
            glib::MainContext::default().spawn_local(async move {
                let dialog = gtk::FileDialog::builder()
                    .title("Add music folder")
                    .modal(true)
                    .build();
                if let Ok(folder) = dialog.select_folder_future(Some(&window)).await {
                    if let Some(path) = folder.path() {
                        if folder_list.append(path) {
                            feedback.set_label("");
                        } else {
                            feedback.set_label("This folder is already listed.");
                        }
                    } else {
                        feedback.set_label("Select a local music folder.");
                    }
                }
                if let (Some(button), Some(enabled)) = (button.upgrade(), enabled.upgrade()) {
                    button.set_sensitive(enabled.is_active());
                }
            });
        });

        let chosen = folders.clone();
        remove.connect_clicked(move |_| {
            if chosen.remove_selected() {
                feedback.set_label("");
            }
        });
        (
            library,
            Self {
                enabled,
                folders,
                scan,
                links,
            },
        )
    }
}

struct NetworkPage {
    user_agent: gtk::Entry,
    proxy_enabled: gtk::CheckButton,
    proxy_endpoint: gtk::Entry,
}

fn valid_user_agent(value: &str) -> bool {
    value.is_empty()
        || (value.len() <= 256
            && !value.trim().is_empty()
            && value.bytes().all(|byte| (b' '..=b'~').contains(&byte)))
}

impl NetworkPage {
    fn new(values: &PreferencesValues) -> (gtk::Box, Self) {
        let network = page();
        let (ua_group, ua_card) = pref_card("Network streams", None);
        let grid = gtk::Grid::builder()
            .column_spacing(16)
            .row_spacing(8)
            .build();
        let user_agent = gtk::Entry::builder()
            .max_length(256)
            .placeholder_text("Player default")
            .build();
        if let Some(text) = &values.network_user_agent {
            user_agent.set_text(text);
        }
        row(&grid, 0, "User-Agent", &user_agent);
        ua_card.append(&grid);
        ua_card.append(&note(
            "Sent with HTTP and HTTPS media requests. Leave blank to use the default.",
        ));
        network.append(&ua_group);

        let (proxy_group, proxy_card) = pref_card("HTTP proxy", None);
        let proxy_enabled =
            gtk::CheckButton::with_label("Use an HTTP proxy for plain HTTP streams");
        proxy_enabled.set_active(values.network_proxy_enabled);
        proxy_card.append(&proxy_enabled);
        proxy_card.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let grid = gtk::Grid::builder()
            .column_spacing(16)
            .row_spacing(8)
            .build();
        let proxy_endpoint = gtk::Entry::builder()
            .placeholder_text("http://host:port")
            .build();
        if let Some(endpoint) = &values.network_proxy_endpoint {
            proxy_endpoint.set_text(endpoint);
        }
        proxy_endpoint.set_sensitive(proxy_enabled.is_active());
        let target = proxy_endpoint.downgrade();
        proxy_enabled.connect_toggled(move |button| {
            if let Some(target) = target.upgrade() {
                target.set_sensitive(button.is_active());
            }
        });
        row(&grid, 0, "Proxy address", &proxy_endpoint);
        proxy_card.append(&grid);
        proxy_card.append(&note(
            "Use http://host or http://host:port, without credentials or a path.",
        ));
        proxy_card.append(&note("While the proxy is enabled, HTTPS streams and redirects are refused rather than opened directly. System and environment proxy settings are not used."));
        network.append(&proxy_group);
        let net_labels = gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal);
        align_grid_labels(&network, &net_labels);
        (
            network,
            Self {
                user_agent,
                proxy_enabled,
                proxy_endpoint,
            },
        )
    }

    fn user_agent(&self) -> Option<String> {
        let text = self.user_agent.text();
        (!text.is_empty()).then(|| text.to_string())
    }

    fn proxy_endpoint(&self) -> Option<String> {
        let text = self.proxy_endpoint.text();
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_owned())
    }
}

struct TitleEntries {
    playing: gtk::Entry,
    stopped: gtk::Entry,
}

impl TitleEntries {
    fn add(page: &gtk::Box, settings: &crate::window_title::TitleFormats) -> Self {
        page.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        page.append(&heading("Window titles"));
        let entry = |label: &str, current: &str, example: &str| {
            let field = gtk::Entry::builder()
                .hexpand(true)
                .max_length(crate::window_title::MAX_EXPRESSION_BYTES as i32)
                .placeholder_text(example)
                .text(current)
                .build();
            let label = note(label);
            label.set_mnemonic_widget(Some(&field));
            page.append(&label);
            page.append(&field);
            field
        };
        let playing = entry("Playing or paused", &settings.playing, "%artist% - %title%");
        let display_name = crate::DISPLAY_NAME;
        let stopped = entry(
            "Stopped",
            &settings.stopped,
            &format!("{display_name} - %_playlist_name%"),
        );
        page.append(&note(&format!(
            "Use Title Formatting. Stopped titles can use the active playlist name and count, \
             but not track tags or the playback clock. Leave either field empty to show \
             {display_name}. Changes apply when you save."
        )));
        Self { playing, stopped }
    }

    fn values(&self) -> crate::window_title::TitleFormats {
        crate::window_title::TitleFormats {
            playing: self.playing.text().into(),
            stopped: self.stopped.text().into(),
        }
    }
}

struct Form {
    service: Arc<dyn FileControl>,
    options: Vec<AudioBackend>,
    available: Vec<AudioBackend>,
    backend: gtk::DropDown,
    devices: gtk::DropDown,
    device: gtk::Entry,
    device_note: gtk::Label,
    profile_button: gtk::Button,
    profile_loading: Cell<bool>,
    pcm_rate: RateEditor,
    pcm_precision: PrecisionEditor,
    dsd: gtk::DropDown,
    dsd_note: gtk::Label,
    fir: Option<dsd_fir::FirPanel>,
    dop_confirm: gtk::CheckButton,
    playback: PlaybackPage,
    appearance: AppearancePage,
    window_titles: TitleEntries,
    dsp: Rc<DspPage>,
    network: NetworkPage,
    library: Option<LibraryPage>,
    original: PreferencesValues,
    notifications: gtk::CheckButton,
    notification_templates: Option<crate::notification_preferences::Fields>,
    prevent_sleep: gtk::CheckButton,
    status: gtk::Label,
    listed: RefCell<Vec<DeviceChoice>>,
    updating: Cell<bool>,
    sequence: Cell<u64>,
}

impl Form {
    fn backend(&self) -> AudioBackend {
        self.options
            .get(self.backend.selected() as usize)
            .copied()
            .unwrap_or(AudioBackend::Auto)
    }

    fn dsd_mode(&self) -> DsdSetting {
        match self.dsd.selected() {
            1 => DsdSetting::Native,
            2 => DsdSetting::Dop,
            _ => DsdSetting::Auto,
        }
    }

    fn effective_backend(&self) -> AudioBackend {
        effective_audio_backend(self.backend(), &self.available)
    }

    fn profile_target(&self) -> Option<ddb_core::device_profiles::DeviceKey> {
        let backend = self.backend();
        self.available
            .contains(&backend)
            .then(|| device_profile::target(backend, &self.device.text()))
            .flatten()
    }

    fn sync_profile_button(&self) {
        self.profile_button
            .set_sensitive(!self.profile_loading.get() && self.profile_target().is_some());
    }

    fn open_profile(self: &Rc<Self>, owner: &gtk::Window, saved_output: &Rc<SavedOutput>) {
        let Some(key) = self.profile_target() else {
            return;
        };
        if self.profile_loading.replace(true) {
            return;
        }
        self.sync_profile_button();
        self.status.set_label("Loading the device profile…");
        let backend = self.backend();
        let device = key.id().to_owned();
        let service = self.service.clone();
        let weak_form = Rc::downgrade(self);
        let weak_owner = owner.downgrade();
        let saved_output = Rc::downgrade(saved_output);
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(
                service.clone(),
                FileRequest::DeviceProfileLoad {
                    backend,
                    device: device.clone(),
                },
            )
            .await;
            let Some(form) = weak_form.upgrade() else {
                return;
            };
            form.profile_loading.set(false);
            form.sync_profile_button();
            if form.profile_target().as_ref() != Some(&key) {
                form.status
                    .set_label("Output device changed. Open its profile to edit it.");
                return;
            }
            match reply {
                Ok(FileReply::DeviceProfile {
                    profile,
                    dop_confirmed,
                    exists,
                }) => {
                    if let Some(owner) = weak_owner
                        .upgrade()
                        .filter(gtk::prelude::WidgetExt::is_visible)
                    {
                        form.status.set_label("Editing this device profile.");
                        device_profile::dialog(
                            &owner,
                            service,
                            (backend, device),
                            profile,
                            dop_confirmed,
                            exists,
                            move || {
                                if let Some(output) = saved_output.upgrade() {
                                    if output.operation.get() == OutputOperation::Idle {
                                        output.result("");
                                    }
                                    output.refresh();
                                }
                            },
                        )
                        .present();
                    }
                }
                Ok(_) => form
                    .status
                    .set_label("The player did not return a device profile."),
                Err(reason) => form.status.set_label(&reason),
            }
        });
    }

    fn sync_dsd(&self, invalidate_confirmation: bool) {
        self.sync_profile_button();
        let backend = self.effective_backend();
        let direct = explicit_dsd_device(backend, &self.device.text());
        self.dsd.set_sensitive(direct);
        if !direct && self.dsd_mode() != DsdSetting::Auto {
            self.dsd.set_selected(0);
        }
        let mode = self.dsd_mode();
        if let Some(fir) = &self.fir {
            fir.set_route(mode);
        }
        let confirm = direct && backend == AudioBackend::PipeWire && mode == DsdSetting::Dop;
        if invalidate_confirmation || !confirm {
            self.dop_confirm.set_active(false);
        }
        self.dop_confirm.set_visible(confirm);
        self.dsd_note.set_label(match mode {
            DsdSetting::Auto if !direct => "Auto converts DSD to PCM. For Native DSD or DoP, select a named PipeWire sink or an explicit ALSA hw: device.",
            DsdSetting::Auto => "Auto converts DSD to PCM. Forced Native DSD and DoP require compatible hardware.",
            DsdSetting::Native => "Requires native DSD support. There is no PCM fallback. Hardware support is not verified here.",
            DsdSetting::Dop => "Requires a DoP-capable endpoint. There is no PCM fallback. Hardware support is not verified here.",
        });
    }

    fn values(
        &self,
        pcm_rate: PcmRateSetting,
        incoming_files: IncomingFilesSettings,
        appearance: crate::files::AppearanceSettings,
    ) -> PreferencesValues {
        let value = self.device.text();
        let value = value.trim();
        let dsd = self.dsd_mode();
        let (bookmark_autosave, bookmark_min_duration_seconds) =
            self.playback.bookmarks.as_ref().map_or(
                (
                    self.original.bookmark_autosave,
                    self.original.bookmark_min_duration_seconds,
                ),
                BookmarkPrefs::values,
            );
        PreferencesValues {
            window_titles: self.window_titles.values(),
            appearance,
            backend: self.backend(),
            device: if value.is_empty() {
                None
            } else {
                Some(value.to_owned())
            },
            pcm_rate,
            pcm_precision: self.pcm_precision.value(),
            dsd,
            dsd_pcm_fir: dsd_fir::saved_value(self.fir.as_ref(), dsd, self.original.dsd_pcm_fir),
            pipewire_dop_confirmed: self.effective_backend() == AudioBackend::PipeWire
                && dsd == DsdSetting::Dop
                && explicit_dsd_device(AudioBackend::PipeWire, value)
                && self.dop_confirm.is_active(),
            resume_previous: self.playback.resume.is_active(),
            resume_paused: self.playback.pause.is_active(),
            bookmark_autosave,
            incoming_files,
            dsp: self.dsp.values(),
            bookmark_min_duration_seconds,
            stop_after_policy: self.playback.stop_after_policy(),
            network_user_agent: self.network.user_agent(),
            network_proxy_enabled: self.network.proxy_enabled.is_active(),
            network_proxy_endpoint: self.network.proxy_endpoint(),
            rg_source: selected(&RG_SOURCES, &self.playback.source),
            rg_processing: selected(&RG_PROCESSING, &self.playback.processing),
            rg_preamp_db: self.playback.preamp.value(),
            rg_missing_preamp_db: self.playback.missing_preamp.value(),
            library_enabled: self
                .library
                .as_ref()
                .map_or(self.original.library_enabled, |page| {
                    page.enabled.is_active()
                }),
            library_roots: self.library.as_ref().map_or_else(
                || self.original.library_roots.clone(),
                |page| page.folders.paths.borrow().clone(),
            ),
            scan_library_on_startup: self
                .library
                .as_ref()
                .map_or(self.original.scan_library_on_startup, |page| {
                    page.scan.is_active()
                }),
            follow_library_links: self
                .library
                .as_ref()
                .map_or(self.original.follow_library_links, |page| {
                    page.links.is_active()
                }),
            notifications: self.notifications.is_active(),
            notification_templates: self.notification_templates.as_ref().map_or_else(
                || self.original.notification_templates.clone(),
                crate::notification_preferences::Fields::values,
            ),
            prevent_sleep_while_playing: self.prevent_sleep.is_active(),
        }
    }

    fn sync_device_picker(&self) {
        if self.updating.get() {
            return;
        }
        let text = self.device.text();
        let id = text.trim();
        let selected = if id.is_empty() {
            DEFAULT_DEVICE
        } else {
            self.listed
                .borrow()
                .iter()
                .position(|choice| choice.id == id)
                .map_or(MANUAL_DEVICE, |index| index as u32 + NAMED_DEVICES)
        };
        // Changing the list selection to reflect typed text must never rewrite
        // the explicit ID back to System default.
        if self.devices.selected() != selected {
            self.updating.set(true);
            self.devices.set_selected(selected);
            self.updating.set(false);
        }
    }

    fn set_device_from_picker(&self, id: &str) {
        if self.device.text().as_str() == id {
            return;
        }
        // GTK replaces Entry text by deleting then inserting. While applying
        // a dropdown choice, don't let an intermediate text signal change
        // the dropdown back to Default and re-emit its selected notification.
        self.updating.set(true);
        self.device.set_text(id);
        self.updating.set(false);
        self.sync_dsd(true);
    }

    fn devices(self: &Rc<Self>) {
        let generation = self.sequence.get().wrapping_add(1);
        self.sequence.set(generation);
        let backend = self.backend();
        self.updating.set(true);
        self.listed.borrow_mut().clear();
        self.devices.set_model(Some(&device_choices()));
        self.updating.set(false);
        self.sync_device_picker();
        self.devices.set_sensitive(false);
        self.device_note.set_label("Checking output devices…");
        let service = self.service.clone();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(service, FileRequest::PreferencesDevices { backend }).await;
            let Some(form) = weak.upgrade() else {
                return;
            };
            if form.sequence.get() != generation || form.backend() != backend {
                return;
            }
            form.updating.set(true);
            match reply {
                Ok(FileReply::PreferencesDevices(mut choices)) => {
                    choices.retain(|choice| !choice.id.is_empty());
                    let devices = device_choices();
                    for choice in &choices {
                        devices.append(&choice.label);
                    }
                    let typed = form.device.text();
                    let selected = if typed.trim().is_empty() {
                        DEFAULT_DEVICE
                    } else {
                        choices
                            .iter()
                            .position(|item| item.id == typed.trim())
                            .map_or(MANUAL_DEVICE, |i| i as u32 + NAMED_DEVICES)
                    };
                    form.devices.set_model(Some(&devices));
                    form.devices.set_selected(selected);
                    form.devices.set_sensitive(!choices.is_empty());
                    form.device_note.set_label(if selected == MANUAL_DEVICE {
                        "The saved device was not reported. Keep its ID or choose another device."
                    } else if choices.is_empty() {
                        "This output did not report separate devices."
                    } else {
                        ""
                    });
                    *form.listed.borrow_mut() = choices;
                }
                Err(message) => form
                    .device_note
                    .set_label(&format!("Could not list devices: {message}")),
                _ => form.device_note.set_label("No device list was returned."),
            }
            form.updating.set(false);
        });
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum OutputOperation {
    Idle,
    SavingPreferences,
    Applying,
}

fn output_description(backend: AudioBackend, device: Option<&str>) -> String {
    let backend = backend_label(backend);
    match device.filter(|id| !id.is_empty()) {
        Some(device) => format!("{backend} · {device}"),
        None => backend.to_owned(),
    }
}

fn claim_output_offer(pending: &mut Option<SavedOutputOffer>) -> Option<SavedOutputOffer> {
    pending.take_if(|offer| offer.can_apply)
}

struct SavedOutput {
    service: Arc<dyn FileControl>,
    current: gtk::Label,
    pending: gtk::Label,
    outcome: gtk::Label,
    apply: gtk::Button,
    save: glib::WeakRef<gtk::Button>,
    close: glib::WeakRef<gtk::Button>,
    offer: RefCell<Option<SavedOutputOffer>>,
    sequence: Cell<u64>,
    operation: Cell<OutputOperation>,
    refresh_after_operation: Cell<bool>,
}

impl SavedOutput {
    fn add(page: &gtk::Box, service: Arc<dyn FileControl>) -> Rc<Self> {
        let current = note("Checking current output…");
        current.set_widget_name("sound-current-output");
        let pending = note("");
        pending.set_widget_name("sound-saved-output");
        pending.set_visible(false);
        let outcome = note("");
        outcome.set_widget_name("sound-output-apply-result");
        outcome.set_visible(false);
        let apply = gtk::Button::with_label("Apply Saved Output");
        apply.set_halign(gtk::Align::Start);
        apply.set_sensitive(false);
        apply.set_visible(false);
        page.append(&current);
        page.append(&pending);
        page.append(&apply);
        page.append(&outcome);
        let view = Rc::new(Self {
            service,
            current,
            pending,
            outcome,
            apply,
            save: glib::WeakRef::new(),
            close: glib::WeakRef::new(),
            offer: RefCell::new(None),
            sequence: Cell::new(0),
            operation: Cell::new(OutputOperation::Idle),
            refresh_after_operation: Cell::new(false),
        });
        let weak = Rc::downgrade(&view);
        view.apply.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.apply();
            }
        });
        view
    }

    fn result(&self, message: &str) {
        self.outcome.set_label(message);
        self.outcome.set_visible(!message.is_empty());
    }

    fn invalidate(&self) -> u64 {
        let sequence = self.sequence.get().wrapping_add(1);
        self.sequence.set(sequence);
        self.offer.take();
        self.pending.set_visible(false);
        self.apply.set_sensitive(false);
        self.apply.set_visible(false);
        sequence
    }

    fn reflect(&self, status: OutputApplyStatus) {
        if status.current_backend == AudioBackend::Auto {
            self.current
                .set_label("No running output could be confirmed.");
        } else {
            self.current.set_label(&format!(
                "Current output: {}",
                output_description(status.current_backend, status.current_device.as_deref()),
            ));
        }
        if let Some(offer) = &status.pending {
            let description = output_description(offer.backend, Some(&offer.device));
            let hint = if offer.can_apply {
                "Apply the saved output or profile to this route without restarting the player. The playback worker checks whether the current stream can be preserved."
            } else {
                "This saved change is not currently eligible to apply. Stop playback or reconnect the named output, then refresh devices."
            };
            self.pending
                .set_label(&format!("Saved output: {description}. {hint}"));
        }
        self.pending.set_visible(status.pending.is_some());
        self.apply.set_visible(status.pending.is_some());
        self.apply
            .set_sensitive(status.pending.as_ref().is_some_and(|offer| offer.can_apply));
        self.offer.replace(status.pending);
    }

    fn refresh(self: &Rc<Self>) {
        let sequence = self.invalidate();
        if self.operation.get() != OutputOperation::Idle {
            self.refresh_after_operation.set(true);
            return;
        }
        self.refresh_after_operation.set(false);
        let weak = Rc::downgrade(self);
        let service = self.service.clone();
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(service, FileRequest::PreferencesOutputStatus).await;
            let Some(view) = weak.upgrade().filter(|view| {
                view.sequence.get() == sequence && view.operation.get() == OutputOperation::Idle
            }) else {
                return;
            };
            match reply {
                Ok(FileReply::PreferencesOutputStatus(status)) => view.reflect(status),
                Err(reason) => view
                    .current
                    .set_label(&format!("Output unavailable: {reason}")),
                Ok(_) => view
                    .current
                    .set_label("The current output could not be confirmed."),
            }
        });
    }

    fn begin_save(&self) -> bool {
        if self.operation.get() != OutputOperation::Idle {
            return false;
        }
        self.operation.set(OutputOperation::SavingPreferences);
        self.invalidate();
        self.result("");
        true
    }

    fn save_finished(self: &Rc<Self>, saved: bool) {
        self.operation.set(OutputOperation::Idle);
        if saved || self.refresh_after_operation.get() {
            self.refresh();
        } else {
            self.result("Reopen Sound to check which output settings are saved.");
        }
    }

    fn apply_controls_busy(&self, busy: bool) {
        for button in [self.save.upgrade(), self.close.upgrade()]
            .into_iter()
            .flatten()
        {
            button.set_sensitive(!busy);
        }
    }

    fn apply(self: &Rc<Self>) {
        if self.operation.get() != OutputOperation::Idle {
            return;
        }
        let Some(offer) = claim_output_offer(&mut self.offer.borrow_mut()) else {
            return;
        };
        self.operation.set(OutputOperation::Applying);
        self.invalidate();
        self.result("Applying saved output…");
        self.apply_controls_busy(true);
        let weak = Rc::downgrade(self);
        let service = self.service.clone();
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(service, FileRequest::ApplySavedOutput { ticket: offer.ticket }).await;
            let Some(view) = weak.upgrade() else {
                return;
            };
            view.operation.set(OutputOperation::Idle);
            view.apply_controls_busy(false);
            match reply {
                Ok(FileReply::PreferencesOutputStatus(status)) => {
                    let confirmed = status.current_backend == offer.backend
                        && status.current_device.as_deref() == Some(offer.device.as_str())
                        && status.pending.as_ref().is_none_or(|pending| pending.ticket != offer.ticket);
                    let further_change = status.pending.is_some();
                    view.reflect(status);
                    view.result(if !confirmed {
                        "The requested change was not confirmed. See the current route above."
                    } else if further_change {
                        "The requested output change was confirmed. Another saved change is pending."
                    } else {
                        "The requested output change was confirmed."
                    });
                    if view.refresh_after_operation.get() {
                        view.refresh();
                    }
                }
                Err(reason) => {
                    view.result(&format!("Could not apply the saved output: {reason}"));
                    view.refresh();
                }
                Ok(_) => {
                    view.result("The player did not confirm applying the saved output.");
                    view.refresh();
                }
            }
        });
    }
}

fn category_meta(title: &str) -> (&'static str, &'static str) {
    match title {
        "Sound" => ("audio-speakers-symbolic", "Output device, DSD, sample rate and precision"),
        "Playback" => ("media-playback-start-symbolic", "ReplayGain, incoming files, bookmarks and CUE"),
        "DSP" => (
            crate::adwaita_theme::EQUALIZER_ICON,
            "Equalizer, convolver, crossfeed and dithering",
        ),
        "Desktop & Files" => ("folder-symbolic", "File browser, session, playlists and trash"),
        "GUI/Misc" | "Interface" => (
            "preferences-other-symbolic",
            "Notifications, sleep inhibition and window titles",
        ),
        "Appearance" => (
            "applications-graphics-symbolic",
            "GNOME Adwaita theme, spacing and colors",
        ),
        "Media Library" | "Library" => (
            "folder-music-symbolic",
            "Music folders and media library scanning",
        ),
        "Network" => ("network-wired-symbolic", "HTTP proxy and custom User-Agent"),
        "Hotkeys" => ("input-keyboard-symbolic", "Local keyboard shortcuts"),
        "Plugins" => ("system-run-symbolic", "Built-in modules and audio codecs"),
        _ => ("preferences-other-symbolic", "Application settings"),
    }
}

fn collect_label_text(widget: &gtk::Widget, out: &mut String) {
    if let Some(lbl) = widget.downcast_ref::<gtk::Label>() {
        out.push(' ');
        out.push_str(&lbl.label().to_lowercase());
    }
    let mut child = widget.first_child();
    while let Some(item) = child.take() {
        collect_label_text(&item, out);
        child = item.next_sibling();
    }
}

fn install_adwaita_shell(
    sheet: &crate::overlay_dialog::Sheet,
    root: &gtk::Box,
    tabs: &gtk::Notebook,
    footer: &gtk::Box,
    close: &gtk::Button,
    save: &gtk::Button,
    hotkeys_index: Option<u32>,
    status: &gtk::Label,
    hotkeys_footer: &gtk::Box,
) -> adw::ViewStack {
    tabs.set_show_tabs(false);
    tabs.set_show_border(false);
    tabs.set_visible(false);
    root.remove(tabs);
    // Keep the hidden notebook rooted before footer so plugin links keep a live WeakRef
    // and footer stays the last child of root.
    root.prepend(tabs);

    let window_title = adw::WindowTitle::new("Preferences", "Sound");
    sheet.set_header_title_widget(Some(&window_title));

    let sidebar = gtk::Box::new(gtk::Orientation::Vertical, 4);
    sidebar.add_css_class("ddb-prefs-sidebar");
    sidebar.set_width_request(228);
    sidebar.set_hexpand(false);
    let search = gtk::SearchEntry::builder()
        .placeholder_text("Search preferences…")
        .hexpand(true)
        .margin_start(6)
        .margin_end(6)
        .margin_top(6)
        .margin_bottom(4)
        .build();
    search.add_css_class("ddb-prefs-search");
    sidebar.append(&search);

    let nav_list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .build();
    nav_list.add_css_class("navigation-sidebar");
    let nav_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .vexpand(true)
        .child(&nav_list)
        .build();
    sidebar.append(&nav_scroll);

    let nav_empty = adw::StatusPage::builder()
        .icon_name("system-search-symbolic")
        .title("No Results")
        .description("Try a different search.")
        .vexpand(true)
        .visible(false)
        .build();
    nav_empty.add_css_class("compact");
    sidebar.append(&nav_empty);

    let view_stack = adw::ViewStack::builder()
        .hexpand(true)
        .vexpand(true)
        .build();

    let mut entries: Vec<(u32, String, String, gtk::ListBoxRow, String)> = Vec::new();
    let count = tabs.n_pages();
    for idx in 0..count {
        let Some(page_w) = tabs.nth_page(Some(idx)) else {
            continue;
        };
        let label_text = tabs
            .tab_label_text(&page_w)
            .map_or_else(|| format!("Page {}", idx + 1), |s| s.to_string());
        let (icon, subtitle) = category_meta(&label_text);

        // Extract the real child inside ScrolledWindow -> Viewport so
        // adw::PreferencesPage owns native scrolling and clamping without
        // wrapping a detached Viewport (which collapses to blank content).
        let inner = if let Some(scrolled) = page_w.downcast_ref::<gtk::ScrolledWindow>() {
            let child = scrolled.child();
            let content = if let Some(vp) = child
                .as_ref()
                .and_then(|c| c.downcast_ref::<gtk::Viewport>())
            {
                let inner = vp.child();
                vp.set_child(None::<&gtk::Widget>);
                inner
            } else {
                child
            };
            scrolled.set_child(None::<&gtk::Widget>);
            content.unwrap_or_else(|| gtk::Box::new(gtk::Orientation::Vertical, 0).upcast())
        } else {
            tabs.remove_page(Some(idx));
            let placeholder = gtk::Box::new(gtk::Orientation::Vertical, 0);
            tabs.insert_page(
                &placeholder,
                Some(&gtk::Label::new(Some(&label_text))),
                Some(idx),
            );
            page_w
        };
        inner.set_hexpand(true);
        inner.set_vexpand(true);
        let mut hay = format!("{} {}", label_text.to_lowercase(), subtitle.to_lowercase());
        collect_label_text(&inner, &mut hay);

        let pref_page = adw::PreferencesPage::builder()
            .title(glib::markup_escape_text(&label_text))
            .icon_name(icon)
            .hexpand(true)
            .vexpand(true)
            .build();
        // Flatten pref_card() wrappers so adw::PreferencesGroup sits directly inside
        // adw::PreferencesPage without double-nesting groups.
        if let Some(container) = inner.downcast_ref::<gtk::Box>() {
            let mut pending: Option<adw::PreferencesGroup> = None;
            let flush = |pref_page: &adw::PreferencesPage, pending: &mut Option<adw::PreferencesGroup>| {
                if let Some(group) = pending.take() {
                    pref_page.add(&group);
                }
            };
            while let Some(child) = container.first_child() {
                container.remove(&child);
                if let Some(group) = child.downcast_ref::<adw::PreferencesGroup>() {
                    flush(&pref_page, &mut pending);
                    pref_page.add(group);
                } else if let Some(b) = child.downcast_ref::<gtk::Box>() {
                    let only = b
                        .first_child()
                        .filter(|first| first.next_sibling().is_none());
                    if let Some(group) = only.and_downcast::<adw::PreferencesGroup>() {
                        b.remove(&group);
                        flush(&pref_page, &mut pending);
                        pref_page.add(&group);
                        continue;
                    }
                    let group = pending.get_or_insert_with(adw::PreferencesGroup::new);
                    group.add(&child);
                } else {
                    let group = pending.get_or_insert_with(adw::PreferencesGroup::new);
                    group.add(&child);
                }
            }
            flush(&pref_page, &mut pending);
        } else if let Some(group) = inner.downcast_ref::<adw::PreferencesGroup>() {
            pref_page.add(group);
        } else {
            let wrapper_group = adw::PreferencesGroup::new();
            wrapper_group.add(&inner);
            pref_page.add(&wrapper_group);
        }
        let page_name = format!("pref-page-{idx}");
        view_stack.add_titled_with_icon(&pref_page, Some(&page_name), &label_text, icon);

        let row_box = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        row_box.set_margin_top(3);
        row_box.set_margin_bottom(3);
        row_box.set_margin_start(6);
        row_box.set_margin_end(6);
        let img = gtk::Image::from_icon_name(icon);
        img.set_pixel_size(16);
        let lbl = gtk::Label::builder()
            .label(&label_text)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .hexpand(true)
            .build();
        row_box.append(&img);
        row_box.append(&lbl);
        let row = gtk::ListBoxRow::builder().child(&row_box).build();
        nav_list.append(&row);

        if idx == 0 {
            nav_list.select_row(Some(&row));
            window_title.set_title(&label_text);
            window_title.set_subtitle(subtitle);
            view_stack.set_visible_child_name(&page_name);
        }
        entries.push((idx, label_text, subtitle.to_owned(), row, hay));
    }

    let nav_entries = entries.clone();
    let nav_scroll_w = nav_scroll.downgrade();
    let nav_empty_w = nav_empty.downgrade();
    let nav_list_w = nav_list.downgrade();
    search.connect_search_changed(move |entry| {
        let q = entry.text().trim().to_lowercase();
        let mut any = false;
        let mut first_visible: Option<&gtk::ListBoxRow> = None;
        for (_, _, _, row, hay) in &nav_entries {
            let show = q.is_empty() || hay.contains(&q);
            row.set_visible(show);
            if show && first_visible.is_none() {
                first_visible = Some(row);
            }
            any |= show;
        }
        if let Some(list) = nav_list_w.upgrade() {
            let selected_hidden = list.selected_row().is_some_and(|sel| !sel.is_visible());
            if selected_hidden {
                if let Some(row) = first_visible {
                    list.select_row(Some(row));
                }
            }
        }
        if let Some(sc) = nav_scroll_w.upgrade() {
            sc.set_visible(any);
        }
        if let Some(em) = nav_empty_w.upgrade() {
            em.set_visible(!any);
        }
    });
    let nav_entries_act = entries.clone();
    let nav_list_act = nav_list.downgrade();
    search.connect_activate(move |_| {
        if let Some(list) = nav_list_act.upgrade() {
            if let Some((_, _, _, row, _)) = nav_entries_act.iter().find(|(_, _, _, r, _)| r.is_visible()) {
                list.select_row(Some(row));
                row.grab_focus();
            }
        }
    });

    let syncing = Rc::new(Cell::new(false));
    {
        let tabs_weak = tabs.downgrade();
        let syncing = syncing.clone();
        nav_list.connect_row_selected(move |_, row| {
            if syncing.get() {
                return;
            }
            if let (Some(row), Some(tabs)) = (row, tabs_weak.upgrade()) {
                let idx = row.index();
                if idx >= 0 {
                    tabs.set_current_page(Some(idx as u32));
                }
            }
        });
    }

    // Keep Close anchored right before the primary action (Save or Apply) on every tab.
    let hotkeys_apply = hotkeys_footer.last_child().and_downcast::<gtk::Button>();
    if let Some(apply_btn) = &hotkeys_apply {
        hotkeys_footer.remove(apply_btn);
        apply_btn.set_visible(false);
    }
    footer.remove(hotkeys_footer);
    footer.insert_child_after(hotkeys_footer, Some(status));
    if let Some(apply_btn) = &hotkeys_apply {
        footer.insert_child_after(apply_btn, Some(close));
    }

    let wt = window_title.downgrade();
    let vs = view_stack.downgrade();
    let nl = nav_list.downgrade();
    let weak_save = save.downgrade();
    let weak_status = status.downgrade();
    let weak_controls = hotkeys_footer.downgrade();
    let weak_apply = hotkeys_apply.as_ref().map(glib::object::ObjectExt::downgrade);
    tabs.connect_switch_page(move |_, _, page_num| {
        if let Some(stack) = vs.upgrade() {
            stack.set_visible_child_name(&format!("pref-page-{page_num}"));
        }
        let local = hotkeys_index == Some(page_num);
        if let Some(save) = weak_save.upgrade() {
            save.set_visible(!local);
        }
        if let Some(status) = weak_status.upgrade() {
            status.set_visible(!local);
        }
        if let Some(controls) = weak_controls.upgrade() {
            controls.set_visible(local);
        }
        if let Some(apply_btn) = weak_apply.as_ref().and_then(glib::WeakRef::upgrade) {
            apply_btn.set_visible(local);
        }
        for &(idx, ref title, ref sub, ref row, _) in &entries {
            if idx == page_num {
                if let Some(wt) = wt.upgrade() {
                    wt.set_title(title);
                    wt.set_subtitle(sub);
                }
                if let Some(list) = nl.upgrade() {
                    syncing.set(true);
                    list.select_row(Some(row));
                    syncing.set(false);
                }
            }
        }
    });

    let split = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    split.set_vexpand(true);
    split.append(&sidebar);
    split.append(&gtk::Separator::new(gtk::Orientation::Vertical));
    split.append(&view_stack);
    root.prepend(&split);

    footer.add_css_class("ddb-prefs-footer");
    view_stack
}

#[cfg(test)]
fn build(
    parent: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    snapshot: PreferencesSnapshot,
    hotkeys: crate::hotkeys::Runtime,
    title_runtime: crate::window_title::Runtime,
    equalizer: crate::equalizer::Launcher,
    appearance_runtime: crate::appearance::Runtime,
) -> gtk::Window {
    build_sheet(
        parent,
        service,
        snapshot,
        hotkeys,
        title_runtime,
        equalizer,
        appearance_runtime,
    )
    .fallback_window()
    .cloned()
    .expect("test preferences window must not use overlay host")
}

fn build_sheet(
    parent: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    snapshot: PreferencesSnapshot,
    hotkeys: crate::hotkeys::Runtime,
    title_runtime: crate::window_title::Runtime,
    equalizer: crate::equalizer::Launcher,
    appearance_runtime: crate::appearance::Runtime,
) -> crate::overlay_dialog::Sheet {
    let (width, height) = settings_window_size(parent);
    let sheet = crate::overlay_dialog::Sheet::new(parent, "DeaDBeeF Preferences", width, height, true);
    let window = sheet
        .host_window()
        .unwrap_or_else(|| parent.clone().upcast());
    let tabs = gtk::Notebook::new();
    // Keep every category visible at normal window widths without the
    // horizontal tab strip swallowing a category behind scroll arrows.
    tabs.set_tab_pos(gtk::PositionType::Left);
    tabs.set_vexpand(true);
    tabs.set_margin_bottom(8);
    let mut module_settings = plugins::SettingsLinks::default();
    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.append(&tabs);

    let audio = page();
    let (out_group, out_card) = pref_card(
        "Sound output",
        Some("Audio backend, output endpoint and DSD transport"),
    );
    let saved_output = SavedOutput::add(&out_card, service.clone());
    let grid = gtk::Grid::builder()
        .column_spacing(16)
        .row_spacing(10)
        .build();
    let available = snapshot.backends;
    let mut options = available.clone();
    if !options.contains(&snapshot.values.backend) {
        options.push(snapshot.values.backend);
    }
    let labels: Vec<_> = options
        .iter()
        .map(|backend| {
            if available.contains(backend) {
                backend_label(*backend).to_owned()
            } else {
                format!("{} (unavailable)", backend_label(*backend))
            }
        })
        .collect();
    let backend =
        gtk::DropDown::from_strings(&labels.iter().map(String::as_str).collect::<Vec<_>>());
    if let Some(i) = options
        .iter()
        .position(|&option| option == snapshot.values.backend)
    {
        backend.set_selected(i as u32);
    }
    let devices = gtk::DropDown::new(Some(device_choices()), None::<&gtk::Expression>);
    let device = gtk::Entry::builder()
        .placeholder_text("Empty uses the default device")
        .build();
    if let Some(seed) = &snapshot.values.device {
        device.set_text(seed);
    }
    let device_note = note("");
    device_note.set_visible(false);
    device_note.connect_notify_local(Some("label"), |lbl, _| {
        lbl.set_visible(!lbl.label().is_empty());
    });
    let refresh_devices = gtk::Button::builder()
        .icon_name("view-refresh-symbolic")
        .valign(gtk::Align::Center)
        .tooltip_text("Refresh audio output devices")
        .build();
    refresh_devices.add_css_class("flat");
    refresh_devices.add_css_class("circular");
    refresh_devices.update_property(&[gtk::accessible::Property::Label("Refresh Devices")]);
    let dsd = gtk::DropDown::from_strings(&[
        "Auto (convert DSD to PCM)",
        "Native DSD",
        "DSD over PCM (DoP)",
    ]);
    let dsd_note = note("");
    dsd_note.set_visible(false);
    dsd_note.connect_notify_local(Some("label"), |lbl, _| {
        lbl.set_visible(!lbl.label().is_empty());
    });
    let dop_confirm =
        gtk::CheckButton::with_label("I verified that this PipeWire endpoint supports DoP");
    dop_confirm.set_active(snapshot.values.pipewire_dop_confirmed);
    dsd.set_selected(match snapshot.values.dsd {
        DsdSetting::Auto => 0,
        DsdSetting::Native => 1,
        DsdSetting::Dop => 2,
    });
    row(&grid, 0, "Output backend", &backend);
    devices.set_hexpand(true);
    let device_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    device_row.append(&devices);
    device_row.append(&refresh_devices);
    row(&grid, 1, "Output device", &device_row);
    row(&grid, 2, "Device ID", &device);
    grid.attach(&device_note, 1, 3, 1, 1);
    row(&grid, 4, "DSD playback", &dsd);
    grid.attach(&dsd_note, 1, 5, 1, 1);
    grid.attach(&dop_confirm, 1, 6, 1, 1);
    out_card.append(&grid);
    let fir = snapshot.dsd_pcm_fir_available.then(|| {
        let panel = dsd_fir::FirPanel::new(snapshot.values.dsd_pcm_fir);
        out_card.append(&panel.widget);
        panel
    });
    audio.append(&out_group);

    let modern_prefs = crate::adwaita_theme::is_modern();
    let (rate_group, rate_card) = pref_card(if modern_prefs { "PCM sample rate" } else { "" }, None);
    let pcm_rate = RateEditor::new(
        snapshot.values.pcm_rate,
        snapshot.pcm_rate_warning.as_deref(),
    );
    if modern_prefs {
        if let Some(lbl) = pcm_rate.widget.first_child().and_downcast::<gtk::Label>() {
            if lbl.has_css_class("title-4") || lbl.has_css_class("heading") {
                lbl.set_visible(false);
            }
        }
    }
    rate_card.append(&pcm_rate.widget);
    audio.append(&rate_group);

    let (prec_group, prec_card) = pref_card(if modern_prefs { "PCM bit depth" } else { "" }, None);
    let pcm_precision = PrecisionEditor::new(
        snapshot.values.pcm_precision,
        snapshot.pcm_precision_warning.as_deref(),
    );
    if modern_prefs {
        if let Some(lbl) = pcm_precision.widget.first_child().and_downcast::<gtk::Label>() {
            if lbl.has_css_class("title-4") || lbl.has_css_class("heading") {
                lbl.set_visible(false);
            }
        }
    }
    prec_card.append(&pcm_precision.widget);
    audio.append(&prec_group);

    let (prof_group, prof_card) = pref_card(
        "Per-device profile",
        Some("Select PipeWire or ALSA and a stable device ID to edit a separate profile. Use a named PipeWire sink or ALSA hw:CARD=name,DEV=n."),
    );
    let profile_button = gtk::Button::with_label("Edit Device Profile…");
    profile_button.set_halign(gtk::Align::Start);
    prof_card.append(&profile_button);
    audio.append(&prof_group);
    let sound_labels = gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal);
    align_grid_labels(&audio, &sound_labels);
    module_settings.append(&tabs, PluginSettingsPage::Sound, &audio);

    let (playback_page, playback) = PlaybackPage::new(
        &snapshot.values,
        snapshot.bookmarks_available,
        snapshot.incoming_files_warning.as_deref(),
    );
    let cue_settings = gtk::Button::with_label("CUE Import Settings…");
    cue_settings.set_halign(gtk::Align::Start);
    let prefs_window = window.downgrade();
    let cue_service = service.clone();
    cue_settings.connect_clicked(move |_| {
        if let Some(window) = prefs_window.upgrade() {
            crate::cue_settings::show(&window, cue_service.clone());
        }
    });
    let (cue_group, cue_card) = pref_card("CUE Sheets", None);
    cue_card.append(&cue_settings);
    playback_page.append(&cue_group);
    module_settings.append(&tabs, PluginSettingsPage::Playback, &playback_page);
    let dsp = DspPage::new(&window, service.clone(), &snapshot.values.dsp);
    let sound_after_preset = Rc::downgrade(&saved_output);
    dsp.set_output_refresh(move || {
        if let Some(sound) = sound_after_preset.upgrade() {
            sound.refresh();
        }
    });
    let (tools_group, tools_card) = pref_card(
        "Equalizer & Live Rack",
        Some("Graphic EQ, live PCM effect chain and saved rack presets"),
    );
    let tools_flow = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .homogeneous(false)
        .halign(gtk::Align::Start)
        .column_spacing(8)
        .row_spacing(8)
        .max_children_per_line(3)
        .build();
    tools_flow.add_css_class("ddb-clean-flow");
    let equalizer_button = gtk::Button::with_label("Open Graphic Equalizer…");
    let dsp_window = window.downgrade();
    let eq_launch = equalizer.clone();
    equalizer_button.connect_clicked(move |_| {
        if let Some(window) = dsp_window.upgrade() {
            eq_launch.show(&window);
        }
    });
    let rack_button = crate::release_rack::launcher(&window, service.clone(), equalizer.clone());
    let presets = crate::release_rack::named_launcher(&window, service.clone());
    for btn in [&equalizer_button, &rack_button, &presets] {
        btn.add_css_class("ddb-pill-btn");
        tools_flow.insert(btn, -1);
    }
    tools_card.append(&tools_flow);
    dsp.widget.prepend(&tools_group);
    module_settings.append(&tabs, PluginSettingsPage::Dsp, &dsp.widget);
    let desktop = crate::release_preferences::panel(&window, service.clone());
    tabs.append_page(
        &scroll_page(&desktop),
        Some(&gtk::Label::new(Some("Desktop & Files"))),
    );

    let notifications =
        gtk::CheckButton::with_label("Show a desktop notification when the track changes");
    notifications.set_active(snapshot.values.notifications);
    let prevent_sleep = gtk::CheckButton::with_label("Prevent sleep while playing");
    prevent_sleep.set_active(snapshot.values.prevent_sleep_while_playing);
    let interface = page();
    let (if_group, if_card) = pref_card(
        "Desktop integration",
        Some("Notifications, sleep inhibition and window titles"),
    );
    let notification_templates = snapshot.notifications_available.then(|| {
        if_card.append(&notifications);
        crate::notification_preferences::Fields::add(
            &if_card,
            &snapshot.values.notification_templates,
        )
    });
    if snapshot.sleep_inhibition_available {
        if notification_templates.is_some() {
            if_card.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        }
        if_card.append(&prevent_sleep);
        if_card.append(&note("Released when paused or stopped. If your desktop only supports idle inhibition, this does not block system suspend."));
    }
    if crate::adwaita_theme::is_modern() {
        if_card.append(&note("Appearance, color scheme and interface mode can be customized on the Appearance page."));
    } else {
        if_card.append(&note("The player follows the desktop’s GTK appearance. Layout and Design Mode are in the View menu."));
    }
    let window_titles = TitleEntries::add(&if_card, &snapshot.values.window_titles);
    interface.append(&if_group);
    module_settings.append(&tabs, PluginSettingsPage::Interface, &interface);
    let appearance = AppearancePage::new_with_window(snapshot.values.appearance, Some(parent));
    let appearance_index = tabs.append_page(
        &scroll_page(&appearance.widget),
        Some(&gtk::Label::new(Some("Appearance"))),
    );
    let library = snapshot.medialib_available.then(|| {
        let (library_page, library) = LibraryPage::new(&window, &snapshot.values);
        module_settings.append(&tabs, PluginSettingsPage::Library, &library_page);
        library
    });

    let (network_page, network) = NetworkPage::new(&snapshot.values);
    module_settings.append(&tabs, PluginSettingsPage::Network, &network_page);
    let local_keys =
        crate::hotkey_preferences::append_page(&window, &tabs, service.clone(), hotkeys);
    plugins::append_page(&tabs, service.clone(), module_settings);

    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    footer.add_css_class("ddb-status");
    let status = note("Save to see when changes take effect.");
    status.set_hexpand(true);
    let close = gtk::Button::with_label("Close");
    let save = gtk::Button::with_label("Save");
    save.add_css_class("suggested-action");
    saved_output.save.set(Some(&save));
    saved_output.close.set(Some(&close));
    // WM close and Escape must not orphan the receipt of a dispatched Apply.
    let output = Rc::downgrade(&saved_output);
    sheet.connect_close_request(move || {
        if output
            .upgrade()
            .is_some_and(|output| output.operation.get() == OutputOperation::Applying)
        {
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    let hotkeys_index = tabs.page_num(&local_keys.widget);
    let weak_save = save.downgrade();
    let weak_status = status.downgrade();
    let weak_controls = local_keys.footer.downgrade();
    local_keys.footer.set_visible(false);
    tabs.connect_switch_page(move |_, _, page_num| {
        let local = hotkeys_index == Some(page_num);
        if let Some(save) = weak_save.upgrade() {
            save.set_visible(!local);
        }
        if let Some(status) = weak_status.upgrade() {
            status.set_visible(!local);
        }
        if let Some(controls) = weak_controls.upgrade() {
            controls.set_visible(local);
        }
    });
    footer.append(&status);
    footer.append(&close);
    footer.append(&local_keys.footer);
    footer.append(&save);
    sheet.set_default_widget(Some(&save));
    root.append(&footer);
    let adw_stack = crate::adwaita_theme::is_modern().then(|| {
        install_adwaita_shell(
            &sheet,
            &root,
            &tabs,
            &footer,
            &close,
            &save,
            hotkeys_index,
            &status,
            &local_keys.footer,
        )
    });
    sheet.set_child(Some(&root));

    let form = Rc::new(Form {
        service,
        original: snapshot.values,
        options,
        available,
        backend: backend.clone(),
        devices: devices.clone(),
        device: device.clone(),
        device_note,
        profile_button: profile_button.clone(),
        profile_loading: Cell::new(false),
        pcm_rate,
        pcm_precision,
        dsd: dsd.clone(),
        dsd_note,
        fir,
        dop_confirm,
        playback,
        appearance,
        window_titles,
        dsp,
        network,
        library,
        notifications,
        notification_templates,
        prevent_sleep,
        status,
        listed: RefCell::new(Vec::new()),
        updating: Cell::new(false),
        sequence: Cell::new(0),
    });
    let refresh_form = Rc::downgrade(&form);
    let refresh_output = Rc::downgrade(&saved_output);
    refresh_devices.connect_clicked(move |_| {
        if let Some(form) = refresh_form.upgrade() {
            form.devices();
        }
        if let Some(output) = refresh_output.upgrade() {
            output.refresh();
        }
    });
    let weak = Rc::downgrade(&form);
    backend.connect_selected_notify(move |_| {
        if let Some(form) = weak.upgrade() {
            form.device.set_text("");
            form.dsd.set_selected(0);
            form.sync_dsd(true);
            form.devices();
        }
    });
    let weak = Rc::downgrade(&form);
    // Observe the final property value, not the intermediate Editable
    // changed emissions from removal and insertion in set_text().
    device.connect_notify_local(Some("text"), move |_, _| {
        if let Some(form) = weak.upgrade().filter(|form| !form.updating.get()) {
            form.sync_device_picker();
            form.sync_dsd(true);
        }
    });
    let weak = Rc::downgrade(&form);
    dsd.connect_selected_notify(move |_| {
        if let Some(form) = weak.upgrade() {
            form.sync_dsd(true);
        }
    });
    let weak = Rc::downgrade(&form);
    devices.connect_selected_notify(move |picker| {
        let Some(form) = weak.upgrade() else {
            return;
        };
        if form.updating.get() {
            return;
        }
        let id = match picker.selected() {
            DEFAULT_DEVICE => Some(String::new()),
            MANUAL_DEVICE => {
                form.device.grab_focus();
                None
            }
            n if n >= NAMED_DEVICES && n != gtk::INVALID_LIST_POSITION => form
                .listed
                .borrow()
                .get((n - NAMED_DEVICES) as usize)
                .map(|choice| choice.id.clone()),
            _ => None,
        };
        if let Some(id) = id {
            form.set_device_from_picker(&id);
        }
    });

    let weak_form = Rc::downgrade(&form);
    let weak_owner = window.downgrade();
    let output = Rc::downgrade(&saved_output);
    profile_button.connect_clicked(move |_| {
        if let (Some(form), Some(owner), Some(output)) =
            (weak_form.upgrade(), weak_owner.upgrade(), output.upgrade())
        {
            form.open_profile(&owner, &output);
        }
    });

    let weak_sheet = sheet.downgrade();
    close.connect_clicked(move |_| {
        if let Some(sheet) = weak_sheet.upgrade() {
            sheet.close();
        }
    });
    let owner = sheet.downgrade();
    sheet.on_escape(move || {
        if let Some(sheet) = owner.upgrade() {
            sheet.close();
        }
    });
    form.sync_dsd(false);
    form.devices();
    saved_output.refresh();
    save.connect_clicked(move |button| {
        if form.dsp.loading() {
            form.status.set_label("Wait for impulse response validation before saving.");
            return;
        }
        if let Some(problem) = form.dsp.save_problem() {
            tabs.set_current_page(Some(2));
            form.status.set_label(problem);
            return;
        }
        let pcm_rate = match form.pcm_rate.value() {
            Ok(value) => value,
            Err(invalid) => {
                tabs.set_current_page(Some(0));
                form.status.set_label(&invalid.reveal());
                return;
            }
        };
        let incoming_files = match form.playback.incoming.value() {
            Ok(value) => value,
            Err(invalid) => {
                tabs.set_current_page(Some(1));
                form.status.set_label(invalid.reveal());
                return;
            }
        };
        let appearance = match form.appearance.values() {
            Ok(value) => value,
            Err(error) => {
                tabs.set_current_page(Some(appearance_index));
                form.status.set_label(&error.to_string());
                return;
            }
        };
        let values = form.values(pcm_rate, incoming_files, appearance);
        if let Some(fields) = &form.notification_templates {
            if let Err(message) = values.notification_templates.preview() {
                fields.reveal();
                form.status.set_label(&message);
                return;
            }
        }
        if !form.available.contains(&values.backend) {
            form.status.set_label("Select an available output backend.");
            return;
        }
        let backend = form.effective_backend();
        if values.dsd != DsdSetting::Auto
            && !values
                .device
                .as_deref()
                .is_some_and(|id| explicit_dsd_device(backend, id))
        {
            form.status
                .set_label("Choose a named PipeWire sink or an explicit ALSA hw: device.");
            return;
        }
        if backend == AudioBackend::PipeWire
            && values.dsd == DsdSetting::Dop
            && !values.pipewire_dop_confirmed
        {
            form.status
                .set_label("Confirm DoP support for the selected PipeWire endpoint before saving.");
            return;
        }
        if !valid_user_agent(values.network_user_agent.as_deref().unwrap_or_default()) {
            form.status.set_label("User-Agent must contain 1–256 printable ASCII bytes, or be empty to use the default.");
            return;
        }
        if values.network_proxy_enabled && values.network_proxy_endpoint.is_none() {
            form.status.set_label("Enter an HTTP proxy address before enabling the proxy.");
            return;
        }
        if !saved_output.begin_save() {
            return;
        }
        let form = form.clone();
        let button = button.clone();
        let tabs = tabs.clone();
        let adw_stack = adw_stack.clone();
        let title_runtime = title_runtime.clone();
        let saved_output = saved_output.clone();
        let titles = values.window_titles.clone();
        let saved_appearance = values.appearance;
        let appearance_runtime = appearance_runtime.clone();
        let toast_owner = window.downgrade();
        button.set_sensitive(false);
        tabs.set_sensitive(false);
        if let Some(stack) = &adw_stack {
            stack.set_sensitive(false);
        }
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(form.service.clone(), FileRequest::PreferencesSave(Box::new(values))).await;
            let saved = matches!(&reply, Ok(FileReply::Done | FileReply::PreferencesSaved(_)));
            match reply {
                Ok(reply @ (FileReply::Done | FileReply::PreferencesSaved(_))) => {
                    form.pcm_rate.clear_warning();
                    form.pcm_precision.clear_warning();
                    form.appearance.acknowledge_palettes(saved_appearance);
                    appearance_runtime.saved(saved_appearance);
                    if form.playback.incoming.has_warning() {
                        form.playback.incoming.clear_warning();
                    }
                    title_runtime.saved(&titles);
                    let message = if let FileReply::PreferencesSaved(summary) = reply {
                        summary
                    } else {
                        "Saved.".to_owned()
                    };
                    form.status.set_label(&message);
                    if let Some(win) = toast_owner.upgrade() {
                        crate::overlay_dialog::show_toast(&win, &message);
                    }
                }
                Ok(_) => form
                    .status
                    .set_label("The player did not confirm the save."),
                Err(message) => form.status.set_label(&message),
            }
            saved_output.save_finished(saved);
            button.set_sensitive(true);
            tabs.set_sensitive(true);
            if let Some(stack) = &adw_stack {
                stack.set_sensitive(true);
            }
        });
    });
    sheet
}

pub(crate) fn install(
    window: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    notice: &gtk::Label,
    hotkeys: crate::hotkeys::Runtime,
    title_runtime: crate::window_title::Runtime,
    equalizer: crate::equalizer::Launcher,
    appearance_runtime: crate::appearance::Runtime,
) {
    let owner = window.downgrade();
    let notice = notice.downgrade();
    let current: Rc<RefCell<Option<crate::overlay_dialog::WeakSheet>>> = Rc::new(RefCell::new(None));
    let loading = Rc::new(Cell::new(false));
    chrome::action(window, "preferences", move || {
        if let Some(existing) = current
            .borrow()
            .as_ref()
            .and_then(crate::overlay_dialog::WeakSheet::upgrade)
            .filter(|s| s.is_visible())
        {
            existing.present();
            return;
        }
        if loading.replace(true) {
            return;
        }
        let current = current.clone();
        let loading = loading.clone();
        let owner = owner.clone();
        let notice = notice.clone();
        let files = service.clone();
        let hotkeys = hotkeys.clone();
        let title_runtime = title_runtime.clone();
        let equalizer = equalizer.clone();
        let appearance_runtime = appearance_runtime.clone();
        glib::MainContext::default().spawn_local(async move {
            let result = ask(files.clone(), FileRequest::PreferencesLoad).await;
            loading.set(false);
            if let Ok(FileReply::Preferences(snapshot)) = result {
                if let Some(owner) = owner.upgrade() {
                    let dialog = build_sheet(
                        &owner,
                        files,
                        *snapshot,
                        hotkeys,
                        title_runtime,
                        equalizer,
                        appearance_runtime,
                    );
                    *current.borrow_mut() = Some(dialog.downgrade());
                    dialog.present();
                }
            } else if let Some(notice) = notice.upgrade() {
                notice.set_label(
                    &result
                        .err()
                        .unwrap_or_else(|| "Preferences are unavailable".into()),
                );
            }
        });
    });
    if let Some(app) = window.application() {
        app.set_accels_for_action("win.preferences", &["<Control>p"]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtk::gio;
    use std::{
        sync::{
            atomic::{AtomicBool, Ordering},
            Mutex,
        },
        time::{Duration, Instant},
    };

    #[derive(Default)]
    struct PrefService {
        saved: Mutex<Option<PreferencesValues>>,
        output: Mutex<Option<OutputApplyStatus>>,
        applied: Mutex<Vec<u64>>,
        release_apply: AtomicBool,
        reject_save: AtomicBool,
    }

    fn synthetic_offer(ticket: u64, device: &str, can_apply: bool) -> SavedOutputOffer {
        SavedOutputOffer {
            ticket,
            backend: AudioBackend::PipeWire,
            device: device.into(),
            can_apply,
        }
    }

    #[test]
    fn only_authoritatively_enabled_pending_output_can_be_claimed() {
        let original = synthetic_offer(101, "stopped-check-required", false);
        let mut pending = Some(original.clone());
        assert_eq!(claim_output_offer(&mut pending), None);
        assert_eq!(pending, Some(original));
        let ready = synthetic_offer(204, "saved-endpoint", true);
        pending = Some(ready.clone());
        assert_eq!(claim_output_offer(&mut pending), Some(ready));
        assert_eq!(claim_output_offer(&mut pending), None);
    }

    impl FileControl for PrefService {
        fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
            match request {
                FileRequest::PreferencesDevices { backend } => {
                    let choices = if backend == AudioBackend::PipeWire {
                        [
                            ("alsa_output.synthetic.picker", "Synthetic Pro Audio"),
                            ("hw:CARD=SyntheticPicker,DEV=0", "Synthetic ALSA ID"),
                        ]
                        .into_iter()
                        .map(|(id, label)| DeviceChoice {
                            id: id.into(),
                            label: label.into(),
                        })
                        .collect()
                    } else {
                        Vec::new()
                    };
                    Ok(FileReply::PreferencesDevices(choices))
                }
                FileRequest::PreferencesOutputStatus => self
                    .output
                    .lock()
                    .unwrap()
                    .clone()
                    .map(FileReply::PreferencesOutputStatus)
                    .ok_or("fixture could not read the output route".into()),
                FileRequest::PreferencesSave(values) => {
                    if self.reject_save.load(Ordering::Acquire) {
                        return Err("Synthetic preferences write failed".into());
                    }
                    if let Some(output) = self.output.lock().unwrap().as_mut() {
                        output.pending = Some(synthetic_offer(204, "synthetic.saved-first", true));
                    }
                    *self.saved.lock().unwrap() = Some(*values);
                    Ok(FileReply::Done)
                }
                FileRequest::ApplySavedOutput { ticket } => {
                    self.applied.lock().unwrap().push(ticket);
                    if ticket == 777 {
                        let deadline = Instant::now() + Duration::from_secs(4);
                        while !self.release_apply.load(Ordering::Acquire) {
                            if Instant::now() > deadline {
                                return Err("Fixture did not release Apply".into());
                            }
                            std::thread::sleep(Duration::from_millis(4));
                        }
                    }
                    let mut output = self.output.lock().unwrap();
                    let output = output.as_mut().expect("fixture output status");
                    match ticket {
                        204 => {
                            output.pending =
                                Some(synthetic_offer(777, "synthetic.saved-revised", true));
                            Err("Saved output ticket is stale.".into())
                        }
                        777 => {
                            output.current_backend = AudioBackend::PipeWire;
                            output.current_device = Some("synthetic.saved-revised".into());
                            output.pending = None;
                            Ok(FileReply::PreferencesOutputStatus(output.clone()))
                        }
                        _ => Err("Unexpected or denied output ticket.".into()),
                    }
                }
                FileRequest::DeviceProfileLoad {
                    backend: AudioBackend::PipeWire,
                    device,
                } if device == "synthetic.saved-revised" => Ok(FileReply::DeviceProfile {
                    profile: Default::default(),
                    dop_confirmed: false,
                    exists: false,
                }),
                FileRequest::DeviceProfileSave {
                    backend: AudioBackend::PipeWire,
                    device,
                    ..
                } if device == "synthetic.saved-revised" => {
                    self.output.lock().unwrap().as_mut().unwrap().pending =
                        Some(synthetic_offer(888, "synthetic.saved-revised", true));
                    Ok(FileReply::DeviceProfileSaved(
                        crate::files::DeviceProfileSaveEffect::ApplyAfterStop,
                    ))
                }
                _ => Err("unexpected file service request".into()),
            }
        }
    }

    fn descendants<T: glib::object::ObjectType>(widget: &gtk::Widget) -> Vec<T> {
        let mut widgets = widget
            .clone()
            .dynamic_cast::<T>()
            .into_iter()
            .collect::<Vec<_>>();
        let mut child = widget.first_child();
        while let Some(widget) = child.take() {
            widgets.extend(descendants(&widget));
            child = widget.next_sibling();
        }
        widgets
    }

    fn check_button(page: &gtk::Widget, title: &str) -> gtk::CheckButton {
        descendants::<gtk::CheckButton>(page)
            .into_iter()
            .find(|button| button.label().as_deref() == Some(title))
            .unwrap()
    }

    fn button(page: &gtk::Widget, title: &str) -> gtk::Button {
        descendants::<gtk::Button>(page)
            .into_iter()
            .find(|button| button.label().as_deref() == Some(title))
            .unwrap()
    }

    #[test]
    fn network_user_agent_validation_matches_the_local_stream_parser() {
        assert!(valid_user_agent(""));
        assert!(valid_user_agent("Synthetic Player/1.0"));
        assert!(valid_user_agent(&"A".repeat(256)));
        for bad in [" ", "Synthetic\nPlayer", "Клиент", &"A".repeat(257)] {
            assert!(!valid_user_agent(bad), "{bad:?}");
        }
    }

    #[test]
    fn preference_size_reserves_footer_space_in_logical_pixels() {
        assert_eq!(fit_preference_size(800, 450), (690, 394));
        assert_eq!(fit_preference_size(1920, 1080), (690, 550));
        assert_eq!(fit_preference_size(650, 480), (618, 424));
    }

    #[test]
    fn forced_dsd_requires_an_exact_named_pipewire_or_direct_alsa_target() {
        use AudioBackend::*;
        assert_eq!(
            effective_audio_backend(Auto, &[Auto, PipeWire, Alsa, Null]),
            PipeWire
        );
        assert_eq!(effective_audio_backend(Auto, &[Auto, Alsa, Null]), Alsa);
        assert_eq!(effective_audio_backend(Null, &[Auto, PipeWire, Null]), Null);
        for alias in [
            "",
            "default",
            "AuTo",
            "sysdefault",
            "@DEFAULT_AUDIO_SINK@",
            "149",
            "pw\nnode",
        ] {
            assert!(!explicit_dsd_device(PipeWire, alias), "{alias:?}");
        }
        assert!(explicit_dsd_device(PipeWire, "alsa_output.synthetic.dac"));
        assert!(explicit_dsd_device(PipeWire, "synthetic.Вход"));
        assert!(explicit_dsd_device(Alsa, "hw:CARD=Test"));
        for id in ["", "hw:", "default", "plughw:Test"] {
            assert!(!explicit_dsd_device(Alsa, id));
        }
        assert!(!explicit_dsd_device(Null, "alsa_output.synthetic.dac"));
    }

    #[test]
    fn modern_adw_preferences_dialog_maps_sound_page_content() {
        if std::env::var_os("DDB_TEST_ADW_PREFS_GTK").is_none() {
            return;
        }
        crate::adwaita_theme::set_modern_for_test(true);
        adw::init().expect("run modern preferences in Xvfb");
        let app = adw::Application::builder()
            .application_id("io.github.deadbeef_ng.AdwPrefsTest")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>).unwrap();
        let adw_win = adw::ApplicationWindow::builder()
            .application(&app)
            .default_width(1100)
            .default_height(720)
            .build();
        let win: gtk::ApplicationWindow = adw_win.clone().upcast();
        let tv = adw::ToolbarView::new();
        let root_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        tv.set_content(Some(&root_box));
        let ov = crate::overlay_dialog::OverlayHost::install(&win, &tv);
        adw::prelude::AdwApplicationWindowExt::set_content(&adw_win, Some(&ov));
        crate::adwaita_theme::install(&win);
        crate::adwaita_theme::apply(
            &win,
            true,
            crate::files::UiColorScheme::Dark,
            crate::files::UiThemePalette::DeaDBeeF,
            crate::files::UiAccentColor::System,
        );
        win.present();

        let seed = PreferencesValues {
            window_titles: Default::default(),
            appearance: Default::default(),
            backend: AudioBackend::Null,
            device: None,
            pcm_rate: PcmRateSetting::Original,
            pcm_precision: Default::default(),
            dsd: DsdSetting::Auto,
            dsd_pcm_fir: None,
            pipewire_dop_confirmed: false,
            resume_previous: false,
            resume_paused: true,
            bookmark_autosave: false,
            incoming_files: IncomingFilesSettings::default(),
            dsp: crate::files::DspSettings::default(),
            bookmark_min_duration_seconds: 600,
            stop_after_policy: ddb_core::StopAfterPolicy::default(),
            network_user_agent: None,
            network_proxy_enabled: false,
            network_proxy_endpoint: None,
            rg_source: ReplayGainSourceSetting::PlaybackOrder,
            rg_processing: ReplayGainProcessingSetting::None,
            rg_preamp_db: 0.0,
            rg_missing_preamp_db: 0.0,
            library_enabled: true,
            library_roots: Vec::new(),
            scan_library_on_startup: true,
            follow_library_links: false,
            notifications: false,
            notification_templates: Default::default(),
            prevent_sleep_while_playing: false,
        };
        let service = Arc::new(PrefService::default());
        let appearance_runtime = crate::appearance::decorate(&root_box, seed.appearance);
        let snapshot = PreferencesSnapshot {
            values: seed,
            current_backend: AudioBackend::Null,
            backends: vec![AudioBackend::Auto, AudioBackend::Null],
            dsd_pcm_fir_available: false,
            pcm_rate_warning: None,
            pcm_precision_warning: None,
            incoming_files_warning: None,
            bookmarks_available: true,
            notifications_available: true,
            sleep_inhibition_available: true,
            medialib_available: true,
        };
        let sheet = build_sheet(
            &win,
            service.clone(),
            snapshot,
            crate::hotkeys::Runtime::new(Vec::new()),
            crate::window_title::Runtime::default(),
            crate::equalizer::install(&win, service, appearance_runtime.bars()),
            appearance_runtime,
        );
        sheet.present();

        let card = sheet.card_widget();
        let ctx = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(4);
        let mapped_output_label = || {
            descendants::<gtk::Label>(&card)
                .into_iter()
                .find(|l| l.label() == "Output backend" && l.is_mapped() && l.width() > 0 && l.height() > 0)
        };
        while mapped_output_label().is_none() {
            for _ in 0..32 {
                if !ctx.pending() {
                    break;
                }
                ctx.iteration(false);
            }
            assert!(
                Instant::now() < deadline,
                "modern adw::PreferencesPage 'Output backend' label was never mapped with non-zero size"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let lbl = mapped_output_label().unwrap();
        assert!(lbl.width() > 0 && lbl.height() > 0);
        let vs = descendants::<adw::ViewStack>(&card);
        assert!(!vs.is_empty(), "expected adw::ViewStack inside modern preferences");
        let groups = descendants::<adw::PreferencesGroup>(&card);
        assert!(!groups.is_empty(), "expected adw::PreferencesGroup inside modern preferences");
        sheet.close();
        win.close();
    }

    #[test]
    fn preferences_save_typed_playback_library_and_interface_values() {
        if std::env::var_os("DDB_TEST_GTK").is_none() {
            return;
        }
        // This test exercises the Classic Mode gtk::Notebook fallback layout explicitly.
        crate::adwaita_theme::set_modern_for_test(false);
        adw::init().expect("run preferences in a private Xvfb session");
        let app = gtk::Application::builder()
            .application_id("io.github.deadbeef_ng.PreferencesTest")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>).unwrap();
        let player_root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let parent = gtk::ApplicationWindow::builder()
            .application(&app)
            .child(&player_root)
            .build();
        let first = PathBuf::from("/synthetic/First Tunes");
        let second = PathBuf::from("/synthetic/More Tunes");
        let seed = PreferencesValues {
            window_titles: Default::default(),
            appearance: Default::default(),
            backend: AudioBackend::Null,
            device: None,
            pcm_rate: PcmRateSetting::Original,
            pcm_precision: Default::default(),
            dsd: DsdSetting::Auto,
            dsd_pcm_fir: None,
            pipewire_dop_confirmed: false,
            resume_previous: false,
            resume_paused: true,
            bookmark_autosave: false,
            incoming_files: IncomingFilesSettings::default(),
            dsp: crate::files::DspSettings::default(),
            bookmark_min_duration_seconds: 600,
            stop_after_policy: ddb_core::StopAfterPolicy::default(),
            network_user_agent: None,
            network_proxy_enabled: false,
            network_proxy_endpoint: None,
            rg_source: ReplayGainSourceSetting::PlaybackOrder,
            rg_processing: ReplayGainProcessingSetting::None,
            rg_preamp_db: 0.0,
            rg_missing_preamp_db: 0.0,
            library_enabled: true,
            library_roots: vec![first.clone(), second.clone()],
            scan_library_on_startup: true,
            follow_library_links: false,
            notifications: false,
            notification_templates: Default::default(),
            prevent_sleep_while_playing: false,
        };
        let service = Arc::new(PrefService::default());
        *service.output.lock().unwrap() = Some(OutputApplyStatus {
            current_backend: AudioBackend::Null,
            current_device: Some("null".into()),
            pending: Some(synthetic_offer(101, "synthetic.waiting-stop", false)),
        });
        let appearance_runtime = crate::appearance::decorate(&player_root, seed.appearance);
        let window = build(
            &parent,
            service.clone(),
            PreferencesSnapshot {
                values: seed.clone(),
                pcm_rate_warning: None,
                pcm_precision_warning: None,
                incoming_files_warning: None,
                backends: vec![
                    AudioBackend::Auto,
                    AudioBackend::PipeWire,
                    AudioBackend::Alsa,
                    AudioBackend::Null,
                ],
                current_backend: AudioBackend::Null,
                bookmarks_available: true,
                dsd_pcm_fir_available: false,
                medialib_available: true,
                notifications_available: true,
                sleep_inhibition_available: true,
            },
            crate::hotkeys::Runtime::new(crate::hotkeys::defaults()),
            crate::window_title::Runtime::default(),
            crate::equalizer::install(&parent, service.clone(), appearance_runtime.bars()),
            appearance_runtime,
        );
        window.present();
        let notebook = descendants::<gtk::Notebook>(window.upcast_ref())
            .pop()
            .unwrap();
        assert!((0..notebook.n_pages()).all(|index| {
            notebook
                .nth_page(Some(index))
                .and_downcast::<gtk::ScrolledWindow>()
                .is_some()
        }));
        let footer = window.child().unwrap().last_child().unwrap();
        if std::env::var("DDB_TEST_PREFERENCES_NARROW_GTK").as_deref() == Ok("1") {
            // Xvfb 1300×900 at GDK_SCALE=2 yields a 650×450 logical display.
            assert_eq!(window.default_size(), (618, 394));
            let context = glib::MainContext::default();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while footer.width() == 0 || footer.height() == 0 {
                context.iteration(false);
                assert!(
                    std::time::Instant::now() < deadline,
                    "preferences footer not allocated"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert!(window.width() <= 618, "window width {}", window.width());
            assert!(window.height() <= 394, "window height {}", window.height());
            let footer_buttons: Vec<_> = descendants::<gtk::Button>(&footer)
                .into_iter()
                .filter(gtk::prelude::WidgetExt::is_mapped)
                .collect();
            assert_eq!(footer_buttons.len(), 2);
            for button in footer_buttons {
                let bounds = button.compute_bounds(&window).unwrap();
                assert!(bounds.x() + bounds.width() <= window.width() as f32);
                assert!(bounds.y() + bounds.height() <= window.height() as f32);
            }
        }
        assert!(descendants::<gtk::Button>(&footer)
            .iter()
            .any(|button| button.label().as_deref() == Some("Save")));
        let tab_labels: Vec<_> = (0..notebook.n_pages())
            .map(|index| {
                notebook
                    .tab_label_text(&notebook.nth_page(Some(index)).unwrap())
                    .unwrap()
            })
            .collect();
        assert_eq!(
            tab_labels,
            [
                "Sound",
                "Playback",
                "DSP",
                "Desktop & Files",
                "GUI/Misc",
                "Appearance",
                "Media Library",
                "Network",
                "Hotkeys",
                "Plugins"
            ]
        );

        let sound = notebook.nth_page(Some(0)).unwrap();
        let sound_label = |name| {
            descendants::<gtk::Label>(&sound)
                .into_iter()
                .find(|label| label.widget_name() == name)
                .unwrap()
        };
        let actual_output = sound_label("sound-current-output");
        let saved_device = sound_label("sound-saved-output");
        let apply_report = sound_label("sound-output-apply-result");
        let apply = button(&sound, "Apply Saved Output");
        let wait = |ready: &dyn Fn() -> bool| {
            let context = glib::MainContext::default();
            let deadline = Instant::now() + Duration::from_secs(4);
            while !ready() {
                for _ in 0..16 {
                    if !context.pending() {
                        break;
                    }
                    context.iteration(false);
                }
                assert!(
                    Instant::now() < deadline,
                    "saved output state was not acknowledged"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        wait(&|| apply.is_visible());
        assert!(!apply.is_sensitive());
        assert!(actual_output.label().contains("Null output"));
        assert!(saved_device.label().contains("press Stop"));
        apply.emit_clicked();

        let output = descendants::<gtk::Grid>(&sound).remove(0);
        let backend = output
            .child_at(1, 0)
            .and_downcast::<gtk::DropDown>()
            .unwrap();
        let listed_devices = output
            .child_at(1, 1)
            .and_downcast::<gtk::DropDown>()
            .unwrap();
        let target = output.child_at(1, 2).and_downcast::<gtk::Entry>().unwrap();
        let mode = output
            .child_at(1, 4)
            .and_downcast::<gtk::DropDown>()
            .unwrap();
        let verified = output
            .child_at(1, 6)
            .and_downcast::<gtk::CheckButton>()
            .unwrap();
        assert!(!mode.is_sensitive(), "Null always converts to PCM");
        assert_eq!(mode.selected(), 0);
        backend.set_selected(1);
        assert!(!mode.is_sensitive(), "a backend alone is not a device");
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !listed_devices.is_sensitive() {
            context.iteration(false);
            assert!(
                Instant::now() < deadline,
                "synthetic device list did not arrive"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let first_named = "alsa_output.synthetic.picker";
        let second_named = "hw:CARD=SyntheticPicker,DEV=0";
        listed_devices.set_selected(NAMED_DEVICES);
        assert_eq!(target.text(), first_named);
        mode.set_selected(2);
        verified.set_active(true);
        for (index, id) in [
            (NAMED_DEVICES + 1, second_named),
            (NAMED_DEVICES, first_named),
        ]
        .into_iter()
        .cycle()
        .take(20)
        {
            // b6 re-reads the picker during the empty intermediate Entry text.
            // A regression here can prevent this synchronous GTK call returning.
            listed_devices.set_selected(index);
            assert_eq!(listed_devices.selected(), index);
            assert_eq!(target.text(), id);
            assert_eq!(
                mode.selected(),
                2,
                "valid draft route must not transiently reset"
            );
            assert!(verified.is_visible() && !verified.is_active());
        }
        assert!(service.saved.lock().unwrap().is_none());
        listed_devices.set_selected(DEFAULT_DEVICE);
        assert!(target.text().is_empty());
        assert!(!mode.is_sensitive() && !verified.is_active());
        assert_eq!(mode.selected(), 0);
        target.set_text("@DEFAULT_AUDIO_SINK@");
        assert!(
            !mode.is_sensitive(),
            "the routing alias is not an explicit sink"
        );
        target.set_text("alsa_output.synthetic.a");
        assert_eq!(listed_devices.selected(), MANUAL_DEVICE);
        assert_eq!(target.text(), "alsa_output.synthetic.a");
        assert!(mode.is_sensitive());
        mode.set_selected(1);
        assert!(
            !verified.is_visible(),
            "Native does not use the DoP assertion"
        );
        mode.set_selected(2);
        assert!(verified.is_visible() && !verified.is_active());
        button(window.upcast_ref(), "Save").emit_clicked();
        assert!(descendants::<gtk::Label>(window.upcast_ref())
            .iter()
            .any(|label| { label.label().contains("Confirm DoP support") }));
        verified.set_active(true);
        target.set_text("alsa_output.synthetic.b");
        assert!(
            !verified.is_active(),
            "new named endpoint invalidates DoP confirmation"
        );
        verified.set_active(true);
        mode.set_selected(1);
        mode.set_selected(2);
        assert!(
            !verified.is_active(),
            "changing the DSD mode invalidates confirmation"
        );
        verified.set_active(true);
        backend.set_selected(2);
        assert!(!verified.is_active() && !mode.is_sensitive());
        assert_eq!(mode.selected(), 0);
        target.set_text("hw:CARD=Synthetic");
        assert!(mode.is_sensitive());
        mode.set_selected(2);
        assert!(
            !verified.is_visible(),
            "ALSA hw does not use the PipeWire confirmation"
        );
        backend.set_selected(0);
        assert!(!mode.is_sensitive(), "Auto still needs an explicit device");
        target.set_text("alsa_output.synthetic.final");
        assert!(
            mode.is_sensitive(),
            "Auto resolves to the first available backend, not current Null"
        );
        mode.set_selected(2);
        assert!(verified.is_visible() && !verified.is_active());
        verified.set_active(true);

        let rate_panel = descendants::<gtk::Box>(&sound)
            .into_iter()
            .find(|panel| panel.widget_name() == "pcm-rate-settings")
            .unwrap();
        let rate_grid = descendants::<gtk::Grid>(rate_panel.upcast_ref()).remove(0);
        let rate_mode = rate_grid
            .child_at(1, 0)
            .and_downcast::<gtk::DropDown>()
            .unwrap();
        let rate_entry = |n| {
            rate_grid
                .child_at(1, n)
                .and_downcast::<gtk::Entry>()
                .unwrap()
        };
        let fixed = rate_entry(1);
        let fallback = rate_entry(2);
        let family_44 = rate_entry(3);
        let family_48 = rate_entry(4);
        let visible = |entry: &gtk::Entry| gtk::prelude::WidgetExt::is_visible(entry);
        assert_eq!(rate_mode.selected(), 0);
        assert!(!visible(&fixed) && !visible(&fallback) && !visible(&family_44));
        rate_mode.set_selected(1);
        assert!(visible(&fixed) && !visible(&fallback) && !visible(&family_48));
        fixed.set_text("48000.0");
        button(window.upcast_ref(), "Save").emit_clicked();
        assert!(service.saved.lock().unwrap().is_none());
        assert!(fixed.has_css_class("error"));
        fixed.set_text("96000");
        assert!(!fixed.has_css_class("error"));
        rate_mode.set_selected(0);
        assert!(!visible(&fixed));
        rate_mode.set_selected(1);
        assert_eq!(fixed.text(), "96000");

        rate_mode.set_selected(2);
        assert!(!visible(&fixed) && visible(&fallback) && visible(&family_44));
        assert!(visible(&family_48));
        fallback.set_text("7999");
        button(window.upcast_ref(), "Save").emit_clicked();
        assert!(service.saved.lock().unwrap().is_none());
        assert!(fallback.has_css_class("error"));
        fallback.set_text("32000");
        family_44.set_text("88200");
        family_48.set_text("44100"); // 48 kHz sources may target another family.

        let precision = descendants::<gtk::Box>(&sound)
            .into_iter()
            .find(|panel| panel.widget_name() == "pcm-precision-settings")
            .unwrap();
        let override_depth = descendants::<gtk::DropDown>(precision.upcast_ref()).remove(0);
        let widen_8 = check_button(precision.upcast_ref(), "Widen 8-bit PCM to 16-bit");
        let widen_16 = check_button(precision.upcast_ref(), "Widen 16-bit PCM to 24-bit");
        assert_eq!(override_depth.model().unwrap().n_items(), 4);
        assert_eq!(override_depth.selected(), 0);
        assert!(!widen_8.is_active() && !widen_16.is_active());
        widen_8.set_active(true);
        widen_16.set_active(true);
        for index in 1..=3 {
            override_depth.set_selected(index);
            assert!(!widen_8.is_sensitive() && !widen_16.is_sensitive());
            assert!(widen_8.is_active() && widen_16.is_active());
        }
        override_depth.set_selected(0);
        assert!(widen_8.is_sensitive() && widen_16.is_sensitive());
        override_depth.set_selected(2);

        let playback = notebook.nth_page(Some(1)).unwrap();
        let incoming_panel = descendants::<gtk::Box>(&playback)
            .into_iter()
            .find(|panel| panel.widget_name() == "incoming-files-settings")
            .unwrap();
        let incoming_grid = descendants::<gtk::Grid>(incoming_panel.upcast_ref()).remove(0);
        let destination = incoming_grid
            .child_at(1, 0)
            .and_downcast::<gtk::DropDown>()
            .unwrap();
        let name = incoming_grid
            .child_at(1, 1)
            .and_downcast::<gtk::Entry>()
            .unwrap();
        let append = check_button(
            incoming_panel.upcast_ref(),
            "Append incoming media without starting playback",
        );
        assert_eq!(destination.selected(), 0);
        assert!(!name.is_sensitive() && !append.is_active());
        assert_eq!(name.text(), "Default");
        destination.set_selected(1);
        assert!(name.is_sensitive());
        name.set_text(" ");
        button(window.upcast_ref(), "Save").emit_clicked();
        assert!(service.saved.lock().unwrap().is_none());
        assert!(name.has_css_class("error"));
        assert_eq!(notebook.current_page(), Some(1));
        name.set_text("  Incoming μ  ");
        assert!(!name.has_css_class("error"));
        append.set_active(true);
        destination.set_selected(2);
        assert!(!name.is_sensitive() && append.is_active());
        destination.set_selected(1);
        assert_eq!(name.text(), "  Incoming μ  ");

        let pause = check_button(&playback, "Always resume in a paused state");
        assert!(!pause.is_sensitive());
        assert!(pause.is_active());
        let resume = check_button(&playback, "Resume the previous session on startup");
        resume.set_active(true);
        assert!(pause.is_sensitive());
        pause.set_active(false);
        let autosave = check_button(
            &playback,
            "Automatically save bookmarks for long local tracks",
        );
        let minimum = descendants::<gtk::SpinButton>(&playback).remove(0);
        assert!(!autosave.is_active() && !minimum.is_sensitive());
        assert_eq!(minimum.value_as_int(), 600);
        autosave.set_active(true);
        assert!(minimum.is_sensitive());
        minimum.set_value(1200.0);
        check_button(&playback, "Reset after stopping at the current track").set_active(false);
        check_button(&playback, "Reset after stopping at the end of the queue").set_active(false);
        let replaygain = descendants::<gtk::Grid>(&playback).remove(0);
        replaygain
            .child_at(1, 0)
            .and_downcast::<gtk::DropDown>()
            .unwrap()
            .set_selected(2);
        replaygain
            .child_at(1, 1)
            .and_downcast::<gtk::DropDown>()
            .unwrap()
            .set_selected(3);
        replaygain
            .child_at(1, 2)
            .and_downcast::<gtk::Scale>()
            .unwrap()
            .set_value(14.0);
        replaygain
            .child_at(1, 3)
            .and_downcast::<gtk::Scale>()
            .unwrap()
            .set_value(-3.4);

        let dsp = notebook.nth_page(Some(2)).unwrap();
        let dsp_picker = |name| {
            descendants::<gtk::DropDown>(&dsp)
                .into_iter()
                .find(|picker| picker.widget_name() == name)
                .unwrap()
        };
        dsp_picker("dsp-crossfeed").set_selected(3);
        dsp_picker("dsp-dither").set_selected(2);
        button(&dsp, "Customize Order").emit_clicked();
        let rack = descendants::<gtk::ListBox>(&dsp)
            .into_iter()
            .find(|list| list.widget_name() == "pcm-dsp-rack-list")
            .unwrap();
        rack.select_row(rack.row_at_index(2).as_ref());
        button(&dsp, "Move Up").emit_clicked();
        let gui = notebook.nth_page(Some(4)).unwrap();
        let enable = check_button(&gui, "Show a desktop notification when the track changes");
        let section = descendants::<gtk::Expander>(&gui)
            .into_iter()
            .find(|value| value.label().as_deref() == Some("Notification text"))
            .unwrap();
        section.set_expanded(true);
        let grid = section.child().and_downcast::<gtk::Grid>().unwrap();
        let field = |n| grid.child_at(1, n).and_downcast::<gtk::Entry>().unwrap();
        let sample = grid.child_at(1, 2).and_downcast::<gtk::Label>().unwrap();
        field(0).set_text("Listening to %title%");
        field(1).set_text("%playback_time%");
        assert!(sample.label().contains("unavailable at track start"));
        button(window.upcast_ref(), "Save").emit_clicked();
        assert!(service.saved.lock().unwrap().is_none());
        field(1).set_text("By %artist%");
        assert_eq!(
            sample.label(),
            "Listening to Sample Track\nBy Sample Artist"
        );
        assert!(!enable.is_active());
        enable.set_active(true);
        let appearance = notebook.nth_page(Some(5)).unwrap();
        let appearance_spacing = descendants::<gtk::DropDown>(&appearance).pop().unwrap();
        assert_eq!(appearance_spacing.selected(), 1);
        appearance_spacing.set_selected(2);
        let alternating = check_button(&appearance, "Shade alternating playlist rows");
        assert!(!alternating.is_active());
        alternating.set_active(true);
        let selection_override = check_button(&appearance, "Override selected-row colors");
        selection_override.set_active(true);
        let playlist_palette_mounted = || {
            player_root
                .css_classes()
                .iter()
                .any(|class| class.starts_with("ddb-playlist-palette-"))
        };
        let bar_override = check_button(&appearance, "Override bar colors");
        bar_override.set_active(true);
        let bars_palette_mounted = || {
            player_root
                .css_classes()
                .iter()
                .any(|class| class.starts_with("ddb-bars-palette-"))
        };
        assert!(!playlist_palette_mounted());
        let tab_override = check_button(&appearance, "Override playlist tab colors");
        tab_override.set_active(true);
        check_button(
            &appearance,
            "Use a different text color for a playing inactive tab",
        )
        .set_active(true);
        let tab_palette_mounted = || {
            player_root
                .css_classes()
                .iter()
                .any(|class| class.starts_with("ddb-tab-palette-"))
        };
        assert!(!bars_palette_mounted());
        assert!(!tab_palette_mounted());

        assert!(!player_root.has_css_class("ddb-relaxed"));
        assert!(!player_root.has_css_class("ddb-alternating"));

        let library = notebook.nth_page(Some(6)).unwrap();
        let enable = check_button(&library, "Enable Media Library");
        let add = button(&library, "Add Folder…");
        enable.set_active(false);
        assert!(!add.is_sensitive());
        enable.set_active(true);
        assert!(add.is_sensitive());
        let view = descendants::<gtk::ListView>(&library).remove(0);
        let selected = view.model().and_downcast::<gtk::SingleSelection>().unwrap();
        assert_eq!(selected.n_items(), 2);
        let remove = button(&library, "Remove");
        assert!(!remove.is_sensitive());
        selected.set_selected(0);
        assert!(remove.is_sensitive());
        remove.emit_clicked();
        assert_eq!(selected.n_items(), 1);
        assert!(!remove.is_sensitive());
        check_button(&library, "Scan music folders on startup").set_active(false);
        check_button(&library, "Follow symbolic links within music folders").set_active(true);

        let local = FolderList::new(vec![first.clone()]);
        assert!(!local.append(first));
        assert!(local.append(second.clone()));
        assert_eq!(local.labels.n_items(), 2);
        assert_eq!(local.selection.selected(), 1);
        assert!(local.remove_selected());
        assert_eq!(local.labels.n_items(), 1);

        let sleep = check_button(&gui, "Prevent sleep while playing");
        assert!(!sleep.is_active());
        sleep.set_active(true);

        let network = notebook.nth_page(Some(7)).unwrap();
        let proxy = check_button(&network, "Use an HTTP proxy for plain HTTP streams");
        let grids = descendants::<gtk::Grid>(&network);
        let agent = grids[0]
            .child_at(1, 0)
            .and_downcast::<gtk::Entry>()
            .unwrap();
        let endpoint = grids[1]
            .child_at(1, 0)
            .and_downcast::<gtk::Entry>()
            .unwrap();
        assert!(!endpoint.is_sensitive());
        agent.set_text("Синтетика");
        button(window.upcast_ref(), "Save").emit_clicked();
        assert!(descendants::<gtk::Label>(window.upcast_ref())
            .iter()
            .any(|label| { label.label().contains("printable ASCII") }));
        agent.set_text("Synthetic Player/1.0");
        proxy.set_active(true);
        assert!(endpoint.is_sensitive());
        button(window.upcast_ref(), "Save").emit_clicked();
        assert!(descendants::<gtk::Label>(window.upcast_ref())
            .iter()
            .any(|label| { label.label().contains("Enter an HTTP proxy address") }));
        endpoint.set_text("http://192.0.2.1:3128");

        assert!(!player_root.has_css_class("ddb-relaxed"));
        assert!(!player_root.has_css_class("ddb-alternating"));
        assert!(service.saved.lock().unwrap().is_none());
        let save = button(window.upcast_ref(), "Save");
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(4);
        service.reject_save.store(true, Ordering::Release);
        save.emit_clicked();
        while !save.is_sensitive() {
            context.iteration(false);
            assert!(
                Instant::now() < deadline,
                "Failed Save was not acknowledged"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(descendants::<gtk::Label>(window.upcast_ref())
            .iter()
            .any(|label| { label.label() == "Synthetic preferences write failed" }));
        assert!(!player_root.has_css_class("ddb-relaxed"));
        assert!(!player_root.has_css_class("ddb-alternating"));
        assert!(service.saved.lock().unwrap().is_none());
        assert!(!playlist_palette_mounted());
        assert!(!bars_palette_mounted());
        assert!(!tab_palette_mounted());
        service.reject_save.store(false, Ordering::Release);
        save.emit_clicked();
        let deadline = Instant::now() + Duration::from_secs(4);
        let expected = PreferencesValues {
            window_titles: Default::default(),
            appearance: crate::files::AppearanceSettings {
                playlist_density: crate::files::PlaylistDensity::Relaxed,
                alternating_rows: true,
                selection_palette: crate::files::PlaylistSelectionPalette::parse_pair(
                    "#ffffff", "#182a4d",
                )
                .unwrap(),
                bar_palette: crate::files::PlaybackBarsPalette::parse_pair("#5fd9ac", "#1c2a34")
                    .unwrap(),
                tab_palette: crate::files::PlaylistTabsPalette::parse_group(
                    "#1c2735", "#263a52", "#e2f0f6", "#fff9dc", "#ffda64",
                )
                .unwrap(),
                ..Default::default()
            },
            backend: AudioBackend::Auto,
            device: Some("alsa_output.synthetic.final".into()),
            pcm_rate: PcmRateSetting::Family {
                fallback_hz: 32_000,
                hz_44100_family: 88_200,
                hz_48000_family: 44_100,
            },
            pcm_precision: crate::files::PcmPrecisionSetting {
                widen_8_to_16: true,
                widen_16_to_24: true,
                override_precision: Some(crate::files::PcmPrecisionOverride::S24),
            },
            dsd: DsdSetting::Dop,
            pipewire_dop_confirmed: true,
            resume_previous: true,
            resume_paused: false,
            bookmark_autosave: true,
            bookmark_min_duration_seconds: 1200,
            incoming_files: IncomingFilesSettings {
                target: crate::files::IncomingFilesTarget::Named("  Incoming μ  ".into()),
                enqueue_by_default: true,
                add_in_new_playlist: true,
                autoplay_playlist_on_open: Some(true),
            },
            dsp: crate::files::DspSettings {
                rack: crate::files::DspRackSetting::Custom(vec![
                    crate::files::DspRackStage::GraphicEq,
                    crate::files::DspRackStage::Bs2b,
                    crate::files::DspRackStage::ParametricEq,
                ]),
                bs2b: crate::files::Bs2bSetting::JanMeier,
                dither: crate::files::DitherSetting::NoiseShaped,
                fir_wav: None,
            },
            stop_after_policy: StopAfterPolicy {
                track_once: false,
                album_once: true,
                queue_once: false,
            },
            network_user_agent: Some("Synthetic Player/1.0".into()),
            network_proxy_enabled: true,
            network_proxy_endpoint: Some("http://192.0.2.1:3128".into()),
            rg_source: ReplayGainSourceSetting::Album,
            rg_processing: ReplayGainProcessingSetting::GainAndPreventClipping,
            rg_preamp_db: 12.0,
            rg_missing_preamp_db: -3.4,
            library_roots: vec![second],
            scan_library_on_startup: false,
            follow_library_links: true,
            notifications: true,
            notification_templates: ddb_desktop::notification_format::Templates {
                title: "Listening to %title%".into(),
                body: "By %artist%".into(),
            },
            prevent_sleep_while_playing: true,
            ..seed
        };
        let saved = loop {
            for _ in 0..32 {
                if !context.pending() {
                    break;
                }
                context.iteration(false);
            }
            if player_root.has_css_class("ddb-relaxed")
                && player_root.has_css_class("ddb-alternating")
            {
                let values = service
                    .saved
                    .lock()
                    .unwrap()
                    .take()
                    .expect("save acknowledged");
                assert_eq!(values, expected);
                break values;
            }
            assert!(
                Instant::now() < deadline,
                "Save acknowledgment did not update the existing player"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        notebook.set_current_page(Some(0));
        wait(&|| apply.is_sensitive() && saved_device.label().contains("synthetic.saved-first"));
        assert!(actual_output.label().contains("Null output"));
        // Editing the draft is neither an output request nor a new offer.
        target.set_text("synthetic.unsaved-draft");
        assert!(saved_device.label().contains("synthetic.saved-first"));
        assert!(service.applied.lock().unwrap().is_empty());
        assert!(descendants::<gtk::Label>(&footer)
            .iter()
            .any(|label| label.label() == "Saved."));
        apply.emit_clicked();
        apply.emit_clicked();
        wait(&|| apply.is_sensitive() && saved_device.label().contains("synthetic.saved-revised"));
        assert_eq!(*service.applied.lock().unwrap(), [204]);
        assert!(apply_report.label().contains("ticket is stale"));
        assert!(actual_output.label().contains("Null output"));
        apply.emit_clicked();
        wait(&|| service.applied.lock().unwrap().as_slice() == [204, 777]);
        let close = button(&footer, "Close");
        assert!(!close.is_sensitive());
        close.emit_clicked();
        window.close();
        assert!(
            window.is_visible(),
            "a dispatched Apply must present its receipt"
        );
        assert_eq!(apply_report.label(), "Applying saved output…");
        service.release_apply.store(true, Ordering::Release);
        wait(&|| !apply.is_visible() && actual_output.label().contains("synthetic.saved-revised"));
        assert!(close.is_sensitive());
        assert_eq!(*service.applied.lock().unwrap(), [204, 777]);
        assert_eq!(
            apply_report.label(),
            "The requested output change was confirmed."
        );
        assert_eq!(target.text(), "synthetic.unsaved-draft");
        assert!(service.saved.lock().unwrap().is_none());
        assert!(descendants::<gtk::Label>(&footer)
            .iter()
            .any(|label| label.label() == "Saved."));

        // Profile storage refreshes the Sound offer via typed status without
        // applying the route or saving the surrounding Preferences draft.
        backend.set_selected(1);
        target.set_text("synthetic.saved-revised");
        button(&sound, "Edit Device Profile…").emit_clicked();
        let profile = || {
            gtk::Window::list_toplevels()
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
                .find(|child| {
                    child.title().as_deref() == Some("Device Profile") && child.is_visible()
                })
        };
        wait(&|| profile().is_some());
        let profile = profile().unwrap();
        button(profile.upcast_ref(), "Save Profile").emit_clicked();
        wait(&|| apply.is_visible() && apply.is_sensitive());
        assert!(saved_device.label().contains("synthetic.saved-revised"));
        assert_eq!(
            *service.applied.lock().unwrap(),
            [204, 777],
            "profile Save never applies"
        );
        assert!(service.saved.lock().unwrap().is_none());
        profile.close();
        assert!(playlist_palette_mounted());
        assert!(bars_palette_mounted());
        assert!(tab_palette_mounted());
        selection_override.set_active(false);
        bar_override.set_active(false);
        tab_override.set_active(false);
        button(window.upcast_ref(), "Close").emit_clicked();
        assert!(playlist_palette_mounted());
        assert!(bars_palette_mounted());
        assert!(tab_palette_mounted());
        assert!(service.saved.lock().unwrap().is_none());
        crate::adwaita_theme::set_modern_for_test(true);

        let reloaded = RateEditor::new(saved.pcm_rate, None);
        assert_eq!(reloaded.value().ok(), Some(expected.pcm_rate));
        let mock_precision_warning =
            "Stored PCM bit depth is invalid. Check these settings and save.";
        let reloaded = PrecisionEditor::new(saved.pcm_precision, Some(mock_precision_warning));
        assert_eq!(reloaded.value(), expected.pcm_precision);
        let warning = descendants::<gtk::Label>(reloaded.widget.upcast_ref())
            .into_iter()
            .find(|label| label.label() == mock_precision_warning)
            .unwrap();
        assert!(warning.is_visible());
        reloaded.clear_warning();
        assert!(!warning.is_visible());

        let incoming = IncomingEditor::new(&saved.incoming_files, None);
        assert_eq!(incoming.value().ok(), Some(expected.incoming_files));
        let new_playlist = IncomingFilesSettings {
            target: crate::files::IncomingFilesTarget::New,
            enqueue_by_default: true,
            ..Default::default()
        };
        let warning = "Stored incoming files settings are invalid. Choose a destination and save.";
        let incoming_repair = IncomingEditor::new(&new_playlist, Some(warning));
        assert!(incoming_repair.has_warning());
        assert_eq!(incoming_repair.value().ok(), Some(new_playlist));
        incoming_repair.clear_warning();
        assert!(!incoming_repair.has_warning());

        let mock_warning =
            "Stored PCM sample rate is invalid. Choose a policy and save to repair it.";
        let repair = RateEditor::new(PcmRateSetting::Original, Some(mock_warning));
        let repair_warning = descendants::<gtk::Label>(repair.widget.upcast_ref())
            .into_iter()
            .find(|label| label.label() == mock_warning)
            .unwrap();
        assert!(repair_warning.is_visible());
        assert_eq!(repair.value().ok(), Some(PcmRateSetting::Original));
        repair.clear_warning();
        assert!(!repair_warning.is_visible());
    }
}
