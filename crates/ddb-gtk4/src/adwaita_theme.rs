//! Authentic GNOME HIG / Libadwaita styling & `adw::StyleManager` integration.
use crate::files::UiColorScheme;
use adw::prelude::*;
use gtk::glib;
use std::{
    cell::RefCell,
    sync::{
        atomic::{AtomicBool, Ordering},
        OnceLock,
    },
};

type SavedGtkSettings = (Option<String>, Option<String>, bool, Option<String>);

static INITIAL_SETTINGS: OnceLock<SavedGtkSettings> = OnceLock::new();
static MODERN_ACTIVE: AtomicBool = AtomicBool::new(true);
static TOPLEVEL_HOOKED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static SWITCH_PROVIDER: RefCell<Option<gtk::CssProvider>> = const { RefCell::new(None) };
    static ADWAITA_PROVIDER: RefCell<Option<gtk::CssProvider>> = const { RefCell::new(None) };
    static LAST_APPLIED: RefCell<Option<(bool, bool)>> = const { RefCell::new(None) };
}

pub(crate) const EQUALIZER_ICON: &str = "ddb-equalizer-symbolic";

const EQUALIZER_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16">
  <g fill="#2e3436">
    <rect x="2" y="2" width="2" height="12" rx="1" opacity="0.38"/>
    <rect x="7" y="2" width="2" height="12" rx="1" opacity="0.38"/>
    <rect x="12" y="2" width="2" height="12" rx="1" opacity="0.38"/>
    <rect x="2" y="9" width="2" height="5" rx="1"/>
    <rect x="7" y="4" width="2" height="10" rx="1"/>
    <rect x="12" y="7" width="2" height="7" rx="1"/>
    <circle cx="3" cy="9" r="2"/>
    <circle cx="8" cy="4" r="2"/>
    <circle cx="13" cy="7" r="2"/>
  </g>
</svg>
"##;

fn install_bundled_icons(display: &gtk::gdk::Display) {
    let base = std::env::temp_dir().join("deadbeef-ng-icons");
    let dir = base.join("hicolor/scalable/actions");
    if std::fs::create_dir_all(&dir).is_ok() {
        let svg_path = dir.join("ddb-equalizer-symbolic.svg");
        if std::fs::read_to_string(&svg_path).ok().as_deref() != Some(EQUALIZER_SVG) {
            let _ = std::fs::write(&svg_path, EQUALIZER_SVG);
        }
        let theme = gtk::IconTheme::for_display(display);
        let paths = theme.search_path();
        if !paths.iter().any(|p| p == &base) {
            theme.add_search_path(&base);
        }
    }
}

/// Format audio sample rates cleanly for display (e.g. 5.6 MHz, 44.1 kHz, 96 kHz).
pub(crate) fn format_sample_rate(hz: u32) -> String {
    if hz >= 1_000_000 {
        format!("{:.1} MHz", hz as f64 / 1_000_000.0)
    } else if hz >= 1_000 {
        let khz = hz as f64 / 1_000.0;
        if (khz - khz.round()).abs() < 0.05 {
            format!("{} kHz", khz.round() as u32)
        } else {
            format!("{khz:.1} kHz")
        }
    } else {
        format!("{hz} Hz")
    }
}

/// Determine whether a widget sits inside a dark Adwaita theme surface.
pub(crate) fn is_dark(widget: &impl IsA<gtk::Widget>) -> bool {
    if let Some(win) = widget.as_ref().root().and_downcast::<gtk::Window>() {
        if win.has_css_class("ddb-adw-dark") {
            return true;
        }
        if win.has_css_class("ddb-adw-light") {
            return false;
        }
    }
    if is_modern() {
        return adw::StyleManager::default().is_dark();
    }
    let c = widget.as_ref().color();
    (0.2126 * c.red() + 0.7152 * c.green() + 0.0722 * c.blue()) > 0.5
}

fn read_color_scheme_nick(settings: &gtk::Settings) -> Option<String> {
    settings.find_property("gtk-interface-color-scheme")?;
    let val = settings.property_value("gtk-interface-color-scheme");
    let (_, ev) = glib::EnumValue::from_value(&val)?;
    Some(ev.nick().to_owned())
}

fn set_color_scheme_nick(settings: &gtk::Settings, nick: &str) -> bool {
    let Some(pspec) = settings.find_property("gtk-interface-color-scheme") else {
        return false;
    };
    let Some(enum_class) = glib::EnumClass::with_type(pspec.value_type()) else {
        return false;
    };
    let Some(val) = enum_class.to_value_by_nick(nick) else {
        return false;
    };
    settings.set_property_from_value("gtk-interface-color-scheme", &val);
    true
}

fn initial_settings(settings: &gtk::Settings) -> &SavedGtkSettings {
    INITIAL_SETTINGS.get_or_init(|| {
        (
            settings.gtk_theme_name().map(Into::into),
            settings.gtk_icon_theme_name().map(Into::into),
            settings.is_gtk_application_prefer_dark_theme(),
            read_color_scheme_nick(settings),
        )
    })
}

pub(crate) fn is_modern() -> bool {
    MODERN_ACTIVE.load(Ordering::Relaxed)
}

#[cfg(test)]
pub(crate) fn set_modern_for_test(modern: bool) {
    MODERN_ACTIVE.store(modern, Ordering::Relaxed);
}

pub(crate) fn install(window: &gtk::ApplicationWindow) {
    let _ = adw::init();
    if let Some(settings) = gtk::Settings::default() {
        let _ = initial_settings(&settings);
    }
    let display = gtk::prelude::WidgetExt::display(window);
    install_bundled_icons(&display);
    SWITCH_PROVIDER.with(|slot| {
        if slot.borrow().is_none() {
            let p = gtk::CssProvider::new();
            p.load_from_data(CLASSIC_SWITCH_CSS);
            gtk::style_context_add_provider_for_display(
                &display,
                &p,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 2,
            );
            *slot.borrow_mut() = Some(p);
        }
    });
    ADWAITA_PROVIDER.with(|slot| {
        if slot.borrow().is_none() {
            let p = gtk::CssProvider::new();
            gtk::style_context_add_provider_for_display(
                &display,
                &p,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 2,
            );
            *slot.borrow_mut() = Some(p);
        }
    });
    if !TOPLEVEL_HOOKED.swap(true, Ordering::AcqRel) {
        gtk::Window::toplevels().connect_items_changed(|model, pos, _, added| {
            if !is_modern() || added == 0 {
                return;
            }
            for idx in pos..pos + added {
                if let Some(win) = model.item(idx).and_downcast::<gtk::Window>() {
                    if !win.has_css_class("ddb-modern") {
                        decorate_window(&win, "");
                    }
                }
            }
        });
    }
}

pub(crate) fn resolve_dark(scheme: UiColorScheme) -> bool {
    match scheme {
        UiColorScheme::Dark => true,
        UiColorScheme::Light => false,
        UiColorScheme::Auto => {
            let mgr = adw::StyleManager::default();
            if mgr.color_scheme() == adw::ColorScheme::Default {
                return mgr.is_dark();
            }
            gtk::Settings::default().is_some_and(|s| {
                let (_, _, orig_dark, ref orig_nick) = initial_settings(&s);
                match orig_nick.as_deref() {
                    Some("dark") => true,
                    Some("light") => false,
                    _ => *orig_dark,
                }
            })
        }
    }
}

pub(crate) fn apply(
    window: &gtk::ApplicationWindow,
    modern: bool,
    scheme: UiColorScheme,
) -> bool {
    let _ = adw::init();
    MODERN_ACTIVE.store(modern, Ordering::Relaxed);
    let mgr = adw::StyleManager::default();
    let dark = if modern {
        if let Some(settings) = gtk::Settings::default() {
            let _ = initial_settings(&settings);
            if settings.gtk_icon_theme_name().as_deref() != Some("Adwaita") {
                settings.set_gtk_icon_theme_name(Some("Adwaita"));
            }
        }
        let adw_scheme = match scheme {
            UiColorScheme::Auto => adw::ColorScheme::Default,
            UiColorScheme::Light => adw::ColorScheme::ForceLight,
            UiColorScheme::Dark => adw::ColorScheme::ForceDark,
        };
        if mgr.color_scheme() != adw_scheme {
            mgr.set_color_scheme(adw_scheme);
        }
        mgr.is_dark()
    } else {
        if mgr.color_scheme() != adw::ColorScheme::Default {
            mgr.set_color_scheme(adw::ColorScheme::Default);
        }
        if let Some(settings) = gtk::Settings::default() {
            let (orig_theme, orig_icons, orig_dark, orig_scheme) =
                initial_settings(&settings).clone();
            if settings.gtk_theme_name().as_deref() != orig_theme.as_deref() {
                settings.set_gtk_theme_name(orig_theme.as_deref());
            }
            if settings.gtk_icon_theme_name().as_deref() != orig_icons.as_deref() {
                settings.set_gtk_icon_theme_name(orig_icons.as_deref());
            }
            let target_nick = orig_scheme.as_deref().unwrap_or("default");
            if !set_color_scheme_nick(&settings, target_nick)
                && settings.is_gtk_application_prefer_dark_theme() != orig_dark
            {
                settings.set_gtk_application_prefer_dark_theme(orig_dark);
            }
        }
        mgr.is_dark()
    };

    let changed = LAST_APPLIED.with(|slot| {
        let next = (modern, dark);
        if *slot.borrow() == Some(next) {
            false
        } else {
            *slot.borrow_mut() = Some(next);
            true
        }
    });
    if changed {
        ADWAITA_PROVIDER.with(|slot| {
            if let Some(p) = slot.borrow().as_ref() {
                if modern {
                    let css = format!(
                        "{ADWAITA_BASE_CSS}\n{}",
                        if dark { ADWAITA_DARK_CSS } else { ADWAITA_LIGHT_CSS }
                    );
                    p.load_from_data(&css);
                } else {
                    p.load_from_data("");
                }
            }
        });
    }

    let sync_window_classes = |win: &gtk::Window| {
        for (class, active) in [
            ("ddb-modern", modern),
            ("ddb-adw-dark", modern && dark),
            ("ddb-adw-light", modern && !dark),
        ] {
            if win.has_css_class(class) != active {
                if active {
                    win.add_css_class(class);
                } else {
                    win.remove_css_class(class);
                }
            }
        }
    };
    sync_window_classes(window.upcast_ref());
    if changed {
        let toplevels = gtk::Window::toplevels();
        for idx in 0..toplevels.n_items() {
            if let Some(win) = toplevels.item(idx).and_downcast::<gtk::Window>() {
                if win.as_ptr() != window.upcast_ref::<gtk::Window>().as_ptr() {
                    if modern {
                        decorate_window(&win, "");
                    }
                    sync_window_classes(&win);
                }
            }
        }
    }
    dark
}

pub(crate) fn animate_fade_in(widget: &gtk::Widget, duration_ms: u64) {
    let dur = duration_ms.max(1);
    widget.set_opacity(0.0);
    let start = std::time::Instant::now();
    widget.add_tick_callback(move |w, _| {
        let t = (start.elapsed().as_secs_f64() * 1000.0 / dur as f64).clamp(0.0, 1.0);
        let eased = 1.0 - (1.0 - t).powi(3);
        w.set_opacity(eased);
        if t >= 1.0 {
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    });
    let weak = widget.downgrade();
    glib::timeout_add_local_once(std::time::Duration::from_millis(dur + 80), move || {
        if let Some(w) = weak.upgrade() {
            w.set_opacity(1.0);
        }
    });
}

pub(crate) fn clear_label_focus(widget: &gtk::Widget) {
    if let Some(lbl) = widget.downcast_ref::<gtk::Label>() {
        if lbl.is_selectable() && lbl.is_focusable() {
            lbl.set_focusable(false);
        }
    }
    let mut child = widget.first_child();
    while let Some(item) = child.take() {
        clear_label_focus(&item);
        child = item.next_sibling();
    }
}

pub(crate) fn animate_window_open(window: &gtk::Window) {
    if window.has_css_class("ddb-adw-animated") {
        return;
    }
    window.add_css_class("ddb-adw-animated");
    clear_label_focus(window.upcast_ref());
    window.connect_map(|w| {
        clear_label_focus(w.upcast_ref());
        if let Some(focused) = gtk::prelude::GtkWindowExt::focus(w) {
            if focused.downcast_ref::<gtk::Label>().is_some() {
                focused.set_focusable(false);
                gtk::prelude::GtkWindowExt::set_focus(w, None::<&gtk::Widget>);
            }
        }
        gtk::prelude::GtkWindowExt::set_focus_visible(w, false);
        if is_modern() {
            animate_fade_in(w.upcast_ref(), 160);
        }
    });
}

pub(crate) fn decorate_window(window: &gtk::Window, title: &str) {
    if !is_modern() {
        return;
    }
    if !title.is_empty() && window.title().is_none() {
        window.set_title(Some(title));
    }
    if !window.has_css_class("ddb-adw-dialog") {
        window.add_css_class("ddb-adw-dialog");
    }
    // `adw::ApplicationWindow` manages its own chrome via `adw::ToolbarView`.
    if window.is::<adw::ApplicationWindow>() {
        return;
    }
    if !window.has_css_class("message") && window.titlebar().is_none() && !window.is_realized() {
        let hb = adw::HeaderBar::builder()
            .show_start_title_buttons(true)
            .show_end_title_buttons(true)
            .build();
        hb.add_css_class("ddb-adw-headerbar");
        window.set_titlebar(Some(&hb));
    }
    animate_window_open(window);
}

const CLASSIC_SWITCH_CSS: &str = "
window:not(.ddb-modern) headerbar.ddb-classic-headerbar {
    min-height: 28px;
    padding: 0 6px;
    background-image: none;
    background-color: @theme_bg_color;
    color: @theme_fg_color;
    border-bottom: 1px solid alpha(currentColor, 0.14);
    box-shadow: none;
}
window:not(.ddb-modern) headerbar.ddb-classic-headerbar:backdrop {
    background-image: none;
    background-color: @theme_bg_color;
    color: alpha(@theme_fg_color, 0.78);
}
window:not(.ddb-modern) headerbar.ddb-classic-headerbar windowcontrols > button {
    min-width: 20px;
    min-height: 20px;
    padding: 0;
    margin: 2px;
}
.ddb-switch-modern-btn {
    border-radius: 9999px;
    padding: 1px 10px;
    min-height: 22px;
    font-weight: 600;
    font-size: 12px;
    background-image: none;
    background-color: alpha(#3584e4, 0.16);
    color: #3584e4;
    border: 1px solid alpha(#3584e4, 0.34);
    box-shadow: none;
    outline-style: none;
}
.ddb-switch-modern-btn:hover {
    background-color: alpha(#3584e4, 0.26);
}
";

const ADWAITA_BASE_CSS: &str = "
/* --- Libadwaita 1.7 Base Typography & Surfaces --- */
window, dialog {
    font-family: \"Adwaita Sans\", \"Cantarell\", \"Inter\", system-ui, sans-serif;
    outline-style: none;
}
window.csd {
    border-radius: 12px;
}
window.csd.maximized,
window.csd.fullscreen,
window.csd.tiled {
    border-radius: 0;
}
.dim-label {
    opacity: 0.62;
}
.ddb-title-1 {
    font-size: 18px;
    font-weight: 700;
}
.ddb-title-2 {
    font-size: 15px;
    font-weight: 700;
}
.ddb-section-title {
    font-size: 10.5px;
    font-weight: 700;
    letter-spacing: 0.06em;
    opacity: 0.58;
    margin: 4px 10px 3px 10px;
}

/* --- HeaderBar, Window Controls & Flat GNOME AdwViewSwitcher --- */
headerbar.ddb-adw-headerbar {
    min-height: 42px;
    padding: 0 6px;
    border-radius: 12px 12px 0 0;
    box-shadow: none;
    background-image: none;
    border-top: none;
    border-left: none;
    border-right: none;
}
headerbar.ddb-adw-headerbar.ddb-flat-headerbar,
headerbar.ddb-adw-headerbar.ddb-flat-headerbar:backdrop {
    background-color: transparent;
    border-bottom: none;
}
window.maximized headerbar.ddb-adw-headerbar,
window.fullscreen headerbar.ddb-adw-headerbar,
window.tiled headerbar.ddb-adw-headerbar {
    border-radius: 0;
}
headerbar.ddb-adw-headerbar button,
headerbar.ddb-adw-headerbar menubutton > button {
    border-radius: 7px;
    min-height: 28px;
    min-width: 28px;
    padding: 3px 6px;
    border: none;
    background-image: none;
    background-color: transparent;
    box-shadow: none;
    outline-style: none;
    transition: background-color 140ms ease, color 140ms ease, border-color 140ms ease, box-shadow 140ms ease;
}
headerbar.ddb-adw-headerbar button.circular,
button.circular {
    border-radius: 9999px;
    min-width: 28px;
    min-height: 28px;
    padding: 0;
}
headerbar.ddb-adw-headerbar windowcontrols > button {
    min-width: 24px;
    min-height: 24px;
    padding: 0;
    margin: 9px 3px;
    border-radius: 9999px;
    border: none;
    box-shadow: none;
    background-image: none;
    transition: background-color 140ms ease, color 140ms ease;
}
headerbar.ddb-adw-headerbar windowcontrols > button > image {
    min-width: 16px;
    min-height: 16px;
    padding: 0;
    margin: 0;
}
.ddb-view-switcher {
    background-color: transparent;
    padding: 0;
    border: none;
    box-shadow: none;
}
headerbar.ddb-adw-headerbar .ddb-view-switcher > button {
    border-radius: 7px;
    padding: 3px 7px;
    min-height: 28px;
    font-weight: 600;
    font-size: 12.5px;
    border: 1px solid transparent;
    background-image: none;
    background-color: transparent;
    box-shadow: none;
    outline-style: none;
    transition: background-color 140ms ease, color 140ms ease, border-color 140ms ease, box-shadow 140ms ease;
}

/* --- Navigation Sidebar --- */
.ddb-sidebar {
    padding: 8px 8px 6px 8px;
}
button.flat.ddb-nav-item,
button.flat.ddb-playlist-item {
    border-radius: 7px;
    padding: 5px 10px;
    margin: 0;
    min-height: 30px;
    font-size: 13px;
    font-weight: 500;
    background-image: none;
    background-color: transparent;
    border: none;
    box-shadow: none;
    outline-style: none;
    transition: background-color 140ms ease, color 140ms ease;
}
.ddb-sidebar-pane > separator {
    min-height: 1px;
    margin: 4px 2px;
    border-radius: 0;
    background-color: alpha(currentColor, 0.08);
    transition: background-color 140ms ease;
}
.ddb-sidebar-pane > separator:hover {
    background-color: alpha(#3584e4, 0.55);
}
.ddb-count-pill {
    border-radius: 9999px;
    font-size: 10.5px;
    font-weight: 600;
    padding: 1px 6px;
    background-color: alpha(currentColor, 0.12);
}
.ddb-sidebar-footer {
    padding-top: 6px;
    margin-top: 4px;
    border-top: 1px solid alpha(currentColor, 0.08);
}
.ddb-sidebar-footer .ddb-pill-btn {
    padding: 4px 10px;
}
.ddb-status-dot {
    min-width: 7px;
    min-height: 7px;
    border-radius: 9999px;
    background-color: alpha(currentColor, 0.30);
}
.ddb-status-dot.live {
    background-color: #33d17a;
}

/* --- Banner, Pills & Empty State --- */
.ddb-playlist-banner {
    padding: 10px 14px;
    border-bottom: 1px solid alpha(currentColor, 0.08);
}
.ddb-playlist-banner .ddb-pill-btn,
.ddb-playlist-banner .ddb-pill-primary {
    padding: 4px 10px;
}
.ddb-banner-art {
    min-width: 50px;
    min-height: 50px;
    border-radius: 10px;
    background-image: linear-gradient(135deg, alpha(#3584e4, 0.34), alpha(#1c71d8, 0.14));
    box-shadow: 0 3px 10px rgba(0, 0, 0, 0.22);
}
.ddb-pill-btn {
    border-radius: 9999px;
    padding: 4px 12px;
    min-height: 28px;
    font-weight: 600;
    font-size: 12.5px;
    border: none;
    background-image: none;
    box-shadow: none;
    outline-style: none;
    transition: background-color 140ms ease, color 140ms ease, border-color 140ms ease;
}
.ddb-pill-primary,
button.suggested-action {
    border-radius: 9999px;
    padding: 4px 14px;
    min-height: 28px;
    font-weight: 600;
    font-size: 12.5px;
    border: none;
    background-image: none;
    background-color: #3584e4;
    color: #ffffff;
    box-shadow: 0 2px 6px rgba(53, 132, 228, 0.26);
    outline-style: none;
    transition: background-color 140ms ease, box-shadow 140ms ease;
}
.ddb-pill-primary label,
.ddb-pill-primary image,
button.suggested-action label,
button.suggested-action image {
    color: #ffffff;
}
.ddb-pill-primary:hover,
button.suggested-action:hover {
    background-color: #4a93ea;
}
.ddb-pill-primary:active,
button.suggested-action:active {
    background-color: #1c71d8;
}
.ddb-pill-primary:disabled,
button.suggested-action:disabled {
    box-shadow: none;
}
.ddb-pill-primary:disabled label,
.ddb-pill-primary:disabled image,
button.suggested-action:disabled label,
button.suggested-action:disabled image {
    color: #ffffff;
}
button.destructive-action {
    border-radius: 9999px;
    padding: 4px 14px;
    min-height: 28px;
    font-weight: 600;
    font-size: 12.5px;
    border: none;
    background-image: none;
    background-color: #e01b24;
    color: #ffffff;
    box-shadow: none;
    transition: background-color 140ms ease;
}
button.destructive-action:hover {
    background-color: #ed333b;
}
button.destructive-action label {
    color: #ffffff;
}
.ddb-empty-state {
    padding: 28px;
}

/* --- Playlist Table --- */
.ddb-playlist-header {
    padding: 5px 12px;
    font-size: 11.5px;
    font-weight: 600;
    border-bottom: 1px solid alpha(currentColor, 0.08);
}
.ddb-playlist-header separator {
    background-color: alpha(currentColor, 0.16);
    min-width: 1px;
}
.ddb-playlist {
    background-color: transparent;
}
.ddb-playlist row {
    border-radius: 7px;
    margin: 1px 8px;
    background-color: transparent;
    border: none;
    outline-style: none;
    transition: background-color 120ms ease;
}
.ddb-track-cells {
    padding: 4px 8px;
    min-height: 30px;
    border-radius: 7px;
}
.ddb-compact .ddb-track-cells {
    padding: 1px 8px;
    min-height: 22px;
}
.ddb-relaxed .ddb-track-cells {
    padding: 7px 8px;
    min-height: 38px;
}
.ddb-track-cells.ddb-current-track {
    background-color: alpha(#3584e4, 0.16);
    font-weight: 600;
}
.ddb-playlist-group {
    padding: 14px 16px 6px;
    font-weight: 700;
    font-size: 13px;
}

/* --- Bottom Player Bar --- */
.ddb-player-bar {
    padding: 5px 14px 8px;
    border-radius: 0 0 12px 12px;
}
window.maximized .ddb-player-bar,
window.fullscreen .ddb-player-bar,
window.tiled .ddb-player-bar,
window.maximized .ddb-prefs-footer,
window.fullscreen .ddb-prefs-footer,
window.tiled .ddb-prefs-footer {
    border-radius: 0;
}
.ddb-seek-scale trough,
.ddb-volume-scale trough,
scale trough {
    min-height: 4px;
    min-width: 4px;
    border-radius: 9999px;
    border: none;
    background-image: none;
    background-color: alpha(currentColor, 0.18);
}
.ddb-seek-scale:hover trough {
    background-color: alpha(currentColor, 0.25);
}
.ddb-seek-scale highlight,
.ddb-volume-scale highlight,
scale highlight {
    border-radius: 9999px;
    border: none;
    margin: 0;
    background-image: none;
    background-color: #3584e4;
}
.ddb-seek-scale slider,
.ddb-volume-scale slider,
scale slider {
    min-width: 12px;
    min-height: 12px;
    margin: -4px;
    border-radius: 9999px;
    background-image: none;
    background-color: #ffffff;
    border: none;
    box-shadow: 0 1px 4px rgba(0, 0, 0, 0.40);
    transition: min-width 120ms ease, min-height 120ms ease, margin 120ms ease;
}
.ddb-seek-scale:hover slider,
.ddb-volume-scale:hover slider {
    min-width: 14px;
    min-height: 14px;
    margin: -5px;
}
.ddb-time-btn {
    padding: 2px 6px;
    min-height: 20px;
    min-width: 0;
    border: none;
    border-radius: 6px;
    background-image: none;
    background-color: transparent;
    box-shadow: none;
}
.ddb-play-btn {
    min-width: 44px;
    min-height: 44px;
    padding: 0;
    border: none;
    border-radius: 9999px;
    background-image: none;
    background-color: #3584e4;
    color: #ffffff;
    box-shadow: 0 2px 8px rgba(53, 132, 228, 0.36);
    outline-style: none;
    transition: background-color 140ms ease, box-shadow 140ms ease;
}
.ddb-play-btn image {
    color: #ffffff;
    -gtk-icon-size: 22px;
}
.ddb-play-btn:hover {
    background-color: #4a93ea;
}
.ddb-play-btn:active {
    background-color: #1c71d8;
}
.ddb-icon-btn,
menubutton.ddb-icon-btn > button {
    border-radius: 9999px;
    min-width: 30px;
    min-height: 30px;
    padding: 0;
    border: none;
    background-image: none;
    background-color: transparent;
    box-shadow: none;
    outline-style: none;
    transition: background-color 140ms ease, color 140ms ease;
}
.ddb-player-bar .ddb-icon-btn,
.ddb-player-bar menubutton.ddb-icon-btn > button {
    min-width: 34px;
    min-height: 34px;
}
.ddb-player-bar .ddb-icon-btn image,
.ddb-player-bar menubutton.ddb-icon-btn > button image {
    -gtk-icon-size: 19px;
}
.ddb-icon-btn.has-badge {
    padding: 0 7px;
}
.ddb-icon-btn:disabled {
    opacity: 1.0;
}
.ddb-icon-btn:disabled image {
    opacity: 0.42;
}
.ddb-icon-btn.active-mode,
menubutton.ddb-icon-btn.active-mode > button {
    background-color: alpha(#3584e4, 0.20);
}
.ddb-art-frame {
    border-radius: 8px;
    padding: 0;
    border: none;
    min-width: 80px;
    min-height: 80px;
    background-image: none;
    background-color: alpha(currentColor, 0.08);
    box-shadow: 0 2px 6px rgba(0, 0, 0, 0.22);
}
.ddb-quality-pill {
    border-radius: 9999px;
    padding: 2px 9px;
    min-height: 22px;
    font-size: 11px;
    font-weight: 600;
    background-image: none;
    background-color: alpha(#3584e4, 0.16);
    border: 1px solid alpha(#3584e4, 0.30);
    box-shadow: none;
}

/* --- Inspector --- */
.ddb-inspector {
    padding: 10px 12px;
}
.ddb-inspector-art-frame {
    border-radius: 12px;
    min-width: 168px;
    min-height: 168px;
    background-color: alpha(currentColor, 0.08);
    box-shadow: 0 6px 18px rgba(0, 0, 0, 0.28);
}
.ddb-inspector-card {
    border-radius: 10px;
    padding: 8px 10px;
}
.ddb-inspector-card .ddb-section-title {
    margin: 0 0 6px 0;
}
.ddb-inspector-row {
    padding: 4px 0;
    border-bottom: 1px solid alpha(currentColor, 0.07);
}
.ddb-status-pill {
    border-radius: 9999px;
    padding: 2px 9px;
    font-size: 11px;
    font-weight: 700;
    background-color: alpha(currentColor, 0.10);
}
.ddb-status-pill.playing {
    background-color: alpha(#3584e4, 0.22);
}
.ddb-status-pill.paused {
    background-color: alpha(#e5a50a, 0.22);
}

/* --- Global Adwaita Controls, Inputs, Popovers & Dialogs --- */
button,
menubutton > button {
    border-radius: 7px;
    min-height: 28px;
    padding: 3px 10px;
    background-image: none;
    box-shadow: none;
    outline-style: none;
    transition: background-color 140ms ease, color 140ms ease, border-color 140ms ease, opacity 140ms ease;
}
button:disabled,
entry:disabled,
spinbutton:disabled,
dropdown > button:disabled {
    opacity: 0.48;
}
box.linked > button,
box.linked > button.ddb-pill-btn {
    border-radius: 0;
}
box.linked > button:first-child,
box.linked > button.ddb-pill-btn:first-child {
    border-top-left-radius: 7px;
    border-bottom-left-radius: 7px;
}
box.linked > button:last-child,
box.linked > button.ddb-pill-btn:last-child {
    border-top-right-radius: 7px;
    border-bottom-right-radius: 7px;
}
box.linked > button.ddb-pill-btn:first-child {
    border-top-left-radius: 9999px;
    border-bottom-left-radius: 9999px;
}
box.linked > button.ddb-pill-btn:last-child {
    border-top-right-radius: 9999px;
    border-bottom-right-radius: 9999px;
}
entry,
searchentry,
spinbutton,
dropdown > button,
combobox button {
    border-radius: 7px;
    min-height: 28px;
    background-image: none;
    box-shadow: none;
    outline-style: none;
    transition: border-color 140ms ease, background-color 140ms ease;
}
entry:focus-within,
searchentry:focus-within,
spinbutton:focus-within {
    border-color: #3584e4;
}
spinbutton > button {
    border: none;
    border-radius: 0;
    min-width: 24px;
    min-height: 24px;
    padding: 0;
    background-color: transparent;
}
spinbutton > button:last-child {
    border-radius: 0 7px 7px 0;
}
spinbutton > button:hover {
    background-color: alpha(currentColor, 0.08);
}
checkbutton > check {
    min-width: 17px;
    min-height: 17px;
    border-radius: 5px;
    background-image: none;
    box-shadow: none;
    transition: background-color 140ms ease, border-color 140ms ease;
}
checkbutton > check:checked {
    background-color: #3584e4;
    border-color: #3584e4;
    color: #ffffff;
}
switch {
    min-width: 42px;
    min-height: 22px;
    border-radius: 9999px;
    border: none;
    background-image: none;
    box-shadow: none;
    transition: background-color 160ms ease;
}
switch:checked {
    background-color: #3584e4;
}
switch > slider {
    min-width: 16px;
    min-height: 16px;
    margin: 3px;
    border-radius: 9999px;
    border: none;
    background-image: none;
    background-color: #ffffff;
    box-shadow: 0 1px 3px rgba(0, 0, 0, 0.30);
    transition: margin 160ms ease;
}
progressbar trough,
levelbar trough {
    min-height: 6px;
    border-radius: 9999px;
    border: none;
    background-color: alpha(currentColor, 0.14);
}
progressbar progress,
levelbar block.filled {
    border-radius: 9999px;
    background-color: #3584e4;
}
frame {
    border-radius: 10px;
}
scrolledwindow.frame {
    border-radius: 10px;
    border: 1px solid alpha(currentColor, 0.10);
}
scrolledwindow.frame > list,
scrolledwindow.frame > listview,
scrolledwindow.frame > gridview,
scrolledwindow.frame > textview,
scrolledwindow.frame > viewport > list {
    border-radius: 9px;
}
.ddb-action-row {
    border-radius: 8px;
    padding: 7px 10px;
    min-height: 40px;
    background-color: transparent;
    background-image: none;
    border: none;
    box-shadow: none;
    outline-style: none;
    transition: background-color 140ms ease;
}
expander > title {
    border-radius: 7px;
    padding: 4px 6px;
}
notebook,
notebook > stack {
    background-color: transparent;
    border: none;
}
notebook > header {
    border-bottom: 1px solid alpha(currentColor, 0.08);
    background-color: transparent;
}
notebook > header tab {
    border-radius: 7px 7px 0 0;
    padding: 5px 10px;
    min-height: 26px;
    border: none;
    background-image: none;
}
paned > separator {
    min-width: 1px;
    min-height: 1px;
    background-color: alpha(currentColor, 0.08);
    transition: background-color 140ms ease;
}
paned > separator:hover {
    background-color: alpha(#3584e4, 0.48);
}
tooltip {
    border-radius: 8px;
    padding: 4px 8px;
}
popover > contents {
    border-radius: 12px;
    padding: 5px;
    background-image: none;
    box-shadow: 0 8px 22px rgba(0, 0, 0, 0.34);
}
popover modelbutton,
popover button.ddb-menu-item,
popover menubutton.ddb-menu-item > button {
    border-radius: 7px;
    padding: 5px 10px;
    min-height: 28px;
    font-size: 13px;
    font-weight: 400;
    border: none;
    box-shadow: none;
    background-image: none;
    background-color: transparent;
    outline-style: none;
    transition: background-color 120ms ease, color 120ms ease;
}
popover.menu modelbutton check,
popover.menu modelbutton radio {
    min-width: 14px;
    min-height: 14px;
    margin: 0 8px 0 0;
    padding: 0;
    background-image: none;
    border: 1px solid alpha(currentColor, 0.32);
    background-color: transparent;
}
popover.menu modelbutton radio {
    border-radius: 9999px;
}
popover.menu modelbutton check {
    border-radius: 4px;
}
popover.menu modelbutton check:checked,
popover.menu modelbutton radio:checked {
    background-color: #3584e4;
    border-color: #3584e4;
    color: #ffffff;
}
popover.menu accelerator {
    margin-left: 18px;
    opacity: 0.56;
    font-size: 11.5px;
}
.ddb-eq-curve {
    border-radius: 10px;
    padding: 2px;
}
.ddb-eq-preamp-col {
    border-radius: 8px;
    padding: 6px 8px;
    background-color: alpha(currentColor, 0.04);
}
.ddb-eq-band-val {
    font-size: 10.5px;
    font-weight: 600;
}
.ddb-eq-freq {
    font-size: 10.5px;
    font-weight: 500;
    opacity: 0.70;
}
.ddb-eq-axis {
    font-size: 9.5px;
    opacity: 0.54;
}
scale.ddb-eq-scale trough {
    min-width: 4px;
    border-radius: 9999px;
}
scale.ddb-eq-scale slider {
    min-width: 13px;
    min-height: 13px;
    margin: -4.5px;
}
searchbar > revealer > box {
    padding: 6px 12px;
    border-bottom: 1px solid alpha(currentColor, 0.08);
    background-image: none;
    background-color: transparent;
}
scrollbar trough {
    background-color: transparent;
    border: none;
}
scrollbar slider {
    min-width: 5px;
    min-height: 5px;
    border-radius: 9999px;
    background-color: alpha(currentColor, 0.24);
}
scrollbar slider:hover {
    background-color: alpha(currentColor, 0.42);
}
columnview header button,
treeview header button {
    border-radius: 0;
    border: none;
    border-bottom: 1px solid alpha(currentColor, 0.08);
    background-color: transparent;
    min-height: 26px;
    padding: 3px 8px;
}
.ddb-view-header {
    padding-bottom: 10px;
    margin-bottom: 10px;
    border-bottom: 1px solid alpha(currentColor, 0.08);
}
.ddb-scan-pill {
    border-radius: 9999px;
    padding: 5px 12px;
    font-size: 12px;
    font-weight: 600;
}
.ddb-scan-progress trough {
    min-height: 4px;
    border-radius: 9999px;
    background-color: alpha(currentColor, 0.20);
}
.ddb-scan-progress progress {
    min-height: 4px;
    border-radius: 9999px;
    background-color: currentColor;
}
.ddb-scan-pill button.ddb-scan-stop {
    min-width: 22px;
    min-height: 22px;
    padding: 0;
    margin: -2px -6px -2px 2px;
    border-radius: 9999px;
    color: inherit;
    background-color: transparent;
}
.ddb-scan-pill button.ddb-scan-stop:hover {
    background-color: alpha(currentColor, 0.16);
}
.ddb-scan-pill button.ddb-scan-stop:active {
    background-color: alpha(currentColor, 0.26);
}
.ddb-scan-pill button.ddb-scan-stop:disabled {
    opacity: 0.45;
}
.ddb-library-toolbar {
    min-height: 34px;
}
.ddb-library-toolbar searchentry {
    min-height: 32px;
    border-radius: 9999px;
    padding-left: 10px;
    padding-right: 10px;
}
.ddb-library-toolbar button.ddb-pill-btn {
    min-height: 32px;
    padding: 0 14px;
}
.ddb-library-toolbar button.ddb-icon-pill-btn {
    min-width: 32px;
    min-height: 32px;
    padding: 0;
}
.ddb-library-pager > button {
    min-height: 32px;
    min-width: 32px;
    padding: 0 10px;
}
.ddb-library-pager > button:first-child {
    border-radius: 9999px 0 0 9999px;
}
.ddb-library-pager > button:last-child {
    border-radius: 0 9999px 9999px 0;
}
.ddb-cover-stepper > button.ddb-cover-readout {
    min-width: 64px;
    padding: 0 8px;
    font-size: 12px;
    font-weight: 600;
}
.ddb-cover {
    border-radius: 10px;
    padding: 6px;
}
.ddb-cover-art {
    border-radius: 8px;
}
.ddb-cover-placeholder {
    border-radius: 8px;
    background-color: alpha(currentColor, 0.055);
    border: 1px solid alpha(currentColor, 0.08);
}
.ddb-cover-playing-badge {
    min-width: 24px;
    min-height: 24px;
    border-radius: 9999px;
    background-color: #3584e4;
    color: #ffffff;
    box-shadow: 0 2px 6px rgba(0, 0, 0, 0.35);
}
button.ddb-cover-play-btn {
    padding: 0;
    border-radius: 9999px;
    border: none;
    background-color: rgba(53, 132, 228, 0.92);
    color: #ffffff;
    box-shadow: 0 3px 10px rgba(0, 0, 0, 0.42);
}
button.ddb-cover-play-btn:hover {
    background-color: #3584e4;
    box-shadow: 0 4px 12px rgba(0, 0, 0, 0.5);
}
button.ddb-cover-play-btn:active {
    background-color: #1c71d8;
}
scrolledwindow.ddb-library-frame {
    border-radius: 12px;
}
scrolledwindow.ddb-library-frame > gridview,
scrolledwindow.ddb-library-frame > listview {
    border-radius: 12px;
}
gridview.ddb-library-grid {
    padding: 6px;
}
gridview > child {
    border-radius: 12px;
    padding: 3px;
    margin: 3px;
    transition: background-color 140ms ease, box-shadow 140ms ease;
}
scrolledwindow.ddb-library-frame > listview > row {
    border-radius: 8px;
    margin: 1px 4px;
}
list.boxed-list {
    border-radius: 10px;
}
scrolledwindow > viewport {
    background-color: transparent;
}
textview,
textview > text {
    background-color: transparent;
    color: inherit;
}

/* --- Adwaita Preferences / Settings --- */
.ddb-prefs-sidebar {
    min-width: 212px;
    padding: 8px 6px;
}
.ddb-prefs-search {
    margin: 2px 2px 6px;
}
.ddb-pref-page {
    padding: 2px 4px 16px;
}
.ddb-pref-group-title {
    font-size: 13.5px;
    font-weight: 700;
    margin-bottom: 1px;
}
.ddb-pref-card {
    border-radius: 10px;
    padding: 11px 13px;
}
.ddb-pref-row {
    padding: 4px 0;
    min-height: 30px;
}
.ddb-pref-card checkbutton {
    min-height: 28px;
    padding: 2px 0;
}
.ddb-pref-card separator {
    margin: 2px 0;
}
.ddb-clean-flow,
.ddb-clean-flow flowboxchild {
    padding: 0;
    margin: 0;
    background-color: transparent;
    border: none;
    box-shadow: none;
}
.ddb-volume-ramp {
    border-radius: 6px;
    padding: 2px 4px;
    transition: background-color 140ms ease;
}
.ddb-volume-ramp:hover {
    background-color: alpha(currentColor, 0.07);
}
.ddb-prefs-footer {
    padding: 8px 14px;
    border-top: 1px solid alpha(currentColor, 0.08);
    border-radius: 0 0 12px 12px;
}
dialog.about headerbar {
    background-image: none;
    background-color: transparent;
    border: none;
    box-shadow: none;
}
dialog.about headerbar windowcontrols > button,
dialog.about button.close {
    min-width: 24px;
    min-height: 24px;
    padding: 0;
    border-radius: 9999px;
    background-image: none;
    border: none;
    box-shadow: none;
}
dialog.about headerbar windowcontrols > button > image,
dialog.about button.close > image {
    min-width: 16px;
    min-height: 16px;
    padding: 0;
    margin: 0;
}
window.dialog.message.csd {
    border-radius: 14px;
}
window.dialog.message .titlebar {
    min-height: 0;
    padding: 0;
    margin: 0;
    background-image: none;
    background-color: transparent;
    border: none;
    box-shadow: none;
}
window.dialog.message box.dialog-vbox.vertical {
    padding: 20px 18px 18px;
    border-spacing: 12px;
}
window.dialog.message label.title {
    font-size: 16px;
    font-weight: 700;
}
window.dialog.message .dialog-action-box {
    margin-top: 6px;
}
window.dialog.message .dialog-action-area {
    border-spacing: 10px;
}
window.dialog.message.csd .dialog-action-area button,
window.dialog.message.csd .dialog-action-area button:first-child,
window.dialog.message.csd .dialog-action-area button:last-child {
    border-radius: 9999px;
    min-height: 34px;
    padding: 6px 18px;
    font-weight: 600;
    border-style: solid;
    border-width: 1px;
}
.ddb-theme-card {
    border-radius: 10px;
    padding: 6px;
    border: 2px solid transparent;
    background-image: none;
    box-shadow: none;
    transition: border-color 150ms ease, background-color 140ms ease;
}
.ddb-theme-card.active {
    border-color: #3584e4;
}
.ddb-theme-preview-light,
.ddb-theme-preview-dark,
.ddb-theme-preview-auto {
    min-width: 84px;
    min-height: 48px;
    border-radius: 7px;
    padding: 0;
}
.ddb-theme-preview-light {
    background-color: #ffffff;
    border: 1px solid rgba(0, 0, 0, 0.14);
}
.ddb-theme-preview-dark {
    background-color: #202024;
    border: 1px solid rgba(255, 255, 255, 0.14);
}
.ddb-theme-preview-auto {
    background-image: linear-gradient(135deg, #ffffff 50%, #202024 50%);
    border: 1px solid alpha(currentColor, 0.18);
}
.ddb-theme-preview-bar {
    min-height: 11px;
    border-bottom: 1px solid rgba(128, 128, 128, 0.22);
    background-color: rgba(128, 128, 128, 0.12);
}
.ddb-theme-preview-pill {
    min-width: 24px;
    min-height: 8px;
    border-radius: 9999px;
    background-color: #3584e4;
    margin: 10px;
}
";

const ADWAITA_DARK_CSS: &str = "
window, dialog {
    background-color: #222226;
    color: #ffffff;
    border: 1px solid rgba(255, 255, 255, 0.09);
}
window.ddb-modern {
    border: none;
}
button, menubutton > button, checkbutton {
    color: #ffffff;
}
.accent {
    color: #78aeed;
}
.error {
    color: #ff7b63;
}
entry.error,
searchentry.error,
spinbutton.error {
    border-color: #ff7b63;
}
image.warning,
label.warning {
    color: #f6d32d;
    background-color: transparent;
    border: none;
    padding: 0;
}
.dim-label {
    color: rgba(255, 255, 255, 0.62);
    opacity: 1;
}
headerbar.ddb-adw-headerbar {
    background-color: #28282c;
    color: #ffffff;
    border-bottom: 1px solid rgba(255, 255, 255, 0.08);
}
headerbar.ddb-adw-headerbar:backdrop {
    background-color: #242428;
}
headerbar.ddb-adw-headerbar button:hover,
headerbar.ddb-adw-headerbar menubutton > button:hover {
    background-color: rgba(255, 255, 255, 0.09);
}
headerbar.ddb-adw-headerbar button:active,
headerbar.ddb-adw-headerbar menubutton > button:active {
    background-color: rgba(255, 255, 255, 0.16);
}
headerbar.ddb-adw-headerbar button.toggle:checked,
headerbar.ddb-adw-headerbar button.toggle.flat:checked {
    background-color: rgba(255, 255, 255, 0.14);
}
headerbar.ddb-adw-headerbar button.toggle:checked image {
    color: #78aeed;
}
headerbar.ddb-adw-headerbar button.circular,
button.circular {
    border-radius: 9999px;
    min-width: 28px;
    min-height: 28px;
    padding: 0;
}
headerbar.ddb-adw-headerbar windowcontrols > button {
    background-color: rgba(255, 255, 255, 0.08);
}
headerbar.ddb-adw-headerbar windowcontrols > button:hover {
    background-color: rgba(255, 255, 255, 0.18);
}
headerbar.ddb-adw-headerbar .ddb-view-switcher > button label,
headerbar.ddb-adw-headerbar .ddb-view-switcher > button image {
    color: rgba(255, 255, 255, 0.66);
}
headerbar.ddb-adw-headerbar .ddb-view-switcher > button:hover {
    background-color: rgba(255, 255, 255, 0.08);
}
headerbar.ddb-adw-headerbar .ddb-view-switcher > button:checked {
    background-color: rgba(255, 255, 255, 0.15);
    border: 1px solid rgba(255, 255, 255, 0.10);
}
headerbar.ddb-adw-headerbar .ddb-view-switcher > button:checked label,
headerbar.ddb-adw-headerbar .ddb-view-switcher > button:checked image {
    color: #ffffff;
}
.ddb-sidebar,
.ddb-prefs-sidebar {
    background-color: #2c2c30;
    border-right: 1px solid rgba(255, 255, 255, 0.08);
}
.ddb-nav-item:hover,
.ddb-playlist-item:hover,
button.flat.ddb-nav-item:hover,
button.flat.ddb-playlist-item:hover {
    background-color: rgba(255, 255, 255, 0.07);
}
.ddb-nav-item:active,
.ddb-playlist-item:active,
button.flat.ddb-nav-item:active,
button.flat.ddb-playlist-item:active {
    background-color: rgba(255, 255, 255, 0.12);
}
.ddb-nav-item.active,
.ddb-playlist-item.active,
button.flat.ddb-nav-item.active,
button.flat.ddb-playlist-item.active,
button.flat.ddb-nav-item.active:hover,
button.flat.ddb-playlist-item.active:hover {
    background-color: rgba(53, 132, 228, 0.22);
}
.ddb-nav-item.active > box label,
.ddb-nav-item.active > box image,
.ddb-playlist-item.active > box label,
.ddb-playlist-item.active > box image {
    color: #99c1f1;
    font-weight: 600;
}
.ddb-playing-icon {
    color: #78aeed;
}
.ddb-center-canvas {
    background-color: #1e1e22;
}
button,
menubutton > button,
.ddb-pill-btn {
    background-color: #34343a;
    border: 1px solid rgba(255, 255, 255, 0.06);
}
button.flat {
    background-color: transparent;
    border-color: transparent;
}
button:hover:not(:disabled),
button.flat:hover:not(:disabled),
menubutton > button:hover:not(:disabled),
.ddb-pill-btn:hover:not(:disabled) {
    background-color: #404048;
}
button.flat:hover:not(:disabled) {
    background-color: rgba(255, 255, 255, 0.08);
}
button:active:not(:disabled),
menubutton > button:active:not(:disabled),
.ddb-pill-btn:active:not(:disabled) {
    background-color: #4a4a54;
}
button.flat:active:not(:disabled) {
    background-color: rgba(255, 255, 255, 0.14);
}
button:focus-visible,
button.flat:focus-visible {
    outline: 2px solid rgba(120, 174, 237, 0.65);
    outline-offset: -2px;
}
.ddb-pill-btn.active {
    background-color: rgba(53, 132, 228, 0.22);
    border-color: transparent;
}
.ddb-pill-btn.active:hover:not(:disabled) {
    background-color: rgba(53, 132, 228, 0.30);
}
.ddb-pill-btn.active label,
.ddb-pill-btn.active image {
    color: #99c1f1;
}
.ddb-playlist-header label {
    color: rgba(255, 255, 255, 0.56);
}
.ddb-playlist row:hover {
    background-color: rgba(255, 255, 255, 0.05);
}
.ddb-playlist row:selected {
    background-color: rgba(53, 132, 228, 0.24);
}
.ddb-track-cells label {
    color: #f2f2f4;
}
.ddb-track-cells.ddb-current-track label,
.ddb-track-cells.ddb-current-track image {
    color: #78aeed;
}
.ddb-playlist-group {
    color: #99c1f1;
}
.ddb-player-bar {
    background-color: #26262a;
    border-top: 1px solid rgba(255, 255, 255, 0.09);
}
.ddb-time-btn label,
.ddb-time-btn:disabled label {
    color: rgba(255, 255, 255, 0.62);
}
.ddb-icon-btn:hover:not(:disabled) {
    background-color: rgba(255, 255, 255, 0.08);
}
.ddb-icon-btn.active-mode image,
.ddb-icon-btn.active-mode label {
    color: #78aeed;
}
.ddb-quality-pill label {
    color: #8ab4f8;
}
.ddb-inspector {
    background-color: #26262a;
    border-left: 1px solid rgba(255, 255, 255, 0.08);
}
.ddb-inspector-card,
.ddb-pref-card,
.ddb-theme-card {
    background-color: #303036;
    border: 1px solid rgba(255, 255, 255, 0.07);
}
.ddb-eq-curve {
    background-color: #19191d;
    border: 1px solid rgba(255, 255, 255, 0.08);
}
.ddb-eq-band-val.boost {
    color: #78aeed;
}
.ddb-eq-band-val.cut {
    color: #f8e45c;
}
.ddb-theme-card.active {
    border: 2px solid #3584e4;
}
.ddb-status-pill.playing {
    color: #78aeed;
}
.ddb-status-pill.paused {
    color: #f6d32d;
}
popover > contents {
    background-color: #36363c;
    color: #ffffff;
    border: 1px solid rgba(255, 255, 255, 0.10);
}
popover > arrow {
    background-color: #36363c;
    border: 1px solid rgba(255, 255, 255, 0.10);
}
popover modelbutton {
    color: #ffffff;
}
popover button.ddb-menu-item:not(.destructive-menu) label {
    color: #ffffff;
    font-weight: 400;
}
popover modelbutton:hover,
popover button.ddb-menu-item:hover,
popover menubutton.ddb-menu-item > button:hover,
popover button.flat:hover {
    background-color: rgba(255, 255, 255, 0.10);
    color: #ffffff;
}
popover modelbutton:active,
popover button.ddb-menu-item:active,
popover menubutton.ddb-menu-item > button:active,
popover button.flat:active {
    background-color: rgba(255, 255, 255, 0.16);
}
popover button.ddb-menu-item:focus:not(:hover) {
    background-color: transparent;
}
popover button.ddb-menu-item.destructive-menu label {
    color: #ff7b63;
}
popover button.ddb-menu-item.destructive-menu:hover {
    background-color: rgba(224, 27, 36, 0.18);
}
entry,
searchentry,
spinbutton,
dropdown > button,
combobox button {
    background-color: #323238;
    color: #ffffff;
    border: 1px solid rgba(255, 255, 255, 0.10);
}
checkbutton > check {
    background-color: #323238;
    border: 1px solid rgba(255, 255, 255, 0.25);
}
switch {
    background-color: rgba(255, 255, 255, 0.22);
}
.ddb-cover,
list.boxed-list {
    background-color: #2c2c32;
}
.view,
listview,
list,
columnview,
treeview,
gridview,
textview,
textview > text {
    background-color: #26262c;
    color: #f2f2f4;
}
list.ddb-playlist,
.ddb-playlist,
.ddb-playlist.view {
    background-color: transparent;
}
listview > row:hover,
list > row:hover,
gridview > child:hover,
.ddb-action-row:hover {
    background-color: rgba(255, 255, 255, 0.06);
}
.ddb-action-row:active {
    background-color: rgba(255, 255, 255, 0.11);
}
listview > row:selected,
list > row:selected {
    background-color: rgba(53, 132, 228, 0.26);
    color: #ffffff;
}
gridview > child:selected {
    background-color: rgba(53, 132, 228, 0.34);
    box-shadow: inset 0 0 0 1.5px rgba(98, 160, 234, 0.72);
    color: #ffffff;
}
.ddb-cover.playing {
    background-color: rgba(53, 132, 228, 0.16);
    box-shadow: inset 0 0 0 1.5px rgba(98, 160, 234, 0.62);
}
.ddb-cover.playing label {
    color: #99c1f1;
    font-weight: 600;
}
.ddb-pref-card list.boxed-list,
.ddb-inspector-card list.boxed-list,
.ddb-pref-card textview,
.ddb-pref-card textview > text {
    background-color: transparent;
}
.ddb-scan-pill {
    background-color: rgba(53, 132, 228, 0.18);
    border: 1px solid rgba(98, 160, 234, 0.34);
    color: #99c1f1;
}
list > row label,
listview > row label {
    color: #f2f2f4;
}
list > row:selected label,
listview > row:selected label {
    color: #ffffff;
}
stackswitcher > button.toggle:checked,
box.linked > button.toggle:checked {
    background-color: rgba(53, 132, 228, 0.24);
    border-color: rgba(53, 132, 228, 0.36);
    color: #99c1f1;
}
stackswitcher > button.toggle:checked label,
box.linked > button.toggle:checked label {
    color: #99c1f1;
}
frame {
    border: 1px solid rgba(255, 255, 255, 0.09);
}
notebook > header tab:checked {
    background-color: rgba(255, 255, 255, 0.10);
    color: #ffffff;
}
expander > title:hover {
    background-color: rgba(255, 255, 255, 0.06);
}
tooltip {
    background-color: #18181b;
    color: #ffffff;
    border: 1px solid rgba(255, 255, 255, 0.14);
}
box.warning {
    background-color: rgba(229, 165, 10, 0.16);
    border: 1px solid rgba(229, 165, 10, 0.35);
    border-radius: 8px;
    padding: 6px 10px;
}
.ddb-prefs-footer {
    background-color: #26262a;
}
dialog.about,
dialog.about sheet {
    background-color: #222226;
    color: #ffffff;
}
dialog.about list.boxed-list,
dialog.about .card {
    background-color: #303036;
    color: #f2f2f4;
    border: 1px solid rgba(255, 255, 255, 0.08);
    border-radius: 12px;
}
dialog.about list.boxed-list > row {
    background-color: transparent;
    color: #f2f2f4;
}
dialog.about list.boxed-list > row:hover {
    background-color: rgba(255, 255, 255, 0.06);
}
dialog.about button.pill,
dialog.about .version,
dialog.about button.version {
    background-color: rgba(53, 132, 228, 0.22);
    color: #99c1f1;
    border: none;
    box-shadow: none;
}
dialog.about headerbar windowcontrols > button,
dialog.about button.close {
    background-color: rgba(255, 255, 255, 0.10);
    color: #ffffff;
}
dialog.about headerbar windowcontrols > button:hover,
dialog.about button.close:hover {
    background-color: rgba(255, 255, 255, 0.18);
}
";

const ADWAITA_LIGHT_CSS: &str = "
window, dialog {
    background-color: #f5f5f7;
    color: #242429;
    border: 1px solid rgba(0, 0, 0, 0.12);
}
window.ddb-modern {
    border: none;
}
button, menubutton > button, checkbutton {
    color: #242429;
}
.accent {
    color: #1c71d8;
}
.error {
    color: #c01c28;
}
entry.error,
searchentry.error,
spinbutton.error {
    border-color: #c01c28;
}
image.warning,
label.warning {
    color: #986a44;
    background-color: transparent;
    border: none;
    padding: 0;
}
scale slider {
    border: 1px solid rgba(0, 0, 0, 0.16);
}
.dim-label {
    color: rgba(0, 0, 0, 0.58);
    opacity: 1;
}
headerbar.ddb-adw-headerbar {
    background-color: #f2f2f5;
    color: #242429;
    border-bottom: 1px solid rgba(0, 0, 0, 0.09);
}
headerbar.ddb-adw-headerbar:backdrop {
    background-color: #ededf1;
}
headerbar.ddb-adw-headerbar button:hover,
headerbar.ddb-adw-headerbar menubutton > button:hover {
    background-color: rgba(0, 0, 0, 0.07);
}
headerbar.ddb-adw-headerbar button:active,
headerbar.ddb-adw-headerbar menubutton > button:active {
    background-color: rgba(0, 0, 0, 0.13);
}
headerbar.ddb-adw-headerbar button.toggle:checked,
headerbar.ddb-adw-headerbar button.toggle.flat:checked {
    background-color: rgba(0, 0, 0, 0.09);
}
headerbar.ddb-adw-headerbar button.toggle:checked image {
    color: #1c71d8;
}
headerbar.ddb-adw-headerbar button.circular,
button.circular {
    border-radius: 9999px;
    min-width: 28px;
    min-height: 28px;
    padding: 0;
}
headerbar.ddb-adw-headerbar windowcontrols > button {
    background-color: rgba(0, 0, 0, 0.06);
}
headerbar.ddb-adw-headerbar windowcontrols > button:hover {
    background-color: rgba(0, 0, 0, 0.14);
}
headerbar.ddb-adw-headerbar .ddb-view-switcher > button label,
headerbar.ddb-adw-headerbar .ddb-view-switcher > button image {
    color: rgba(0, 0, 0, 0.64);
}
headerbar.ddb-adw-headerbar .ddb-view-switcher > button:hover {
    background-color: rgba(0, 0, 0, 0.06);
}
headerbar.ddb-adw-headerbar .ddb-view-switcher > button:checked {
    background-color: #ffffff;
    border: 1px solid rgba(0, 0, 0, 0.09);
    box-shadow: 0 1px 3px rgba(0, 0, 0, 0.10);
}
headerbar.ddb-adw-headerbar .ddb-view-switcher > button:checked label,
headerbar.ddb-adw-headerbar .ddb-view-switcher > button:checked image {
    color: #1c71d8;
}
.ddb-sidebar,
.ddb-prefs-sidebar {
    background-color: #ececef;
    border-right: 1px solid rgba(0, 0, 0, 0.08);
}
.ddb-nav-item:hover,
.ddb-playlist-item:hover,
button.flat.ddb-nav-item:hover,
button.flat.ddb-playlist-item:hover {
    background-color: rgba(0, 0, 0, 0.06);
}
.ddb-nav-item:active,
.ddb-playlist-item:active,
button.flat.ddb-nav-item:active,
button.flat.ddb-playlist-item:active {
    background-color: rgba(0, 0, 0, 0.10);
}
.ddb-nav-item.active,
.ddb-playlist-item.active,
button.flat.ddb-nav-item.active,
button.flat.ddb-playlist-item.active,
button.flat.ddb-nav-item.active:hover,
button.flat.ddb-playlist-item.active:hover {
    background-color: rgba(53, 132, 228, 0.14);
}
.ddb-nav-item.active > box label,
.ddb-nav-item.active > box image,
.ddb-playlist-item.active > box label,
.ddb-playlist-item.active > box image {
    color: #1c71d8;
    font-weight: 600;
}
.ddb-playing-icon {
    color: #1c71d8;
}
.ddb-center-canvas {
    background-color: #ffffff;
}
button,
menubutton > button,
.ddb-pill-btn {
    background-color: #e9e9ee;
    border: 1px solid rgba(0, 0, 0, 0.06);
}
button.flat {
    background-color: transparent;
    border-color: transparent;
}
button:hover:not(:disabled),
menubutton > button:hover:not(:disabled),
.ddb-pill-btn:hover:not(:disabled) {
    background-color: #dcdce2;
}
button.flat:hover:not(:disabled) {
    background-color: rgba(0, 0, 0, 0.06);
}
button:active:not(:disabled),
menubutton > button:active:not(:disabled),
.ddb-pill-btn:active:not(:disabled) {
    background-color: #d0d0d8;
}
button.flat:active:not(:disabled) {
    background-color: rgba(0, 0, 0, 0.11);
}
button:focus-visible,
button.flat:focus-visible {
    outline: 2px solid rgba(28, 113, 216, 0.55);
    outline-offset: -2px;
}
.ddb-pill-btn.active {
    background-color: rgba(53, 132, 228, 0.16);
    border-color: transparent;
}
.ddb-pill-btn.active:hover:not(:disabled) {
    background-color: rgba(53, 132, 228, 0.24);
}
.ddb-pill-btn.active label,
.ddb-pill-btn.active image {
    color: #1c71d8;
}
.ddb-playlist-header label {
    color: rgba(0, 0, 0, 0.54);
}
.ddb-playlist row:hover {
    background-color: rgba(0, 0, 0, 0.04);
}
.ddb-playlist row:selected {
    background-color: rgba(53, 132, 228, 0.16);
}
.ddb-track-cells label {
    color: #242429;
}
.ddb-track-cells.ddb-current-track label,
.ddb-track-cells.ddb-current-track image {
    color: #1c71d8;
}
.ddb-playlist-group {
    color: #1c71d8;
}
.ddb-player-bar {
    background-color: #f4f4f6;
    border-top: 1px solid rgba(0, 0, 0, 0.09);
}
.ddb-time-btn label,
.ddb-time-btn:disabled label {
    color: rgba(0, 0, 0, 0.58);
}
.ddb-icon-btn:hover:not(:disabled) {
    background-color: rgba(0, 0, 0, 0.06);
}
.ddb-icon-btn.active-mode image,
.ddb-icon-btn.active-mode label {
    color: #1c71d8;
}
.ddb-quality-pill label {
    color: #1c71d8;
}
.ddb-inspector {
    background-color: #f2f2f5;
    border-left: 1px solid rgba(0, 0, 0, 0.08);
}
.ddb-inspector-card,
.ddb-pref-card,
.ddb-theme-card {
    background-color: #ffffff;
    border: 1px solid rgba(0, 0, 0, 0.08);
    box-shadow: 0 1px 3px rgba(0, 0, 0, 0.05);
}
.ddb-eq-curve {
    background-color: #f6f6f9;
    border: 1px solid rgba(0, 0, 0, 0.08);
}
.ddb-eq-band-val.boost {
    color: #1c71d8;
}
.ddb-eq-band-val.cut {
    color: #c64600;
}
.ddb-theme-card.active {
    border: 2px solid #3584e4;
}
.ddb-status-pill.playing {
    color: #1c71d8;
}
.ddb-status-pill.paused {
    color: #986a44;
}
popover > contents {
    background-color: #ffffff;
    color: #242429;
    border: 1px solid rgba(0, 0, 0, 0.10);
}
popover > arrow {
    background-color: #ffffff;
    border: 1px solid rgba(0, 0, 0, 0.10);
}
popover modelbutton {
    color: #242429;
}
popover button.ddb-menu-item:not(.destructive-menu) label {
    color: #242429;
    font-weight: 400;
}
popover modelbutton:hover,
popover button.ddb-menu-item:hover,
popover menubutton.ddb-menu-item > button:hover,
popover button.flat:hover {
    background-color: rgba(0, 0, 0, 0.06);
    color: #242429;
}
popover modelbutton:active,
popover button.ddb-menu-item:active,
popover menubutton.ddb-menu-item > button:active,
popover button.flat:active {
    background-color: rgba(0, 0, 0, 0.11);
}
popover button.ddb-menu-item:focus:not(:hover) {
    background-color: transparent;
}
popover button.ddb-menu-item.destructive-menu label {
    color: #c01c28;
}
popover button.ddb-menu-item.destructive-menu:hover {
    background-color: rgba(192, 28, 40, 0.10);
}
entry,
searchentry,
spinbutton,
dropdown > button,
combobox button {
    background-color: #ebebf0;
    color: #242429;
    border: 1px solid rgba(0, 0, 0, 0.10);
}
checkbutton > check {
    background-color: #ffffff;
    border: 1px solid rgba(0, 0, 0, 0.25);
}
switch {
    background-color: rgba(0, 0, 0, 0.18);
}
.ddb-cover,
list.boxed-list {
    background-color: #f4f4f6;
}
.view,
listview,
list,
columnview,
treeview,
gridview,
textview,
textview > text {
    background-color: #ffffff;
    color: #242429;
}
list.ddb-playlist,
.ddb-playlist,
.ddb-playlist.view {
    background-color: transparent;
}
listview > row:hover,
list > row:hover,
gridview > child:hover,
.ddb-action-row:hover {
    background-color: rgba(0, 0, 0, 0.05);
}
.ddb-action-row:active {
    background-color: rgba(0, 0, 0, 0.09);
}
listview > row:selected,
list > row:selected {
    background-color: rgba(53, 132, 228, 0.16);
    color: #1c71d8;
}
gridview > child:selected {
    background-color: rgba(53, 132, 228, 0.20);
    box-shadow: inset 0 0 0 1.5px rgba(53, 132, 228, 0.65);
    color: #1c71d8;
}
.ddb-cover.playing {
    background-color: rgba(53, 132, 228, 0.12);
    box-shadow: inset 0 0 0 1.5px rgba(53, 132, 228, 0.52);
}
.ddb-cover.playing label {
    color: #1c71d8;
    font-weight: 600;
}
.ddb-pref-card list.boxed-list,
.ddb-inspector-card list.boxed-list,
.ddb-pref-card textview,
.ddb-pref-card textview > text {
    background-color: transparent;
}
.ddb-scan-pill {
    background-color: rgba(53, 132, 228, 0.12);
    border: 1px solid rgba(53, 132, 228, 0.28);
    color: #1c71d8;
}
list > row label,
listview > row label {
    color: #242429;
}
list > row:selected label,
listview > row:selected label {
    color: #1c71d8;
}
stackswitcher > button.toggle:checked,
box.linked > button.toggle:checked {
    background-color: rgba(53, 132, 228, 0.16);
    border-color: rgba(53, 132, 228, 0.30);
    color: #1c71d8;
}
stackswitcher > button.toggle:checked label,
box.linked > button.toggle:checked label {
    color: #1c71d8;
}
frame {
    border: 1px solid rgba(0, 0, 0, 0.09);
}
notebook > header tab:checked {
    background-color: rgba(0, 0, 0, 0.06);
    color: #242429;
}
expander > title:hover {
    background-color: rgba(0, 0, 0, 0.05);
}
tooltip {
    background-color: #2c2c32;
    color: #ffffff;
    border: 1px solid rgba(255, 255, 255, 0.12);
}
box.warning {
    background-color: rgba(229, 165, 10, 0.15);
    border: 1px solid rgba(152, 106, 68, 0.35);
    border-radius: 8px;
    padding: 6px 10px;
}
.ddb-prefs-footer {
    background-color: #f2f2f5;
}
dialog.about,
dialog.about sheet {
    background-color: #f5f5f7;
    color: #242429;
}
dialog.about list.boxed-list,
dialog.about .card {
    background-color: #ffffff;
    color: #242429;
    border: 1px solid rgba(0, 0, 0, 0.08);
    border-radius: 12px;
}
dialog.about list.boxed-list > row {
    background-color: transparent;
    color: #242429;
}
dialog.about list.boxed-list > row:hover {
    background-color: rgba(0, 0, 0, 0.04);
}
dialog.about button.pill,
dialog.about .version,
dialog.about button.version {
    background-color: rgba(53, 132, 228, 0.14);
    color: #1c71d8;
    border: none;
    box-shadow: none;
}
dialog.about headerbar windowcontrols > button,
dialog.about button.close {
    background-color: rgba(0, 0, 0, 0.08);
    color: #242429;
}
dialog.about headerbar windowcontrols > button:hover,
dialog.about button.close:hover {
    background-color: rgba(0, 0, 0, 0.14);
}
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adwaita_css_covers_dark_light_and_switch_controls() {
        for needle in [
            ".ddb-view-switcher",
            ".ddb-sidebar",
            ".ddb-player-bar",
            ".ddb-play-btn",
            ".ddb-inspector-card",
            ".ddb-empty-state",
            ".ddb-pref-card",
            ".ddb-theme-card",
        ] {
            assert!(ADWAITA_BASE_CSS.contains(needle), "missing base selector: {needle}");
        }
        assert!(CLASSIC_SWITCH_CSS.contains(".ddb-switch-modern-btn"));
        assert!(ADWAITA_DARK_CSS.contains("#222226"));
        assert!(ADWAITA_LIGHT_CSS.contains("#f5f5f7"));
    }
}
