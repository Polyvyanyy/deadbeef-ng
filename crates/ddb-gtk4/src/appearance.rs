//! Appearance settings that affect the virtualized playlist, not the desktop theme.
use crate::{
    files::{AppearanceSettings, PlaylistDensity},
    preferences::{heading, note, page},
};
use gtk::prelude::*;

#[path = "appearance_palette.rs"]
pub(crate) mod palette;
use palette::{
    PaletteColor, PlaylistSelectionPalette, SelectionColors, SelectionPaletteError,
    SelectionPaletteScope,
};
use std::{cell::{Cell, RefCell}, rc::Rc};

const DENSITIES: [PlaylistDensity; 3] = [
    PlaylistDensity::Compact,
    PlaylistDensity::Normal,
    PlaylistDensity::Relaxed,
];

pub(crate) fn decorate(root: &gtk::Box, settings: AppearanceSettings) {
    root.remove_css_class("ddb-compact");
    root.remove_css_class("ddb-relaxed");
    root.remove_css_class("ddb-alternating");
    match settings.playlist_density {
        PlaylistDensity::Compact => root.add_css_class("ddb-compact"),
        PlaylistDensity::Normal => {}
        PlaylistDensity::Relaxed => root.add_css_class("ddb-relaxed"),
    }
    if settings.alternating_rows {
        root.add_css_class("ddb-alternating");
    }
    if let PlaylistSelectionPalette::Custom(_) = settings.selection_palette {
        let scope = SelectionPaletteScope::new(root);
        scope.apply(settings.selection_palette);
        let owned_scope = RefCell::new(Some(scope));
        root.connect_destroy(move |_| {
            // Release the root-scoped provider without keeping the widget alive.
            drop(owned_scope.borrow_mut().take());
        });
    }
}

pub(crate) struct AppearancePage {
    pub widget: gtk::Box,
    density: gtk::DropDown,
    alternating_rows: gtk::CheckButton,
    selection_palette: SelectionPaletteEditor,
}

impl AppearancePage {
    pub(crate) fn new(saved: AppearanceSettings) -> Self {
        let widget = page();
        widget.append(&heading("Playlist appearance"));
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
            .build();
        label.set_mnemonic_widget(Some(&density));
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        row.append(&label);
        row.append(&density);
        widget.append(&row);
        let alternating_rows = gtk::CheckButton::with_label("Shade alternating playlist rows");
        alternating_rows.set_active(saved.alternating_rows);
        widget.append(&alternating_rows);
        widget.append(&note(
            "Save and restart DeaDBeeF to apply playlist spacing and shading. The player still follows your desktop's GTK theme.",
        ));
        let selection_palette = SelectionPaletteEditor::new(saved.selection_palette);
        widget.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        widget.append(&selection_palette.widget);
        Self {
            widget,
            density,
            alternating_rows,
            selection_palette,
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
        })
    }

    pub(crate) fn acknowledge_selection_palette(&self, saved: PlaylistSelectionPalette) {
        if saved != PlaylistSelectionPalette::InvalidSaved {
            self.selection_palette.invalid_saved.set(false);
            self.selection_palette.warning.set_visible(false);
        }
    }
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
        let pick = |title: &str, initial: PaletteColor| {
            let dialog = gtk::ColorDialog::new();
            dialog.set_title(title);
            dialog.set_modal(true);
            dialog.set_with_alpha(false);
            let button = gtk::ColorDialogButton::new(Some(dialog));
            button.set_rgba(&initial.gdk());
            button
        };
        let foreground = pick("Selected-row text color", foreground);
        let background = pick("Selected-row background color", background);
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
            "Save and restart to apply. Turn this off to use the GTK theme. Custom text and background must contrast clearly.",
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
    fn gtk_playlist_spacing_changes_actual_virtualized_row_pitch() {
        if std::env::var("DDB_TEST_APPEARANCE_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let app = gtk::Application::builder()
            .application_id("io.github.deadbeef_rs.appearance_test")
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
        let measure = |playlist_density, alternating_rows| {
            let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
            let source = PlaylistModel::default();
            source.replace(rows.clone());
            let pane = PlaylistPane::new(&source, &PlaylistSettings::default(), |_| {}).unwrap();
            root.append(&pane.widget);
            decorate(
                &root,
                AppearanceSettings {
                    playlist_density,
                    alternating_rows,
                    ..Default::default()
                },
            );
            let window = gtk::ApplicationWindow::builder()
                .application(&app)
                .default_width(800)
                .default_height(380)
                .child(&root)
                .build();
            crate::chrome::style(&window);
            window.present();
            let view: &gtk::Widget = pane.view.upcast_ref();
            let context = glib::MainContext::default();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let starts = loop {
                let mut starts = Vec::new();
                collect_positions(view, view, &mut starts);
                if starts.len() == rows.len() {
                    starts.sort_by(f32::total_cmp);
                    break starts;
                }
                context.iteration(false);
                assert!(
                    std::time::Instant::now() < deadline,
                    "playlist rows were not allocated"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            };
            assert_eq!(root.has_css_class("ddb-alternating"), alternating_rows);
            let pitch = (starts[5] - starts[0]) / 5.0;
            window.close();
            pitch
        };
        let compact = measure(PlaylistDensity::Compact, true);
        let normal = measure(PlaylistDensity::Normal, false);
        let relaxed = measure(PlaylistDensity::Relaxed, false);
        assert!(
            compact < normal && normal < relaxed,
            "{compact}/{normal}/{relaxed}"
        );
    }

    #[test]
    fn gtk_custom_selection_applies_only_to_selected_title_cells_in_its_panel() {
        if std::env::var("DDB_TEST_SELECTED_PALETTE_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let app = gtk::Application::builder()
            .application_id("io.github.deadbeef_rs.selected_palette_test")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let invalid = SelectionPaletteEditor::new(PlaylistSelectionPalette::InvalidSaved);
        assert_eq!(invalid.value(), Ok(PlaylistSelectionPalette::InvalidSaved));
        assert!(invalid.warning.is_visible());
        invalid.custom.set_active(true);
        assert!(matches!(invalid.value(), Ok(PlaylistSelectionPalette::Custom(_))));
        invalid.custom.set_active(false);
        assert_eq!(invalid.value(), Ok(PlaylistSelectionPalette::InvalidSaved));
        // Click the real explicit reset route, which is distinct from
        // merely opening Preferences and saving other settings.
        let controls = invalid.widget.first_child().unwrap().next_sibling().unwrap();
        let reset = controls.last_child().unwrap().downcast::<gtk::Button>().unwrap();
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

        let styled_pair =
            PlaylistSelectionPalette::parse_pair("#ffe040", "#182a4d").unwrap();
        let make_panel = |selection_palette| {
            let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
            root.set_hexpand(true);
            decorate(
                &root,
                AppearanceSettings {
                    selection_palette,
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
            let mut layout = PlaylistSettings {
                grouping: None,
                ..Default::default()
            };
            layout.columns.retain(|column| column.title == "Title");
            layout.columns[0].format = "$rgb(230,20,40)%title%".into();
            let pane = PlaylistPane::new(&source, &layout, |_| {}).unwrap();
            root.append(&pane.widget);
            outer.append(&root);
            (root, pane)
        };
        let (custom, custom_pane) = make_panel(styled_pair);
        let (themed, themed_pane) = make_panel(PlaylistSelectionPalette::ThemeDefault);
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
        let (selected, unselected, themed_selected) = loop {
            if let (Some(selected), Some(unselected), Some(themed_selected)) = (
                title(custom.upcast_ref(), "Alpha"),
                title(custom.upcast_ref(), "Beta"),
                title(themed.upcast_ref(), "Alpha"),
            ) {
                break (selected, unselected, themed_selected);
            }
            ctx.iteration(false);
            assert!(std::time::Instant::now() < deadline, "test titles did not map");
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
        let select = |view: &gtk::ListView| view.model().unwrap();
        let custom_model = select(&custom_pane.view);
        assert!(custom_model.select_item(0, true));
        assert!(select(&themed_pane.view).select_item(0, true));
        assert!(!has_explicit_style(&selected));
        assert!(has_explicit_style(&unselected));
        assert!(has_explicit_style(&themed_selected));
        let expected = PaletteColor::rgb(255, 224, 64).gdk();
        let color = WidgetExt::color(&selected);
        assert!((color.red() - expected.red()).abs() < 0.01);
        assert!((color.green() - expected.green()).abs() < 0.01);
        assert!((color.blue() - expected.blue()).abs() < 0.01);
        assert!(custom_model.unselect_item(0));
        assert!(has_explicit_style(&selected));
        window.close();
    }
}
