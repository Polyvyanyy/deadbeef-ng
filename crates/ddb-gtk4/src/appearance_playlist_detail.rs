//! Optional playlist heading text and native keyboard focus outline colors.
use super::{
    color_picker,
    palette::{PaletteColor, SelectionPaletteError},
};
use crate::preferences::{heading, note};
use gtk::prelude::*;
use std::{
    cell::Cell,
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_DETAIL_SCOPE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PlaylistDetailColor {
    #[default]
    ThemeDefault,
    InvalidSaved,
    Custom(PaletteColor),
}

impl PlaylistDetailColor {
    pub fn parse_saved(value: &str) -> Self {
        match PaletteColor::parse_optional(value) {
            Ok(None) => Self::ThemeDefault,
            Ok(Some(color)) if color.is_opaque() => Self::Custom(color),
            _ => Self::InvalidSaved,
        }
    }

    pub fn validate(self) -> Result<Self, SelectionPaletteError> {
        if matches!(self, Self::Custom(color) if !color.is_opaque()) {
            return Err(SelectionPaletteError::TransparentPlaylistDetail);
        }
        Ok(self)
    }

    fn opaque(self) -> Option<PaletteColor> {
        match self {
            Self::Custom(color) if color.is_opaque() => Some(color),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PlaylistDetailPalette {
    pub group_text: PlaylistDetailColor,
    pub column_text: PlaylistDetailColor,
    pub cursor: PlaylistDetailColor,
}

impl PlaylistDetailPalette {
    pub fn parse_saved(group_text: &str, column_text: &str, cursor: &str) -> Self {
        Self {
            group_text: PlaylistDetailColor::parse_saved(group_text),
            column_text: PlaylistDetailColor::parse_saved(column_text),
            cursor: PlaylistDetailColor::parse_saved(cursor),
        }
    }

    pub fn validate(self) -> Result<Self, SelectionPaletteError> {
        for color in [self.group_text, self.column_text, self.cursor] {
            color.validate()?;
        }
        Ok(self)
    }
}

fn scoped_stylesheet(root_class: &str, palette: PlaylistDetailPalette) -> String {
    let mut rules = String::new();
    if let Some(color) = palette.group_text.opaque() {
        rules.push_str(&format!(
            ".{root_class} .ddb-playlist label.ddb-playlist-group:not(:disabled) {{ color: {}; }}\n",
            color.canonical_hex(),
        ));
    }
    if let Some(color) = palette.column_text.opaque() {
        rules.push_str(&format!(
            ".{root_class} .ddb-playlist-header label.heading:not(:disabled) {{ color: {}; }}\n",
            color.canonical_hex(),
        ));
    }
    if let Some(color) = palette.cursor.opaque() {
        // ListView already marks only track rows as activatable. GTK's focus
        // state, not a selected bit or a cached item, identifies the cursor.
        // A negative offset keeps the outline inside the virtual row bounds.
        rules.push_str(&format!(
            ".{root_class} .ddb-playlist > row.activatable:focus:focus-visible:not(:disabled) {{ outline: 2px solid {}; outline-offset: -2px; }}\n",
            color.canonical_hex(),
        ));
    }
    rules
}

pub(super) fn attach_playlist_detail(root: &gtk::Box, palette: PlaylistDetailPalette) {
    if [palette.group_text, palette.column_text, palette.cursor]
        .into_iter()
        .all(|color| color.opaque().is_none())
    {
        return;
    }
    let scope = NEXT_DETAIL_SCOPE.fetch_add(1, Ordering::Relaxed);
    let class = format!("ddb-playlist-detail-{scope}");
    let provider = gtk::CssProvider::new();
    provider.load_from_data(&scoped_stylesheet(&class, palette));
    let display = WidgetExt::display(root);
    root.add_css_class(&class);
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
    );
    root.connect_destroy(move |root| {
        root.remove_css_class(&class);
        gtk::style_context_remove_provider_for_display(&display, &provider);
    });
}

pub(super) struct PlaylistDetailEditor {
    pub widget: gtk::Box,
    group_text: DetailChoice,
    column_text: DetailChoice,
    cursor: DetailChoice,
}

impl PlaylistDetailEditor {
    pub(super) fn new(settings: PlaylistDetailPalette) -> Self {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 8);
        widget.append(&heading("Playlist headings and keyboard cursor"));
        let group_text = DetailChoice::new(
            &widget,
            "Group heading text",
            settings.group_text,
            PaletteColor::rgb(37, 133, 158),
        );
        let column_text = DetailChoice::new(
            &widget,
            "Column heading text",
            settings.column_text,
            PaletteColor::rgb(41, 130, 186),
        );
        let cursor = DetailChoice::new(
            &widget,
            "Keyboard cursor outline",
            settings.cursor,
            PaletteColor::rgb(211, 141, 18),
        );
        widget.append(&note(
            "Save and restart to apply. The keyboard cursor appears only on the focused playlist track. Choose colors that stand out against your GTK theme.",
        ));
        Self {
            widget,
            group_text,
            column_text,
            cursor,
        }
    }

    pub(super) fn value(&self) -> Result<PlaylistDetailPalette, SelectionPaletteError> {
        PlaylistDetailPalette {
            group_text: self.group_text.value()?,
            column_text: self.column_text.value()?,
            cursor: self.cursor.value()?,
        }
        .validate()
    }

    pub(super) fn acknowledge(&self, saved: PlaylistDetailPalette) {
        self.group_text.acknowledge(saved.group_text);
        self.column_text.acknowledge(saved.column_text);
        self.cursor.acknowledge(saved.cursor);
    }
}

struct DetailChoice {
    enabled: gtk::CheckButton,
    picker: gtk::ColorDialogButton,
    invalid_saved: Rc<Cell<bool>>,
    warning: gtk::Label,
}

impl DetailChoice {
    fn new(
        parent: &gtk::Box,
        role: &str,
        saved: PlaylistDetailColor,
        initial: PaletteColor,
    ) -> Self {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let enabled = gtk::CheckButton::with_label(role);
        let picker = color_picker(role, saved.opaque().unwrap_or(initial));
        picker.update_property(&[gtk::accessible::Property::Label(role)]);
        enabled.set_active(saved.opaque().is_some());
        picker.set_sensitive(enabled.is_active());
        let reset = gtk::Button::with_label("Use GTK theme");
        let reset_label = format!("Use GTK theme for {role}");
        reset.update_property(&[gtk::accessible::Property::Label(&reset_label)]);
        row.append(&enabled);
        row.append(&picker);
        row.append(&reset);
        parent.append(&row);
        let invalid_saved = Rc::new(Cell::new(saved == PlaylistDetailColor::InvalidSaved));
        let warning = note(&format!(
            "Saved color for {role} is invalid. Use GTK theme or choose a new color."
        ));
        warning.remove_css_class("dim-label");
        warning.add_css_class("warning");
        warning.set_visible(invalid_saved.get());
        parent.append(&warning);
        let weak_picker = picker.downgrade();
        enabled.connect_toggled(move |enabled| {
            if let Some(picker) = weak_picker.upgrade() {
                picker.set_sensitive(enabled.is_active());
            }
        });
        let weak_enabled = enabled.downgrade();
        let weak_warning = warning.downgrade();
        let reset_invalid = invalid_saved.clone();
        reset.connect_clicked(move |_| {
            reset_invalid.set(false);
            if let Some(enabled) = weak_enabled.upgrade() {
                enabled.set_active(false);
            }
            if let Some(warning) = weak_warning.upgrade() {
                warning.set_visible(false);
            }
        });
        Self {
            enabled,
            picker,
            invalid_saved,
            warning,
        }
    }

    fn value(&self) -> Result<PlaylistDetailColor, SelectionPaletteError> {
        if self.enabled.is_active() {
            return PlaylistDetailColor::Custom(PaletteColor::from_gdk(&self.picker.rgba())?)
                .validate();
        }
        if self.invalid_saved.get() {
            Ok(PlaylistDetailColor::InvalidSaved)
        } else {
            Ok(PlaylistDetailColor::ThemeDefault)
        }
    }

    fn acknowledge(&self, saved: PlaylistDetailColor) {
        if saved != PlaylistDetailColor::InvalidSaved {
            self.invalid_saved.set(false);
            self.warning.set_visible(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlist_detail_keeps_healthy_colors_independent_of_a_malformed_slot() {
        use PlaylistDetailColor::{Custom, InvalidSaved, ThemeDefault};
        assert_eq!(
            PlaylistDetailPalette::parse_saved("", "", ""),
            PlaylistDetailPalette::default()
        );
        let mixed = PlaylistDetailPalette::parse_saved(" #071ba9ff ", "#00ff0066", "");
        assert_eq!(mixed.group_text, Custom(PaletteColor::rgb(7, 27, 169)));
        assert_eq!(mixed.column_text, InvalidSaved);
        assert_eq!(mixed.cursor, ThemeDefault);
        assert_eq!(mixed.validate(), Ok(mixed));
        let transparent = PaletteColor::parse_optional("#00ff0066").unwrap().unwrap();
        assert_eq!(
            Custom(transparent).validate(),
            Err(SelectionPaletteError::TransparentPlaylistDetail)
        );
        assert_eq!(
            PlaylistDetailColor::parse_saved("red; background-color: #eeeeee"),
            InvalidSaved
        );
    }

    #[test]
    fn playlist_detail_css_only_styles_exact_headings_and_the_native_focus_outline() {
        let palette = PlaylistDetailPalette::parse_saved("#20cfe0", "#ffcdeb", "#de7011");
        let rules = scoped_stylesheet("ddb-playlist-detail-3", palette);
        assert_eq!(rules.lines().count(), 3);
        assert!(rules
            .lines()
            .all(|rule| rule.starts_with(".ddb-playlist-detail-3 ")));
        assert!(rules
            .contains(".ddb-playlist label.ddb-playlist-group:not(:disabled) { color: #20cfe0; }"));
        assert!(
            rules.contains(".ddb-playlist-header label.heading:not(:disabled) { color: #ffcdeb; }")
        );
        assert!(rules.contains(".ddb-playlist > row.activatable:focus:focus-visible:not(:disabled) { outline: 2px solid #de7011; outline-offset: -2px; }"));
        assert!(!rules.contains(":selected") && !rules.contains("background"));
        assert!(
            scoped_stylesheet("ddb-playlist-detail-3", PlaylistDetailPalette::default()).is_empty()
        );
        assert!(scoped_stylesheet(
            "ddb-playlist-detail-3",
            PlaylistDetailPalette::parse_saved("invalid", "", "#00000080")
        )
        .is_empty());
    }
}
