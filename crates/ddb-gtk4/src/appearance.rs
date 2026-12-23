//! Appearance settings that affect the player, not the desktop theme.
use crate::{
    files::{AppearanceSettings, PlaylistDensity, UiAccentColor, UiThemePalette},
    live_visual::LivePaint,
    playlist::PlaybackTextPalette,
    preferences::{heading, note, page, pref_card},
};
use gtk::prelude::*;

#[path = "appearance_palette.rs"]
pub(crate) mod palette;
#[path = "appearance_playlist_detail.rs"]
pub(crate) mod playlist_detail;
#[path = "appearance_tabs.rs"]
pub(crate) mod tabs_palette;
use palette::{
    BarsSurface, LiveBars, PaletteColor, PlaybackBarColors, PlaybackBarsPalette,
    PlaylistPaletteScope, PlaylistRowColors, PlaylistRowsPalette, PlaylistSelectionPalette,
    SelectionColors, SelectionPaletteError, VisualizationColor, VisualizationPalette,
};
use playlist_detail::PlaylistDetailEditor;
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};
use tabs_palette::{PlayingMarker, TabPalette, TabPaletteEditor};

const DENSITIES: [PlaylistDensity; 3] = [
    PlaylistDensity::Compact,
    PlaylistDensity::Normal,
    PlaylistDensity::Relaxed,
];

/// Apply only row geometry and theme shading to the existing player subtree.
fn decorate_rows(root: &gtk::Box, settings: AppearanceSettings) {
    for (class, enabled) in [
        (
            "ddb-compact",
            settings.playlist_density == PlaylistDensity::Compact,
        ),
        (
            "ddb-relaxed",
            settings.playlist_density == PlaylistDensity::Relaxed,
        ),
        ("ddb-alternating", settings.alternating_rows),
    ] {
        if root.has_css_class(class) != enabled {
            if enabled {
                root.add_css_class(class);
            } else {
                root.remove_css_class(class);
            }
        }
    }
}

/// A confirmed Preferences save restyles existing panes; it never owns a pane.
#[derive(Clone)]
pub(crate) struct Runtime {
    root: gtk::glib::WeakRef<gtk::Box>,
    colors: Weak<RefCell<Option<PlaylistPaletteScope>>>,
    text: PlaybackTextPalette,
    bars: LiveBars,
    tabs: TabPalette,
    visual: LivePaint,
}

impl Runtime {
    pub(crate) fn text_palette(&self) -> PlaybackTextPalette {
        self.text.clone()
    }

    pub(crate) fn bars(&self) -> LiveBars {
        self.bars.clone()
    }

    pub(crate) fn playing_tab_marker(&self) -> PlayingMarker {
        self.tabs.playing_marker()
    }

    pub(crate) fn visual(&self) -> LivePaint {
        self.visual.clone()
    }

    pub(crate) fn saved(&self, settings: AppearanceSettings) {
        let (Some(root), Some(colors)) = (self.root.upgrade(), self.colors.upgrade()) else {
            return;
        };
        decorate_rows(&root, settings);
        self.bars.saved(settings.bar_palette);
        self.tabs.saved(settings.tab_palette);
        self.visual.saved(settings.visualization_palette);
        let colors = colors.borrow();
        if let Some(scope) = colors.as_ref() {
            scope.apply((
                settings.selection_palette,
                settings.row_palette,
                settings.playlist_detail_palette,
            ));
            // CSS does not override explicit Pango Title Formatting spans.
            // Publish the same policy to already-bound and future row labels.
            self.text.saved(settings);
        }
    }
}

pub(crate) fn decorate(root: &gtk::Box, settings: AppearanceSettings) -> Runtime {
    let colors = Rc::new(RefCell::new(Some(PlaylistPaletteScope::new(root))));
    let runtime = Runtime {
        root: root.downgrade(),
        colors: Rc::downgrade(&colors),
        text: PlaybackTextPalette::default(),
        bars: LiveBars::new(settings.bar_palette),
        tabs: TabPalette::mount(root),
        visual: LivePaint::new(settings.visualization_palette),
    };
    root.connect_destroy(move |_| {
        // Release the root-scoped provider without keeping the widget alive.
        drop(colors.borrow_mut().take());
    });
    runtime.saved(settings);
    runtime.bars.mount(root, BarsSurface::Transport);
    runtime
}

pub(crate) struct AppearancePage {
    pub widget: gtk::Box,
    density: gtk::DropDown,
    alternating_rows: gtk::CheckButton,
    selection_palette: SelectionPaletteEditor,
    rows_palette: RowsPaletteEditor,
    playlist_detail: PlaylistDetailEditor,
    bars_palette: BarsPaletteEditor,
    visualization: VisualizationPaletteEditor,
    tab_palette: TabPaletteEditor,
}

fn theme_card(
    title: &str,
    preview_class: &str,
    key: &'static str,
    active_key: &str,
    win: &gtk::ApplicationWindow,
) -> gtk::Button {
    let box_ = gtk::Box::new(gtk::Orientation::Vertical, 6);
    box_.set_halign(gtk::Align::Center);
    let preview = gtk::Box::new(gtk::Orientation::Vertical, 0);
    preview.add_css_class(preview_class);
    preview.set_overflow(gtk::Overflow::Hidden);
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    bar.add_css_class("ddb-theme-preview-bar");
    let pill = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    pill.add_css_class("ddb-theme-preview-pill");
    pill.set_halign(gtk::Align::Start);
    pill.set_valign(gtk::Align::End);
    pill.set_vexpand(true);
    preview.append(&bar);
    preview.append(&pill);
    let lbl = gtk::Label::new(Some(title));
    lbl.set_halign(gtk::Align::Center);
    box_.append(&preview);
    box_.append(&lbl);
    let btn = gtk::Button::builder().child(&box_).hexpand(true).build();
    btn.add_css_class("ddb-theme-card");
    if active_key == key {
        btn.add_css_class("active");
    }
    let weak = win.downgrade();
    btn.connect_clicked(move |_| {
        if let Some(w) = weak.upgrade() {
            let _ = gtk::prelude::WidgetExt::activate_action(
                &w,
                "win.set-adwaita-scheme",
                Some(&key.to_variant()),
            );
        }
    });
    btn
}

fn adwaita_appearance_section(widget: &gtk::Box, win: &gtk::ApplicationWindow) {
    let (group, card) = pref_card(
        "Style & Color Scheme",
        Some("Choose GNOME Adwaita appearance and interface mode"),
    );
    let active_scheme = crate::modern_ui::current_scheme_key(win);
    let cards_row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    cards_row.set_homogeneous(true);
    let auto_btn = theme_card("System", "ddb-theme-preview-auto", "auto", &active_scheme, win);
    let light_btn = theme_card("Light", "ddb-theme-preview-light", "light", &active_scheme, win);
    let dark_btn = theme_card("Dark", "ddb-theme-preview-dark", "dark", &active_scheme, win);
    let btns = [
        ("auto", auto_btn.clone()),
        ("light", light_btn.clone()),
        ("dark", dark_btn.clone()),
    ];
    for (key, b) in &btns {
        let all = btns.clone();
        let target_key = *key;
        b.connect_clicked(move |_| {
            for (k, other) in &all {
                if *k == target_key {
                    other.add_css_class("active");
                } else {
                    other.remove_css_class("active");
                }
            }
        });
        cards_row.append(b);
    }
    card.append(&cards_row);

    let palette_sep = gtk::Separator::new(gtk::Orientation::Horizontal);
    palette_sep.set_margin_top(6);
    palette_sep.set_margin_bottom(2);
    card.append(&palette_sep);

    let active_palette = crate::modern_ui::current_palette_key(win);
    let palette_row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    palette_row.add_css_class("ddb-pref-row");
    let palette_text = gtk::Box::new(gtk::Orientation::Vertical, 2);
    palette_text.set_hexpand(true);
    let palette_title = gtk::Label::builder()
        .label("Color Palette")
        .xalign(0.0)
        .build();
    let palette_sub = note("DeaDBeeF studio, native GNOME Adwaita, or tactile LED Matrix");
    palette_text.append(&palette_title);
    palette_text.append(&palette_sub);

    let palette_toggle = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    palette_toggle.add_css_class("linked");
    palette_toggle.set_valign(gtk::Align::Center);
    let ddb_btn = gtk::ToggleButton::with_label(UiThemePalette::DeaDBeeF.label());
    let gnome_btn = gtk::ToggleButton::with_label(UiThemePalette::Gnome.label());
    let matrix_btn = gtk::ToggleButton::with_label(UiThemePalette::LedMatrix.label());
    gnome_btn.set_group(Some(&ddb_btn));
    matrix_btn.set_group(Some(&ddb_btn));
    match UiThemePalette::from_key(&active_palette) {
        UiThemePalette::Gnome => gnome_btn.set_active(true),
        UiThemePalette::LedMatrix => matrix_btn.set_active(true),
        UiThemePalette::DeaDBeeF => ddb_btn.set_active(true),
    }
    for (palette, btn) in [
        (UiThemePalette::DeaDBeeF, &ddb_btn),
        (UiThemePalette::Gnome, &gnome_btn),
        (UiThemePalette::LedMatrix, &matrix_btn),
    ] {
        let weak = win.downgrade();
        btn.connect_toggled(move |b| {
            if !b.is_active() {
                return;
            }
            if let Some(w) = weak.upgrade() {
                let _ = gtk::prelude::WidgetExt::activate_action(
                    &w,
                    "win.set-adwaita-palette",
                    Some(&palette.as_key().to_variant()),
                );
            }
        });
    }
    palette_toggle.append(&ddb_btn);
    palette_toggle.append(&gnome_btn);
    palette_toggle.append(&matrix_btn);
    palette_row.append(&palette_text);
    palette_row.append(&palette_toggle);
    card.append(&palette_row);

    let accent_sep = gtk::Separator::new(gtk::Orientation::Horizontal);
    accent_sep.set_margin_top(6);
    accent_sep.set_margin_bottom(2);
    card.append(&accent_sep);

    let active_accent = crate::modern_ui::current_accent_key(win);
    let accent_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
    accent_box.set_margin_top(2);
    accent_box.set_margin_bottom(2);

    let accent_header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let accent_title = gtk::Label::builder()
        .label("Accent Color")
        .xalign(0.0)
        .hexpand(true)
        .build();
    let current_accent_label = gtk::Label::builder()
        .label(UiAccentColor::from_key(&active_accent).label())
        .xalign(1.0)
        .build();
    current_accent_label.add_css_class("dim-label");
    accent_header.append(&accent_title);
    accent_header.append(&current_accent_label);
    accent_box.append(&accent_header);

    let swatch_row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    swatch_row.set_halign(gtk::Align::Center);
    swatch_row.add_css_class("ddb-accent-row");

    let mut swatches: Vec<(UiAccentColor, gtk::Button)> = Vec::with_capacity(UiAccentColor::ALL.len());
    for color in UiAccentColor::ALL {
        if color == UiAccentColor::Blue {
            let vsep = gtk::Separator::new(gtk::Orientation::Vertical);
            vsep.set_margin_top(6);
            vsep.set_margin_bottom(6);
            vsep.set_margin_start(4);
            vsep.set_margin_end(4);
            swatch_row.append(&vsep);
        }
        let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        dot.add_css_class("ddb-accent-dot");
        let tip = if color == UiAccentColor::System {
            "System (Default)"
        } else {
            color.label()
        };
        let btn = gtk::Button::builder()
            .child(&dot)
            .tooltip_text(tip)
            .build();
        btn.add_css_class("ddb-accent-swatch");
        btn.add_css_class(&format!("ddb-accent-{}", color.as_key()));
        btn.update_property(&[gtk::accessible::Property::Label(&format!(
            "Accent color: {}",
            color.label()
        ))]);
        if active_accent == color.as_key() {
            btn.add_css_class("active");
        }
        swatch_row.append(&btn);
        swatches.push((color, btn));
    }

    for (color, btn) in &swatches {
        let all = swatches.clone();
        let target = *color;
        let weak = win.downgrade();
        let lbl = current_accent_label.clone();
        btn.connect_clicked(move |_| {
            for (c, other) in &all {
                if *c == target {
                    other.add_css_class("active");
                } else {
                    other.remove_css_class("active");
                }
            }
            lbl.set_label(target.label());
            if let Some(w) = weak.upgrade() {
                let _ = gtk::prelude::WidgetExt::activate_action(
                    &w,
                    "win.set-adwaita-accent",
                    Some(&target.as_key().to_variant()),
                );
            }
        });
    }
    accent_box.append(&swatch_row);
    card.append(&accent_box);

    let sep = gtk::Separator::new(gtk::Orientation::Horizontal);
    sep.set_margin_top(6);
    sep.set_margin_bottom(2);
    card.append(&sep);

    let mode_row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    mode_row.add_css_class("ddb-pref-row");
    let text_col = gtk::Box::new(gtk::Orientation::Vertical, 2);
    text_col.set_hexpand(true);
    let title = gtk::Label::builder()
        .label("Modern GNOME Adwaita UI")
        .xalign(0.0)
        .build();
    let sub = note("Use the modern sidebar, header bar and bottom player bar");
    text_col.append(&title);
    text_col.append(&sub);
    let is_modern = win
        .lookup_action("toggle-modern-ui")
        .and_then(|a| a.state())
        .and_then(|v| v.get::<bool>())
        .unwrap_or(true);
    let switch = gtk::Switch::builder()
        .active(is_modern)
        .valign(gtk::Align::Center)
        .build();
    let weak = win.downgrade();
    switch.connect_state_set(move |_, active| {
        if let Some(w) = weak.upgrade() {
            let cur = w
                .lookup_action("toggle-modern-ui")
                .and_then(|a| a.state())
                .and_then(|v| v.get::<bool>())
                .unwrap_or(true);
            if cur != active {
                let _ = gtk::prelude::WidgetExt::activate_action(
                    &w,
                    "win.toggle-modern-ui",
                    None,
                );
            }
        }
        gtk::glib::Propagation::Proceed
    });
    mode_row.append(&text_col);
    mode_row.append(&switch);
    card.append(&mode_row);
    widget.append(&group);
}

impl AppearancePage {
    #[allow(dead_code)]
    pub(crate) fn new(saved: AppearanceSettings) -> Self {
        Self::new_with_window(saved, None)
    }

    pub(crate) fn new_with_window(
        saved: AppearanceSettings,
        main_window: Option<&gtk::ApplicationWindow>,
    ) -> Self {
        let widget = page();
        if let Some(win) = main_window {
            adwaita_appearance_section(&widget, win);
        }
        let (pl_group, pl_card) = pref_card(
            "Playlist appearance",
            Some("Row density, theme shading and custom color palettes"),
        );
        let density = gtk::DropDown::from_strings(&["Compact", "Normal", "Relaxed"]);
        density.set_selected(
            DENSITIES
                .iter()
                .position(|value| *value == saved.playlist_density)
                .unwrap_or(1) as u32,
        );
        let label = gtk::Label::builder()
            .label("Playlist row spacing")
            .xalign(0.0)
            .hexpand(true)
            .build();
        label.set_mnemonic_widget(Some(&density));
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        row.add_css_class("ddb-pref-row");
        row.append(&label);
        row.append(&density);
        pl_card.append(&row);
        pl_card.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let alternating_rows = gtk::CheckButton::with_label("Shade alternating playlist rows");
        alternating_rows.set_active(saved.alternating_rows);
        pl_card.append(&alternating_rows);
        pl_card.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        pl_card.append(&note(
            "Save to apply playlist spacing and theme shading to the open player. Custom even and odd row colors take precedence over theme shading.",
        ));
        widget.append(&pl_group);

        let selection_palette = SelectionPaletteEditor::new(saved.selection_palette);
        let rows_palette = RowsPaletteEditor::new(saved.row_palette);
        let playlist_detail = PlaylistDetailEditor::new(saved.playlist_detail_palette);
        let bars_palette = BarsPaletteEditor::new(saved.bar_palette);
        let visualization = VisualizationPaletteEditor::new(saved.visualization_palette);
        let tab_palette = TabPaletteEditor::new(saved.tab_palette);
        for panel in [
            &selection_palette.widget,
            &rows_palette.widget,
            &playlist_detail.widget,
            &bars_palette.widget,
            &visualization.widget,
            &tab_palette.widget,
        ] {
            let card = gtk::Box::new(gtk::Orientation::Vertical, 6);
            card.add_css_class("ddb-pref-card");
            card.append(panel);
            widget.append(&card);
        }
        Self {
            widget,
            density,
            alternating_rows,
            selection_palette,
            rows_palette,
            playlist_detail,
            bars_palette,
            visualization,
            tab_palette,
        }
    }

    pub(crate) fn values(&self) -> Result<AppearanceSettings, SelectionPaletteError> {
        Ok(AppearanceSettings {
            playlist_density: DENSITIES
                .get(self.density.selected() as usize)
                .copied()
                .unwrap_or_default(),
            alternating_rows: self.alternating_rows.is_active(),
            selection_palette: self.selection_palette.value()?,
            row_palette: self.rows_palette.value()?,
            playlist_detail_palette: self.playlist_detail.value()?,
            bar_palette: self.bars_palette.value()?,
            visualization_palette: self.visualization.value()?,
            tab_palette: self.tab_palette.value()?,
        })
    }

    pub(crate) fn acknowledge_palettes(&self, saved: AppearanceSettings) {
        if saved.selection_palette != PlaylistSelectionPalette::InvalidSaved {
            self.selection_palette.invalid_saved.set(false);
            self.selection_palette.warning.set_visible(false);
        }
        if saved.row_palette != PlaylistRowsPalette::InvalidSaved {
            self.rows_palette.invalid_saved.set(false);
            self.rows_palette.warning.set_visible(false);
        }
        if saved.bar_palette != PlaybackBarsPalette::InvalidSaved {
            self.bars_palette.invalid_saved.set(false);
            self.bars_palette.warning.set_visible(false);
        }
        self.playlist_detail
            .acknowledge(saved.playlist_detail_palette);
        self.visualization.acknowledge(saved.visualization_palette);
        self.tab_palette.acknowledge(saved.tab_palette);
    }
}

fn color_picker(title: &str, initial: PaletteColor) -> gtk::ColorDialogButton {
    let dialog = gtk::ColorDialog::new();
    dialog.set_title(title);
    dialog.set_modal(true);
    dialog.set_with_alpha(false);
    let button = gtk::ColorDialogButton::new(Some(dialog));
    button.set_rgba(&initial.gdk());
    button
}

/// Typed draft. Choosing a color never changes the running player.
struct SelectionPaletteEditor {
    widget: gtk::Box,
    custom: gtk::CheckButton,
    foreground: gtk::ColorDialogButton,
    background: gtk::ColorDialogButton,
    invalid_saved: Rc<Cell<bool>>,
    warning: gtk::Label,
}

impl SelectionPaletteEditor {
    fn new(saved: PlaylistSelectionPalette) -> Self {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 8);
        widget.append(&heading("Playlist selection colors"));
        let custom = gtk::CheckButton::with_label("Override selected-row colors");
        let controls = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let reset = gtk::Button::with_label("Use GTK theme");
        let invalid_saved = Rc::new(Cell::new(saved == PlaylistSelectionPalette::InvalidSaved));
        let warning = note("Saved selected-row colors are invalid. Use GTK theme to clear them, or choose a new pair.");
        warning.remove_css_class("dim-label");
        warning.add_css_class("warning");
        warning.set_visible(invalid_saved.get());
        let weak_custom = custom.downgrade();
        let weak_warning = warning.downgrade();
        let invalid_for_reset = invalid_saved.clone();
        reset.connect_clicked(move |_| {
            invalid_for_reset.set(false);
            if let Some(custom) = weak_custom.upgrade() {
                custom.set_active(false);
            }
            if let Some(warning) = weak_warning.upgrade() {
                warning.set_visible(false);
            }
        });
        controls.append(&custom);
        controls.append(&reset);
        widget.append(&controls);
        widget.append(&warning);
        let (active, foreground, background) = match saved {
            PlaylistSelectionPalette::ThemeDefault | PlaylistSelectionPalette::InvalidSaved => (
                false,
                PaletteColor::rgb(255, 255, 255),
                PaletteColor::rgb(24, 42, 77),
            ),
            PlaylistSelectionPalette::Custom(colors) => {
                (true, colors.foreground(), colors.background())
            }
        };
        custom.set_active(active);
        let foreground = color_picker("Selected-row text color", foreground);
        let background = color_picker("Selected-row background color", background);
        let choices = gtk::Grid::builder()
            .column_spacing(16)
            .row_spacing(8)
            .build();
        for (index, text, button) in [
            (0, "Selected-row text color", &foreground),
            (1, "Selected-row background color", &background),
        ] {
            let label = gtk::Label::builder().label(text).xalign(0.0).build();
            label.set_mnemonic_widget(Some(button));
            choices.attach(&label, 0, index, 1, 1);
            choices.attach(button, 1, index, 1, 1);
        }
        choices.set_sensitive(active);
        widget.append(&choices);
        let weak = choices.downgrade();
        custom.connect_toggled(move |toggle| {
            if let Some(choices) = weak.upgrade() {
                choices.set_sensitive(toggle.is_active());
            }
        });
        widget.append(&note(
            "Save to apply. Turn this off to use the GTK theme. Custom text and background must contrast clearly.",
        ));
        Self {
            widget,
            custom,
            foreground,
            background,
            invalid_saved,
            warning,
        }
    }

    fn value(&self) -> Result<PlaylistSelectionPalette, SelectionPaletteError> {
        if !self.custom.is_active() {
            return Ok(if self.invalid_saved.get() {
                PlaylistSelectionPalette::InvalidSaved
            } else {
                PlaylistSelectionPalette::ThemeDefault
            });
        }
        let foreground = PaletteColor::from_gdk(&self.foreground.rgba())?;
        let background = PaletteColor::from_gdk(&self.background.rgba())?;
        SelectionColors::new(foreground, background).map(PlaylistSelectionPalette::Custom)
    }
}

struct RowsPaletteEditor {
    widget: gtk::Box,
    custom: gtk::CheckButton,
    even: gtk::ColorDialogButton,
    odd: gtk::ColorDialogButton,
    foreground: gtk::ColorDialogButton,
    use_playing: gtk::CheckButton,
    playing: gtk::ColorDialogButton,
    invalid_saved: Rc<Cell<bool>>,
    warning: gtk::Label,
}

impl RowsPaletteEditor {
    fn new(saved: PlaylistRowsPalette) -> Self {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 8);
        widget.append(&heading("Unselected playlist row colors"));
        let controls = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let custom = gtk::CheckButton::with_label("Override unselected-row colors");
        let reset = gtk::Button::with_label("Use GTK theme");
        controls.append(&custom);
        controls.append(&reset);
        widget.append(&controls);

        let invalid_saved = Rc::new(Cell::new(saved == PlaylistRowsPalette::InvalidSaved));
        let warning = note("Saved unselected-row colors are invalid. Use GTK theme to clear them, or choose new colors.");
        warning.remove_css_class("dim-label");
        warning.add_css_class("warning");
        warning.set_visible(invalid_saved.get());
        widget.append(&warning);
        let (active, even, odd, foreground, playing) = match saved {
            PlaylistRowsPalette::ThemeDefault | PlaylistRowsPalette::InvalidSaved => (
                false,
                PaletteColor::rgb(24, 25, 28),
                PaletteColor::rgb(37, 38, 42),
                PaletteColor::rgb(244, 244, 244),
                None,
            ),
            PlaylistRowsPalette::Custom(colors) => (
                true,
                colors.even_background(),
                colors.odd_background(),
                colors.foreground(),
                colors.playing_foreground(),
            ),
        };
        let even = color_picker("Even track row background", even);
        let odd = color_picker("Odd track row background", odd);
        let foreground = color_picker("Unselected track text", foreground);
        let playing_color = color_picker(
            "Current track text",
            playing.unwrap_or(PaletteColor::rgb(255, 230, 110)),
        );
        let use_playing = gtk::CheckButton::with_label("Use a different current-track text color");
        use_playing.set_active(playing.is_some());
        playing_color.set_sensitive(playing.is_some());
        let grid = gtk::Grid::builder()
            .column_spacing(16)
            .row_spacing(8)
            .build();
        for (row, text, button) in [
            (0, "Even track row background", &even),
            (1, "Odd track row background", &odd),
            (2, "Unselected track text", &foreground),
            (4, "Current track text", &playing_color),
        ] {
            let label = gtk::Label::builder().label(text).xalign(0.0).build();
            label.set_mnemonic_widget(Some(button));
            grid.attach(&label, 0, row, 1, 1);
            grid.attach(button, 1, row, 1, 1);
        }
        grid.attach(&use_playing, 0, 3, 2, 1);
        grid.set_sensitive(active);
        custom.set_active(active);
        widget.append(&grid);

        let weak_grid = grid.downgrade();
        custom.connect_toggled(move |toggle| {
            if let Some(grid) = weak_grid.upgrade() {
                grid.set_sensitive(toggle.is_active());
            }
        });
        let weak_playing = playing_color.downgrade();
        use_playing.connect_toggled(move |toggle| {
            if let Some(picker) = weak_playing.upgrade() {
                picker.set_sensitive(toggle.is_active());
            }
        });
        let weak_custom = custom.downgrade();
        let weak_warning = warning.downgrade();
        let invalid_for_reset = invalid_saved.clone();
        reset.connect_clicked(move |_| {
            invalid_for_reset.set(false);
            if let Some(custom) = weak_custom.upgrade() {
                custom.set_active(false);
            }
            if let Some(warning) = weak_warning.upgrade() {
                warning.set_visible(false);
            }
        });
        widget.append(&note(
            "Save to apply. These colors affect only unselected track rows, not selection, group headers or tabs.",
        ));
        Self {
            widget,
            custom,
            even,
            odd,
            foreground,
            use_playing,
            playing: playing_color,
            invalid_saved,
            warning,
        }
    }

    fn value(&self) -> Result<PlaylistRowsPalette, SelectionPaletteError> {
        if !self.custom.is_active() {
            return Ok(if self.invalid_saved.get() {
                PlaylistRowsPalette::InvalidSaved
            } else {
                PlaylistRowsPalette::ThemeDefault
            });
        }
        let read = |picker: &gtk::ColorDialogButton| PaletteColor::from_gdk(&picker.rgba());
        let playing = self
            .use_playing
            .is_active()
            .then(|| read(&self.playing))
            .transpose()?;
        PlaylistRowColors::new(
            read(&self.even)?,
            read(&self.odd)?,
            read(&self.foreground)?,
            playing,
        )
        .map(PlaylistRowsPalette::Custom)
    }
}

struct BarsPaletteEditor {
    widget: gtk::Box,
    custom: gtk::CheckButton,
    foreground: gtk::ColorDialogButton,
    background: gtk::ColorDialogButton,
    invalid_saved: Rc<Cell<bool>>,
    warning: gtk::Label,
}

impl BarsPaletteEditor {
    fn new(saved: PlaybackBarsPalette) -> Self {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 8);
        widget.append(&heading("Seekbar, volume and graphic equalizer colors"));
        let controls = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let custom = gtk::CheckButton::with_label("Override bar colors");
        let reset = gtk::Button::with_label("Use GTK theme");
        controls.append(&custom);
        controls.append(&reset);
        widget.append(&controls);

        let invalid_saved = Rc::new(Cell::new(saved == PlaybackBarsPalette::InvalidSaved));
        let warning = note(
            "Saved bar colors are invalid. Use GTK theme to clear them, or choose a new pair.",
        );
        warning.remove_css_class("dim-label");
        warning.add_css_class("warning");
        warning.set_visible(invalid_saved.get());
        widget.append(&warning);
        let (active, foreground, background) = match saved {
            PlaybackBarsPalette::ThemeDefault | PlaybackBarsPalette::InvalidSaved => (
                false,
                PaletteColor::rgb(95, 217, 172),
                PaletteColor::rgb(28, 42, 52),
            ),
            PlaybackBarsPalette::Custom(colors) => (true, colors.foreground(), colors.background()),
        };
        let foreground = color_picker("Bar fill color", foreground);
        let background = color_picker("Unfilled bar track color", background);
        let choices = gtk::Grid::builder()
            .column_spacing(16)
            .row_spacing(8)
            .build();
        for (row, text, button) in [
            (0, "Bar fill color", &foreground),
            (1, "Unfilled bar track color", &background),
        ] {
            let label = gtk::Label::builder().label(text).xalign(0.0).build();
            label.set_mnemonic_widget(Some(button));
            choices.attach(&label, 0, row, 1, 1);
            choices.attach(button, 1, row, 1, 1);
        }
        custom.set_active(active);
        choices.set_sensitive(active);
        widget.append(&choices);
        let weak_choices = choices.downgrade();
        custom.connect_toggled(move |toggle| {
            if let Some(choices) = weak_choices.upgrade() {
                choices.set_sensitive(toggle.is_active());
            }
        });
        let weak_custom = custom.downgrade();
        let weak_warning = warning.downgrade();
        let invalid_for_reset = invalid_saved.clone();
        reset.connect_clicked(move |_| {
            invalid_for_reset.set(false);
            if let Some(custom) = weak_custom.upgrade() {
                custom.set_active(false);
            }
            if let Some(warning) = weak_warning.upgrade() {
                warning.set_visible(false);
            }
        });
        widget.append(&note(
            "Save to apply. These colors affect the seekbar, volume track, and graphic equalizer gain tracks. Knobs and focus outlines still follow the GTK theme.",
        ));
        Self {
            widget,
            custom,
            foreground,
            background,
            invalid_saved,
            warning,
        }
    }

    fn value(&self) -> Result<PlaybackBarsPalette, SelectionPaletteError> {
        if !self.custom.is_active() {
            return Ok(if self.invalid_saved.get() {
                PlaybackBarsPalette::InvalidSaved
            } else {
                PlaybackBarsPalette::ThemeDefault
            });
        }
        PlaybackBarColors::new(
            PaletteColor::from_gdk(&self.foreground.rgba())?,
            PaletteColor::from_gdk(&self.background.rgba())?,
        )
        .map(PlaybackBarsPalette::Custom)
    }
}

struct VisualizationPaletteEditor {
    widget: gtk::Box,
    base: VisualizationChoice,
    background: VisualizationChoice,
}

impl VisualizationPaletteEditor {
    fn new(saved: VisualizationPalette) -> Self {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 8);
        widget.append(&heading("Visualization colors"));
        let base = VisualizationChoice::new(
            &widget,
            "Visualization base color",
            "Use a custom base color",
            "Saved base color is invalid. Use the default base or choose a new color.",
            saved.base,
            crate::live_visual::DEFAULT_TRACE_COLOR,
        );
        let background = VisualizationChoice::new(
            &widget,
            "Visualization background",
            "Use a custom background",
            "Saved background is invalid. Use the default background or choose a new color.",
            saved.background,
            crate::live_visual::DEFAULT_CHART_BACKGROUND,
        );
        widget.append(&note(
            "Save to apply. The base colors the main traces. The background also applies to the rolling spectrogram; its heat colors and the level meters do not change. If needed, the automatic color adjusts to keep a single custom color legible.",
        ));
        Self {
            widget,
            base,
            background,
        }
    }

    fn value(&self) -> Result<VisualizationPalette, SelectionPaletteError> {
        VisualizationPalette {
            base: self.base.value()?,
            background: self.background.value()?,
        }
        .validate()
    }

    fn acknowledge(&self, saved: VisualizationPalette) {
        self.base.acknowledge(saved.base);
        self.background.acknowledge(saved.background);
    }
}

struct VisualizationChoice {
    custom: gtk::CheckButton,
    picker: gtk::ColorDialogButton,
    invalid_saved: Rc<Cell<bool>>,
    warning: gtk::Label,
}

impl VisualizationChoice {
    fn new(
        parent: &gtk::Box,
        title: &str,
        label: &str,
        warning: &str,
        saved: VisualizationColor,
        default_color: PaletteColor,
    ) -> Self {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let custom = gtk::CheckButton::with_label(label);
        let picker = color_picker(title, saved.custom().unwrap_or(default_color));
        picker.update_property(&[gtk::accessible::Property::Label(title)]);
        custom.set_active(saved.custom().is_some());
        picker.set_sensitive(custom.is_active());
        let reset = gtk::Button::with_label("Use default");
        let reset_label = format!("Use the default for {title}");
        reset.update_property(&[gtk::accessible::Property::Label(&reset_label)]);
        row.append(&custom);
        row.append(&picker);
        row.append(&reset);
        parent.append(&row);

        let invalid_saved = Rc::new(Cell::new(saved == VisualizationColor::InvalidSaved));
        let warning = note(warning);
        warning.remove_css_class("dim-label");
        warning.add_css_class("warning");
        warning.set_visible(invalid_saved.get());
        parent.append(&warning);

        let weak_picker = picker.downgrade();
        custom.connect_toggled(move |toggle| {
            if let Some(picker) = weak_picker.upgrade() {
                picker.set_sensitive(toggle.is_active());
            }
        });
        let weak_custom = custom.downgrade();
        let weak_warning = warning.downgrade();
        let invalid_for_reset = invalid_saved.clone();
        reset.connect_clicked(move |_| {
            invalid_for_reset.set(false);
            if let Some(custom) = weak_custom.upgrade() {
                custom.set_active(false);
            }
            if let Some(warning) = weak_warning.upgrade() {
                warning.set_visible(false);
            }
        });
        Self {
            custom,
            picker,
            invalid_saved,
            warning,
        }
    }

    fn value(&self) -> Result<VisualizationColor, SelectionPaletteError> {
        if self.custom.is_active() {
            return PaletteColor::from_gdk(&self.picker.rgba()).map(VisualizationColor::Custom);
        }
        Ok(if self.invalid_saved.get() {
            VisualizationColor::InvalidSaved
        } else {
            VisualizationColor::ThemeDefault
        })
    }

    fn acknowledge(&self, saved: VisualizationColor) {
        if saved != VisualizationColor::InvalidSaved {
            self.invalid_saved.set(false);
            self.warning.set_visible(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::PlaylistModel,
        playlist::{PlaylistPane, PlaylistSettings},
    };
    use ddb_plugin_api::{Entry, EntryId, Track, TrackKey, TrackRange};
    use gtk::{gio, glib};
    use std::{collections::BTreeMap, sync::Arc};

    fn collect_positions(root: &gtk::Widget, relative_to: &gtk::Widget, y: &mut Vec<f32>) {
        if root.has_css_class("ddb-track-cells") && root.is_mapped() && root.height() > 0 {
            if let Some(rect) = root.compute_bounds(relative_to) {
                y.push(rect.y());
            }
        }
        let mut child = root.first_child();
        while let Some(widget) = child.take() {
            child = widget.next_sibling();
            collect_positions(&widget, relative_to, y);
        }
    }

    #[test]
    fn gtk_bar_colors_do_not_leak_to_unmarked_scales_or_other_windows() {
        if std::env::var("DDB_TEST_BARS_PALETTE_GTK").as_deref() != Ok("1") {
            return;
        }
        use gtk::gdk;
        use palette::{EQ_BAR_CLASS, SEEK_BAR_CLASS, VOLUME_BAR_CLASS};

        gtk::init().unwrap();
        let saved = PlaybackBarsPalette::parse_pair("#20e980", "#2c0751").unwrap();

        let invalid = BarsPaletteEditor::new(PlaybackBarsPalette::InvalidSaved);
        assert_eq!(invalid.value(), Ok(PlaybackBarsPalette::InvalidSaved));
        assert!(invalid.warning.is_visible());
        invalid.custom.set_active(true);
        assert!(matches!(
            invalid.value(),
            Ok(PlaybackBarsPalette::Custom(_))
        ));
        invalid.background.set_rgba(&invalid.foreground.rgba());
        assert_eq!(invalid.value(), Err(SelectionPaletteError::LowContrastBars));
        invalid.custom.set_active(false);
        assert_eq!(invalid.value(), Ok(PlaybackBarsPalette::InvalidSaved));
        let controls = invalid
            .widget
            .first_child()
            .unwrap()
            .next_sibling()
            .unwrap();
        let reset = controls
            .last_child()
            .unwrap()
            .downcast::<gtk::Button>()
            .unwrap();
        assert_eq!(reset.label().as_deref(), Some("Use GTK theme"));
        reset.emit_clicked();
        assert_eq!(invalid.value(), Ok(PlaybackBarsPalette::ThemeDefault));
        assert!(!invalid.warning.is_visible());

        let app = gtk::Application::builder()
            .application_id("io.github.deadbeef_ng.bar_palette_test")
            .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gtk::gio::Cancellable::NONE).unwrap();
        let test_scale = |orientation, class| {
            let scale = gtk::Scale::with_range(orientation, 0.0, 1.0, 0.01);
            assert!(scale.has_origin());
            scale.set_size_request(110, 68);
            scale.set_draw_value(false);
            scale.set_value(0.56);
            if let Some(class) = class {
                scale.add_css_class(class);
            }
            scale
        };
        let window_for = |surface, palette, shared: Option<&LiveBars>| {
            let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
            let (scales, runtime) = match surface {
                BarsSurface::Transport => {
                    // The real toolbar uses an enabled, populated seek range,
                    // horizontal allocation and scales without value labels.
                    let transport =
                        crate::chrome::Transport::new(std::sync::Arc::new(ddb_core::Player::new()));
                    transport.refresh(&ddb_core::Snapshot {
                        playhead: ddb_core::Playhead {
                            status: ddb_core::PlaybackStatus::Playing,
                            seekable: true,
                            volume_writable: true,
                            position_frames: 560,
                            length_frames: Some(1000),
                            linear_gain: 0.56,
                            rate_hz: 1000,
                            ..Default::default()
                        },
                        ..Default::default()
                    });
                    let marked = |class| {
                        std::iter::successors(transport.widget.first_child(), |child| {
                            child.next_sibling()
                        })
                        .find(|child| child.has_css_class(class))
                        .and_downcast::<gtk::Scale>()
                        .expect("the production toolbar must contain its marked scale")
                    };
                    let seek = marked(SEEK_BAR_CLASS);
                    let volume = marked(VOLUME_BAR_CLASS);
                    let unmarked = test_scale(gtk::Orientation::Horizontal, None);
                    transport.widget.append(&unmarked);
                    root.append(&transport.widget);
                    let runtime = decorate(
                        &root,
                        AppearanceSettings {
                            bar_palette: palette,
                            ..Default::default()
                        },
                    );
                    ([seek, volume, unmarked], Some(runtime))
                }
                BarsSurface::GraphicEqualizer => {
                    let marked = test_scale(gtk::Orientation::Vertical, Some(EQ_BAR_CLASS));
                    let unmarked = test_scale(gtk::Orientation::Horizontal, None);
                    let wrong_role =
                        test_scale(gtk::Orientation::Horizontal, Some(VOLUME_BAR_CLASS));
                    for scale in [&marked, &unmarked, &wrong_role] {
                        root.append(scale);
                    }
                    shared
                        .cloned()
                        .unwrap_or_else(|| LiveBars::new(palette))
                        .mount(&root, surface);
                    ([marked, unmarked, wrong_role], None)
                }
            };
            let window = gtk::ApplicationWindow::builder()
                .application(&app)
                .default_width(660)
                .default_height(240)
                .child(&root)
                .build();
            crate::chrome::style(&window);
            window.present();
            (window, scales, runtime)
        };

        let (player, transport, live) = window_for(BarsSurface::Transport, saved, None);
        let live = live.unwrap();
        let bars = live.bars();
        let (eq, eq_scales, _) = window_for(
            BarsSurface::GraphicEqualizer,
            PlaybackBarsPalette::ThemeDefault,
            Some(&bars),
        );
        let (theme, theme_scales, _) = window_for(
            BarsSurface::Transport,
            PlaybackBarsPalette::ThemeDefault,
            None,
        );
        let (invalid_theme, invalid_scales, _) = window_for(
            BarsSurface::GraphicEqualizer,
            PlaybackBarsPalette::InvalidSaved,
            None,
        );

        let rendered =
            |window: &gtk::ApplicationWindow, scales: &[gtk::Scale; 3], pair: [[u8; 4]; 2]| {
                let renderer = window.renderer()?;
                let root = window.child()?;
                if !root.is_mapped() || root.width() <= 0 || root.height() <= 0 {
                    return None;
                }
                // Snapshot the actual parent surface, then sample each allocated
                // scale's own region. A cropped widget paintable is not a
                // substitute for the toolbar's rendered layout and style context.
                let viewport =
                    gtk::graphene::Rect::new(0.0, 0.0, root.width() as f32, root.height() as f32);
                let snapshot = gtk::Snapshot::new();
                gtk::WidgetPaintable::new(Some(&root)).snapshot(
                    &snapshot,
                    f64::from(root.width()),
                    f64::from(root.height()),
                );
                let image = renderer.render_texture(snapshot.to_node()?, Some(&viewport));
                let mut downloader = gdk::TextureDownloader::new(&image);
                downloader.set_format(gdk::MemoryFormat::R8g8b8a8);
                let (bytes, stride) = downloader.download_bytes();
                let width = usize::try_from(image.width()).ok()?;
                let height = usize::try_from(image.height()).ok()?;
                let data: &[u8] = bytes.as_ref();
                Some(scales.each_ref().map(|scale| {
                    if !scale.is_mapped() || !scale.has_origin() || !scale.is_sensitive() {
                        return None;
                    }
                    let bounds = scale.compute_bounds(&root)?;
                    let x0 = bounds.x().floor().max(0.0) as usize;
                    let x1 = ((bounds.x() + bounds.width()).ceil() as usize).min(width);
                    let y0 = bounds.y().floor().max(0.0) as usize;
                    let y1 = ((bounds.y() + bounds.height()).ceil() as usize).min(height);
                    if x0 >= x1 || y0 >= y1 {
                        return None;
                    }
                    let mut colors = [false; 2];
                    for y in y0..y1 {
                        let offset = y * stride;
                        for pixel in data.get(offset + x0 * 4..offset + x1 * 4)?.chunks_exact(4) {
                            colors[0] |= pixel == pair[0];
                            colors[1] |= pixel == pair[1];
                        }
                    }
                    Some(colors)
                }))
            };

        let context = glib::MainContext::default();
        let inspect = |window: &gtk::ApplicationWindow, scales: &[gtk::Scale; 3], pair| {
            rendered(window, scales, pair).unwrap_or([None; 3])
        };
        let all = |pair| {
            [
                inspect(&player, &transport, pair),
                inspect(&eq, &eq_scales, pair),
                inspect(&theme, &theme_scales, pair),
                inspect(&invalid_theme, &invalid_scales, pair),
            ]
        };
        let pass = Some([true, true]);
        let theme_only = Some([false, false]);
        let themed = [[theme_only; 3]; 4];
        let expected = [
            [pass, pass, theme_only],
            [pass, theme_only, theme_only],
            [theme_only; 3],
            [theme_only; 3],
        ];
        let first = [[0x20, 0xe9, 0x80, 0xff], [0x2c, 0x07, 0x51, 0xff]];
        let second = [[0xff, 0xd8, 0x47, 0xff], [0x20, 0x22, 0x70, 0xff]];
        let wait = |check: &mut dyn FnMut() -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !check() {
                context.iteration(false);
                assert!(
                    std::time::Instant::now() < deadline,
                    "bar bitmap colors did not settle"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        let scopes = |window: &gtk::ApplicationWindow| {
            window
                .child()
                .unwrap()
                .css_classes()
                .into_iter()
                .filter(|class| class.starts_with("ddb-bars-palette-"))
                .collect::<Vec<_>>()
        };
        wait(&mut || all(first) == expected);
        let transport_scope = scopes(&player);
        let equalizer_scope = scopes(&eq);
        assert_eq!(transport_scope.len(), 1);
        assert_eq!(equalizer_scope.len(), 1);
        assert_ne!(transport_scope, equalizer_scope);
        let seek = &transport[0];
        let gain = &eq_scales[0];
        let seek_value = seek.value();
        let gain_value = gain.value();
        let seek_adjustment = seek.adjustment();
        let gain_adjustment = gain.adjustment();

        live.saved(AppearanceSettings {
            bar_palette: PlaybackBarsPalette::parse_pair("#ffd847", "#202270").unwrap(),
            ..Default::default()
        });
        wait(&mut || all(second) == expected && all(first) == themed);
        assert_eq!(scopes(&player), transport_scope);
        assert_eq!(scopes(&eq), equalizer_scope);

        // A later window must mount the most recently saved palette, not
        // the one captured at app startup or when existing windows opened.
        let (late, late_scales, _) = window_for(
            BarsSurface::GraphicEqualizer,
            PlaybackBarsPalette::ThemeDefault,
            Some(&bars),
        );
        wait(&mut || inspect(&late, &late_scales, second) == [pass, theme_only, theme_only]);
        assert_ne!(scopes(&late), equalizer_scope);

        live.saved(AppearanceSettings {
            bar_palette: PlaybackBarsPalette::InvalidSaved,
            ..Default::default()
        });
        wait(&mut || {
            all(second) == themed && inspect(&late, &late_scales, second) == [theme_only; 3]
        });
        assert!(scopes(&player).is_empty() && scopes(&eq).is_empty() && scopes(&late).is_empty());
        live.saved(AppearanceSettings::default()); // explicit GTK theme reset
        assert_eq!(all(second), themed);
        assert_eq!(seek.adjustment(), seek_adjustment);
        assert_eq!(gain.adjustment(), gain_adjustment);
        assert!((seek.value() - seek_value).abs() < f64::EPSILON);
        assert!((gain.value() - gain_value).abs() < f64::EPSILON);
        late.close();
        for window in [player, eq, theme, invalid_theme] {
            window.close();
        }
    }

    #[test]
    fn gtk_playlist_spacing_changes_actual_virtualized_row_pitch() {
        if std::env::var("DDB_TEST_APPEARANCE_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let app = gtk::Application::builder()
            .application_id("io.github.deadbeef_ng.appearance_test")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let rows: Arc<[Entry]> = (1..=6)
            .map(|i| Entry {
                id: EntryId(i),
                track: Arc::new(Track {
                    key: TrackKey {
                        uri: format!("/synthetic/track-{i}.wav"),
                        stream: None,
                        range: TrackRange::default(),
                    },
                    sample_rate: Some(48_000),
                    tags: BTreeMap::from([("title".into(), vec![format!("Track {i}")])]),
                    cue: None,
                }),
            })
            .collect();
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        let player_root = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        player_root.set_hexpand(true);
        let source = PlaylistModel::default();
        source.replace(rows.clone());
        let make_pane = || {
            let pane = PlaylistPane::new(&source, &PlaylistSettings::default(), |_| {
                panic!("restyling must not activate a track");
            })
            .unwrap();
            pane.widget.set_hexpand(true);
            pane
        };
        let main = make_pane();
        let design = make_pane();
        let independent = make_pane();
        player_root.append(&main.widget);
        player_root.append(&design.widget);
        root.append(&player_root);
        root.append(&independent.widget);
        let live = decorate(&player_root, AppearanceSettings::default());
        let window = gtk::ApplicationWindow::builder()
            .application(&app)
            .default_width(920)
            .default_height(380)
            .child(&root)
            .build();
        crate::chrome::style(&window);
        window.present();
        let panes = [&main, &design, &independent];
        let context = glib::MainContext::default();
        let pitches = || {
            panes.map(|pane| {
                let view: &gtk::Widget = pane.view.upcast_ref();
                let mut starts = Vec::new();
                collect_positions(view, view, &mut starts);
                starts.sort_by(f32::total_cmp);
                (starts.len() == rows.len()).then(|| (starts[5] - starts[0]) / 5.0)
            })
        };
        let wait_for = |check: &dyn Fn([f32; 3]) -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                for _ in 0..16 {
                    if !context.pending() {
                        break;
                    }
                    context.iteration(false);
                }
                if let [Some(a), Some(b), Some(c)] = pitches() {
                    if check([a, b, c]) {
                        break [a, b, c];
                    }
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "row pitch: {:?}",
                    pitches()
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };

        let normal = wait_for(&|_| true);
        let models = panes.map(|pane| pane.view.model().unwrap());
        let scrolls = panes.map(|pane| pane.view.vadjustment());
        models[0].select_item(1, true);
        models[1].select_item(4, true);
        live.saved(AppearanceSettings {
            playlist_density: PlaylistDensity::Compact,
            alternating_rows: true,
            ..Default::default()
        });
        wait_for(&|pitch| pitch[0] < normal[0] && pitch[1] < normal[1] && pitch[2] == normal[2]);
        assert!(player_root.has_css_class("ddb-alternating"));
        assert!(!root.has_css_class("ddb-alternating"));

        live.saved(AppearanceSettings {
            playlist_density: PlaylistDensity::Relaxed,
            ..Default::default()
        });
        wait_for(&|pitch| pitch[0] > normal[0] && pitch[1] > normal[1] && pitch[2] == normal[2]);
        assert!(!player_root.has_css_class("ddb-alternating"));
        live.saved(AppearanceSettings::default());
        wait_for(&|pitch| pitch == normal);

        for (index, pane) in panes.into_iter().enumerate() {
            assert_eq!(pane.view.model().as_ref(), Some(&models[index]));
            assert_eq!(pane.view.vadjustment(), scrolls[index]);
            assert_eq!(models[index].n_items() as usize, rows.len());
        }
        assert!(models[0].is_selected(1));
        assert!(models[1].is_selected(4));
        window.close();
        check_live_tab_palette_in_overflow(&app);
    }

    fn check_live_tab_palette_in_overflow(app: &gtk::Application) {
        use ddb_core::{Control, PlaybackStatus, Playhead, Snapshot, TabSnapshot};
        use ddb_plugin_api::PlaylistId;
        use tabs_palette::{PlaylistTabsPalette, PLAYING_TAB_CLASS};

        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let live = decorate(&root, AppearanceSettings::default());
        let mut marker = live.playing_tab_marker();
        let window = gtk::ApplicationWindow::builder()
            .application(app)
            .default_width(420)
            .default_height(170)
            .child(&root)
            .build();
        crate::chrome::style(&window);
        let control = Arc::new(ddb_core::Player::new());
        let initial_core = control.snapshot();
        let context = crate::tab_context::TabContext::new(&window, control.clone(), None);
        let (strip, buttons) = crate::chrome::tabs(&context);
        let (other_strip, other_buttons) = crate::chrome::tabs(&context);
        root.append(&strip);
        // A real tab strip outside the styled root, on the same GDK display.
        let other_window = gtk::ApplicationWindow::builder()
            .application(app)
            .default_width(340)
            .default_height(85)
            .child(&other_strip)
            .build();
        let button = |text: &str| {
            let button = gtk::Button::with_label(text);
            button.add_css_class("flat");
            button.add_css_class("ddb-tab");
            button.connect_clicked(|_| panic!("applying tab colors must not activate a button"));
            button
        };
        let other = button("Independent tab");
        other_buttons.append(&other);

        let track = Arc::new(Track {
            key: TrackKey {
                uri: "/synthetic/tab-palette-twin.flac".into(),
                stream: None,
                range: TrackRange::default(),
            },
            sample_rate: Some(44_100),
            tags: BTreeMap::new(),
            cue: None,
        });
        let active = PlaylistId(4);
        let playing = PlaylistId(5);
        let playing_entry = EntryId(7);
        let active_entry = EntryId(8);
        let ids = [PlaylistId(1), PlaylistId(2), PlaylistId(3), active, playing];
        let views = ids.map(|id| {
            let tab = button(&format!(
                "{} · a very long classic playlist tab label",
                id.0
            ));
            if id == active {
                tab.add_css_class("active");
            }
            buttons.append(&tab);
            tab
        });
        let state = Snapshot {
            version: 19,
            active: Some(active),
            playhead: Playhead {
                status: PlaybackStatus::Playing,
                entry: Some(playing_entry),
                ..Default::default()
            },
            queue: Arc::from([active_entry]),
            tabs: ids
                .map(|id| {
                    let entry = if id == playing {
                        Some(playing_entry)
                    } else if id == active {
                        Some(active_entry)
                    } else {
                        None
                    };
                    TabSnapshot {
                        id,
                        revision: 41,
                        title: "Identical title".into(),
                        entries: entry
                            .map(|id| {
                                Arc::<[Entry]>::from([Entry {
                                    id,
                                    track: track.clone(),
                                }])
                            })
                            .unwrap_or_else(|| Arc::from([])),
                        selected: entry
                            .map(|id| Arc::<[EntryId]>::from([id]))
                            .unwrap_or_else(|| Arc::from([])),
                    }
                })
                .into(),
            ..Default::default()
        };
        let label = |button: &gtk::Button| button.child().and_downcast::<gtk::Label>().unwrap();
        let active_label = label(&views[3]);
        let playing_label = label(&views[4]);
        let other_label = label(&other);
        let scroll = strip
            .first_child()
            .and_downcast::<gtk::ScrolledWindow>()
            .unwrap();
        let adjustment = scroll.hadjustment();
        let main = glib::MainContext::default();
        let wait_for = |check: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !check() {
                for _ in 0..16 {
                    if !main.pending() {
                        break;
                    }
                    main.iteration(false);
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "tab style or overflow did not settle"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        other_window.present();
        window.present();
        wait_for(&|| {
            adjustment.upper() > adjustment.page_size() + 20.0
                && playing_label.is_mapped()
                && other_label.is_mapped()
        });
        assert!(views[4].grab_focus());
        adjustment.set_value(adjustment.upper() - adjustment.page_size());
        wait_for(&|| {
            playing_label.compute_bounds(&scroll).is_some_and(|rect| {
                rect.x() >= 0.0 && rect.x() + rect.width() <= scroll.width() as f32 + 1.0
            })
        });
        let before_scroll = adjustment.value();
        assert!(before_scroll > 0.0);
        let focused = gtk::prelude::GtkWindowExt::focus(&window);
        assert_eq!(focused.as_ref(), Some(views[4].upcast_ref::<gtk::Widget>()));
        let other_theme = WidgetExt::color(&other_label);
        let theme_playing = WidgetExt::color(&playing_label);
        let scope = || {
            root.css_classes()
                .into_iter()
                .filter(|class| class.starts_with("ddb-tab-palette-"))
                .collect::<Vec<_>>()
        };
        let read_color = |label: &gtk::Label, expected: PaletteColor| {
            let expected = expected.gdk();
            let color = WidgetExt::color(label);
            (color.red() - expected.red()).abs() < 0.01
                && (color.green() - expected.green()).abs() < 0.01
                && (color.blue() - expected.blue()).abs() < 0.01
        };
        marker.refresh(&state, &buttons, ids, true);
        assert!(!views[4].has_css_class(PLAYING_TAB_CLASS));

        let apply = |playing_text: &str| {
            live.saved(AppearanceSettings {
                tab_palette: PlaylistTabsPalette::parse_group(
                    "#201030",
                    "#fff0c0",
                    "#b0f0ff",
                    "#201040",
                    playing_text,
                )
                .unwrap(),
                ..Default::default()
            });
        };
        apply("#ffdf20");
        // The snapshot is deliberately unchanged, as when changing colors
        // while the current stream is paused or before the next Core event.
        marker.refresh(&state, &buttons, ids, false);
        wait_for(&|| {
            read_color(&playing_label, PaletteColor::rgb(255, 223, 32))
                && read_color(&active_label, PaletteColor::rgb(32, 16, 64))
        });
        assert!(views[4].has_css_class(PLAYING_TAB_CLASS));
        assert!(!views[3].has_css_class(PLAYING_TAB_CLASS));
        let original_scope = scope();
        assert_eq!(original_scope.len(), 1);
        assert_eq!(WidgetExt::color(&other_label), other_theme);

        apply("");
        marker.refresh(&state, &buttons, ids, false);
        wait_for(&|| read_color(&playing_label, PaletteColor::rgb(176, 240, 255)));
        assert!(views
            .iter()
            .all(|tab| !tab.has_css_class(PLAYING_TAB_CLASS)));
        assert_eq!(scope(), original_scope);

        // Save a custom playing token again, then explicit-theme reset while
        // the same entry still owns the same hidden-at-start tab.
        apply("#ffdf20");
        marker.refresh(&state, &buttons, ids, false);
        assert!(views[4].has_css_class(PLAYING_TAB_CLASS));
        live.saved(AppearanceSettings::default());
        marker.refresh(&state, &buttons, ids, false);
        wait_for(&|| WidgetExt::color(&playing_label) == theme_playing);
        assert!(scope().is_empty());
        assert!(views
            .iter()
            .all(|tab| !tab.has_css_class(PLAYING_TAB_CLASS)));
        live.saved(AppearanceSettings {
            tab_palette: PlaylistTabsPalette::InvalidSaved,
            ..Default::default()
        });
        marker.refresh(&state, &buttons, ids, false);
        assert!(scope().is_empty());
        let actual = std::iter::successors(buttons.first_child(), WidgetExt::next_sibling)
            .map(|item| item.downcast::<gtk::Button>().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(actual, views);
        assert_eq!(scroll.hadjustment(), adjustment);
        assert!((adjustment.value() - before_scroll).abs() < 0.01);
        assert_eq!(gtk::prelude::GtkWindowExt::focus(&window), focused);
        assert_eq!(control.snapshot().as_ref(), initial_core.as_ref());
        assert_eq!(state.queue.as_ref(), &[active_entry]);
        window.close();
        other_window.close();
    }

    #[test]
    fn gtk_custom_selection_applies_only_to_selected_title_cells_in_its_panel() {
        if std::env::var("DDB_TEST_SELECTED_PALETTE_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let app = gtk::Application::builder()
            .application_id("io.github.deadbeef_ng.selected_palette_test")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let invalid = SelectionPaletteEditor::new(PlaylistSelectionPalette::InvalidSaved);
        assert_eq!(invalid.value(), Ok(PlaylistSelectionPalette::InvalidSaved));
        assert!(invalid.warning.is_visible());
        invalid.custom.set_active(true);
        assert!(matches!(
            invalid.value(),
            Ok(PlaylistSelectionPalette::Custom(_))
        ));
        invalid.custom.set_active(false);
        assert_eq!(invalid.value(), Ok(PlaylistSelectionPalette::InvalidSaved));
        // Click the real explicit reset route, which is distinct from
        // merely opening Preferences and saving other settings.
        let controls = invalid
            .widget
            .first_child()
            .unwrap()
            .next_sibling()
            .unwrap();
        let reset = controls
            .last_child()
            .unwrap()
            .downcast::<gtk::Button>()
            .unwrap();
        assert_eq!(reset.label().as_deref(), Some("Use GTK theme"));
        reset.emit_clicked();
        assert_eq!(invalid.value(), Ok(PlaylistSelectionPalette::ThemeDefault));
        assert!(!invalid.warning.is_visible());

        let window = gtk::ApplicationWindow::builder()
            .application(&app)
            .default_width(1000)
            .default_height(340)
            .build();
        let outer = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        window.set_child(Some(&outer));
        crate::chrome::style(&window);

        let styled_pair = PlaylistSelectionPalette::parse_pair("#ffe040", "#182a4d").unwrap();
        let row_palette =
            PlaylistRowsPalette::parse_group("#161616", "#343434", "#eeeeee", "#ffeb35").unwrap();
        let make_pane = |source: &PlaylistModel, runtime: &Runtime| {
            let mut layout = PlaylistSettings {
                grouping: None,
                ..Default::default()
            };
            layout.columns.retain(|column| column.title == "Title");
            layout.columns[0].format = "$rgb(230,20,40)%title%".into();
            PlaylistPane::with_bookmarks(
                source,
                &layout,
                None,
                None,
                None,
                None,
                runtime.text_palette(),
                |_| panic!("restyling must not activate a track"),
            )
            .unwrap()
        };
        let make_panel = |selection_palette, row_palette| {
            let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
            root.set_hexpand(true);
            let runtime = decorate(
                &root,
                AppearanceSettings {
                    selection_palette,
                    row_palette,
                    ..Default::default()
                },
            );
            let source = PlaylistModel::default();
            source.replace(
                ["Alpha", "Beta"]
                    .into_iter()
                    .enumerate()
                    .map(|(i, title)| Entry {
                        id: EntryId(i as u64 + 1),
                        track: Arc::new(Track {
                            key: TrackKey {
                                uri: format!("/synthetic/{title}.flac"),
                                stream: None,
                                range: TrackRange::default(),
                            },
                            sample_rate: Some(44_100),
                            tags: BTreeMap::from([("title".into(), vec![title.into()])]),
                            cue: None,
                        }),
                    })
                    .collect(),
            );
            let pane = make_pane(&source, &runtime);
            root.append(&pane.widget);
            outer.append(&root);
            (root, pane, source, runtime)
        };
        let (custom, custom_pane, _, _) =
            make_panel(styled_pair, PlaylistRowsPalette::ThemeDefault);
        let (themed, themed_pane, _, _) = make_panel(
            PlaylistSelectionPalette::ThemeDefault,
            PlaylistRowsPalette::ThemeDefault,
        );
        let (rows, rows_pane, rows_source, live) =
            make_panel(PlaylistSelectionPalette::ThemeDefault, row_palette);
        let second_pane = make_pane(&rows_source, &live);
        rows.append(&second_pane.widget);
        window.present();

        fn title(root: &gtk::Widget, text: &str) -> Option<gtk::Label> {
            if let Some(label) = root.downcast_ref::<gtk::Label>() {
                if label.is_mapped() && label.label() == text {
                    return Some(label.clone());
                }
            }
            let mut child = root.first_child();
            while let Some(widget) = child {
                if let Some(label) = title(&widget, text) {
                    return Some(label);
                }
                child = widget.next_sibling();
            }
            None
        }

        let ctx = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        let (selected, unselected, themed_selected, normal, current) = loop {
            if let (
                Some(selected),
                Some(unselected),
                Some(themed_selected),
                Some(normal),
                Some(current),
            ) = (
                title(custom.upcast_ref(), "Alpha"),
                title(custom.upcast_ref(), "Beta"),
                title(themed.upcast_ref(), "Alpha"),
                title(rows.upcast_ref(), "Alpha"),
                title(rows.upcast_ref(), "Beta"),
            ) {
                break (selected, unselected, themed_selected, normal, current);
            }
            ctx.iteration(false);
            assert!(
                std::time::Instant::now() < deadline,
                "test titles did not map"
            );
            std::thread::sleep(std::time::Duration::from_millis(4));
        };

        let has_explicit_style = |label: &gtk::Label| {
            label
                .attributes()
                .is_some_and(|attributes| !attributes.attributes().is_empty())
        };
        assert!(has_explicit_style(&selected));
        assert!(has_explicit_style(&unselected));
        assert!(has_explicit_style(&themed_selected));
        // Real selection changes repaint recycled item labels from an idle
        // callback, not synchronously in GTK's selection signal.
        let await_style = |label: &gtk::Label, expected| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
            while has_explicit_style(label) != expected {
                ctx.iteration(false);
                assert!(
                    std::time::Instant::now() < deadline,
                    "title {:?} did not restore the expected explicit style state {expected}",
                    label.label(),
                );
                std::thread::sleep(std::time::Duration::from_millis(4));
            }
        };
        let select = |view: &gtk::ListView| view.model().unwrap();
        let custom_model = select(&custom_pane.view);
        assert!(custom_model.select_item(0, true));
        assert!(select(&themed_pane.view).select_item(0, true));
        await_style(&selected, false);
        assert!(has_explicit_style(&unselected));
        assert!(has_explicit_style(&themed_selected));
        let assert_color = |label: &gtk::Label, expected: PaletteColor| {
            let expected = expected.gdk();
            let color = WidgetExt::color(label);
            assert!((color.red() - expected.red()).abs() < 0.01);
            assert!((color.green() - expected.green()).abs() < 0.01);
            assert!((color.blue() - expected.blue()).abs() < 0.01);
        };
        assert_color(&selected, PaletteColor::rgb(255, 224, 64));
        assert!(custom_model.unselect_item(0));
        await_style(&selected, true);

        assert!(!has_explicit_style(&normal));
        assert!(!has_explicit_style(&current));
        assert_color(&normal, PaletteColor::rgb(238, 238, 238));
        rows_source.reflect_playhead(&ddb_core::Playhead {
            entry: Some(EntryId(2)),
            status: ddb_core::PlaybackStatus::Playing,
            ..Default::default()
        });
        assert_color(&current, PaletteColor::rgb(255, 235, 53));
        assert_color(&normal, PaletteColor::rgb(238, 238, 238));
        let rows_model = select(&rows_pane.view);
        assert!(rows_model.select_item(1, true));
        // No selected-row override in this panel.
        await_style(&current, true);
        assert!(rows_model.unselect_item(1));
        await_style(&current, false);
        assert_color(&current, PaletteColor::rgb(255, 235, 53));
        rows_source.reflect_playhead(&ddb_core::Playhead::default());
        assert_color(&current, PaletteColor::rgb(238, 238, 238));

        // Runtime updates the same two panes and only their bound labels.
        // Keep the painted cell, models, selections and adjustments across
        // transitions, including an independent malformed selection palette.
        use playlist_detail::{PlaylistDetailColor, PlaylistDetailPalette};
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        let second = loop {
            if let Some(second) = title(second_pane.widget.upcast_ref(), "Alpha") {
                break second;
            }
            ctx.iteration(false);
            assert!(
                std::time::Instant::now() < deadline,
                "second pane did not map"
            );
            std::thread::sleep(std::time::Duration::from_millis(4));
        };
        let second_model = select(&second_pane.view);
        let adjustment = rows_pane.view.vadjustment();
        let second_adjustment = second_pane.view.vadjustment();
        assert!(rows_model.select_item(1, true));
        assert!(second_model.select_item(0, true));
        await_style(&current, true);
        await_style(&second, true);
        let column = title(rows_pane.widget.upcast_ref(), "Title").unwrap();
        let theme_column_color = WidgetExt::color(&column);
        let scope_classes = || {
            rows.css_classes()
                .into_iter()
                .filter(|class| class.starts_with("ddb-playlist-palette-"))
                .collect::<Vec<_>>()
        };
        let scope = scope_classes();
        assert_eq!(scope.len(), 1);
        live.saved(AppearanceSettings {
            selection_palette: styled_pair,
            row_palette,
            playlist_detail_palette: PlaylistDetailPalette {
                group_text: PlaylistDetailColor::InvalidSaved,
                column_text: PlaylistDetailColor::Custom(PaletteColor::rgb(18, 245, 151)),
                cursor: PlaylistDetailColor::ThemeDefault,
            },
            ..Default::default()
        });
        await_style(&current, false);
        await_style(&second, false);
        assert_color(&current, PaletteColor::rgb(255, 224, 64));
        assert_color(&second, PaletteColor::rgb(255, 224, 64));
        assert_color(&column, PaletteColor::rgb(18, 245, 151));
        assert_eq!(scope_classes(), scope);
        assert!(!rows
            .css_classes()
            .iter()
            .any(|class| class.starts_with("ddb-bars-palette-")));
        assert!(has_explicit_style(&themed_selected));
        assert!(has_explicit_style(&selected));

        live.saved(AppearanceSettings {
            selection_palette: PlaylistSelectionPalette::InvalidSaved,
            ..Default::default()
        });
        await_style(&current, true);
        await_style(&second, true);
        assert!(has_explicit_style(&normal));
        assert!(scope_classes().is_empty());
        assert_eq!(WidgetExt::color(&column), theme_column_color);
        assert_eq!(rows_pane.view.model().as_ref(), Some(&rows_model));
        assert_eq!(second_pane.view.model().as_ref(), Some(&second_model));
        assert_eq!(rows_pane.view.vadjustment(), adjustment);
        assert_eq!(second_pane.view.vadjustment(), second_adjustment);
        assert!(rows_model.is_selected(1) && second_model.is_selected(0));

        // A subsequent explicit Custom save uses the existing unique provider.
        live.saved(AppearanceSettings {
            row_palette,
            ..Default::default()
        });
        await_style(&normal, false);
        assert_eq!(scope_classes(), scope);
        assert!(has_explicit_style(&current) && has_explicit_style(&second));
        window.close();
    }
}
