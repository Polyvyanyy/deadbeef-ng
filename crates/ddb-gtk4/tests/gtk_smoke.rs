use ddb_core::{PlaybackStatus, Playhead};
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

fn count_matching(widget: &gtk::Widget, matches: &impl Fn(&gtk::Widget) -> bool) -> usize {
    let mut total = usize::from(widget.is_mapped() && matches(widget));
    let mut child = widget.first_child();
    while let Some(item) = child.take() {
        total += count_matching(&item, matches);
        child = item.next_sibling();
    }
    total
}

fn markers(widget: &gtk::Widget, name: &str) -> usize {
    count_matching(widget, &|widget| {
        widget.has_css_class("ddb-playback-marker")
            && widget
                .downcast_ref::<gtk::Image>()
                .is_some_and(|image| image.icon_name().as_deref() == Some(name))
    })
}

fn has_queue_marker(widget: &gtk::Widget, title: &str, positions: &str) -> bool {
    count_matching(widget, &|row| {
        row.has_css_class("ddb-track-cells")
            && has_label(row, title)
            && count_matching(row, &|marker| {
                marker.has_css_class("ddb-queue-marker")
                    && marker
                        .downcast_ref::<gtk::Label>()
                        .is_some_and(|label| label.label() == positions)
            }) == 1
    }) == 1
}

fn find_mapped(root: &gtk::Widget, matches: &impl Fn(&gtk::Widget) -> bool) -> Option<gtk::Widget> {
    if root.is_mapped() && matches(root) {
        return Some(root.clone());
    }
    let mut child = root.first_child();
    while let Some(widget) = child.take() {
        child = widget.next_sibling();
        if let Some(found) = find_mapped(&widget, matches) {
            return Some(found);
        }
    }
    None
}

fn check_status_column_alignment(pane: &PlaylistPane, view: &gtk::Widget) {
    let panel = pane.widget.upcast_ref::<gtk::Widget>();
    let header = find_mapped(panel, &|w| w.has_css_class("ddb-playlist-header")).unwrap();
    let row = find_mapped(view, &|w| {
        w.has_css_class("ddb-track-cells") && has_label(w, "First by A")
    })
    .unwrap();
    let status = row.first_child().unwrap();
    assert!(status.has_css_class("ddb-playback-cell"));
    assert!(status.property::<bool>("hexpand-set"));
    assert!(!status.property::<bool>("hexpand"));
    let queue_label = status.last_child().and_downcast::<gtk::Label>().unwrap();
    assert_eq!(
        queue_label.property::<gtk::pango::EllipsizeMode>("ellipsize"),
        gtk::pango::EllipsizeMode::End,
    );
    // Header children also include the dividers between adjacent columns.
    let next_header = std::iter::successors(header.first_child(), |child| child.next_sibling())
        .filter_map(|child| child.downcast::<gtk::Label>().ok())
        .nth(1)
        .expect("the first text heading follows the playback heading");
    let next_cell = status.next_sibling().unwrap();
    await_gtk(|| {
        next_header
            .compute_bounds(panel)
            .zip(next_cell.compute_bounds(panel))
            .is_some_and(|(header, cell)| {
                header.width() > 0.0 && cell.width() > 0.0 && (header.x() - cell.x()).abs() <= 8.0
            })
    });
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
    settings.columns.insert(
        1,
        Column {
            title: "Computed title".into(),
            format: "$rgb(64,80,128)$if(%album%,%title%' by '%artist%,%filename%)".into(),
            sort_format: None,
            playback_marker: false,
            expand: true,
            right_aligned: false,
            center_aligned: false,
            width_chars: None,
            lock_width: false,
            lock_sorting: false,
        },
    );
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

    let first_tab: Arc<[Entry]> = vec![
        row(8, "A", "First", "Live"),
        row(9, "B", "Second", "Live"),
        row(10, "C", "Final", "Studio"),
    ]
    .into();
    source.replace_named(first_tab.clone(), "Small");
    await_gtk(|| model.n_items() == 5 && has_label(&view, "Second by B"));
    assert!(has_label(&view, "Live · 2 tracks"));
    check_status_column_alignment(&pane, &view);
    let marker_count =
        || count_matching(&view, &|widget| widget.has_css_class("ddb-current-track"));
    let expected_current = || {
        count_matching(&view, &|widget| {
            widget.has_css_class("ddb-current-track") && has_label(widget, "Second by B")
        }) == 1
    };
    let before_play = pane.materialized_rows();
    let queue: Arc<[EntryId]> = Arc::from([EntryId(8), EntryId(9), EntryId(8)]);
    source.reflect_playback(&Playhead::default(), &queue);
    await_gtk(|| {
        has_queue_marker(&view, "First by A", "(1,3)")
            && has_queue_marker(&view, "Second by B", "(2)")
    });
    check_status_column_alignment(&pane, &view);
    assert_eq!(marker_count(), 0, "the queue does not make a track current");
    assert_eq!(pane.materialized_rows(), before_play);
    let mut head = Playhead {
        entry: Some(EntryId(9)),
        status: PlaybackStatus::Playing,
        ..Default::default()
    };
    source.reflect_playhead(&head);
    await_gtk(|| markers(&view, "media-playback-start-symbolic") == 1 && marker_count() == 1);
    assert!(has_queue_marker(&view, "First by A", "(1,3)"));
    assert!(!has_queue_marker(&view, "Second by B", "(2)"));
    check_status_column_alignment(&pane, &view);
    head.position_frames = 8_000;
    head.status = PlaybackStatus::Paused;
    source.reflect_playhead(&head);
    await_gtk(|| markers(&view, "media-playback-pause-symbolic") == 1 && marker_count() == 1);
    assert!(!has_queue_marker(&view, "Second by B", "(2)"));
    assert_eq!(
        pane.materialized_rows(),
        before_play,
        "pause must not rebuild rows"
    );
    source.replace_named(vec![row(20, "A", "Elsewhere", "Elsewhere")].into(), "Other");
    await_gtk(|| has_label(&view, "Elsewhere by A") && marker_count() == 0);
    assert!(!has_queue_marker(&view, "Elsewhere by A", "(1,3)"));
    source.replace_named(first_tab, "Small");
    await_gtk(|| {
        expected_current()
            && markers(&view, "media-playback-pause-symbolic") == 1
            && has_queue_marker(&view, "First by A", "(1,3)")
    });
    head.status = PlaybackStatus::Stopped;
    source.reflect_playhead(&head);
    await_gtk(|| marker_count() == 0 && has_queue_marker(&view, "Second by B", "(2)"));
    let before_queue_edit = pane.materialized_rows();
    source.reflect_playback(&head, &Arc::from([EntryId(9)]));
    await_gtk(|| has_queue_marker(&view, "Second by B", "(1)"));
    assert!(!has_queue_marker(&view, "First by A", "(1,3)"));
    source.reflect_playback(&head, &Arc::from([]));
    await_gtk(|| !has_queue_marker(&view, "Second by B", "(1)"));
    assert_eq!(pane.materialized_rows(), before_queue_edit);

    pane.view.emit_by_name::<()>("activate", &[&0_u32]); // section is not playable
    assert!(activations.borrow().is_empty());
    pane.search_bar.set_search_mode(true);
    pane.search.set_text("artist:B");
    await_gtk(|| model.n_items() == 2 && has_label(&view, "Second by B"));
    pane.view.emit_by_name::<()>("activate", &[&1_u32]);
    assert_eq!(&*activations.borrow(), &[EntryId(9)]);
    assert_eq!(source.n_items(), 3);

    let search_row = pane
        .search_bar
        .child()
        .and_downcast::<gtk::Box>()
        .expect("the playlist search bar contains its controls");
    let mut pickers = std::iter::successors(search_row.first_child(), |child| child.next_sibling())
        .filter_map(|child| child.downcast::<gtk::DropDown>().ok());
    let mode = pickers
        .next()
        .expect("the search row contains a mode picker");
    assert!(pickers.next().is_none(), "the search mode picker is unique");
    let modes = mode
        .model()
        .and_downcast::<gtk::StringList>()
        .expect("the search mode picker exposes its labels");
    let expected = ["Text", "Fuzzy", "Wildcards", "Regular expression"];
    assert_eq!(modes.n_items() as usize, expected.len());
    for (index, name) in expected.into_iter().enumerate() {
        assert_eq!(modes.string(index as u32).as_deref(), Some(name));
    }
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
        .view
        .ancestor(gtk::ScrolledWindow::static_type())
        .and_downcast::<gtk::ScrolledWindow>()
        .expect("the playlist list view must be inside a scrolling viewport");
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
