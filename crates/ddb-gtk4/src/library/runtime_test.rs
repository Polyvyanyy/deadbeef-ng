//! Invoked by the existing isolated GTK library test, on its GTK thread.
use super::*;
use crate::files::LibraryPage;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
        Mutex,
    },
    time::{Duration, Instant},
};

fn status(
    generation: u64,
    mode: LibraryRuntimeMode,
    revision: Option<u64>,
) -> LibraryRuntimeStatus {
    LibraryRuntimeStatus {
        generation,
        mode,
        revision,
        progress: None,
    }
}

struct Probe {
    state: Mutex<LibraryRuntimeStatus>,
    status_reads: AtomicUsize,
    pages: AtomicUsize,
    scans: AtomicUsize,
    release_old: AtomicBool,
    returned_old: AtomicBool,
    selections: Mutex<Vec<(LibrarySelection, bool)>>,
}

impl Probe {
    fn set(&self, generation: u64, mode: LibraryRuntimeMode, revision: Option<u64>) {
        *self.state.lock().unwrap() = status(generation, mode, revision);
    }
}

impl FileControl for Probe {
    fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
        use LibraryRuntimeMode as Mode;
        let state = *self.state.lock().unwrap();
        match request {
            FileRequest::LibraryRuntimeStatus => {
                self.status_reads.fetch_add(1, Relaxed);
                Ok(FileReply::LibraryRuntimeStatus(state))
            }
            FileRequest::LibraryRescan if state.mode == Mode::NeedsScan => {
                self.scans.fetch_add(1, Relaxed);
                self.set(state.generation, Mode::Scanning, None);
                Ok(FileReply::Done)
            }
            FileRequest::LibraryGroups { albums: true, .. } => {
                let revision = state.revision.ok_or("No committed library index")?;
                self.pages.fetch_add(1, Relaxed);
                if revision == 70 {
                    // Hold an actual old response until after the visual
                    // surface acknowledges a different activation generation.
                    let deadline = Instant::now() + Duration::from_secs(6);
                    while !self.release_old.load(Relaxed) {
                        if Instant::now() > deadline {
                            return Err("Fixture did not release the old page".into());
                        }
                        std::thread::sleep(Duration::from_millis(3));
                    }
                    self.returned_old.store(true, Relaxed);
                }
                Ok(FileReply::LibraryGroups(LibraryPage {
                    revision,
                    groups: vec![LibraryGroup {
                        key: fixture_key(revision),
                        track_count: 1,
                        artwork: None,
                    }],
                    has_more: false,
                }))
            }
            FileRequest::LibraryArtwork(_) => Ok(FileReply::LibraryArtwork(None)),
            FileRequest::LibrarySelect { selection, play } => {
                self.selections.lock().unwrap().push((selection, play));
                Ok(FileReply::Done)
            }
            _ => Err(format!("Unexpected runtime fixture request: {request:?}")),
        }
    }
}

fn fixture_key(revision: u64) -> LibraryGroupKey {
    LibraryGroupKey::Album {
        artist: Some("Synthetic".into()),
        title: Some(format!("Index {revision}")),
    }
}

fn find(root: &gtk::Widget, matches: &dyn Fn(&gtk::Widget) -> bool) -> Option<gtk::Widget> {
    if matches(root) {
        return Some(root.clone());
    }
    std::iter::successors(root.first_child(), WidgetExt::next_sibling)
        .find_map(|child| find(&child, matches))
}

#[track_caller]
fn wait(mut ready: impl FnMut() -> bool) {
    let context = glib::MainContext::default();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready() {
        for _ in 0..24 {
            if !context.pending() {
                break;
            }
            context.iteration(false);
        }
        assert!(
            Instant::now() < deadline,
            "Media Library lifecycle did not settle"
        );
        std::thread::sleep(Duration::from_millis(4));
    }
}

pub(super) fn check_gtk_lifecycle() {
    use LibraryRuntimeMode as Mode;
    let probe = Arc::new(Probe {
        state: Mutex::new(status(1, Mode::Disabled, None)),
        status_reads: AtomicUsize::default(),
        pages: AtomicUsize::default(),
        scans: AtomicUsize::default(),
        release_old: AtomicBool::default(),
        returned_old: AtomicBool::default(),
        selections: Mutex::default(),
    });
    let window = gtk::ApplicationWindow::builder()
        .default_width(500)
        .default_height(360)
        .build();
    let layout = gtk::Notebook::new();
    let other = gtk::Label::new(Some("Other Design panel"));
    let library = panel(&window, probe.clone(), true);
    layout.append_page(&other, Some(&gtk::Label::new(Some("Other"))));
    layout.append_page(&library, Some(&gtk::Label::new(Some("Library covers"))));
    window.set_child(Some(&layout));

    let shown = |text: &str| {
        find(library.upcast_ref(), &|widget| {
            widget
                .downcast_ref::<gtk::Label>()
                .is_some_and(|label| label.is_mapped() && label.label().contains(text))
        })
        .is_some()
    };
    let button = |pattern: &str| {
        find(library.upcast_ref(), &|widget| {
            widget.downcast_ref::<gtk::Button>().is_some_and(|button| {
                button.label().as_deref() == Some(pattern)
                    || button.tooltip_text().as_deref() == Some(pattern)
            })
        })
        .and_downcast::<gtk::Button>()
        .unwrap()
    };
    let refresh = button("Refresh");
    let add = button("Add Folder…");
    let scrolled = library
        .last_child()
        .and_downcast::<gtk::ScrolledWindow>()
        .unwrap();
    let grid = || scrolled.child().and_downcast::<gtk::GridView>();

    window.present();
    wait(|| other.is_mapped());
    assert!(!library.is_mapped());
    assert_eq!(probe.status_reads.load(Relaxed), 0);
    layout.set_current_page(Some(1));
    wait(|| shown("Media Library is disabled"));
    assert!(!refresh.is_sensitive() && !add.is_sensitive());
    refresh.emit_clicked();
    assert_eq!(probe.pages.load(Relaxed), 0);
    assert_eq!(probe.scans.load(Relaxed), 0);

    probe.set(2, Mode::NeedsScan, None);
    wait(|| shown("Choose Refresh"));
    assert!(refresh.is_sensitive() && add.is_sensitive());
    assert_eq!(probe.pages.load(Relaxed), 0);
    assert_eq!(
        probe.scans.load(Relaxed),
        0,
        "Enable must not trigger a scan"
    );
    refresh.emit_clicked();
    refresh.emit_clicked();
    wait(|| shown("Scanning Media Library"));
    assert_eq!(probe.scans.load(Relaxed), 1);
    assert!(!refresh.is_sensitive() && !add.is_sensitive());

    probe.set(2, Mode::Ready, Some(70));
    wait(|| probe.pages.load(Relaxed) == 1);
    probe.set(3, Mode::Stopping, None);
    wait(|| shown("Stopping Media Library"));
    assert!(!refresh.is_sensitive() && !add.is_sensitive());
    probe.release_old.store(true, Relaxed);
    wait(|| probe.returned_old.load(Relaxed));

    probe.set(3, Mode::Disabled, None);
    wait(|| shown("Media Library is disabled"));
    assert!(
        grid().is_none(),
        "old response must not repopulate the disabled surface"
    );
    assert!(probe.selections.lock().unwrap().is_empty());

    probe.set(4, Mode::Ready, Some(71));
    wait(|| grid().is_some());
    let ready = grid().unwrap();
    let selection = ready
        .model()
        .and_downcast::<gtk::SingleSelection>()
        .unwrap();
    assert_eq!(selection.selected(), gtk::INVALID_LIST_POSITION);
    selection.set_selected(0);
    wait(|| probe.selections.lock().unwrap().len() == 1);

    probe.set(4, Mode::Scanning, Some(71));
    wait(|| shown("Refreshing Media Library"));
    assert!(!refresh.is_sensitive() && !add.is_sensitive());
    assert_eq!(grid(), Some(ready.clone()));
    assert_eq!(selection.selected(), 0);
    probe.set(4, Mode::Ready, Some(71));
    wait(|| refresh.is_sensitive() && add.is_sensitive());
    assert_eq!(grid(), Some(ready));
    {
        let selections = probe.selections.lock().unwrap();
        assert_eq!(selections.len(), 1);
        let (chosen, play) = &selections[0];
        assert_eq!(chosen.revision, 71);
        assert!(chosen.filter.is_empty());
        assert_eq!(chosen.key, fixture_key(71));
        assert!(!play);
    }

    layout.set_current_page(Some(0));
    wait(|| !library.is_mapped());
    let polls = probe.status_reads.load(Relaxed);
    probe.set(5, Mode::Disabled, None);
    let next_tick = Instant::now() + Duration::from_millis(1150);
    wait(|| Instant::now() >= next_tick);
    assert_eq!(
        probe.status_reads.load(Relaxed),
        polls,
        "hidden panel must not poll"
    );
    layout.set_current_page(Some(1));
    wait(|| shown("Media Library is disabled"));
    assert!(grid().is_none());
    assert_eq!(probe.pages.load(Relaxed), 2);
    assert_eq!(probe.selections.lock().unwrap().len(), 1);
    window.close();
}
