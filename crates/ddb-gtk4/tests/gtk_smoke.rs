use ddb_gtk4::{model::PlaylistModel, playlist_view};
use ddb_plugin_api::{Entry, EntryId, Track, TrackKey};
use gtk::{glib, prelude::*};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[test]
fn large_playlist_does_not_create_a_widget_for_each_track() {
    if std::env::var_os("DDB_TEST_GTK").is_none() {
        return;
    }
    gtk::init().expect("run the graphical smoke test under Xvfb");
    let track = Arc::new(Track {
        key: TrackKey {
            uri: "fixture.flac".into(),
            stream: None,
            range: Default::default(),
        },
        sample_rate: None,
        tags: Default::default(),
        cue: None,
    });
    let rows = (0..100_000)
        .map(|id| Entry {
            id: EntryId(id),
            track: track.clone(),
        })
        .collect::<Vec<_>>();
    let model = PlaylistModel::default();
    model.replace(rows.into());
    assert_eq!(model.n_items(), 100_000);
    assert_eq!(model.materialized(), 0);
    let view = playlist_view(&model, |_| {});
    let scroll = gtk::ScrolledWindow::builder().child(&view).build();
    let window = gtk::Window::builder()
        .default_width(550)
        .default_height(350)
        .child(&scroll)
        .build();
    window.present();
    let context = glib::MainContext::default();
    let timeout = Instant::now() + Duration::from_millis(300);
    while Instant::now() < timeout {
        while context.pending() {
            context.iteration(false);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(model.materialized() > 0);
    assert!(
        model.materialized() < 2_000,
        "GTK requested {} rows",
        model.materialized()
    );
    window.close();
}
