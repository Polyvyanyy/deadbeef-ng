//! Appearance settings that affect the virtualized playlist, not the desktop theme.
use crate::{
    files::{AppearanceSettings, PlaylistDensity},
    preferences::{heading, note, page},
};
use gtk::prelude::*;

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
}

pub(crate) struct AppearancePage {
    pub widget: gtk::Box,
    density: gtk::DropDown,
    alternating_rows: gtk::CheckButton,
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
        Self {
            widget,
            density,
            alternating_rows,
        }
    }

    pub(crate) fn values(&self) -> AppearanceSettings {
        AppearanceSettings {
            playlist_density: DENSITIES
                .get(self.density.selected() as usize)
                .copied()
                .unwrap_or_default(),
            alternating_rows: self.alternating_rows.is_active(),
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
}
