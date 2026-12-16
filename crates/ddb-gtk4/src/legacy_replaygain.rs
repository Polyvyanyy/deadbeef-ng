//! Explicit read-only review before a legacy ReplayGain tag change.
use super::{format_gain, note, valid_review};
use crate::files::{
    ask, FileControl, FileReply, FileRequest, LegacyReplayGainReview, LegacyReplayGainRow,
    LegacyReplayGainScope, TrackGainBatchMode, TrackGainBatchOutcome,
};
use ddb_core::{replaygain_write::MAX_FLAC_REPLAYGAIN_BATCH_FILES, Control, PlaybackStatus};
use gtk::{gdk, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    path::Path,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

const RG_FIELDS: [&str; 4] = [
    "REPLAYGAIN_TRACK_GAIN",
    "REPLAYGAIN_TRACK_PEAK",
    "REPLAYGAIN_ALBUM_GAIN",
    "REPLAYGAIN_ALBUM_PEAK",
];

pub(super) struct Review {
    scope: LegacyReplayGainScope,
    player: Arc<dyn Control>,
    service: Arc<dyn FileControl>,
    preview: gtk::Button,
    cancel: gtk::Button,
    apply: gtk::Button,
    status: gtk::Label,
    results: gtk::Box,
    pending: RefCell<Option<Arc<AtomicBool>>>,
    ticket: Cell<Option<(u64, usize)>>,
    applying: Cell<bool>,
    closed: Cell<bool>,
}

fn is_remove(scope: &LegacyReplayGainScope) -> bool {
    matches!(scope, LegacyReplayGainScope::RemoveMarked(_))
}

fn valid_receipt(scope: &LegacyReplayGainScope, review: &LegacyReplayGainReview) -> bool {
    let skips = &review.skips;
    let accounted = [
        skips.already_scanned,
        skips.unsupported,
        skips.duplicate,
        skips.unavailable,
        skips.unchanged,
    ]
    .into_iter()
    .try_fold(review.rows.len(), usize::checked_add);
    if accounted != Some(review.scanned)
        || review.scanned > MAX_FLAC_REPLAYGAIN_BATCH_FILES
        || review.rows.is_empty() != review.ticket.is_none()
        || review.ticket == Some(0)
    {
        return false;
    }
    if matches!(scope, LegacyReplayGainScope::RemoveMarked(target) if target.tracks.len() != review.scanned)
    {
        return false;
    }
    review.rows.iter().all(|row| match row {
        LegacyReplayGainRow::Write(row) if !is_remove(scope) => {
            valid_review(TrackGainBatchMode::PerTrack, 1, std::slice::from_ref(row))
        }
        LegacyReplayGainRow::Remove { file_name, fields } if is_remove(scope) => {
            Path::new(file_name).is_absolute()
                && !fields.is_empty()
                && fields.len() <= RG_FIELDS.len()
                && fields.iter().enumerate().all(|(index, field)| {
                    RG_FIELDS.contains(&field.as_str()) && !fields[..index].contains(field)
                })
        }
        _ => false,
    })
}

fn discard(service: Arc<dyn FileControl>, ticket: u64) {
    glib::MainContext::default().spawn_local(async move {
        let _ = ask(service, FileRequest::DiscardLegacyReplayGain { ticket }).await;
    });
}

fn display_name(value: &str) -> String {
    value.chars().fold(String::new(), |mut text, ch| {
        if ch.is_control() {
            text.extend(ch.escape_default());
        } else {
            text.push(ch);
        }
        text
    })
}

impl Review {
    pub(super) fn build(
        parent: &gtk::ApplicationWindow,
        player: Arc<dyn Control>,
        service: Arc<dyn FileControl>,
        scope: LegacyReplayGainScope,
    ) -> (gtk::Window, Rc<Self>) {
        let remove = is_remove(&scope);
        let description = match &scope {
            LegacyReplayGainScope::UnscannedPlaylist { .. } => format!(
                "Inspect the entire active playlist, regardless of marks or search. At most {MAX_FLAC_REPLAYGAIN_BATCH_FILES} rows. Already-present Track Gain and all Album Gain fields are kept."
            ),
            LegacyReplayGainScope::RemoveMarked(target) => format!(
                "Only the {} marked rows captured from this playlist are in scope. Preview lists exact file paths and ReplayGain fields before any removal.",
                target.tracks.len()
            ),
        };

        let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
        body.set_margin_top(12);
        body.set_margin_bottom(12);
        body.set_margin_start(12);
        body.set_margin_end(12);
        body.append(&note(&description));
        body.append(&note("Only whole local native FLAC files are eligible. DSF, CUE and other ranges, and remote files are not processed. No tags change without an explicit action while playback is stopped."));
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let preview = gtk::Button::with_label(if remove {
            "Preview Removal"
        } else {
            "Preview Scan"
        });
        let cancel = gtk::Button::with_label("Cancel Preview");
        let apply = gtk::Button::with_label(if remove { "Remove Tags" } else { "Write Tags" });
        apply.add_css_class(if remove {
            "destructive-action"
        } else {
            "suggested-action"
        });
        for button in [&preview, &cancel, &apply] {
            buttons.append(button);
        }
        body.append(&buttons);
        let status = note("Preview is read-only. No tags have been written.");
        body.append(&status);
        let results = gtk::Box::new(gtk::Orientation::Vertical, 5);
        let scrolled = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&results)
            .build();
        body.append(&scrolled);
        let close = gtk::Button::with_label("Close");
        close.set_halign(gtk::Align::End);
        body.append(&close);
        let window = gtk::Window::builder()
            .title(if remove {
                "Remove ReplayGain Information"
            } else {
                "Scan Per-file Track Gain If Not Scanned"
            })
            .transient_for(parent)
            .destroy_with_parent(true)
            .default_width(685)
            .default_height(450)
            .child(&body)
            .build();
        let review = Rc::new(Self {
            scope,
            player,
            service,
            preview,
            cancel,
            apply,
            status,
            results,
            pending: RefCell::new(None),
            ticket: Cell::new(None),
            applying: Cell::new(false),
            closed: Cell::new(false),
        });
        review.sync_buttons();

        let owner = review.clone();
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

        let weak = Rc::downgrade(&review);
        review.preview.connect_clicked(move |_| {
            if let Some(review) = weak.upgrade() {
                review.read();
            }
        });
        let weak = Rc::downgrade(&review);
        review.cancel.connect_clicked(move |_| {
            if let Some(review) = weak.upgrade() {
                review.cancel_pending();
            }
        });
        let weak = Rc::downgrade(&review);
        review.apply.connect_clicked(move |_| {
            if let Some(review) = weak.upgrade() {
                review.apply();
            }
        });
        (window, review)
    }

    fn sync_buttons(&self) {
        let pending = self.pending.borrow();
        let idle = pending.is_none() && !self.closed.get() && !self.applying.get();
        self.preview.set_sensitive(idle);
        self.apply
            .set_sensitive(idle && self.ticket.get().is_some());
        self.cancel.set_sensitive(
            pending
                .as_ref()
                .is_some_and(|flag| !self.closed.get() && !flag.load(Ordering::Acquire)),
        );
    }

    fn clear_results(&self) {
        while let Some(child) = self.results.first_child() {
            self.results.remove(&child);
        }
    }

    fn discard_previous(&self) {
        if let Some((ticket, _)) = self.ticket.take() {
            discard(self.service.clone(), ticket);
        }
    }

    fn cancel_pending(&self) {
        if let Some(flag) = self.pending.borrow().as_ref() {
            flag.store(true, Ordering::Release);
            self.status
                .set_label("Cancelling the preview. No tags were written.");
        }
        self.sync_buttons();
    }

    fn close_requested(&self) -> glib::Propagation {
        if self.applying.get() {
            self.status
                .set_label("Tag changes are in progress. Wait for results before closing.");
            return glib::Propagation::Stop;
        }
        self.closed.set(true);
        self.discard_previous();
        self.cancel_pending();
        glib::Propagation::Proceed
    }

    fn read(self: &Rc<Self>) {
        if self.closed.get() || self.applying.get() || self.pending.borrow().is_some() {
            return;
        }
        self.discard_previous();
        self.clear_results();
        let cancel = Arc::new(AtomicBool::new(false));
        self.pending.replace(Some(cancel.clone()));
        self.sync_buttons();
        self.status
            .set_label("Checking the captured playlist scope. No tags are being written.");

        let service = self.service.clone();
        let scope = self.scope.clone();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = ask(
                service.clone(),
                FileRequest::PreviewLegacyReplayGain {
                    scope,
                    cancel: cancel.clone(),
                },
            )
            .await;
            let live = weak.upgrade().filter(|review| !review.closed.get());
            let cancelled = cancel.load(Ordering::Acquire);
            if let Some(review) = live.as_ref() {
                review.pending.take();
            }
            if live.is_none() || cancelled {
                if let Ok(FileReply::LegacyReplayGainPreview(receipt)) = result {
                    if let Some(ticket) = receipt.ticket {
                        discard(service, ticket);
                    }
                }
                if let Some(review) = live {
                    review
                        .status
                        .set_label("Preview cancelled. No tags were written.");
                    review.sync_buttons();
                }
                return;
            }
            let Some(review) = live else {
                return;
            };
            match result {
                Ok(FileReply::LegacyReplayGainPreview(receipt))
                    if valid_receipt(&review.scope, &receipt) =>
                {
                    review
                        .ticket
                        .set(receipt.ticket.map(|ticket| (ticket, receipt.rows.len())));
                    review.show_review(&receipt);
                }
                Ok(FileReply::LegacyReplayGainPreview(receipt)) => {
                    if let Some(ticket) = receipt.ticket {
                        discard(service, ticket);
                    }
                    review.status.set_label(
                        "The preview was incomplete or inconsistent. No tags were written.",
                    );
                }
                Ok(_) => review
                    .status
                    .set_label("The service did not return a preview. No tags were written."),
                Err(error) => review.status.set_label(&format!(
                    "Preview refused or failed: {error}. No tags were written."
                )),
            }
            review.sync_buttons();
        });
    }

    fn add_result(&self, title: &str, message: &str) {
        let name = note(&display_name(title));
        name.set_selectable(true);
        name.add_css_class("heading");
        self.results.append(&name);
        self.results.append(&note(message));
        self.results
            .append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    }

    fn show_review(&self, receipt: &LegacyReplayGainReview) {
        let skips = &receipt.skips;
        self.status.set_label(&format!(
            "Examined {} rows; {} proposed tag changes. Skipped: {} already scanned, {} unsupported, {} duplicate, {} unavailable, {} no change. {}",
            receipt.scanned, receipt.rows.len(), skips.already_scanned, skips.unsupported,
            skips.duplicate, skips.unavailable, skips.unchanged,
            if receipt.ticket.is_some() {
                "Review the files below. Stop playback before applying."
            } else {
                "No tags were written."
            }
        ));
        for row in &receipt.rows {
            match row {
                LegacyReplayGainRow::Write(row) => self.add_result(
                    &row.title,
                    &format!("Track: {}", format_gain(row.track_db, row.track_peak)),
                ),
                LegacyReplayGainRow::Remove { file_name, fields } => {
                    self.add_result(file_name, &format!("Remove only: {}", fields.join(", ")))
                }
            }
        }
    }

    fn show_outcomes(&self, outcomes: &[TrackGainBatchOutcome]) {
        self.clear_results();
        for row in outcomes.iter().take(MAX_FLAC_REPLAYGAIN_BATCH_FILES) {
            self.add_result(&row.file_name, &row.result);
        }
    }

    fn apply(self: &Rc<Self>) {
        if self.closed.get() || self.applying.get() || self.pending.borrow().is_some() {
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
        let Some((ticket, expected)) = self.ticket.take() else {
            return;
        };
        self.applying.set(true);
        self.sync_buttons();
        self.status
            .set_label("Applying only the reviewed ReplayGain changes…");
        let service = self.service.clone();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = ask(service.clone(), FileRequest::ApplyLegacyReplayGain { ticket }).await;
            if !matches!(&result, Ok(FileReply::LegacyReplayGainSaved(_))) {
                discard(service, ticket);
            }
            let Some(review) = weak.upgrade().filter(|review| !review.closed.get()) else { return; };
            review.applying.set(false);
            match result {
                Ok(FileReply::LegacyReplayGainSaved(outcomes)) => {
                    review.show_outcomes(&outcomes);
                    review.status.set_label(if outcomes.len() == expected {
                        "ReplayGain operation finished. Read each file's result below."
                    } else {
                        "The service returned incomplete results. Check these files before retrying."
                    });
                }
                Ok(_) => review.status.set_label("The service did not return a write receipt. Check the files before retrying."),
                Err(error) => review.status.set_label(&format!("ReplayGain Apply refused or failed: {error}. Open a new review before retrying.")),
            }
            review.sync_buttons();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::{
        LegacyReplayGainSkips, TrackActionTarget, TrackGainBatchRow, TrackGainBatchTarget,
    };
    use ddb_core::{Command, Player};
    use ddb_plugin_api::{EntryId, PlaylistId, Track, TrackKey};
    use std::{
        sync::Mutex,
        time::{Duration, Instant},
    };

    fn write() -> LegacyReplayGainRow {
        LegacyReplayGainRow::Write(TrackGainBatchRow {
            title: "Scannable unmarked file".into(),
            track_db: -2.0,
            track_peak: 0.5,
            album_db: None,
            album_peak: None,
        })
    }

    fn remove() -> LegacyReplayGainRow {
        LegacyReplayGainRow::Remove {
            file_name: "/synthetic/marked/a.flac".into(),
            fields: vec![
                "REPLAYGAIN_TRACK_GAIN".into(),
                "REPLAYGAIN_ALBUM_PEAK".into(),
            ],
        }
    }

    #[test]
    fn legacy_rg_preview_requires_exact_counts_and_the_requested_operation() {
        let scope = LegacyReplayGainScope::UnscannedPlaylist {
            tab: PlaylistId(1),
            revision: 9,
        };
        let mut receipt = LegacyReplayGainReview {
            ticket: Some(7),
            scanned: 3,
            rows: vec![write()],
            skips: LegacyReplayGainSkips {
                already_scanned: 1,
                unsupported: 1,
                ..Default::default()
            },
        };
        assert!(valid_receipt(&scope, &receipt));
        receipt.scanned += 1;
        assert!(!valid_receipt(&scope, &receipt));
        receipt.scanned -= 1;
        receipt.rows = vec![remove()];
        assert!(!valid_receipt(&scope, &receipt));
        receipt.rows.clear();
        receipt.scanned -= 1;
        assert!(
            !valid_receipt(&scope, &receipt),
            "no write ticket for a no-op"
        );
        receipt.ticket = None;
        assert!(valid_receipt(&scope, &receipt));
        receipt.skips.unavailable = usize::MAX;
        assert!(!valid_receipt(&scope, &receipt));
    }

    #[derive(Default)]
    struct Probe {
        read: Mutex<Vec<LegacyReplayGainScope>>,
        written: Mutex<Vec<u64>>,
        discarded: Mutex<Vec<u64>>,
    }

    impl FileControl for Probe {
        fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
            match request {
                FileRequest::PreviewLegacyReplayGain { scope, .. } => {
                    let removal = is_remove(&scope);
                    let mut read = self.read.lock().unwrap();
                    read.push(scope);
                    Ok(FileReply::LegacyReplayGainPreview(LegacyReplayGainReview {
                        ticket: Some(read.len() as u64),
                        scanned: if removal { 1 } else { 2 },
                        rows: vec![if removal { remove() } else { write() }],
                        skips: LegacyReplayGainSkips {
                            already_scanned: if removal { 0 } else { 1 },
                            ..Default::default()
                        },
                    }))
                }
                FileRequest::ApplyLegacyReplayGain { ticket } => {
                    self.written.lock().unwrap().push(ticket);
                    Ok(FileReply::LegacyReplayGainSaved(vec![
                        TrackGainBatchOutcome {
                            file_name: "/synthetic/marked/a.flac".into(),
                            result: "Removed only the reviewed fields.".into(),
                        },
                    ]))
                }
                FileRequest::DiscardLegacyReplayGain { ticket } => {
                    self.discarded.lock().unwrap().push(ticket);
                    Ok(FileReply::Done)
                }
                _ => Err("Unexpected ReplayGain operation".into()),
            }
        }
    }

    fn wait_for(ready: impl Fn() -> bool) {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(6);
        while !ready() {
            for _ in 0..32 {
                if !context.pending() {
                    break;
                }
                context.iteration(false);
            }
            assert!(
                Instant::now() < deadline,
                "legacy ReplayGain did not settle"
            );
            std::thread::sleep(Duration::from_millis(3));
        }
    }

    #[test]
    fn legacy_replaygain_dialog_needs_a_checked_ticket_and_stopped_playback() {
        if std::env::var("DDB_TEST_LEGACY_REPLAYGAIN_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().expect("run in private Xvfb");
        let player = Arc::new(Player::new());
        let tab = player.snapshot().active.unwrap();
        player
            .apply(Command::Insert {
                tab,
                at: None,
                tracks: ["/synthetic/marked/a.flac", "/synthetic/unmarked/b.flac"]
                    .map(|uri| Track {
                        key: TrackKey {
                            uri: uri.into(),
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
        let state = player.snapshot();
        let tab_snapshot = state.tabs.iter().find(|row| row.id == tab).unwrap();
        let revision = tab_snapshot.revision;
        let row = &tab_snapshot.entries[0];
        let entry: EntryId = row.id;
        player
            .replace_playlist_marks(tab, revision, &[], &[entry])
            .unwrap();

        let parent = gtk::ApplicationWindow::builder().build();
        parent.present();
        let service = Arc::new(Probe::default());
        let whole = LegacyReplayGainScope::UnscannedPlaylist { tab, revision };
        let (scan, scan_review) =
            Review::build(&parent, player.clone(), service.clone(), whole.clone());
        scan.present();
        assert!(service.read.lock().unwrap().is_empty());
        assert!(!scan_review.apply.is_sensitive());
        scan_review.preview.emit_clicked();
        wait_for(|| scan_review.ticket.get() == Some((1, 1)));
        assert_eq!(*service.read.lock().unwrap(), [whole]);
        assert!(scan_review.status.label().contains("Examined 2 rows"));
        assert!(service.written.lock().unwrap().is_empty());
        scan.close();
        wait_for(|| service.discarded.lock().unwrap().contains(&1));
        assert!(service.written.lock().unwrap().is_empty());

        let marked = LegacyReplayGainScope::RemoveMarked(TrackGainBatchTarget {
            tab,
            revision,
            tracks: vec![TrackActionTarget {
                entry,
                key: row.track.key.clone(),
            }],
        });
        let (window, removal) =
            Review::build(&parent, player.clone(), service.clone(), marked.clone());
        window.present();
        assert_eq!(removal.apply.label().as_deref(), Some("Remove Tags"));
        removal.preview.emit_clicked();
        wait_for(|| removal.ticket.get() == Some((2, 1)));
        assert_eq!(service.read.lock().unwrap()[1], marked);
        assert_eq!(
            removal
                .results
                .first_child()
                .and_downcast::<gtk::Label>()
                .unwrap()
                .label(),
            "/synthetic/marked/a.flac"
        );
        assert!(service.written.lock().unwrap().is_empty());
        player.apply(Command::PlayEntry(entry)).unwrap();
        removal.apply.emit_clicked();
        assert!(removal.status.label().contains("Stop playback"));
        assert!(service.written.lock().unwrap().is_empty());
        player.apply(Command::Stop).unwrap();
        removal.apply.emit_clicked();
        wait_for(|| removal.status.label().contains("operation finished"));
        assert_eq!(*service.written.lock().unwrap(), [2]);
        assert!(!removal.apply.is_sensitive(), "ticket is one use");
        window.close();
        parent.close();
        assert_eq!(player.snapshot().playhead.status, PlaybackStatus::Stopped);
    }
}
