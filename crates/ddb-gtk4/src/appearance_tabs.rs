//! Typed, window-scoped GTK4 playlist tab colors. No raw CSS is accepted.
use super::{
    color_picker,
    palette::{contrast_ratio, PaletteColor, SelectionPaletteError},
};
use crate::preferences::{heading, note};
use ddb_core::{PlaybackStatus, Snapshot};
use ddb_plugin_api::{EntryId, PlaylistId};
use gtk::prelude::*;
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
    sync::atomic::{AtomicU64, Ordering},
};

pub(crate) const ADD_TAB_CLASS: &str = "ddb-tab-add";
pub(crate) const PLAYING_TAB_CLASS: &str = "ddb-tab-playing";
static NEXT_TABS_SCOPE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlaylistTabColors {
    background: PaletteColor,
    selected_background: PaletteColor,
    foreground: PaletteColor,
    selected_foreground: PaletteColor,
    playing_foreground: Option<PaletteColor>,
}

impl PlaylistTabColors {
    fn new(
        background: PaletteColor,
        selected_background: PaletteColor,
        foreground: PaletteColor,
        selected_foreground: PaletteColor,
        playing_foreground: Option<PaletteColor>,
    ) -> Result<Self, SelectionPaletteError> {
        if [
            background,
            selected_background,
            foreground,
            selected_foreground,
        ]
        .into_iter()
        .chain(playing_foreground)
        .any(|color| !color.is_opaque())
        {
            return Err(SelectionPaletteError::TransparentTabs);
        }
        if contrast_ratio(foreground, background) < 4.5
            || contrast_ratio(selected_foreground, selected_background) < 4.5
            || playing_foreground.is_some_and(|color| contrast_ratio(color, background) < 4.5)
        {
            return Err(SelectionPaletteError::LowContrastTabs);
        }
        Ok(Self {
            background,
            selected_background,
            foreground,
            selected_foreground,
            playing_foreground,
        })
    }

    pub const fn background(self) -> PaletteColor {
        self.background
    }
    pub const fn selected_background(self) -> PaletteColor {
        self.selected_background
    }
    pub const fn foreground(self) -> PaletteColor {
        self.foreground
    }
    pub const fn selected_foreground(self) -> PaletteColor {
        self.selected_foreground
    }
    pub const fn playing_foreground(self) -> Option<PaletteColor> {
        self.playing_foreground
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PlaylistTabsPalette {
    #[default]
    ThemeDefault,
    InvalidSaved,
    Custom(PlaylistTabColors),
}

impl PlaylistTabsPalette {
    pub fn parse_group(
        background: &str,
        selected_background: &str,
        foreground: &str,
        selected_foreground: &str,
        playing_foreground: &str,
    ) -> Result<Self, SelectionPaletteError> {
        let parse = PaletteColor::parse_optional;
        match (
            parse(background)?,
            parse(selected_background)?,
            parse(foreground)?,
            parse(selected_foreground)?,
            parse(playing_foreground)?,
        ) {
            (None, None, None, None, None) => Ok(Self::ThemeDefault),
            (
                Some(background),
                Some(selected_background),
                Some(foreground),
                Some(selected_foreground),
                playing,
            ) => PlaylistTabColors::new(
                background,
                selected_background,
                foreground,
                selected_foreground,
                playing,
            )
            .map(Self::Custom),
            _ => Err(SelectionPaletteError::IncompleteTabs),
        }
    }

    pub(crate) fn has_playing_color(self) -> bool {
        matches!(self, Self::Custom(colors) if colors.playing_foreground.is_some())
    }
}

/// Used only by the opt-in playing-tab color. A title/key/mark is not a
/// playback identity. Resolve an exact occurrence only when the entry or
/// tab revisions change, not at every position update.
#[derive(Default)]
struct PlayingTab {
    observed_entry: Option<EntryId>,
    tab_revisions: Vec<(PlaylistId, u64)>,
    owner: Option<PlaylistId>,
}

impl PlayingTab {
    fn current(&self) -> Option<PlaylistId> {
        self.owner
    }

    fn refresh(&mut self, snapshot: &Snapshot) -> Option<PlaylistId> {
        let Some(entry) = snapshot
            .playhead
            .entry
            .filter(|_| snapshot.playhead.status != PlaybackStatus::Stopped)
        else {
            self.observed_entry = None;
            self.owner = None;
            self.tab_revisions.clear();
            return None;
        };
        let revisions = || snapshot.tabs.iter().map(|tab| (tab.id, tab.revision));
        if self.observed_entry == Some(entry) && revisions().eq(self.tab_revisions.iter().copied())
        {
            return self.owner;
        }
        self.observed_entry = Some(entry);
        self.tab_revisions.clear();
        self.tab_revisions.extend(revisions());
        let mut matching = snapshot
            .tabs
            .iter()
            .filter(|tab| tab.entries.iter().any(|item| item.id == entry));
        self.owner = match (matching.next(), matching.next()) {
            (Some(tab), None) => Some(tab.id),
            _ => None,
        };
        self.owner
    }
}

fn tab_scope(scope: u64) -> String {
    format!("ddb-tab-palette-{scope}")
}

fn stylesheet(scope: u64, palette: PlaylistTabsPalette) -> String {
    let PlaylistTabsPalette::Custom(colors) = palette else {
        return String::new();
    };
    let strip = format!(".{} .ddb-tabs", tab_scope(scope));
    let background = colors.background().canonical_hex();
    let selected_background = colors.selected_background().canonical_hex();
    let foreground = colors.foreground().canonical_hex();
    let selected_foreground = colors.selected_foreground().canonical_hex();
    let ordinary = format!("{strip} button.ddb-tab:not(.active):not(:disabled)");
    let active = format!("{strip} button.ddb-tab.active:not(:disabled)");
    let mut rules = format!(
        "{strip} {{ background-color: {background}; background-image: none; }}\n\
         {strip} > button.{ADD_TAB_CLASS}:not(:disabled) {{ color: {foreground}; background-color: {background}; background-image: none; }}\n\
         {ordinary} {{ color: {foreground}; background-color: {background}; background-image: none; }}\n\
         {ordinary} label {{ color: {foreground}; }}\n\
         {active} {{ color: {selected_foreground}; background-color: {selected_background}; background-image: none; }}\n\
         {active} label {{ color: {selected_foreground}; }}\n",
    );
    if let Some(playing) = colors.playing_foreground() {
        let color = playing.canonical_hex();
        let tab = format!("{strip} button.ddb-tab.{PLAYING_TAB_CLASS}:not(.active):not(:disabled)");
        rules.push_str(&format!("{tab}, {tab} label {{ color: {color}; }}\n"));
    }
    rules
}

#[derive(Clone)]
pub(super) struct TabPalette(Weak<TabScope>);

impl TabPalette {
    pub(super) fn mount(root: &gtk::Box) -> Self {
        let scope = Rc::new(TabScope::new(root));
        let state = Self(Rc::downgrade(&scope));
        let owner = RefCell::new(Some(scope));
        root.connect_destroy(move |_| drop(owner.borrow_mut().take()));
        state
    }

    pub(super) fn saved(&self, palette: PlaylistTabsPalette) {
        if let Some(scope) = self.0.upgrade() {
            scope.apply(palette);
        }
    }

    pub(super) fn playing_marker(&self) -> PlayingMarker {
        PlayingMarker {
            palette: self.clone(),
            tracker: None,
            version: None,
        }
    }

    fn has_playing_color(&self) -> bool {
        self.0
            .upgrade()
            .is_some_and(|scope| scope.current.get().has_playing_color())
    }
}

struct TabScope {
    id: u64,
    root: gtk::glib::WeakRef<gtk::Box>,
    current: Cell<PlaylistTabsPalette>,
    provider: gtk::CssProvider,
    display: gtk::gdk::Display,
}

impl TabScope {
    fn new(root: &gtk::Box) -> Self {
        let provider = gtk::CssProvider::new();
        let display = WidgetExt::display(root);
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
        );
        Self {
            id: NEXT_TABS_SCOPE.fetch_add(1, Ordering::Relaxed),
            root: root.downgrade(),
            current: Cell::default(),
            provider,
            display,
        }
    }

    fn apply(&self, palette: PlaylistTabsPalette) {
        if self.current.replace(palette) == palette {
            return;
        }
        let Some(root) = self.root.upgrade() else {
            return;
        };
        let class = tab_scope(self.id);
        let css = stylesheet(self.id, palette);
        self.provider.load_from_data(&css);
        if css.is_empty() {
            root.remove_css_class(&class);
        } else {
            root.add_css_class(&class);
        }
    }
}

impl Drop for TabScope {
    fn drop(&mut self) {
        if let Some(root) = self.root.upgrade() {
            root.remove_css_class(&tab_scope(self.id));
        }
        gtk::style_context_remove_provider_for_display(&self.display, &self.provider);
    }
}

/// Only paint classes on existing playlist tab buttons. The caller reconciles
/// descriptors separately; a palette change must not rebuild that strip.
pub(crate) struct PlayingMarker {
    palette: TabPalette,
    tracker: Option<PlayingTab>,
    version: Option<u64>,
}

impl PlayingMarker {
    pub(crate) fn refresh(
        &mut self,
        snapshot: &Snapshot,
        buttons: &gtk::Box,
        ids: impl IntoIterator<Item = PlaylistId>,
        buttons_replaced: bool,
    ) {
        let enabled = self.palette.has_playing_color();
        if self.version == Some(snapshot.version)
            && self.tracker.is_some() == enabled
            && !buttons_replaced
        {
            return;
        }
        self.version = Some(snapshot.version);
        let before = self.tracker.as_ref().and_then(PlayingTab::current);
        let owner = if enabled {
            self.tracker
                .get_or_insert_with(PlayingTab::default)
                .refresh(snapshot)
        } else {
            self.tracker = None;
            None
        };
        if before != owner || (buttons_replaced && owner.is_some()) {
            let children = std::iter::successors(buttons.first_child(), WidgetExt::next_sibling);
            for (id, button) in ids.into_iter().zip(children) {
                let mark = owner == Some(id);
                if button.has_css_class(PLAYING_TAB_CLASS) != mark {
                    if mark {
                        button.add_css_class(PLAYING_TAB_CLASS);
                    } else {
                        button.remove_css_class(PLAYING_TAB_CLASS);
                    }
                }
            }
        }
    }
}

pub(super) struct TabPaletteEditor {
    pub widget: gtk::Box,
    custom: gtk::CheckButton,
    background: gtk::ColorDialogButton,
    selected_background: gtk::ColorDialogButton,
    foreground: gtk::ColorDialogButton,
    selected_foreground: gtk::ColorDialogButton,
    use_playing: gtk::CheckButton,
    playing_foreground: gtk::ColorDialogButton,
    invalid_saved: Rc<Cell<bool>>,
    warning: gtk::Label,
}

impl TabPaletteEditor {
    pub(super) fn new(saved: PlaylistTabsPalette) -> Self {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 8);
        widget.append(&heading("Playlist tab colors"));
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let custom = gtk::CheckButton::with_label("Override playlist tab colors");
        let reset = gtk::Button::with_label("Use GTK theme");
        row.append(&custom);
        row.append(&reset);
        widget.append(&row);
        let invalid_saved = Rc::new(Cell::new(saved == PlaylistTabsPalette::InvalidSaved));
        let warning = note(
            "Saved tab colors are invalid. Use GTK theme to clear them, or choose new colors.",
        );
        warning.remove_css_class("dim-label");
        warning.add_css_class("warning");
        warning.set_visible(invalid_saved.get());
        widget.append(&warning);

        let active = matches!(saved, PlaylistTabsPalette::Custom(_));
        let colors = match saved {
            PlaylistTabsPalette::Custom(colors) => colors,
            PlaylistTabsPalette::ThemeDefault | PlaylistTabsPalette::InvalidSaved => {
                PlaylistTabColors {
                    background: PaletteColor::rgb(28, 39, 53),
                    selected_background: PaletteColor::rgb(38, 58, 82),
                    foreground: PaletteColor::rgb(226, 240, 246),
                    selected_foreground: PaletteColor::rgb(255, 249, 220),
                    playing_foreground: None,
                }
            }
        };
        let background = color_picker("Tab strip and inactive tab background", colors.background);
        let selected_background =
            color_picker("Selected tab background", colors.selected_background);
        let foreground = color_picker("Inactive tab text", colors.foreground);
        let selected_foreground = color_picker("Selected tab text", colors.selected_foreground);
        let playing_foreground = color_picker(
            "Playing tab text",
            colors
                .playing_foreground
                .unwrap_or(PaletteColor::rgb(255, 218, 100)),
        );
        let use_playing =
            gtk::CheckButton::with_label("Use a different text color for a playing inactive tab");
        use_playing.set_active(colors.playing_foreground.is_some());
        playing_foreground.set_sensitive(use_playing.is_active());

        let choices = gtk::Grid::builder()
            .column_spacing(16)
            .row_spacing(8)
            .build();
        for (row, title, picker) in [
            (0, "Tab strip and inactive tab background", &background),
            (1, "Selected tab background", &selected_background),
            (2, "Inactive tab text", &foreground),
            (3, "Selected tab text", &selected_foreground),
            (5, "Playing tab text", &playing_foreground),
        ] {
            let label = gtk::Label::builder().label(title).xalign(0.0).build();
            label.set_mnemonic_widget(Some(picker));
            choices.attach(&label, 0, row, 1, 1);
            choices.attach(picker, 1, row, 1, 1);
        }
        choices.attach(&use_playing, 0, 4, 2, 1);
        custom.set_active(active);
        choices.set_sensitive(active);
        widget.append(&choices);
        let weak_choices = choices.downgrade();
        custom.connect_toggled(move |toggle| {
            if let Some(choices) = weak_choices.upgrade() {
                choices.set_sensitive(toggle.is_active());
            }
        });
        let weak_playing = playing_foreground.downgrade();
        use_playing.connect_toggled(move |toggle| {
            if let Some(picker) = weak_playing.upgrade() {
                picker.set_sensitive(toggle.is_active());
            }
        });
        let weak_custom = custom.downgrade();
        let weak_warning = warning.downgrade();
        let reset_invalid = invalid_saved.clone();
        reset.connect_clicked(move |_| {
            reset_invalid.set(false);
            if let Some(custom) = weak_custom.upgrade() {
                custom.set_active(false);
            }
            if let Some(warning) = weak_warning.upgrade() {
                warning.set_visible(false);
            }
        });
        widget.append(&note(
            "Save to apply. A selected playing tab keeps the selected colors. Focus outlines still follow the GTK theme.",
        ));
        Self {
            widget,
            custom,
            background,
            selected_background,
            foreground,
            selected_foreground,
            use_playing,
            playing_foreground,
            invalid_saved,
            warning,
        }
    }

    pub(super) fn value(&self) -> Result<PlaylistTabsPalette, SelectionPaletteError> {
        if !self.custom.is_active() {
            return Ok(if self.invalid_saved.get() {
                PlaylistTabsPalette::InvalidSaved
            } else {
                PlaylistTabsPalette::ThemeDefault
            });
        }
        let read = |picker: &gtk::ColorDialogButton| PaletteColor::from_gdk(&picker.rgba());
        let playing = self
            .use_playing
            .is_active()
            .then(|| read(&self.playing_foreground))
            .transpose()?;
        PlaylistTabColors::new(
            read(&self.background)?,
            read(&self.selected_background)?,
            read(&self.foreground)?,
            read(&self.selected_foreground)?,
            playing,
        )
        .map(PlaylistTabsPalette::Custom)
    }

    pub(super) fn acknowledge(&self, saved: PlaylistTabsPalette) {
        if saved != PlaylistTabsPalette::InvalidSaved {
            self.invalid_saved.set(false);
            self.warning.set_visible(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_core::{Playhead, TabSnapshot};
    use ddb_plugin_api::{Entry, Track, TrackKey};
    use std::sync::Arc;

    #[test]
    fn tab_palette_is_opaque_and_validates_each_text_against_its_own_surface() {
        use SelectionPaletteError::{IncompleteTabs, LowContrastTabs, TransparentTabs};
        let parse = PlaylistTabsPalette::parse_group;
        assert_eq!(
            parse("", "", "", "", ""),
            Ok(PlaylistTabsPalette::ThemeDefault)
        );
        assert_eq!(
            parse("#1a102d", "", "#eeeeee", "#eeeeee", ""),
            Err(IncompleteTabs)
        );
        assert_eq!(
            parse("#1a102d", "#ffffff", "#eeeeee", "#20202080", ""),
            Err(TransparentTabs)
        );
        assert_eq!(
            parse("#1a102d", "#ffffff", "#eeeeee", "#eeeeee", ""),
            Err(LowContrastTabs)
        );
        assert_eq!(
            parse("#ffffff", "#1a102d", "#101010", "#eeeeee", "#ffee00"),
            Err(LowContrastTabs)
        );
        assert!(matches!(
            parse("#1a102d", "#ffffff", "#eeeeee", "#202020", ""),
            Ok(PlaylistTabsPalette::Custom(_))
        ));
        assert_eq!(
            parse("#1a102d", "#ffffff", "#eeeeee", "#202020", "#4a3a5d"),
            Err(LowContrastTabs)
        );
        let configured = parse("#1a102d", "#ffffff", "#eeeeee", "#202020", "#ffee00").unwrap();
        assert!(configured.has_playing_color());
    }

    #[test]
    fn tab_css_scopes_exact_labels_and_playing_never_overrides_selected() {
        let colors =
            PlaylistTabsPalette::parse_group("#1a102d", "#ffffff", "#eeeeee", "#202020", "#ffee00")
                .unwrap();
        let css = stylesheet(19, colors);
        let prefix = ".ddb-tab-palette-19 .ddb-tabs";
        assert!(css.lines().all(|line| line.starts_with(prefix)));
        assert!(css.contains(".ddb-tabs { background-color: #1a102d;"));
        assert!(css.contains("background-color: #ffffff;"));
        assert!(css.contains("button.ddb-tab.active:not(:disabled) label { color: #202020; }"));
        assert!(css.contains(
            "button.ddb-tab.ddb-tab-playing:not(.active):not(:disabled) label { color: #ffee00; }"
        ));
        assert!(css.contains("button.ddb-tab-add:not(:disabled) { color: #eeeeee;"));
        assert!(!css.contains("outline"), "keep native GTK focus indication");
        assert_ne!(css, stylesheet(20, colors));
        assert!(stylesheet(19, PlaylistTabsPalette::ThemeDefault).is_empty());
        assert!(stylesheet(19, PlaylistTabsPalette::InvalidSaved).is_empty());
    }

    #[test]
    fn playing_tab_resolves_only_the_observed_entry_not_an_active_duplicate() {
        let track = Arc::new(Track {
            key: TrackKey {
                uri: "/synthetic/twin.flac".into(),
                stream: None,
                range: Default::default(),
            },
            tags: Default::default(),
            sample_rate: Some(44_100),
            cue: None,
        });
        let occurrence = |id| Entry {
            id: EntryId(id),
            track: track.clone(),
        };
        let tab = |id, revision, entry: Entry| TabSnapshot {
            id: PlaylistId(id),
            revision,
            title: "Identical title".into(),
            selected: Arc::from([entry.id]),
            entries: Arc::from([entry]),
        };
        let mut state = Snapshot {
            playhead: Playhead {
                entry: Some(EntryId(7)),
                status: PlaybackStatus::Playing,
                ..Playhead::default()
            },
            active: Some(PlaylistId(2)),
            tabs: Arc::from([tab(1, 0, occurrence(7)), tab(2, 0, occurrence(8))]),
            ..Snapshot::default()
        };
        let mut tracker = PlayingTab::default();
        assert_eq!(tracker.refresh(&state), Some(PlaylistId(1)));
        assert_eq!(state.active, Some(PlaylistId(2)));
        assert_eq!(state.tabs[1].selected.as_ref(), &[EntryId(8)]);
        state.playhead.status = PlaybackStatus::Paused;
        state.playhead.position_frames = 100_000;
        assert_eq!(tracker.refresh(&state), Some(PlaylistId(1)));
        state.tabs = Arc::from([tab(1, 1, occurrence(8)), tab(2, 1, occurrence(7))]);
        assert_eq!(tracker.refresh(&state), Some(PlaylistId(2)));
        state.playhead.status = PlaybackStatus::Stopped;
        assert_eq!(tracker.refresh(&state), None);
        state.playhead.status = PlaybackStatus::Playing;
        state.tabs = Arc::from([tab(1, 2, occurrence(7)), tab(2, 2, occurrence(7))]);
        assert_eq!(
            tracker.refresh(&state),
            None,
            "do not guess on ambiguous ownership"
        );
        state.tabs = Arc::from([tab(1, 3, occurrence(3)), tab(2, 3, occurrence(8))]);
        assert_eq!(
            tracker.refresh(&state),
            None,
            "detached entry has no playing tab"
        );
    }
}
