mod session_exit;

use crate::{
    bookmarks, chrome,
    files::{ask, FileReply, FileRequest, LegacyReplayGainScope, WindowFileWork},
    history::History,
    layout::{Editor, Kind, Layout, Node, Preset},
    live_visual::{Hub, LivePaint, PanelKind},
    model::PlaylistModel,
    playback_follow,
    playlist::{
        CurrentRowReveal, PlaybackTextPalette, PlaylistPane, PlaylistSettings, StartupSelection,
    },
    playlist_clipboard,
};
use ddb_core::{Command, Control, PlaybackStatus, Playhead, SessionFocus, Snapshot, TabSnapshot};
use ddb_plugin_api::{Entry, EntryId};
use gtk::{gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    io::Read,
    rc::Rc,
    sync::Arc,
    task::{Poll, Waker},
    time::Duration,
};

struct SearchTarget {
    panel: u32,
    bar: glib::WeakRef<gtk::SearchBar>,
    entry: glib::WeakRef<gtk::SearchEntry>,
    list: glib::WeakRef<gtk::ListView>,
    group: gtk::CheckButton,
    find_mode: Rc<dyn Fn(bool) -> bool>,
    flush_viewport: Box<dyn Fn()>,
}

struct View {
    editor: Rc<RefCell<Editor>>,
    player: Arc<dyn Control>,
    files: Option<Arc<dyn crate::files::FileControl>>,
    live_visual: Option<Rc<Hub>>,
    text_palette: PlaybackTextPalette,
    history: Rc<History>,
    bookmarks: Option<Rc<bookmarks::Actions>>,
    clipboard: Option<Rc<playlist_clipboard::Actions>>,
    trash: Option<Rc<crate::trash::Actions>>,
    abx: Option<Rc<crate::abx::Actions>>,
    gain_batch: Option<Rc<crate::track_gain_batch::Actions>>,
    window: glib::WeakRef<gtk::ApplicationWindow>,
    model: PlaylistModel,
    content: glib::WeakRef<gtk::Box>,
    choices: glib::WeakRef<gtk::DropDown>,
    panel_ids: RefCell<Vec<u32>>,
    notice: glib::WeakRef<gtk::Label>,
    search_targets: RefCell<Vec<SearchTarget>>,
    last_playlist_focus: glib::WeakRef<gtk::ListView>,
    group_sync_pending: Cell<bool>,
    layout_revision: Cell<u64>,
    written_layout_revision: Cell<u64>,
    pending_layout: RefCell<Option<(u64, String)>>,
    saving_layout: Cell<bool>,
    layout_write_error: RefCell<Option<String>>,
    layout_idle: RefCell<Option<Waker>>,
    file_work: Rc<WindowFileWork>,
    layout_ready: Cell<bool>,
    startup_selection: RefCell<Option<Rc<StartupSelection>>>,
    jump_pending: Cell<bool>,
    jump_input: Cell<u64>,
    playback_follow: Rc<playback_follow::Runtime>,
}

impl View {
    fn notice(&self, message: &str) {
        if let Some(label) = self.notice.upgrade() {
            label.set_label(message);
        }
    }

    fn selected_track(&self) -> Option<EntryId> {
        self.selected_entry().map(|entry| entry.id)
    }

    fn playlist_with_focus(&self) -> Option<gtk::ListView> {
        let focus = self
            .window
            .upgrade()
            .and_then(|window| gtk::prelude::GtkWindowExt::focus(&window));
        let mut first = None;
        for target in self.search_targets.borrow().iter() {
            let Some(list) = target.list.upgrade().filter(|list| list.is_mapped()) else {
                continue;
            };
            if focus.as_ref().is_some_and(|focus| {
                focus == list.upcast_ref::<gtk::Widget>()
                    || focus.is_ancestor(&list)
                    || target
                        .bar
                        .upgrade()
                        .is_some_and(|bar| focus.is_ancestor(&bar))
            }) {
                return Some(list);
            }
            first.get_or_insert(list);
        }
        self.last_playlist_focus
            .upgrade()
            .filter(|list| list.is_mapped())
            .or(first)
    }

    fn find_playlist(&self, legacy: bool) {
        let Some(list) = self.playlist_with_focus() else {
            return;
        };
        let search = self.search_targets.borrow().iter().find_map(|target| {
            if target.list.upgrade().as_ref() != Some(&list) {
                return None;
            }
            Some((
                target.bar.upgrade()?,
                target.entry.upgrade()?,
                target.find_mode.clone(),
            ))
        });
        // Release the target registry borrow before GTK dispatches focus.
        if let Some((bar, entry, configure)) = search.filter(|(bar, _, _)| bar.is_mapped()) {
            if !configure(legacy) {
                self.notice("Wait for the active playlist before using Find.");
                return;
            }
            bar.set_search_mode(true);
            if legacy {
                entry.select_region(0, -1);
            }
            if entry.grab_focus() {
                self.last_playlist_focus.set(Some(&list));
            }
        }
    }

    fn jump_to_current(self: &Rc<Self>) {
        if self.jump_pending.get() {
            return;
        }
        let Some(list) = self.playlist_with_focus() else {
            self.notice("Show a playlist panel to jump to the current track.");
            return;
        };
        let Some(observed) = CurrentTrack::observe(self.player.snapshot().playhead) else {
            self.notice("There is no current track to jump to.");
            return;
        };
        self.jump_pending.set(true);
        let input = self.jump_input.get();
        let list = list.downgrade();
        let player = self.player.clone();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let receipt = gio::spawn_blocking(move || {
                player.jump_to_current_track(observed.epoch, observed.entry)
            })
            .await;
            let Some(owner) = weak.upgrade() else {
                return;
            };
            let target = match receipt {
                Ok(Ok(target)) if target.entry == observed.entry => target,
                Ok(Err(error)) => {
                    owner.finish_jump(input, &format!("Could not jump to the current track: {error}"));
                    return;
                }
                _ => {
                    owner.finish_jump(input, "The current track could not be located.");
                    return;
                }
            };
            drop(owner);
            // The active-tab update and filtering/grouping projection are
            // asynchronous. Never scroll a position from the previous view.
            for _ in 0..80 {
                let Some(owner) = weak.upgrade() else {
                    return;
                };
                if owner.jump_input.get() != input {
                    owner.jump_pending.set(false);
                    return;
                }
                let Some(list) = list.upgrade().filter(WidgetExt::is_mapped) else {
                    owner.finish_jump(input, "The target playlist panel is no longer visible.");
                    return;
                };
                let snapshot = owner.player.snapshot();
                let Some(tab) = observed.marked_tab(&snapshot, target) else {
                    owner.finish_jump(input, "Playback or the playlist selection changed before the jump.");
                    return;
                };
                let still_current = {
                    let weak = weak.clone();
                    move || {
                        weak.upgrade().is_some_and(|owner| {
                            owner.jump_input.get() == input
                                && observed.marked_tab(&owner.player.snapshot(), target).is_some()
                        })
                    }
                };
                match PlaylistPane::reveal_current(&list, tab, target.entry, still_current) {
                    CurrentRowReveal::WaitingForProjection => {}
                    CurrentRowReveal::HiddenBySearch => {
                        owner.finish_jump(input, "The current track is hidden by playlist search. Clear the search and try again.");
                        return;
                    }
                    CurrentRowReveal::Missing => {
                        owner.finish_jump(input, "The current occurrence is no longer displayed.");
                        return;
                    }
                    CurrentRowReveal::Revealed => {
                        owner.finish_jump(input, "Current track selected.");
                        return;
                    }
                }
                drop(owner);
                glib::timeout_future(Duration::from_millis(33)).await;
            }
            if let Some(owner) = weak.upgrade() {
                owner.finish_jump(input, "The playlist view is still updating. Try again.");
            }
        });
    }

    fn finish_jump(&self, input: u64, message: &str) {
        self.jump_pending.set(false);
        if self.jump_input.get() == input {
            self.notice(message);
        }
    }

    fn selected_entry(&self) -> Option<Entry> {
        let state = self.player.snapshot();
        let tab = state.tabs.iter().find(|tab| Some(tab.id) == state.active)?;
        let list = self.playlist_with_focus()?;
        PlaylistPane::selected_entry(&list, &tab.entries)
    }

    fn conversion_selection(&self) -> Result<Vec<Entry>, String> {
        let state = self.player.snapshot();
        let tab = state
            .tabs
            .iter()
            .find(|tab| Some(tab.id) == state.active)
            .ok_or("No active playlist.")?;
        let list = self
            .playlist_with_focus()
            .ok_or("Show the active playlist first.")?;
        PlaylistPane::conversion_selection(&list, tab)
    }

    fn property_selection(&self) -> Result<Vec<EntryId>, String> {
        let state = self.player.snapshot();
        let tab = state
            .tabs
            .iter()
            .find(|tab| Some(tab.id) == state.active)
            .ok_or("No active playlist.")?;
        let list = self
            .playlist_with_focus()
            .ok_or("Show the active playlist first.")?;
        PlaylistPane::property_selection(&list, &tab.entries)
    }

    fn group_button(&self) -> Option<gtk::CheckButton> {
        let list = self.playlist_with_focus()?;
        self.search_targets.borrow().iter().find_map(|target| {
            (target.list.upgrade().as_ref() == Some(&list)).then(|| target.group.clone())
        })
    }

    fn reflect_group_action(&self) {
        let Some(action) = self
            .window
            .upgrade()
            .and_then(|window| window.lookup_action("group-playlist"))
            .and_downcast::<gio::SimpleAction>()
        else {
            return;
        };
        let group = self.group_button();
        action.set_enabled(
            group
                .as_ref()
                .is_some_and(gtk::prelude::WidgetExt::is_sensitive),
        );
        action.set_state(&group.is_some_and(|group| group.is_active()).to_variant());
    }

    fn reflect_group_after_map(self: &Rc<Self>) {
        if self.group_sync_pending.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(view) = weak.upgrade() {
                view.group_sync_pending.set(false);
                view.reflect_group_action();
            }
        });
    }

    fn group_toggled(self: &Rc<Self>, id: u32, active: bool) {
        if self.file_work.is_exiting() {
            return;
        }
        let result = self.editor.borrow_mut().set_grouped(id, active);
        match result {
            Ok(true) => self.persist_layout(),
            Ok(false) => {}
            Err(message) => self.notice(message),
        }
        self.reflect_group_action();
    }

    fn comparison_targets(&self) -> Result<Vec<crate::files::TrackActionTarget>, String> {
        let state = self.player.snapshot();
        let tab = state
            .tabs
            .iter()
            .find(|tab| Some(tab.id) == state.active)
            .ok_or("No active playlist.")?;
        let list = self
            .playlist_with_focus()
            .ok_or("Show the active playlist first.")?;
        PlaylistPane::comparison_targets(&list, &tab.entries)
    }

    fn clipboard_scope(&self, list: Option<&gtk::ListView>) -> Option<playlist_clipboard::Scope> {
        let state = self.player.snapshot();
        let tab = state.tabs.iter().find(|tab| Some(tab.id) == state.active)?;
        let list = match list {
            Some(list) if list.is_mapped() => list.clone(),
            Some(_) => return None,
            None => self.playlist_with_focus()?,
        };
        Some(playlist_clipboard::Scope {
            tab: tab.clone(),
            selected: PlaylistPane::checked_selection(&list, &tab.entries)?.map(|entry| entry.id),
        })
    }

    fn rebuild(self: &Rc<Self>) {
        let (Some(content), Some(choices)) = (self.content.upgrade(), self.choices.upgrade())
        else {
            return;
        };
        let old_id = self
            .panel_ids
            .borrow()
            .get(choices.selected() as usize)
            .copied();
        for target in self.search_targets.borrow().iter() {
            (target.flush_viewport)();
        }
        let layout = if crate::adwaita_theme::is_modern() {
            Layout::preset(Preset::Classic)
        } else {
            self.editor.borrow().layout().clone()
        };
        let mut ids = Vec::new();
        let names = gtk::StringList::new(&[]);
        add_choices(&names, &mut ids, &layout.root, 0);
        let selected = old_id
            .and_then(|id| ids.iter().position(|&candidate| candidate == id))
            .unwrap_or(0);
        choices.set_model(Some(&names));
        choices.set_selected(selected as u32);
        *self.panel_ids.borrow_mut() = ids;
        while let Some(old) = content.first_child() {
            content.remove(&old);
        }
        self.search_targets.borrow_mut().clear();
        self.last_playlist_focus.set(None::<&gtk::ListView>);
        content.append(&render(&layout.root, self));
        self.reflect_group_after_map();
    }

    fn edit(self: &Rc<Self>, action: impl FnOnce(&mut Editor, u32) -> Result<(), &'static str>) {
        if self.file_work.is_exiting() {
            return;
        }
        let picked = self
            .choices
            .upgrade()
            .and_then(|choice| {
                self.panel_ids
                    .borrow()
                    .get(choice.selected() as usize)
                    .copied()
            })
            .unwrap_or_else(|| self.editor.borrow().layout().root.id);
        let before = self.editor.borrow().layout().clone();
        let result = action(&mut self.editor.borrow_mut(), picked);
        match result {
            Ok(()) => {
                self.notice("");
                if self.editor.borrow().layout() != &before {
                    self.rebuild();
                    self.persist_layout();
                }
            }
            Err(message) => self.notice(message),
        }
    }

    fn offer_startup_selection(self: &Rc<Self>) {
        if !self.layout_ready.get() || self.startup_selection.borrow().is_none() {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            let Some(view) = weak.upgrade() else {
                return;
            };
            let Some(list) = view.playlist_with_focus() else {
                return;
            };
            let Some(startup) = view.startup_selection.take() else {
                return;
            };
            if startup.is_cancelled() {
                return;
            }
            let state = view.player.snapshot();
            if state.active != Some(startup.target.tab)
                || state.playhead.status != ddb_core::PlaybackStatus::Stopped
            {
                return;
            }
            if let Some(tab) = state.tabs.iter().find(|tab| tab.id == startup.target.tab) {
                PlaylistPane::restore_startup_selection(&list, startup, tab.selected.clone());
            }
        });
    }

    fn restore_layout(self: &Rc<Self>) {
        let Some(files) = self.files.clone() else {
            self.layout_ready.set(true);
            self.offer_startup_selection();
            return;
        };
        let weak = Rc::downgrade(self);
        let revision = self.layout_revision.get();
        glib::MainContext::default().spawn_local(async move {
            let result = ask(files, FileRequest::LoadActiveLayout).await;
            let Some(view) = weak.upgrade() else {
                return;
            };
            view.layout_ready.set(true);
            if view.layout_revision.get() != revision {
                if let Some(startup) = view.startup_selection.take() {
                    startup.cancel();
                }
                return;
            }
            match result {
                Ok(FileReply::ActiveLayout(Some(text))) => {
                    match Layout::from_json(text.as_bytes()).and_then(Editor::new) {
                        Ok(editor) => {
                            *view.editor.borrow_mut() = editor;
                            view.rebuild();
                        }
                        Err(reason) => {
                            view.notice(&format!("Active layout was not restored: {reason}"))
                        }
                    }
                }
                Err(reason) => view.notice(&format!("Active layout was not restored: {reason}")),
                _ => {}
            }
            view.offer_startup_selection();
        });
    }

    fn persist_layout(self: &Rc<Self>) {
        self.layout_revision
            .set(self.layout_revision.get().wrapping_add(1));
        self.queue_layout_save();
    }

    fn note_layout_error(&self, error: String) {
        self.notice(&format!("Active layout was not saved: {error}"));
        self.layout_write_error.replace(Some(error));
    }

    fn queue_layout_save(self: &Rc<Self>) {
        let Some(files) = self.files.clone() else {
            return;
        };
        let revision = self.layout_revision.get();
        let doc = {
            let editor = self.editor.borrow();
            editor
                .layout()
                .to_json()
                .map_err(|reason| reason.to_string())
                .and_then(|bytes| String::from_utf8(bytes).map_err(|error| error.to_string()))
        };
        let doc = match doc {
            Ok(doc) => doc,
            Err(error) => {
                self.pending_layout.take();
                self.note_layout_error(error);
                return;
            }
        };
        self.pending_layout.replace(Some((revision, doc)));
        if self.saving_layout.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            loop {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                let Some((revision, doc)) = view.pending_layout.take() else {
                    view.saving_layout.set(false);
                    if let Some(waiter) = view.layout_idle.take() {
                        waiter.wake();
                    }
                    return;
                };
                drop(view);
                let reply = ask(files.clone(), FileRequest::SaveActiveLayout(doc)).await;
                if let Some(view) = weak.upgrade() {
                    match reply {
                        Ok(FileReply::Done) => {
                            view.written_layout_revision.set(revision);
                            if view.layout_revision.get() == revision {
                                view.layout_write_error.take();
                            }
                        }
                        Ok(_) if view.layout_revision.get() == revision => {
                            view.note_layout_error("The player did not confirm the write.".into());
                        }
                        Err(reason) if view.layout_revision.get() == revision => {
                            view.note_layout_error(reason);
                        }
                        _ => {}
                    }
                }
            }
        });
    }

    async fn wait_for_layout(self: &Rc<Self>, retry: bool) -> Result<(), String> {
        if retry
            && !self.saving_layout.get()
            && self.layout_revision.get() != self.written_layout_revision.get()
        {
            self.queue_layout_save();
        }
        std::future::poll_fn(|context| {
            if self.saving_layout.get() {
                self.layout_idle.replace(Some(context.waker().clone()));
                return Poll::Pending;
            }
            if self.layout_revision.get() == self.written_layout_revision.get() {
                Poll::Ready(Ok(()))
            } else {
                Poll::Ready(Err(self
                    .layout_write_error
                    .borrow()
                    .clone()
                    .unwrap_or_else(|| {
                        "The latest layout was not confirmed saved.".into()
                    })))
            }
        })
        .await
    }

    fn flush_playlist_viewports(&self) {
        for target in self.search_targets.borrow().iter() {
            (target.flush_viewport)();
        }
    }
}

fn add_choices(choice: &gtk::StringList, ids: &mut Vec<u32>, node: &Node, depth: usize) {
    let label = format!("{}{}", "  ".repeat(depth), node.kind.label());
    choice.append(&label);
    ids.push(node.id);
    for child in node.children() {
        add_choices(choice, ids, child, depth + 1);
    }
}

fn split_limit(allocated: i32, maximum: i32) -> Option<i32> {
    let limit = allocated.min(maximum);
    (limit > 1).then_some(limit)
}

fn split_extent(pane: &gtk::Paned) -> i32 {
    if pane.orientation() == gtk::Orientation::Vertical {
        pane.height()
    } else {
        pane.width()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CurrentTrack {
    epoch: u64,
    entry: EntryId,
}

impl CurrentTrack {
    fn observe(playhead: Playhead) -> Option<Self> {
        if playhead.status == PlaybackStatus::Stopped {
            return None;
        }
        Some(Self {
            epoch: playhead.epoch,
            entry: playhead.entry?,
        })
    }

    fn marked_tab(self, snapshot: &Snapshot, target: SessionFocus) -> Option<&TabSnapshot> {
        if Self::observe(snapshot.playhead) != Some(self)
            || target.entry != self.entry
            || snapshot.active != Some(target.tab)
        {
            return None;
        }
        snapshot
            .tabs
            .iter()
            .find(|tab| tab.id == target.tab && tab.selected.as_ref() == [target.entry])
    }
}

fn render(node: &Node, view: &Rc<View>) -> gtk::Widget {
    match &node.kind {
        Kind::Split {
            vertical,
            ratio,
            children,
        } => {
            let orientation = if *vertical {
                gtk::Orientation::Vertical
            } else {
                gtk::Orientation::Horizontal
            };
            let pane = gtk::Paned::new(orientation);
            pane.set_wide_handle(true);
            pane.set_vexpand(true);
            pane.set_hexpand(true);
            pane.set_start_child(Some(&render(&children[0], view)));
            pane.set_end_child(Some(&render(&children[1], view)));
            let ratio = f64::from(*ratio);
            let id = node.id;
            let weak_view = Rc::downgrade(view);
            pane.add_tick_callback(move |pane, _| {
                // Before the first allocation GTK can report G_MAXINT as the
                // position limit. Applying a ratio to that value pins the
                // divider against one edge when the real limits arrive.
                let Some(size) = split_limit(split_extent(pane), pane.max_position()) else {
                    return glib::ControlFlow::Continue;
                };
                let minimum = pane.min_position().clamp(0, size);
                let position = (f64::from(size) * ratio).round() as i32;
                pane.set_position(position.clamp(minimum, size));
                let weak_view = weak_view.clone();
                let last_extent = Cell::new(size);
                pane.connect_position_notify(move |pane| {
                    if let (Some(size), Some(view)) = (
                        split_limit(split_extent(pane), pane.max_position()),
                        weak_view.upgrade(),
                    ) {
                        if pane.is_mapped()
                            && last_extent.replace(size) == size
                            && !view.file_work.is_exiting()
                        {
                            view.editor
                                .borrow_mut()
                                .adjust_ratio(id, pane.position() as f32 / size as f32);
                            view.persist_layout();
                        }
                    }
                });
                glib::ControlFlow::Break
            });
            pane.upcast()
        }
        Kind::Tabs { children } => {
            let tabs = gtk::Notebook::builder().hexpand(true).vexpand(true).build();
            for child in children {
                tabs.append_page(
                    &render(child, view),
                    Some(&gtk::Label::new(Some(child.kind.label()))),
                );
            }
            tabs.upcast()
        }
        Kind::Playlist | Kind::PlaylistColumns { .. } => {
            let player = view.player.clone();
            let default = PlaylistSettings::default();
            let settings = match &node.kind {
                Kind::PlaylistColumns { settings } => settings,
                _ => &default,
            };
            match PlaylistPane::with_bookmarks(
                &view.model,
                settings,
                view.bookmarks.clone(),
                view.abx.clone(),
                view.gain_batch.clone(),
                view.notice.upgrade().as_ref(),
                view.text_palette.clone(),
                move |entry| {
                    let _ = player.try_command(Command::PlayEntry(entry.id));
                },
            ) {
                Ok(pane) => {
                    pane.remember_marks(view.player.clone());
                    if let Some(trash) = &view.trash {
                        pane.enable_trash(trash.clone());
                    }
                    if let Some(files) = &view.files {
                        pane.enable_metadata_reload(files.clone());
                        let service = files.clone();
                        let player = view.player.clone();
                        let notice = view.notice.clone();
                        crate::batch_two_ui::file_drop(&pane.view, move |paths| {
                            let (Some(target), Some(notice)) = (
                                crate::batch_two_ui::active(&player.snapshot()),
                                notice.upgrade(),
                            ) else {
                                return false;
                            };
                            crate::batch_two_ui::start_import(
                                service.clone(),
                                target,
                                paths,
                                crate::files::BrowserImportDisposition::Add,
                                &notice,
                            );
                            true
                        });
                    }
                    crate::batch_two_ui::playlist_gestures(&pane.view, view.player.clone());
                    let flush_viewport = pane.remember_viewport(view.player.clone());
                    let owner = Rc::downgrade(view);
                    let list = pane.view.downgrade();
                    let focus = gtk::EventControllerFocus::new();
                    focus.connect_enter(move |_| {
                        if let (Some(owner), Some(list)) = (owner.upgrade(), list.upgrade()) {
                            owner.last_playlist_focus.set(Some(&list));
                            owner.reflect_group_after_map();
                        }
                    });
                    pane.view.add_controller(focus);
                    let owner = Rc::downgrade(view);
                    pane.view.connect_map(move |_| {
                        if let Some(owner) = owner.upgrade() {
                            owner.reflect_group_after_map();
                            owner.offer_startup_selection();
                        }
                    });
                    let owner = Rc::downgrade(view);
                    pane.view.connect_unmap(move |_| {
                        if let Some(owner) = owner.upgrade() {
                            owner.reflect_group_after_map();
                        }
                    });
                    let panel = node.id;
                    let owner = Rc::downgrade(view);
                    pane.grouping.connect_toggled(move |group| {
                        if let Some(owner) = owner.upgrade() {
                            owner.group_toggled(panel, group.is_active());
                        }
                    });
                    let owner = Rc::downgrade(view);
                    crate::column_editor::install(
                        &pane,
                        view.notice.upgrade().as_ref(),
                        move |expected, change| {
                            let owner = owner.upgrade().ok_or("The playlist has closed.")?;
                            if owner.file_work.is_exiting() {
                                return Err("Finish the quit request first.");
                            }
                            let changed = owner
                                .editor
                                .borrow_mut()
                                .change_columns(panel, expected, change)?;
                            if changed {
                                owner.rebuild();
                                owner.persist_layout();
                            }
                            Ok(())
                        },
                    );
                    let owner = Rc::downgrade(view);
                    pane.install_column_resize(move |expected, index, width| {
                        let owner = owner.upgrade().ok_or("The playlist has closed.")?;
                        if owner.file_work.is_exiting() {
                            return Err("Finish the quit request first.");
                        }
                        let result = owner.editor.borrow_mut().change_columns(
                            panel,
                            expected,
                            crate::layout::ColumnChange::Resize(index, width),
                        );
                        match result {
                            Ok(changed) => {
                                if changed {
                                    owner.persist_layout();
                                }
                                Ok(())
                            }
                            Err(error) => {
                                owner.notice(error);
                                Err(error)
                            }
                        }
                    });
                    crate::header_sort::install(
                        &pane,
                        &settings.columns,
                        &view.model,
                        view.player.clone(),
                        view.notice.upgrade().as_ref(),
                    );
                    if let Some(clipboard) = &view.clipboard {
                        let weak = Rc::downgrade(view);
                        let list = pane.view.downgrade();
                        let clipboard = clipboard.clone();
                        playlist_clipboard::install_shortcuts(&pane.view, move |action| {
                            let scope = weak.upgrade().and_then(|view| {
                                list.upgrade()
                                    .and_then(|list| view.clipboard_scope(Some(&list)))
                            });
                            clipboard.activate(action, scope);
                        });
                    }
                    view.search_targets.borrow_mut().push(SearchTarget {
                        panel,
                        bar: pane.search_bar.downgrade(),
                        entry: pane.search.downgrade(),
                        list: pane.view.downgrade(),
                        group: pane.grouping.clone(),
                        find_mode: Rc::new(pane.find_mode()),
                        flush_viewport: Box::new(flush_viewport),
                    });
                    pane.widget.upcast()
                }
                Err(error) => gtk::Label::new(Some(error)).upcast(),
            }
        }
        Kind::History => view.history.panel().upcast(),
        Kind::Controls => {
            let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            bar.set_valign(gtk::Align::Center);
            bar.add_css_class("ddb-transport");
            chrome::playback_buttons(&view.player, &bar);
            bar.upcast()
        }
        Kind::FileBrowser => match &view.files {
            Some(service) => {
                crate::file_browser::panel(service.clone(), view.player.clone()).upcast()
            }
            None => gtk::Label::new(Some("Folder browsing is unavailable in this build.")).upcast(),
        },
        Kind::PlaybackQueue => crate::queue_manager::panel(view.player.clone()).upcast(),
        Kind::Equalizer => match &view.files {
            Some(service) => crate::equalizer::panel(view.player.clone(), service.clone()).upcast(),
            None => gtk::Label::new(Some("Equalizer settings service is unavailable.")).upcast(),
        },
        Kind::Cover => match (&view.files, view.window.upgrade()) {
            (Some(service), Some(window)) => {
                crate::artwork::album_panel(&window, view.player.clone(), service.clone()).upcast()
            }
            _ => gtk::Label::new(Some("Album artwork service is unavailable.")).upcast(),
        },
        Kind::LibraryTree | Kind::CoverGrid => match (&view.files, view.window.upgrade()) {
            (Some(files), Some(window)) => {
                crate::library::panel(&window, files.clone(), matches!(node.kind, Kind::CoverGrid))
                    .upcast()
            }
            _ => gtk::Label::new(Some("No media library service")).upcast(),
        },
        Kind::PlaylistBrowser => crate::batch_two_ui::playlist_browser(
            view.player.clone(),
            view.files.clone(),
            view.notice.upgrade().as_ref(),
        )
        .upcast(),
        Kind::Lyrics => match (&view.files, view.window.upgrade()) {
            (Some(files), Some(window)) => {
                crate::lyrics::panel(&window, files.clone(), view.player.clone()).upcast()
            }
            _ => gtk::Label::new(Some("Lyrics service is unavailable.")).upcast(),
        },
        Kind::TrackProperties => {
            let label = gtk::Label::builder()
                .xalign(0.0)
                .yalign(0.0)
                .selectable(true)
                .wrap(true)
                .build();
            let weak = label.downgrade();
            let player = view.player.clone();
            let mut version = None;
            glib::timeout_add_local(std::time::Duration::from_millis(250), move || {
                let Some(label) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                let state = player.snapshot();
                if version == Some(state.version) {
                    return glib::ControlFlow::Continue;
                }
                version = Some(state.version);
                let text = state
                    .playing
                    .as_ref()
                    .map(|track| {
                        track
                            .tags
                            .iter()
                            .map(|(key, value)| format!("{key}: {}", value.join("\n")))
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_else(|| "Start playing a track to view its metadata.".into());
                label.set_label(&text);
                glib::ControlFlow::Continue
            });
            gtk::ScrolledWindow::builder()
                .hexpand(true)
                .vexpand(true)
                .child(&label)
                .build()
                .upcast()
        }
        Kind::WaveformSeekbar => match &view.files {
            Some(service) => {
                crate::waveform_seek::panel(service.clone(), view.player.clone()).upcast()
            }
            None => crate::release_ui::selected_label("The waveform file service is unavailable.")
                .upcast(),
        },
        Kind::Spectrum
        | Kind::Spectrogram
        | Kind::Oscilloscope
        | Kind::Vectorscope
        | Kind::Waveform
        | Kind::LevelMeters => match (&view.live_visual, PanelKind::of(&node.kind)) {
            (Some(hub), Some(kind)) => hub.add(kind),
            _ => gtk::Label::new(Some("Live PCM analysis is unavailable.")).upcast(),
        },
        Kind::Log => {
            crate::classic_chrome::log_panel(view.player.clone(), view.notice.upgrade().as_ref())
                .upcast()
        }
    }
}

fn button(row: &gtk::Box, title: &str, f: impl Fn() + 'static) {
    let button = gtk::Button::with_label(title);
    button.connect_clicked(move |_| f());
    row.append(&button);
}

fn layout_setup(view: &Rc<View>, reset: bool) {
    let (Some(parent), Some(_guard)) = (view.window.upgrade(), view.file_work.start()) else {
        return;
    };
    let current = view.editor.borrow().layout().clone();
    let weak = Rc::downgrade(view);
    glib::spawn_future_local(async move {
        let _guard = _guard;
        let choices = [
            (
                "Classic",
                "Five traditional playlist columns and a clean workspace.",
                Preset::Classic,
            ),
            (
                "Compact",
                "Title and duration, with less horizontal clutter.",
                Preset::Compact,
            ),
            (
                "Media Library",
                "A library tree with playlist and album-grid tabs.",
                Preset::Library,
            ),
            (
                "Audiophile",
                "A playlist above six switchable live visualization panels.",
                Preset::Audiophile,
            ),
            (
                "Minimal",
                "A single title column. The main transport stays available.",
                Preset::Minimal,
            ),
        ];
        let dialog = crate::modal::Modal::new(
            &parent,
            if reset {
                "Reset to Classic?"
            } else {
                "Layout Quick Setup"
            },
            560,
            210,
        );
        dialog.add_button("Cancel", gtk::ResponseType::Cancel);
        dialog.add_button(
            if reset {
                "Reset to Classic"
            } else {
                "Apply Layout"
            },
            gtk::ResponseType::Apply,
        );
        let area = dialog.content_area();
        area.set_margin_top(12);
        area.set_margin_start(12);
        area.set_margin_end(12);
        area.append(&crate::preferences::note(
            "This replaces the panel arrangement and column layout. Your tracks and playlists are not changed. Design Mode → Undo restores the previous layout.",
        ));
        let picker = gtk::DropDown::from_strings(&choices.map(|(name, _, _)| name));
        if !reset {
            area.append(&picker);
            let details = crate::preferences::note(choices[0].1);
            dialog.focus_widget(&picker);
            let update = details.clone();
            picker.connect_selected_notify(move |picker| {
                if let Some((_, description, _)) = choices.get(picker.selected() as usize) {
                    update.set_label(description);
                }
            });
            area.append(&details);
        }
        let answer = dialog.run_future().await;
        dialog.destroy();
        if answer != gtk::ResponseType::Apply {
            return;
        }
        let Some(view) = weak.upgrade() else {
            return;
        };
        if view.editor.borrow().layout() != &current {
            view.notice("The layout changed while the chooser was open. Open Quick Setup again to review it.");
            return;
        }
        let preset = if reset {
            Preset::Classic
        } else {
            choices
                .get(picker.selected() as usize)
                .map_or(Preset::Classic, |(_, _, p)| *p)
        };
        view.edit(|editor, _| editor.apply(Layout::preset(preset)));
    });
}

pub(crate) fn surface(
    window: &gtk::ApplicationWindow,
    model: &PlaylistModel,
    player: Arc<dyn Control>,
    files: Option<Arc<dyn crate::files::FileControl>>,
    notice: &gtk::Label,
    text_palette: PlaybackTextPalette,
    (visual_paint, file_work): (LivePaint, Rc<WindowFileWork>),
) -> (gtk::Box, impl Fn(&Snapshot)) {
    let surface = gtk::Box::new(gtk::Orientation::Vertical, 4);
    surface.set_vexpand(true);
    let editor_row = gtk::Box::new(gtk::Orientation::Vertical, 3);
    let options = gtk::Box::new(gtk::Orientation::Horizontal, 3);
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 3);
    editor_row.append(&options);
    editor_row.append(&actions);
    editor_row.set_visible(false);
    surface.append(&editor_row);
    let editor_row_ref = editor_row.downgrade();
    let design = gio::SimpleAction::new_stateful("design-mode", None, &false.to_variant());
    design.connect_activate(move |action, _| {
        let active = !action
            .state()
            .and_then(|state| state.get::<bool>())
            .unwrap_or(false);
        action.set_state(&active.to_variant());
        if let Some(row) = editor_row_ref.upgrade() {
            row.set_visible(active && !crate::adwaita_theme::is_modern());
        }
    });
    window.add_action(&design);
    let choices = gtk::DropDown::from_strings(&[]);
    let panels = [
        Kind::Playlist,
        Kind::PlaylistBrowser,
        Kind::Controls,
        Kind::TrackProperties,
        Kind::Equalizer,
        Kind::PlaybackQueue,
        Kind::FileBrowser,
        Kind::Lyrics,
        Kind::LibraryTree,
        Kind::CoverGrid,
        Kind::Cover,
        Kind::History,
        Kind::Log,
        Kind::WaveformSeekbar,
        Kind::Waveform,
        Kind::Spectrum,
        Kind::Oscilloscope,
        Kind::Spectrogram,
        Kind::Vectorscope,
        Kind::LevelMeters,
    ];
    let leaf = gtk::DropDown::from_strings(&panels.iter().map(Kind::label).collect::<Vec<_>>());
    options.append(&gtk::Label::new(Some("Panel")));
    options.append(&choices);
    options.append(&gtk::Label::new(Some("New panel")));
    options.append(&leaf);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.set_vexpand(true);
    surface.append(&content);
    let history = History::new(player.clone());
    crate::history::install(window, history.clone());
    let trash = files
        .as_ref()
        .filter(|service| service.can_move_files_to_trash())
        .map(|service| crate::trash::Actions::new(window, notice, player.clone(), service.clone()));
    let player_for_bookmarks = player.clone();
    let startup_selection = player
        .startup_focus()
        .map(StartupSelection::new)
        .map(Rc::new);
    let cancel_startup = startup_selection.clone();
    let gain_batch = files.as_ref().map(|service| {
        crate::track_gain_batch::Actions::new(window, notice, player.clone(), service.clone())
    });
    let follow = playback_follow::Settings::install(window, notice, files.clone());
    let playback_follow = playback_follow::Runtime::new(follow, player.clone());
    let view = Rc::new(View {
        editor: Rc::new(RefCell::new(
            Editor::new(Layout::preset(Preset::Classic)).expect("built-in layout"),
        )),
        player,
        history,
        trash,
        gain_batch,
        abx: files
            .as_ref()
            .and_then(|service| service.abx())
            .map(|service| crate::abx::Actions::new(window, notice, service)),
        clipboard: files
            .as_ref()
            .map(|service| playlist_clipboard::Actions::new(window, notice, service.clone())),
        bookmarks: files.as_ref().map(|service| {
            bookmarks::Actions::new(window, notice, service.clone(), player_for_bookmarks)
        }),
        live_visual: files
            .as_ref()
            .and_then(|service| service.live_visual())
            .map(|service| Hub::new(service, visual_paint)),
        files,
        text_palette,
        window: window.downgrade(),
        model: model.clone(),
        content: content.downgrade(),
        choices: choices.downgrade(),
        panel_ids: RefCell::new(Vec::new()),
        notice: notice.downgrade(),
        search_targets: RefCell::new(Vec::new()),
        last_playlist_focus: glib::WeakRef::new(),
        group_sync_pending: Cell::new(false),
        layout_revision: Cell::new(0),
        written_layout_revision: Cell::new(0),
        pending_layout: RefCell::new(None),
        saving_layout: Cell::new(false),
        layout_write_error: RefCell::new(None),
        layout_idle: RefCell::new(None),
        file_work,
        layout_ready: Cell::new(false),
        startup_selection: RefCell::new(startup_selection),
        jump_pending: Cell::new(false),
        jump_input: Cell::new(0),
        playback_follow,
    });
    let input = gtk::EventControllerLegacy::new();
    input.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak = Rc::downgrade(&view);
    input.connect_event(move |_, event| {
        use gtk::gdk::EventType;
        let view = weak.upgrade();
        if view
            .as_ref()
            .is_some_and(|view| view.file_work.is_exiting())
        {
            return glib::Propagation::Stop;
        }
        if matches!(
            event.event_type(),
            EventType::ButtonPress
                | EventType::KeyPress
                | EventType::TouchBegin
                | EventType::Scroll
        ) {
            if let Some(startup) = &cancel_startup {
                startup.cancel();
            }
            if let Some(view) = view {
                view.jump_input.set(view.jump_input.get().wrapping_add(1));
                view.playback_follow.user_input();
            }
        }
        glib::Propagation::Proceed
    });
    window.add_controller(input);
    let trash = gio::SimpleAction::new("move-files-to-trash", None);
    trash.set_enabled(view.trash.is_some());
    let weak = Rc::downgrade(&view);
    trash.connect_activate(move |_, _| {
        let Some(view) = weak.upgrade() else {
            return;
        };
        let Some(actions) = &view.trash else {
            return;
        };
        let target = (|| {
            let state = view.player.snapshot();
            let tab = state
                .tabs
                .iter()
                .find(|tab| Some(tab.id) == state.active)
                .ok_or("No active playlist.")?;
            let list = view
                .playlist_with_focus()
                .ok_or("Show the active playlist first.")?;
            PlaylistPane::trash_target(&list, tab)
        })();
        actions.open(target);
    });
    window.add_action(&trash);
    let sync_row = editor_row.downgrade();
    let sync_view = Rc::downgrade(&view);
    let sync_win = window.downgrade();
    chrome::action(window, "sync-modern-surface", move || {
        if let Some(row) = sync_row.upgrade() {
            let design_on = sync_win
                .upgrade()
                .and_then(|w| w.lookup_action("design-mode"))
                .and_then(|a| a.state())
                .and_then(|s| s.get::<bool>())
                .unwrap_or(false);
            row.set_visible(design_on && !crate::adwaita_theme::is_modern());
        }
        if let Some(view) = sync_view.upgrade() {
            view.rebuild();
        }
    });
    let weak = Rc::downgrade(&view);
    chrome::action(window, "jump-to-current-track", move || {
        if let Some(view) = weak.upgrade() {
            view.jump_to_current();
        }
    });
    session_exit::install(window, &view);
    for (name, legacy) in [("find-playlist", false), ("find-playlist-legacy", true)] {
        let weak = Rc::downgrade(&view);
        chrome::action(window, name, move || {
            if let Some(view) = weak.upgrade() {
                view.find_playlist(legacy);
            }
        });
    }
    if let Some(app) = window.application() {
        app.set_accels_for_action("win.find-playlist", &["<Control>f", "slash"]);
    }
    let mark_edit = Rc::downgrade(&view);
    let mark_scope = Rc::downgrade(&view);
    crate::playlist_edit::install(
        window,
        notice,
        view.player.clone(),
        view.files.clone(),
        move |operation| {
            let view = mark_edit.upgrade().ok_or("The playlist has closed.")?;
            let snapshot = view.player.snapshot();
            let tab = snapshot
                .tabs
                .iter()
                .find(|tab| Some(tab.id) == snapshot.active)
                .ok_or("No active playlist.")?;
            let list = view
                .playlist_with_focus()
                .ok_or("Show the active playlist first.")?;
            PlaylistPane::adjust_selection(&list, &tab.entries, operation)
        },
        move || {
            let view = mark_scope.upgrade().ok_or("The playlist has closed.")?;
            let snapshot = view.player.snapshot();
            let tab = snapshot
                .tabs
                .iter()
                .find(|tab| Some(tab.id) == snapshot.active)
                .ok_or("No active playlist.")?;
            let list = view
                .playlist_with_focus()
                .ok_or("Show the active playlist first.")?;
            let marked = PlaylistPane::marked_for_edit(&list, &tab.entries)?;
            Ok((tab.clone(), marked))
        },
    );
    if let Some(service) = &view.files {
        let weak = Rc::downgrade(&view);
        crate::track_properties::install(
            window,
            service.clone(),
            view.player.clone(),
            notice,
            move || {
                weak.upgrade()
                    .ok_or_else(|| "The playlist has closed.".to_owned())?
                    .property_selection()
            },
        );
        let weak = Rc::downgrade(&view);
        crate::spectrogram::install(
            window,
            service.clone(),
            view.player.clone(),
            notice,
            move || weak.upgrade().and_then(|view| view.selected_track()),
        );
        let weak = Rc::downgrade(&view);
        crate::converter::install(
            window,
            service.clone(),
            view.player.clone(),
            notice,
            move || {
                weak.upgrade()
                    .ok_or_else(|| "The playlist has closed.".to_owned())?
                    .conversion_selection()
            },
        );
    }
    if let Some(service) = &view.files {
        let owner = Rc::downgrade(&view);
        let service = service.clone();
        chrome::action(window, "playlist-named-grouping", move || {
            let Some(view) = owner.upgrade() else {
                return;
            };
            let (Some(list), Some(window)) = (view.playlist_with_focus(), view.window.upgrade())
            else {
                return;
            };
            let panel = view
                .search_targets
                .borrow()
                .iter()
                .find(|item| item.list.upgrade().as_ref() == Some(&list))
                .map(|item| item.panel);
            let Some(panel) = panel else {
                return;
            };
            let view = Rc::downgrade(&view);
            crate::presentation::activate_group(
                window.upcast(),
                service.clone(),
                move |expression| {
                    if let Some(view) = view.upgrade() {
                        let result = view.editor.borrow_mut().set_grouping(panel, expression);
                        match result {
                            Ok(()) => {
                                view.rebuild();
                                view.persist_layout();
                            }
                            Err(error) => view.notice(error),
                        }
                    }
                },
            );
        });
    }
    if let Some(service) = &view.files {
        for (name, direction) in [
            ("sort-playlist-mtime", ddb_core::SortDirection::Ascending),
            (
                "sort-playlist-mtime-newest",
                ddb_core::SortDirection::Descending,
            ),
        ] {
            let (service, player, notice) =
                (service.clone(), view.player.clone(), view.notice.clone());
            chrome::action(window, name, move || {
                let state = player.snapshot();
                let Some(tab) = state.tabs.iter().find(|tab| Some(tab.id) == state.active) else {
                    return;
                };
                let request = crate::files::BatchThreeRequest::SortPlaylistFileMtime {
                    tab: tab.id,
                    revision: tab.revision,
                    direction,
                };
                let (service, notice) = (service.clone(), notice.clone());
                glib::spawn_future_local(async move {
                    let reply = crate::batch_three_ui::ask(service, request).await;
                    if let Some(notice) = notice.upgrade() {
                        match reply {
                            Ok(crate::files::BatchThreeReply::Done) => notice.set_text(""),
                            Err(message) => notice.set_text(&message),
                            _ => notice.set_text("The file modification sort was not confirmed."),
                        }
                    }
                });
            });
        }
    }
    let selected_tracks = {
        let weak = Rc::downgrade(&view);
        move || {
            let view = weak.upgrade().ok_or("The playlist has closed.")?;
            let state = view.player.snapshot();
            let tab = state
                .tabs
                .iter()
                .find(|tab| Some(tab.id) == state.active)
                .ok_or("No active playlist.")?;
            let list = view
                .playlist_with_focus()
                .ok_or("Show the active playlist first.")?;
            PlaylistPane::release_target(&list, tab)
        }
    };
    crate::batch_two_ui::install_track_actions(
        window,
        view.player.clone(),
        selected_tracks,
        view.files.clone(),
    );
    if let Some(service) = &view.files {
        let weak = Rc::downgrade(&view);
        let target = Rc::new(move || {
            let view = weak.upgrade().ok_or("The playlist has closed.")?;
            let state = view.player.snapshot();
            let tab = state
                .tabs
                .iter()
                .find(|tab| Some(tab.id) == state.active)
                .ok_or("No active playlist.")?;
            let list = view
                .playlist_with_focus()
                .ok_or("Show the active playlist first.")?;
            PlaylistPane::release_target(&list, tab)
        });
        for (name, _, mode) in crate::release_ui::RG_ACTIONS {
            let batch = view
                .gain_batch
                .as_ref()
                .expect("file service creates gain actions")
                .clone();
            let target = target.clone();
            chrome::action(window, name, move || batch.open_release(target(), mode));
        }
        for (name, rename) in [("fill-tags", false), ("rename-move", true)] {
            let target = target.clone();
            let service = service.clone();
            let owner = window.downgrade();
            chrome::action(window, name, move || {
                let Some(owner) = owner.upgrade() else { return };
                let owner = owner.upcast::<gtk::Window>();
                match target() {
                    Ok(target) => {
                        crate::release_ui::metadata(owner, service.clone(), target, rename)
                    }
                    Err(error) => {
                        glib::spawn_future_local(async move {
                            crate::release_ui::report(&owner, "Select tracks", error).await;
                        });
                    }
                }
            });
        }
    }
    if let Some(batch) = &view.gain_batch {
        let weak = Rc::downgrade(&view);
        let batch = batch.clone();
        chrome::action(window, "track-gain-batch", move || {
            let target = weak
                .upgrade()
                .ok_or("The playlist has closed.".to_owned())
                .and_then(|view| {
                    let state = view.player.snapshot();
                    let tab = state
                        .tabs
                        .iter()
                        .find(|tab| Some(tab.id) == state.active)
                        .ok_or("No active playlist.")?;
                    let list = view
                        .playlist_with_focus()
                        .ok_or("Show the active playlist first.")?;
                    PlaylistPane::gain_batch_target(&list, tab)
                });
            batch.open(target);
        });
    }
    if let Some(batch) = view
        .gain_batch
        .as_ref()
        .filter(|actions| actions.has_legacy())
    {
        for (name, remove) in [
            ("legacy-scan-unscanned", false),
            ("legacy-remove-replaygain", true),
        ] {
            let weak = Rc::downgrade(&view);
            let batch = batch.clone();
            chrome::action(window, name, move || {
                let scope = weak
                    .upgrade()
                    .ok_or("The playlist has closed.".to_owned())
                    .and_then(|view| {
                        let state = view.player.snapshot();
                        let tab = state
                            .tabs
                            .iter()
                            .find(|tab| Some(tab.id) == state.active)
                            .ok_or("No active playlist.")?;
                        if remove {
                            let list = view
                                .playlist_with_focus()
                                .ok_or("Show the active playlist first.")?;
                            PlaylistPane::legacy_gain_remove_target(&list, tab)
                        } else {
                            Ok(LegacyReplayGainScope::UnscannedPlaylist {
                                tab: tab.id,
                                revision: tab.revision,
                            })
                        }
                    });
                batch.open_legacy(scope);
            });
        }
    }
    if let Some(abx) = &view.abx {
        let weak = Rc::downgrade(&view);
        let abx = abx.clone();
        chrome::action(window, "blind-comparison", move || {
            let captured = weak
                .upgrade()
                .ok_or_else(|| "The playlist has closed.".to_owned())
                .and_then(|view| view.comparison_targets());
            abx.open(captured);
        });
    }
    if let Some(bookmarks) = &view.bookmarks {
        let weak = Rc::downgrade(&view);
        bookmarks.install(window, move || {
            weak.upgrade().and_then(|view| view.selected_entry())
        });
    }
    if let Some(clipboard) = &view.clipboard {
        let weak = Rc::downgrade(&view);
        clipboard.install(window, move || {
            weak.upgrade().and_then(|view| view.clipboard_scope(None))
        });
    }
    view.rebuild();
    view.restore_layout();

    let quick = Rc::downgrade(&view);
    chrome::action(window, "layout-quick-setup", move || {
        let Some(view) = quick.upgrade() else {
            return;
        };
        layout_setup(&view, false);
    });
    let reset = Rc::downgrade(&view);
    chrome::action(window, "layout-reset-classic", move || {
        let Some(view) = reset.upgrade() else {
            return;
        };
        layout_setup(&view, true);
    });
    let tools = window.downgrade();
    button(&actions, "Quick Setup…", move || {
        if let Some(window) = tools.upgrade() {
            let _ =
                gtk::prelude::WidgetExt::activate_action(&window, "win.layout-quick-setup", None);
        }
    });
    let choice_view = view.clone();
    let preset = gio::SimpleAction::new("layout-preset", Some(glib::VariantTy::STRING));
    preset.connect_activate(move |_, value| match value.and_then(|value| value.str()) {
        Some("classic") => {
            choice_view.edit(|editor, _| editor.apply(Layout::preset(Preset::Classic)))
        }
        Some("compact") => {
            choice_view.edit(|editor, _| editor.apply(Layout::preset(Preset::Compact)))
        }
        Some("library") => {
            choice_view.edit(|editor, _| editor.apply(Layout::preset(Preset::Library)))
        }
        Some("audiophile") => {
            choice_view.edit(|editor, _| editor.apply(Layout::preset(Preset::Audiophile)))
        }
        Some("minimal") => {
            choice_view.edit(|editor, _| editor.apply(Layout::preset(Preset::Minimal)))
        }
        _ => {}
    });
    window.add_action(&preset);
    let group_view = Rc::downgrade(&view);
    let group = gio::SimpleAction::new_stateful("group-playlist", None, &false.to_variant());
    group.connect_activate(move |_, _| {
        let Some(view) = group_view.upgrade() else {
            return;
        };
        if let Some(group) = view
            .group_button()
            .filter(gtk::prelude::WidgetExt::is_sensitive)
        {
            group.set_active(!group.is_active());
        }
        view.reflect_group_action();
    });
    window.add_action(&group);
    view.reflect_group_action();

    for (title, operation) in [
        ("Replace", 0),
        ("Split ↔", 1),
        ("Split ↕", 2),
        ("Add tab", 3),
    ] {
        let editing = view.clone();
        let leaf = leaf.downgrade();
        let panels = panels.clone();
        button(&actions, title, move || {
            let Some(index) = leaf.upgrade().map(|choice| choice.selected()) else {
                return;
            };
            let Some(panel) = panels.get(index as usize).cloned() else {
                return;
            };
            editing.edit(|editor, id| match operation {
                0 => editor.replace(id, panel),
                1 => editor.split(id, false, panel),
                2 => editor.split(id, true, panel),
                _ => editor.tabify(id, panel),
            });
        });
    }
    for (title, operation) in [
        ("Move earlier", 0),
        ("Move later", 1),
        ("Remove", 2),
        ("Undo", 3),
        ("Redo", 4),
    ] {
        let editing = view.clone();
        button(&actions, title, move || {
            editing.edit(|editor, id| match operation {
                0 => editor.move_sibling(id, false),
                1 => editor.move_sibling(id, true),
                2 => editor.remove(id),
                3 => {
                    editor.undo();
                    Ok(())
                }
                _ => {
                    editor.redo();
                    Ok(())
                }
            });
        });
    }

    let window_ref = window.downgrade();
    let load = view.clone();
    chrome::action(window, "open-layout", move || {
        let Some(window) = window_ref.upgrade() else {
            return;
        };
        let Some(job) = load.file_work.start() else {
            return;
        };
        let load = load.clone();
        glib::MainContext::default().spawn_local(async move {
            let _job = job;
            let dialog = gtk::FileDialog::builder()
                .title("Open layout")
                .modal(true)
                .build();
            let Ok(file) = dialog.open_future(Some(&window)).await else {
                return;
            };
            let Some(path) = file.path() else {
                load.notice("Select a local layout file");
                return;
            };
            let loaded = gio::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
                let file = std::fs::File::open(path)?;
                if !file.metadata()?.is_file() {
                    return Err(std::io::Error::other("not a layout file"));
                }
                let mut data = Vec::new();
                file.take(256 * 1024 + 1).read_to_end(&mut data)?;
                Ok(data)
            })
            .await;
            match loaded {
                Ok(Ok(data)) => match Layout::from_json(&data) {
                    Ok(layout) => load.edit(|editor, _| editor.apply(layout)),
                    Err(message) => load.notice(message),
                },
                Ok(Err(err)) => load.notice(&err.to_string()),
                Err(_) => load.notice("Cannot read layout"),
            }
        });
    });
    let weak = Rc::downgrade(&view);
    let window_ref = window.downgrade();
    chrome::action(window, "export-layout", move || {
        let Some(window) = window_ref.upgrade() else {
            return;
        };
        let data = view.editor.borrow().layout().to_json();
        let Ok(data) = data else {
            view.notice("Cannot encode layout");
            return;
        };
        let Some(job) = view.file_work.start() else {
            return;
        };
        let view = view.clone();
        glib::MainContext::default().spawn_local(async move {
            let _job = job;
            let dialog = gtk::FileDialog::builder()
                .title("Export layout")
                .initial_name("layout.json")
                .modal(true)
                .build();
            let Ok(file) = dialog.save_future(Some(&window)).await else {
                return;
            };
            match file
                .replace_contents_future(data, None, false, gio::FileCreateFlags::PRIVATE)
                .await
            {
                Ok(_) => view.notice("Layout saved"),
                Err((_, err)) => view.notice(&err.to_string()),
            }
        });
    });
    (surface, move |snapshot: &Snapshot| {
        if let Some(view) = weak.upgrade().filter(|view| view.layout_ready.get()) {
            view.playback_follow.reflect(snapshot, || {
                view.search_targets
                    .borrow()
                    .iter()
                    .filter_map(|target| target.list.upgrade())
                    .filter(WidgetExt::is_mapped)
                    .collect()
            });
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_plugin_api::PlaylistId;

    #[test]
    fn current_jump_receipt_requires_unchanged_playback_and_exact_tab_marks() {
        let focus = SessionFocus {
            tab: PlaylistId(2),
            entry: EntryId(9),
        };
        let same_track_other_row = EntryId(3);
        let mut snapshot = Snapshot {
            active: Some(focus.tab),
            tabs: Arc::from([TabSnapshot {
                id: focus.tab,
                revision: 4,
                title: "Second".into(),
                entries: Arc::from([]),
                selected: Arc::from([focus.entry]),
            }]),
            playhead: Playhead {
                epoch: 7,
                entry: Some(focus.entry),
                status: PlaybackStatus::Paused,
                ..Playhead::default()
            },
            ..Snapshot::default()
        };
        let observed = CurrentTrack::observe(snapshot.playhead).unwrap();
        assert!(observed.marked_tab(&snapshot, focus).is_some());
        snapshot.playhead.position_frames = 159;
        assert!(observed.marked_tab(&snapshot, focus).is_some());
        snapshot.playhead.epoch += 1;
        assert!(observed.marked_tab(&snapshot, focus).is_none());
        snapshot.playhead.epoch -= 1;
        snapshot.playhead.entry = Some(same_track_other_row);
        assert!(observed.marked_tab(&snapshot, focus).is_none());
        snapshot.playhead.entry = Some(focus.entry);
        snapshot.active = Some(PlaylistId(1));
        assert!(observed.marked_tab(&snapshot, focus).is_none());
        snapshot.active = Some(focus.tab);
        Arc::make_mut(&mut snapshot.tabs)[0].selected = Arc::from([same_track_other_row]);
        assert!(observed.marked_tab(&snapshot, focus).is_none());
        snapshot.playhead.status = PlaybackStatus::Stopped;
        assert!(CurrentTrack::observe(snapshot.playhead).is_none());
    }

    #[test]
    fn divider_waits_for_allocation_before_using_gtk_position_limit() {
        assert_eq!(split_limit(0, i32::MAX), None);
        assert_eq!(split_limit(1, i32::MAX), None);
        assert_eq!(split_limit(1_142, i32::MAX), Some(1_142));
        assert_eq!(split_limit(1_142, 1_138), Some(1_138));
        assert_eq!(split_limit(560, 555), Some(555));
    }
}
