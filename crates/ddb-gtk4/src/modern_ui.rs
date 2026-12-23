//! Modern GNOME / Adwaita shell with seamless one-button Classic switching.
use crate::{
    adwaita_theme, batch_two_ui, chrome,
    files::{
        ask, BrowserImportDisposition, BrowserImportTarget, FileControl, FileReply, FileRequest,
        UiAccentColor, UiChromeSettings, UiColorScheme, UiThemePalette,
    },
    modern_player_bar::{track_meta, ArtView, ModernPlayerBar},
    tab_context::TabContext,
};
use adw::prelude::*;
use ddb_core::{Command, Control, PlaybackStatus, ShuffleMode, Snapshot};
use ddb_plugin_api::{Encoding, PlaylistId};
use gtk::{gio, glib};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

const VIEWS: &[(&str, &str, &str)] = &[
    ("tracks", "Tracks", "view-list-symbolic"),
    ("library", "Library", "folder-music-symbolic"),
    ("queue", "Queue", "media-playlist-consecutive-symbolic"),
    ("lyrics", "Lyrics", "format-justify-left-symbolic"),
    ("equalizer", "EQ", crate::adwaita_theme::EQUALIZER_ICON),
];

#[derive(Clone, PartialEq, Eq)]
struct PlaylistRowKey {
    id: PlaylistId,
    title: String,
    count: usize,
    active: bool,
    playing: bool,
}

struct NavHandles {
    switcher_btns: Vec<(&'static str, gtk::ToggleButton)>,
    sidebar_btns: Vec<(&'static str, gtk::Button)>,
    header_queue_count: gtk::Label,
    sidebar_queue_count: gtk::Label,
    syncing: Cell<bool>,
    mounted: RefCell<[bool; 4]>,
    slots: [gtk::Box; 4],
}

struct InspectorWidgets {
    status_pill: gtk::Label,
    art: ArtView,
    title: gtk::Label,
    artist: gtk::Label,
    album: gtk::Label,
    year_genre: gtk::Label,
    codec: gtk::Label,
    format: gtk::Label,
    rate: gtk::Label,
    channels: gtk::Label,
    bitrate: gtk::Label,
}

struct ShellState {
    settings: Cell<UiChromeSettings>,
    last_modern: Cell<Option<bool>>,
    active_view: RefCell<String>,
    syncing_chrome: Cell<bool>,
    applying_theme: Cell<bool>,
    window: glib::WeakRef<gtk::ApplicationWindow>,
    classic_top: gtk::Revealer,
    classic_footer_wrap: gtk::Revealer,
    titlebar: gtk::Stack,
    title_stack: gtk::Stack,
    window_title: adw::WindowTitle,
    active_playlist_title: RefCell<String>,
    sidebar_revealer: gtk::Revealer,
    inspector_revealer: gtk::Revealer,
    body_paned: gtk::Paned,
    right_paned: gtk::Paned,
    sidebar_width: Cell<i32>,
    inspector_width: Cell<i32>,
    center_column: gtk::Box,
    banner_revealer: gtk::Revealer,
    banner_actions: gtk::Box,
    player_bar_revealer: gtk::Revealer,
    tracks_stack: gtk::Stack,
    player_bar_ref: std::cell::OnceCell<Rc<ModernPlayerBar>>,
    sidebar_toggle: gtk::ToggleButton,
    inspector_toggle: gtk::ToggleButton,
    main_stack: gtk::Stack,
    files: Option<Arc<dyn FileControl>>,
    library_playing: RefCell<Option<Rc<dyn Fn(&Snapshot)>>>,
}

pub(crate) struct ModernShell {
    pub titlebar: gtk::Stack,
    pub body: gtk::Box,
    pub tracks_slot: gtk::Box,
    pub player_bar: Rc<ModernPlayerBar>,
    pub player_bar_revealer: gtk::Revealer,
    state: Rc<ShellState>,
    nav: Rc<NavHandles>,
    sidebar_playlists: gtk::Box,
    playlist_keys: RefCell<Vec<PlaylistRowKey>>,
    banner_art: ArtView,
    banner_title: gtk::Label,
    banner_subtitle: gtk::Label,
    banner_flags: gtk::Label,
    banner_play_icon: gtk::Image,
    banner_play_label: gtk::Label,
    banner_shuffle: gtk::Button,
    signal_dot: gtk::Box,
    signal_label: gtk::Label,
    inspector: InspectorWidgets,
    toggle_modern_action: gio::SimpleAction,
    toggle_theme_action: gio::SimpleAction,
    set_scheme_action: gio::SimpleAction,
    set_palette_action: gio::SimpleAction,
    set_accent_action: gio::SimpleAction,
    toggle_sidebar_action: gio::SimpleAction,
    toggle_inspector_action: gio::SimpleAction,
}

pub(crate) fn current_scheme_key(window: &gtk::ApplicationWindow) -> String {
    window
        .lookup_action("set-adwaita-scheme")
        .and_then(|a| a.state())
        .and_then(|v| v.str().map(str::to_owned))
        .unwrap_or_else(|| "auto".to_owned())
}

pub(crate) fn current_palette_key(window: &gtk::ApplicationWindow) -> String {
    window
        .lookup_action("set-adwaita-palette")
        .and_then(|a| a.state())
        .and_then(|v| v.str().map(str::to_owned))
        .unwrap_or_else(|| "deadbeef".to_owned())
}

pub(crate) fn current_accent_key(window: &gtk::ApplicationWindow) -> String {
    window
        .lookup_action("set-adwaita-accent")
        .and_then(|a| a.state())
        .and_then(|v| v.str().map(str::to_owned))
        .unwrap_or_else(|| "system".to_owned())
}

fn mode_pill_button(label: &str) -> gtk::Button {
    let box_inner = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    box_inner.set_halign(gtk::Align::Center);
    box_inner.set_valign(gtk::Align::Center);
    let img = gtk::Image::from_icon_name("view-app-grid-symbolic");
    img.set_valign(gtk::Align::Center);
    let lbl = gtk::Label::new(Some(label));
    lbl.set_valign(gtk::Align::Center);
    box_inner.append(&img);
    box_inner.append(&lbl);
    let btn = gtk::Button::builder()
        .child(&box_inner)
        .focus_on_click(false)
        .valign(gtk::Align::Center)
        .action_name("win.toggle-modern-ui")
        .tooltip_text("Switch to Modern GNOME Adwaita UI (Ctrl+Shift+M)")
        .build();
    btn.add_css_class("flat");
    btn.add_css_class("ddb-switch-modern-btn");
    btn
}

fn quick_add_menu(smart_playlists: bool) -> gio::Menu {
    let menu = gio::Menu::new();
    let media = gio::Menu::new();
    media.append(Some("Open File(s)…"), Some("win.open-media"));
    media.append(Some("Add Files…"), Some("win.add-files"));
    media.append(Some("Add Folder…"), Some("win.add-folder"));
    menu.append_section(None, &media);
    let lists = gio::Menu::new();
    lists.append(Some("New Playlist"), Some("win.new-playlist"));
    lists.append(Some("Open Playlist…"), Some("win.open-playlist"));
    if smart_playlists {
        lists.append(Some("New Smart Playlist…"), Some("win.new-smart-playlist"));
    }
    menu.append_section(None, &lists);
    menu
}

fn view_display_name(id: &str) -> &'static str {
    match id {
        "library" => "Music Library",
        "queue" => "Playback Queue",
        "lyrics" => "Lyrics",
        "equalizer" => "Equalizer",
        _ => "Tracks",
    }
}

fn sync_header_title(state: &ShellState) {
    let modern = state.settings.get().modern_ui;
    let show_sidebar = modern && state.settings.get().sidebar_visible;
    state
        .title_stack
        .set_visible_child_name(if show_sidebar { "title" } else { "switcher" });
    let active_view = state.active_view.borrow();
    if active_view.as_str() == "tracks" {
        let pl = state.active_playlist_title.borrow();
        let title = if pl.is_empty() { "DeaDBeeF-ng" } else { pl.as_str() };
        state.window_title.set_title(title);
        state.window_title.set_subtitle("DeaDBeeF-ng");
    } else {
        state.window_title.set_title(view_display_name(&active_view));
        state.window_title.set_subtitle("DeaDBeeF-ng");
    }
}

fn find_search_entry(root: &gtk::Widget) -> Option<gtk::SearchEntry> {
    if let Some(entry) = root.downcast_ref::<gtk::SearchEntry>() {
        return Some(entry.clone());
    }
    let mut child = root.first_child();
    while let Some(item) = child {
        if let Some(found) = find_search_entry(&item) {
            return Some(found);
        }
        child = item.next_sibling();
    }
    None
}

fn unavailable_panel(title: &str, detail: &str) -> adw::StatusPage {
    let page = adw::StatusPage::builder()
        .icon_name("dialog-information-symbolic")
        .title(title)
        .description(detail)
        .vexpand(true)
        .hexpand(true)
        .build();
    page.add_css_class("compact");
    page
}

fn pill_btn_content(icon: &str, label: &str) -> (gtk::Box, gtk::Image, gtk::Label) {
    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    inner.set_halign(gtk::Align::Center);
    inner.set_valign(gtk::Align::Center);
    let img = gtk::Image::from_icon_name(icon);
    img.set_valign(gtk::Align::Center);
    let lbl = gtk::Label::new(Some(label));
    lbl.set_valign(gtk::Align::Center);
    inner.append(&img);
    inner.append(&lbl);
    (inner, img, lbl)
}

fn view_header(title: &str, subtitle: &str) -> gtk::Box {
    view_header_with_end(title, subtitle, None)
}

fn view_header_with_end(title: &str, subtitle: &str, end: Option<&gtk::Widget>) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    row.add_css_class("ddb-view-header");
    row.set_valign(gtk::Align::Center);
    let left = gtk::Box::new(gtk::Orientation::Vertical, 2);
    left.set_hexpand(true);
    let h = gtk::Label::builder().label(title).xalign(0.0).build();
    h.add_css_class("ddb-title-1");
    let s = gtk::Label::builder().label(subtitle).xalign(0.0).build();
    s.add_css_class("dim-label");
    left.append(&h);
    left.append(&s);
    row.append(&left);
    if let Some(widget) = end {
        widget.set_valign(gtk::Align::Center);
        row.append(widget);
    }
    row
}

fn empty_playlist_page(
    player: &Arc<dyn Control>,
    files: &Option<Arc<dyn FileControl>>,
    notice: &gtk::Label,
) -> adw::StatusPage {
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    actions.set_halign(gtk::Align::Center);
    let (add_c, _, _) = pill_btn_content("list-add-symbolic", "Add Files…");
    let add_files = gtk::Button::builder()
        .child(&add_c)
        .action_name("win.add-files")
        .build();
    add_files.add_css_class("pill");
    add_files.add_css_class("suggested-action");
    let (dir_c, _, _) = pill_btn_content("folder-music-symbolic", "Add Folder…");
    let add_folder = gtk::Button::builder()
        .child(&dir_c)
        .action_name("win.add-folder")
        .build();
    add_folder.add_css_class("pill");
    actions.append(&add_files);
    actions.append(&add_folder);

    let page = adw::StatusPage::builder()
        .icon_name("folder-music-symbolic")
        .title("Your Playlist Is Empty")
        .description("Drag and drop audio files here, or add music from your folders.")
        .child(&actions)
        .vexpand(true)
        .hexpand(true)
        .build();
    page.add_css_class("ddb-empty-state");

    if let Some(service) = files {
        let service = service.clone();
        let ctrl = player.clone();
        let weak_notice = notice.downgrade();
        batch_two_ui::file_drop(&page, move |paths| {
            let Some(notice) = weak_notice.upgrade() else {
                return false;
            };
            let target = batch_two_ui::active(&ctrl.snapshot()).unwrap_or(BrowserImportTarget::New);
            batch_two_ui::start_import(
                service.clone(),
                target,
                paths,
                BrowserImportDisposition::Add,
                &notice,
            );
            true
        });
    }
    page
}

fn inspector_row(title: &str) -> (gtk::Box, gtk::Label) {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.add_css_class("ddb-inspector-row");
    let key = gtk::Label::builder().label(title).xalign(0.0).build();
    key.add_css_class("dim-label");
    key.set_hexpand(true);
    let val = gtk::Label::builder()
        .label("—")
        .xalign(1.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    val.add_css_class("numeric");
    row.append(&key);
    row.append(&val);
    (row, val)
}

fn build_inspector(signal_btn: &gtk::Button, has_files: bool) -> (gtk::ScrolledWindow, InspectorWidgets) {
    let root = gtk::Box::new(gtk::Orientation::Vertical, 10);
    root.add_css_class("ddb-inspector");

    let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let heading = gtk::Label::builder()
        .label("Now Playing")
        .xalign(0.0)
        .valign(gtk::Align::Center)
        .build();
    heading.add_css_class("heading");
    heading.set_hexpand(true);
    let status_pill = gtk::Label::builder()
        .label("Stopped")
        .valign(gtk::Align::Center)
        .build();
    status_pill.add_css_class("ddb-status-pill");
    let close = gtk::Button::from_icon_name("go-next-symbolic");
    close.add_css_class("flat");
    close.add_css_class("ddb-icon-btn");
    close.set_valign(gtk::Align::Center);
    close.set_action_name(Some("win.toggle-modern-inspector"));
    close.set_tooltip_text(Some("Hide Now Playing Panel"));
    header.append(&heading);
    header.append(&status_pill);
    header.append(&close);
    root.append(&header);

    let art = ArtView::new(168, 46, "Current album cover");

    let art_frame = gtk::Box::new(gtk::Orientation::Vertical, 0);
    art_frame.add_css_class("ddb-inspector-art-frame");
    art_frame.set_halign(gtk::Align::Center);
    art_frame.set_overflow(gtk::Overflow::Hidden);
    art_frame.append(&art.stack);
    root.append(&art_frame);

    let meta_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let title = gtk::Label::builder()
        .label("Not Playing")
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .build();
    title.add_css_class("ddb-title-2");
    let artist = gtk::Label::builder()
        .label("No active track")
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    let album = gtk::Label::builder()
        .label("")
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .visible(false)
        .build();
    album.add_css_class("dim-label");
    let year_genre = gtk::Label::builder()
        .label("")
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .visible(false)
        .build();
    year_genre.add_css_class("dim-label");
    meta_box.append(&title);
    meta_box.append(&artist);
    meta_box.append(&album);
    meta_box.append(&year_genre);
    root.append(&meta_box);

    // Audio format card
    let fmt_card = gtk::Box::new(gtk::Orientation::Vertical, 6);
    fmt_card.add_css_class("ddb-inspector-card");
    let fmt_head = gtk::Label::builder().label("AUDIO FORMAT").xalign(0.0).build();
    fmt_head.add_css_class("ddb-section-title");
    fmt_card.append(&fmt_head);
    let (r_codec, codec) = inspector_row("Codec");
    let (r_fmt, format) = inspector_row("Format");
    let (r_rate, rate) = inspector_row("Sample rate");
    let (r_ch, channels) = inspector_row("Channels");
    let (r_br, bitrate) = inspector_row("Bitrate");
    r_br.add_css_class("last-row");
    for r in [r_codec, r_fmt, r_rate, r_ch, r_br] {
        fmt_card.append(&r);
    }
    let sp_btn = gtk::Button::with_label("Open Signal Path…");
    sp_btn.set_margin_top(4);
    let trigger = signal_btn.downgrade();
    sp_btn.connect_clicked(move |_| {
        if let Some(btn) = trigger.upgrade() {
            btn.emit_clicked();
        }
    });
    fmt_card.append(&sp_btn);
    root.append(&fmt_card);

    // Playback tools card
    let tools_card = gtk::Box::new(gtk::Orientation::Vertical, 8);
    tools_card.add_css_class("ddb-inspector-card");
    let tools_head = gtk::Label::builder().label("PLAYBACK TOOLS").xalign(0.0).build();
    tools_head.add_css_class("ddb-section-title");
    tools_card.append(&tools_head);

    let ab_row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    ab_row.add_css_class("linked");
    for (label, action) in [
        ("Set A", "win.repeat-set-a"),
        ("Set B", "win.repeat-set-b"),
        ("Clear", "win.repeat-clear-ab"),
    ] {
        let btn = gtk::Button::builder()
            .label(label)
            .action_name(action)
            .hexpand(true)
            .build();
        ab_row.append(&btn);
    }
    tools_card.append(&ab_row);

    for (label, action) in [
        ("Sleep Timer…", "win.sleep-timer"),
        ("Track Properties…", "win.track-properties"),
    ] {
        let btn = gtk::Button::builder()
            .label(label)
            .action_name(action)
            .build();
        tools_card.append(&btn);
    }
    if has_files {
        let dsp_btn = gtk::Button::builder()
            .label("DSP Rack Presets…")
            .action_name("win.named-dsp-racks")
            .build();
        tools_card.append(&dsp_btn);
    }
    root.append(&tools_card);

    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .min_content_width(220)
        .child(&root)
        .build();
    (
        scroll,
        InspectorWidgets {
            status_pill,
            art,
            title,
            artist,
            album,
            year_genre,
            codec,
            format,
            rate,
            channels,
            bitrate,
        },
    )
}

impl ModernShell {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        window: &gtk::ApplicationWindow,
        player: Arc<dyn Control>,
        files: Option<Arc<dyn FileControl>>,
        notice: &gtk::Label,
        primary_menu: gio::Menu,
        signal_button: gtk::Button,
        classic_top: gtk::Revealer,
        classic_footer_wrap: gtk::Revealer,
    ) -> Rc<Self> {
        let titlebar = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .transition_duration(220)
            .vhomogeneous(false)
            .build();

        // Modern GNOME Adwaita HeaderBar
        let modern_hb = adw::HeaderBar::builder()
            .show_start_title_buttons(true)
            .show_end_title_buttons(true)
            .build();
        modern_hb.add_css_class("ddb-adw-headerbar");

        let sidebar_toggle = gtk::ToggleButton::builder()
            .icon_name("sidebar-show-symbolic")
            .active(true)
            .focus_on_click(false)
            .valign(gtk::Align::Center)
            .tooltip_text("Toggle Navigation Sidebar")
            .build();
        sidebar_toggle.add_css_class("flat");
        sidebar_toggle.update_property(&[gtk::accessible::Property::Label("Toggle Navigation Sidebar")]);
        let smart = files.as_ref().is_some_and(|f| f.can_edit_smart_playlists());
        let add_menu = gtk::MenuButton::builder()
            .icon_name("list-add-symbolic")
            .focus_on_click(false)
            .valign(gtk::Align::Center)
            .tooltip_text("Add Music or Playlist")
            .has_frame(false)
            .menu_model(&quick_add_menu(smart))
            .build();
        add_menu.update_property(&[gtk::accessible::Property::Label("Add Music or Playlist")]);
        modern_hb.pack_start(&sidebar_toggle);
        modern_hb.pack_start(&add_menu);

        // Title widget: native adw::WindowTitle when sidebar is shown,
        // view switcher when sidebar is collapsed (no duplicated navigation).
        let window_title = adw::WindowTitle::new("DeaDBeeF-ng", "");
        let switcher_box = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        switcher_box.add_css_class("ddb-view-switcher");
        switcher_box.set_valign(gtk::Align::Center);
        let mut switcher_btns = Vec::new();
        let header_queue_count = gtk::Label::new(None);
        header_queue_count.add_css_class("ddb-count-pill");
        header_queue_count.set_visible(false);

        for &(id, label, icon) in VIEWS {
            let inner = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            inner.set_halign(gtk::Align::Center);
            inner.set_valign(gtk::Align::Center);
            let img = gtk::Image::from_icon_name(icon);
            img.set_valign(gtk::Align::Center);
            let lbl = gtk::Label::builder()
                .label(label)
                .valign(gtk::Align::Center)
                .build();
            inner.append(&img);
            inner.append(&lbl);
            if id == "queue" {
                header_queue_count.set_valign(gtk::Align::Center);
                inner.append(&header_queue_count);
            }
            let btn = gtk::ToggleButton::builder()
                .child(&inner)
                .focus_on_click(false)
                .valign(gtk::Align::Center)
                .active(id == "tracks")
                .build();
            switcher_box.append(&btn);
            switcher_btns.push((id, btn));
        }
        let title_stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .transition_duration(160)
            .hhomogeneous(false)
            .vhomogeneous(true)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Fill)
            .build();
        title_stack.add_named(&window_title, Some("title"));
        title_stack.add_named(&switcher_box, Some("switcher"));
        title_stack.set_visible_child_name("title");
        modern_hb.set_title_widget(Some(&title_stack));

        // Right-side HeaderBar controls (packed right-to-left in GTK4)
        let primary_menu_btn = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .tooltip_text("Main Menu")
            .menu_model(&primary_menu)
            .primary(true)
            .focus_on_click(false)
            .valign(gtk::Align::Center)
            .has_frame(false)
            .build();
        primary_menu_btn.update_property(&[gtk::accessible::Property::Label("Main Menu")]);

        let inspector_toggle = gtk::ToggleButton::builder()
            .icon_name("sidebar-show-right-symbolic")
            .active(false)
            .focus_on_click(false)
            .valign(gtk::Align::Center)
            .tooltip_text("Toggle Now Playing Panel")
            .build();
        inspector_toggle.add_css_class("flat");
        inspector_toggle.update_property(&[gtk::accessible::Property::Label("Toggle Now Playing Panel")]);

        let search_btn = gtk::Button::builder()
            .icon_name("system-search-symbolic")
            .focus_on_click(false)
            .valign(gtk::Align::Center)
            .tooltip_text("Search (Ctrl+F)")
            .build();
        search_btn.add_css_class("flat");
        search_btn.update_property(&[gtk::accessible::Property::Label("Search")]);

        modern_hb.pack_end(&primary_menu_btn);
        modern_hb.pack_end(&inspector_toggle);
        modern_hb.pack_end(&search_btn);
        titlebar.add_named(&modern_hb, Some("modern"));

        // Classic Mode Slim HeaderBar with one-click Adwaita switch pill
        let classic_hb = adw::HeaderBar::builder()
            .show_start_title_buttons(true)
            .show_end_title_buttons(true)
            .build();
        classic_hb.add_css_class("ddb-classic-headerbar");
        classic_hb.pack_end(&mode_pill_button("Adwaita UI"));
        titlebar.add_named(&classic_hb, Some("classic"));
        titlebar.set_visible_child_name("modern");

        // Sidebar with uniform left alignment & mouse-draggable Browse/Playlists split
        let sidebar_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        sidebar_box.add_css_class("ddb-sidebar");
        sidebar_box.set_width_request(208);

        let browse_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let browse_title = gtk::Label::builder().label("BROWSE").xalign(0.0).build();
        browse_title.add_css_class("ddb-section-title");
        browse_box.append(&browse_title);

        let mut sidebar_btns = Vec::new();
        let sidebar_queue_count = gtk::Label::new(None);
        sidebar_queue_count.add_css_class("ddb-count-pill");
        sidebar_queue_count.set_visible(false);

        for &(id, label, icon) in VIEWS {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            row.set_valign(gtk::Align::Center);
            let img = gtk::Image::from_icon_name(icon);
            img.set_pixel_size(16);
            img.set_width_request(16);
            img.set_valign(gtk::Align::Center);
            row.append(&img);
            let lbl = gtk::Label::builder()
                .label(label)
                .xalign(0.0)
                .valign(gtk::Align::Center)
                .hexpand(true)
                .build();
            row.append(&lbl);
            if id == "queue" {
                sidebar_queue_count.set_valign(gtk::Align::Center);
                row.append(&sidebar_queue_count);
            }
            let btn = gtk::Button::builder()
                .child(&row)
                .focus_on_click(false)
                .build();
            btn.add_css_class("flat");
            btn.add_css_class("ddb-nav-item");
            if id == "tracks" {
                btn.add_css_class("active");
            }
            browse_box.append(&btn);
            sidebar_btns.push((id, btn));
        }

        let recent_row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        recent_row.set_valign(gtk::Align::Center);
        let recent_img = gtk::Image::from_icon_name("document-open-recent-symbolic");
        recent_img.set_pixel_size(16);
        recent_img.set_width_request(16);
        recent_img.set_valign(gtk::Align::Center);
        recent_row.append(&recent_img);
        recent_row.append(
            &gtk::Label::builder()
                .label("Last Played")
                .xalign(0.0)
                .valign(gtk::Align::Center)
                .hexpand(true)
                .build(),
        );
        let recent_ext = gtk::Image::from_icon_name("go-next-symbolic");
        recent_ext.set_pixel_size(13);
        recent_ext.add_css_class("dim-label");
        recent_ext.set_valign(gtk::Align::Center);
        recent_row.append(&recent_ext);
        let recent_btn = gtk::Button::builder()
            .child(&recent_row)
            .focus_on_click(false)
            .tooltip_text("Open Last Played History")
            .action_name("win.last-played")
            .build();
        recent_btn.add_css_class("flat");
        recent_btn.add_css_class("ddb-nav-item");
        browse_box.append(&recent_btn);

        let browse_scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .min_content_height(96)
            .child(&browse_box)
            .build();

        // Sidebar Playlists section (header + scrollable list)
        let pl_pane = gtk::Box::new(gtk::Orientation::Vertical, 2);
        pl_pane.set_vexpand(true);
        let pl_header = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        pl_header.set_margin_top(2);
        let pl_title = gtk::Label::builder()
            .label("PLAYLISTS")
            .xalign(0.0)
            .valign(gtk::Align::Center)
            .hexpand(true)
            .build();
        pl_title.add_css_class("ddb-section-title");
        let new_pl = gtk::Button::builder()
            .icon_name("list-add-symbolic")
            .action_name("win.new-playlist")
            .focus_on_click(false)
            .valign(gtk::Align::Center)
            .tooltip_text("New playlist")
            .build();
        new_pl.add_css_class("flat");
        new_pl.add_css_class("ddb-icon-btn");
        new_pl.update_property(&[gtk::accessible::Property::Label("New playlist")]);
        pl_header.append(&pl_title);
        pl_header.append(&new_pl);
        pl_pane.append(&pl_header);

        let sidebar_playlists = gtk::Box::new(gtk::Orientation::Vertical, 2);
        if let Some(service) = &files {
            let service = service.clone();
            let weak_notice = notice.downgrade();
            batch_two_ui::file_drop(&sidebar_playlists, move |paths| {
                let Some(notice) = weak_notice.upgrade() else {
                    return false;
                };
                batch_two_ui::start_import(
                    service.clone(),
                    BrowserImportTarget::New,
                    paths,
                    BrowserImportDisposition::Add,
                    &notice,
                );
                true
            });
        }
        let pl_scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .min_content_height(96)
            .vexpand(true)
            .child(&sidebar_playlists)
            .build();
        pl_pane.append(&pl_scroll);

        let sidebar_split = gtk::Paned::builder()
            .orientation(gtk::Orientation::Vertical)
            .start_child(&browse_scroll)
            .end_child(&pl_pane)
            .resize_start_child(false)
            .resize_end_child(true)
            .shrink_start_child(false)
            .shrink_end_child(false)
            .position(284)
            .vexpand(true)
            .build();
        sidebar_split.add_css_class("ddb-sidebar-pane");
        sidebar_box.append(&sidebar_split);

        // Sidebar footer: Signal Path pill + Preferences
        let sb_footer = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        sb_footer.add_css_class("ddb-sidebar-footer");
        let signal_inner = gtk::Box::new(gtk::Orientation::Horizontal, 5);
        signal_inner.set_halign(gtk::Align::Center);
        signal_inner.set_valign(gtk::Align::Center);
        let signal_dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        signal_dot.add_css_class("ddb-status-dot");
        signal_dot.set_valign(gtk::Align::Center);
        let signal_img = gtk::Image::from_icon_name("audio-speakers-symbolic");
        signal_img.set_valign(gtk::Align::Center);
        let signal_label = gtk::Label::builder()
            .label("Signal Path")
            .valign(gtk::Align::Center)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        signal_inner.append(&signal_img);
        signal_inner.append(&signal_dot);
        signal_inner.append(&signal_label);
        let sb_signal = gtk::Button::builder()
            .child(&signal_inner)
            .focus_on_click(false)
            .valign(gtk::Align::Center)
            .tooltip_text("Inspect audio decoder, DSP and output path")
            .hexpand(true)
            .build();
        sb_signal.add_css_class("ddb-pill-btn");
        let sp_trigger = signal_button.downgrade();
        sb_signal.connect_clicked(move |_| {
            if let Some(btn) = sp_trigger.upgrade() {
                btn.emit_clicked();
            }
        });
        let sb_prefs = gtk::Button::builder()
            .icon_name("emblem-system-symbolic")
            .action_name("win.preferences")
            .focus_on_click(false)
            .valign(gtk::Align::Center)
            .tooltip_text("Preferences (Ctrl+P)")
            .build();
        sb_prefs.add_css_class("flat");
        sb_prefs.add_css_class("ddb-icon-btn");
        sb_prefs.update_property(&[gtk::accessible::Property::Label("Preferences")]);
        sb_footer.append(&sb_signal);
        sb_footer.append(&sb_prefs);
        sidebar_box.append(&sb_footer);

        let sidebar_revealer = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideRight)
            .transition_duration(210)
            .reveal_child(true)
            .child(&sidebar_box)
            .build();
        sidebar_revealer.connect_child_revealed_notify(|rev| {
            if !rev.reveals_child() && !rev.is_child_revealed() {
                rev.set_visible(false);
            }
        });

        // Center Playlist Banner + Stack
        let center_column = gtk::Box::new(gtk::Orientation::Vertical, 0);
        center_column.add_css_class("ddb-center-canvas");
        center_column.set_hexpand(true);
        center_column.set_vexpand(true);

        let playlist_banner = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        playlist_banner.add_css_class("ddb-playlist-banner");

        let banner_art = ArtView::new(50, 22, "Playlist artwork");
        let banner_art_frame = gtk::Box::new(gtk::Orientation::Vertical, 0);
        banner_art_frame.add_css_class("ddb-banner-art");
        banner_art_frame.set_valign(gtk::Align::Center);
        banner_art_frame.set_overflow(gtk::Overflow::Hidden);
        banner_art_frame.append(&banner_art.stack);
        playlist_banner.append(&banner_art_frame);

        let banner_meta = gtk::Box::new(gtk::Orientation::Vertical, 4);
        banner_meta.set_hexpand(true);
        banner_meta.set_valign(gtk::Align::Center);
        let banner_title = gtk::Label::builder()
            .label("Playlist")
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        banner_title.add_css_class("ddb-title-1");
        let banner_sub_row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let banner_subtitle = gtk::Label::builder()
            .label("0 tracks · 0:00:00 total playtime")
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        banner_subtitle.add_css_class("dim-label");
        let banner_flags = gtk::Label::builder().visible(false).build();
        banner_flags.add_css_class("ddb-count-pill");
        banner_sub_row.append(&banner_subtitle);
        banner_sub_row.append(&banner_flags);
        banner_meta.append(&banner_title);
        banner_meta.append(&banner_sub_row);
        playlist_banner.append(&banner_meta);

        let banner_actions = gtk::Box::new(gtk::Orientation::Horizontal, 5);
        banner_actions.set_valign(gtk::Align::Center);
        let (play_inner, banner_play_icon, banner_play_label) =
            pill_btn_content("media-playback-start-symbolic", "Play");
        let play_btn = gtk::Button::builder().child(&play_inner).build();
        play_btn.add_css_class("ddb-pill-primary");
        {
            let p = player.clone();
            play_btn.connect_clicked(move |_| {
                let status = p.snapshot().playhead.status;
                let cmd = if status == PlaybackStatus::Stopped {
                    Command::Play
                } else {
                    Command::Toggle
                };
                let _ = p.try_command(cmd);
            });
        }
        let (shuf_inner, _, _) = pill_btn_content("media-playlist-shuffle-symbolic", "Shuffle");
        let banner_shuffle = gtk::Button::builder().child(&shuf_inner).build();
        banner_shuffle.add_css_class("ddb-pill-btn");
        {
            let p = player.clone();
            banner_shuffle.connect_clicked(move |_| {
                let next = if p.snapshot().shuffle == ShuffleMode::None {
                    ShuffleMode::Tracks
                } else {
                    ShuffleMode::None
                };
                let _ = p.try_command(Command::SetShuffle(next));
            });
        }
        let (add_inner, _, _) = pill_btn_content("list-add-symbolic", "Add Music…");
        let add_music_btn = gtk::Button::builder()
            .child(&add_inner)
            .action_name("win.add-files")
            .build();
        add_music_btn.add_css_class("ddb-pill-btn");
        let (grp_inner, _, _) = pill_btn_content("view-continuous-symbolic", "Group");
        let group_btn = gtk::Button::builder()
            .child(&grp_inner)
            .action_name("win.group-playlist")
            .build();
        group_btn.add_css_class("ddb-pill-btn");
        for btn in [&play_btn, &banner_shuffle, &add_music_btn, &group_btn] {
            banner_actions.append(btn);
        }
        playlist_banner.append(&banner_actions);
        let banner_revealer = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideDown)
            .transition_duration(190)
            .reveal_child(true)
            .child(&playlist_banner)
            .build();
        banner_revealer.connect_child_revealed_notify(|rev| {
            if !rev.reveals_child() && !rev.is_child_revealed() {
                rev.set_visible(false);
            }
        });
        center_column.append(&banner_revealer);

        let main_stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::SlideLeftRight)
            .transition_duration(210)
            .hexpand(true)
            .vexpand(true)
            .build();
        let tracks_stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .transition_duration(140)
            .hexpand(true)
            .vexpand(true)
            .build();
        let tracks_slot = gtk::Box::new(gtk::Orientation::Vertical, 0);
        tracks_slot.set_hexpand(true);
        tracks_slot.set_vexpand(true);
        let empty_page = empty_playlist_page(&player, &files, notice);
        tracks_stack.add_named(&tracks_slot, Some("list"));
        tracks_stack.add_named(&empty_page, Some("empty"));
        tracks_stack.set_visible_child_name("list");

        let library_slot = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let queue_slot = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let lyrics_slot = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let eq_slot = gtk::Box::new(gtk::Orientation::Vertical, 0);
        for slot in [&library_slot, &queue_slot, &lyrics_slot, &eq_slot] {
            slot.set_hexpand(true);
            slot.set_vexpand(true);
            slot.set_margin_start(14);
            slot.set_margin_end(14);
            slot.set_margin_top(10);
            slot.set_margin_bottom(8);
        }
        main_stack.add_named(&tracks_stack, Some("tracks"));
        main_stack.add_named(&library_slot, Some("library"));
        main_stack.add_named(&queue_slot, Some("queue"));
        main_stack.add_named(&lyrics_slot, Some("lyrics"));
        main_stack.add_named(&eq_slot, Some("equalizer"));
        main_stack.set_visible_child_name("tracks");
        center_column.append(&main_stack);

        let (inspector_scroll, inspector) = build_inspector(&signal_button, files.is_some());
        let inspector_revealer = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideLeft)
            .transition_duration(210)
            .reveal_child(false)
            .visible(false)
            .child(&inspector_scroll)
            .build();
        inspector_revealer.connect_child_revealed_notify(|rev| {
            if !rev.reveals_child() && !rev.is_child_revealed() {
                rev.set_visible(false);
            }
        });

        let body_paned = gtk::Paned::builder()
            .orientation(gtk::Orientation::Horizontal)
            .start_child(&sidebar_revealer)
            .end_child(&center_column)
            .resize_start_child(false)
            .resize_end_child(true)
            .shrink_start_child(false)
            .shrink_end_child(false)
            .position(224)
            .hexpand(true)
            .vexpand(true)
            .build();
        let right_paned = gtk::Paned::builder()
            .orientation(gtk::Orientation::Horizontal)
            .start_child(&body_paned)
            .end_child(&inspector_revealer)
            .resize_start_child(true)
            .resize_end_child(false)
            .shrink_start_child(false)
            .shrink_end_child(false)
            .hexpand(true)
            .vexpand(true)
            .build();

        let body = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        body.set_vexpand(true);
        body.set_hexpand(true);
        body.append(&right_paned);

        let accent_probe = gtk::Box::builder()
            .width_request(0)
            .height_request(0)
            .can_target(false)
            .focusable(false)
            .build();
        accent_probe.add_css_class("ddb-sys-accent-probe");
        body.append(&accent_probe);
        adwaita_theme::register_accent_probe(&accent_probe);

        let nav = Rc::new(NavHandles {
            switcher_btns,
            sidebar_btns,
            header_queue_count,
            sidebar_queue_count,
            syncing: Cell::new(false),
            mounted: RefCell::new([false; 4]),
            slots: [library_slot, queue_slot, lyrics_slot, eq_slot],
        });

        let state = Rc::new(ShellState {
            settings: Cell::new(UiChromeSettings::default()),
            last_modern: Cell::new(None),
            active_view: RefCell::new("tracks".to_owned()),
            syncing_chrome: Cell::new(false),
            applying_theme: Cell::new(false),
            window: window.downgrade(),
            classic_top,
            classic_footer_wrap,
            titlebar: titlebar.clone(),
            title_stack,
            window_title,
            active_playlist_title: RefCell::new(String::new()),
            sidebar_revealer: sidebar_revealer.clone(),
            inspector_revealer: inspector_revealer.clone(),
            body_paned: body_paned.clone(),
            right_paned: right_paned.clone(),
            sidebar_width: Cell::new(224),
            inspector_width: Cell::new(268),
            center_column,
            banner_revealer,
            banner_actions,
            player_bar_revealer: gtk::Revealer::builder()
                .transition_type(gtk::RevealerTransitionType::SlideUp)
                .transition_duration(200)
                .reveal_child(true)
                .visible(true)
                .build(),
            tracks_stack: tracks_stack.clone(),
            player_bar_ref: std::cell::OnceCell::new(),
            sidebar_toggle: sidebar_toggle.clone(),
            inspector_toggle: inspector_toggle.clone(),
            main_stack: main_stack.clone(),
            files: files.clone(),
            library_playing: RefCell::default(),
        });
        state.player_bar_revealer.connect_child_revealed_notify(|rev| {
            if !rev.reveals_child() && !rev.is_child_revealed() {
                rev.set_visible(false);
            }
        });

        // Build bottom player bar with callbacks
        let weak_win_sp = window.downgrade();
        let sp_trig = signal_button.downgrade();
        let player_bar = Rc::new(ModernPlayerBar::new(
            player.clone(),
            files.clone(),
            move || {
                if let Some(w) = weak_win_sp.upgrade() {
                    let _ = gtk::prelude::WidgetExt::activate_action(
                        &w,
                        "win.toggle-modern-inspector",
                        None,
                    );
                }
            },
            {
                let nav = nav.clone();
                let st = state.clone();
                let p = player.clone();
                let f = files.clone();
                move |view| {
                    let next = if *st.active_view.borrow() == view {
                        "tracks"
                    } else {
                        view
                    };
                    switch_view_impl(&st, &nav, &p, &f, next);
                }
            },
            move || {
                if let Some(btn) = sp_trig.upgrade() {
                    btn.emit_clicked();
                }
            },
        ));
        state.player_bar_revealer.set_child(Some(&player_bar.widget));
        let _ = state.player_bar_ref.set(player_bar.clone());

        // Connect headerbar search button: focus Library search when in Library,
        // otherwise switch to Tracks and trigger Find.
        {
            let nav = nav.clone();
            let st = state.clone();
            let p = player.clone();
            let f = files.clone();
            let weak_w = window.downgrade();
            search_btn.connect_clicked(move |_| {
                if *st.active_view.borrow() == "library" {
                    if let Some(entry) = find_search_entry(nav.slots[0].upcast_ref()) {
                        entry.grab_focus();
                        return;
                    }
                }
                switch_view_impl(&st, &nav, &p, &f, "tracks");
                if let Some(w) = weak_w.upgrade() {
                    let _ = gtk::prelude::WidgetExt::activate_action(
                        &w,
                        "win.find-playlist-legacy",
                        None,
                    );
                }
            });
        }

        // Connect view switcher & sidebar nav buttons
        for &(id, ref btn) in &nav.switcher_btns {
            let nav_c = nav.clone();
            let st = state.clone();
            let p = player.clone();
            let f = files.clone();
            btn.connect_toggled(move |toggle| {
                if nav_c.syncing.get() {
                    return;
                }
                if toggle.is_active() {
                    switch_view_impl(&st, &nav_c, &p, &f, id);
                } else if *st.active_view.borrow() == id {
                    nav_c.syncing.set(true);
                    toggle.set_active(true);
                    nav_c.syncing.set(false);
                }
            });
        }
        for &(id, ref btn) in &nav.sidebar_btns {
            let nav_c = nav.clone();
            let st = state.clone();
            let p = player.clone();
            let f = files.clone();
            btn.connect_clicked(move |_| switch_view_impl(&st, &nav_c, &p, &f, id));
        }

        // Connect sidebar & inspector headerbar toggle buttons to window actions
        {
            let weak_w = window.downgrade();
            let st = state.clone();
            sidebar_toggle.connect_toggled(move |btn| {
                if st.syncing_chrome.get() {
                    return;
                }
                if let Some(w) = weak_w.upgrade() {
                    let cur = w
                        .lookup_action("toggle-modern-sidebar")
                        .and_then(|a| a.state())
                        .and_then(|v| v.get::<bool>())
                        .unwrap_or(true);
                    if btn.is_active() != cur {
                        let _ = gtk::prelude::WidgetExt::activate_action(
                            &w,
                            "win.toggle-modern-sidebar",
                            None,
                        );
                    }
                }
            });
        }
        {
            let weak_w = window.downgrade();
            let st = state.clone();
            inspector_toggle.connect_toggled(move |btn| {
                if st.syncing_chrome.get() {
                    return;
                }
                if let Some(w) = weak_w.upgrade() {
                    let cur = w
                        .lookup_action("toggle-modern-inspector")
                        .and_then(|a| a.state())
                        .and_then(|v| v.get::<bool>())
                        .unwrap_or(false);
                    if btn.is_active() != cur {
                        let _ = gtk::prelude::WidgetExt::activate_action(
                            &w,
                            "win.toggle-modern-inspector",
                            None,
                        );
                    }
                }
            });
        }

        let toggle_modern_action =
            gio::SimpleAction::new_stateful("toggle-modern-ui", None, &true.to_variant());
        let switch_to_classic_action = gio::SimpleAction::new("switch-to-classic-ui", None);
        let initial_dark = adwaita_theme::resolve_dark(UiColorScheme::Auto);
        let toggle_theme_action = gio::SimpleAction::new_stateful(
            "toggle-adwaita-theme",
            None,
            &initial_dark.to_variant(),
        );
        let set_scheme_action = gio::SimpleAction::new_stateful(
            "set-adwaita-scheme",
            Some(glib::VariantTy::STRING),
            &"auto".to_variant(),
        );
        let set_palette_action = gio::SimpleAction::new_stateful(
            "set-adwaita-palette",
            Some(glib::VariantTy::STRING),
            &"deadbeef".to_variant(),
        );
        let set_accent_action = gio::SimpleAction::new_stateful(
            "set-adwaita-accent",
            Some(glib::VariantTy::STRING),
            &"system".to_variant(),
        );
        let toggle_sidebar_action =
            gio::SimpleAction::new_stateful("toggle-modern-sidebar", None, &true.to_variant());
        let toggle_inspector_action =
            gio::SimpleAction::new_stateful("toggle-modern-inspector", None, &false.to_variant());
        let show_tracks_action = gio::SimpleAction::new("show-tracks-view", None);

        for action in [
            &toggle_modern_action,
            &switch_to_classic_action,
            &toggle_theme_action,
            &set_scheme_action,
            &set_palette_action,
            &set_accent_action,
            &toggle_sidebar_action,
            &toggle_inspector_action,
            &show_tracks_action,
        ] {
            window.add_action(action);
        }
        if let Some(app) = window.application() {
            app.set_accels_for_action("win.toggle-modern-ui", &["<Control><Shift>m"]);
        }

        let shell = Rc::new(Self {
            titlebar,
            body,
            tracks_slot,
            player_bar,
            player_bar_revealer: state.player_bar_revealer.clone(),
            state: state.clone(),
            nav: nav.clone(),
            sidebar_playlists,
            playlist_keys: RefCell::new(Vec::new()),
            banner_art,
            banner_title,
            banner_subtitle,
            banner_flags,
            banner_play_icon,
            banner_play_label,
            banner_shuffle,
            signal_dot,
            signal_label,
            inspector,
            toggle_modern_action: toggle_modern_action.clone(),
            toggle_theme_action: toggle_theme_action.clone(),
            set_scheme_action: set_scheme_action.clone(),
            set_palette_action: set_palette_action.clone(),
            set_accent_action: set_accent_action.clone(),
            toggle_sidebar_action: toggle_sidebar_action.clone(),
            toggle_inspector_action: toggle_inspector_action.clone(),
        });

        {
            let sh = Rc::downgrade(&shell);
            toggle_modern_action.connect_activate(move |_, _| {
                if let Some(sh) = sh.upgrade() {
                    let mut s = sh.state.settings.get();
                    s.modern_ui = !s.modern_ui;
                    sh.update_settings(s, true);
                }
            });
        }
        {
            let weak_w = window.downgrade();
            switch_to_classic_action.connect_activate(move |_, _| {
                if let Some(w) = weak_w.upgrade() {
                    let _ = gtk::prelude::WidgetExt::activate_action(
                        &w,
                        "win.toggle-modern-ui",
                        None,
                    );
                }
            });
        }
        {
            let sh = Rc::downgrade(&shell);
            toggle_theme_action.connect_activate(move |_, _| {
                if let Some(sh) = sh.upgrade() {
                    let mut s = sh.state.settings.get();
                    let currently_dark = adw::StyleManager::default().is_dark();
                    s.color_scheme = if currently_dark {
                        UiColorScheme::Light
                    } else {
                        UiColorScheme::Dark
                    };
                    sh.update_settings(s, true);
                }
            });
        }
        {
            let sh = Rc::downgrade(&shell);
            set_scheme_action.connect_activate(move |_, param| {
                let Some(sh) = sh.upgrade() else {
                    return;
                };
                let mut s = sh.state.settings.get();
                s.color_scheme = match param.and_then(|v| v.str()) {
                    Some("light") => UiColorScheme::Light,
                    Some("dark") => UiColorScheme::Dark,
                    _ => UiColorScheme::Auto,
                };
                sh.update_settings(s, true);
            });
        }
        {
            let sh = Rc::downgrade(&shell);
            set_palette_action.connect_activate(move |_, param| {
                let Some(sh) = sh.upgrade() else {
                    return;
                };
                let mut s = sh.state.settings.get();
                s.theme_palette = param
                    .and_then(|v| v.str())
                    .map(UiThemePalette::from_key)
                    .unwrap_or(UiThemePalette::DeaDBeeF);
                sh.update_settings(s, true);
            });
        }
        {
            let sh = Rc::downgrade(&shell);
            set_accent_action.connect_activate(move |_, param| {
                let Some(sh) = sh.upgrade() else {
                    return;
                };
                let mut s = sh.state.settings.get();
                s.accent_color = param
                    .and_then(|v| v.str())
                    .map(UiAccentColor::from_key)
                    .unwrap_or(UiAccentColor::System);
                sh.update_settings(s, true);
            });
        }
        {
            let mgr = adw::StyleManager::default();
            let sh = Rc::downgrade(&shell);
            mgr.connect_dark_notify(move |_| {
                if let Some(sh) = sh.upgrade() {
                    if !sh.state.applying_theme.get()
                        && sh.state.settings.get().color_scheme == UiColorScheme::Auto
                    {
                        sh.apply_state();
                    }
                }
            });
            let sh = Rc::downgrade(&shell);
            mgr.connect_accent_color_rgba_notify(move |_| {
                if let Some(sh) = sh.upgrade() {
                    if !sh.state.applying_theme.get()
                        && sh.state.settings.get().accent_color == UiAccentColor::System
                    {
                        sh.apply_state();
                    }
                }
            });
            let sh = Rc::downgrade(&shell);
            accent_probe.connect_map(move |_| {
                if let Some(sh) = sh.upgrade() {
                    if !sh.state.applying_theme.get() {
                        sh.apply_state();
                    }
                }
            });
        }
        {
            let sh = Rc::downgrade(&shell);
            toggle_sidebar_action.connect_activate(move |_, _| {
                if let Some(sh) = sh.upgrade() {
                    let mut s = sh.state.settings.get();
                    s.sidebar_visible = !s.sidebar_visible;
                    sh.update_settings(s, true);
                }
            });
        }
        {
            let sh = Rc::downgrade(&shell);
            toggle_inspector_action.connect_activate(move |_, _| {
                if let Some(sh) = sh.upgrade() {
                    let mut s = sh.state.settings.get();
                    s.inspector_visible = !s.inspector_visible;
                    sh.update_settings(s, true);
                }
            });
        }
        {
            let sh = Rc::downgrade(&shell);
            let p = player.clone();
            let f = files.clone();
            show_tracks_action.connect_activate(move |_, _| {
                if let Some(sh) = sh.upgrade() {
                    if sh.state.settings.get().modern_ui {
                        switch_view_impl(&sh.state, &sh.nav, &p, &f, "tracks");
                    }
                }
            });
        }

        shell.apply_state();

        if let Some(service) = files {
            let sh = Rc::downgrade(&shell);
            glib::spawn_future_local(async move {
                if let Ok(FileReply::UiChrome(saved)) =
                    ask(service, FileRequest::UiChromeLoad).await
                {
                    if let Some(sh) = sh.upgrade() {
                        sh.update_settings(saved, false);
                    }
                }
            });
        }

        shell
    }

    fn update_settings(&self, settings: UiChromeSettings, save: bool) {
        self.state.settings.set(settings);
        self.apply_state();
        if save {
            if let Some(service) = self.state.files.clone() {
                glib::spawn_future_local(async move {
                    let _ = ask(service, FileRequest::UiChromeSave(settings)).await;
                });
            }
        }
    }

    fn apply_state(&self) {
        let s = self.state.settings.get();
        let modern = s.modern_ui;
        let prev_modern = self.state.last_modern.replace(Some(modern));
        let mode_switched = prev_modern.is_some_and(|prev| prev != modern);

        let set_rev = |rev: &gtk::Revealer, show: bool| {
            if show {
                rev.set_visible(true);
                rev.set_reveal_child(true);
            } else {
                rev.set_reveal_child(false);
                if !rev.is_child_revealed() {
                    rev.set_visible(false);
                }
            }
        };

        set_rev(&self.state.classic_top, !modern);
        set_rev(&self.state.classic_footer_wrap, !modern);
        set_rev(&self.state.player_bar_revealer, modern);
        self.state
            .titlebar
            .set_visible_child_name(if modern { "modern" } else { "classic" });

        let show_sidebar = modern && s.sidebar_visible;
        if !show_sidebar && self.state.sidebar_revealer.reveals_child() {
            let cur = self.state.body_paned.position();
            if cur >= 208 {
                self.state.sidebar_width.set(cur.clamp(208, 420));
            }
        }
        set_rev(&self.state.sidebar_revealer, show_sidebar);
        if show_sidebar {
            let target_sb = self.state.sidebar_width.get().clamp(208, 420);
            self.state.body_paned.set_position(target_sb);
            let weak_bp = self.state.body_paned.downgrade();
            let weak_sr = self.state.sidebar_revealer.downgrade();
            glib::idle_add_local_once(move || {
                if let (Some(p), Some(r)) = (weak_bp.upgrade(), weak_sr.upgrade()) {
                    if r.reveals_child() && p.position() < 208 {
                        p.set_position(target_sb);
                    }
                }
            });
        }

        let show_inspector = modern && s.inspector_visible;
        if !show_inspector && self.state.inspector_revealer.reveals_child() {
            let total = self.state.right_paned.width();
            let pos = self.state.right_paned.position();
            if total > 300 && pos > 0 && total - pos >= 220 {
                self.state.inspector_width.set((total - pos).clamp(220, 440));
            }
        }
        set_rev(&self.state.inspector_revealer, show_inspector);
        if show_inspector {
            let target_w = self.state.inspector_width.get().clamp(220, 440);
            let apply_pos = move |paned: &gtk::Paned| {
                let total = paned.width();
                if total > 0 {
                    let eff_w = target_w.min((total - 440).max(220));
                    paned.set_position((total - eff_w).max(220));
                }
            };
            apply_pos(&self.state.right_paned);
            let weak_rp = self.state.right_paned.downgrade();
            let weak_ir = self.state.inspector_revealer.downgrade();
            glib::idle_add_local_once(move || {
                if let (Some(p), Some(r)) = (weak_rp.upgrade(), weak_ir.upgrade()) {
                    if r.reveals_child() {
                        apply_pos(&p);
                    }
                }
            });
        }

        let active_view = self.state.active_view.borrow().clone();
        if !modern {
            if active_view != "tracks" {
                self.state.main_stack.set_visible_child_name("tracks");
            }
            self.state.tracks_stack.set_visible_child_name("list");
        } else {
            self.state.main_stack.set_visible_child_name(&active_view);
        }
        sync_track_properties_action(&self.state, modern, &active_view);

        let show_banner = modern && *self.state.active_view.borrow() == "tracks";
        set_rev(&self.state.banner_revealer, show_banner);

        if mode_switched {
            adwaita_theme::animate_fade_in(self.state.center_column.upcast_ref(), 180);
        }

        let dark = if let Some(window) = self.state.window.upgrade() {
            self.state.applying_theme.set(true);
            let dark = adwaita_theme::apply(
                &window,
                modern,
                s.color_scheme,
                s.theme_palette,
                s.accent_color,
            );
            self.state.applying_theme.set(false);
            if mode_switched {
                let _ = gtk::prelude::WidgetExt::activate_action(
                    &window,
                    "win.sync-modern-surface",
                    None,
                );
            }
            dark
        } else {
            adwaita_theme::resolve_dark(s.color_scheme)
        };
        sync_header_title(&self.state);
        self.player_bar.queue_redraw();
        self.nav.slots[3].queue_draw();

        let scheme_key = match s.color_scheme {
            UiColorScheme::Auto => "auto",
            UiColorScheme::Light => "light",
            UiColorScheme::Dark => "dark",
        };
        self.state.syncing_chrome.set(true);
        self.toggle_modern_action.set_state(&modern.to_variant());
        self.toggle_theme_action.set_state(&dark.to_variant());
        self.set_scheme_action.set_state(&scheme_key.to_variant());
        self.set_palette_action
            .set_state(&s.theme_palette.as_key().to_variant());
        self.set_accent_action
            .set_state(&s.accent_color.as_key().to_variant());
        self.toggle_sidebar_action
            .set_state(&s.sidebar_visible.to_variant());
        self.toggle_inspector_action
            .set_state(&s.inspector_visible.to_variant());
        if self.state.sidebar_toggle.is_active() != s.sidebar_visible {
            self.state.sidebar_toggle.set_active(s.sidebar_visible);
        }
        if self.state.inspector_toggle.is_active() != s.inspector_visible {
            self.state.inspector_toggle.set_active(s.inspector_visible);
        }
        self.state.syncing_chrome.set(false);
    }

    pub fn refresh_theme(&self) {
        self.apply_state();
    }

    pub fn refresh_totals(&self, totals_text: &str) {
        let formatted = totals_text.replace(" | ", " · ");
        if self.banner_subtitle.label() != formatted {
            self.banner_subtitle.set_label(&formatted);
        }
    }

    pub fn refresh_tick(&self, state: &Snapshot, totals_text: &str) {
        if !self.state.settings.get().modern_ui {
            return;
        }
        self.refresh_totals(totals_text);
        self.player_bar.refresh(
            state,
            Some(&self.inspector.art),
            Some(&self.banner_art),
        );
    }

    pub fn refresh(
        &self,
        state: &Snapshot,
        totals_text: &str,
        flags_text: &str,
        tab_context: &Rc<TabContext>,
        player: &Arc<dyn Control>,
    ) {
        self.refresh_totals(totals_text);
        if !self.state.settings.get().modern_ui {
            self.state.tracks_stack.set_visible_child_name("list");
            return;
        }
        self.player_bar.refresh(
            state,
            Some(&self.inspector.art),
            Some(&self.banner_art),
        );

        let active_tab = state.tabs.iter().find(|t| Some(t.id) == state.active);
        let active_title = active_tab.map_or("Playlist", |t| t.title.as_str());
        if self.banner_title.label() != active_title {
            self.banner_title.set_label(active_title);
        }
        if self.state.active_playlist_title.borrow().as_str() != active_title {
            *self.state.active_playlist_title.borrow_mut() = active_title.to_owned();
            sync_header_title(&self.state);
        }
        let empty = active_tab.is_none_or(|t| t.entries.is_empty());
        self.state.banner_actions.set_visible(!empty);
        self.state
            .tracks_stack
            .set_visible_child_name(if empty { "empty" } else { "list" });

        let is_playing = matches!(
            state.playhead.status,
            PlaybackStatus::Playing | PlaybackStatus::Buffering
        );
        let (play_icon, play_lbl) = if is_playing {
            ("media-playback-pause-symbolic", "Pause")
        } else {
            ("media-playback-start-symbolic", "Play")
        };
        if self.banner_play_icon.icon_name().as_deref() != Some(play_icon) {
            self.banner_play_icon.set_icon_name(Some(play_icon));
        }
        if self.banner_play_label.label() != play_lbl {
            self.banner_play_label.set_label(play_lbl);
        }

        let live_signal =
            state.playhead.entry.is_some() && state.playhead.status != PlaybackStatus::Stopped;
        if self.signal_dot.has_css_class("live") != live_signal {
            if live_signal {
                self.signal_dot.add_css_class("live");
            } else {
                self.signal_dot.remove_css_class("live");
            }
        }
        let sig_txt = chrome::format_quality_badge(&state.playhead)
            .unwrap_or_else(|| "Signal Path".to_owned());
        if self.signal_label.label() != sig_txt {
            self.signal_label.set_label(&sig_txt);
        }

        self.banner_flags.set_visible(!flags_text.is_empty());
        if self.banner_flags.label() != flags_text {
            self.banner_flags.set_label(flags_text);
        }
        let shuffled = state.shuffle != ShuffleMode::None;
        if self.banner_shuffle.has_css_class("active") != shuffled {
            if shuffled {
                self.banner_shuffle.add_css_class("active");
            } else {
                self.banner_shuffle.remove_css_class("active");
            }
        }

        let queue_len = state.queue.len();
        let queue_txt = queue_len.to_string();
        for pill in [&self.nav.header_queue_count, &self.nav.sidebar_queue_count] {
            pill.set_visible(queue_len > 0);
            if queue_len > 0 && pill.label() != queue_txt {
                pill.set_label(&queue_txt);
            }
        }

        self.refresh_inspector(state);
        self.refresh_playlists(state, tab_context, player);
        if let Some(update) = self.state.library_playing.borrow().as_ref() {
            update(state);
        }
    }

    fn refresh_inspector(&self, state: &Snapshot) {
        let head = state.playhead;
        let status_txt = chrome::status_name(head.status);
        if self.inspector.status_pill.label() != status_txt {
            self.inspector.status_pill.set_label(status_txt);
        }
        let playing_cls = matches!(head.status, PlaybackStatus::Playing | PlaybackStatus::Buffering);
        let paused_cls = head.status == PlaybackStatus::Paused;
        for (cls, on) in [("playing", playing_cls), ("paused", paused_cls)] {
            if self.inspector.status_pill.has_css_class(cls) != on {
                if on {
                    self.inspector.status_pill.add_css_class(cls);
                } else {
                    self.inspector.status_pill.remove_css_class(cls);
                }
            }
        }
        let active = head.entry.is_some() && head.status != PlaybackStatus::Stopped;
        if active {
            if let Some(track) = state.playing.as_deref() {
                let (title, artist, album, year_genre) = track_meta(track);
                if self.inspector.title.label() != title {
                    self.inspector.title.set_label(&title);
                }
                if self.inspector.artist.label() != artist {
                    self.inspector.artist.set_label(&artist);
                }
                self.inspector.album.set_visible(!album.is_empty());
                if self.inspector.album.label() != album {
                    self.inspector.album.set_label(&album);
                }
                self.inspector.year_genre.set_visible(!year_genre.is_empty());
                if self.inspector.year_genre.label() != year_genre {
                    self.inspector.year_genre.set_label(&year_genre);
                }
            }
            let is_dsd = head
                .source_format
                .is_some_and(|f| matches!(f.encoding, Encoding::DsdMsb));
            let codec = head
                .source_codec
                .map_or(if is_dsd { "DSD" } else { "PCM" }, |c| c.label());
            if self.inspector.codec.label() != codec {
                self.inspector.codec.set_label(codec);
            }
            let fmt_str = match head.source_format.filter(|f| f.validate().is_ok()) {
                Some(fmt) => match fmt.encoding {
                    Encoding::S32 { valid_bits } => format!("{valid_bits}-bit PCM"),
                    Encoding::F32 => "32-bit Float".to_owned(),
                    Encoding::DsdMsb => "1-bit DSD".to_owned(),
                },
                None => "—".to_owned(),
            };
            if self.inspector.format.label() != fmt_str {
                self.inspector.format.set_label(&fmt_str);
            }
            let rate = head
                .source_format
                .map(|f| f.rate)
                .filter(|&r| r > 0)
                .unwrap_or(head.rate_hz);
            let rate_str = if rate > 0 {
                adwaita_theme::format_sample_rate(rate)
            } else {
                "—".to_owned()
            };
            if self.inspector.rate.label() != rate_str {
                self.inspector.rate.set_label(&rate_str);
            }
            self.inspector
                .rate
                .set_tooltip_text((rate > 0).then(|| format!("{rate} Hz")).as_deref());
            let ch_str = match head.source_format.map(|f| f.channels) {
                Some(1) => "Mono".to_owned(),
                Some(2) => "Stereo".to_owned(),
                Some(n) if n > 0 => format!("{n} ch"),
                _ => "—".to_owned(),
            };
            if self.inspector.channels.label() != ch_str {
                self.inspector.channels.set_label(&ch_str);
            }
            let br_str = head
                .source_file_kbps
                .filter(|&k| k > 0)
                .map_or_else(|| "—".to_owned(), |k| format!("{k} kbps"));
            if self.inspector.bitrate.label() != br_str {
                self.inspector.bitrate.set_label(&br_str);
            }
        } else {
            if self.inspector.title.label() != "Not Playing" {
                self.inspector.title.set_label("Not Playing");
            }
            if self.inspector.artist.label() != "No active track" {
                self.inspector.artist.set_label("No active track");
            }
            self.inspector.album.set_visible(false);
            self.inspector.year_genre.set_visible(false);
            for lbl in [
                &self.inspector.codec,
                &self.inspector.format,
                &self.inspector.rate,
                &self.inspector.channels,
                &self.inspector.bitrate,
            ] {
                if lbl.label() != "—" {
                    lbl.set_label("—");
                }
            }
        }
    }

    fn refresh_playlists(
        &self,
        state: &Snapshot,
        tab_context: &Rc<TabContext>,
        player: &Arc<dyn Control>,
    ) {
        let playing_entry =
            (state.playhead.status != PlaybackStatus::Stopped).then_some(state.playhead.entry).flatten();
        let next_keys: Vec<PlaylistRowKey> = state
            .tabs
            .iter()
            .map(|tab| PlaylistRowKey {
                id: tab.id,
                title: tab.title.clone(),
                count: tab.entries.len(),
                active: state.active == Some(tab.id),
                playing: playing_entry.is_some_and(|pe| tab.entries.iter().any(|e| e.id == pe)),
            })
            .collect();
        if *self.playlist_keys.borrow() == next_keys {
            return;
        }
        *self.playlist_keys.borrow_mut() = next_keys.clone();

        tab_context.dismiss_popup();
        while let Some(old) = self.sidebar_playlists.first_child() {
            self.sidebar_playlists.remove(&old);
        }
        for key in &next_keys {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            row.set_valign(gtk::Align::Center);
            let icon_name = if key.playing {
                "audio-volume-high-symbolic"
            } else {
                "view-list-symbolic"
            };
            let icon = gtk::Image::from_icon_name(icon_name);
            icon.set_pixel_size(16);
            icon.set_width_request(16);
            icon.set_valign(gtk::Align::Center);
            if key.playing {
                icon.add_css_class("ddb-playing-icon");
            }
            row.append(&icon);
            let title = gtk::Label::builder()
                .label(&key.title)
                .xalign(0.0)
                .valign(gtk::Align::Center)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .hexpand(true)
                .build();
            let count = gtk::Label::builder()
                .label(&key.count.to_string())
                .valign(gtk::Align::Center)
                .build();
            count.add_css_class("ddb-count-pill");
            row.append(&title);
            row.append(&count);

            let btn = gtk::Button::builder()
                .child(&row)
                .focus_on_click(false)
                .build();
            btn.add_css_class("flat");
            btn.add_css_class("ddb-playlist-item");
            if key.active {
                btn.add_css_class("active");
            }
            let id = key.id;
            let ctrl = player.clone();
            let st = self.state.clone();
            let nav = self.nav.clone();
            let files = self.state.files.clone();
            btn.connect_clicked(move |_| {
                let snap = ctrl.snapshot();
                if let Some(tab) = snap.tabs.iter().find(|t| t.id == id) {
                    let _ = ctrl.try_command(Command::Select {
                        tab: id,
                        entries: tab.selected.to_vec(),
                    });
                }
                switch_view_impl(&st, &nav, &ctrl, &files, "tracks");
            });
            tab_context.attach(&btn, Some(id), true);
            self.sidebar_playlists.append(&btn);
        }
    }
}

fn sync_track_properties_action(state: &ShellState, modern: bool, active_view: &str) {
    let enabled = !(modern && active_view == "library");
    if let Some(win) = state.window.upgrade() {
        if let Some(action) = win
            .lookup_action("track-properties")
            .and_then(|a| a.downcast::<gio::SimpleAction>().ok())
        {
            action.set_enabled(enabled);
        }
    }
}

fn switch_view_impl(
    state: &Rc<ShellState>,
    nav: &Rc<NavHandles>,
    player: &Arc<dyn Control>,
    files: &Option<Arc<dyn FileControl>>,
    target: &str,
) {
    let slot_idx = match target {
        "library" => Some(0),
        "queue" => Some(1),
        "lyrics" => Some(2),
        "equalizer" => Some(3),
        _ => None,
    };
    if let Some(idx) = slot_idx {
        let mut mounted = nav.mounted.borrow_mut();
        if !mounted[idx] {
            let (title, sub) = match idx {
                0 => ("Music Library", "Browse artists, albums, folders and cover art"),
                1 => ("Playback Queue", "Manage upcoming tracks scheduled to play next"),
                2 => ("Lyrics", "Synchronized and embedded song lyrics"),
                _ => ("Equalizer", "18-band graphic equalizer and preamp"),
            };
            let (header, panel): (gtk::Box, gtk::Widget) = match idx {
                0 => match (files, state.window.upgrade()) {
                    (Some(f), Some(w)) => {
                        let (panel, scanning_pill, update_playing) =
                            crate::library::panel_with_header_status(&w, f.clone(), true);
                        update_playing(&player.snapshot());
                        *state.library_playing.borrow_mut() = Some(update_playing);
                        (
                            view_header_with_end(title, sub, Some(scanning_pill.upcast_ref())),
                            panel.upcast(),
                        )
                    }
                    _ => (
                        view_header(title, sub),
                        unavailable_panel(
                            "Media Library Unavailable",
                            "Media library service is not active in this session.",
                        )
                        .upcast(),
                    ),
                },
                1 => (
                    view_header(title, sub),
                    crate::queue_manager::panel(player.clone()).upcast(),
                ),
                2 => (
                    view_header(title, sub),
                    match (files, state.window.upgrade()) {
                        (Some(f), Some(w)) => {
                            crate::lyrics::panel(&w, f.clone(), player.clone()).upcast()
                        }
                        _ => unavailable_panel(
                            "Lyrics Unavailable",
                            "File service is not active in this session.",
                        )
                        .upcast(),
                    },
                ),
                _ => (
                    view_header(title, sub),
                    match files {
                        Some(f) => crate::equalizer::panel(player.clone(), f.clone()).upcast(),
                        None => unavailable_panel(
                            "Equalizer Unavailable",
                            "DSP settings service is not active in this session.",
                        )
                        .upcast(),
                    },
                ),
            };
            nav.slots[idx].append(&header);
            nav.slots[idx].append(&panel);
            mounted[idx] = true;
        }
    }

    *state.active_view.borrow_mut() = target.to_owned();
    state.main_stack.set_visible_child_name(target);
    sync_header_title(state);
    let modern = state.settings.get().modern_ui;
    sync_track_properties_action(state, modern, target);
    let show_banner = modern && target == "tracks";
    if show_banner {
        state.banner_revealer.set_visible(true);
        state.banner_revealer.set_reveal_child(true);
    } else {
        state.banner_revealer.set_reveal_child(false);
    }
    if let Some(bar) = state.player_bar_ref.get() {
        bar.set_active_view(target);
    }

    nav.syncing.set(true);
    for &(id, ref btn) in &nav.switcher_btns {
        let active = id == target;
        if btn.is_active() != active {
            btn.set_active(active);
        }
    }
    nav.syncing.set(false);

    for &(id, ref btn) in &nav.sidebar_btns {
        let active = id == target;
        if btn.has_css_class("active") != active {
            if active {
                btn.add_css_class("active");
            } else {
                btn.remove_css_class("active");
            }
        }
    }
}
