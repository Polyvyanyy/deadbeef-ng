//! Explicit bookmark actions for a captured local playlist occurrence.
use crate::{
    chrome,
    files::{ask, BookmarkAction, FileControl, FileReply, FileRequest},
};
use ddb_core::{Control, PlaybackStatus};
use ddb_plugin_api::Entry;
use gtk::{glib, prelude::*};
use std::{cell::Cell, rc::Rc, sync::Arc};

const ACTIONS: [(BookmarkAction, &str, &str); 3] = [
    (
        BookmarkAction::SetCurrent,
        "bookmark-set",
        "Set Bookmark Here",
    ),
    (
        BookmarkAction::Resume,
        "bookmark-resume",
        "Resume From Bookmark",
    ),
    (BookmarkAction::Clear, "bookmark-clear", "Clear Bookmark…"),
];

fn local_uri(uri: &str) -> bool {
    if uri.trim().is_empty() || uri.chars().any(char::is_control) {
        return false;
    }
    let Some((scheme, rest)) = uri.split_once(':') else {
        return true;
    };
    let is_scheme = scheme
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic)
        && scheme
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'));
    if !is_scheme {
        return true;
    }
    if !scheme.eq_ignore_ascii_case("file") {
        return false;
    }
    if let Some(authority_and_path) = rest.strip_prefix("//") {
        authority_and_path
            .split_once('/')
            .is_some_and(|(host, _)| host.is_empty() || host.eq_ignore_ascii_case("localhost"))
    } else {
        rest.starts_with('/')
    }
}

pub(crate) struct Actions {
    owner: glib::WeakRef<gtk::ApplicationWindow>,
    notice: glib::WeakRef<gtk::Label>,
    service: Arc<dyn FileControl>,
    control: Arc<dyn Control>,
    available: Cell<bool>,
    busy: Cell<bool>,
}

impl Actions {
    pub(crate) fn new(
        owner: &gtk::ApplicationWindow,
        notice: &gtk::Label,
        service: Arc<dyn FileControl>,
        control: Arc<dyn Control>,
    ) -> Rc<Self> {
        let actions = Rc::new(Self {
            owner: owner.downgrade(),
            notice: notice.downgrade(),
            service: service.clone(),
            control,
            available: Cell::new(false),
            busy: Cell::new(false),
        });
        let weak = Rc::downgrade(&actions);
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(service, FileRequest::PreferencesLoad).await;
            if let (Some(actions), Ok(FileReply::Preferences(snapshot))) = (weak.upgrade(), reply) {
                actions.available.set(snapshot.bookmarks_available);
                actions.refresh_menu();
            }
        });
        actions
    }

    pub(crate) fn for_row(&self, entry: &Entry) -> bool {
        self.available.get() && local_uri(&entry.track.key.uri)
    }

    fn current(&self, entry: &Entry) -> bool {
        let state = self.control.snapshot();
        state.playhead.entry == Some(entry.id)
            && matches!(
                state.playhead.status,
                PlaybackStatus::Playing | PlaybackStatus::Paused
            )
            && state
                .playing
                .as_ref()
                .is_some_and(|playing| playing.key == entry.track.key)
    }

    fn refresh_menu(&self) {
        if let Some(owner) = self.owner.upgrade() {
            for (_, name, _) in ACTIONS {
                if let Some(action) = owner
                    .lookup_action(name)
                    .and_downcast::<gtk::gio::SimpleAction>()
                {
                    action.set_enabled(self.available.get() && !self.busy.get());
                }
            }
        }
    }

    fn notify(&self, message: &str) {
        if let Some(notice) = self.notice.upgrade() {
            notice.set_label(message);
        }
    }

    fn fail(&self, detail: &str) {
        self.notify(detail);
        if let Some(owner) = self.owner.upgrade() {
            let dialog = adw::AlertDialog::builder()
                .heading("Bookmark action could not be completed")
                .body(detail)
                .close_response("close")
                .default_response("close")
                .build();
            adw::prelude::AlertDialogExt::add_response(&dialog, "close", "Close");
            adw::prelude::AdwDialogExt::present(&dialog, Some(&owner));
        }
    }

    fn run(self: &Rc<Self>, action: BookmarkAction, entry: Entry) {
        if !self.for_row(&entry) {
            self.notify("Choose a local playlist track for bookmark actions.");
            return;
        }
        if action == BookmarkAction::SetCurrent && !self.current(&entry) {
            self.notify("Select the local track currently playing or paused to set a bookmark.");
            return;
        }
        if self.busy.replace(true) {
            self.notify("A bookmark action is already in progress.");
            return;
        }
        self.refresh_menu();
        let service = self.service.clone();
        let weak = Rc::downgrade(self);
        let owner = self.owner.clone();
        glib::MainContext::default().spawn_local(async move {
            if action == BookmarkAction::Clear {
                let Some(owner) = owner.upgrade() else {
                    return;
                };
                let confirm = adw::AlertDialog::builder()
                    .heading("Clear the bookmark for this track?")
                    .body("This removes the saved position. The track and playlist are unchanged.")
                    .close_response("cancel")
                    .default_response("cancel")
                    .build();
                adw::prelude::AlertDialogExt::add_response(&confirm, "cancel", "Cancel");
                adw::prelude::AlertDialogExt::add_response(&confirm, "clear", "Clear Bookmark");
                adw::prelude::AlertDialogExt::set_response_appearance(
                    &confirm,
                    "clear",
                    adw::ResponseAppearance::Destructive,
                );
                if adw::prelude::AlertDialogExtManual::choose_future(confirm, &owner).await
                    != "clear"
                {
                    if let Some(actions) = weak.upgrade() {
                        actions.busy.set(false);
                        actions.refresh_menu();
                    }
                    return;
                }
            }
            let Some(actions) = weak.upgrade() else {
                return;
            };
            actions.notify(match action {
                BookmarkAction::SetCurrent => "Saving bookmark…",
                BookmarkAction::Resume => "Checking the saved bookmark…",
                BookmarkAction::Clear => "Removing bookmark…",
            });
            drop(actions);
            let reply = ask(
                service,
                FileRequest::Bookmark {
                    action,
                    entry: entry.id,
                    key: entry.track.key.clone(),
                },
            )
            .await;
            let Some(actions) = weak.upgrade() else {
                return;
            };
            actions.busy.set(false);
            actions.refresh_menu();
            match reply {
                Ok(FileReply::Done) => actions.notify(match action {
                    BookmarkAction::SetCurrent => "Bookmark saved.",
                    BookmarkAction::Resume => "Starting from the saved bookmark.",
                    BookmarkAction::Clear => "Bookmark cleared.",
                }),
                Ok(_) => actions.fail("The player did not confirm the bookmark action."),
                Err(reason) => actions.fail(&reason),
            }
        });
    }

    pub(crate) fn append_rows(
        self: &Rc<Self>,
        menu: &gtk::Box,
        popup: &gtk::Popover,
        entry: &Entry,
    ) {
        for (action, _, label) in ACTIONS {
            let item = gtk::Button::with_label(label);
            item.set_has_frame(false);
            item.set_sensitive(
                !self.busy.get() && (action != BookmarkAction::SetCurrent || self.current(entry)),
            );
            let popup = popup.downgrade();
            let actions = self.clone();
            let entry = entry.clone();
            item.connect_clicked(move |_| {
                if let Some(popup) = popup.upgrade() {
                    popup.popdown();
                }
                actions.run(action, entry.clone());
            });
            menu.append(&item);
        }
    }

    pub(crate) fn install(
        self: &Rc<Self>,
        owner: &gtk::ApplicationWindow,
        selected: impl Fn() -> Option<Entry> + 'static,
    ) {
        let selected = Rc::new(selected);
        for (action, name, _) in ACTIONS {
            let actions = self.clone();
            let selected = selected.clone();
            chrome::action(owner, name, move || {
                if let Some(entry) = selected() {
                    actions.run(action, entry);
                } else {
                    actions.notify("Select a local playlist track first.");
                }
            });
        }
        self.refresh_menu();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_core::{Command, Player};
    use ddb_plugin_api::{Track, TrackKey, TrackRange};
    use std::{
        collections::BTreeMap,
        sync::{
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        time::{Duration, Instant},
    };

    #[test]
    fn bookmark_menu_accepts_local_paths_but_not_remote_or_archive_uris() {
        for uri in [
            "/home/test/audio.flac",
            "./relative.wav",
            "file:///synthetic/disc.dsf",
            "FILE://localhost/synthetic/disc.dsf",
        ] {
            assert!(local_uri(uri), "{uri}");
        }
        for uri in [
            "",
            "http://localhost/stream",
            "https://example.invalid/file",
            "zip:file:///synthetic/archive.zip#file.flac",
            "file://remote/synthetic/file.wav",
        ] {
            assert!(!local_uri(uri), "{uri}");
        }
    }

    fn track(start: u64) -> Track {
        Track {
            key: TrackKey {
                uri: "/synthetic/cue-source.wav".into(),
                stream: None,
                range: TrackRange::new(start, Some(start + 48_000)).unwrap(),
            },
            sample_rate: Some(48_000),
            tags: BTreeMap::new(),
            cue: None,
        }
    }

    fn await_gtk(mut check: impl FnMut() -> bool) {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !check() {
            for _ in 0..16 {
                if !context.pending() {
                    break;
                }
                context.iteration(false);
            }
            assert!(Instant::now() < deadline, "bookmark action did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn gtk_bookmark_sends_exact_clicked_entry_and_waits_for_confirmed_save() {
        if std::env::var_os("DDB_TEST_BOOKMARK_GTK").is_none() {
            return;
        }
        gtk::init().expect("run bookmark actions in private Xvfb");
        let app = gtk::Application::builder()
            .application_id("io.github.deadbeef_ng.BookmarkTest")
            .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gtk::gio::Cancellable>).unwrap();
        let owner = gtk::ApplicationWindow::builder().application(&app).build();
        let notice = gtk::Label::new(None);
        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let anchor = gtk::Button::with_label("Row");
        box_.append(&anchor);
        box_.append(&notice);
        owner.set_child(Some(&box_));
        owner.present();

        let player = Arc::new(Player::new());
        let tab = player.snapshot().active.unwrap();
        player
            .try_command(Command::Insert {
                tab,
                at: None,
                tracks: vec![track(0), track(48_000)],
            })
            .unwrap();
        let entries = player.snapshot().tabs[0].entries.clone();
        let (playing, other) = (&entries[0], &entries[1]);
        player.try_command(Command::PlayEntry(playing.id)).unwrap();
        let epoch = player.snapshot().playhead.epoch;
        assert!(player.report_ready(epoch, 48_000, Some(48_000), true));
        assert!(player.report_position(epoch, 4_000));

        struct Service {
            seen: mpsc::SyncSender<FileRequest>,
            confirm: Arc<AtomicBool>,
        }
        impl FileControl for Service {
            fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
                if !matches!(request, FileRequest::Bookmark { .. }) {
                    return Err("Fixture only accepts mutations".into());
                }
                self.seen.send(request).unwrap();
                let deadline = Instant::now() + Duration::from_secs(4);
                while !self.confirm.load(Ordering::Relaxed) {
                    if Instant::now() >= deadline {
                        return Err("Fixture did not confirm".into());
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(FileReply::Done)
            }
        }
        let (seen, events) = mpsc::sync_channel(2);
        let confirm = Arc::new(AtomicBool::new(false));
        let service = Arc::new(Service {
            seen,
            confirm: confirm.clone(),
        });
        let actions = Actions::new(&owner, &notice, service, player.clone());
        actions.available.set(true);

        let popup = gtk::Popover::new();
        popup.set_parent(&anchor);
        let menu = gtk::Box::new(gtk::Orientation::Vertical, 2);
        popup.set_child(Some(&menu));
        actions.append_rows(&menu, &popup, other);
        let set = menu.first_child().and_downcast::<gtk::Button>().unwrap();
        assert!(!set.is_sensitive());
        actions.run(BookmarkAction::SetCurrent, other.clone());
        assert!(events.try_recv().is_err());
        popup.unparent();

        let popup = gtk::Popover::new();
        popup.set_parent(&anchor);
        let menu = gtk::Box::new(gtk::Orientation::Vertical, 2);
        popup.set_child(Some(&menu));
        actions.append_rows(&menu, &popup, playing);
        popup.popup();
        let set = menu.first_child().and_downcast::<gtk::Button>().unwrap();
        assert!(set.is_sensitive());
        set.emit_clicked();
        let mut actual = None;
        await_gtk(|| {
            actual = events.try_recv().ok();
            actual.is_some()
        });
        let Some(FileRequest::Bookmark { action, entry, key }) = actual else {
            panic!("wrong request")
        };
        assert_eq!(action, BookmarkAction::SetCurrent);
        assert_eq!(entry, playing.id);
        assert_eq!(key, playing.track.key);
        assert_eq!(notice.label(), "Saving bookmark…");
        confirm.store(true, Ordering::Relaxed);
        await_gtk(|| notice.label() == "Bookmark saved.");
        popup.unparent();

        actions.run(BookmarkAction::Resume, other.clone());
        let mut actual = None;
        await_gtk(|| {
            actual = events.try_recv().ok();
            actual.is_some()
        });
        let Some(FileRequest::Bookmark { action, entry, key }) = actual else {
            panic!("wrong request")
        };
        assert_eq!(action, BookmarkAction::Resume);
        assert_eq!(entry, other.id);
        assert_eq!(key.range.start, 48_000);
        await_gtk(|| notice.label() == "Starting from the saved bookmark.");
        owner.close();
    }
}
