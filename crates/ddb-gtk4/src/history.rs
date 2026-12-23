//! Read the bounded, exact Last Played log without scanning playlist rows on GTK.
use crate::chrome;
use ddb_core::{BusyOrClosed, Command, Control, Event, RecentTrack, RequestId};
use gtk::{gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    path::Path,
    rc::{Rc, Weak},
    sync::{mpsc::Receiver, Arc},
    time::{Duration, SystemTime},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Availability {
    InPlaylist,
    OnDisk,
    Stream,
    MissingFile,
}

impl Availability {
    fn label(self) -> &'static str {
        match self {
            Self::InPlaylist => "In playlist",
            Self::OnDisk => "On disk",
            Self::Stream => "Stream",
            Self::MissingFile => "File missing",
        }
    }

    fn playable(self) -> bool {
        !matches!(self, Self::MissingFile)
    }
}

#[derive(Clone, Debug)]
struct HistoryRow {
    track: RecentTrack,
    availability: Availability,
}

const LIMIT: usize = 1000;
const REFRESH: Duration = Duration::from_millis(600);

fn title(row: &RecentTrack) -> &str {
    row.recorded_title().unwrap_or_else(|| {
        let uri = &row.track_key().uri;
        if uri.contains("://") {
            return "Untitled track";
        }
        Path::new(uri)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or("Untitled track")
    })
}

fn played_at(time: Option<SystemTime>) -> String {
    time.and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .and_then(|time| i64::try_from(time.as_secs()).ok())
        .and_then(|seconds| glib::DateTime::from_unix_local(seconds).ok())
        .and_then(|date| date.format("%Y-%m-%d %H:%M:%S").ok())
        .map_or_else(|| "Time unknown".into(), |date| date.to_string())
}

fn label(alignment: f32, width: i32) -> gtk::Label {
    gtk::Label::builder()
        .xalign(alignment)
        .width_chars(width)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build()
}

fn row_widgets() -> (gtk::Box, [gtk::Label; 3]) {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.set_margin_start(8);
    row.set_margin_end(8);
    let title = label(0.0, 8);
    title.set_hexpand(true);
    let time = label(0.0, 19);
    let available = label(0.0, 12);
    row.append(&title);
    row.append(&time);
    row.append(&available);
    (row, [title, time, available])
}

fn factory() -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        if let Some(item) = item.downcast_ref::<gtk::ListItem>() {
            item.set_child(Some(&row_widgets().0));
        }
    });
    factory.connect_bind(|_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let (Some(values), Some(widget)) = (
            item.item().and_downcast::<glib::BoxedAnyObject>(),
            item.child(),
        ) else {
            return;
        };
        let row = values.borrow::<HistoryRow>();
        let availability = row.availability.label();
        let date = played_at(row.track.played_at);
        let mut child = widget.first_child();
        for text in [title(&row.track), &date, availability] {
            let Some(label) = child.take().and_downcast::<gtk::Label>() else {
                break;
            };
            label.set_label(text);
            label.set_tooltip_text(Some(text));
            child = label.next_sibling();
        }
        if row.availability.playable() {
            widget.remove_css_class("dim-label");
        } else {
            widget.add_css_class("dim-label");
        }
    });
    factory
}

struct Pane {
    view: glib::WeakRef<gtk::ListView>,
    selection: gtk::SingleSelection,
    stack: gtk::Stack,
    empty: gtk::Label,
    status: gtk::Label,
    play: gtk::Button,
    clear: gtk::Button,
    request: Cell<Option<RequestId>>,
}

impl Pane {
    fn mapped(&self) -> bool {
        self.stack.is_mapped()
    }

    fn selected(&self) -> Option<HistoryRow> {
        self.selection
            .selected_item()
            .and_downcast::<glib::BoxedAnyObject>()
            .map(|item| item.borrow::<HistoryRow>().clone())
    }

    fn update(&self, loaded: bool) {
        let count = self.selection.n_items();
        self.stack
            .set_visible_child_name(if count == 0 { "empty" } else { "rows" });
        self.empty.set_label(if loaded {
            "No played tracks yet."
        } else {
            "Loading Last Played…"
        });
        self.clear.set_sensitive(count != 0);
        self.play
            .set_sensitive(self.selected().is_some_and(|row| row.availability.playable()));
    }
}

pub(crate) struct History {
    control: Arc<dyn Control>,
    events: Receiver<Event>,
    rows: RefCell<Vec<HistoryRow>>,
    model: gio::ListStore,
    panes: RefCell<Vec<Weak<Pane>>>,
    tick: Cell<Option<glib::SourceId>>,
    dirty: Cell<bool>,
    busy: Cell<bool>,
    loaded: Cell<bool>,
    confirming: Cell<bool>,
    changes: Cell<u64>,
}

impl History {
    pub(crate) fn new(control: Arc<dyn Control>) -> Rc<Self> {
        let events = control.subscribe(64);
        Rc::new(Self {
            control,
            events,
            rows: RefCell::new(Vec::new()),
            model: gio::ListStore::new::<glib::BoxedAnyObject>(),
            panes: RefCell::new(Vec::new()),
            tick: Cell::new(None),
            dirty: Cell::new(true),
            busy: Cell::new(false),
            loaded: Cell::new(false),
            confirming: Cell::new(false),
            changes: Cell::new(0),
        })
    }

    pub(crate) fn panel(self: &Rc<Self>) -> gtk::Box {
        self.panel_with_close(None)
    }

    fn panel_with_close(self: &Rc<Self>, close: Option<&gtk::Button>) -> gtk::Box {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 4);
        root.set_vexpand(true);
        root.set_hexpand(true);
        let (heading, [title, date, availability]) = row_widgets();
        title.set_label("Last Played");
        date.set_label("Played at (local)");
        availability.set_label("Availability");
        heading.set_margin_start(12);
        heading.set_margin_end(12);
        heading.add_css_class("ddb-playlist-header");
        root.append(&heading);

        let selection = gtk::SingleSelection::builder()
            .model(&self.model)
            .autoselect(false)
            .can_unselect(true)
            .build();
        let view = gtk::ListView::new(Some(selection.clone()), Some(factory()));
        view.set_single_click_activate(false);
        view.update_property(&[gtk::accessible::Property::Label(
            "Last Played tracks, newest first",
        )]);
        let scroll = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hexpand(true)
            .has_frame(true)
            .margin_start(12)
            .margin_end(12)
            .margin_top(10)
            .child(&view)
            .build();
        let empty = gtk::Label::new(None);
        empty.add_css_class("dim-label");
        let stack = gtk::Stack::builder().hexpand(true).vexpand(true).build();
        stack.add_named(&empty, Some("empty"));
        stack.add_named(&scroll, Some("rows"));
        root.append(&stack);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        if close.is_some() && crate::adwaita_theme::is_modern() {
            actions.add_css_class("ddb-prefs-footer");
        } else {
            actions.set_margin_start(12);
            actions.set_margin_end(12);
            actions.set_margin_top(4);
            actions.set_margin_bottom(8);
        }
        let status = label(0.0, 0);
        status.set_hexpand(true);
        let play = gtk::Button::with_label("Play Selected");
        if crate::adwaita_theme::is_modern() {
            play.add_css_class("suggested-action");
        } else {
            play.add_css_class("ddb-pill-primary");
        }
        play.set_tooltip_text(Some(
            "Play from any open playlist, or re-add from disk into the Last Played playlist.",
        ));
        let clear = gtk::Button::with_label("Clear History…");
        if !crate::adwaita_theme::is_modern() {
            clear.add_css_class("ddb-pill-btn");
        }
        actions.append(&status);
        actions.append(&clear);
        if let Some(close_btn) = close {
            actions.append(close_btn);
        }
        actions.append(&play);
        root.append(&actions);

        let pane = Rc::new(Pane {
            view: view.downgrade(),
            selection: selection.clone(),
            stack,
            empty,
            status,
            play: play.clone(),
            clear: clear.clone(),
            request: Cell::new(None),
        });
        self.panes.borrow_mut().push(Rc::downgrade(&pane));
        pane.update(self.loaded.get());

        let target = Rc::downgrade(&pane);
        let hub = Rc::downgrade(self);
        selection.connect_selected_item_notify(move |_| {
            if let (Some(pane), Some(hub)) = (target.upgrade(), hub.upgrade()) {
                pane.update(hub.loaded.get());
            }
        });

        let target = Rc::downgrade(&pane);
        let hub = Rc::downgrade(self);
        play.connect_clicked(move |_| {
            if let (Some(pane), Some(hub)) = (target.upgrade(), hub.upgrade()) {
                if let Some(row) = pane.selected() {
                    hub.replay(&pane, &row.track);
                }
            }
        });
        let target = Rc::downgrade(&pane);
        let hub = Rc::downgrade(self);
        view.connect_activate(move |_, index| {
            if let (Some(pane), Some(hub)) = (target.upgrade(), hub.upgrade()) {
                if let Some(item) = hub.model.item(index).and_downcast::<glib::BoxedAnyObject>() {
                    hub.replay(&pane, &item.borrow::<HistoryRow>().track);
                }
            }
        });

        let target = Rc::downgrade(&pane);
        let hub = Rc::downgrade(self);
        clear.connect_clicked(move |button| {
            if let (Some(pane), Some(hub), Some(window)) = (
                target.upgrade(),
                hub.upgrade(),
                button.root().and_downcast::<gtk::Window>(),
            ) {
                hub.confirm_clear(&pane, &window);
            }
        });

        let hub = Rc::downgrade(self);
        root.connect_map(move |_| {
            // The mapped widget owns its pane; the hub only keeps weak references.
            let _keep_alive = &pane;
            if let Some(hub) = hub.upgrade() {
                hub.dirty.set(true);
                hub.start();
            }
        });
        root
    }

    fn start(self: &Rc<Self>) {
        self.poll();
        if let Some(id) = self.tick.take() {
            self.tick.set(Some(id));
            return;
        }
        let weak = Rc::downgrade(self);
        self.tick
            .set(Some(glib::timeout_add_local(REFRESH, move || {
                let Some(hub) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                if hub.poll() {
                    glib::ControlFlow::Continue
                } else {
                    hub.tick.take();
                    glib::ControlFlow::Break
                }
            })));
    }

    fn poll(self: &Rc<Self>) -> bool {
        let panes = {
            let mut panes = self.panes.borrow_mut();
            panes.retain(|pane| pane.strong_count() > 0);
            panes.iter().filter_map(Weak::upgrade).collect::<Vec<_>>()
        };
        if !panes.iter().any(|pane| pane.mapped()) {
            return false;
        }
        for event in self.events.try_iter().take(64) {
            match event {
                Event::Changed { .. } => self.dirty.set(true),
                Event::Failure { request_id, reason } => {
                    for pane in &panes {
                        if pane.request.get() == Some(request_id) {
                            pane.status.set_label(&reason);
                        }
                    }
                }
                _ => {}
            }
        }
        if self.dirty.get() && !self.busy.replace(true) {
            self.dirty.set(false);
            let control = self.control.clone();
            let changes = self.changes.get();
            let weak = Rc::downgrade(self);
            glib::MainContext::default().spawn_local(async move {
                let rows = gio::spawn_blocking(move || {
                    let recent = control.recent_history(LIMIT);
                    let live_keys: HashSet<_> = control
                        .snapshot()
                        .tabs
                        .iter()
                        .flat_map(|tab| tab.entries.iter().map(|entry| entry.track.key.clone()))
                        .collect();
                    let mut disk_cache: HashMap<String, bool> = HashMap::new();
                    recent
                        .iter()
                        .map(|track| {
                            let availability = if track.available.is_some()
                                || live_keys.contains(track.track_key())
                            {
                                Availability::InPlaylist
                            } else {
                                let uri = &track.track_key().uri;
                                if uri.contains("://") {
                                    Availability::Stream
                                } else {
                                    let exists = *disk_cache
                                        .entry(uri.clone())
                                        .or_insert_with(|| Path::new(uri).is_file());
                                    if exists {
                                        Availability::OnDisk
                                    } else {
                                        Availability::MissingFile
                                    }
                                }
                            };
                            HistoryRow {
                                track: track.clone(),
                                availability,
                            }
                        })
                        .collect::<Vec<_>>()
                })
                .await;
                let Some(hub) = weak.upgrade() else { return };
                hub.busy.set(false);
                if hub.changes.get() == changes {
                    match rows {
                        Ok(rows) => hub.apply(rows),
                        Err(_) => hub.dirty.set(true),
                    }
                }
            });
        }
        true
    }

    fn apply(&self, new_rows: Vec<HistoryRow>) {
        let views: Vec<_> = self
            .panes
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .map(|pane| (pane.selected(), pane))
            .collect();
        self.loaded.set(true);
        let unchanged = {
            let current = self.rows.borrow();
            current.len() == new_rows.len()
                && current.iter().zip(&new_rows).all(|(a, b)| {
                    a.track == b.track && a.availability == b.availability
                })
        };
        if !unchanged {
            let objects: Vec<_> = new_rows
                .iter()
                .cloned()
                .map(glib::BoxedAnyObject::new)
                .collect();
            self.model.splice(0, self.model.n_items(), &objects);
            for (previous, pane) in &views {
                let index = previous.as_ref().and_then(|previous| {
                    let mut rows = new_rows.iter().enumerate().filter(|(_, row)| {
                        previous.track.played_at == row.track.played_at
                            && previous.track.track_key() == row.track.track_key()
                    });
                    let index = rows.next()?.0;
                    rows.next().is_none().then_some(index as u32)
                });
                pane.selection
                    .set_selected(index.unwrap_or(gtk::INVALID_LIST_POSITION));
            }
            self.rows.replace(new_rows);
        }
        for (_, pane) in views {
            pane.update(true);
        }
    }

    fn submit(self: &Rc<Self>, pane: &Pane, command: Command) {
        match self.control.try_command(command) {
            Ok(id) => {
                pane.request.set(Some(id));
                pane.status.set_label("");
                self.changes.set(self.changes.get().wrapping_add(1));
                self.dirty.set(true);
                self.start();
            }
            Err(BusyOrClosed::Busy) => pane.status.set_label("The player is busy. Try again."),
            Err(BusyOrClosed::Closed) => pane.status.set_label("The player is no longer running."),
        }
    }

    fn replay(self: &Rc<Self>, pane: &Pane, row: &RecentTrack) {
        if let Some(command) = row.play_command() {
            self.submit(pane, command);
            return;
        }
        let key = row.track_key();
        let in_tabs = self
            .control
            .snapshot()
            .tabs
            .iter()
            .any(|tab| tab.entries.iter().any(|entry| entry.track.key == *key));
        let playable = in_tabs || key.uri.contains("://") || Path::new(&key.uri).is_file();
        if playable {
            self.submit(pane, Command::PlayHistoryTrack { key: key.clone() });
        } else {
            pane.status
                .set_label("This file is no longer available.");
        }
    }

    fn confirm_clear(self: &Rc<Self>, pane: &Rc<Pane>, window: &gtk::Window) {
        if self.model.n_items() == 0 || self.confirming.replace(true) {
            return;
        }
        let dialog = adw::AlertDialog::builder()
            .heading("Clear Last Played?")
            .body("This clears the log and resets Previous-track navigation. Playlists and media files are unchanged.")
            .close_response("cancel")
            .default_response("cancel")
            .build();
        adw::prelude::AlertDialogExt::add_response(&dialog, "cancel", "Cancel");
        adw::prelude::AlertDialogExt::add_response(&dialog, "clear", "Clear History");
        adw::prelude::AlertDialogExt::set_response_appearance(
            &dialog,
            "clear",
            adw::ResponseAppearance::Destructive,
        );
        let owner = window.clone();
        let weak = Rc::downgrade(self);
        let pane = Rc::downgrade(pane);
        glib::MainContext::default().spawn_local(async move {
            let result = adw::prelude::AlertDialogExtManual::choose_future(dialog, &owner).await;
            if let Some(hub) = weak.upgrade() {
                hub.confirming.set(false);
                if let (true, Some(pane)) = (result == "clear", pane.upgrade()) {
                    hub.submit(&pane, Command::ClearHistory);
                }
            }
        });
    }

    fn focus_panel(&self) -> bool {
        self.panes
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .any(|pane| {
                if pane.mapped() {
                    if let Some(view) = pane.view.upgrade() {
                        view.grab_focus();
                    }
                    true
                } else {
                    false
                }
            })
    }
}

impl Drop for History {
    fn drop(&mut self) {
        if let Some(tick) = self.tick.take() {
            tick.remove();
        }
    }
}

pub(crate) fn install(window: &gtk::ApplicationWindow, history: Rc<History>) {
    let parent = window.downgrade();
    let open: RefCell<Option<crate::overlay_dialog::WeakSheet>> = RefCell::new(None);
    chrome::action(window, "last-played", move || {
        if let Some(dialog) = open
            .borrow()
            .as_ref()
            .and_then(crate::overlay_dialog::WeakSheet::upgrade)
            .filter(|s| s.is_visible())
        {
            dialog.present();
            return;
        }
        if history.focus_panel() {
            return;
        }
        let Some(parent) = parent.upgrade() else {
            return;
        };
        let (width, height) = crate::preferences::preference_size(&parent);
        let button = gtk::Button::with_label("Close");
        if !crate::adwaita_theme::is_modern() {
            button.add_css_class("ddb-pill-btn");
        }
        let body = if crate::adwaita_theme::is_modern() {
            let panel = history.panel_with_close(Some(&button));
            panel.set_vexpand(true);
            panel
        } else {
            let panel = history.panel();
            panel.set_vexpand(true);
            let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
            body.append(&panel);
            let footer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            footer.add_css_class("ddb-prefs-footer");
            button.set_hexpand(true);
            button.set_halign(gtk::Align::End);
            footer.append(&button);
            body.append(&footer);
            body
        };
        let dialog = crate::overlay_dialog::Sheet::new(
            &parent,
            "Last Played",
            width,
            height.min(420),
            true,
        );
        dialog.set_child(Some(&body));
        let weak = dialog.downgrade();
        button.connect_clicked(move |_| {
            if let Some(dialog) = weak.upgrade() {
                dialog.close();
            }
        });
        let weak = dialog.downgrade();
        dialog.on_escape(move || {
            if let Some(dialog) = weak.upgrade() {
                dialog.close();
            }
        });
        *open.borrow_mut() = Some(dialog.downgrade());
        dialog.present();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_core::{PlaybackStatus, Player};
    use ddb_plugin_api::{EntryId, Track, TrackKey, TrackRange};
    use std::{collections::BTreeMap, time::Instant};

    fn track(name: &str, start: u64) -> Track {
        Track {
            key: TrackKey {
                uri: "/synthetic/shared.wav".into(),
                stream: None,
                range: TrackRange::new(start, Some(start + 44_100)).unwrap(),
            },
            sample_rate: Some(44_100),
            tags: BTreeMap::from([("title".into(), vec![name.into()])]),
            cue: None,
        }
    }

    fn play(player: &Player, entry: EntryId) {
        player.try_command(Command::PlayEntry(entry)).unwrap();
        let epoch = player.snapshot().playhead.epoch;
        assert!(player.report_ready(epoch, 44_100, Some(44_100), true));
        assert!(player.report_position(epoch, 312));
    }

    fn await_gtk(mut check: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let main = glib::MainContext::default();
        while !check() {
            for _ in 0..24 {
                if !main.pending() {
                    break;
                }
                main.iteration(false);
            }
            assert!(Instant::now() < deadline, "Last Played did not update");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn real_gtk_history_selects_without_playing_and_rejects_a_stale_exact_row() {
        if std::env::var_os("DDB_TEST_HISTORY_GTK").is_none() {
            return;
        }
        gtk::init().expect("run Last Played test inside private Xvfb");
        let player = Arc::new(Player::new());
        let tab = player.snapshot().active.unwrap();
        player
            .try_command(Command::Insert {
                tab,
                at: None,
                tracks: vec![track("First Range", 0), track("Second Range", 44_100)],
            })
            .unwrap();
        let snapshot = player.snapshot();
        let first = snapshot.tabs[0].entries[0].id;
        let second = snapshot.tabs[0].entries[1].id;
        play(&player, first);
        play(&player, second);
        player.try_command(Command::Stop).unwrap();

        let history = History::new(player.clone());
        let content = history.panel();
        let window = gtk::Window::builder()
            .default_width(640)
            .default_height(350)
            .child(&content)
            .build();
        let pane = history.panes.borrow()[0].upgrade().unwrap();
        window.present();
        await_gtk(|| history.model.n_items() == 2);
        assert_eq!(title(&history.rows.borrow()[0].track), "Second Range");
        assert_eq!(title(&history.rows.borrow()[1].track), "First Range");
        assert_ne!(
            played_at(history.rows.borrow()[0].track.played_at),
            "Time unknown"
        );
        assert!(!pane.play.is_sensitive());
        pane.selection.set_selected(1);
        assert!(pane.play.is_sensitive());
        assert_eq!(player.snapshot().playhead.status, PlaybackStatus::Stopped);

        pane.play.emit_clicked();
        assert_eq!(player.snapshot().playhead.entry, Some(first));
        assert_eq!(player.snapshot().playhead.status, PlaybackStatus::Buffering);
        player.try_command(Command::Stop).unwrap();

        pane.selection.set_selected(0);
        let remembered = pane.selected().unwrap().track;
        assert_eq!(remembered.available.as_ref().unwrap().entry_id, second);
        player.remove_entries(tab, &[second]).unwrap();
        assert!(remembered.play_command().is_some()); // The widget still holds a stale copy.
        history.replay(&pane, &remembered);
        assert_eq!(player.snapshot().playhead.status, PlaybackStatus::Stopped);
        await_gtk(|| {
            !pane.play.is_sensitive()
                && pane
                    .status
                    .label()
                    .contains("no longer has this playlist entry")
        });
        assert_eq!(title(&pane.selected().unwrap().track), "Second Range");
        assert!(pane.selected().unwrap().track.available.is_none());
        assert_eq!(player.snapshot().tabs[0].entries[0].id, first);

        history.submit(&pane, Command::ClearHistory);
        await_gtk(|| history.model.n_items() == 0);
        assert_eq!(player.snapshot().tabs[0].entries.len(), 1);
        assert!(!pane.play.is_sensitive() && !pane.clear.is_sensitive());
        window.close();
    }
}
