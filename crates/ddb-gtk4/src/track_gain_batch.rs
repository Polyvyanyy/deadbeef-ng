//! Review a fixed playlist selection before writing ReplayGain tags to FLAC.
#[path = "legacy_replaygain.rs"]
mod legacy_replaygain;

pub(crate) const SCAN_UNSCANNED: &str = "Scan Per-file Track Gain If Not Scanned…";
pub(crate) const REMOVE_INFORMATION: &str = "Remove ReplayGain Information…";
use crate::files::{
    ask, FileControl, FileReply, FileRequest, LegacyReplayGainScope, TrackGainBatchMode,
    TrackGainBatchOutcome, TrackGainBatchRow, TrackGainBatchTarget,
};
use ddb_core::{Control, PlaybackStatus};
use gtk::{gdk, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

const MODES: [(&str, TrackGainBatchMode); 3] = [
    ("Per-track gain", TrackGainBatchMode::PerTrack),
    ("Selection as one album", TrackGainBatchMode::SingleAlbum),
    ("Albums grouped by tags", TrackGainBatchMode::ByTags),
];

pub(crate) struct Actions {
    window: glib::WeakRef<gtk::ApplicationWindow>,
    notice: glib::WeakRef<gtk::Label>,
    current: glib::WeakRef<gtk::Window>,
    player: Arc<dyn Control>,
    service: Arc<dyn FileControl>,
}

impl Actions {
    pub(crate) fn new(
        window: &gtk::ApplicationWindow,
        notice: &gtk::Label,
        player: Arc<dyn Control>,
        service: Arc<dyn FileControl>,
    ) -> Rc<Self> {
        Rc::new(Self {
            window: window.downgrade(),
            notice: notice.downgrade(),
            current: glib::WeakRef::new(),
            player,
            service,
        })
    }

    pub(crate) fn open_release(
        &self,
        target: Result<TrackGainBatchTarget, String>,
        mode: crate::files::ReplayGainScanMode,
    ) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let service = self.service.clone();
        let window = window.upcast::<gtk::Window>();
        glib::spawn_future_local(async move {
            match target {
                Ok(target) => crate::release_ui::replay_gain(window, service, target, mode).await,
                Err(error) => crate::release_ui::report(&window, "ReplayGain", error).await,
            }
        });
    }

    pub(crate) fn has_legacy(&self) -> bool {
        self.service.can_edit_legacy_replaygain()
    }

    pub(crate) fn open_legacy(&self, scope: Result<LegacyReplayGainScope, String>) {
        if !self.has_legacy() {
            return;
        }
        if let Some(window) = self.current.upgrade() {
            if let Some(notice) = self.notice.upgrade() {
                notice.set_label("Finish or close the current ReplayGain review first.");
            }
            window.present();
            return;
        }
        let scope = match scope {
            Ok(scope) => scope,
            Err(error) => {
                if let Some(notice) = self.notice.upgrade() {
                    notice.set_label(&error);
                }
                return;
            }
        };
        if let Some(window) = self.window.upgrade() {
            let (dialog, _) = legacy_replaygain::Review::build(
                &window,
                self.player.clone(),
                self.service.clone(),
                scope,
            );
            self.current.set(Some(&dialog));
            dialog.present();
        }
    }

    pub(crate) fn append_legacy_rows(
        self: &Rc<Self>,
        menu: &gtk::Box,
        popup: &gtk::Popover,
        scan: Result<LegacyReplayGainScope, String>,
        remove: Result<LegacyReplayGainScope, String>,
    ) {
        for (caption, scope) in [(SCAN_UNSCANNED, scan), (REMOVE_INFORMATION, remove)] {
            let item = gtk::Button::with_label(caption);
            item.set_has_frame(false);
            let actions = self.clone();
            let popup = popup.downgrade();
            item.connect_clicked(move |_| {
                if let Some(popup) = popup.upgrade() {
                    popup.popdown();
                }
                actions.open_legacy(scope.clone());
            });
            menu.append(&item);
        }
    }

    pub(crate) fn open(&self, target: Result<TrackGainBatchTarget, String>) {
        if let Some(window) = self.current.upgrade() {
            window.present();
            return;
        }
        let target = match target {
            Ok(target) => target,
            Err(error) => {
                if let Some(notice) = self.notice.upgrade() {
                    notice.set_label(&error);
                }
                return;
            }
        };
        if let Some(window) = self.window.upgrade() {
            let (dialog, _) =
                Scanner::build(&window, self.player.clone(), self.service.clone(), target);
            self.current.set(Some(&dialog));
            dialog.present();
        }
    }
}

struct Scanner {
    target: TrackGainBatchTarget,
    service: Arc<dyn FileControl>,
    player: Arc<dyn Control>,
    mode: gtk::DropDown,
    scan: gtk::Button,
    cancel: gtk::Button,
    write: gtk::Button,
    status: gtk::Label,
    results: gtk::Box,
    running: RefCell<Option<Arc<AtomicBool>>>,
    ticket: Cell<Option<u64>>,
    writing: Cell<bool>,
    closed: Cell<bool>,
}

fn note(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .wrap(true)
        .build()
}

fn discard(service: Arc<dyn FileControl>, ticket: u64) {
    glib::MainContext::default().spawn_local(async move {
        let _ = ask(service, FileRequest::DiscardTrackGainBatch { ticket }).await;
    });
}

fn valid_review(
    mode: TrackGainBatchMode,
    expected_count: usize,
    rows: &[TrackGainBatchRow],
) -> bool {
    rows.len() == expected_count
        && rows.iter().all(|row| {
            row.track_db.is_finite()
                && row.track_peak.is_finite()
                && row.track_peak >= 0.0
                && match (mode, row.album_db, row.album_peak) {
                    (TrackGainBatchMode::PerTrack, None, None) => true,
                    (
                        TrackGainBatchMode::SingleAlbum | TrackGainBatchMode::ByTags,
                        Some(db),
                        Some(peak),
                    ) => db.is_finite() && peak.is_finite() && peak >= 0.0,
                    _ => false,
                }
        })
}

fn format_gain(gain: f64, peak: f64) -> String {
    format!("Gain {gain:+.2} dB   ·   Peak {peak:.6}")
}

impl Scanner {
    fn build(
        parent: &gtk::ApplicationWindow,
        player: Arc<dyn Control>,
        service: Arc<dyn FileControl>,
        target: TrackGainBatchTarget,
    ) -> (gtk::Window, Rc<Self>) {
        let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
        body.set_margin_top(12);
        body.set_margin_bottom(12);
        body.set_margin_start(12);
        body.set_margin_end(12);
        body.append(&note(&format!(
            "{} marked rows from one playlist. Scan reads the source files without changing tags. All rows must refer to distinct whole local FLAC files.",
            target.tracks.len()
        )));
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let captions = MODES.map(|(caption, _)| caption);
        let mode = gtk::DropDown::from_strings(&captions);
        mode.set_hexpand(true);
        mode.update_property(&[gtk::accessible::Property::Label("ReplayGain grouping mode")]);
        let scan = gtk::Button::with_label("Scan");
        let cancel = gtk::Button::with_label("Cancel Scan");
        let write = gtk::Button::with_label("Write Tags");
        write.add_css_class("suggested-action");
        let close = gtk::Button::with_label("Close");
        buttons.append(&mode);
        buttons.append(&scan);
        buttons.append(&cancel);
        buttons.append(&write);
        body.append(&buttons);
        let status = note("Choose a mode and scan. No tags will be written until you click Write Tags with playback stopped.");
        body.append(&status);
        let results = gtk::Box::new(gtk::Orientation::Vertical, 5);
        let scrolled = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&results)
            .build();
        body.append(&scrolled);
        close.set_halign(gtk::Align::End);
        body.append(&close);
        let window = gtk::Window::builder()
            .title("Scan ReplayGain")
            .transient_for(parent)
            .destroy_with_parent(true)
            .default_width(650)
            .default_height(395)
            .child(&body)
            .build();
        let scanner = Rc::new(Self {
            target,
            service,
            player,
            mode,
            scan,
            cancel,
            write,
            status,
            results,
            running: RefCell::new(None),
            ticket: Cell::new(None),
            writing: Cell::new(false),
            closed: Cell::new(false),
        });
        scanner.sync_buttons();
        let owner = scanner.clone();
        window.connect_close_request(move |_| owner.close_requested());
        let weak = window.downgrade();
        close.connect_clicked(move |_| {
            if let Some(window) = weak.upgrade() {
                window.close();
            }
        });
        let keys = gtk::EventControllerKey::new();
        let weak = window.downgrade();
        keys.connect_key_pressed(move |_, key, _, _| {
            if key != gdk::Key::Escape {
                return glib::Propagation::Proceed;
            }
            if let Some(window) = weak.upgrade() {
                window.close();
            }
            glib::Propagation::Stop
        });
        window.add_controller(keys);
        let weak = Rc::downgrade(&scanner);
        scanner.mode.connect_selected_notify(move |_| {
            if let Some(scanner) = weak.upgrade() {
                scanner.clear_review();
                scanner
                    .status
                    .set_label("Mode changed. Scan again before writing any tags.");
                scanner.sync_buttons();
            }
        });
        let weak = Rc::downgrade(&scanner);
        scanner.scan.connect_clicked(move |_| {
            if let Some(scanner) = weak.upgrade() {
                scanner.scan();
            }
        });
        let weak = Rc::downgrade(&scanner);
        scanner.cancel.connect_clicked(move |_| {
            if let Some(scanner) = weak.upgrade() {
                scanner.cancel_scan();
            }
        });
        let weak = Rc::downgrade(&scanner);
        scanner.write.connect_clicked(move |_| {
            if let Some(scanner) = weak.upgrade() {
                scanner.write();
            }
        });
        (window, scanner)
    }

    fn sync_buttons(&self) {
        let scan = self.running.borrow();
        let idle = scan.is_none() && !self.writing.get() && !self.closed.get();
        self.scan.set_sensitive(idle);
        self.mode.set_sensitive(idle);
        self.cancel.set_sensitive(
            scan.as_ref()
                .is_some_and(|flag| !flag.load(Ordering::Acquire)),
        );
        self.write
            .set_sensitive(idle && self.ticket.get().is_some());
    }

    fn clear_results(&self) {
        while let Some(child) = self.results.first_child() {
            self.results.remove(&child);
        }
    }

    fn clear_review(&self) {
        if let Some(ticket) = self.ticket.take() {
            discard(self.service.clone(), ticket);
        }
        self.clear_results();
    }

    fn close_requested(&self) -> glib::Propagation {
        if self.writing.get() {
            self.status
                .set_label("Writing tags cannot be cancelled. Wait for the per-file result.");
            return glib::Propagation::Stop;
        }
        self.closed.set(true);
        self.cancel_scan();
        self.clear_review();
        glib::Propagation::Proceed
    }

    fn cancel_scan(&self) {
        if let Some(cancel) = self.running.borrow().as_ref() {
            cancel.store(true, Ordering::Release);
            self.status
                .set_label("Cancelling the scan. No tags have been written.");
        }
        self.sync_buttons();
    }

    fn scan(self: &Rc<Self>) {
        if self.closed.get() || self.writing.get() || self.running.borrow().is_some() {
            return;
        }
        let Some(&(_, mode)) = MODES.get(self.mode.selected() as usize) else {
            return;
        };
        self.clear_review();
        let cancel = Arc::new(AtomicBool::new(false));
        self.running.replace(Some(cancel.clone()));
        self.sync_buttons();
        self.status
            .set_label("Scanning the fixed selection. No tags are being written.");
        let service = self.service.clone();
        let target = self.target.clone();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = ask(service.clone(), FileRequest::AnalyzeTrackGainBatch {
                target,
                mode,
                cancel: cancel.clone(),
            }).await;
            let cancelled = cancel.load(Ordering::Acquire);
            let Some(scanner) = weak.upgrade().filter(|scanner| !scanner.closed.get()) else {
                if let Ok(FileReply::TrackGainBatchPreview { ticket, .. }) = result {
                    discard(service, ticket);
                }
                return;
            };
            scanner.running.take();
            if cancelled {
                if let Ok(FileReply::TrackGainBatchPreview { ticket, .. }) = result {
                    discard(service, ticket);
                }
                scanner.status.set_label("Scan cancelled. No tags were written.");
            } else {
                match result {
                    Ok(FileReply::TrackGainBatchPreview { ticket, rows }) => {
                        if valid_review(mode, scanner.target.tracks.len(), &rows) {
                            scanner.ticket.set(Some(ticket));
                            scanner.show_review(&rows);
                            scanner.status.set_label("Review the proposed tags below. Stop playback before clicking Write Tags.");
                        } else {
                            discard(service, ticket);
                            scanner.status.set_label("The scan did not return a complete, valid review. No tags were written.");
                        }
                    }
                    Ok(_) => scanner.status.set_label("The scan did not return a review. No tags were written."),
                    Err(error) => scanner.status.set_label(&format!("Scan refused or failed: {error}. No tags were written.")),
                }
            }
            scanner.sync_buttons();
        });
    }

    fn show_review(&self, rows: &[TrackGainBatchRow]) {
        self.clear_results();
        for row in rows {
            let title = note(&row.title);
            title.set_selectable(true);
            title.add_css_class("heading");
            self.results.append(&title);
            let track = note(&format!(
                "Track: {}",
                format_gain(row.track_db, row.track_peak)
            ));
            self.results.append(&track);
            if let Some((db, peak)) = row.album_db.zip(row.album_peak) {
                self.results
                    .append(&note(&format!("Album: {}", format_gain(db, peak))));
            }
            self.results
                .append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        }
    }

    fn show_outcomes(&self, outcomes: &[TrackGainBatchOutcome]) {
        self.clear_results();
        for outcome in outcomes {
            let title = note(&outcome.file_name);
            title.set_selectable(true);
            title.add_css_class("heading");
            self.results.append(&title);
            self.results.append(&note(&outcome.result));
            self.results
                .append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        }
    }

    fn write(self: &Rc<Self>) {
        if self.closed.get() || self.running.borrow().is_some() || self.writing.get() {
            return;
        }
        if self.ticket.get().is_none() {
            return;
        }
        if self.player.snapshot().playhead.status != PlaybackStatus::Stopped {
            self.status
                .set_label("Stop playback in the main window first. No tags were written.");
            return;
        }
        let Some(ticket) = self.ticket.take() else {
            return;
        };
        self.writing.set(true);
        self.sync_buttons();
        self.status
            .set_label("Writing only the reviewed ReplayGain tags…");
        let service = self.service.clone();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = ask(service.clone(), FileRequest::ApplyTrackGainBatch { ticket }).await;
            if !matches!(&result, Ok(FileReply::TrackGainBatchSaved(_))) {
                discard(service, ticket);
            }
            let Some(scanner) = weak.upgrade() else { return; };
            scanner.writing.set(false);
            match result {
                Ok(FileReply::TrackGainBatchSaved(outcomes)) => {
                    scanner.show_outcomes(&outcomes);
                    let summary = if outcomes.len() == scanner.target.tracks.len() {
                        "Tag writing finished. Check each file's result below."
                    } else {
                        "The service returned an incomplete set of results. Check the files below before retrying."
                    };
                    scanner.status.set_label(summary);
                }
                Ok(_) => scanner.status.set_label("No complete tag-write receipt was returned. Review the sources before retrying."),
                Err(error) => scanner.status.set_label(&format!("Could not finish writing tags: {error}. Open a new review before retrying.")),
            }
            scanner.sync_buttons();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::TrackActionTarget;
    use ddb_core::{Command, Player};
    use ddb_plugin_api::{Track, TrackKey};
    use std::{
        sync::Mutex,
        time::{Duration, Instant},
    };

    const TEST_ROWS: usize = 2;

    fn fixture_rows(mode: TrackGainBatchMode) -> Vec<TrackGainBatchRow> {
        let measured_album = (mode != TrackGainBatchMode::PerTrack).then_some(-3.0);
        (0..TEST_ROWS)
            .map(|index| TrackGainBatchRow {
                title: format!("Fixture {index}"),
                track_db: -1.5,
                track_peak: 0.625,
                album_db: measured_album,
                album_peak: measured_album.map(|_| 0.75),
            })
            .collect()
    }

    #[derive(Default)]
    struct Probe {
        scanned: Mutex<Vec<(TrackGainBatchTarget, TrackGainBatchMode)>>,
        discarded: Mutex<Vec<u64>>,
        applied: Mutex<Vec<u64>>,
        pause_next: AtomicBool,
        released: AtomicBool,
    }

    impl FileControl for Probe {
        fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
            match request {
                FileRequest::AnalyzeTrackGainBatch { target, mode, .. } => {
                    let ticket = {
                        let mut calls = self.scanned.lock().unwrap();
                        calls.push((target, mode));
                        calls.len() as u64
                    };
                    if self.pause_next.swap(false, Ordering::AcqRel) {
                        let until = Instant::now() + Duration::from_secs(5);
                        while !self.released.load(Ordering::Acquire) {
                            if Instant::now() > until {
                                return Err("fixture did not release scan".into());
                            }
                            std::thread::sleep(Duration::from_millis(3));
                        }
                    }
                    Ok(FileReply::TrackGainBatchPreview {
                        ticket,
                        rows: fixture_rows(mode),
                    })
                }
                FileRequest::DiscardTrackGainBatch { ticket } => {
                    self.discarded.lock().unwrap().push(ticket);
                    Ok(FileReply::Done)
                }
                FileRequest::ApplyTrackGainBatch { ticket } => {
                    self.applied.lock().unwrap().push(ticket);
                    Ok(FileReply::TrackGainBatchSaved(vec![
                        TrackGainBatchOutcome {
                            file_name: "a.flac".into(),
                            result: "Saved".into(),
                        },
                        TrackGainBatchOutcome {
                            file_name: "b.flac".into(),
                            result: "Not attempted: fixture".into(),
                        },
                    ]))
                }
                _ => Err("unexpected batch request".into()),
            }
        }
    }

    fn await_gtk(mut ready: impl FnMut() -> bool) {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(7);
        while !ready() {
            for _ in 0..32 {
                if !context.pending() {
                    break;
                }
                context.iteration(false);
            }
            assert!(Instant::now() < deadline, "batch scanner did not settle");
            std::thread::sleep(Duration::from_millis(3));
        }
    }

    #[test]
    fn track_gain_batch_needs_a_complete_finite_review_and_both_album_values() {
        assert!(valid_review(
            TrackGainBatchMode::PerTrack,
            TEST_ROWS,
            &fixture_rows(TrackGainBatchMode::PerTrack)
        ));
        let mut rows = fixture_rows(TrackGainBatchMode::ByTags);
        assert!(valid_review(TrackGainBatchMode::ByTags, TEST_ROWS, &rows));
        assert!(!valid_review(TrackGainBatchMode::ByTags, 1, &rows));
        rows[0].album_peak = None;
        assert!(!valid_review(TrackGainBatchMode::ByTags, TEST_ROWS, &rows));
        rows[0].album_peak = Some(f64::NAN);
        assert!(!valid_review(TrackGainBatchMode::ByTags, TEST_ROWS, &rows));
    }

    #[test]
    fn track_gain_batch_gtk_discards_stale_reviews_and_writes_only_when_stopped() {
        if std::env::var("DDB_TEST_TRACK_GAIN_BATCH_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let player = Arc::new(Player::new());
        let tab = player.snapshot().active.unwrap();
        player
            .apply(Command::Insert {
                tab,
                at: None,
                tracks: ["a", "b"]
                    .map(|name| Track {
                        key: TrackKey {
                            uri: format!("/synthetic/{name}.flac"),
                            stream: None,
                            range: Default::default(),
                        },
                        sample_rate: Some(48_000),
                        tags: Default::default(),
                        cue: None,
                    })
                    .into(),
            })
            .unwrap();
        let snapshot = player.snapshot();
        let scope = snapshot.tabs.iter().find(|scope| scope.id == tab).unwrap();
        let target = TrackGainBatchTarget {
            tab,
            revision: scope.revision,
            tracks: scope
                .entries
                .iter()
                .map(|entry| TrackActionTarget {
                    entry: entry.id,
                    key: entry.track.key.clone(),
                })
                .collect(),
        };
        let first = target.tracks[0].entry;
        let service = Arc::new(Probe::default());
        let parent = gtk::ApplicationWindow::builder().build();
        parent.present();
        let (window, scanner) =
            Scanner::build(&parent, player.clone(), service.clone(), target.clone());
        window.present();

        assert!(!scanner.write.is_sensitive());
        scanner.scan.emit_clicked();
        await_gtk(|| scanner.ticket.get() == Some(1));
        assert!(service.applied.lock().unwrap().is_empty());
        assert_eq!(
            service.scanned.lock().unwrap()[0],
            (target.clone(), TrackGainBatchMode::PerTrack)
        );
        scanner.mode.set_selected(1);
        await_gtk(|| service.discarded.lock().unwrap().contains(&1));
        assert!(!scanner.write.is_sensitive());

        service.pause_next.store(true, Ordering::Release);
        scanner.scan.emit_clicked();
        await_gtk(|| service.scanned.lock().unwrap().len() == 2);
        scanner.cancel.emit_clicked();
        service.released.store(true, Ordering::Release);
        await_gtk(|| service.discarded.lock().unwrap().contains(&2));
        assert!(!scanner.write.is_sensitive());
        assert_eq!(
            service.scanned.lock().unwrap()[1].1,
            TrackGainBatchMode::SingleAlbum
        );

        scanner.mode.set_selected(2);
        scanner.scan.emit_clicked();
        await_gtk(|| scanner.ticket.get() == Some(3));
        assert_eq!(
            service.scanned.lock().unwrap()[2].1,
            TrackGainBatchMode::ByTags
        );
        player.apply(Command::PlayEntry(first)).unwrap();
        scanner.write.emit_clicked();
        assert!(scanner.status.label().contains("Stop playback"));
        assert!(service.applied.lock().unwrap().is_empty());
        player.apply(Command::Stop).unwrap();
        scanner.write.emit_clicked();
        await_gtk(|| scanner.status.label().contains("Check each file"));
        assert_eq!(*service.applied.lock().unwrap(), [3]);
        let mut text = String::new();
        let mut child = scanner.results.first_child();
        while let Some(widget) = child {
            child = widget.next_sibling();
            if let Ok(label) = widget.downcast::<gtk::Label>() {
                text.push_str(&label.label());
            }
        }
        assert!(text.contains("Not attempted: fixture"));
        assert!(!scanner.write.is_sensitive());

        scanner.scan.emit_clicked();
        await_gtk(|| scanner.ticket.get() == Some(4));
        window.close();
        await_gtk(|| service.discarded.lock().unwrap().contains(&4));
        parent.close();
    }
}
