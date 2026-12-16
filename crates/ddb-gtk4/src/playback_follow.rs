//! Persisted, independent playback-follow switches. Never touch transport.
use crate::{
    files::{ask, FileControl, FileReply, FileRequest, PlaybackFollowSettings},
    playlist::{CurrentRowReveal, PlaylistPane},
};
use ddb_core::{Control, PlaybackFollowStart, Snapshot};
use gtk::{gio, glib, prelude::*};
use std::{
    cell::Cell,
    rc::Rc,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

#[derive(Clone, Copy)]
enum Switch {
    Cursor,
    Scroll,
}

impl Switch {
    fn name(self) -> &'static str {
        match self {
            Self::Cursor => "cursor-follows-playback",
            Self::Scroll => "scroll-follows-playback",
        }
    }

    fn flipped(self, mut value: PlaybackFollowSettings) -> PlaybackFollowSettings {
        match self {
            Self::Cursor => value.cursor = !value.cursor,
            Self::Scroll => value.scroll = !value.scroll,
        }
        value
    }
}

pub(crate) struct Settings {
    cursor: gio::SimpleAction,
    scroll: gio::SimpleAction,
    committed: Cell<Option<PlaybackFollowSettings>>,
    busy: Cell<bool>,
    notice: glib::WeakRef<gtk::Label>,
    service: Option<Arc<dyn FileControl>>,
}

impl Settings {
    pub(crate) fn install(
        window: &gtk::ApplicationWindow,
        notice: &gtk::Label,
        service: Option<Arc<dyn FileControl>>,
    ) -> Rc<Self> {
        let make = |switch: Switch| {
            gio::SimpleAction::new_stateful(switch.name(), None, &true.to_variant())
        };
        let state = Rc::new(Self {
            cursor: make(Switch::Cursor),
            scroll: make(Switch::Scroll),
            committed: Cell::new(None),
            busy: Cell::new(false),
            notice: notice.downgrade(),
            service,
        });
        for (switch, action) in [
            (Switch::Cursor, &state.cursor),
            (Switch::Scroll, &state.scroll),
        ] {
            let weak = Rc::downgrade(&state);
            action.connect_activate(move |_, _| {
                if let Some(state) = weak.upgrade() {
                    state.save(switch);
                }
            });
            window.add_action(action);
        }
        state.reflect();
        state.load();
        state
    }

    pub(crate) fn current(&self) -> Option<PlaybackFollowSettings> {
        self.committed.get()
    }

    fn reflect(&self) {
        let current = self.current();
        let enabled = current.is_some() && !self.busy.get();
        self.cursor.set_enabled(enabled);
        self.scroll.set_enabled(enabled);
        if let Some(value) = current {
            self.cursor.set_state(&value.cursor.to_variant());
            self.scroll.set_state(&value.scroll.to_variant());
        }
    }

    fn load(self: &Rc<Self>) {
        let Some(service) = self.service.clone() else {
            return;
        };
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = ask(service, FileRequest::PlaybackFollowLoad).await;
            if let Some(state) = weak.upgrade() {
                state.reflect_result(result, None);
            }
        });
    }

    fn save(self: &Rc<Self>, switch: Switch) {
        let (Some(current), Some(service)) = (self.current(), self.service.clone()) else {
            return;
        };
        if self.busy.replace(true) {
            return;
        }
        self.reflect();
        let requested = switch.flipped(current);
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = ask(service, FileRequest::PlaybackFollowSave(requested)).await;
            if let Some(state) = weak.upgrade() {
                state.busy.set(false);
                state.reflect_result(result, Some(requested));
            }
        });
    }

    fn reflect_result(
        &self,
        result: Result<FileReply, String>,
        expected: Option<PlaybackFollowSettings>,
    ) {
        let failure = match result {
            Ok(FileReply::PlaybackFollow(value)) if expected.is_none_or(|want| want == value) => {
                self.committed.set(Some(value));
                None
            }
            Ok(_) => Some("Settings service did not confirm the requested state.".into()),
            Err(error) => Some(error),
        };
        self.reflect();
        if let (Some(error), Some(notice)) = (failure, self.notice.upgrade()) {
            let operation = if expected.is_some() { "save" } else { "load" };
            notice.set_label(&format!(
                "Could not {operation} playback-follow settings: {error}"
            ));
        }
    }
}

/// Observe only Core's confirmed song starts. Polling the same snapshot,
/// changing a switch, and seeking or pausing do not repeat a follow action.
pub(crate) struct Runtime {
    settings: Rc<Settings>,
    player: Arc<dyn Control>,
    seen: Cell<Option<PlaybackFollowStart>>,
    pending: Cell<bool>,
    input: Arc<AtomicU64>,
}

impl Runtime {
    pub(crate) fn new(settings: Rc<Settings>, player: Arc<dyn Control>) -> Rc<Self> {
        Rc::new(Self {
            settings,
            seen: Cell::new(player.snapshot().playback_follow_start),
            player,
            pending: Cell::new(false),
            input: Arc::new(AtomicU64::new(0)),
        })
    }

    pub(crate) fn user_input(&self) {
        self.input.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn reflect(
        self: &Rc<Self>,
        state: &Snapshot,
        mapped_panes: impl FnOnce() -> Vec<gtk::ListView>,
    ) {
        let (Some(start), Some(settings)) = (state.playback_follow_start, self.settings.current())
        else {
            return;
        };
        if self.pending.get() || self.seen.replace(Some(start)) == Some(start) {
            return;
        }
        if !settings.cursor && !settings.scroll {
            return;
        }
        let panes = mapped_panes();
        let foreground_visible = !panes.is_empty();
        let foreground_idle = !panes.iter().any(PlaylistPane::is_interacting);
        let mut panes: Vec<_> = panes.iter().map(|view| view.downgrade()).collect();
        let input = self.input.clone();
        let sequence = input.load(Ordering::Relaxed);
        let player = self.player.clone();
        let weak = Rc::downgrade(self);
        self.pending.set(true);
        glib::MainContext::default().spawn_local(async move {
            let receipt = gio::spawn_blocking(move || {
                let scope = player.playback_follow_scope(start)?;
                let allow_foreground = foreground_idle && input.load(Ordering::Relaxed) == sequence;
                let receipt = player
                    .follow_playback(
                        &scope,
                        settings.cursor,
                        settings.scroll,
                        allow_foreground,
                        foreground_visible,
                    )
                    .ok()?;
                (scope.foreground && allow_foreground).then_some(receipt)
            })
            .await
            .ok()
            .flatten();
            if let Some(receipt) = receipt {
                let mut display = settings;
                display.scroll = receipt.scroll_foreground;
                // A tab projection may not yet reflect the new active model.
                // Retry only a still-matching exact receipt, never another row.
                for _ in 0..80 {
                    let Some(runtime) = weak.upgrade() else {
                        return;
                    };
                    if panes.is_empty()
                        || runtime.input.load(Ordering::Relaxed) != sequence
                        || runtime.settings.current() != Some(settings)
                    {
                        break;
                    }
                    let state = runtime.player.snapshot();
                    if state.playback_follow_start != Some(start)
                        || state.active != Some(receipt.target.tab)
                    {
                        break;
                    }
                    let Some(tab) = state.tabs.iter().find(|tab| {
                        tab.id == receipt.target.tab
                            && tab.revision == receipt.revision
                            && (!display.cursor || tab.selected.as_ref() == [receipt.target.entry])
                    }) else {
                        break;
                    };
                    panes.retain(|candidate| {
                        candidate.upgrade().is_some_and(|view| {
                            view.is_mapped()
                                && !PlaylistPane::is_interacting(&view)
                                && PlaylistPane::follow_playback(
                                    &view,
                                    tab,
                                    receipt.target.entry,
                                    display,
                                ) == CurrentRowReveal::WaitingForProjection
                        })
                    });
                    if panes.is_empty() {
                        break;
                    }
                    drop(runtime);
                    glib::timeout_future(Duration::from_millis(33)).await;
                }
            }
            if let Some(runtime) = weak.upgrade() {
                runtime.pending.set(false);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::Mutex,
        time::{Duration, Instant},
    };

    struct Mock {
        persisted: Mutex<PlaybackFollowSettings>,
        fail_next: Mutex<bool>,
    }

    impl FileControl for Mock {
        fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
            match request {
                FileRequest::PlaybackFollowLoad => {
                    Ok(FileReply::PlaybackFollow(*self.persisted.lock().unwrap()))
                }
                FileRequest::PlaybackFollowSave(value) => {
                    if std::mem::take(&mut *self.fail_next.lock().unwrap()) {
                        return Err("Injected save error.".to_owned());
                    }
                    *self.persisted.lock().unwrap() = value;
                    Ok(FileReply::PlaybackFollow(value))
                }
                _ => Err("Unexpected file request.".to_owned()),
            }
        }
    }

    fn await_ui(mut condition: impl FnMut() -> bool) {
        let context = glib::MainContext::default();
        let start = Instant::now();
        while !condition() {
            assert!(start.elapsed() < Duration::from_secs(5));
            while context.pending() {
                context.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn legacy_menu_defaults_and_independent_switch_pairs() {
        let both = PlaybackFollowSettings::default();
        assert!(both.cursor && both.scroll);
        let scroll_only = Switch::Cursor.flipped(both);
        let cursor_only = Switch::Scroll.flipped(both);
        let neither = Switch::Scroll.flipped(scroll_only);
        assert!(!scroll_only.cursor && scroll_only.scroll);
        assert!(cursor_only.cursor && !cursor_only.scroll);
        assert!(!neither.cursor && !neither.scroll);
        assert_eq!(Switch::Cursor.flipped(neither), cursor_only);
    }

    #[test]
    fn menu_actions_reflect_only_durable_pairs_including_after_reload() {
        if std::env::var("DDB_TEST_PLAYBACK_FOLLOW_MENU_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let owner = gtk::ApplicationWindow::builder().build();
        let notice = gtk::Label::new(None);
        let service = Arc::new(Mock {
            persisted: Mutex::new(PlaybackFollowSettings::default()),
            fail_next: Mutex::new(false),
        });
        let installed = Settings::install(&owner, &notice, Some(service.clone()));
        await_ui(|| installed.cursor.is_enabled());
        let assert_state = |state: &Settings, cursor, scroll| {
            assert_eq!(
                state.current(),
                Some(PlaybackFollowSettings { cursor, scroll })
            );
            assert_eq!(
                state.cursor.state().and_then(|state| state.get::<bool>()),
                Some(cursor)
            );
            assert_eq!(
                state.scroll.state().and_then(|state| state.get::<bool>()),
                Some(scroll)
            );
        };
        assert_state(&installed, true, true);
        for (name, cursor, scroll) in [
            (Switch::Cursor.name(), false, true),
            (Switch::Scroll.name(), false, false),
            (Switch::Cursor.name(), true, false),
        ] {
            owner.lookup_action(name).unwrap().activate(None);
            await_ui(|| installed.cursor.is_enabled());
            assert_state(&installed, cursor, scroll);
            assert_eq!(
                *service.persisted.lock().unwrap(),
                PlaybackFollowSettings { cursor, scroll }
            );
        }
        *service.fail_next.lock().unwrap() = true;
        installed.scroll.activate(None);
        await_ui(|| installed.cursor.is_enabled());
        assert_state(&installed, true, false);
        assert!(notice.text().contains("Injected save error"));
        let other = gtk::ApplicationWindow::builder().build();
        let reloaded = Settings::install(&other, &notice, Some(service));
        await_ui(|| reloaded.cursor.is_enabled());
        assert_state(&reloaded, true, false);
    }
}
