//! The system Trash can only be requested from an exact, explicitly confirmed review.
use crate::files::{
    ask, FileControl, FileReply, FileRequest, MoveToTrashOutcome, TrackGainBatchTarget,
    MAX_TRASH_FILES,
};
use ddb_core::{Control, PlaybackStatus, Snapshot};
use gtk::{gdk, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    path::Path,
    rc::Rc,
    sync::Arc,
};

pub(crate) const MENU_LABEL: &str = "Move File to Trash…";

pub(crate) struct Actions {
    window: glib::WeakRef<gtk::ApplicationWindow>,
    notice: glib::WeakRef<gtk::Label>,
    current: RefCell<crate::overlay_dialog::WeakSheet>,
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
            current: RefCell::new(crate::overlay_dialog::WeakSheet::default()),
            player,
            service,
        })
    }

    pub(crate) fn open(&self, target: Result<TrackGainBatchTarget, String>) {
        if !self.service.can_move_files_to_trash() {
            return;
        }
        if let Some(window) = self
            .current
            .borrow()
            .upgrade()
            .filter(|window| window.is_visible())
        {
            window.present();
            return;
        }
        let target = target.and_then(|target| {
            checked_selection(&self.player.snapshot(), &target)?;
            Ok(target)
        });
        match (self.window.upgrade(), target) {
            (Some(parent), Ok(target)) => {
                let (window, confirmation) =
                    Confirmation::build(&parent, self.player.clone(), self.service.clone(), target);
                *self.current.borrow_mut() = window.downgrade();
                confirmation.present_and_check(&window);
            }
            (_, Err(error)) => {
                if let Some(notice) = self.notice.upgrade() {
                    notice.set_label(&error);
                }
            }
            (None, _) => {}
        }
    }

    pub(crate) fn append_row(
        self: &Rc<Self>,
        menu: &gtk::Box,
        popup: &gtk::Popover,
        target: Result<TrackGainBatchTarget, String>,
    ) {
        let row = gtk::Button::with_label(MENU_LABEL);
        row.set_has_frame(false);
        let actions = self.clone();
        let popup = popup.downgrade();
        row.connect_clicked(move |_| {
            if let Some(popup) = popup.upgrade() {
                popup.popdown();
            }
            actions.open(target.clone());
        });
        menu.append(&row);
    }
}

fn checked_selection(state: &Snapshot, target: &TrackGainBatchTarget) -> Result<(), &'static str> {
    if state.playhead.status != PlaybackStatus::Stopped {
        return Err("Stop playback before reviewing a move to Trash.");
    }
    if target.tracks.is_empty() || target.tracks.len() > MAX_TRASH_FILES {
        return Err("The selected number of files is outside the supported Trash range.");
    }
    let Some(tab) = state
        .tabs
        .iter()
        .find(|tab| Some(tab.id) == state.active && tab.id == target.tab)
        .filter(|tab| tab.revision == target.revision)
    else {
        return Err("The active playlist changed. Mark the files again and open a new review.");
    };
    let wanted: HashSet<_> = target.tracks.iter().map(|row| row.entry).collect();
    if wanted.len() != target.tracks.len()
        || wanted.len() != tab.selected.len()
        || tab.selected.iter().any(|id| !wanted.contains(id))
    {
        return Err("The marked rows changed or some are hidden. Clear search, mark the intended files and try again.");
    }
    Ok(())
}

fn valid_paths(paths: &[String], expected: usize) -> bool {
    let mut unique = HashSet::new();
    (1..=MAX_TRASH_FILES).contains(&expected)
        && paths.len() == expected
        && paths.iter().all(|value| {
            let path = Path::new(value);
            value.len() <= 4096
                && !value.contains('\0')
                && path.is_absolute()
                && path.file_name().is_some()
                && unique.insert(path)
        })
}

fn display_path(value: &str) -> String {
    let mut text = String::new();
    for ch in value.chars() {
        if ch.is_control()
            || matches!(ch, '\\' | '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            text.extend(ch.escape_default());
        } else {
            text.push(ch);
        }
    }
    text
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Checking,
    Ready,
    Moving,
    Finished,
    Closed,
}

struct CheckedPaths {
    ticket: u64,
    paths: Vec<String>,
}

struct Confirmation {
    phase: Cell<Phase>,
    reviewed: RefCell<Option<CheckedPaths>>,
    player: Arc<dyn Control>,
    service: Arc<dyn FileControl>,
    target: TrackGainBatchTarget,
    status: gtk::Label,
    paths: gtk::Box,
    cancel: gtk::Button,
    move_files: gtk::Button,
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
        let _ = ask(service, FileRequest::DiscardMoveToTrash { ticket }).await;
    });
}

impl Confirmation {
    fn build(
        parent: &gtk::ApplicationWindow,
        player: Arc<dyn Control>,
        service: Arc<dyn FileControl>,
        target: TrackGainBatchTarget,
    ) -> (crate::overlay_dialog::Sheet, Rc<Self>) {
        let body = gtk::Box::new(gtk::Orientation::Vertical, 10);
        body.set_margin_top(14);
        body.set_margin_bottom(14);
        body.set_margin_start(14);
        body.set_margin_end(14);
        body.append(&note("Move these source files to the system Trash? This is separate from removing playlist rows. Unsupported or ambiguous sources are refused. Files are never permanently deleted by this action."));
        let status = note("Checking the exact marked source files. Nothing has been moved.");
        body.append(&status);
        let paths = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let scroller = gtk::ScrolledWindow::builder()
            .child(&paths)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .build();
        body.append(&scroller);

        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        buttons.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        let move_files = gtk::Button::with_label("Move to Trash");
        move_files.add_css_class("destructive-action");
        move_files.set_receives_default(false);
        buttons.append(&cancel);
        buttons.append(&move_files);
        body.append(&buttons);

        let window = crate::overlay_dialog::Sheet::new(
            parent,
            "Move File to Trash",
            650,
            355,
            false,
        );
        window.set_child(Some(&body));
        window.set_default_widget(Some(&cancel));
        let confirmation = Rc::new(Self {
            phase: Cell::new(Phase::Checking),
            reviewed: RefCell::new(None),
            player,
            service,
            target,
            status,
            paths,
            cancel,
            move_files,
        });
        confirmation.sync_buttons();
        let owner = confirmation.clone();
        window.connect_close_request(move || owner.close_requested());
        let weak = window.downgrade();
        confirmation.cancel.connect_clicked(move |_| {
            if let Some(window) = weak.upgrade() {
                window.close();
            }
        });
        let weak = window.downgrade();
        let keyboard = gtk::EventControllerKey::new();
        keyboard.set_propagation_phase(gtk::PropagationPhase::Capture);
        let yes = Rc::downgrade(&confirmation);
        keyboard.connect_key_pressed(move |_, key, _, mods| {
            if !(mods & gtk::accelerator_get_default_mod_mask()).is_empty() {
                return glib::Propagation::Proceed;
            }
            if key.to_lower() == gdk::Key::y {
                if let Some(confirmation) = yes.upgrade().filter(|c| c.move_files.is_sensitive()) {
                    confirmation.apply();
                }
                return glib::Propagation::Stop;
            }
            if key != gdk::Key::Escape && key.to_lower() != gdk::Key::n {
                return glib::Propagation::Proceed;
            }
            if let Some(window) = weak.upgrade() {
                window.close();
            }
            glib::Propagation::Stop
        });
        window.add_controller(keyboard);
        let weak = window.downgrade();
        window.on_escape(move || {
            if let Some(window) = weak.upgrade() {
                window.close();
            }
        });
        let weak = Rc::downgrade(&confirmation);
        confirmation.move_files.connect_clicked(move |_| {
            if let Some(confirmation) = weak.upgrade() {
                confirmation.apply();
            }
        });
        (window, confirmation)
    }

    fn present_and_check(self: &Rc<Self>, window: &crate::overlay_dialog::Sheet) {
        window.present();
        window.focus_widget(&self.cancel);
        let weak = Rc::downgrade(self);
        let service = self.service.clone();
        let target = self.target.clone();
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(service.clone(), FileRequest::PreviewMoveToTrash { target }).await;
            let live = weak.upgrade().filter(|item| item.phase.get() == Phase::Checking);
            let Some(confirmation) = live else {
                if let Ok(FileReply::MoveToTrashPreview { ticket, .. }) = reply {
                    discard(service, ticket);
                }
                return;
            };
            match reply {
                Ok(FileReply::MoveToTrashPreview { ticket, paths })
                    if ticket != 0 && valid_paths(&paths, confirmation.target.tracks.len()) =>
                {
                    if let Err(reason) = checked_selection(&confirmation.player.snapshot(), &confirmation.target) {
                        discard(service, ticket);
                        confirmation.refused(reason);
                        return;
                    }
                    for path in &paths {
                        let label = note(&display_path(path));
                        label.set_selectable(true);
                        confirmation.paths.append(&label);
                    }
                    confirmation.status.set_label(&format!(
                        "Review all {} source files below. Nothing has been moved. Choose Cancel to leave them in place.",
                        paths.len()
                    ));
                    confirmation.reviewed.replace(Some(CheckedPaths { ticket, paths }));
                    confirmation.phase.set(Phase::Ready);
                    confirmation.sync_buttons();
                }
                Ok(FileReply::MoveToTrashPreview { ticket, .. }) => {
                    discard(service, ticket);
                    confirmation.refused("The service did not return a complete, unambiguous path list.");
                }
                Ok(_) => confirmation.refused("No checked file list was returned."),
                Err(error) => confirmation.refused(&error),
            }
        });
    }

    fn refused(&self, reason: &str) {
        self.status
            .set_label(&format!("{reason} Nothing has been moved."));
        self.phase.set(Phase::Finished);
        self.sync_buttons();
    }

    fn sync_buttons(&self) {
        let phase = self.phase.get();
        self.move_files.set_sensitive(phase == Phase::Ready);
        self.cancel.set_sensitive(phase != Phase::Moving);
        self.cancel.set_label(if phase == Phase::Finished {
            "Close"
        } else {
            "Cancel"
        });
    }

    fn close_requested(&self) -> glib::Propagation {
        if self.phase.get() == Phase::Moving {
            self.status
                .set_label("The confirmed move is still running. Wait for each file's result.");
            return glib::Propagation::Stop;
        }
        self.phase.set(Phase::Closed);
        if let Some(previous) = self.reviewed.take() {
            discard(self.service.clone(), previous.ticket);
        }
        glib::Propagation::Proceed
    }

    fn apply(self: &Rc<Self>) {
        if self.phase.get() != Phase::Ready {
            return;
        }
        let Some(reviewed) = self.reviewed.take() else {
            return;
        };
        if let Err(reason) = checked_selection(&self.player.snapshot(), &self.target) {
            discard(self.service.clone(), reviewed.ticket);
            self.refused(reason);
            return;
        }
        self.phase.set(Phase::Moving);
        self.sync_buttons();
        self.status
            .set_label("Moving only the confirmed paths to the system Trash…");
        let weak = Rc::downgrade(self);
        let service = self.service.clone();
        glib::MainContext::default().spawn_local(async move {
            let result = ask(service.clone(), FileRequest::ApplyMoveToTrash { ticket: reviewed.ticket }).await;
            if !matches!(&result, Ok(FileReply::MoveToTrashFinished(_))) {
                discard(service, reviewed.ticket);
            }
            let Some(confirmation) = weak.upgrade().filter(|item| item.phase.get() == Phase::Moving) else {
                return;
            };
            confirmation.phase.set(Phase::Finished);
            match result {
                Ok(FileReply::MoveToTrashFinished(outcomes)) => confirmation.show_outcomes(&reviewed.paths, &outcomes),
                Ok(_) => confirmation.status.set_label("No complete move receipt was returned. Check the listed paths and the system Trash before trying again."),
                Err(error) => confirmation.status.set_label(&format!("Trash request refused or failed: {error}. Check the paths and the system Trash before trying again.")),
            }
            confirmation.sync_buttons();
        });
    }

    fn show_outcomes(&self, expected: &[String], outcomes: &[MoveToTrashOutcome]) {
        while let Some(child) = self.paths.first_child() {
            self.paths.remove(&child);
        }
        let mut complete = outcomes.len() == expected.len();
        for path in expected {
            let label = note(&display_path(path));
            label.set_selectable(true);
            label.add_css_class("heading");
            self.paths.append(&label);
            let mut matches = outcomes
                .iter()
                .filter(|row| row.path.as_str() == path.as_str());
            if let Some(row) = matches.next().filter(|_| matches.next().is_none()) {
                self.paths.append(&note(&row.status));
            } else {
                complete = false;
                self.paths
                    .append(&note("No unambiguous result was returned for this path."));
            }
        }
        self.status.set_label(if complete {
            "The Trash request returned these per-file results. Playlist rows and queue have not been removed."
        } else {
            "The move receipt was incomplete. Check the listed paths and the system Trash before retrying."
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
        sync::{
            atomic::{AtomicBool, Ordering},
            Mutex,
        },
        time::{Duration, Instant},
    };

    fn fixture() -> (Arc<Player>, TrackGainBatchTarget) {
        let player = Arc::new(Player::new());
        let tab = player.snapshot().active.unwrap();
        player
            .apply(Command::Insert {
                tab,
                at: None,
                tracks: ["/synthetic/a.flac", "/synthetic/exclude.dsf"]
                    .map(|uri| Track {
                        key: TrackKey {
                            uri: uri.into(),
                            stream: None,
                            range: Default::default(),
                        },
                        sample_rate: None,
                        tags: Default::default(),
                        cue: None,
                    })
                    .into(),
            })
            .unwrap();
        let state = player.snapshot();
        let current = state.tabs.iter().find(|row| row.id == tab).unwrap();
        let marked = &current.entries[0];
        let revision = current.revision;
        player
            .replace_playlist_marks(tab, revision, &[], &[marked.id])
            .unwrap();
        (
            player,
            TrackGainBatchTarget {
                tab,
                revision,
                tracks: vec![TrackActionTarget {
                    entry: marked.id,
                    key: marked.track.key.clone(),
                }],
            },
        )
    }

    #[test]
    fn trash_needs_every_unique_path_and_the_same_active_exact_marks() {
        let (player, target) = fixture();
        let paths = vec!["/synthetic/a.flac".into(), "/synthetic/exclude.dsf".into()];
        assert!(valid_paths(&paths, 2));
        assert!(!valid_paths(&paths[..1], 2));
        assert!(!valid_paths(&[paths[0].clone(), paths[0].clone()], 2));
        assert!(!valid_paths(&["relative.flac".into()], 1));
        assert!(!valid_paths(&["/tmp/bad\0name.flac".into()], 1));
        assert!(!valid_paths(&paths, MAX_TRASH_FILES + 1));
        assert_eq!(display_path("/m/a\u{202e}.flac\n"), "/m/a\\u{202e}.flac\\n");

        let state = player.snapshot();
        assert!(checked_selection(&state, &target).is_ok());
        let mut state = (*player.snapshot()).clone();
        state.active = None;
        assert!(checked_selection(&state, &target).is_err());
        let mut stale = target.clone();
        stale.revision += 1;
        assert!(checked_selection(&player.snapshot(), &stale).is_err());
        player
            .replace_playlist_marks(target.tab, target.revision, &[target.tracks[0].entry], &[])
            .unwrap();
        assert!(checked_selection(&player.snapshot(), &target).is_err());
    }

    #[derive(Default)]
    struct Probe {
        previewed: Mutex<usize>,
        unsupported: AtomicBool,
        discarded: Mutex<Vec<u64>>,
        applied: Mutex<Vec<u64>>,
    }

    impl FileControl for Probe {
        fn can_move_files_to_trash(&self) -> bool {
            true
        }

        fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
            match request {
                FileRequest::PreviewMoveToTrash { target } => {
                    assert_eq!(target.tracks.len(), 1);
                    assert_eq!(target.tracks[0].key.uri, "/synthetic/a.flac");
                    let mut previews = self.previewed.lock().unwrap();
                    *previews += 1;
                    if self.unsupported.load(Ordering::Acquire) {
                        return Err("Another playlist row points to this physical file.".into());
                    }
                    Ok(FileReply::MoveToTrashPreview {
                        ticket: *previews as u64,
                        paths: vec!["/synthetic/a.flac".into()],
                    })
                }
                FileRequest::DiscardMoveToTrash { ticket } => {
                    self.discarded.lock().unwrap().push(ticket);
                    Ok(FileReply::Done)
                }
                FileRequest::ApplyMoveToTrash { ticket } => {
                    self.applied.lock().unwrap().push(ticket);
                    Ok(FileReply::MoveToTrashFinished(vec![MoveToTrashOutcome {
                        path: "/synthetic/a.flac".into(),
                        status: "Fixture reported moved to Trash.".into(),
                    }]))
                }
                _ => Err("Unexpected Trash operation".into()),
            }
        }
    }

    fn wait_for(ready: impl Fn() -> bool) {
        let context = glib::MainContext::default();
        let limit = Instant::now() + Duration::from_secs(6);
        while !ready() {
            for _ in 0..32 {
                if !context.pending() {
                    break;
                }
                context.iteration(false);
            }
            assert!(Instant::now() < limit, "Trash preview did not settle");
            std::thread::sleep(Duration::from_millis(3));
        }
    }

    #[test]
    fn trash_confirmation_keeps_cancel_as_default_and_refuses_stale_scope() {
        if std::env::var("DDB_TEST_TRASH_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().expect("run in private Xvfb");
        let (player, target) = fixture();
        let service = Arc::new(Probe::default());
        let parent = gtk::ApplicationWindow::builder().build();
        parent.present();
        let open = || {
            let (sheet, confirmation) =
                Confirmation::build(&parent, player.clone(), service.clone(), target.clone());
            let window = sheet.fallback_window().unwrap().clone();
            assert!(window.is_modal());
            assert_eq!(
                window.default_widget().as_ref(),
                Some(confirmation.cancel.upcast_ref::<gtk::Widget>())
            );
            assert!(!confirmation.move_files.receives_default());
            assert!(!confirmation.move_files.is_sensitive());
            confirmation.present_and_check(&sheet);
            wait_for(|| {
                gtk::prelude::GtkWindowExt::focus(&window).as_ref()
                    == Some(confirmation.cancel.upcast_ref::<gtk::Widget>())
            });
            (window, confirmation)
        };

        let (window, confirmation) = open();
        wait_for(|| confirmation.phase.get() == Phase::Ready);
        assert_eq!(
            confirmation
                .paths
                .first_child()
                .and_downcast::<gtk::Label>()
                .unwrap()
                .label(),
            "/synthetic/a.flac"
        );
        let ctrls = window.observe_controllers();
        let controller = (0..ctrls.n_items())
            .find_map(|i| ctrls.item(i).and_downcast::<gtk::EventControllerKey>())
            .unwrap();
        assert!(controller.emit_by_name::<bool>(
            "key-pressed",
            &[&gdk::Key::Escape, &0_u32, &gdk::ModifierType::empty(),]
        ));
        wait_for(|| service.discarded.lock().unwrap().contains(&1));

        let (window, confirmation) = open();
        wait_for(|| confirmation.phase.get() == Phase::Ready);
        window.close();
        wait_for(|| service.discarded.lock().unwrap().contains(&2));
        assert!(service.applied.lock().unwrap().is_empty());

        let (window, confirmation) = open();
        wait_for(|| confirmation.phase.get() == Phase::Ready);
        let entry = target.tracks[0].entry;
        player
            .replace_playlist_marks(target.tab, target.revision, &[entry], &[])
            .unwrap();
        confirmation.move_files.emit_clicked();
        assert!(confirmation.status.label().contains("marked rows changed"));
        assert!(!confirmation.move_files.is_sensitive());
        wait_for(|| service.discarded.lock().unwrap().contains(&3));
        window.close();
        player
            .replace_playlist_marks(target.tab, target.revision, &[], &[entry])
            .unwrap();
        assert!(service.applied.lock().unwrap().is_empty());

        service.unsupported.store(true, Ordering::Release);
        let (window, confirmation) = open();
        wait_for(|| confirmation.phase.get() == Phase::Finished);
        assert!(confirmation.status.label().contains("physical file"));
        assert!(!confirmation.move_files.is_sensitive());
        assert!(service.applied.lock().unwrap().is_empty());
        window.close();
        service.unsupported.store(false, Ordering::Release);

        let (window, confirmation) = open();
        wait_for(|| confirmation.phase.get() == Phase::Ready);
        assert!(confirmation.move_files.is_sensitive());
        confirmation.move_files.emit_clicked();
        wait_for(|| confirmation.phase.get() == Phase::Finished);
        assert_eq!(*service.applied.lock().unwrap(), [5]);
        assert!(!confirmation.move_files.is_sensitive());
        window.close();
        parent.close();
    }
}
