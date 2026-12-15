use ddb_gtk4::{
    model::PlaylistModel,
    playlist::{Column, Grouping, PlaylistPane, PlaylistSettings},
};
use ddb_plugin_api::{Entry, EntryId, Track, TrackKey};
use gtk::{glib, prelude::*};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

fn row(id: u64, artist: &str, title: &str, album: &str) -> Entry {
    Entry {
        id: EntryId(id),
        track: Arc::new(Track {
            key: TrackKey {
                uri: format!("/fixture/{id}.flac"),
                stream: None,
                range: Default::default(),
            },
            sample_rate: None,
            tags: BTreeMap::from([
                ("artist".into(), vec![artist.into()]),
                ("title".into(), vec![title.into()]),
                ("album".into(), vec![album.into()]),
            ]),
            cue: None,
        }),
    }
}

fn await_gtk(check: impl Fn() -> bool) {
    let context = glib::MainContext::default();
    let until = Instant::now() + Duration::from_secs(6);
    while Instant::now() < until {
        for _ in 0..64 {
            if !context.pending() {
                break;
            }
            context.iteration(false);
        }
        if check() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(check(), "GTK state did not change before timeout");
}

fn has_label(widget: &gtk::Widget, text: &str) -> bool {
    if widget
        .downcast_ref::<gtk::Label>()
        .is_some_and(|label| label.is_mapped() && label.label() == text)
    {
        return true;
    }
    let mut child = widget.first_child();
    while let Some(item) = child.take() {
        if has_label(&item, text) {
            return true;
        }
        child = item.next_sibling();
    }
    false
}

#[test]
fn playlist_formats_searches_and_keeps_a_large_model_virtualized() {
    if std::env::var_os("DDB_TEST_GTK").is_none() {
        return;
    }
    gtk::init().expect("run the graphical smoke test under Xvfb");
    let activations = Rc::new(RefCell::new(Vec::new()));
    let received = activations.clone();
    let source = PlaylistModel::default();
    let mut settings = PlaylistSettings::default();
    settings.columns[0] = Column {
        title: "Computed title".into(),
        format: "$rgb(64,80,128)$if(%album%,%title%' by '%artist%,%filename%)".into(),
        expand: true,
        right_aligned: false,
    };
    settings.grouping = Some(Grouping {
        key: "%album%".into(),
        label: "%album%".into(),
    });
    let pane = PlaylistPane::new(&source, &settings, move |entry| {
        received.borrow_mut().push(entry.id)
    })
    .unwrap();
    let window = gtk::Window::builder()
        .default_width(800)
        .default_height(400)
        .child(&pane.widget)
        .build();
    let model = pane.view.model().unwrap();
    let view = pane.view.clone().upcast::<gtk::Widget>();
    window.present();

    source.replace_named(
        vec![
            row(8, "A", "First", "Live"),
            row(9, "B", "Second", "Live"),
            row(10, "C", "Final", "Studio"),
        ]
        .into(),
        "Small",
    );
    await_gtk(|| model.n_items() == 5 && has_label(&view, "Second by B"));
    assert!(has_label(&view, "Live · 2 tracks"));
    pane.view.emit_by_name::<()>("activate", &[&0_u32]); // section is not playable
    assert!(activations.borrow().is_empty());
    pane.search_bar.set_search_mode(true);
    pane.search.set_text("artist:B");
    await_gtk(|| model.n_items() == 2 && has_label(&view, "Second by B"));
    pane.view.emit_by_name::<()>("activate", &[&1_u32]);
    assert_eq!(&*activations.borrow(), &[EntryId(9)]);
    assert_eq!(source.n_items(), 3);

    let mode = pane
        .search_bar
        .child()
        .and_then(|row| row.last_child())
        .and_downcast::<gtk::DropDown>()
        .unwrap();
    mode.set_selected(1);
    pane.search.set_text("Finl");
    await_gtk(|| model.n_items() == 2 && has_label(&view, "Final by C"));
    mode.set_selected(2);
    pane.search.set_text("title:Fi*st");
    await_gtk(|| model.n_items() == 2 && has_label(&view, "First by A"));
    mode.set_selected(3);
    pane.search.set_text("^Fi(rst|nal)$");
    await_gtk(|| {
        model.n_items() == 4 && has_label(&view, "First by A") && has_label(&view, "Final by C")
    });

    mode.set_selected(0);
    pane.search.set_text("artist:A");
    source.replace_named(
        vec![row(42, "A", "Different tab", "Next")].into(),
        "Changed while searching",
    );
    await_gtk(|| model.n_items() == 2 && has_label(&view, "Different tab by A"));
    pane.view.emit_by_name::<()>("activate", &[&1_u32]);
    assert_eq!(&*activations.borrow(), &[EntryId(9), EntryId(42)]);

    pane.search_bar.set_search_mode(false);
    let track = row(0, "Many", "Virtual fixture", "");
    let rows = (0..100_000)
        .map(|id| Entry {
            id: EntryId(id),
            track: track.track.clone(),
        })
        .collect::<Vec<_>>();
    let before = pane.materialized_rows();
    source.replace_named(rows.into(), "Large");
    await_gtk(|| model.n_items() == 100_000 && pane.materialized_rows() > before);
    let viewport = pane
        .widget
        .last_child()
        .and_downcast::<gtk::ScrolledWindow>()
        .unwrap();
    let adjustment = viewport.vadjustment();
    await_gtk(|| adjustment.upper() > 10_000.0);
    let initial_viewport = pane.materialized_rows();
    adjustment.set_value(adjustment.upper() / 2.0);
    await_gtk(|| pane.materialized_rows() > initial_viewport);
    assert!(
        pane.materialized_rows() - before < 2_000,
        "GTK constructed {} row objects when jumping through the playlist",
        pane.materialized_rows() - before,
    );

    window.close();
}
