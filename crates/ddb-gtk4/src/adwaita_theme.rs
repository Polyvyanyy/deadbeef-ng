//! Authentic GNOME HIG / Libadwaita styling & `adw::StyleManager` integration.
use crate::files::{UiAccentColor, UiColorScheme, UiThemePalette};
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
    static OVERRIDE_PROVIDER: RefCell<Option<gtk::CssProvider>> = const { RefCell::new(None) };
    static ACCENT_PROBE: RefCell<Option<gtk::Widget>> = const { RefCell::new(None) };
    static SYSTEM_ACCENT_HEX: RefCell<Option<(u8, u8, u8)>> = const { RefCell::new(None) };
    static LAST_APPLIED: RefCell<Option<(bool, UiColorScheme, UiThemePalette, UiAccentColor, bool)>> =
        const { RefCell::new(None) };
}

pub(crate) fn register_accent_probe(widget: &impl IsA<gtk::Widget>) {
    ACCENT_PROBE.with(|slot| {
        *slot.borrow_mut() = Some(widget.clone().upcast());
    });
}

fn probe_system_accent_rgb() -> (u8, u8, u8) {
    let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    let from_probe = ACCENT_PROBE.with(|slot| {
        slot.borrow().as_ref().and_then(|w| {
            let rgba = w.color();
            (rgba.alpha() > 0.01).then(|| (to_u8(rgba.red()), to_u8(rgba.green()), to_u8(rgba.blue())))
        })
    });
    if let Some(rgb) = from_probe {
        return rgb;
    }
    let mgr_rgba = adw::StyleManager::default().accent_color_rgba();
    if mgr_rgba.alpha() > 0.01 {
        return (
            to_u8(mgr_rgba.red()),
            to_u8(mgr_rgba.green()),
            to_u8(mgr_rgba.blue()),
        );
    }
    (0x35, 0x84, 0xe4)
}

fn format_hex(rgb: (u8, u8, u8)) -> String {
    format!("#{:02x}{:02x}{:02x}", rgb.0, rgb.1, rgb.2)
}

fn push_token_pair(out: &mut String, root: &mut String, name: &str, value: &str) {
    let var_name = name.replace('_', "-");
    out.push_str(&format!("@define-color {name} {value};\n"));
    root.push_str(&format!("    --{var_name}: {value};\n"));
}

fn accent_preset(accent: UiAccentColor) -> Option<(&'static str, &'static str, &'static str, &'static str)> {
    // (bg, fg, text_light, text_dark) — official GNOME 47+ / Libadwaita 1.6 palette
    match accent {
        UiAccentColor::System => None,
        UiAccentColor::Blue => Some(("#3584e4", "#ffffff", "#1c71d8", "#78aeed")),
        UiAccentColor::Teal => Some(("#2190a4", "#ffffff", "#1b7889", "#6bc6d6")),
        UiAccentColor::Green => Some(("#3a944a", "#ffffff", "#2e7d3c", "#7bd48a")),
        UiAccentColor::Yellow => Some(("#c88800", "#ffffff", "#906200", "#f5c211")),
        UiAccentColor::Orange => Some(("#ed5b00", "#ffffff", "#c44b00", "#ffa348")),
        UiAccentColor::Red => Some(("#e62d42", "#ffffff", "#c01c28", "#ff7b89")),
        UiAccentColor::Pink => Some(("#d56199", "#ffffff", "#b33d78", "#f29ec6")),
        UiAccentColor::Purple => Some(("#9141ac", "#ffffff", "#7a2e94", "#dc8add")),
        UiAccentColor::Slate => Some(("#6f8396", "#ffffff", "#55687a", "#9db0c2")),
    }
}

fn push_tokens(defs: &mut String, root: &mut String, pairs: &[(&str, &str)]) {
    for (k, v) in pairs {
        push_token_pair(defs, root, k, v);
    }
}

const ADWAITA_LIGHT_TOKENS: &[(&str, &str)] = &[
    ("window_bg_color", "#fafafa"),
    ("window_fg_color", "rgba(0, 0, 6, 0.8)"),
    ("view_bg_color", "#ffffff"),
    ("view_fg_color", "#000000"),
    ("headerbar_bg_color", "#ffffff"),
    ("headerbar_fg_color", "rgba(0, 0, 6, 0.8)"),
    ("headerbar_backdrop_color", "#fafafa"),
    ("headerbar_border_color", "rgba(0, 0, 6, 0.8)"),
    ("headerbar_shade_color", "rgba(0, 0, 6, 0.12)"),
    ("card_bg_color", "#ffffff"),
    ("card_fg_color", "rgba(0, 0, 6, 0.8)"),
    ("card_shade_color", "rgba(0, 0, 6, 0.07)"),
    ("dialog_bg_color", "#fafafa"),
    ("dialog_fg_color", "rgba(0, 0, 6, 0.8)"),
    ("popover_bg_color", "#ffffff"),
    ("popover_fg_color", "rgba(0, 0, 6, 0.8)"),
    ("popover_shade_color", "rgba(0, 0, 6, 0.07)"),
    ("sidebar_bg_color", "#ebebed"),
    ("sidebar_fg_color", "rgba(0, 0, 6, 0.8)"),
    ("sidebar_backdrop_color", "#f2f2f4"),
    ("sidebar_border_color", "rgba(0, 0, 6, 0.07)"),
    ("sidebar_shade_color", "rgba(0, 0, 6, 0.07)"),
    ("secondary_sidebar_bg_color", "#f3f3f5"),
    ("secondary_sidebar_fg_color", "rgba(0, 0, 6, 0.8)"),
    ("secondary_sidebar_backdrop_color", "#f6f6fa"),
    ("overview_bg_color", "#f0f0f2"),
    ("overview_fg_color", "rgba(0, 0, 6, 0.8)"),
    ("shade_color", "rgba(0, 0, 6, 0.07)"),
    ("scrollbar_outline_color", "#ffffff"),
    ("destructive_bg_color", "#e01b24"),
    ("destructive_fg_color", "#ffffff"),
    ("error_bg_color", "#e01b24"),
    ("error_fg_color", "#ffffff"),
    ("error_color", "#c01c28"),
    ("warning_bg_color", "#e5a50a"),
    ("warning_fg_color", "rgba(0, 0, 6, 0.8)"),
    ("warning_color", "#9c6e03"),
    ("success_bg_color", "#2ec27e"),
    ("success_fg_color", "#ffffff"),
    ("success_color", "#1b8553"),
    ("theme_unfocused_fg_color", "rgba(0, 0, 6, 0.8)"),
    ("theme_unfocused_text_color", "#000000"),
    ("theme_unfocused_bg_color", "#fafafa"),
    ("theme_unfocused_base_color", "#ffffff"),
];

const ADWAITA_DARK_TOKENS: &[(&str, &str)] = &[
    ("window_bg_color", "#222226"),
    ("window_fg_color", "#ffffff"),
    ("view_bg_color", "#1d1d20"),
    ("view_fg_color", "#ffffff"),
    ("headerbar_bg_color", "#2e2e32"),
    ("headerbar_fg_color", "#ffffff"),
    ("headerbar_backdrop_color", "#222226"),
    ("headerbar_border_color", "#ffffff"),
    ("headerbar_shade_color", "rgba(0, 0, 6, 0.36)"),
    ("card_bg_color", "rgba(255, 255, 255, 0.08)"),
    ("card_fg_color", "#ffffff"),
    ("card_shade_color", "rgba(0, 0, 6, 0.36)"),
    ("dialog_bg_color", "#36363a"),
    ("dialog_fg_color", "#ffffff"),
    ("popover_bg_color", "#36363a"),
    ("popover_fg_color", "#ffffff"),
    ("popover_shade_color", "rgba(0, 0, 6, 0.25)"),
    ("sidebar_bg_color", "#2e2e32"),
    ("sidebar_fg_color", "#ffffff"),
    ("sidebar_backdrop_color", "#28282c"),
    ("sidebar_border_color", "rgba(0, 0, 6, 0.36)"),
    ("sidebar_shade_color", "rgba(0, 0, 6, 0.25)"),
    ("secondary_sidebar_bg_color", "#28282c"),
    ("secondary_sidebar_fg_color", "#ffffff"),
    ("secondary_sidebar_backdrop_color", "#252529"),
    ("overview_bg_color", "#28282c"),
    ("overview_fg_color", "#ffffff"),
    ("shade_color", "rgba(0, 0, 6, 0.25)"),
    ("scrollbar_outline_color", "rgba(0, 0, 6, 0.5)"),
    ("destructive_bg_color", "#c01c28"),
    ("destructive_fg_color", "#ffffff"),
    ("error_bg_color", "#c01c28"),
    ("error_fg_color", "#ffffff"),
    ("error_color", "#ff7b89"),
    ("warning_bg_color", "#cd9309"),
    ("warning_fg_color", "rgba(0, 0, 6, 0.8)"),
    ("warning_color", "#f8e45c"),
    ("success_bg_color", "#26a269"),
    ("success_fg_color", "#ffffff"),
    ("success_color", "#8ff0a4"),
    ("theme_unfocused_fg_color", "#ffffff"),
    ("theme_unfocused_text_color", "#ffffff"),
    ("theme_unfocused_bg_color", "#222226"),
    ("theme_unfocused_base_color", "#1d1d20"),
];

const DEADBEEF_DARK_TOKENS: &[(&str, &str)] = &[
    ("window_bg_color", "#222226"),
    ("window_fg_color", "#ffffff"),
    ("view_bg_color", "#1e1e22"),
    ("view_fg_color", "#ffffff"),
    ("headerbar_bg_color", "#28282c"),
    ("headerbar_fg_color", "#ffffff"),
    ("headerbar_backdrop_color", "#242428"),
    ("headerbar_border_color", "#ffffff"),
    ("headerbar_shade_color", "rgba(0, 0, 6, 0.36)"),
    ("card_bg_color", "#303036"),
    ("card_fg_color", "#ffffff"),
    ("card_shade_color", "rgba(0, 0, 6, 0.36)"),
    ("dialog_bg_color", "#222226"),
    ("dialog_fg_color", "#ffffff"),
    ("popover_bg_color", "#2e2e34"),
    ("popover_fg_color", "#ffffff"),
    ("popover_shade_color", "rgba(0, 0, 6, 0.28)"),
    ("sidebar_bg_color", "#2c2c30"),
    ("sidebar_fg_color", "#ffffff"),
    ("sidebar_backdrop_color", "#26262a"),
    ("sidebar_border_color", "rgba(0, 0, 6, 0.36)"),
    ("sidebar_shade_color", "rgba(0, 0, 6, 0.25)"),
    ("secondary_sidebar_bg_color", "#26262a"),
    ("secondary_sidebar_fg_color", "#ffffff"),
    ("secondary_sidebar_backdrop_color", "#232327"),
    ("overview_bg_color", "#26262a"),
    ("overview_fg_color", "#ffffff"),
    ("shade_color", "rgba(0, 0, 6, 0.28)"),
    ("scrollbar_outline_color", "rgba(0, 0, 6, 0.5)"),
    ("destructive_bg_color", "#c01c28"),
    ("destructive_fg_color", "#ffffff"),
    ("error_bg_color", "#c01c28"),
    ("error_fg_color", "#ffffff"),
    ("error_color", "#ff7b63"),
    ("warning_bg_color", "#cd9309"),
    ("warning_fg_color", "rgba(0, 0, 6, 0.8)"),
    ("warning_color", "#f6d32d"),
    ("success_bg_color", "#26a269"),
    ("success_fg_color", "#ffffff"),
    ("success_color", "#33d17a"),
    ("theme_unfocused_fg_color", "#ffffff"),
    ("theme_unfocused_text_color", "#ffffff"),
    ("theme_unfocused_bg_color", "#222226"),
    ("theme_unfocused_base_color", "#1e1e22"),
];

const DEADBEEF_LIGHT_TOKENS: &[(&str, &str)] = &[
    ("window_bg_color", "#f5f5f7"),
    ("window_fg_color", "#242429"),
    ("view_bg_color", "#ffffff"),
    ("view_fg_color", "#242429"),
    ("headerbar_bg_color", "#f2f2f5"),
    ("headerbar_fg_color", "#242429"),
    ("headerbar_backdrop_color", "#ededf1"),
    ("headerbar_border_color", "rgba(0, 0, 6, 0.8)"),
    ("headerbar_shade_color", "rgba(0, 0, 6, 0.12)"),
    ("card_bg_color", "#ffffff"),
    ("card_fg_color", "#242429"),
    ("card_shade_color", "rgba(0, 0, 6, 0.07)"),
    ("dialog_bg_color", "#f5f5f7"),
    ("dialog_fg_color", "#242429"),
    ("popover_bg_color", "#ffffff"),
    ("popover_fg_color", "#242429"),
    ("popover_shade_color", "rgba(0, 0, 6, 0.07)"),
    ("sidebar_bg_color", "#ececef"),
    ("sidebar_fg_color", "#242429"),
    ("sidebar_backdrop_color", "#e6e6ea"),
    ("sidebar_border_color", "rgba(0, 0, 6, 0.08)"),
    ("sidebar_shade_color", "rgba(0, 0, 6, 0.07)"),
    ("secondary_sidebar_bg_color", "#f2f2f5"),
    ("secondary_sidebar_fg_color", "#242429"),
    ("secondary_sidebar_backdrop_color", "#ededf1"),
    ("overview_bg_color", "#ececef"),
    ("overview_fg_color", "#242429"),
    ("shade_color", "rgba(0, 0, 6, 0.07)"),
    ("scrollbar_outline_color", "#ffffff"),
    ("destructive_bg_color", "#e01b24"),
    ("destructive_fg_color", "#ffffff"),
    ("error_bg_color", "#e01b24"),
    ("error_fg_color", "#ffffff"),
    ("error_color", "#c01c28"),
    ("warning_bg_color", "#e5a50a"),
    ("warning_fg_color", "rgba(0, 0, 6, 0.8)"),
    ("warning_color", "#986a44"),
    ("success_bg_color", "#2ec27e"),
    ("success_fg_color", "#ffffff"),
    ("success_color", "#1b8553"),
    ("theme_unfocused_fg_color", "#242429"),
    ("theme_unfocused_text_color", "#242429"),
    ("theme_unfocused_bg_color", "#f5f5f7"),
    ("theme_unfocused_base_color", "#ffffff"),
];

const MATRIX_DARK_TOKENS: &[(&str, &str)] = &[
    ("window_bg_color", "#18212f"),
    ("window_fg_color", "#e6f1ee"),
    ("view_bg_color", "#0e141f"),
    ("view_fg_color", "#eaf7f2"),
    ("headerbar_bg_color", "#242f40"),
    ("headerbar_fg_color", "#eef6f4"),
    ("headerbar_backdrop_color", "#1d2636"),
    ("headerbar_border_color", "#768799"),
    ("headerbar_shade_color", "rgba(4, 8, 14, 0.52)"),
    ("card_bg_color", "#141d2b"),
    ("card_fg_color", "#e6f2ee"),
    ("card_shade_color", "rgba(4, 8, 14, 0.48)"),
    ("dialog_bg_color", "#1c2636"),
    ("dialog_fg_color", "#eaf5f2"),
    ("popover_bg_color", "#1d2738"),
    ("popover_fg_color", "#eaf5f2"),
    ("popover_shade_color", "rgba(4, 8, 14, 0.45)"),
    ("sidebar_bg_color", "#212b3b"),
    ("sidebar_fg_color", "#dce8e6"),
    ("sidebar_backdrop_color", "#1b2433"),
    ("sidebar_border_color", "rgba(6, 10, 18, 0.55)"),
    ("sidebar_shade_color", "rgba(4, 8, 14, 0.36)"),
    ("secondary_sidebar_bg_color", "#1e2838"),
    ("secondary_sidebar_fg_color", "#dce8e6"),
    ("secondary_sidebar_backdrop_color", "#192231"),
    ("overview_bg_color", "#1b2433"),
    ("overview_fg_color", "#e6f1ee"),
    ("shade_color", "rgba(4, 8, 14, 0.42)"),
    ("scrollbar_outline_color", "rgba(6, 10, 18, 0.65)"),
    ("destructive_bg_color", "#d93848"),
    ("destructive_fg_color", "#ffffff"),
    ("error_bg_color", "#d93848"),
    ("error_fg_color", "#ffffff"),
    ("error_color", "#ff6b7a"),
    ("warning_bg_color", "#d49a1a"),
    ("warning_fg_color", "#101722"),
    ("warning_color", "#ffd166"),
    ("success_bg_color", "#24cc7e"),
    ("success_fg_color", "#061c12"),
    ("success_color", "#4cf2a1"),
    ("theme_unfocused_fg_color", "#e6f1ee"),
    ("theme_unfocused_text_color", "#eaf7f2"),
    ("theme_unfocused_bg_color", "#18212f"),
    ("theme_unfocused_base_color", "#0e141f"),
];

const MATRIX_LIGHT_TOKENS: &[(&str, &str)] = &[
    ("window_bg_color", "#dce2ea"),
    ("window_fg_color", "#16202e"),
    ("view_bg_color", "#eef2f7"),
    ("view_fg_color", "#141e2b"),
    ("headerbar_bg_color", "#d4dce7"),
    ("headerbar_fg_color", "#16202e"),
    ("headerbar_backdrop_color", "#dde3ec"),
    ("headerbar_border_color", "rgba(20, 30, 44, 0.25)"),
    ("headerbar_shade_color", "rgba(18, 28, 42, 0.16)"),
    ("card_bg_color", "#f6f8fb"),
    ("card_fg_color", "#16202e"),
    ("card_shade_color", "rgba(18, 28, 42, 0.10)"),
    ("dialog_bg_color", "#dfe5ee"),
    ("dialog_fg_color", "#16202e"),
    ("popover_bg_color", "#f2f5f9"),
    ("popover_fg_color", "#16202e"),
    ("popover_shade_color", "rgba(18, 28, 42, 0.12)"),
    ("sidebar_bg_color", "#cfd8e4"),
    ("sidebar_fg_color", "#16202e"),
    ("sidebar_backdrop_color", "#d7dfe9"),
    ("sidebar_border_color", "rgba(18, 28, 42, 0.16)"),
    ("sidebar_shade_color", "rgba(18, 28, 42, 0.10)"),
    ("secondary_sidebar_bg_color", "#d6dee9"),
    ("secondary_sidebar_fg_color", "#16202e"),
    ("secondary_sidebar_backdrop_color", "#dde4ee"),
    ("overview_bg_color", "#d4dce7"),
    ("overview_fg_color", "#16202e"),
    ("shade_color", "rgba(18, 28, 42, 0.10)"),
    ("scrollbar_outline_color", "#eef2f7"),
    ("destructive_bg_color", "#d9303e"),
    ("destructive_fg_color", "#ffffff"),
    ("error_bg_color", "#d9303e"),
    ("error_fg_color", "#ffffff"),
    ("error_color", "#b81d2c"),
    ("warning_bg_color", "#cf9108"),
    ("warning_fg_color", "#141e2b"),
    ("warning_color", "#8f6200"),
    ("success_bg_color", "#1db870"),
    ("success_fg_color", "#ffffff"),
    ("success_color", "#0e804b"),
    ("theme_unfocused_fg_color", "#16202e"),
    ("theme_unfocused_text_color", "#141e2b"),
    ("theme_unfocused_bg_color", "#dce2ea"),
    ("theme_unfocused_base_color", "#eef2f7"),
];

fn build_override_css(
    scheme: UiColorScheme,
    palette: UiThemePalette,
    accent: UiAccentColor,
    dark: bool,
    sys_rgb: (u8, u8, u8),
) -> String {
    let mut defs = String::new();
    let mut root = String::new();
    if palette == UiThemePalette::LedMatrix {
        root.push_str("    --ddb-system-accent: #34e392;\n");
    } else {
        let sys_hex = format_hex(sys_rgb);
        root.push_str(&format!("    --ddb-system-accent: {sys_hex};\n"));
    }

    match palette {
        UiThemePalette::DeaDBeeF => {
            if dark {
                push_tokens(&mut defs, &mut root, DEADBEEF_DARK_TOKENS);
            } else {
                push_tokens(&mut defs, &mut root, DEADBEEF_LIGHT_TOKENS);
            }
        }
        UiThemePalette::Gnome => match scheme {
            UiColorScheme::Auto => {}
            UiColorScheme::Light => push_tokens(&mut defs, &mut root, ADWAITA_LIGHT_TOKENS),
            UiColorScheme::Dark => push_tokens(&mut defs, &mut root, ADWAITA_DARK_TOKENS),
        },
        UiThemePalette::LedMatrix => {
            if dark {
                push_tokens(&mut defs, &mut root, MATRIX_DARK_TOKENS);
            } else {
                push_tokens(&mut defs, &mut root, MATRIX_LIGHT_TOKENS);
            }
        }
    }

    match accent_preset(accent) {
        None if palette == UiThemePalette::LedMatrix => {
            let (bg, fg, text) = if dark {
                ("#34e392", "#061c12", "#52f7aa")
            } else {
                ("#1bc478", "#051c12", "#0d824d")
            };
            for (k, v) in [
                ("accent_bg_color", bg),
                ("accent_fg_color", fg),
                ("accent_color", text),
                ("theme_selected_bg_color", bg),
                ("theme_selected_fg_color", fg),
                ("theme_unfocused_selected_bg_color", bg),
                ("theme_unfocused_selected_fg_color", fg),
            ] {
                push_token_pair(&mut defs, &mut root, k, v);
            }
            root.push_str("    --ddb-matrix-led: #4cf2a1;\n");
        }
        None => {
            if !dark {
                let lum = 0.2126 * (f64::from(sys_rgb.0) / 255.0)
                    + 0.7152 * (f64::from(sys_rgb.1) / 255.0)
                    + 0.0722 * (f64::from(sys_rgb.2) / 255.0);
                if lum > 0.45 {
                    let dark_rgb = (
                        (f64::from(sys_rgb.0) * 0.62).round().clamp(0.0, 255.0) as u8,
                        (f64::from(sys_rgb.1) * 0.62).round().clamp(0.0, 255.0) as u8,
                        (f64::from(sys_rgb.2) * 0.62).round().clamp(0.0, 255.0) as u8,
                    );
                    let darkened = format_hex(dark_rgb);
                    push_token_pair(&mut defs, &mut root, "accent_color", &darkened);
                }
            }
        }
        Some((bg, fg, text_light, text_dark)) => {
            let text = if dark { text_dark } else { text_light };
            for (k, v) in [
                ("accent_bg_color", bg),
                ("accent_fg_color", fg),
                ("accent_color", text),
                ("theme_selected_bg_color", bg),
                ("theme_selected_fg_color", fg),
                ("theme_unfocused_selected_bg_color", bg),
                ("theme_unfocused_selected_fg_color", fg),
            ] {
                push_token_pair(&mut defs, &mut root, k, v);
            }
            if palette == UiThemePalette::LedMatrix {
                root.push_str(&format!("    --ddb-matrix-led: {text_dark};\n"));
            }
        }
    }

    format!("{defs}\n:root {{\n{root}}}\n")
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

/// Determine whether a widget sits inside the tactile LED Matrix / VFD theme.
pub(crate) fn is_matrix(widget: &impl IsA<gtk::Widget>) -> bool {
    widget
        .as_ref()
        .root()
        .and_downcast::<gtk::Window>()
        .is_some_and(|w| w.has_css_class("ddb-palette-matrix"))
}

fn queue_draw_drawing_areas(widget: &gtk::Widget) {
    if widget.is::<gtk::DrawingArea>() {
        widget.queue_draw();
    }
    let mut child = widget.first_child();
    while let Some(item) = child.take() {
        queue_draw_drawing_areas(&item);
        child = item.next_sibling();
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
    OVERRIDE_PROVIDER.with(|slot| {
        if slot.borrow().is_none() {
            let p = gtk::CssProvider::new();
            gtk::style_context_add_provider_for_display(
                &display,
                &p,
                gtk::STYLE_PROVIDER_PRIORITY_USER + 1,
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
    palette: UiThemePalette,
    accent: UiAccentColor,
) -> bool {
    let _ = adw::init();
    MODERN_ACTIVE.store(modern, Ordering::Relaxed);
    let mgr = adw::StyleManager::default();
    let dark = if modern {
        if let Some(settings) = gtk::Settings::default() {
            let _ = initial_settings(&settings);
            let theme = gtk::IconTheme::for_display(&gtk::prelude::WidgetExt::display(window));
            let missing_core = [
                "sidebar-show-symbolic",
                "sidebar-show-right-symbolic",
                "audio-speakers-symbolic",
                "folder-music-symbolic",
                "media-playlist-consecutive-symbolic",
                "applications-graphics-symbolic",
                "network-wired-symbolic",
                "input-keyboard-symbolic",
                "preferences-other-symbolic",
            ]
            .iter()
            .any(|icon| !theme.has_icon(icon));
            if missing_core && settings.gtk_icon_theme_name().as_deref() != Some("Adwaita") {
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
        match scheme {
            UiColorScheme::Auto => mgr.is_dark(),
            UiColorScheme::Light => false,
            UiColorScheme::Dark => true,
        }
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
        let next = (modern, scheme, palette, accent, dark);
        if *slot.borrow() == Some(next) {
            false
        } else {
            *slot.borrow_mut() = Some(next);
            true
        }
    });
    if modern {
        if changed {
            ADWAITA_PROVIDER.with(|slot| {
                if let Some(p) = slot.borrow().as_ref() {
                    p.load_from_data(ADWAITA_MODERN_CSS);
                }
            });
        }
        let need_probe = accent == UiAccentColor::System
            || SYSTEM_ACCENT_HEX.with(|slot| slot.borrow().is_none());
        let cleared_for_probe = if need_probe {
            OVERRIDE_PROVIDER.with(|slot| {
                if let Some(p) = slot.borrow().as_ref() {
                    p.load_from_data("");
                }
            });
            let probed = probe_system_accent_rgb();
            SYSTEM_ACCENT_HEX.with(|slot| {
                *slot.borrow_mut() = Some(probed);
            });
            true
        } else {
            false
        };
        if changed || cleared_for_probe {
            let sys_rgb = SYSTEM_ACCENT_HEX
                .with(|slot| *slot.borrow())
                .unwrap_or((0x35, 0x84, 0xe4));
            let css = build_override_css(scheme, palette, accent, dark, sys_rgb);
            OVERRIDE_PROVIDER.with(|slot| {
                if let Some(p) = slot.borrow().as_ref() {
                    p.load_from_data(&css);
                }
            });
        }
    } else if changed {
        ADWAITA_PROVIDER.with(|slot| {
            if let Some(p) = slot.borrow().as_ref() {
                p.load_from_data("");
            }
        });
        OVERRIDE_PROVIDER.with(|slot| {
            if let Some(p) = slot.borrow().as_ref() {
                p.load_from_data("");
            }
        });
    }

    let sync_window_classes = |win: &gtk::Window| {
        for (class, active) in [
            ("ddb-modern", modern),
            ("ddb-adw-dark", modern && dark),
            ("ddb-adw-light", modern && !dark),
            ("ddb-palette-deadbeef", modern && palette == UiThemePalette::DeaDBeeF),
            ("ddb-palette-matrix", modern && palette == UiThemePalette::LedMatrix),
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
                win.queue_draw();
                queue_draw_drawing_areas(win.upcast_ref());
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

const ADWAITA_MODERN_CSS: &str = "
/* --- Semantic Libadwaita 1.6+ Styles (no global native-widget overrides) --- */
window.ddb-modern,
window.ddb-modern dialog,
window.ddb-modern popover {
    font-family: \"Adwaita Sans\", \"Cantarell\", \"Inter\", system-ui, sans-serif;
}
.ddb-accent-fg {
    color: var(--accent-color);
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
    opacity: 0.60;
    margin: 4px 10px 3px 10px;
}

/* --- HeaderBar View Switcher (shown when sidebar is collapsed) --- */
headerbar.ddb-adw-headerbar.ddb-flat-headerbar,
headerbar.ddb-adw-headerbar.ddb-flat-headerbar:backdrop {
    background-color: transparent;
    border-bottom: none;
}
.ddb-view-switcher {
    background-color: transparent;
    padding: 0;
    border: none;
    box-shadow: none;
}
headerbar.ddb-adw-headerbar .ddb-view-switcher > button {
    border-radius: 7px;
    padding: 3px 8px;
    min-height: 28px;
    font-weight: 600;
    font-size: 12.5px;
    border: 1px solid transparent;
    background-image: none;
    background-color: transparent;
    box-shadow: none;
    transition: background-color 140ms ease, color 140ms ease, border-color 140ms ease;
}
headerbar.ddb-adw-headerbar .ddb-view-switcher > button:hover {
    background-color: color-mix(in srgb, currentColor 8%, transparent);
}
headerbar.ddb-adw-headerbar .ddb-view-switcher > button:checked {
    background-color: color-mix(in srgb, currentColor 14%, transparent);
    border-color: color-mix(in srgb, currentColor 10%, transparent);
    color: var(--window-fg-color);
}
headerbar.ddb-adw-headerbar .ddb-view-switcher > button:checked label,
headerbar.ddb-adw-headerbar .ddb-view-switcher > button:checked image {
    color: var(--accent-color);
}

/* --- Navigation & Preferences Sidebars --- */
.ddb-sidebar,
.ddb-prefs-sidebar {
    background-color: var(--sidebar-bg-color);
    color: var(--sidebar-fg-color);
    border-right: 1px solid color-mix(in srgb, currentColor 10%, transparent);
}
.ddb-sidebar {
    padding: 8px 8px 6px 8px;
}
.ddb-prefs-sidebar {
    min-width: 212px;
    padding: 8px 6px;
}
.ddb-prefs-sidebar list.navigation-sidebar {
    background-color: transparent;
}
button.flat.ddb-nav-item,
button.flat.ddb-playlist-item {
    border-radius: 8px;
    padding: 5px 10px;
    margin: 0;
    min-height: 32px;
    font-size: 13px;
    font-weight: 500;
    background-image: none;
    background-color: transparent;
    border: none;
    box-shadow: none;
    transition: background-color 140ms ease, color 140ms ease;
}
button.flat.ddb-nav-item:hover,
button.flat.ddb-playlist-item:hover {
    background-color: color-mix(in srgb, currentColor 7%, transparent);
}
button.flat.ddb-nav-item:active,
button.flat.ddb-playlist-item:active {
    background-color: color-mix(in srgb, currentColor 12%, transparent);
}
button.flat.ddb-nav-item.active,
button.flat.ddb-playlist-item.active,
button.flat.ddb-nav-item.active:hover,
button.flat.ddb-playlist-item.active:hover {
    background-color: color-mix(in srgb, var(--accent-bg-color) 18%, transparent);
}
button.flat.ddb-nav-item.active > box label,
button.flat.ddb-nav-item.active > box image,
button.flat.ddb-playlist-item.active > box label,
button.flat.ddb-playlist-item.active > box image {
    color: var(--accent-color);
    font-weight: 600;
}
.ddb-playing-icon {
    color: var(--accent-color);
}
.ddb-sidebar-pane > separator {
    min-height: 1px;
    margin: 4px 2px;
    border-radius: 0;
    background-color: color-mix(in srgb, currentColor 9%, transparent);
    transition: background-color 140ms ease;
}
.ddb-sidebar-pane > separator:hover {
    background-color: color-mix(in srgb, var(--accent-bg-color) 55%, transparent);
}
.ddb-count-pill {
    border-radius: 9999px;
    font-size: 10.5px;
    font-weight: 600;
    padding: 1px 6px;
    background-color: color-mix(in srgb, currentColor 12%, transparent);
}
.ddb-sidebar-footer {
    padding-top: 6px;
    margin-top: 4px;
    border-top: 1px solid color-mix(in srgb, currentColor 10%, transparent);
}
.ddb-sidebar-footer .ddb-pill-btn {
    padding: 4px 12px;
    min-height: 30px;
    background-color: color-mix(in srgb, currentColor 5%, var(--sidebar-bg-color));
    border: 1px solid color-mix(in srgb, currentColor 14%, transparent);
}
.ddb-sidebar-footer .ddb-pill-btn:hover:not(:disabled) {
    background-color: color-mix(in srgb, currentColor 10%, var(--sidebar-bg-color));
    border-color: color-mix(in srgb, currentColor 18%, transparent);
}
.ddb-sidebar-footer .ddb-pill-btn:active:not(:disabled) {
    background-color: color-mix(in srgb, currentColor 15%, var(--sidebar-bg-color));
}
.ddb-status-dot {
    min-width: 7px;
    min-height: 7px;
    border-radius: 9999px;
    background-color: color-mix(in srgb, currentColor 32%, transparent);
}
.ddb-status-dot.live {
    background-color: #33d17a;
}

/* --- DeaDBeeF Studio Palette Framed Chrome --- */
window.ddb-palette-deadbeef headerbar.ddb-adw-headerbar.ddb-flat-headerbar {
    background-color: var(--headerbar-bg-color);
    border-bottom: 1px solid rgba(0, 0, 0, 0.42);
    box-shadow: none;
}
window.ddb-palette-deadbeef.ddb-adw-light headerbar.ddb-adw-headerbar.ddb-flat-headerbar {
    border-bottom: 1px solid rgba(0, 0, 0, 0.12);
}
window.ddb-palette-deadbeef headerbar.ddb-adw-headerbar.ddb-flat-headerbar:backdrop {
    background-color: var(--headerbar-backdrop-color);
}
window.ddb-palette-deadbeef .ddb-sidebar,
window.ddb-palette-deadbeef .ddb-center-canvas,
window.ddb-palette-deadbeef .ddb-inspector {
    border-top: 1px solid color-mix(in srgb, currentColor 9%, transparent);
}
window.ddb-palette-deadbeef.ddb-adw-light .ddb-sidebar,
window.ddb-palette-deadbeef.ddb-adw-light .ddb-center-canvas,
window.ddb-palette-deadbeef.ddb-adw-light .ddb-inspector {
    border-top: none;
}
window.ddb-palette-deadbeef .ddb-sidebar {
    border-right: 1px solid color-mix(in srgb, currentColor 11%, transparent);
}
window.ddb-palette-deadbeef .ddb-inspector {
    background-color: var(--secondary-sidebar-bg-color);
    border-left: 1px solid color-mix(in srgb, currentColor 11%, transparent);
}
window.ddb-palette-deadbeef .ddb-player-bar {
    background-color: var(--secondary-sidebar-bg-color);
    border-top: 1px solid color-mix(in srgb, currentColor 11%, transparent);
    box-shadow: 0 -1px 0 rgba(0, 0, 0, 0.24);
}
window.ddb-palette-deadbeef.ddb-adw-light .ddb-player-bar {
    box-shadow: none;
}
window.ddb-palette-deadbeef .ddb-playlist-banner .ddb-pill-btn {
    border: 1px solid color-mix(in srgb, currentColor 9%, transparent);
}

/* --- LED Matrix / VFD Tactile Hardware Palette --- */
window.ddb-palette-matrix headerbar.ddb-adw-headerbar.ddb-flat-headerbar {
    background-image: linear-gradient(to bottom, #364559, #242f40 58%, #1c2636);
    background-color: #242f40;
    border-bottom: 1px solid #0b1018;
    box-shadow: inset 0 1px 0 rgba(172, 198, 222, 0.28), inset 0 -1px 0 rgba(118, 135, 153, 0.14);
}
window.ddb-palette-matrix headerbar.ddb-adw-headerbar.ddb-flat-headerbar:backdrop {
    background-image: linear-gradient(to bottom, #2b3749, #1f2938 60%, #19212f);
}
window.ddb-palette-matrix.ddb-adw-light headerbar.ddb-adw-headerbar.ddb-flat-headerbar {
    background-image: linear-gradient(to bottom, #e8edf5, #d4dce7 58%, #c7d1df);
    background-color: #d4dce7;
    border-bottom: 1px solid rgba(20, 30, 46, 0.24);
    box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.85), inset 0 -1px 0 rgba(20, 30, 46, 0.08);
}
window.ddb-palette-matrix.ddb-adw-light headerbar.ddb-adw-headerbar.ddb-flat-headerbar:backdrop {
    background-image: linear-gradient(to bottom, #e4e9f2, #d4dce7);
}

window.ddb-palette-matrix .ddb-sidebar,
window.ddb-palette-matrix .ddb-prefs-sidebar {
    background-image: linear-gradient(to bottom, #253042, #1e2838 55%, #192231);
    background-color: #20293a;
    border-right: 1px solid #0b1018;
    box-shadow: inset 0 1px 0 rgba(160, 188, 214, 0.14), inset -1px 0 0 rgba(118, 135, 153, 0.12);
}
window.ddb-palette-matrix.ddb-adw-light .ddb-sidebar,
window.ddb-palette-matrix.ddb-adw-light .ddb-prefs-sidebar {
    background-image: linear-gradient(to bottom, #dbe3ee, #cdd6e3 55%, #c5d0df);
    background-color: #cfd8e4;
    border-right: 1px solid rgba(20, 30, 46, 0.20);
    box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.72), inset -1px 0 0 rgba(255, 255, 255, 0.35);
}

window.ddb-palette-matrix .ddb-inspector {
    background-image: linear-gradient(to bottom, #232d3f, #1b2434 55%, #161f2e);
    background-color: #1c2535;
    border-left: 1px solid #0b1018;
    box-shadow: inset 0 1px 0 rgba(160, 188, 214, 0.14), inset 1px 0 0 rgba(118, 135, 153, 0.12);
}
window.ddb-palette-matrix.ddb-adw-light .ddb-inspector {
    background-image: linear-gradient(to bottom, #dfe6f0, #d1dae6 55%, #c9d3e1);
    background-color: #d6dee9;
    border-left: 1px solid rgba(20, 30, 46, 0.20);
    box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.72), inset 1px 0 0 rgba(255, 255, 255, 0.45);
}

window.ddb-palette-matrix .ddb-player-bar {
    background-image: linear-gradient(to bottom, #2c384b, #1d2636 45%, #161f2d);
    background-color: #1d2636;
    border-top: 1px solid #0b1018;
    box-shadow: inset 0 1px 0 rgba(172, 198, 222, 0.24), 0 -2px 8px rgba(4, 8, 14, 0.45);
}
window.ddb-palette-matrix.ddb-adw-light .ddb-player-bar {
    background-image: linear-gradient(to bottom, #e8edf5, #d5dde8 45%, #c8d2e0);
    background-color: #d4dce7;
    border-top: 1px solid rgba(20, 30, 46, 0.24);
    box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.85), 0 -2px 8px rgba(20, 30, 46, 0.10);
}

/* Recessed Dot-Matrix VFD Display Bay */
window.ddb-palette-matrix .ddb-center-canvas {
    background-color: #0e141f;
    background-image:
        repeating-linear-gradient(to right, rgba(6, 10, 16, 0.36) 0px, rgba(6, 10, 16, 0.36) 1px, transparent 1px, transparent 7px),
        repeating-linear-gradient(to bottom, rgba(6, 10, 16, 0.36) 0px, rgba(6, 10, 16, 0.36) 1px, transparent 1px, transparent 7px),
        radial-gradient(ellipse at 50% 0%, #192436, #0f1623 68%, #0b1019);
    box-shadow: inset 0 2px 8px rgba(4, 8, 14, 0.65);
}
window.ddb-palette-matrix.ddb-adw-light .ddb-center-canvas {
    background-color: #eef2f7;
    background-image:
        repeating-linear-gradient(to right, rgba(22, 34, 52, 0.045) 0px, rgba(22, 34, 52, 0.045) 1px, transparent 1px, transparent 8px),
        repeating-linear-gradient(to bottom, rgba(22, 34, 52, 0.045) 0px, rgba(22, 34, 52, 0.045) 1px, transparent 1px, transparent 8px);
    box-shadow: inset 0 2px 6px rgba(20, 30, 46, 0.08);
}

window.ddb-palette-matrix .ddb-playlist-banner {
    background-color: #121b29;
    background-image:
        repeating-linear-gradient(to right, rgba(5, 9, 15, 0.58) 0px, rgba(5, 9, 15, 0.58) 2px, transparent 2px, transparent 7px),
        repeating-linear-gradient(to bottom, rgba(5, 9, 15, 0.58) 0px, rgba(5, 9, 15, 0.58) 2px, transparent 2px, transparent 7px),
        linear-gradient(to bottom, #162133, #0f1724);
    border-bottom: 1px solid #090d14;
    box-shadow: inset 0 2px 6px rgba(2, 5, 10, 0.62), inset 0 -1px 0 rgba(118, 135, 153, 0.24);
}
window.ddb-palette-matrix.ddb-adw-light .ddb-playlist-banner {
    background-color: #e4eaf2;
    background-image: linear-gradient(to bottom, #e9eef5, #dbe2ec);
    border-bottom: 1px solid rgba(20, 30, 46, 0.16);
    box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.78), inset 0 -1px 0 rgba(20, 30, 46, 0.08);
}

window.ddb-palette-matrix .ddb-playlist-header {
    background-image: linear-gradient(to bottom, #1a2434, #141c29);
    border-bottom: 1px solid #0b1018;
    box-shadow: inset 0 1px 0 rgba(118, 135, 153, 0.14);
}
window.ddb-palette-matrix.ddb-adw-light .ddb-playlist-header {
    background-image: linear-gradient(to bottom, #e5ebf3, #d8e0eb);
    border-bottom: 1px solid rgba(20, 30, 46, 0.14);
    box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.75);
}

/* Recessed Instrument Cards */
window.ddb-palette-matrix .ddb-inspector-card {
    background-color: #111927;
    background-image:
        repeating-linear-gradient(to right, rgba(5, 9, 15, 0.50) 0px, rgba(5, 9, 15, 0.50) 2px, transparent 2px, transparent 7px),
        repeating-linear-gradient(to bottom, rgba(5, 9, 15, 0.50) 0px, rgba(5, 9, 15, 0.50) 2px, transparent 2px, transparent 7px),
        linear-gradient(to bottom, #141e2e, #0e1522);
    border: 1px solid #0b1018;
    box-shadow: inset 0 2px 5px rgba(2, 5, 10, 0.65), inset 0 -1px 0 rgba(118, 135, 153, 0.22), 0 1px 0 rgba(160, 188, 214, 0.08);
}
window.ddb-palette-matrix .ddb-pref-card {
    background-color: #141d2b;
    background-image: linear-gradient(to bottom, #1a2434, #131c29);
    border: 1px solid #0b1018;
    box-shadow: inset 0 1px 0 rgba(140, 168, 194, 0.14), inset 0 -1px 0 rgba(118, 135, 153, 0.10), 0 2px 6px rgba(2, 6, 12, 0.35);
}
window.ddb-palette-matrix.ddb-adw-light .ddb-inspector-card,
window.ddb-palette-matrix.ddb-adw-light .ddb-pref-card {
    background-image: linear-gradient(to bottom, #f9fbfd, #edf2f7);
    border: 1px solid rgba(20, 30, 46, 0.16);
    box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.90), 0 1px 3px rgba(20, 30, 46, 0.08);
}
window.ddb-palette-matrix .ddb-theme-card {
    background-image: linear-gradient(to bottom, #273244, #1d2636);
    border: 2px solid #0c121c;
    box-shadow: inset 0 1px 0 rgba(160, 188, 214, 0.16);
}
window.ddb-palette-matrix.ddb-adw-light .ddb-theme-card {
    background-image: linear-gradient(to bottom, #f8fafd, #e4eaf2);
    border: 2px solid rgba(20, 30, 46, 0.14);
    box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.85);
}
window.ddb-palette-matrix .ddb-theme-card.active {
    border-color: var(--accent-bg-color);
    box-shadow: 0 0 10px color-mix(in srgb, var(--accent-bg-color) 42%, transparent), inset 0 1px 0 rgba(255, 255, 255, 0.24);
}
window.ddb-palette-matrix .ddb-pref-card .linked > button:checked {
    background-image: linear-gradient(to bottom, color-mix(in srgb, var(--accent-bg-color) 22%, #2b384c), color-mix(in srgb, var(--accent-bg-color) 12%, #1a2433));
    border-color: color-mix(in srgb, var(--accent-bg-color) 58%, #0c121b);
    color: var(--ddb-matrix-led);
    box-shadow: inset 0 1px 0 rgba(172, 198, 222, 0.22), 0 0 6px color-mix(in srgb, var(--accent-bg-color) 24%, transparent);
}
window.ddb-palette-matrix.ddb-adw-light .ddb-pref-card .linked > button:checked {
    background-image: linear-gradient(to bottom, color-mix(in srgb, var(--accent-bg-color) 20%, #f5f9f7), color-mix(in srgb, var(--accent-bg-color) 12%, #dfe8e4));
    border-color: color-mix(in srgb, var(--accent-bg-color) 55%, rgba(20, 30, 46, 0.22));
    color: var(--accent-color);
}

/* Tactile Machined Hardware Push-Buttons */
window.ddb-palette-matrix .ddb-pill-btn,
window.ddb-palette-matrix .ddb-library-toolbar button,
window.ddb-palette-matrix .ddb-inspector-card button,
window.ddb-palette-matrix headerbar.ddb-adw-headerbar .ddb-view-switcher > button:checked {
    background-image: linear-gradient(to bottom, #37465b, #232e3f);
    background-color: #2b3749;
    border: 1px solid #0c121b;
    box-shadow: inset 0 1px 0 rgba(172, 198, 222, 0.22), 0 1px 2px rgba(0, 0, 0, 0.45);
    color: #e6f2ee;
}
window.ddb-palette-matrix .ddb-pill-btn:hover:not(:disabled),
window.ddb-palette-matrix .ddb-library-toolbar button:hover:not(:disabled),
window.ddb-palette-matrix .ddb-inspector-card button:hover:not(:disabled) {
    background-image: linear-gradient(to bottom, #415269, #2b374b);
    border-color: color-mix(in srgb, var(--accent-bg-color) 42%, #0c121b);
}
window.ddb-palette-matrix .ddb-pill-btn:active:not(:disabled),
window.ddb-palette-matrix .ddb-library-toolbar button:active:not(:disabled),
window.ddb-palette-matrix .ddb-inspector-card button:active:not(:disabled) {
    background-image: linear-gradient(to bottom, #1e2836, #273345);
    box-shadow: inset 0 2px 4px rgba(0, 0, 0, 0.58);
}
window.ddb-palette-matrix.ddb-adw-light .ddb-pill-btn,
window.ddb-palette-matrix.ddb-adw-light .ddb-library-toolbar button,
window.ddb-palette-matrix.ddb-adw-light .ddb-inspector-card button,
window.ddb-palette-matrix.ddb-adw-light headerbar.ddb-adw-headerbar .ddb-view-switcher > button:checked {
    background-image: linear-gradient(to bottom, #f5f8fc, #d8e1ec);
    background-color: #e2e8f0;
    border: 1px solid rgba(20, 30, 46, 0.22);
    box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.90), 0 1px 2px rgba(20, 30, 46, 0.14);
    color: #16202e;
}
window.ddb-palette-matrix.ddb-adw-light .ddb-pill-btn:hover:not(:disabled),
window.ddb-palette-matrix.ddb-adw-light .ddb-library-toolbar button:hover:not(:disabled),
window.ddb-palette-matrix.ddb-adw-light .ddb-inspector-card button:hover:not(:disabled) {
    background-image: linear-gradient(to bottom, #ffffff, #dfe7f1);
    border-color: color-mix(in srgb, var(--accent-bg-color) 55%, rgba(20, 30, 46, 0.22));
}
window.ddb-palette-matrix.ddb-adw-light .ddb-pill-btn:active:not(:disabled),
window.ddb-palette-matrix.ddb-adw-light .ddb-library-toolbar button:active:not(:disabled),
window.ddb-palette-matrix.ddb-adw-light .ddb-inspector-card button:active:not(:disabled) {
    background-image: linear-gradient(to bottom, #cdd6e2, #dbe3ed);
    box-shadow: inset 0 2px 3px rgba(20, 30, 46, 0.20);
}

/* Illuminated Phosphor LED Keycaps (Play / Primary) */
window.ddb-palette-matrix .ddb-pill-primary,
window.ddb-palette-matrix .ddb-play-btn {
    background-image: linear-gradient(to bottom, color-mix(in srgb, var(--accent-bg-color) 88%, white), var(--accent-bg-color) 62%, color-mix(in srgb, var(--accent-bg-color) 84%, black));
    background-color: var(--accent-bg-color);
    color: var(--accent-fg-color);
    border: 1px solid color-mix(in srgb, var(--accent-bg-color) 42%, #06120c);
    box-shadow:
        inset 0 1px 0 rgba(255, 255, 255, 0.42),
        0 0 14px color-mix(in srgb, var(--accent-bg-color) 50%, transparent),
        0 2px 6px rgba(0, 0, 0, 0.55);
}
window.ddb-palette-matrix .ddb-pill-primary:hover:not(:disabled),
window.ddb-palette-matrix .ddb-play-btn:hover {
    box-shadow:
        inset 0 1px 0 rgba(255, 255, 255, 0.55),
        0 0 18px color-mix(in srgb, var(--accent-bg-color) 68%, transparent),
        0 2px 8px rgba(0, 0, 0, 0.58);
}
window.ddb-palette-matrix .ddb-pill-primary:active:not(:disabled),
window.ddb-palette-matrix .ddb-play-btn:active {
    background-image: linear-gradient(to bottom, color-mix(in srgb, var(--accent-bg-color) 82%, black), var(--accent-bg-color));
    box-shadow: inset 0 2px 4px rgba(0, 0, 0, 0.36), 0 0 10px color-mix(in srgb, var(--accent-bg-color) 44%, transparent);
}

window.ddb-palette-matrix .ddb-player-bar .ddb-icon-btn,
window.ddb-palette-matrix .ddb-player-bar menubutton.ddb-icon-btn > button {
    border: 1px solid transparent;
    box-shadow: none;
}
window.ddb-palette-matrix .ddb-player-bar .ddb-icon-btn:hover:not(:disabled),
window.ddb-palette-matrix .ddb-player-bar menubutton.ddb-icon-btn > button:hover:not(:disabled) {
    background-image: linear-gradient(to bottom, #344358, #232e3f);
    border-color: rgba(118, 135, 153, 0.28);
    box-shadow: inset 0 1px 0 rgba(172, 198, 222, 0.18);
}
window.ddb-palette-matrix.ddb-adw-light .ddb-player-bar .ddb-icon-btn:hover:not(:disabled),
window.ddb-palette-matrix.ddb-adw-light .ddb-player-bar menubutton.ddb-icon-btn > button:hover:not(:disabled) {
    background-image: linear-gradient(to bottom, #f4f7fb, #d6dfe9);
    border-color: rgba(20, 30, 46, 0.18);
    box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.85);
}
window.ddb-palette-matrix .ddb-icon-btn.active-mode,
window.ddb-palette-matrix menubutton.ddb-icon-btn.active-mode > button {
    background-color: #0e1622;
    background-image: none;
    border: 1px solid color-mix(in srgb, var(--ddb-matrix-led) 52%, #0c121b);
    box-shadow: inset 0 1px 4px rgba(0, 0, 0, 0.65), 0 0 8px color-mix(in srgb, var(--ddb-matrix-led) 30%, transparent);
}
window.ddb-palette-matrix .ddb-icon-btn.active-mode image,
window.ddb-palette-matrix .ddb-icon-btn.active-mode label,
window.ddb-palette-matrix menubutton.ddb-icon-btn.active-mode > button image {
    color: var(--ddb-matrix-led);
}

/* Crisp Technical VFD Monospace Typography */
window.ddb-palette-matrix .ddb-section-title,
window.ddb-palette-matrix .ddb-player-bar .numeric,
window.ddb-palette-matrix .ddb-time-btn label,
window.ddb-palette-matrix button.ddb-quality-pill,
window.ddb-palette-matrix .ddb-sidebar-footer .ddb-pill-btn label,
window.ddb-palette-matrix .ddb-inspector-row label.numeric,
window.ddb-palette-matrix .ddb-status-pill,
window.ddb-palette-matrix .ddb-count-pill,
window.ddb-palette-matrix .ddb-eq-band-val,
window.ddb-palette-matrix .ddb-eq-freq,
window.ddb-palette-matrix .ddb-eq-axis {
    font-family: \"Adwaita Mono\", \"JetBrains Mono\", \"DejaVu Sans Mono\", monospace;
}

/* Inlaid Dark VFD Glass Quality Readout (stays dark glass in both Dark & Light!) */
window.ddb-palette-matrix button.ddb-quality-pill {
    border-radius: 6px;
    padding: 3px 10px;
    background-color: #0b111b;
    background-image: linear-gradient(to bottom, #0f1725, #090e17);
    border: 1px solid color-mix(in srgb, var(--ddb-matrix-led) 38%, #070b12);
    color: var(--ddb-matrix-led);
    box-shadow:
        inset 0 2px 4px rgba(0, 0, 0, 0.72),
        inset 0 -1px 0 rgba(118, 135, 153, 0.24),
        0 0 8px color-mix(in srgb, var(--ddb-matrix-led) 18%, transparent);
}
window.ddb-palette-matrix button.ddb-quality-pill label {
    color: var(--ddb-matrix-led);
    font-weight: 700;
    letter-spacing: 0.03em;
    text-shadow: 0 0 6px color-mix(in srgb, var(--ddb-matrix-led) 55%, transparent);
}
window.ddb-palette-matrix button.ddb-quality-pill:hover:not(:disabled) {
    background-image: linear-gradient(to bottom, #142032, #0d1420);
    border-color: color-mix(in srgb, var(--ddb-matrix-led) 68%, #070b12);
}

/* Recessed Signal Path VFD Bay & Square LED Diode */
window.ddb-palette-matrix .ddb-sidebar-footer .ddb-pill-btn {
    border-radius: 7px;
    background-color: #0b111b;
    background-image: linear-gradient(to bottom, #101826, #0a1019);
    border: 1px solid #080c13;
    box-shadow: inset 0 2px 4px rgba(0, 0, 0, 0.70), inset 0 -1px 0 rgba(118, 135, 153, 0.26);
    color: #d4ebe3;
}
window.ddb-palette-matrix .ddb-sidebar-footer .ddb-pill-btn label,
window.ddb-palette-matrix .ddb-sidebar-footer .ddb-pill-btn image {
    color: #cfe8df;
    font-size: 11.5px;
    font-weight: 700;
}
window.ddb-palette-matrix .ddb-sidebar-footer .ddb-pill-btn:hover:not(:disabled) {
    background-image: linear-gradient(to bottom, #152032, #0e1622);
    border-color: color-mix(in srgb, var(--ddb-matrix-led) 42%, #080c13);
}
window.ddb-palette-matrix .ddb-status-dot {
    min-width: 7px;
    min-height: 7px;
    border-radius: 2px;
    background-color: #253347;
    box-shadow: inset 0 1px 1px rgba(0, 0, 0, 0.65);
}
window.ddb-palette-matrix .ddb-status-dot.live {
    background-color: var(--ddb-matrix-led);
    box-shadow: 0 0 8px var(--ddb-matrix-led), 0 0 3px var(--ddb-matrix-led);
}

/* Inspector VFD Readout Values & Status Pill */
window.ddb-palette-matrix .ddb-inspector-row label.numeric {
    color: var(--ddb-matrix-led);
    font-weight: 600;
    text-shadow: 0 0 5px color-mix(in srgb, var(--ddb-matrix-led) 35%, transparent);
}
window.ddb-palette-matrix.ddb-adw-light .ddb-inspector-row label.numeric {
    color: var(--accent-color);
    text-shadow: none;
}
window.ddb-palette-matrix .ddb-status-pill {
    border-radius: 5px;
    background-color: #0b111b;
    border: 1px solid #090e16;
    color: #9cb2c9;
    box-shadow: inset 0 1px 3px rgba(0, 0, 0, 0.60);
}
window.ddb-palette-matrix .ddb-status-pill.playing {
    background-color: #0b111b;
    border-color: color-mix(in srgb, var(--ddb-matrix-led) 52%, #090e16);
    color: var(--ddb-matrix-led);
    text-shadow: 0 0 6px color-mix(in srgb, var(--ddb-matrix-led) 52%, transparent);
    box-shadow: inset 0 1px 3px rgba(0, 0, 0, 0.65), 0 0 8px color-mix(in srgb, var(--ddb-matrix-led) 22%, transparent);
}
window.ddb-palette-matrix .ddb-status-pill.paused {
    background-color: #0b111b;
    border-color: rgba(255, 209, 102, 0.45);
    color: #ffd166;
    text-shadow: 0 0 5px rgba(255, 209, 102, 0.40);
}

/* Sidebar Active Slot with Left Phosphor LED Bar */
window.ddb-palette-matrix button.flat.ddb-nav-item.active,
window.ddb-palette-matrix button.flat.ddb-playlist-item.active,
window.ddb-palette-matrix button.flat.ddb-nav-item.active:hover,
window.ddb-palette-matrix button.flat.ddb-playlist-item.active:hover {
    border-radius: 7px;
    background-color: #0f1724;
    background-image: linear-gradient(to right, color-mix(in srgb, var(--ddb-matrix-led) 18%, #0f1724), #0e1622 65%);
    box-shadow: inset 3px 0 0 var(--ddb-matrix-led), inset 0 1px 3px rgba(0, 0, 0, 0.55), inset 0 -1px 0 rgba(118, 135, 153, 0.16);
}
window.ddb-palette-matrix button.flat.ddb-nav-item.active > box label,
window.ddb-palette-matrix button.flat.ddb-nav-item.active > box image,
window.ddb-palette-matrix button.flat.ddb-playlist-item.active > box label,
window.ddb-palette-matrix button.flat.ddb-playlist-item.active > box image {
    color: var(--ddb-matrix-led);
    text-shadow: 0 0 6px color-mix(in srgb, var(--ddb-matrix-led) 40%, transparent);
}
window.ddb-palette-matrix.ddb-adw-light button.flat.ddb-nav-item.active,
window.ddb-palette-matrix.ddb-adw-light button.flat.ddb-playlist-item.active {
    background-image: linear-gradient(to right, color-mix(in srgb, var(--accent-bg-color) 18%, #e8eef5), #dde5ef 65%);
    box-shadow: inset 3px 0 0 var(--accent-bg-color), inset 0 1px 2px rgba(20, 30, 46, 0.10);
}
window.ddb-palette-matrix.ddb-adw-light button.flat.ddb-nav-item.active > box label,
window.ddb-palette-matrix.ddb-adw-light button.flat.ddb-nav-item.active > box image,
window.ddb-palette-matrix.ddb-adw-light button.flat.ddb-playlist-item.active > box label,
window.ddb-palette-matrix.ddb-adw-light button.flat.ddb-playlist-item.active > box image {
    color: var(--accent-color);
    text-shadow: none;
}

/* Playlist Rows & Active LED Track Strip */
window.ddb-palette-matrix .ddb-track-cells.ddb-current-track {
    background-image: linear-gradient(to right, color-mix(in srgb, var(--accent-bg-color) 20%, transparent), color-mix(in srgb, var(--accent-bg-color) 8%, transparent) 60%, transparent);
    box-shadow: inset 3px 0 0 var(--accent-bg-color);
}
window.ddb-palette-matrix.ddb-adw-dark .ddb-track-cells.ddb-current-track label,
window.ddb-palette-matrix.ddb-adw-dark .ddb-track-cells.ddb-current-track image {
    color: var(--ddb-matrix-led);
    text-shadow: 0 0 6px color-mix(in srgb, var(--ddb-matrix-led) 42%, transparent);
}
window.ddb-palette-matrix .ddb-playlist row:selected {
    background-color: color-mix(in srgb, var(--accent-bg-color) 18%, #0c1420);
    box-shadow: inset 3px 0 0 var(--accent-bg-color), inset 0 0 0 1px color-mix(in srgb, var(--accent-bg-color) 48%, transparent);
}
window.ddb-palette-matrix.ddb-adw-light .ddb-playlist row:selected {
    background-color: color-mix(in srgb, var(--accent-bg-color) 18%, #eef4f2);
    box-shadow: inset 3px 0 0 var(--accent-bg-color), inset 0 0 0 1px color-mix(in srgb, var(--accent-bg-color) 42%, transparent);
}

/* Artwork Bezel Frames */
window.ddb-palette-matrix .ddb-art-frame,
window.ddb-palette-matrix .ddb-banner-art,
window.ddb-palette-matrix .ddb-inspector-art-frame {
    background-color: #101824;
    border: 1.5px solid #3c4d61;
    box-shadow: inset 0 1px 0 rgba(172, 198, 222, 0.25), 0 3px 10px rgba(0, 0, 0, 0.55);
}
window.ddb-palette-matrix.ddb-adw-light .ddb-art-frame,
window.ddb-palette-matrix.ddb-adw-light .ddb-banner-art,
window.ddb-palette-matrix.ddb-adw-light .ddb-inspector-art-frame {
    border-color: rgba(20, 30, 46, 0.24);
    box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.80), 0 3px 10px rgba(20, 30, 46, 0.16);
}

/* Recessed Seekbar Glass Groove & Glowing Phosphor Track */
window.ddb-palette-matrix .ddb-seek-scale trough {
    min-height: 6px;
    border-radius: 3px;
    background-color: #0b111b;
    border: 1px solid rgba(0, 0, 0, 0.65);
    box-shadow: inset 0 1px 3px rgba(0, 0, 0, 0.80), inset 0 -1px 0 rgba(118, 135, 153, 0.22);
}
window.ddb-palette-matrix .ddb-seek-scale highlight {
    border-radius: 2px;
    background-image: linear-gradient(to bottom, color-mix(in srgb, var(--ddb-matrix-led) 88%, white), var(--ddb-matrix-led));
    box-shadow: 0 0 8px color-mix(in srgb, var(--ddb-matrix-led) 68%, transparent);
}
window.ddb-palette-matrix .ddb-seek-scale slider {
    min-width: 13px;
    min-height: 13px;
    margin: -4.5px;
    border-radius: 3px;
    background-image: linear-gradient(to bottom, #dbe6f0, #8a9cb0);
    border: 1px solid color-mix(in srgb, var(--accent-bg-color) 70%, #0b111b);
    box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.85), 0 0 7px color-mix(in srgb, var(--ddb-matrix-led) 52%, transparent), 0 1px 3px rgba(0, 0, 0, 0.65);
}
window.ddb-palette-matrix .ddb-player-bar .numeric {
    color: var(--ddb-matrix-led);
    font-weight: 600;
    text-shadow: 0 0 5px color-mix(in srgb, var(--ddb-matrix-led) 42%, transparent);
}
window.ddb-palette-matrix.ddb-adw-light .ddb-player-bar .numeric {
    color: var(--accent-color);
    font-weight: 600;
    text-shadow: none;
}

/* Equalizer Dark Recessed VFD Oscilloscope Frame & Hardware Faders */
window.ddb-palette-matrix .ddb-eq-curve {
    background-color: #0b111b;
    border: 2px solid #2b3749;
    border-radius: 10px;
    box-shadow:
        inset 0 2px 8px rgba(0, 0, 0, 0.82),
        inset 0 -1px 0 rgba(118, 135, 153, 0.28),
        0 1px 0 rgba(160, 188, 214, 0.14);
}
window.ddb-palette-matrix.ddb-adw-light .ddb-eq-curve {
    border-color: #7c8b9e;
}
window.ddb-palette-matrix .ddb-eq-curve .ddb-eq-axis {
    color: rgba(196, 236, 220, 0.78);
    opacity: 1.0;
    font-size: 8px;
    letter-spacing: -0.04em;
}
window.ddb-palette-matrix .ddb-eq-scale trough {
    min-width: 6px;
    border-radius: 3px;
    background-color: #0a1019;
    border: 1px solid rgba(0, 0, 0, 0.65);
    box-shadow: inset 0 1px 3px rgba(0, 0, 0, 0.78);
}
window.ddb-palette-matrix .ddb-eq-scale slider {
    min-width: 16px;
    min-height: 11px;
    margin: -5px;
    border-radius: 4px;
    background-image: linear-gradient(to bottom, #7a8ca0, #3d4d61 55%, #273344);
    border: 1px solid #0c121b;
    box-shadow: inset 0 1px 0 rgba(210, 228, 244, 0.50), 0 2px 4px rgba(0, 0, 0, 0.60);
}
window.ddb-palette-matrix.ddb-adw-light .ddb-eq-scale slider {
    background-image: linear-gradient(to bottom, #f7fafd, #c6d1df 58%, #aab8ca);
    border-color: rgba(20, 30, 46, 0.36);
    box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.90), 0 2px 4px rgba(20, 30, 46, 0.24);
}
window.ddb-palette-matrix .ddb-eq-band-val.boost {
    color: var(--ddb-matrix-led);
    text-shadow: 0 0 4px color-mix(in srgb, var(--ddb-matrix-led) 40%, transparent);
}
window.ddb-palette-matrix.ddb-adw-light .ddb-eq-band-val.boost {
    color: var(--accent-color);
    text-shadow: none;
}

/* Beveled Metallic Library Album Cards */
window.ddb-palette-matrix .ddb-cover {
    background-image: linear-gradient(to bottom, #242f40, #192231);
    background-color: #1c2636;
    border: 1px solid #0c121b;
    box-shadow: inset 0 1px 0 rgba(160, 188, 214, 0.16), 0 2px 6px rgba(0, 0, 0, 0.42);
}
window.ddb-palette-matrix.ddb-adw-light .ddb-cover {
    background-image: linear-gradient(to bottom, #f7f9fc, #e3e9f2);
    background-color: #edf2f7;
    border: 1px solid rgba(20, 30, 46, 0.14);
    box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.90), 0 2px 6px rgba(20, 30, 46, 0.10);
}
window.ddb-palette-matrix .ddb-cover.playing {
    background-image: linear-gradient(to bottom, color-mix(in srgb, var(--accent-bg-color) 18%, #222e40), #141d2b);
    border-color: var(--accent-bg-color);
    box-shadow:
        inset 0 0 0 1px color-mix(in srgb, var(--accent-bg-color) 62%, transparent),
        0 0 14px color-mix(in srgb, var(--accent-bg-color) 36%, transparent);
}
window.ddb-palette-matrix.ddb-adw-light .ddb-cover.playing {
    background-image: linear-gradient(to bottom, color-mix(in srgb, var(--accent-bg-color) 14%, #f7f9fc), #e5edf4);
    box-shadow:
        inset 0 0 0 1px color-mix(in srgb, var(--accent-bg-color) 68%, transparent),
        0 0 12px color-mix(in srgb, var(--accent-bg-color) 30%, transparent);
}
window.ddb-palette-matrix .ddb-cover.playing label {
    color: var(--ddb-matrix-led);
    text-shadow: 0 0 5px color-mix(in srgb, var(--ddb-matrix-led) 38%, transparent);
}
window.ddb-palette-matrix.ddb-adw-light .ddb-cover.playing label {
    color: var(--accent-color);
    text-shadow: none;
}
window.ddb-palette-matrix .ddb-cover-placeholder {
    background-color: #101723;
    background-image:
        repeating-linear-gradient(to right, rgba(4, 8, 14, 0.55) 0px, rgba(4, 8, 14, 0.55) 2px, transparent 2px, transparent 7px),
        repeating-linear-gradient(to bottom, rgba(4, 8, 14, 0.55) 0px, rgba(4, 8, 14, 0.55) 2px, transparent 2px, transparent 7px);
    border-color: rgba(118, 135, 153, 0.22);
}
window.ddb-palette-matrix.ddb-adw-light .ddb-cover-placeholder {
    background-color: #dce3ed;
    background-image:
        repeating-linear-gradient(to right, rgba(20, 30, 46, 0.08) 0px, rgba(20, 30, 46, 0.08) 2px, transparent 2px, transparent 7px),
        repeating-linear-gradient(to bottom, rgba(20, 30, 46, 0.08) 0px, rgba(20, 30, 46, 0.08) 2px, transparent 2px, transparent 7px);
    border-color: rgba(20, 30, 46, 0.14);
}
window.ddb-palette-matrix .ddb-volume-ramp {
    padding: 0;
    border-radius: 5px;
    background-color: transparent;
}
window.ddb-palette-matrix .ddb-volume-ramp:hover {
    background-color: transparent;
}
window.ddb-palette-matrix .ddb-count-pill {
    border-radius: 5px;
    background-color: #0e1622;
    color: var(--ddb-matrix-led);
    border: 1px solid rgba(118, 135, 153, 0.20);
}
window.ddb-palette-matrix.ddb-adw-light .ddb-count-pill {
    background-color: #dbe3ee;
    color: var(--accent-color);
    border: 1px solid rgba(20, 30, 46, 0.14);
}

/* --- Center Canvas, Banner & Artwork Frames --- */
.ddb-center-canvas {
    background-color: var(--view-bg-color);
    color: var(--view-fg-color);
}
.ddb-playlist-banner {
    padding: 10px 14px;
    border-bottom: 1px solid color-mix(in srgb, currentColor 10%, transparent);
}
.ddb-playlist-banner .ddb-pill-btn,
.ddb-playlist-banner .ddb-pill-primary {
    padding: 4px 12px;
}
.ddb-art-frame,
.ddb-banner-art,
.ddb-inspector-art-frame {
    background-image: none;
    background-color: color-mix(in srgb, currentColor 6%, var(--card-bg-color));
    border: 1px solid color-mix(in srgb, currentColor 8%, transparent);
    padding: 0;
    box-shadow: 0 2px 8px rgba(0, 0, 0, 0.18);
}
.ddb-art-frame {
    border-radius: 8px;
    min-width: 80px;
    min-height: 80px;
}
.ddb-banner-art {
    border-radius: 10px;
    min-width: 50px;
    min-height: 50px;
}
.ddb-inspector-art-frame {
    border-radius: 12px;
    min-width: 168px;
    min-height: 168px;
    box-shadow: 0 6px 18px rgba(0, 0, 0, 0.24);
}

/* --- Semantic Pill Buttons & Badges --- */
.ddb-pill-btn {
    border-radius: 9999px;
    padding: 5px 14px;
    min-height: 30px;
    font-weight: 600;
    font-size: 12.5px;
    border: none;
    background-image: none;
    background-color: color-mix(in srgb, currentColor 9%, transparent);
    box-shadow: none;
    transition: background-color 140ms ease, color 140ms ease;
}
.ddb-pill-btn:hover:not(:disabled) {
    background-color: color-mix(in srgb, currentColor 14%, transparent);
}
.ddb-pill-btn:active:not(:disabled) {
    background-color: color-mix(in srgb, currentColor 20%, transparent);
}
.ddb-pill-btn.active {
    background-color: color-mix(in srgb, var(--accent-bg-color) 20%, transparent);
    color: var(--accent-color);
}
.ddb-pill-btn.active:hover:not(:disabled) {
    background-color: color-mix(in srgb, var(--accent-bg-color) 28%, transparent);
}
.ddb-pill-btn.active label,
.ddb-pill-btn.active image {
    color: var(--accent-color);
}
.ddb-pill-primary {
    border-radius: 9999px;
    padding: 5px 14px;
    min-height: 30px;
    font-weight: 600;
    font-size: 12.5px;
    border: none;
    background-image: none;
    background-color: var(--accent-bg-color);
    color: var(--accent-fg-color);
    box-shadow: none;
    transition: background-color 140ms ease, opacity 140ms ease;
}
.ddb-pill-primary label,
.ddb-pill-primary image {
    color: var(--accent-fg-color);
}
.ddb-pill-primary:hover:not(:disabled) {
    background-color: color-mix(in srgb, var(--accent-bg-color) 88%, white);
}
.ddb-pill-primary:active:not(:disabled) {
    background-color: color-mix(in srgb, var(--accent-bg-color) 86%, black);
}
button.ddb-quality-pill {
    border-radius: 9999px;
    padding: 2px 10px;
    min-height: 24px;
    font-size: 11px;
    font-weight: 600;
    background-image: none;
    background-color: color-mix(in srgb, var(--accent-bg-color) 16%, transparent);
    border: 1px solid color-mix(in srgb, var(--accent-bg-color) 32%, transparent);
    color: var(--accent-color);
    box-shadow: none;
    transition: background-color 140ms ease;
}
button.ddb-quality-pill:hover:not(:disabled) {
    background-color: color-mix(in srgb, var(--accent-bg-color) 24%, transparent);
}
button.ddb-quality-pill label {
    color: var(--accent-color);
}
.ddb-empty-state {
    padding: 24px;
}

/* --- Playlist Table --- */
.ddb-playlist-header {
    padding: 5px 12px;
    font-size: 11.5px;
    font-weight: 600;
    border-bottom: 1px solid color-mix(in srgb, currentColor 10%, transparent);
}
.ddb-playlist-header label {
    padding: 0 6px;
    opacity: 0.65;
}
.ddb-playlist-header separator {
    background-color: color-mix(in srgb, currentColor 16%, transparent);
    min-width: 1px;
}
.ddb-playlist {
    background-color: transparent;
}
.ddb-playlist row {
    border-radius: 8px;
    margin: 1px 8px;
    background-color: transparent;
    border: none;
    transition: background-color 120ms ease;
}
.ddb-playlist row:hover {
    background-color: color-mix(in srgb, currentColor 5%, transparent);
}
.ddb-playlist row:selected {
    background-color: color-mix(in srgb, var(--accent-bg-color) 24%, transparent);
}
.ddb-track-cells {
    padding: 4px 8px;
    min-height: 30px;
    border-radius: 8px;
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
    background-color: color-mix(in srgb, var(--accent-bg-color) 13%, transparent);
    font-weight: 600;
}
.ddb-track-cells.ddb-current-track label,
.ddb-track-cells.ddb-current-track image {
    color: var(--accent-color);
}
.ddb-playlist row:selected .ddb-track-cells.ddb-current-track label,
.ddb-playlist row:selected .ddb-track-cells.ddb-current-track image {
    color: var(--view-fg-color);
}
.ddb-playlist-group {
    padding: 14px 16px 6px;
    font-weight: 700;
    font-size: 13px;
    color: var(--accent-color);
}

/* --- Bottom Player Bar --- */
.ddb-player-bar {
    background-color: var(--headerbar-bg-color);
    border-top: 1px solid color-mix(in srgb, currentColor 10%, transparent);
    padding: 6px 14px 8px;
}
.ddb-seek-scale trough,
.ddb-eq-scale trough {
    min-height: 4px;
    min-width: 4px;
    border-radius: 9999px;
    border: none;
    background-image: none;
    background-color: color-mix(in srgb, currentColor 18%, transparent);
}
.ddb-seek-scale:hover trough {
    background-color: color-mix(in srgb, currentColor 26%, transparent);
}
.ddb-seek-scale highlight,
.ddb-eq-scale highlight {
    border-radius: 9999px;
    border: none;
    margin: 0;
    background-image: none;
    background-color: var(--accent-bg-color);
}
.ddb-seek-scale slider,
.ddb-eq-scale slider {
    min-width: 12px;
    min-height: 12px;
    margin: -4px;
    border-radius: 9999px;
    background-image: none;
    background-color: #ffffff;
    border: 1px solid color-mix(in srgb, currentColor 16%, transparent);
    box-shadow: 0 1px 4px rgba(0, 0, 0, 0.32);
    transition: min-width 120ms ease, min-height 120ms ease, margin 120ms ease;
}
.ddb-seek-scale:hover slider {
    min-width: 14px;
    min-height: 14px;
    margin: -5px;
}
.ddb-time-btn {
    padding: 2px 4px;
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
    background-color: var(--accent-bg-color);
    color: var(--accent-fg-color);
    box-shadow: 0 2px 8px color-mix(in srgb, var(--accent-bg-color) 36%, transparent);
    transition: background-color 140ms ease, box-shadow 140ms ease;
}
.ddb-play-btn image {
    color: var(--accent-fg-color);
    -gtk-icon-size: 22px;
}
.ddb-play-btn:hover {
    background-color: color-mix(in srgb, var(--accent-bg-color) 88%, white);
}
.ddb-play-btn:active {
    background-color: color-mix(in srgb, var(--accent-bg-color) 86%, black);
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
.ddb-icon-btn:hover:not(:disabled),
menubutton.ddb-icon-btn > button:hover:not(:disabled) {
    background-color: color-mix(in srgb, currentColor 8%, transparent);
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
    background-color: color-mix(in srgb, var(--accent-bg-color) 20%, transparent);
}
.ddb-icon-btn.active-mode image,
.ddb-icon-btn.active-mode label,
menubutton.ddb-icon-btn.active-mode > button image {
    color: var(--accent-color);
}
.ddb-volume-ramp {
    border-radius: 6px;
    padding: 2px 4px;
    transition: background-color 140ms ease;
}
.ddb-volume-ramp:hover {
    background-color: color-mix(in srgb, currentColor 7%, transparent);
}

/* --- Now Playing Inspector --- */
.ddb-inspector {
    background-color: var(--sidebar-bg-color);
    border-left: 1px solid color-mix(in srgb, currentColor 10%, transparent);
    padding: 10px 12px;
}
.ddb-inspector-card,
.ddb-pref-card,
.ddb-theme-card {
    background-color: var(--card-bg-color);
    color: var(--card-fg-color);
    border: 1px solid color-mix(in srgb, currentColor 8%, transparent);
    border-radius: 12px;
}
.ddb-inspector-card {
    padding: 10px 12px;
}
.ddb-inspector-card .ddb-section-title {
    margin: 0 0 6px 0;
}
.ddb-inspector-row {
    padding: 5px 0;
    border-bottom: 1px solid color-mix(in srgb, currentColor 8%, transparent);
}
.ddb-inspector-row.last-row {
    border-bottom: none;
    padding-bottom: 2px;
}
.ddb-status-pill {
    border-radius: 9999px;
    padding: 2px 9px;
    font-size: 11px;
    font-weight: 700;
    background-color: color-mix(in srgb, currentColor 10%, transparent);
}
.ddb-status-pill.playing {
    background-color: color-mix(in srgb, var(--accent-bg-color) 22%, transparent);
    color: var(--accent-color);
}
.ddb-status-pill.paused {
    background-color: color-mix(in srgb, var(--warning-color) 22%, transparent);
    color: var(--warning-color);
}

/* --- Views & Headers --- */
.ddb-view-header {
    padding-bottom: 10px;
    margin-bottom: 10px;
    border-bottom: 1px solid color-mix(in srgb, currentColor 10%, transparent);
}
.ddb-scan-pill {
    border-radius: 9999px;
    padding: 5px 12px;
    font-size: 12px;
    font-weight: 600;
    background-color: color-mix(in srgb, var(--accent-bg-color) 16%, transparent);
    border: 1px solid color-mix(in srgb, var(--accent-bg-color) 32%, transparent);
    color: var(--accent-color);
}
.ddb-scan-progress trough {
    min-height: 4px;
    border-radius: 9999px;
    background-color: color-mix(in srgb, currentColor 20%, transparent);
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
    background-color: color-mix(in srgb, currentColor 16%, transparent);
}
.ddb-scan-pill button.ddb-scan-stop:active {
    background-color: color-mix(in srgb, currentColor 26%, transparent);
}
.ddb-scan-pill button.ddb-scan-stop:disabled {
    opacity: 0.45;
}

/* --- Library Toolbar & Cover Grid --- */
.ddb-library-toolbar {
    min-height: 32px;
}
.ddb-library-toolbar searchentry {
    min-height: 32px;
}
.ddb-library-toolbar button {
    min-height: 32px;
}
.ddb-library-pager > button {
    min-height: 32px;
    min-width: 32px;
    padding: 0 10px;
}
.ddb-cover-stepper > button.ddb-cover-readout {
    min-width: 64px;
    padding: 0 8px;
    font-size: 12px;
    font-weight: 600;
}
scrolledwindow.ddb-library-frame {
    background-color: transparent;
    border: none;
}
gridview.ddb-library-grid {
    background-color: transparent;
    padding: 4px 2px;
}
gridview.ddb-library-grid > child {
    border-radius: 12px;
    padding: 3px;
    margin: 3px;
    transition: background-color 140ms ease, box-shadow 140ms ease;
}
gridview.ddb-library-grid > child:hover {
    background-color: color-mix(in srgb, currentColor 5%, transparent);
}
gridview.ddb-library-grid > child:selected {
    background-color: color-mix(in srgb, var(--accent-bg-color) 26%, transparent);
    box-shadow: inset 0 0 0 1.5px color-mix(in srgb, var(--accent-bg-color) 65%, transparent);
}
.ddb-cover {
    border-radius: 10px;
    padding: 6px;
    background-color: var(--card-bg-color);
    border: 1px solid color-mix(in srgb, currentColor 7%, transparent);
}
.ddb-cover.playing {
    background-color: color-mix(in srgb, var(--accent-bg-color) 14%, var(--card-bg-color));
    box-shadow: inset 0 0 0 1.5px color-mix(in srgb, var(--accent-bg-color) 60%, transparent);
}
.ddb-cover.playing label {
    color: var(--accent-color);
    font-weight: 600;
}
.ddb-cover-art {
    border-radius: 8px;
}
.ddb-cover-placeholder {
    border-radius: 8px;
    background-color: color-mix(in srgb, currentColor 6%, transparent);
    border: 1px solid color-mix(in srgb, currentColor 8%, transparent);
}
.ddb-cover-playing-badge {
    min-width: 24px;
    min-height: 24px;
    border-radius: 9999px;
    background-color: var(--accent-bg-color);
    color: var(--accent-fg-color);
    box-shadow: 0 2px 6px rgba(0, 0, 0, 0.32);
}
button.ddb-cover-play-btn {
    padding: 0;
    border-radius: 9999px;
    border: none;
    background-color: color-mix(in srgb, var(--accent-bg-color) 92%, transparent);
    color: var(--accent-fg-color);
    box-shadow: 0 3px 10px rgba(0, 0, 0, 0.38);
}
button.ddb-cover-play-btn:hover {
    background-color: var(--accent-bg-color);
}

/* --- Equalizer --- */
.ddb-eq-curve {
    background-color: var(--card-bg-color);
    border: 1px solid color-mix(in srgb, currentColor 8%, transparent);
    border-radius: 10px;
    padding: 2px;
}
.ddb-eq-preamp-col {
    border-radius: 8px;
    padding: 6px 8px;
    background-color: color-mix(in srgb, currentColor 5%, transparent);
}
.ddb-eq-band-val {
    font-size: 10.5px;
    font-weight: 600;
}
.ddb-eq-band-val.boost {
    color: var(--accent-color);
}
.ddb-eq-band-val.cut {
    color: var(--warning-color);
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
scale.ddb-eq-scale slider {
    min-width: 13px;
    min-height: 13px;
    margin: -4.5px;
}

/* --- Preferences, Cards & Footers --- */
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
    padding: 12px 14px;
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
.ddb-pref-card list.boxed-list,
.ddb-inspector-card list.boxed-list,
.ddb-pref-card textview,
.ddb-pref-card textview > text {
    background-color: transparent;
}
.ddb-clean-flow,
.ddb-clean-flow flowboxchild {
    padding: 0;
    margin: 0;
    background-color: transparent;
    border: none;
    box-shadow: none;
}
.ddb-prefs-footer {
    background-color: var(--headerbar-bg-color);
    border-top: 1px solid color-mix(in srgb, currentColor 10%, transparent);
    padding: 10px 14px;
}
.ddb-action-row {
    border-radius: 8px;
    padding: 7px 10px;
    min-height: 40px;
    background-color: transparent;
    background-image: none;
    border: none;
    box-shadow: none;
    transition: background-color 140ms ease;
}
.ddb-action-row:hover {
    background-color: color-mix(in srgb, currentColor 6%, transparent);
}
.ddb-action-row:active {
    background-color: color-mix(in srgb, currentColor 11%, transparent);
}

/* --- Popover custom menu items (track context menu) --- */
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
    transition: background-color 120ms ease, color 120ms ease;
}
popover button.ddb-menu-item:hover,
popover menubutton.ddb-menu-item > button:hover {
    background-color: color-mix(in srgb, currentColor 9%, transparent);
}
popover button.ddb-menu-item:active,
popover menubutton.ddb-menu-item > button:active {
    background-color: color-mix(in srgb, currentColor 15%, transparent);
}
popover button.ddb-menu-item.destructive-menu label {
    color: var(--error-color);
}
popover button.ddb-menu-item.destructive-menu:hover {
    background-color: color-mix(in srgb, var(--error-color) 16%, transparent);
}

/* --- Appearance Theme Picker Cards --- */
.ddb-theme-card {
    padding: 6px;
    border: 2px solid transparent;
    background-image: none;
    box-shadow: none;
    transition: border-color 150ms ease, background-color 140ms ease;
}
.ddb-theme-card.active {
    border: 2px solid var(--accent-bg-color);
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
    border: 1px solid color-mix(in srgb, currentColor 18%, transparent);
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
    background-color: var(--accent-bg-color);
    margin: 10px;
}

/* --- Hidden Probe for System/Noctalia Accent Color --- */
.ddb-sys-accent-probe {
    color: var(--accent-bg-color);
    min-width: 0;
    min-height: 0;
}

/* --- GNOME-style Accent Color Swatches --- */
.ddb-accent-row {
    padding: 4px 0 2px;
}
button.ddb-accent-swatch {
    min-width: 32px;
    min-height: 32px;
    padding: 3px;
    border-radius: 9999px;
    border: 2.5px solid transparent;
    background-image: none;
    background-color: transparent;
    box-shadow: none;
    transition: border-color 140ms ease, transform 120ms ease;
}
button.ddb-accent-swatch:hover {
    border-color: color-mix(in srgb, currentColor 24%, transparent);
}
.ddb-accent-dot {
    min-width: 22px;
    min-height: 22px;
    border-radius: 9999px;
    box-shadow: inset 0 0 0 1px rgba(0, 0, 0, 0.14);
}
button.ddb-accent-swatch.ddb-accent-system .ddb-accent-dot {
    background-color: var(--ddb-system-accent, var(--accent-bg-color));
}
button.ddb-accent-swatch.ddb-accent-system.active {
    border-color: var(--ddb-system-accent, var(--accent-bg-color));
}
button.ddb-accent-swatch.ddb-accent-blue .ddb-accent-dot {
    background-color: #3584e4;
}
button.ddb-accent-swatch.ddb-accent-blue.active {
    border-color: #3584e4;
}
button.ddb-accent-swatch.ddb-accent-teal .ddb-accent-dot {
    background-color: #2190a4;
}
button.ddb-accent-swatch.ddb-accent-teal.active {
    border-color: #2190a4;
}
button.ddb-accent-swatch.ddb-accent-green .ddb-accent-dot {
    background-color: #3a944a;
}
button.ddb-accent-swatch.ddb-accent-green.active {
    border-color: #3a944a;
}
button.ddb-accent-swatch.ddb-accent-yellow .ddb-accent-dot {
    background-color: #c88800;
}
button.ddb-accent-swatch.ddb-accent-yellow.active {
    border-color: #c88800;
}
button.ddb-accent-swatch.ddb-accent-orange .ddb-accent-dot {
    background-color: #ed5b00;
}
button.ddb-accent-swatch.ddb-accent-orange.active {
    border-color: #ed5b00;
}
button.ddb-accent-swatch.ddb-accent-red .ddb-accent-dot {
    background-color: #e62d42;
}
button.ddb-accent-swatch.ddb-accent-red.active {
    border-color: #e62d42;
}
button.ddb-accent-swatch.ddb-accent-pink .ddb-accent-dot {
    background-color: #d56199;
}
button.ddb-accent-swatch.ddb-accent-pink.active {
    border-color: #d56199;
}
button.ddb-accent-swatch.ddb-accent-purple .ddb-accent-dot {
    background-color: #9141ac;
}
button.ddb-accent-swatch.ddb-accent-purple.active {
    border-color: #9141ac;
}
button.ddb-accent-swatch.ddb-accent-slate .ddb-accent-dot {
    background-color: #6f8396;
}
button.ddb-accent-swatch.ddb-accent-slate.active {
    border-color: #6f8396;
}
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adwaita_css_covers_dark_light_and_switch_controls() {
        for needle in [
            ".ddb-accent-fg",
            ".ddb-sys-accent-probe",
            ".ddb-accent-row",
            ".ddb-accent-swatch",
            ".ddb-accent-dot",
            ".ddb-view-switcher",
            ".ddb-sidebar",
            ".ddb-player-bar",
            ".ddb-play-btn",
            ".ddb-quality-pill",
            ".ddb-inspector-card",
            ".ddb-empty-state",
            ".ddb-pref-card",
            ".ddb-theme-card",
            "var(--accent-bg-color)",
            "var(--card-bg-color)",
            "var(--sidebar-bg-color)",
        ] {
            assert!(
                ADWAITA_MODERN_CSS.contains(needle),
                "missing modern CSS token/selector: {needle}"
            );
        }
        assert!(CLASSIC_SWITCH_CSS.contains(".ddb-switch-modern-btn"));
    }

    #[test]
    fn override_css_respects_palette_system_scheme_and_darkens_bright_accent_on_light() {
        let gnome_auto = build_override_css(
            UiColorScheme::Auto,
            UiThemePalette::Gnome,
            UiAccentColor::System,
            true,
            (0xe6, 0xb4, 0x50),
        );
        assert!(gnome_auto.contains("--ddb-system-accent: #e6b450;"));
        assert!(!gnome_auto.contains("window_bg_color"));
        assert!(!gnome_auto.contains("--accent-bg-color:"));

        let gnome_light = build_override_css(
            UiColorScheme::Light,
            UiThemePalette::Gnome,
            UiAccentColor::System,
            false,
            (0xe6, 0xb4, 0x50),
        );
        assert!(gnome_light.contains("--window-bg-color: #fafafa;"));
        assert!(gnome_light.contains("@define-color window_bg_color #fafafa;"));
        assert!(gnome_light.contains("--accent-color: #8f7032;"));
        assert!(!gnome_light.contains("--accent-bg-color:"));

        let ddb_dark = build_override_css(
            UiColorScheme::Dark,
            UiThemePalette::DeaDBeeF,
            UiAccentColor::Blue,
            true,
            (0xe6, 0xb4, 0x50),
        );
        assert!(ddb_dark.contains("--ddb-system-accent: #e6b450;"));
        assert!(ddb_dark.contains("--view-bg-color: #1e1e22;"));
        assert!(ddb_dark.contains("--headerbar-bg-color: #28282c;"));
        assert!(ddb_dark.contains("--sidebar-bg-color: #2c2c30;"));
        assert!(ddb_dark.contains("--card-bg-color: #303036;"));
        assert!(ddb_dark.contains("--accent-bg-color: #3584e4;"));
        assert!(ddb_dark.contains("--accent-color: #78aeed;"));

        let ddb_light = build_override_css(
            UiColorScheme::Auto,
            UiThemePalette::DeaDBeeF,
            UiAccentColor::System,
            false,
            (0xe6, 0xb4, 0x50),
        );
        assert!(ddb_light.contains("--window-bg-color: #f5f5f7;"));
        assert!(ddb_light.contains("--sidebar-bg-color: #ececef;"));
        assert!(ddb_light.contains("--accent-color: #8f7032;"));

        let matrix_dark = build_override_css(
            UiColorScheme::Dark,
            UiThemePalette::LedMatrix,
            UiAccentColor::System,
            true,
            (0xe6, 0xb4, 0x50),
        );
        assert!(matrix_dark.contains("--ddb-system-accent: #34e392;"));
        assert!(matrix_dark.contains("--accent-bg-color: #34e392;"));
        assert!(matrix_dark.contains("--ddb-matrix-led: #4cf2a1;"));
        assert!(matrix_dark.contains("--view-bg-color: #0e141f;"));

        let matrix_light_orange = build_override_css(
            UiColorScheme::Light,
            UiThemePalette::LedMatrix,
            UiAccentColor::Orange,
            false,
            (0xe6, 0xb4, 0x50),
        );
        assert!(matrix_light_orange.contains("--window-bg-color: #dce2ea;"));
        assert!(matrix_light_orange.contains("--accent-bg-color: #ed5b00;"));
        assert!(matrix_light_orange.contains("--ddb-matrix-led: #ffa348;"));
    }
}
