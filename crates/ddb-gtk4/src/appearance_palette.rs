//! Opt-in player colors; persisted input never becomes CSS source text.
use super::playlist_detail::{scoped_stylesheet as detail_stylesheet, PlaylistDetailPalette};
use gtk::{gdk, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    fmt,
    rc::{Rc, Weak},
    sync::atomic::{AtomicU64, Ordering},
};

pub(crate) const SEEK_BAR_CLASS: &str = "ddb-transport-seek";
pub(crate) const VOLUME_BAR_CLASS: &str = "ddb-transport-volume";
pub(crate) const EQ_BAR_CLASS: &str = "ddb-graphic-eq-gain";

static NEXT_SCOPE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PaletteColor([u8; 4]);

impl PaletteColor {
    pub const fn rgb(red: u8, green: u8, blue: u8) -> Self {
        Self([red, green, blue, u8::MAX])
    }

    pub(crate) const fn is_opaque(self) -> bool {
        self.0[3] == u8::MAX
    }

    /// Accept only fixed-width hex, or no override for a blank value.
    /// Alpha is decoded, but not permitted in the selected-row text pair.
    pub fn parse_optional(text: &str) -> Result<Option<Self>, SelectionPaletteError> {
        if text.len() > 64 {
            return Err(SelectionPaletteError::BadColor);
        }
        let text = text.trim();
        if text.is_empty() {
            return Ok(None);
        }
        let Some(hex) = text.strip_prefix('#') else {
            return Err(SelectionPaletteError::BadColor);
        };
        if !matches!(hex.len(), 6 | 8) || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(SelectionPaletteError::BadColor);
        }
        let mut rgba = [u8::MAX; 4];
        for (output, pair) in rgba.iter_mut().zip(hex.as_bytes().chunks_exact(2)) {
            let high = (pair[0] as char)
                .to_digit(16)
                .ok_or(SelectionPaletteError::BadColor)?;
            let low = (pair[1] as char)
                .to_digit(16)
                .ok_or(SelectionPaletteError::BadColor)?;
            *output = (high * 16 + low) as u8;
        }
        Ok(Some(Self(rgba)))
    }

    /// c371 stores opaque GdkColor as three decimal u16 channels.
    pub fn from_legacy_rgb(text: &str) -> Result<Self, SelectionPaletteError> {
        if text.len() > 64 {
            return Err(SelectionPaletteError::BadColor);
        }
        let mut parts = text.split_ascii_whitespace();
        let mut rgb = [0; 3];
        for output in &mut rgb {
            let part = parts.next().ok_or(SelectionPaletteError::BadColor)?;
            if !part.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(SelectionPaletteError::BadColor);
            }
            let raw = part
                .parse::<u16>()
                .map_err(|_| SelectionPaletteError::BadColor)?;
            *output = ((u32::from(raw) + 128) / 257) as u8;
        }
        if parts.next().is_some() {
            return Err(SelectionPaletteError::BadColor);
        }
        Ok(Self::rgb(rgb[0], rgb[1], rgb[2]))
    }

    pub fn canonical_hex(self) -> String {
        let [r, g, b, a] = self.0;
        if a == u8::MAX {
            format!("#{r:02x}{g:02x}{b:02x}")
        } else {
            format!("#{r:02x}{g:02x}{b:02x}{a:02x}")
        }
    }

    pub(crate) fn cairo_rgb(self) -> [f64; 3] {
        let [r, g, b, _] = self.0;
        [r, g, b].map(|channel| f64::from(channel) / 255.0)
    }

    pub(crate) fn blend_eighths(self, toward: Self, step: u8) -> Self {
        let step = u16::from(step.min(8));
        let [r, g, b, _] = self.0;
        let shade =
            |from, to| ((u16::from(from) * (8 - step) + u16::from(to) * step + 4) / 8) as u8;
        Self::rgb(
            shade(r, toward.0[0]),
            shade(g, toward.0[1]),
            shade(b, toward.0[2]),
        )
    }

    pub(crate) fn gdk(self) -> gdk::RGBA {
        let [r, g, b, a] = self.0.map(|channel| f32::from(channel) / 255.0);
        gdk::RGBA::new(r, g, b, a)
    }

    pub(crate) fn from_gdk(color: &gdk::RGBA) -> Result<Self, SelectionPaletteError> {
        let channels = [color.red(), color.green(), color.blue(), color.alpha()];
        if channels
            .iter()
            .any(|channel| !(0.0..=1.0).contains(channel))
        {
            return Err(SelectionPaletteError::BadColor);
        }
        Ok(Self(
            channels.map(|channel| (channel * 255.0).round() as u8),
        ))
    }

    fn luminance(self) -> f64 {
        let linear = |channel| {
            let value = f64::from(channel) / 255.0;
            if value <= 0.04045 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        };
        let [r, g, b, _] = self.0;
        0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SelectionPaletteError {
    BadColor,
    IncompletePair,
    TransparentPair,
    LowContrast,
    IncompleteRows,
    TransparentRows,
    LowContrastRows,
    IncompleteBars,
    TransparentBars,
    LowContrastBars,
    TransparentVisualization,
    LowContrastVisualization,
    IncompleteTabs,
    TransparentTabs,
    LowContrastTabs,
    TransparentPlaylistDetail,
}

impl fmt::Display for SelectionPaletteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::BadColor => "Invalid color. Use #RRGGBB or #RRGGBBAA.",
            Self::IncompletePair => "Choose both selected-row colors, or use the GTK theme.",
            Self::TransparentPair => "Selected-row colors must be opaque.",
            Self::LowContrast => "Selected text and background need at least 4.5:1 contrast.",
            Self::IncompleteRows => "Choose normal text and both row backgrounds, or use the GTK theme.",
            Self::TransparentRows => "Playlist text and row backgrounds must be opaque.",
            Self::LowContrastRows => "Normal and playing text must each have at least 4.5:1 contrast on both row backgrounds.",
            Self::IncompleteBars => "Choose both bar colors, or use the GTK theme.",
            Self::TransparentBars => "Bar colors must be opaque.",
            Self::LowContrastBars => "Bar fill and track need at least 3:1 contrast.",
            Self::TransparentVisualization => "Visualization colors must be opaque.",
            Self::LowContrastVisualization => "Custom visualization base and background need at least 3:1 contrast.",
            Self::IncompleteTabs => "Choose both tab backgrounds and both tab text colors, or use the GTK theme.",
            Self::TransparentTabs => "Tab colors must be opaque.",
            Self::LowContrastTabs => "Tab text needs at least 4.5:1 contrast against its background.",
            Self::TransparentPlaylistDetail => "Playlist detail colors must be opaque.",
        })
    }
}

impl std::error::Error for SelectionPaletteError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SelectionColors {
    foreground: PaletteColor,
    background: PaletteColor,
}

impl SelectionColors {
    pub fn new(
        foreground: PaletteColor,
        background: PaletteColor,
    ) -> Result<Self, SelectionPaletteError> {
        if foreground.0[3] != u8::MAX || background.0[3] != u8::MAX {
            return Err(SelectionPaletteError::TransparentPair);
        }
        if !readable_pair(foreground, background) {
            return Err(SelectionPaletteError::LowContrast);
        }
        Ok(Self {
            foreground,
            background,
        })
    }

    pub const fn foreground(self) -> PaletteColor {
        self.foreground
    }

    pub const fn background(self) -> PaletteColor {
        self.background
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PlaylistSelectionPalette {
    #[default]
    ThemeDefault,
    /// The store has an invalid existing pair. Render the theme, but do not
    /// treat an unrelated Settings save as permission to erase the bad pair.
    InvalidSaved,
    Custom(SelectionColors),
}

impl PlaylistSelectionPalette {
    /// A missing pair is theme-default. Never apply one arbitrary color over
    /// an unknown background/foreground supplied by the user's GTK theme.
    pub fn parse_pair(foreground: &str, background: &str) -> Result<Self, SelectionPaletteError> {
        match (
            PaletteColor::parse_optional(foreground)?,
            PaletteColor::parse_optional(background)?,
        ) {
            (None, None) => Ok(Self::ThemeDefault),
            (Some(foreground), Some(background)) => {
                SelectionColors::new(foreground, background).map(Self::Custom)
            }
            _ => Err(SelectionPaletteError::IncompletePair),
        }
    }
}

fn readable_pair(foreground: PaletteColor, background: PaletteColor) -> bool {
    contrast_ratio(foreground, background) >= 4.5
}

pub(crate) fn contrast_ratio(foreground: PaletteColor, background: PaletteColor) -> f64 {
    let a = foreground.luminance();
    let b = background.luminance();
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlaylistRowColors {
    even_background: PaletteColor,
    odd_background: PaletteColor,
    foreground: PaletteColor,
    playing_foreground: Option<PaletteColor>,
}

impl PlaylistRowColors {
    pub fn new(
        even_background: PaletteColor,
        odd_background: PaletteColor,
        foreground: PaletteColor,
        playing_foreground: Option<PaletteColor>,
    ) -> Result<Self, SelectionPaletteError> {
        for background in [even_background, odd_background] {
            for text in std::iter::once(foreground).chain(playing_foreground) {
                if text.0[3] != u8::MAX || background.0[3] != u8::MAX {
                    return Err(SelectionPaletteError::TransparentRows);
                }
                if !readable_pair(text, background) {
                    return Err(SelectionPaletteError::LowContrastRows);
                }
            }
        }
        Ok(Self {
            even_background,
            odd_background,
            foreground,
            playing_foreground,
        })
    }

    pub const fn even_background(self) -> PaletteColor {
        self.even_background
    }

    pub const fn odd_background(self) -> PaletteColor {
        self.odd_background
    }

    pub const fn foreground(self) -> PaletteColor {
        self.foreground
    }

    pub const fn playing_foreground(self) -> Option<PaletteColor> {
        self.playing_foreground
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PlaylistRowsPalette {
    #[default]
    ThemeDefault,
    InvalidSaved,
    Custom(PlaylistRowColors),
}

impl PlaylistRowsPalette {
    pub fn parse_group(
        even_background: &str,
        odd_background: &str,
        foreground: &str,
        playing_foreground: &str,
    ) -> Result<Self, SelectionPaletteError> {
        match (
            PaletteColor::parse_optional(even_background)?,
            PaletteColor::parse_optional(odd_background)?,
            PaletteColor::parse_optional(foreground)?,
            PaletteColor::parse_optional(playing_foreground)?,
        ) {
            (None, None, None, None) => Ok(Self::ThemeDefault),
            (Some(even), Some(odd), Some(text), playing) => {
                PlaylistRowColors::new(even, odd, text, playing).map(Self::Custom)
            }
            _ => Err(SelectionPaletteError::IncompleteRows),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlaybackBarColors {
    foreground: PaletteColor,
    background: PaletteColor,
}

impl PlaybackBarColors {
    pub fn new(
        foreground: PaletteColor,
        background: PaletteColor,
    ) -> Result<Self, SelectionPaletteError> {
        if foreground.0[3] != u8::MAX || background.0[3] != u8::MAX {
            return Err(SelectionPaletteError::TransparentBars);
        }
        if contrast_ratio(foreground, background) < 3.0 {
            return Err(SelectionPaletteError::LowContrastBars);
        }
        Ok(Self {
            foreground,
            background,
        })
    }

    pub const fn foreground(self) -> PaletteColor {
        self.foreground
    }

    pub const fn background(self) -> PaletteColor {
        self.background
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PlaybackBarsPalette {
    #[default]
    ThemeDefault,
    InvalidSaved,
    Custom(PlaybackBarColors),
}

impl PlaybackBarsPalette {
    pub fn parse_pair(foreground: &str, background: &str) -> Result<Self, SelectionPaletteError> {
        match (
            PaletteColor::parse_optional(foreground)?,
            PaletteColor::parse_optional(background)?,
        ) {
            (None, None) => Ok(Self::ThemeDefault),
            (Some(foreground), Some(background)) => {
                PlaybackBarColors::new(foreground, background).map(Self::Custom)
            }
            _ => Err(SelectionPaletteError::IncompleteBars),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum VisualizationColor {
    #[default]
    ThemeDefault,
    /// Render the default for this role while retaining the original stored field.
    InvalidSaved,
    Custom(PaletteColor),
}

impl VisualizationColor {
    pub fn parse_saved(text: &str) -> Self {
        match PaletteColor::parse_optional(text) {
            Ok(None) => Self::ThemeDefault,
            Ok(Some(color)) if color.0[3] == u8::MAX => Self::Custom(color),
            _ => Self::InvalidSaved,
        }
    }

    pub const fn custom(self) -> Option<PaletteColor> {
        match self {
            Self::Custom(color) => Some(color),
            Self::ThemeDefault | Self::InvalidSaved => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VisualizationPalette {
    pub base: VisualizationColor,
    pub background: VisualizationColor,
}

impl VisualizationPalette {
    pub fn parse_saved(base: &str, background: &str) -> Self {
        let selection = Self {
            base: VisualizationColor::parse_saved(base),
            background: VisualizationColor::parse_saved(background),
        };
        if selection.validate().is_err() {
            // Two valid individual colors can make an unusable persisted pair.
            // Keep both original values until the corresponding explicit choices.
            Self {
                base: VisualizationColor::InvalidSaved,
                background: VisualizationColor::InvalidSaved,
            }
        } else {
            selection
        }
    }

    pub fn validate(self) -> Result<Self, SelectionPaletteError> {
        let (base, background) = (self.base.custom(), self.background.custom());
        if base
            .into_iter()
            .chain(background)
            .any(|color| color.0[3] != u8::MAX)
        {
            return Err(SelectionPaletteError::TransparentVisualization);
        }
        if let (Some(base), Some(background)) = (base, background) {
            if contrast_ratio(base, background) < 3.0 {
                return Err(SelectionPaletteError::LowContrastVisualization);
            }
        }
        Ok(self)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum BarsSurface {
    Transport,
    GraphicEqualizer,
}

fn bars_selector(scope: u64) -> String {
    format!("ddb-bars-palette-{scope}")
}

fn bars_stylesheet(scope: u64, palette: PlaybackBarsPalette, surface: BarsSurface) -> String {
    let PlaybackBarsPalette::Custom(colors) = palette else {
        return String::new();
    };
    let foreground = colors.foreground().canonical_hex();
    let background = colors.background().canonical_hex();
    let root = bars_selector(scope);
    let mut rules = String::new();
    if let BarsSurface::Transport = surface {
        for class in [SEEK_BAR_CLASS, VOLUME_BAR_CLASS] {
            rules.push_str(&bar_rule(
                &format!(".{root} .ddb-transport scale.{class}"),
                &foreground,
                &background,
            ));
        }
    } else {
        rules.push_str(&bar_rule(
            &format!(".{root} scale.{EQ_BAR_CLASS}"),
            &foreground,
            &background,
        ));
    }
    rules
}

fn bar_rule(scale: &str, foreground: &str, background: &str) -> String {
    // GtkScale exposes an origin highlight, not the optional, semantically
    // different fill level. Thumb, focus ring, marks and disabled colors
    // belong to the theme, as do every unmarked scale and Cairo visualizer.
    let trough = format!("{scale}:not(:disabled) > trough");
    format!(
        "{trough} {{ background-color: {background}; background-image: none; }}\n\
         {trough} > highlight {{ background-color: {foreground}; background-image: none; }}\n"
    )
}

/// One current palette per player. Each window acquires its own CSS scope,
/// and the handle never owns either the transport or the optional EQ window.
#[derive(Clone, Default)]
pub(crate) struct LiveBars(Rc<BarState>);

#[derive(Default)]
struct BarState {
    saved: Cell<PlaybackBarsPalette>,
    scopes: RefCell<Vec<Weak<BarScope>>>,
}

impl LiveBars {
    pub(crate) fn new(saved: PlaybackBarsPalette) -> Self {
        let bars = Self::default();
        bars.0.saved.set(saved);
        bars
    }

    pub(crate) fn mount(&self, root: &gtk::Box, surface: BarsSurface) {
        let scope = Rc::new(BarScope::new(root, surface));
        scope.apply(self.0.saved.get());
        let mut scopes = self.0.scopes.borrow_mut();
        scopes.retain(|scope| scope.strong_count() > 0);
        scopes.push(Rc::downgrade(&scope));
        drop(scopes);
        let owner = RefCell::new(Some(scope));
        root.connect_destroy(move |_| {
            drop(owner.borrow_mut().take());
        });
    }

    pub(super) fn saved(&self, palette: PlaybackBarsPalette) {
        if self.0.saved.replace(palette) == palette {
            return;
        }
        let mut mounted = Vec::new();
        self.0.scopes.borrow_mut().retain(|scope| {
            if let Some(scope) = scope.upgrade() {
                mounted.push(scope);
                true
            } else {
                false
            }
        });
        for scope in mounted {
            scope.apply(palette);
        }
    }
}

struct BarScope {
    id: u64,
    surface: BarsSurface,
    root: glib::WeakRef<gtk::Box>,
    provider: gtk::CssProvider,
    display: gdk::Display,
}

impl BarScope {
    fn new(root: &gtk::Box, surface: BarsSurface) -> Self {
        let provider = gtk::CssProvider::new();
        let display = WidgetExt::display(root);
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
        );
        Self {
            id: NEXT_SCOPE.fetch_add(1, Ordering::Relaxed),
            surface,
            root: root.downgrade(),
            provider,
            display,
        }
    }

    fn apply(&self, palette: PlaybackBarsPalette) {
        let Some(root) = self.root.upgrade() else {
            return;
        };
        let class = bars_selector(self.id);
        let css = bars_stylesheet(self.id, palette, self.surface);
        self.provider.load_from_data(&css);
        if css.is_empty() {
            root.remove_css_class(&class);
        } else {
            root.add_css_class(&class);
        }
    }
}

impl Drop for BarScope {
    fn drop(&mut self) {
        if let Some(root) = self.root.upgrade() {
            root.remove_css_class(&bars_selector(self.id));
        }
        gtk::style_context_remove_provider_for_display(&self.display, &self.provider);
    }
}

fn selector(scope: u64) -> String {
    format!("ddb-playlist-palette-{scope}")
}

fn stylesheet(scope: u64, palette: PlaylistSelectionPalette) -> String {
    let PlaylistSelectionPalette::Custom(colors) = palette else {
        return String::new();
    };
    let scope = selector(scope);
    let text = colors.foreground().canonical_hex();
    let background = colors.background().canonical_hex();
    // The only generated values are decimal scope and hex-encoded bytes.
    // Keep focus outlines and normal/unselected row styles under GTK control.
    // The current-track cells normally paint an additional background layer.
    format!(
        ".{scope} .ddb-playlist row:selected:not(:disabled) {{ color: {text}; background-color: {background}; background-image: none; }}\n\
         .{scope} .ddb-playlist row:selected:not(:disabled) .ddb-track-cells {{ color: {text}; background-color: transparent; background-image: none; }}\n\
         .{scope} .ddb-playlist row:selected:not(:disabled) .ddb-track-cells label {{ color: {text}; }}\n"
    )
}

fn normal_rows_stylesheet(scope: u64, palette: PlaylistRowsPalette) -> String {
    let PlaylistRowsPalette::Custom(colors) = palette else {
        return String::new();
    };
    let root = selector(scope);
    let cells = format!(".{root} .ddb-playlist row:not(:selected):not(:disabled) .ddb-track-cells");
    let mut rules = format!(
        "{cells} {{ color: {}; background-color: {}; background-image: none; }}\n\
         {cells}.ddb-odd {{ background-color: {}; }}\n\
         {cells} label {{ color: {}; }}\n",
        colors.foreground().canonical_hex(),
        colors.even_background().canonical_hex(),
        colors.odd_background().canonical_hex(),
        colors.foreground().canonical_hex(),
    );
    if let Some(playing) = colors.playing_foreground() {
        let playing = playing.canonical_hex();
        rules.push_str(&format!(
            "{cells}.ddb-current-track {{ color: {playing}; }}\n\
             {cells}.ddb-current-track label {{ color: {playing}; }}\n"
        ));
    }
    rules
}

pub(super) type PlaylistColors = (
    PlaylistSelectionPalette,
    PlaylistRowsPalette,
    PlaylistDetailPalette,
);

/// One provider for the lifetime of the named player panel. Every generated
/// rule is root-scoped, and dropping the owner removes the provider.
pub(super) struct PlaylistPaletteScope {
    scope: u64,
    root: glib::WeakRef<gtk::Box>,
    display: gdk::Display,
    provider: gtk::CssProvider,
    current: Cell<Option<PlaylistColors>>,
}

impl PlaylistPaletteScope {
    pub(super) fn new(root: &gtk::Box) -> Self {
        let provider = gtk::CssProvider::new();
        let display = WidgetExt::display(root);
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
        );
        Self {
            scope: NEXT_SCOPE.fetch_add(1, Ordering::Relaxed),
            root: root.downgrade(),
            display,
            provider,
            current: Cell::default(),
        }
    }

    pub(super) fn apply(&self, colors: PlaylistColors) {
        let Some(root) = self.root.upgrade() else {
            return;
        };
        if self.current.replace(Some(colors)) == Some(colors) {
            return;
        }
        let (selection, rows, detail) = colors;
        let class = selector(self.scope);
        let mut css = stylesheet(self.scope, selection);
        css.push_str(&normal_rows_stylesheet(self.scope, rows));
        css.push_str(&detail_stylesheet(&class, detail));
        self.provider.load_from_data(&css);
        if css.is_empty() {
            root.remove_css_class(&class);
        } else {
            root.add_css_class(&class);
        }
    }
}

impl Drop for PlaylistPaletteScope {
    fn drop(&mut self) {
        if let Some(root) = self.root.upgrade() {
            root.remove_css_class(&selector(self.scope));
        }
        gtk::style_context_remove_provider_for_display(&self.display, &self.provider);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_colors_decode_only_bounded_literal_channels() {
        assert_eq!(PaletteColor::parse_optional("  "), Ok(None));
        let parsed = PaletteColor::parse_optional(" #0a20FF80 ")
            .unwrap()
            .unwrap();
        assert_eq!(parsed.canonical_hex(), "#0a20ff80");
        for invalid in [
            "red",
            "#fff",
            "#001122; color: red",
            "rgba(1, 2, 3, 4)",
            "#００１１２２",
            "#00abcdxx",
        ] {
            assert_eq!(
                PaletteColor::parse_optional(invalid),
                Err(SelectionPaletteError::BadColor)
            );
        }
        assert_eq!(
            PaletteColor::from_legacy_rgb("65535 32768 0").unwrap(),
            PaletteColor::rgb(255, 128, 0)
        );
        for invalid in ["-1 0 0", "+1 2 3", "65536 0 0", "1 2", "1 2 3 4"] {
            assert_eq!(
                PaletteColor::from_legacy_rgb(invalid),
                Err(SelectionPaletteError::BadColor)
            );
        }
    }

    #[test]
    fn selected_pair_defaults_to_theme_or_rejects_incomplete_unreadable_values() {
        assert_eq!(
            PlaylistSelectionPalette::parse_pair("", ""),
            Ok(PlaylistSelectionPalette::ThemeDefault)
        );
        for (text, background, why) in [
            ("", "#ffffff", SelectionPaletteError::IncompletePair),
            (
                "#00000088",
                "#ffffff",
                SelectionPaletteError::TransparentPair,
            ),
            ("#aaaaaa", "#ffffff", SelectionPaletteError::LowContrast),
        ] {
            assert_eq!(
                PlaylistSelectionPalette::parse_pair(text, background),
                Err(why)
            );
        }
    }

    #[test]
    fn selected_css_covers_title_descendants_without_touching_another_scope() {
        let palette = PlaylistSelectionPalette::parse_pair("#ffffff", "#182a4d").unwrap();
        let css = stylesheet(7, palette);
        let scoped = ".ddb-playlist-palette-7 .ddb-playlist row:selected:not(:disabled)";
        assert!(css.lines().all(|line| line.starts_with(scoped)));
        assert!(css.contains(&format!(
            "{scoped} .ddb-track-cells label {{ color: #ffffff; }}"
        )));
        assert!(css.contains("background-color: #182a4d"));
        assert_ne!(css, stylesheet(8, palette));
        assert!(stylesheet(7, PlaylistSelectionPalette::ThemeDefault).is_empty());
        assert!(stylesheet(7, PlaylistSelectionPalette::InvalidSaved).is_empty());
    }
    #[test]
    fn visualization_colors_are_independent_and_opaque() {
        use VisualizationColor::{Custom, InvalidSaved, ThemeDefault};
        let base = PaletteColor::rgb(245, 214, 74);
        let background = PaletteColor::rgb(28, 8, 54);
        assert_eq!(
            VisualizationPalette::parse_saved("#f5d64a", ""),
            VisualizationPalette {
                base: Custom(base),
                background: ThemeDefault
            }
        );
        assert_eq!(
            VisualizationPalette::parse_saved("", "#1c0836"),
            VisualizationPalette {
                base: ThemeDefault,
                background: Custom(background)
            }
        );
        assert_eq!(
            VisualizationPalette::parse_saved("#f5d64a", "#1c083699"),
            VisualizationPalette {
                base: Custom(base),
                background: InvalidSaved
            }
        );
        assert_eq!(
            VisualizationPalette::parse_saved("darkorange", "#1c0836"),
            VisualizationPalette {
                base: InvalidSaved,
                background: Custom(background)
            }
        );
        assert_eq!(
            VisualizationPalette::parse_saved("#1c0836", "#1b0836"),
            VisualizationPalette {
                base: InvalidSaved,
                background: InvalidSaved
            }
        );
        assert_eq!(
            VisualizationPalette {
                base: Custom(background),
                background: Custom(background)
            }
            .validate(),
            Err(SelectionPaletteError::LowContrastVisualization)
        );
    }

    #[test]
    fn bars_require_a_readable_opaque_pair_in_either_direction() {
        assert_eq!(
            PlaybackBarsPalette::parse_pair("", ""),
            Ok(PlaybackBarsPalette::ThemeDefault)
        );
        for (foreground, background, problem) in [
            ("", "#ffff00", SelectionPaletteError::IncompleteBars),
            (
                "#000000cc",
                "#ffffff",
                SelectionPaletteError::TransparentBars,
            ),
            ("#ffffff", "#aaaaaa", SelectionPaletteError::LowContrastBars),
            ("#aaaaaa", "#ffffff", SelectionPaletteError::LowContrastBars),
            ("#000000} scale", "#ffffff", SelectionPaletteError::BadColor),
        ] {
            assert_eq!(
                PlaybackBarsPalette::parse_pair(foreground, background),
                Err(problem)
            );
        }
        // This is a valid nontext pair in both directions, even though it
        // would fail the more stringent selected-row 4.5:1 text requirement.
        for (foreground, background) in [("#ffffff", "#888888"), ("#888888", "#ffffff")] {
            assert!(matches!(
                PlaybackBarsPalette::parse_pair(foreground, background),
                Ok(PlaybackBarsPalette::Custom(_))
            ));
            assert_eq!(
                PlaylistSelectionPalette::parse_pair(foreground, background),
                Err(SelectionPaletteError::LowContrast)
            );
        }
    }

    #[test]
    fn bars_styles_target_only_enabled_marked_scale_nodes() {
        let pair = PlaybackBarsPalette::parse_pair("#20e980", "#2c0751").unwrap();
        let transport = bars_stylesheet(7, pair, BarsSurface::Transport);
        assert_eq!(transport.lines().count(), 4);
        assert!(transport.lines().all(
            |line| line.starts_with(".ddb-bars-palette-7 .ddb-transport scale.ddb-transport-")
        ));
        assert!(transport.contains(
            "scale.ddb-transport-seek:not(:disabled) > trough { background-color: #2c0751;"
        ));
        assert!(transport.contains("scale.ddb-transport-volume:not(:disabled) > trough > highlight { background-color: #20e980;"));
        assert!(!transport.contains("slider"));
        let eq = bars_stylesheet(8, pair, BarsSurface::GraphicEqualizer);
        assert_eq!(eq.lines().count(), 2);
        assert!(eq.lines().all(|line| line
            .starts_with(".ddb-bars-palette-8 scale.ddb-graphic-eq-gain:not(:disabled) > trough")));
        assert!(
            bars_stylesheet(7, PlaybackBarsPalette::ThemeDefault, BarsSurface::Transport)
                .is_empty()
        );
        assert!(bars_stylesheet(
            8,
            PlaybackBarsPalette::InvalidSaved,
            BarsSurface::GraphicEqualizer
        )
        .is_empty());
    }

    #[test]
    fn normal_rows_do_not_style_selected_or_other_groups() {
        assert_eq!(
            PlaylistRowsPalette::parse_group("", "", "", ""),
            Ok(PlaylistRowsPalette::ThemeDefault)
        );
        for (even, odd, text, playing, error) in [
            (
                "#161616",
                "",
                "#ffffff",
                "",
                SelectionPaletteError::IncompleteRows,
            ),
            (
                "#16161688",
                "#343434",
                "#ffffff",
                "",
                SelectionPaletteError::TransparentRows,
            ),
            (
                "#161616",
                "#ffffff",
                "#ffffff",
                "",
                SelectionPaletteError::LowContrastRows,
            ),
            (
                "#161616",
                "#343434",
                "#ffffff",
                "#444444",
                SelectionPaletteError::LowContrastRows,
            ),
        ] {
            assert_eq!(
                PlaylistRowsPalette::parse_group(even, odd, text, playing),
                Err(error)
            );
        }
        let colors =
            PlaylistRowsPalette::parse_group("#161616", "#343434", "#ffffff", "#ffeb35").unwrap();
        let prefix = ".ddb-playlist-palette-12 .ddb-playlist row:not(:selected):not(:disabled) .ddb-track-cells";
        let css = normal_rows_stylesheet(12, colors);
        assert!(css.lines().all(|line| line.starts_with(prefix)));
        assert!(css.contains(&format!(
            "{prefix}.ddb-odd {{ background-color: #343434; }}"
        )));
        assert!(css.contains(&format!(
            "{prefix}.ddb-current-track label {{ color: #ffeb35; }}"
        )));
        assert!(!css.contains("row:selected"));
        assert!(!css.contains("ddb-playlist-group"));
        assert!(!css.contains("ddb-playlist-header"));
        assert!(normal_rows_stylesheet(12, PlaylistRowsPalette::InvalidSaved).is_empty());
    }
}
