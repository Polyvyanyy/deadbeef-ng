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
    use gtk::{gio, glib};

    #[test]
    fn gtk_playlist_spacing_changes_row_measurement_without_changing_text() {
        if std::env::var("DDB_TEST_APPEARANCE_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let app = gtk::Application::builder()
            .application_id("io.github.deadbeef_rs.appearance_test")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let measure = |playlist_density, alternating_rows| {
            let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.add_css_class("ddb-track-cells");
            let title = gtk::Label::new(Some("Known playlist title"));
            row.append(&title);
            root.append(&row);
            decorate(
                &root,
                AppearanceSettings {
                    playlist_density,
                    alternating_rows,
                },
            );
            let window = gtk::ApplicationWindow::builder()
                .application(&app)
                .default_width(400)
                .default_height(140)
                .child(&root)
                .build();
            crate::chrome::style(&window);
            window.present();
            let context = glib::MainContext::default();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while row.height() == 0 {
                context.iteration(false);
                assert!(
                    std::time::Instant::now() < deadline,
                    "row was not allocated"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert_eq!(root.has_css_class("ddb-alternating"), alternating_rows);
            assert_eq!(title.text(), "Known playlist title");
            let height = row.height();
            window.close();
            height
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
