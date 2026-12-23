use crate::files::{
    ask, FileControl, FileReply, FileRequest, LibraryCustomFolderScope, LibraryCustomPreset,
    LibraryCustomTree, LibraryFolderTrack, LibraryGroup, LibraryGroupKey, LibraryPresetKey,
    LibraryPresetNode, LibraryRuntimeMode, LibraryRuntimeStatus, LibraryScanProgress,
    LibrarySelection, LibraryStockCatalog, LibraryStockPreset, LibraryStockScope, LibraryStockTree,
    LibraryViewPreset,
};
use gtk::{gio, glib, prelude::*};
use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    rc::{Rc, Weak},
    sync::Arc,
};

mod custom;
mod expansion;
#[cfg(test)]
mod expansion_test;
mod runtime;
#[cfg(test)]
mod runtime_test;
mod stock;

const PAGE: usize = 512;

#[derive(Clone, Default)]
struct Folder {
    name: String,
    scope: PathBuf,
    root: PathBuf,
    children: BTreeMap<PathBuf, Folder>,
}

impl Folder {
    fn insert(&mut self, group: LibraryGroup) {
        let LibraryGroupKey::Folder { root, path } = group.key else {
            return;
        };
        let Ok(relative) = path.strip_prefix(&root) else {
            return;
        };
        let mut parent = self.children.entry(root.clone()).or_insert_with(|| Folder {
            name: root
                .file_name()
                .unwrap_or(root.as_os_str())
                .to_string_lossy()
                .into_owned(),
            scope: root.clone(),
            root: root.clone(),
            ..Folder::default()
        });
        let mut scope = root.clone();
        for piece in relative.components() {
            scope.push(piece.as_os_str());
            parent = parent
                .children
                .entry(scope.clone())
                .or_insert_with(|| Folder {
                    name: piece.as_os_str().to_string_lossy().into_owned(),
                    scope: scope.clone(),
                    root: root.clone(),
                    ..Folder::default()
                });
        }
    }
}

fn group_at(model: &gio::ListModel, position: u32) -> Option<LibraryGroupKey> {
    let item = model.item(position)?;
    if let Some(row) = item.downcast_ref::<gtk::TreeListRow>() {
        let item = row.item().and_downcast::<glib::BoxedAnyObject>()?;
        let key = item.borrow::<FolderRow>().selection();
        return key;
    }
    item.downcast_ref::<glib::BoxedAnyObject>()
        .map(|item| item.borrow::<LibraryGroup>().key.clone())
}

fn group_label(group: &LibraryGroup) -> String {
    match &group.key {
        LibraryGroupKey::Album { artist, title } => match (artist.as_deref(), title.as_deref()) {
            (Some(artist), Some(title)) => format!("{artist} – {title} ({})", group.track_count),
            (None, Some(title)) => format!("{title} ({})", group.track_count),
            (Some(artist), None) => format!("{artist} – Unknown Album ({})", group.track_count),
            (None, None) => format!("Unknown Artist – Unknown Album ({})", group.track_count),
        },
        LibraryGroupKey::Folder { path, .. } | LibraryGroupKey::FolderTrack { path, .. } => {
            format!("{} ({})", path.display(), group.track_count)
        }
        LibraryGroupKey::CustomFolder { .. } | LibraryGroupKey::Stock { .. } => {
            "Library preset".into()
        }
        LibraryGroupKey::Preset { node, .. } => match node {
            LibraryPresetKey::Category(Some(value)) => value.clone(),
            LibraryPresetKey::Album {
                title: Some(value), ..
            }
            | LibraryPresetKey::Track {
                title: Some(value), ..
            } => value.clone(),
            _ => "Unknown".into(),
        },
    }
}

enum FolderRow {
    Folder(Rc<FolderNode>),
    Track(Rc<FolderScope>, LibraryFolderTrack),
    More(Weak<FolderNode>, &'static str),
    Message(&'static str),
}

struct FolderScope {
    root: PathBuf,
    path: PathBuf,
}

impl FolderRow {
    fn selection(&self) -> Option<LibraryGroupKey> {
        match self {
            Self::Folder(folder) => Some(LibraryGroupKey::Folder {
                root: folder.data.root.clone(),
                path: folder.data.scope.clone(),
            }),
            Self::Track(scope, track) => Some(LibraryGroupKey::FolderTrack {
                root: scope.root.clone(),
                path: scope.path.clone(),
                track: track.key.clone(),
            }),
            Self::More(..) | Self::Message(_) => None,
        }
    }
}

struct FolderNode {
    data: Folder,
    branch: OnceCell<FolderBranch>,
}

impl FolderNode {
    fn expansion_key(&self) -> expansion::Key {
        expansion::Key::Folder {
            root: self.data.root.clone(),
            path: self.data.scope.clone(),
        }
    }

    fn branch(&self) -> &FolderBranch {
        self.branch.get_or_init(|| {
            let store = folder_store(&self.data);
            let folder_count = store.n_items();
            store.append(&glib::BoxedAnyObject::new(FolderRow::Message(
                "Expand to load tracks",
            )));
            FolderBranch {
                store,
                folder_count,
                page: Cell::new(FolderPage::First),
            }
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FolderPage {
    First,
    Loading(u32),
    More(u32),
    Retry(u32),
    Done(u32),
}

impl FolderPage {
    fn offset(self) -> u32 {
        match self {
            Self::First => 0,
            Self::Loading(offset)
            | Self::More(offset)
            | Self::Retry(offset)
            | Self::Done(offset) => offset,
        }
    }

    fn begin(self) -> Option<Self> {
        match self {
            Self::First | Self::More(_) | Self::Retry(_) => Some(Self::Loading(self.offset())),
            _ => None,
        }
    }

    fn complete(self, folders: u32, count: usize) -> Option<Self> {
        let Self::Loading(offset) = self else {
            return None;
        };
        if count > PAGE {
            return None;
        }
        let loaded = offset.checked_add(count as u32)?;
        // Leave room for the optional Load more / Retry row in the GTK store.
        folders.checked_add(loaded)?.checked_add(1)?;
        Some(if count == PAGE {
            Self::More(loaded)
        } else {
            Self::Done(loaded)
        })
    }
}

struct FolderBranch {
    store: gio::ListStore,
    folder_count: u32,
    page: Cell<FolderPage>,
}

impl FolderBranch {
    fn tail(&self, row: Option<FolderRow>) {
        let index = self.folder_count + self.page.get().offset();
        if self.store.n_items() > index {
            self.store.remove(index);
        }
        if let Some(row) = row {
            self.store.append(&glib::BoxedAnyObject::new(row));
        }
    }

    fn accept(&self, folder: &Rc<FolderNode>, tracks: Vec<LibraryFolderTrack>) -> bool {
        let page = self.page.get();
        let Some(next) = page.complete(self.folder_count, tracks.len()) else {
            return false;
        };
        self.tail(None);
        let scope = Rc::new(FolderScope {
            root: folder.data.root.clone(),
            path: folder.data.scope.clone(),
        });
        let rows: Vec<_> = tracks
            .into_iter()
            .map(|track| glib::BoxedAnyObject::new(FolderRow::Track(scope.clone(), track)))
            .collect();
        self.store
            .splice(self.folder_count + page.offset(), 0, &rows);
        self.page.set(next);
        if matches!(next, FolderPage::More(_)) {
            self.tail(Some(FolderRow::More(Rc::downgrade(folder), "Load more…")));
        }
        true
    }

    fn retry(&self, folder: &Rc<FolderNode>) {
        self.page.set(FolderPage::Retry(self.page.get().offset()));
        self.tail(Some(FolderRow::More(
            Rc::downgrade(folder),
            "Retry loading…",
        )));
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum FolderBinding {
    Native,
    Stock(LibraryStockScope),
    Custom(LibraryCustomFolderScope),
}

#[derive(Clone)]
struct FolderQuery {
    panel: Weak<Panel>,
    expansion: Rc<expansion::Memory>,
    scope: FolderBinding,
    generation: u64,
    revision: u64,
    filter: String,
}

impl FolderQuery {
    fn current(&self) -> Option<Rc<Panel>> {
        self.panel.upgrade().filter(|panel| {
            !panel.albums
                && panel.uses_folders()
                && panel.folder_binding() == self.scope
                && panel.view_current(self.generation, self.revision)
                && panel.rendered_revision.get() == Some(self.revision)
                && panel
                    .search
                    .upgrade()
                    .is_some_and(|search| search.text() == self.filter)
        })
    }

    fn request(&self, folder: Rc<FolderNode>) {
        let Some(panel) = self.current() else {
            return;
        };
        let branch = folder.branch();
        let Some(loading) = branch.page.get().begin() else {
            return;
        };
        branch.page.set(loading);
        branch.tail(Some(FolderRow::Message("Loading…")));
        let root = folder.data.root.clone();
        let path = folder.data.scope.clone();
        let filter = self.filter.clone();
        let revision = self.revision;
        let offset = loading.offset() as usize;
        let request = match self.scope {
            FolderBinding::Stock(scope) => FileRequest::LibraryStockFolderTracks {
                scope,
                root,
                path,
                filter,
                revision,
                offset,
            },
            FolderBinding::Custom(scope) => FileRequest::LibraryCustomFolderTracks {
                scope,
                root,
                path,
                filter,
                revision,
                offset,
            },
            FolderBinding::Native => FileRequest::LibraryFolderTracks {
                root,
                path,
                filter,
                revision,
                offset,
            },
        };
        let service = panel.service.clone();
        let query = self.clone();
        glib::MainContext::default().spawn_local(async move {
            if query.current().is_none() {
                return;
            }
            let reply = ask(service, request).await;
            let Some(panel) = query.current() else {
                return;
            };
            let branch = folder.branch();
            let error = match reply {
                Ok(FileReply::LibraryFolderTracks { revision, .. })
                    if revision != query.revision =>
                {
                    branch.retry(&folder);
                    panel.poll_runtime();
                    return;
                }
                Ok(FileReply::LibraryFolderTracks { tracks, .. }) => {
                    if branch.accept(&folder, tracks) {
                        panel.notice("");
                        return;
                    }
                    "The library did not return a valid track page.".into()
                }
                Ok(_) => "The library did not return a track page.".into(),
                Err(error) => error,
            };
            branch.retry(&folder);
            panel.notice(&error);
        });
    }

    fn uses_durable(&self) -> bool {
        self.filter.trim().is_empty() && !matches!(self.scope, FolderBinding::Custom(_))
    }

    fn restore_children(
        &self,
        panel: &Panel,
        model: &gtk::TreeListModel,
        parent: Option<&gtk::TreeListRow>,
        count: u32,
        budget: &mut usize,
    ) {
        for index in 0..count {
            if *budget == 0 {
                break;
            }
            *budget -= 1;
            let row = match parent {
                Some(parent) => parent.child_row(index),
                None => model.child_row(index),
            };
            let Some(row) = row else {
                continue;
            };
            let Some(boxed) = row.item().and_downcast::<glib::BoxedAnyObject>() else {
                continue;
            };
            let folder = match &*boxed.borrow::<FolderRow>() {
                FolderRow::Folder(folder) => folder.clone(),
                _ => continue,
            };
            if !self.expansion.retains(&folder.expansion_key())
                && !(self.uses_durable() && panel.saved_expansion.contains(&folder.data.scope))
            {
                continue;
            }
            panel.restore_branch(&row);
            let branch = folder.branch();
            if branch.page.get() == FolderPage::First {
                self.request(folder.clone());
            }
            self.restore_children(panel, model, Some(&row), branch.folder_count, budget);
        }
    }

    fn load_more(&self, row: glib::BoxedAnyObject) {
        let folder = match &*row.borrow::<FolderRow>() {
            FolderRow::More(folder, _) => folder.upgrade(),
            _ => None,
        };
        if let Some(folder) = folder {
            self.request(folder);
        }
    }
}

fn folder_store(folder: &Folder) -> gio::ListStore {
    let store = gio::ListStore::new::<glib::BoxedAnyObject>();
    for child in folder.children.values() {
        let folder = FolderNode {
            data: child.clone(),
            branch: OnceCell::new(),
        };
        store.append(&glib::BoxedAnyObject::new(FolderRow::Folder(Rc::new(
            folder,
        ))));
    }
    store
}

fn folder_view(
    groups: Vec<LibraryGroup>,
    selection: &gtk::SingleSelection,
    query: FolderQuery,
) -> gtk::Widget {
    let mut root = Folder::default();
    for group in groups {
        root.insert(group);
    }
    let model = gtk::TreeListModel::new(folder_store(&root), false, false, |item| {
        let item = item.downcast_ref::<glib::BoxedAnyObject>()?;
        if let FolderRow::Folder(folder) = &*item.borrow::<FolderRow>() {
            return Some(folder.branch().store.clone().upcast());
        }
        None
    });
    selection.set_model(Some(&model));
    let factory = gtk::SignalListItemFactory::new();
    let owner = query.clone();
    factory.connect_setup(move |_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let expander = gtk::TreeExpander::new();
        let stack = gtk::Stack::new();
        let label = gtk::Label::builder().xalign(0.0).build();
        let more = gtk::Button::with_label("Load more…");
        more.set_halign(gtk::Align::Start);
        stack.add_named(&label, Some("label"));
        stack.add_named(&more, Some("more"));
        expander.set_child(Some(&stack));
        item.set_child(Some(&expander));
        let weak = item.downgrade();
        let owner = owner.clone();
        more.connect_clicked(move |_| {
            if let Some(row) = weak.upgrade().and_then(|item| row_item(item.item())) {
                owner.load_more(row);
            }
        });
    });

    let handlers = Rc::new(RefCell::new(HashMap::new()));
    let bound = handlers.clone();
    let owner = query.clone();
    factory.connect_bind(move |_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let (Some(row), Some(expander)) = (
            item.item().and_downcast::<gtk::TreeListRow>(),
            item.child().and_downcast::<gtk::TreeExpander>(),
        ) else {
            return;
        };
        let (Some(boxed), Some(stack)) = (
            row.item().and_downcast::<glib::BoxedAnyObject>(),
            expander.child().and_downcast::<gtk::Stack>(),
        ) else {
            return;
        };
        expander.set_list_row(Some(&row));
        let value = boxed.borrow::<FolderRow>();
        item.set_selectable(matches!(
            &*value,
            FolderRow::Folder(_) | FolderRow::Track(..)
        ));
        item.set_activatable(!matches!(&*value, FolderRow::Message(_)));
        let label: &str = match &*value {
            FolderRow::Folder(folder) => {
                let query_for_binding = owner.clone();
                let owner = owner.clone();
                let target = folder.clone();
                let expanded = move |row: &gtk::TreeListRow| {
                    let Some(panel) = owner.current() else {
                        return;
                    };
                    let open = row.is_expanded();
                    owner.expansion.record(target.expansion_key(), open);
                    if owner.uses_durable() && !panel.restoring_branches.get() {
                        panel.saved_expansion.record(
                            panel.service.clone(),
                            target.data.scope.clone(),
                            open,
                        );
                    }
                    if open && target.branch().page.get() == FolderPage::First {
                        owner.request(target.clone());
                    }
                };
                if row.is_expanded() && folder.branch().page.get() == FolderPage::First {
                    query_for_binding.request(folder.clone());
                }
                let handler = row.connect_expanded_notify(expanded);
                bound
                    .borrow_mut()
                    .insert(item.as_ptr() as usize, (row.downgrade(), handler));
                &folder.data.name
            }
            FolderRow::Track(_, track) => &track.title,
            FolderRow::Message(text) => text,
            FolderRow::More(_, title) => {
                if let Some(button) = stack.child_by_name("more").and_downcast::<gtk::Button>() {
                    button.set_label(title);
                }
                stack.set_visible_child_name("more");
                return;
            }
        };
        if let Some(widget) = stack.child_by_name("label").and_downcast::<gtk::Label>() {
            widget.set_label(label);
        }
        stack.set_visible_child_name("label");
    });
    factory.connect_unbind(move |_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        if let Some((row, handler)) = handlers.borrow_mut().remove(&(item.as_ptr() as usize)) {
            if let Some(row) = row.upgrade() {
                row.disconnect(handler);
            }
        }
        if let Some(expander) = item.child().and_downcast::<gtk::TreeExpander>() {
            expander.set_list_row(None::<&gtk::TreeListRow>);
        }
    });
    let view = gtk::ListView::new(Some(selection.clone()), Some(factory));
    if !query.expansion.is_empty()
        || (query.uses_durable()
            && query
                .panel
                .upgrade()
                .is_some_and(|panel| !panel.saved_expansion.is_empty()))
    {
        let restore = query.clone();
        let model = model.downgrade();
        glib::idle_add_local_once(move || {
            if let (Some(panel), Some(model)) = (restore.current(), model.upgrade()) {
                let count = model.model().n_items();
                let mut budget = expansion::MAX_FOLDER_ROWS;
                restore.restore_children(&panel, &model, None, count, &mut budget);
            }
        });
    }
    view.connect_activate(move |_, position| {
        if let Some(row) = row_item(model.item(position)) {
            query.load_more(row);
        }
    });
    view.upcast()
}

#[derive(Clone)]
struct CoverScope {
    panel: Weak<Panel>,
    generation: u64,
    revision: u64,
}

impl CoverScope {
    fn current(&self) -> bool {
        self.panel
            .upgrade()
            .is_some_and(|panel| panel.view_current(self.generation, self.revision))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PlayingAlbum {
    artist: Option<String>,
    title: Option<String>,
    paused: bool,
}

impl PlayingAlbum {
    fn from_snapshot(state: &ddb_core::Snapshot) -> Option<Self> {
        let paused = match state.playhead.status {
            ddb_core::PlaybackStatus::Playing | ddb_core::PlaybackStatus::Buffering => false,
            ddb_core::PlaybackStatus::Paused => true,
            ddb_core::PlaybackStatus::Stopped => return None,
        };
        let track = state.playing.as_ref()?;
        let first = |names: &[&str]| {
            names
                .iter()
                .filter_map(|name| track.tags.get(*name))
                .flatten()
                .find_map(|value| {
                    let value = value.trim();
                    (!value.is_empty()).then(|| value.to_owned())
                })
        };
        let artist = first(&[
            "album artist",
            "albumartist",
            "band",
            "artist",
            "composer",
            "performer",
        ]);
        let title = first(&["album", "venue"]).or_else(|| {
            if artist.is_some() {
                return None;
            }
            let uri = track.key.uri.strip_prefix("file://").unwrap_or(&track.key.uri);
            let name = std::path::Path::new(uri)
                .parent()?
                .file_name()?
                .to_string_lossy();
            let trimmed = name.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        });
        Some(Self {
            artist,
            title,
            paused,
        })
    }

    fn matches(&self, key: &LibraryGroupKey) -> bool {
        matches!(
            key,
            LibraryGroupKey::Album { artist, title }
                if artist == &self.artist && title == &self.title
        )
    }
}

struct PlayingCard {
    row: glib::WeakRef<gtk::ListItem>,
    item: glib::WeakRef<glib::BoxedAnyObject>,
    panel: glib::WeakRef<gtk::Box>,
    badge: glib::WeakRef<gtk::Box>,
    icon: glib::WeakRef<gtk::Image>,
}

impl PlayingCard {
    fn sync(&self, playing: Option<&PlayingAlbum>) -> bool {
        let (Some(row), Some(item), Some(panel), Some(badge), Some(icon)) = (
            self.row.upgrade(),
            self.item.upgrade(),
            self.panel.upgrade(),
            self.badge.upgrade(),
            self.icon.upgrade(),
        ) else {
            return false;
        };
        if row.item().as_ref() != Some(item.upcast_ref()) {
            return false;
        }
        let group = item.borrow::<LibraryGroup>();
        let matched = playing.filter(|p| p.matches(&group.key));
        let active = matched.is_some();
        if panel.has_css_class("playing") != active {
            if active {
                panel.add_css_class("playing");
            } else {
                panel.remove_css_class("playing");
            }
        }
        badge.set_visible(active);
        if let Some(p) = matched {
            let name = if p.paused {
                "media-playback-pause-symbolic"
            } else {
                "audio-volume-high-symbolic"
            };
            if icon.icon_name().as_deref() != Some(name) {
                icon.set_icon_name(Some(name));
            }
        }
        true
    }
}

fn cover_grid(
    groups: Vec<LibraryGroup>,
    selection: &gtk::SingleSelection,
    service: Arc<dyn FileControl>,
    filter: String,
    scope: CoverScope,
    size: i32,
    open_single: Rc<dyn Fn(u32)>,
    play_album: Rc<dyn Fn(u32)>,
) -> gtk::Widget {
    let store = gio::ListStore::new::<glib::BoxedAnyObject>();
    for group in groups {
        store.append(&glib::BoxedAnyObject::new(group));
    }
    selection.set_model(Some(&store));
    let factory = gtk::SignalListItemFactory::new();
    let sel_for_factory = selection.clone();
    factory.connect_setup(move |_, item| {
        if let Some(row) = item.downcast_ref::<gtk::ListItem>() {
            let panel = gtk::Box::new(gtk::Orientation::Vertical, 6);
            panel.set_size_request(size + 12, -1);
            panel.set_halign(gtk::Align::Fill);
            panel.set_valign(gtk::Align::Fill);
            panel.add_css_class("ddb-cover");
            let art = gtk::Stack::builder()
                .hhomogeneous(true)
                .vhomogeneous(true)
                .transition_type(gtk::StackTransitionType::None)
                .halign(gtk::Align::Center)
                .valign(gtk::Align::Start)
                .hexpand(false)
                .vexpand(false)
                .build();
            art.set_size_request(size, size);
            art.set_overflow(gtk::Overflow::Hidden);
            art.add_css_class("ddb-cover-art");
            let placeholder = gtk::Box::new(gtk::Orientation::Vertical, 0);
            placeholder.add_css_class("ddb-cover-placeholder");
            placeholder.set_size_request(size, size);
            placeholder.set_halign(gtk::Align::Fill);
            placeholder.set_valign(gtk::Align::Fill);
            let icon = gtk::Image::from_icon_name("media-optical-symbolic");
            icon.set_pixel_size((size / 3).clamp(24, 72));
            icon.set_halign(gtk::Align::Center);
            icon.set_valign(gtk::Align::Center);
            icon.set_vexpand(true);
            icon.add_css_class("dim-label");
            placeholder.append(&icon);
            let picture = gtk::Picture::builder()
                .width_request(size)
                .height_request(size)
                .can_shrink(true)
                .content_fit(gtk::ContentFit::Cover)
                .build();
            art.add_named(&placeholder, Some("placeholder"));
            art.add_named(&picture, Some("art"));
            art.set_visible_child_name("placeholder");
            let overlay = gtk::Overlay::builder()
                .halign(gtk::Align::Center)
                .valign(gtk::Align::Start)
                .hexpand(false)
                .vexpand(false)
                .child(&art)
                .build();
            overlay.set_size_request(size, size);
            let btn_size = (size / 3).clamp(28, 44);
            let play_icon = gtk::Image::from_icon_name("media-playback-start-symbolic");
            play_icon.set_pixel_size((size / 6).clamp(14, 22));
            play_icon.set_halign(gtk::Align::Center);
            play_icon.set_valign(gtk::Align::Center);
            let play_btn = gtk::Button::builder()
                .child(&play_icon)
                .halign(gtk::Align::Center)
                .valign(gtk::Align::Center)
                .focus_on_click(false)
                .tooltip_text("Play album")
                .visible(false)
                .build();
            play_btn.set_size_request(btn_size, btn_size);
            play_btn.add_css_class("circular");
            play_btn.add_css_class("ddb-cover-play-btn");
            let play_album_btn = play_album.clone();
            let sel_play = sel_for_factory.clone();
            let weak_row_play = row.downgrade();
            play_btn.connect_clicked(move |_| {
                let Some(row) = weak_row_play.upgrade() else {
                    return;
                };
                let position = row.position();
                if position == gtk::INVALID_LIST_POSITION {
                    return;
                }
                sel_play.set_selected(position);
                play_album_btn(position);
            });
            // Add the hover play button before `badge` so `overlay.last_child()` stays `badge`.
            overlay.add_overlay(&play_btn);
            let badge = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            badge.add_css_class("ddb-cover-playing-badge");
            badge.set_halign(gtk::Align::End);
            badge.set_valign(gtk::Align::End);
            badge.set_margin_end(6);
            badge.set_margin_bottom(6);
            badge.set_visible(false);
            let badge_icon = gtk::Image::from_icon_name("audio-volume-high-symbolic");
            badge_icon.set_pixel_size(13);
            badge_icon.set_halign(gtk::Align::Center);
            badge_icon.set_valign(gtk::Align::Center);
            badge_icon.set_hexpand(true);
            badge_icon.set_vexpand(true);
            badge.append(&badge_icon);
            overlay.add_overlay(&badge);
            let label = gtk::Label::builder()
                .wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar)
                .max_width_chars((size / 7).max(8))
                .lines(2)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .xalign(0.0)
                .yalign(0.0)
                .halign(gtk::Align::Center)
                .valign(gtk::Align::Start)
                .build();
            label.set_size_request(size, -1);
            panel.append(&overlay);
            panel.append(&label);
            let motion = gtk::EventControllerMotion::new();
            let weak_play_enter = play_btn.downgrade();
            motion.connect_enter(move |_, _, _| {
                if let Some(btn) = weak_play_enter.upgrade() {
                    btn.set_visible(true);
                }
            });
            let weak_play_leave = play_btn.downgrade();
            motion.connect_leave(move |_| {
                if let Some(btn) = weak_play_leave.upgrade() {
                    btn.set_visible(false);
                }
            });
            panel.add_controller(motion);
            // Bubble phase so clicking `play_btn` claims the event before opening Tracks without playback.
            let click = gtk::GestureClick::builder().button(1).build();
            let open_single = open_single.clone();
            let sel_click = sel_for_factory.clone();
            let weak_row = row.downgrade();
            let weak_panel = panel.downgrade();
            click.connect_released(move |gesture, n_press, x, y| {
                if n_press != 1 {
                    return;
                }
                let (Some(row), Some(panel)) = (weak_row.upgrade(), weak_panel.upgrade()) else {
                    return;
                };
                if x < 0.0
                    || y < 0.0
                    || x > f64::from(panel.width())
                    || y > f64::from(panel.height())
                {
                    return;
                }
                let position = row.position();
                if position == gtk::INVALID_LIST_POSITION {
                    return;
                }
                gesture.set_state(gtk::EventSequenceState::Claimed);
                sel_click.set_selected(position);
                open_single(position);
            });
            panel.add_controller(click);
            row.set_child(Some(&panel));
        }
    });
    factory.connect_bind(move |_, item| {
        let Some(row) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let (Some(panel), Some(item)) = (
            row.child().and_downcast::<gtk::Box>(),
            row.item().and_downcast::<glib::BoxedAnyObject>(),
        ) else {
            return;
        };
        let group = item.borrow::<LibraryGroup>();
        if let Some(label) = panel.last_child().and_downcast::<gtk::Label>() {
            let text = group_label(&group);
            label.set_label(&text);
            label.set_tooltip_text(Some(&text));
        }
        drop(group);
        let Some(overlay) = panel.first_child().and_downcast::<gtk::Overlay>() else {
            return;
        };
        let Some(art) = overlay.child().and_downcast::<gtk::Stack>() else {
            return;
        };
        if let Some(play_btn) = art.next_sibling().and_downcast::<gtk::Button>() {
            play_btn.set_visible(false);
        }
        let Some(picture) = art.child_by_name("art").and_downcast::<gtk::Picture>() else {
            return;
        };
        if let Some(owner) = scope.panel.upgrade() {
            if let Some(badge) = overlay.last_child().and_downcast::<gtk::Box>() {
                if let Some(icon) = badge.first_child().and_downcast::<gtk::Image>() {
                    let card = PlayingCard {
                        row: row.downgrade(),
                        item: item.downgrade(),
                        panel: panel.downgrade(),
                        badge: badge.downgrade(),
                        icon: icon.downgrade(),
                    };
                    let playing = owner.playing_album.borrow();
                    if card.sync(playing.as_ref()) {
                        let mut cards = owner.playing_cards.borrow_mut();
                        cards.retain(|c| c.row.upgrade().is_some_and(|r| &r != row));
                        cards.push(card);
                    }
                }
            }
        }
        let group = item.borrow::<LibraryGroup>();
        let path = group.artwork.clone();
        let key = group.key.clone();
        drop(group);
        let pixels = size.saturating_mul(picture.scale_factor().max(1)).min(640);
        let cache_key = match &key {
            LibraryGroupKey::Album { artist, title } => {
                Some((scope.revision, artist.clone(), title.clone(), pixels))
            }
            _ => None,
        };
        if let (Some(owner), Some(ck)) = (scope.panel.upgrade(), cache_key.as_ref()) {
            if let Some(texture) = owner.texture_cache.borrow().get(ck).cloned() {
                picture.set_paintable(Some(&texture));
                art.set_visible_child_name("art");
                return;
            }
        }
        picture.set_paintable(None::<&gtk::gdk::Paintable>);
        art.set_visible_child_name("placeholder");
        let target = LibrarySelection {
            revision: scope.revision,
            filter: filter.clone(),
            key,
        };
        let weak_item = item.downgrade();
        let weak_row = row.downgrade();
        let service = service.clone();
        let scope = scope.clone();
        glib::MainContext::default().spawn_local(async move {
            use crate::files::LibraryArtwork;
            if !scope.current() {
                return;
            }
            let artwork = match path {
                Some(path) => LibraryArtwork::LocalFile(path),
                None => match ask(service, FileRequest::LibraryArtwork(target)).await {
                    Ok(FileReply::LibraryArtwork(Some(artwork))) => artwork,
                    _ => return,
                },
            };
            if !scope.current() {
                return;
            }
            let loaded = gio::spawn_blocking(move || {
                let pixbuf = match artwork {
                    LibraryArtwork::LocalFile(path) => {
                        gtk::gdk_pixbuf::Pixbuf::from_file_at_scale(path, pixels, pixels, true)
                    }
                    LibraryArtwork::Embedded(image) => {
                        let stream =
                            gio::MemoryInputStream::from_bytes(&glib::Bytes::from_owned(image));
                        gtk::gdk_pixbuf::Pixbuf::from_stream_at_scale(
                            &stream,
                            pixels,
                            pixels,
                            true,
                            None::<&gio::Cancellable>,
                        )
                    }
                }?;
                Ok::<_, glib::Error>(gtk::gdk::Texture::for_pixbuf(&pixbuf))
            })
            .await;
            let (Some(row), Some(item)) = (weak_row.upgrade(), weak_item.upgrade()) else {
                return;
            };
            if scope.current() && row.item().as_ref() == Some(item.upcast_ref()) {
                if let Ok(Ok(texture)) = loaded {
                    if let (Some(owner), Some(ck)) = (scope.panel.upgrade(), cache_key) {
                        let mut cache = owner.texture_cache.borrow_mut();
                        cache.retain(|(rev, ..), _| *rev == scope.revision);
                        if cache.len() >= 256 {
                            cache.clear();
                        }
                        cache.insert(ck, texture.clone());
                    }
                    picture.set_paintable(Some(&texture));
                    art.set_visible_child_name("art");
                }
            }
        });
    });
    let grid = gtk::GridView::builder()
        .model(selection)
        .factory(&factory)
        .min_columns(1)
        .max_columns(8)
        .build();
    grid.add_css_class("ddb-library-grid");
    grid.upcast()
}

const PRESETS: [(&str, LibraryViewPreset); 4] = [
    ("Folders", LibraryViewPreset::Folders),
    ("Artists", LibraryViewPreset::Artists),
    ("Genres", LibraryViewPreset::Genres),
    ("Albums", LibraryViewPreset::Albums),
];

enum PresetRow {
    Node(LibraryPresetNode, Option<Rc<PresetBranch>>),
    More(Weak<PresetBranch>, &'static str),
    Message(&'static str),
}

struct PresetBranch {
    parent: Option<LibraryPresetKey>,
    row: glib::WeakRef<gtk::TreeListRow>,
    store: gio::ListStore,
    loaded: Cell<u32>,
    started: Cell<bool>,
    busy: Cell<bool>,
    finished: Cell<bool>,
}

impl PresetBranch {
    fn new(parent: Option<LibraryPresetKey>) -> Rc<Self> {
        let branch = Rc::new(Self {
            parent,
            row: glib::WeakRef::new(),
            store: gio::ListStore::new::<glib::BoxedAnyObject>(),
            loaded: Cell::new(0),
            started: Cell::new(false),
            busy: Cell::new(false),
            finished: Cell::new(false),
        });
        if branch.parent.is_some() {
            branch.tail(Some(PresetRow::Message("Expand to load this branch")));
        }
        branch
    }

    fn tail(&self, row: Option<PresetRow>) {
        if self.store.n_items() > self.loaded.get() {
            self.store.remove(self.loaded.get());
        }
        if let Some(row) = row {
            self.store.append(&glib::BoxedAnyObject::new(row));
        }
    }

    fn add_page(self: &Rc<Self>, nodes: Vec<LibraryPresetNode>, page_size: usize) {
        self.tail(None);
        let count = nodes.len();
        let rows: Vec<_> = nodes
            .into_iter()
            .map(|node| {
                let branch = node.expandable.then(|| Self::new(Some(node.key.clone())));
                glib::BoxedAnyObject::new(PresetRow::Node(node, branch))
            })
            .collect();
        let offset = self.loaded.get();
        if count > 0 {
            self.store.splice(offset, 0, &rows);
            self.loaded.set(offset.saturating_add(count as u32));
        }
        self.finished.set(count < page_size);
        if count == page_size {
            self.tail(Some(PresetRow::More(Rc::downgrade(self), "Load more…")));
        } else if self.loaded.get() == 0 {
            self.tail(Some(PresetRow::Message("No matching music")));
        }
    }

    fn fail(self: &Rc<Self>) {
        self.tail(Some(PresetRow::More(Rc::downgrade(self), "Retry loading…")));
    }
}

fn child_of(
    view: LibraryViewPreset,
    parent: Option<&LibraryPresetKey>,
    node: &LibraryPresetNode,
) -> bool {
    use LibraryPresetKey::{Album, Category, Track};
    let categorized = matches!(view, LibraryViewPreset::Artists | LibraryViewPreset::Genres);
    let albums = view == LibraryViewPreset::Albums;
    match (parent, &node.key) {
        (None, Category(_)) => categorized && node.expandable,
        (None, Album { category: None, .. }) => albums && node.expandable,
        (Some(Category(expected)), Album { category, .. }) => {
            categorized && expected == category && node.expandable
        }
        (
            Some(Album {
                category,
                artist,
                title,
                disc,
            }),
            Track {
                category: target_category,
                artist: target_artist,
                title: target_title,
                disc: target_disc,
                ..
            },
        ) => {
            (categorized || (albums && category.is_none()))
                && category == target_category
                && artist == target_artist
                && title == target_title
                && disc == target_disc
                && !node.expandable
        }
        _ => false,
    }
}

struct PresetTree {
    root: Rc<PresetBranch>,
    model: glib::WeakRef<gtk::TreeListModel>,
    expansion: Rc<expansion::Memory>,
    pending_restore: RefCell<Vec<expansion::Key>>,
    panel: Weak<Panel>,
    service: Arc<dyn FileControl>,
    generation: u64,
    view: LibraryViewPreset,
    native_view: LibraryViewPreset,
    scope: Option<LibraryStockScope>,
    custom_shape: Option<(u64, usize)>,
    filter: String,
    revision: Cell<Option<u64>>,
}

fn row_item(row: Option<glib::Object>) -> Option<glib::BoxedAnyObject> {
    row.and_downcast::<gtk::TreeListRow>()?
        .item()
        .and_downcast::<glib::BoxedAnyObject>()
}

impl PresetTree {
    fn page_size(&self) -> usize {
        if self.custom_shape.is_some() {
            custom::PAGE
        } else {
            PAGE
        }
    }

    fn accepts(&self, parent: Option<&LibraryPresetKey>, node: &LibraryPresetNode) -> bool {
        if let Some((generation, levels)) = self.custom_shape {
            custom::child_of(generation, levels, parent, node)
        } else {
            child_of(self.native_view, parent, node)
        }
    }

    fn current(&self) -> Option<Rc<Panel>> {
        self.panel.upgrade().filter(|panel| {
            self.revision
                .get()
                .is_some_and(|revision| panel.view_current(self.generation, revision))
                && panel.preset.get() == self.view
                && panel.stock_scope(self.view) == self.scope
                && panel
                    .search
                    .upgrade()
                    .is_some_and(|entry| entry.text() == self.filter)
        })
    }

    fn request(self: &Rc<Self>, branch: &Rc<PresetBranch>) {
        if self.current().is_none() || branch.finished.get() || branch.busy.replace(true) {
            return;
        }
        branch.started.set(true);
        branch.tail(Some(PresetRow::Message("Loading…")));
        let weak = Rc::downgrade(self);
        let service = self.service.clone();
        let branch = branch.clone();
        let expected = self.revision.get();
        let filter = self.filter.clone();
        let parent = branch.parent.clone();
        let offset = branch.loaded.get() as usize;
        let request = if let Some(scope) = self.scope {
            FileRequest::LibraryStockChildren {
                scope,
                filter,
                parent,
                revision: expected,
                offset,
            }
        } else {
            FileRequest::LibraryPresetChildren {
                view: self.view,
                filter,
                parent,
                revision: expected,
                offset,
            }
        };
        glib::MainContext::default().spawn_local(async move {
            if weak.upgrade().and_then(|tree| tree.current()).is_none() {
                branch.busy.set(false);
                return;
            }
            let result = ask(service, request).await;
            branch.busy.set(false);
            let Some(tree) = weak.upgrade() else {
                return;
            };
            let Some(panel) = tree.current() else {
                return;
            };
            match result {
                Ok(FileReply::LibraryPresetChildren { revision, nodes })
                    if nodes.len() <= tree.page_size()
                        && nodes
                            .iter()
                            .all(|node| tree.accepts(branch.parent.as_ref(), node)) =>
                {
                    if expected.is_some_and(|expected| expected != revision)
                        || tree
                            .revision
                            .get()
                            .is_some_and(|current| current != revision)
                    {
                        branch.fail();
                        panel.poll_runtime();
                        return;
                    }
                    tree.revision.set(Some(revision));
                    panel.rendered_revision.set(Some(revision));
                    let first = branch.loaded.get();
                    let count = nodes.len() as u32;
                    branch.add_page(nodes, tree.page_size());
                    tree.restore_page(&branch, revision, first..first.saturating_add(count));
                    panel.notice("");
                }
                Ok(_) => {
                    branch.fail();
                    panel.notice("The library did not return a valid page.");
                }
                Err(error) => {
                    branch.fail();
                    panel.notice(&error);
                }
            }
        });
    }

    fn restore_page(
        self: &Rc<Self>,
        branch: &Rc<PresetBranch>,
        revision: u64,
        added: std::ops::Range<u32>,
    ) {
        if self.pending_restore.borrow().is_empty() || added.is_empty() {
            return;
        }
        let weak = Rc::downgrade(self);
        let branch = Rc::downgrade(branch);
        // Let GTK deliver its model change before restoring the real rows.
        glib::idle_add_local_once(move || {
            let (Some(tree), Some(branch)) = (weak.upgrade(), branch.upgrade()) else {
                return;
            };
            let Some(panel) = tree
                .current()
                .filter(|_| tree.revision.get() == Some(revision))
            else {
                return;
            };
            let Some(model) = tree.model.upgrade() else {
                return;
            };
            let parent = branch.row.upgrade().filter(gtk::TreeListRow::is_expanded);
            if branch.parent.is_some() && parent.is_none() {
                return;
            }
            for index in added {
                let row = match &parent {
                    Some(parent) => parent.child_row(index),
                    None => model.child_row(index),
                };
                let Some(row) = row else {
                    continue;
                };
                let Some(boxed) = row.item().and_downcast::<glib::BoxedAnyObject>() else {
                    continue;
                };
                let (key, child) = match &*boxed.borrow::<PresetRow>() {
                    PresetRow::Node(node, Some(child)) => (node.key.clone(), child.clone()),
                    _ => continue,
                };
                let key = expansion::Key::Preset(key);
                if !tree.expansion.retains(&key) {
                    continue;
                }
                // At most one automatic reopen per exact key on this fresh
                // tree, even if the same key is returned twice in later pages.
                {
                    let mut pending = tree.pending_restore.borrow_mut();
                    let Some(index) = pending.iter().position(|wanted| wanted == &key) else {
                        continue;
                    };
                    pending.remove(index);
                }
                child.row.set(Some(&row));
                panel.restore_branch(&row);
                if !child.started.get() {
                    tree.request(&child);
                }
            }
        });
    }

    fn select(self: &Rc<Self>, item: glib::BoxedAnyObject, activate: bool) {
        let row = item.borrow::<PresetRow>();
        match &*row {
            PresetRow::Node(node, _) => {
                if let (Some(panel), Some(revision)) = (self.current(), self.revision.get()) {
                    panel.select_key(
                        self.generation,
                        revision,
                        &self.filter,
                        LibraryGroupKey::Preset {
                            view: self.view,
                            node: node.key.clone(),
                        },
                        activate,
                        activate,
                    );
                }
            }
            PresetRow::More(branch, _) if activate => {
                if let Some(branch) = branch.upgrade() {
                    self.request(&branch);
                }
            }
            _ => {}
        }
    }

    fn view(
        panel: &Rc<Panel>,
        generation: u64,
        revision: u64,
        filter: String,
        expansion: Rc<expansion::Memory>,
    ) -> (gtk::ListView, Rc<Self>) {
        let tree = Rc::new(Self {
            root: PresetBranch::new(None),
            model: glib::WeakRef::new(),
            pending_restore: RefCell::new(expansion.snapshot()),
            expansion,
            panel: Rc::downgrade(panel),
            service: panel.service.clone(),
            generation,
            view: panel.preset.get(),
            native_view: panel.native_view(panel.preset.get()),
            scope: panel.stock_scope(panel.preset.get()),
            custom_shape: panel.query_shape(panel.preset.get()),
            filter,
            revision: Cell::new(Some(revision)),
        });
        let model = gtk::TreeListModel::new(tree.root.store.clone(), false, false, |item| {
            let item = item.downcast_ref::<glib::BoxedAnyObject>()?;
            let row = item.borrow::<PresetRow>();
            match &*row {
                PresetRow::Node(_, Some(branch)) => Some(branch.store.clone().upcast()),
                _ => None,
            }
        });
        tree.model.set(Some(&model));
        let selection = gtk::SingleSelection::builder()
            .autoselect(false)
            .can_unselect(true)
            .model(&model)
            .build();
        let factory = gtk::SignalListItemFactory::new();
        let owner = Rc::downgrade(&tree);
        factory.connect_setup(move |_, item| {
            let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let expander = gtk::TreeExpander::new();
            let stack = gtk::Stack::new();
            let label = gtk::Label::builder()
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            let more = gtk::Button::with_label("Load more…");
            more.set_halign(gtk::Align::Start);
            stack.add_named(&label, Some("label"));
            stack.add_named(&more, Some("more"));
            expander.set_child(Some(&stack));
            item.set_child(Some(&expander));
            let owner = owner.clone();
            let weak = item.downgrade();
            more.connect_clicked(move |_| {
                if let (Some(tree), Some(item)) = (owner.upgrade(), weak.upgrade()) {
                    if let Some(boxed) = row_item(item.item()) {
                        tree.select(boxed, true);
                    }
                }
            });
        });
        type Handlers = HashMap<usize, (glib::WeakRef<gtk::TreeListRow>, glib::SignalHandlerId)>;
        let handlers = Rc::new(RefCell::new(Handlers::new()));
        let bound = handlers.clone();
        let owner = Rc::downgrade(&tree);
        factory.connect_bind(move |_, item| {
            let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let (Some(row), Some(expander)) = (
                item.item().and_downcast::<gtk::TreeListRow>(),
                item.child().and_downcast::<gtk::TreeExpander>(),
            ) else {
                return;
            };
            let (Some(boxed), Some(stack)) = (
                row.item().and_downcast::<glib::BoxedAnyObject>(),
                expander.child().and_downcast::<gtk::Stack>(),
            ) else {
                return;
            };
            expander.set_list_row(Some(&row));
            let value = boxed.borrow::<PresetRow>();
            item.set_selectable(matches!(&*value, PresetRow::Node(..)));
            item.set_activatable(!matches!(&*value, PresetRow::Message(_)));
            match &*value {
                PresetRow::More(_, title) => {
                    if let Some(button) = stack.child_by_name("more").and_downcast::<gtk::Button>()
                    {
                        button.set_label(title);
                    }
                    stack.set_visible_child_name("more");
                }
                PresetRow::Node(node, branch) => {
                    if let Some(label) = stack.child_by_name("label").and_downcast::<gtk::Label>() {
                        label.set_label(&format!("{} ({})", node.title, node.track_count));
                    }
                    stack.set_visible_child_name("label");
                    if let Some(branch) = branch {
                        let owner = owner.clone();
                        let branch = branch.clone();
                        let expanded = move |row: &gtk::TreeListRow| {
                            let Some(tree) =
                                owner.upgrade().filter(|tree| tree.current().is_some())
                            else {
                                return;
                            };
                            let Some(key) = branch.parent.as_ref() else {
                                return;
                            };
                            let open = row.is_expanded();
                            tree.expansion
                                .record(expansion::Key::Preset(key.clone()), open);
                            if open {
                                branch.row.set(Some(row));
                                if !branch.started.get() {
                                    tree.request(&branch);
                                }
                            }
                        };
                        if row.is_expanded() {
                            expanded(&row);
                        }
                        let handler = row.connect_expanded_notify(expanded);
                        bound
                            .borrow_mut()
                            .insert(item.as_ptr() as usize, (row.downgrade(), handler));
                    }
                }
                PresetRow::Message(text) => {
                    if let Some(label) = stack.child_by_name("label").and_downcast::<gtk::Label>() {
                        label.set_label(text);
                    }
                    stack.set_visible_child_name("label");
                }
            }
        });
        factory.connect_unbind(move |_, item| {
            let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            if let Some((row, handler)) = handlers.borrow_mut().remove(&(item.as_ptr() as usize)) {
                if let Some(row) = row.upgrade() {
                    row.disconnect(handler);
                }
            }
            if let Some(expander) = item.child().and_downcast::<gtk::TreeExpander>() {
                expander.set_list_row(None::<&gtk::TreeListRow>);
            }
        });
        let view = gtk::ListView::new(Some(selection.clone()), Some(factory));
        let this = tree.clone();
        selection.connect_selected_notify(move |selection| {
            if let Some(row) = row_item(selection.selected_item()) {
                this.select(row, false);
            }
        });
        let this = tree.clone();
        view.connect_activate(move |_, position| {
            if let Some(row) = row_item(model.item(position)) {
                this.select(row, true);
            }
        });
        (view, tree)
    }
}

struct RuntimeControls {
    add: glib::WeakRef<gtk::Button>,
    refresh: glib::WeakRef<gtk::Button>,
    pager: glib::WeakRef<gtk::Box>,
    previous: glib::WeakRef<gtk::Button>,
    next: glib::WeakRef<gtk::Button>,
    scanning_box: glib::WeakRef<gtk::Box>,
    scanning_spinner: glib::WeakRef<gtk::Spinner>,
    scanning_label: glib::WeakRef<gtk::Label>,
    scanning_bar: glib::WeakRef<gtk::ProgressBar>,
    scanning_stop: glib::WeakRef<gtk::Button>,
}

struct PresetControls {
    picker: glib::WeakRef<gtk::DropDown>,
    edit: glib::WeakRef<gtk::Button>,
    previous: glib::WeakRef<gtk::Button>,
    next: glib::WeakRef<gtk::Button>,
}

struct Panel {
    service: Arc<dyn FileControl>,
    albums: bool,
    cover_size: Cell<i32>,
    preset: Cell<LibraryViewPreset>,
    inventory: RefCell<Vec<LibraryCustomPreset>>,
    stock_catalog: RefCell<Option<LibraryStockCatalog>>,
    preset_controls: Option<PresetControls>,
    preset_editor: RefCell<crate::overlay_dialog::WeakSheet>,
    saving_preset: Cell<bool>,
    pending_preset: Cell<Option<LibraryViewPreset>>,
    restoring_preset: Cell<bool>,
    offset: Cell<usize>,
    has_more: Cell<bool>,
    generation: Cell<u64>,
    rendered_revision: Cell<Option<u64>>,
    retained_grid: Cell<Option<(u64, u64)>>,
    texture_cache: RefCell<
        std::collections::HashMap<(u64, Option<String>, Option<String>, i32), gtk::gdk::Texture>,
    >,
    runtime: runtime::Runtime,
    runtime_controls: Option<RuntimeControls>,
    stopping_scan: Cell<bool>,
    playing_album: RefCell<Option<PlayingAlbum>>,
    playing_cards: RefCell<Vec<PlayingCard>>,
    expansion: RefCell<expansion::Session>,
    saved_expansion: Rc<expansion::Durable>,
    restoring_branches: Cell<bool>,
    content: glib::WeakRef<gtk::ScrolledWindow>,
    notice: glib::WeakRef<gtk::Label>,
    preset_notice: glib::WeakRef<gtk::Label>,
    search: glib::WeakRef<gtk::SearchEntry>,
}

impl Panel {
    fn mapped(&self) -> bool {
        self.content.upgrade().is_some_and(|view| view.is_mapped())
    }

    fn can_browse(&self) -> bool {
        self.mapped() && self.runtime.revision().is_some()
    }

    fn view_current(&self, generation: u64, revision: u64) -> bool {
        self.mapped()
            && self.generation.get() == generation
            && self.runtime.revision() == Some(revision)
    }

    fn sync_runtime_controls(&self) {
        let browse = self.can_browse();
        if let Some(search) = self.search.upgrade() {
            search.set_sensitive(browse);
        }
        if let Some(controls) = &self.runtime_controls {
            let can_scan =
                self.mapped() && self.runtime.can_scan() && !self.runtime.action_busy.get();
            for button in [controls.add.upgrade(), controls.refresh.upgrade()]
                .into_iter()
                .flatten()
            {
                button.set_sensitive(can_scan);
            }
            let has_prev = self.offset.get() > 0;
            let has_next = self.has_more.get();
            if let Some(previous) = controls.previous.upgrade() {
                previous.set_sensitive(browse && has_prev);
            }
            if let Some(next) = controls.next.upgrade() {
                next.set_sensitive(browse && has_next);
            }
            if let Some(pager) = controls.pager.upgrade() {
                if self.albums {
                    pager.set_visible(browse && (has_prev || has_next));
                }
            }
            let is_scanning = self.mapped()
                && self
                    .runtime
                    .current()
                    .is_some_and(|status| status.mode == LibraryRuntimeMode::Scanning);
            if !is_scanning {
                self.stopping_scan.set(false);
            }
            let stopping = is_scanning && self.stopping_scan.get();
            if let Some(pill) = controls.scanning_box.upgrade() {
                pill.set_visible(is_scanning);
            }
            if let Some(spinner) = controls.scanning_spinner.upgrade() {
                spinner.set_spinning(is_scanning);
            }
            if let Some(stop_btn) = controls.scanning_stop.upgrade() {
                stop_btn.set_sensitive(is_scanning && !stopping);
            }
            if let (Some(label), Some(bar)) = (
                controls.scanning_label.upgrade(),
                controls.scanning_bar.upgrade(),
            ) {
                if is_scanning {
                    let progress = self.runtime.current().and_then(|s| s.progress);
                    if let Some(LibraryScanProgress { done, total }) = progress.filter(|p| p.total > 0) {
                        let clamped = done.min(total);
                        let pct = (clamped.saturating_mul(100) / total).min(100);
                        let suffix = if stopping { " (stopping)" } else { "" };
                        label.set_label(&format!(
                            "Refreshing Media Library… {clamped} / {total} ({pct}%){suffix}"
                        ));
                        bar.set_fraction((clamped as f64 / total as f64).clamp(0.0, 1.0));
                        bar.set_visible(true);
                    } else {
                        let text = if stopping {
                            "Refreshing Media Library… (stopping)"
                        } else {
                            "Refreshing Media Library…"
                        };
                        label.set_label(text);
                        bar.set_visible(false);
                    }
                } else {
                    bar.set_visible(false);
                }
            }
        }
        if let Some(controls) = &self.preset_controls {
            let presets = browse && self.runtime.loaded_presets.get();
            if let Some(picker) = controls.picker.upgrade() {
                picker.set_sensitive(presets);
            }
            if let Some(edit) = controls.edit.upgrade() {
                edit.set_sensitive(presets);
            }
        }
    }

    fn invalidate_view(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.rendered_revision.set(None);
        self.has_more.set(false);
        self.sync_runtime_controls();
    }

    fn status_placeholder(&self) {
        self.retained_grid.set(None);
        self.invalidate_view();
        self.notice("");
        if let Some(content) = self.content.upgrade() {
            let label = gtk::Label::new(Some(self.runtime.message()));
            label.set_wrap(true);
            label.add_css_class("dim-label");
            content.set_child(Some(&label));
        }
    }

    fn apply_runtime(self: &Rc<Self>, status: LibraryRuntimeStatus) {
        use runtime::Change;
        let retained = self.retained_grid.take();
        match self.runtime.accept(status) {
            Change::Ignore => return,
            Change::Controls => {
                self.sync_runtime_controls();
                return;
            }
            Change::Reset => {
                self.texture_cache.borrow_mut().clear();
                self.expansion.borrow_mut().clear();
                self.offset.set(0);
            }
            Change::Refresh => {
                if self.albums
                    && matches!(
                        status.mode,
                        LibraryRuntimeMode::Ready | LibraryRuntimeMode::Scanning
                    )
                    && status.revision.is_some()
                    && retained == status.revision.map(|rev| (status.generation, rev))
                    && self
                        .content
                        .upgrade()
                        .and_then(|c| c.child())
                        .is_some_and(|w| w.is::<gtk::GridView>())
                {
                    self.sync_runtime_controls();
                    return;
                }
            }
        }
        self.sync_runtime_controls();
        let browse = self.can_browse();
        let needs_presets = !self.albums && !self.runtime.loaded_presets.get();
        if browse && !needs_presets {
            self.refresh();
        } else {
            self.status_placeholder();
            if browse && !self.runtime.started_presets.replace(true) {
                self.load_preset();
            }
        }
    }

    fn operation_scope(&self) -> Option<runtime::OperationScope> {
        if self.mapped() {
            self.runtime.operation_scope()
        } else {
            None
        }
    }

    fn begin_folder_action(&self) -> Option<runtime::OperationScope> {
        let scope = self.operation_scope()?;
        if !self.runtime.can_scan() || self.runtime.action_busy.replace(true) {
            return None;
        }
        self.sync_runtime_controls();
        Some(scope)
    }

    fn end_folder_action(&self) {
        self.runtime.action_busy.set(false);
        self.sync_runtime_controls();
    }

    fn finish_folder_action(
        self: &Rc<Self>,
        scope: runtime::OperationScope,
        result: Result<FileReply, String>,
        adding: bool,
    ) {
        self.end_folder_action();
        if self.operation_scope() != Some(scope) {
            return;
        }
        match result {
            Ok(FileReply::Done) => {
                let reset_page = adding && self.offset.replace(0) != 0;
                if adding {
                    self.expansion.borrow_mut().clear();
                }
                self.poll_runtime();
                if reset_page {
                    // Add can acknowledge an already configured folder without
                    // changing the revision. Keep the visible page coherent.
                    self.refresh();
                }
            }
            Ok(_) => self.notice("The Media Library operation was not confirmed."),
            Err(error) => self.notice(&error),
        }
    }

    fn restore_branch(&self, row: &gtk::TreeListRow) {
        // Inserting visible children can move a selected index even when
        // the item itself did not change. A model restore is not an action.
        let previous = self.restoring_branches.replace(true);
        row.set_expanded(true);
        self.restoring_branches.set(previous);
    }

    fn notice(&self, message: &str) {
        if let Some(label) = self.notice.upgrade() {
            label.set_visible(!message.is_empty());
            label.set_label(message);
        }
    }

    fn select(
        self: &Rc<Self>,
        generation: u64,
        revision: u64,
        filter: &str,
        model: &gtk::SingleSelection,
        position: u32,
        play: bool,
        open_tracks: bool,
    ) {
        if !self.view_current(generation, revision) {
            return;
        }
        let Some(key) = model.model().and_then(|model| group_at(&model, position)) else {
            return;
        };
        self.select_key(generation, revision, filter, key, play, open_tracks);
    }

    fn select_key(
        self: &Rc<Self>,
        generation: u64,
        revision: u64,
        filter: &str,
        key: LibraryGroupKey,
        play: bool,
        open_tracks: bool,
    ) {
        if self.restoring_branches.get()
            || !self.view_current(generation, revision)
            || self.rendered_revision.get() != Some(revision)
            || self
                .search
                .upgrade()
                .is_none_or(|entry| entry.text() != filter)
        {
            return;
        }
        let active = self.preset.get();
        let key = if self.albums {
            key
        } else if let Some(scope) = self.stock_scope(active) {
            LibraryGroupKey::Stock {
                scope,
                node: Box::new(key),
            }
        } else if let Some(scope) = self.custom_folder_scope(active) {
            LibraryGroupKey::CustomFolder {
                scope,
                node: Box::new(key),
            }
        } else {
            key
        };
        let selection = LibrarySelection {
            revision,
            filter: filter.to_owned(),
            key,
        };
        let this = Rc::downgrade(self);
        let service = self.service.clone();
        glib::MainContext::default().spawn_local(async move {
            if !this
                .upgrade()
                .is_some_and(|this| this.view_current(generation, revision))
            {
                return;
            }
            match ask(service, FileRequest::LibrarySelect { selection, play }).await {
                Ok(_) => {
                    if open_tracks {
                        if let Some(content) = this.upgrade().and_then(|this| this.content.upgrade()) {
                            let _ = content.activate_action("win.show-tracks-view", None);
                        }
                    }
                }
                Err(error) => {
                    if let Some(this) = this
                        .upgrade()
                        .filter(|this| this.view_current(generation, revision))
                    {
                        this.notice(&error);
                    }
                }
            }
        });
    }

    fn preset_notice(&self, message: &str) {
        if let Some(label) = self.preset_notice.upgrade() {
            label.set_visible(!message.is_empty());
            label.set_label(message);
        }
    }

    fn save_preset(self: &Rc<Self>) {
        if self.saving_preset.get() {
            return;
        }
        let Some(view) = self.pending_preset.take() else {
            return;
        };
        self.saving_preset.set(true);
        let weak = Rc::downgrade(self);
        let service = self.service.clone();
        glib::MainContext::default().spawn_local(async move {
            let result = ask(service, FileRequest::LibraryPresetViewSave(view)).await;
            let Some(this) = weak.upgrade() else {
                return;
            };
            this.saving_preset.set(false);
            if this.preset.get() == view {
                match result {
                    Ok(FileReply::LibraryPresetView(current)) if current == view => {
                        this.preset_notice("")
                    }
                    Ok(FileReply::Done) => this.preset_notice(""),
                    Ok(_) => {
                        this.preset_notice("The library view preference was not confirmed saved.")
                    }
                    Err(error) => {
                        this.preset_notice(&format!("Could not save library view: {error}"))
                    }
                }
            }
            this.save_preset();
        });
    }

    fn custom_row(&self, view: LibraryViewPreset) -> Option<LibraryCustomPreset> {
        let LibraryViewPreset::Custom(id) = view else {
            return None;
        };
        self.inventory
            .borrow()
            .iter()
            .find(|preset| preset.id == id)
            .cloned()
    }

    fn custom_shape(&self, view: LibraryViewPreset) -> Option<(u64, usize)> {
        self.custom_row(view)
            .map(|preset| (preset.generation, preset.expressions.len()))
    }

    fn custom_folder_scope(&self, view: LibraryViewPreset) -> Option<LibraryCustomFolderScope> {
        let row = self.custom_row(view)?;
        (row.tree == LibraryCustomTree::FolderTree).then_some(LibraryCustomFolderScope {
            id: row.id,
            generation: row.generation,
        })
    }

    fn folder_binding(&self) -> FolderBinding {
        let active = self.preset.get();
        if let Some(scope) = self.custom_folder_scope(active) {
            FolderBinding::Custom(scope)
        } else if let Some(scope) = self.stock_scope(active) {
            FolderBinding::Stock(scope)
        } else {
            FolderBinding::Native
        }
    }

    fn stock_row(&self, view: LibraryViewPreset) -> Option<LibraryStockPreset> {
        self.stock_catalog
            .borrow()
            .as_ref()?
            .rows
            .iter()
            .find(|entry| entry.view == view)
            .cloned()
    }

    fn stock_scope(&self, view: LibraryViewPreset) -> Option<LibraryStockScope> {
        self.stock_row(view)
            .filter(stock::can_browse)
            .map(|row| LibraryStockScope {
                view,
                generation: row.generation,
            })
    }

    fn native_view(&self, view: LibraryViewPreset) -> LibraryViewPreset {
        match self.stock_row(view).map(|row| row.tree) {
            Some(LibraryStockTree::Native(source)) => source,
            _ => view,
        }
    }

    fn uses_folders(&self) -> bool {
        let view = self.preset.get();
        if self.custom_folder_scope(view).is_some() {
            return true;
        }
        match self.stock_row(view) {
            Some(row) => row.visible && stock::folder_tree(&row),
            None => view == LibraryViewPreset::Folders,
        }
    }

    fn query_shape(&self, view: LibraryViewPreset) -> Option<(u64, usize)> {
        if let Some(row) = self.custom_row(view) {
            return (row.tree == LibraryCustomTree::TitleFormat)
                .then_some((row.generation, row.expressions.len()));
        }
        let row = self.stock_row(view)?;
        (row.tree == LibraryStockTree::TitleFormat)
            .then_some((row.generation, row.expressions.len()))
    }

    fn view_choices(&self) -> Vec<(LibraryViewPreset, String)> {
        let mut choices: Vec<_> = match self.stock_catalog.borrow().as_ref() {
            Some(catalog) => catalog
                .rows
                .iter()
                .filter(|row| stock::can_browse(row))
                .map(|row| (row.view, row.name.clone()))
                .collect(),
            None => PRESETS
                .iter()
                .map(|&(name, view)| (view, name.into()))
                .collect(),
        };
        choices.extend(
            self.inventory
                .borrow()
                .iter()
                .map(|preset| (LibraryViewPreset::Custom(preset.id), preset.name.clone())),
        );
        choices
    }

    fn available(&self, view: LibraryViewPreset) -> bool {
        self.view_choices()
            .iter()
            .any(|&(candidate, _)| view == candidate)
    }

    fn fallback(&self) -> Option<LibraryViewPreset> {
        let choices = self.view_choices();
        if choices
            .iter()
            .any(|&(view, _)| view == LibraryViewPreset::Folders)
        {
            Some(LibraryViewPreset::Folders)
        } else {
            choices.first().map(|&(view, _)| view)
        }
    }

    fn displayed_mode(&self, index: u32) -> Option<LibraryViewPreset> {
        self.view_choices().get(index as usize).map(|entry| entry.0)
    }

    fn update_preset_pager(&self) {
        if let Some(controls) = &self.preset_controls {
            let show = self.uses_folders();
            for button in [controls.previous.upgrade(), controls.next.upgrade()]
                .into_iter()
                .flatten()
            {
                button.set_visible(show);
            }
        }
    }

    fn sync_picker(&self, rebuild: bool) {
        let Some(picker) = self
            .preset_controls
            .as_ref()
            .and_then(|controls| controls.picker.upgrade())
        else {
            return;
        };
        let choices = self.view_choices();
        let current = self.preset.get();
        let index = choices.iter().position(|&(view, _)| view == current);
        self.restoring_preset.set(true);
        if rebuild {
            let labels = gtk::StringList::new(&[]);
            for (_, name) in choices {
                labels.append(&name);
            }
            picker.set_model(Some(&labels));
        }
        picker.set_selected(index.map_or(gtk::INVALID_LIST_POSITION, |index| index as u32));
        self.restoring_preset.set(false);
    }

    /// Install just the confirmed catalog. If the selected slot was removed,
    /// ask App for the transaction's replacement instead of guessing a view.
    async fn install_stock(
        self: &Rc<Self>,
        catalog: LibraryStockCatalog,
    ) -> Result<Option<String>, String> {
        if !stock::valid_catalog(&catalog) {
            return Err("The player did not return a valid built-in preset catalog.".into());
        }
        let superseded = || {
            self.stock_catalog
                .borrow()
                .as_ref()
                .is_some_and(|old| catalog.revision < old.revision)
        };
        if superseded() {
            return Err(
                "The built-in preset catalog changed while updating the library view.".into(),
            );
        }
        let active = self.preset.get();
        let before = self.stock_row(active);
        let now_hidden = !matches!(active, LibraryViewPreset::Custom(_))
            && !catalog
                .rows
                .iter()
                .any(|row| row.view == active && stock::can_browse(row));
        let restored = if now_hidden {
            Some(ask(self.service.clone(), FileRequest::LibraryPresetViewLoad).await)
        } else {
            None
        };
        if superseded() {
            return Err(
                "The built-in preset catalog changed while updating the library view.".into(),
            );
        }
        self.stock_catalog.replace(Some(catalog));
        let current = self.preset.get();
        let mut warning = None;
        if current == active && now_hidden {
            if self.pending_preset.get() == Some(active) {
                self.pending_preset.set(None);
            }
            match restored {
                Some(Ok(FileReply::LibraryPresetView(view))) if self.available(view) => {
                    self.use_preset(view, false);
                }
                _ => {
                    self.refresh();
                    warning = Some("The presets were updated, but the player's replacement view was not confirmed. Choose a visible preset or reload.".into());
                }
            }
        } else if before != self.stock_row(current) {
            self.offset.set(0);
            self.refresh();
        }
        self.sync_picker(true);
        self.update_preset_pager();
        Ok(warning)
    }

    fn use_preset(self: &Rc<Self>, view: LibraryViewPreset, save: bool) {
        if self.preset.replace(view) == view {
            return;
        }
        self.update_preset_pager();
        self.offset.set(0);
        self.refresh();
        if save {
            self.pending_preset.set(Some(view));
            self.save_preset();
        }
    }

    fn install_inventory(
        self: &Rc<Self>,
        inventory: Vec<LibraryCustomPreset>,
    ) -> Result<(), &'static str> {
        if !custom::valid_inventory(&inventory) {
            return Err("The player did not return a valid query preset inventory.");
        }
        let active = self.preset.get();
        let before = self.custom_shape(active);
        self.inventory.replace(inventory);
        let after = self.custom_shape(active);
        if matches!(active, LibraryViewPreset::Custom(_)) {
            if after.is_none() {
                // App repairs the persisted view atomically with Remove/Reset.
                // Also prevent an already queued request from resurrecting it.
                if self.pending_preset.get() == Some(active) {
                    self.pending_preset.set(None);
                }
                if let Some(view) = self.fallback() {
                    self.use_preset(view, false);
                } else {
                    self.refresh();
                }
            } else if before != after {
                self.offset.set(0);
                self.refresh();
            }
        }
        self.sync_picker(true);
        Ok(())
    }

    fn load_preset(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        let service = self.service.clone();
        glib::MainContext::default().spawn_local(async move {
            let inventory = ask(service.clone(), FileRequest::LibraryCustomPresets).await;
            let stock = ask(service.clone(), FileRequest::LibraryStockCatalog).await;
            let saved = ask(service, FileRequest::LibraryPresetViewLoad).await;
            let Some(this) = weak.upgrade() else {
                return;
            };
            let warning = match inventory {
                Ok(FileReply::LibraryCustomPresets(entries)) => this.install_inventory(entries).err().map(str::to_owned),
                Ok(_) => Some("The player did not return its custom library presets.".into()),
                Err(error) => Some(format!("Could not load custom library presets: {error}")),
            };
            let stock_warning = match stock {
                Ok(FileReply::LibraryStockCatalog(catalog)) => match this.install_stock(catalog).await {
                    Ok(warning) => warning,
                    Err(error) => Some(error),
                },
                Ok(_) => Some("The player did not return its built-in preset catalog.".into()),
                Err(error) => Some(format!("Could not load built-in presets: {error}")),
            };
            match saved {
                Ok(FileReply::LibraryPresetView(view)) if this.available(view) => {
                    this.use_preset(view, false);
                    this.preset_notice(warning.or(stock_warning).as_deref().unwrap_or_default());
                }
                Ok(FileReply::LibraryPresetView(_)) => {
                    if !this.available(this.preset.get()) {
                        this.refresh();
                    }
                    this.preset_notice("The saved query preset is unavailable. Choose a visible preset; the saved preference was not changed.");
                }
                Ok(_) => this.preset_notice("The saved library view was not available."),
                Err(error) => this.preset_notice(&format!("Could not restore library view: {error}")),
            }
            this.sync_picker(false);
            this.update_preset_pager();
            this.runtime.loaded_presets.set(true);
            this.sync_runtime_controls();
            this.refresh();
        });
    }

    fn poll_runtime(self: &Rc<Self>) {
        if !self.mapped() || self.runtime.checking.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        let service = self.service.clone();
        let mount = self.runtime.mount();
        glib::MainContext::default().spawn_local(async move {
            let Some(visible) = weak.upgrade() else {
                return;
            };
            if !visible.mapped() || visible.runtime.mount() != mount {
                visible.runtime.checking.set(false);
                visible.poll_runtime();
                return;
            }
            drop(visible);
            let reply = ask(service, FileRequest::LibraryRuntimeStatus).await;
            let Some(this) = weak.upgrade() else {
                return;
            };
            this.runtime.checking.set(false);
            if !this.mapped() {
                return;
            }
            if this.runtime.mount() != mount {
                this.poll_runtime();
                return;
            }
            match reply {
                Ok(FileReply::LibraryRuntimeStatus(status)) => this.apply_runtime(status),
                Ok(_) | Err(_) => this.apply_runtime(this.runtime.unavailable()),
            }
        });
    }

    fn expansion_scope(&self, filter: &str) -> Option<expansion::Scope> {
        let view = self.preset.get();
        if self.albums || !self.available(view) {
            return None;
        }
        let tree = if self.uses_folders() {
            expansion::Tree::Folders(self.folder_binding())
        } else {
            expansion::Tree::Preset {
                native: self.native_view(view),
                stock: self.stock_scope(view),
                custom_shape: self.query_shape(view),
            }
        };
        Some(expansion::Scope {
            view,
            filter: filter.to_owned(),
            page: self.offset.get(),
            tree,
        })
    }

    fn refresh(self: &Rc<Self>) {
        let Some(expected) = self.runtime.revision().filter(|_| self.mapped()) else {
            return;
        };
        if !self.albums && !self.runtime.loaded_presets.get() {
            return;
        }
        let this = self.clone();
        self.invalidate_view();
        let generation = self.generation.get();
        let filter: String = self
            .search
            .upgrade()
            .map(|entry| entry.text().into())
            .unwrap_or_default();
        let expansion = self
            .expansion
            .borrow_mut()
            .bind(self.expansion_scope(&filter));
        if !self.albums && !self.available(self.preset.get()) {
            self.rendered_revision.set(None);
            if let Some(content) = self.content.upgrade() {
                content.set_child(Some(&gtk::Label::new(Some(
                    "Select an available library preset.",
                ))));
            }
            return;
        }
        if !self.albums && !self.uses_folders() {
            self.rendered_revision.set(None);
            if let Some(content) = self.content.upgrade() {
                let (widget, tree) =
                    PresetTree::view(self, generation, expected, filter, expansion);
                content.set_child(Some(&widget));
                tree.request(&tree.root);
            }
            return;
        }
        let offset = self.offset.get();
        glib::MainContext::default().spawn_local(async move {
            if !this.view_current(generation, expected) {
                return;
            }
            let result = ask(
                this.service.clone(),
                FileRequest::LibraryGroups {
                    albums: this.albums,
                    filter: filter.clone(),
                    offset,
                },
            )
            .await;
            if !this.view_current(generation, expected) {
                return;
            }
            let Some(content) = this.content.upgrade() else {
                return;
            };
            match result {
                Ok(FileReply::LibraryGroups(page)) if page.revision != expected => {
                    this.poll_runtime();
                }
                Ok(FileReply::LibraryGroups(page)) => {
                    let selection = gtk::SingleSelection::builder()
                        .autoselect(false)
                        .can_unselect(true)
                        .build();
                    let total = page.groups.len();
                    if offset > 0 && total == 0 {
                        this.offset.set(0);
                        this.has_more.set(false);
                        this.sync_runtime_controls();
                        this.refresh();
                        return;
                    }
                    this.has_more.set(page.has_more);
                    let child = if this.albums {
                        let open_revision = page.revision;
                        let weak_open = Rc::downgrade(&this);
                        let sel_open = selection.clone();
                        let filter_open = filter.clone();
                        let open_single: Rc<dyn Fn(u32)> = Rc::new(move |position| {
                            if let Some(this) = weak_open.upgrade() {
                                this.select(
                                    generation,
                                    open_revision,
                                    &filter_open,
                                    &sel_open,
                                    position,
                                    false,
                                    true,
                                );
                            }
                        });
                        let weak_play = Rc::downgrade(&this);
                        let sel_play = selection.clone();
                        let filter_play = filter.clone();
                        let play_album: Rc<dyn Fn(u32)> = Rc::new(move |position| {
                            if let Some(this) = weak_play.upgrade() {
                                this.select(
                                    generation,
                                    open_revision,
                                    &filter_play,
                                    &sel_play,
                                    position,
                                    true,
                                    true,
                                );
                            }
                        });
                        cover_grid(
                            page.groups,
                            &selection,
                            this.service.clone(),
                            filter.clone(),
                            CoverScope {
                                panel: Rc::downgrade(&this),
                                generation,
                                revision: page.revision,
                            },
                            this.cover_size.get(),
                            open_single,
                            play_album,
                        )
                    } else {
                        folder_view(
                            page.groups,
                            &selection,
                            FolderQuery {
                                panel: Rc::downgrade(&this),
                                expansion,
                                generation,
                                revision: page.revision,
                                filter: filter.clone(),
                                scope: this.folder_binding(),
                            },
                        )
                    };
                    // Selection and activation are bound to the same displayed query.
                    let revision = page.revision;
                    this.rendered_revision.set(Some(revision));
                    if !this.albums {
                        let weak = Rc::downgrade(&this);
                        let selected_filter = filter.clone();
                        selection.connect_selected_notify(move |selection| {
                            if let Some(this) = weak.upgrade() {
                                this.select(
                                    generation,
                                    revision,
                                    &selected_filter,
                                    selection,
                                    selection.selected(),
                                    false,
                                    false,
                                );
                            }
                        });
                    }
                    let weak = Rc::downgrade(&this);
                    let activate = move |position: u32| {
                        if let Some(this) = weak.upgrade() {
                            this.select(
                                generation,
                                revision,
                                &filter,
                                &selection,
                                position,
                                true,
                                true,
                            );
                        }
                    };
                    if let Some(view) = child.downcast_ref::<gtk::GridView>() {
                        view.connect_activate(move |_, position| activate(position));
                    } else if let Some(view) = child.downcast_ref::<gtk::ListView>() {
                        view.connect_activate(move |_, position| activate(position));
                    }
                    content.set_child(Some(&child));
                    this.sync_runtime_controls();
                    this.notice(if total == 0 { "No matching music" } else { "" });
                }
                Err(error) => this.notice(&error),
                _ => {}
            }
        });
    }
}

/// Decode a local cover image (without needing a GTK display) and atomically
/// save a downscaled JPEG thumbnail capped at `max_edge` pixels per side.
pub fn write_preview_thumbnail(
    source: &std::path::Path,
    dest: &std::path::Path,
    max_edge: i32,
) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let pixbuf = gtk::gdk_pixbuf::Pixbuf::from_file_at_scale(source, max_edge, max_edge, true)
        .map_err(|err| std::io::Error::other(format!("thumbnail decode failed: {err}")))?;
    let flattened = if pixbuf.has_alpha() {
        let width = pixbuf.width();
        let height = pixbuf.height();
        // Flatten onto an opaque RGB pixbuf because glycin's JPEG encoder rejects Rgba8.
        gtk::gdk_pixbuf::Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, false, 8, width, height)
            .map(|rgb| {
                rgb.fill(0x2424_29ff);
                pixbuf.composite(
                    &rgb,
                    0,
                    0,
                    width,
                    height,
                    0.0,
                    0.0,
                    1.0,
                    1.0,
                    gtk::gdk_pixbuf::InterpType::Nearest,
                    255,
                );
                rgb
            })
    } else {
        None
    };
    let out = flattened.as_ref().unwrap_or(&pixbuf);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| std::io::Error::other("invalid thumbnail destination path"))?;
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dest.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    let saved = out
        .savev(&tmp, "jpeg", &[("quality", "88")])
        .map_err(|err| std::io::Error::other(format!("thumbnail encode failed: {err}")));
    if let Err(err) = saved {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

pub fn panel(
    window: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    albums: bool,
) -> gtk::Box {
    build_panel(window, service, albums, false).0
}

pub(crate) fn panel_with_header_status(
    window: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    albums: bool,
) -> (gtk::Box, gtk::Box, Rc<dyn Fn(&ddb_core::Snapshot)>) {
    build_panel(window, service, albums, true)
}

fn build_panel(
    window: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    albums: bool,
    detach_scanning: bool,
) -> (gtk::Box, gtk::Box, Rc<dyn Fn(&ddb_core::Snapshot)>) {
    let panel = gtk::Box::new(gtk::Orientation::Vertical, if albums { 10 } else { 6 });
    panel.set_vexpand(true);
    let tools = gtk::Box::new(gtk::Orientation::Horizontal, if albums { 8 } else { 6 });
    tools.set_valign(gtk::Align::Center);
    if albums {
        tools.add_css_class("ddb-library-toolbar");
    }
    let search = gtk::SearchEntry::new();
    search.set_placeholder_text(Some("Search library"));
    search.set_valign(gtk::Align::Center);
    if albums {
        search.set_width_chars(22);
        search.set_width_request(240);
        search.set_hexpand(false);
        tools.append(&search);
    } else {
        search.set_width_chars(12);
        search.set_hexpand(true);
        panel.append(&search);
    }
    let picker = (!albums).then(|| {
        let picker = gtk::DropDown::from_strings(&PRESETS.map(|(name, _)| name));
        picker.update_property(&[gtk::accessible::Property::Label("Media library tree view")]);
        picker.set_sensitive(false);
        panel.append(&picker);
        picker
    });
    let add = gtk::Button::with_label("Add Folder…");
    let refresh = gtk::Button::from_icon_name("view-refresh-symbolic");
    if !albums {
        add.add_css_class("ddb-pill-btn");
        refresh.add_css_class("ddb-pill-btn");
        refresh.add_css_class("ddb-icon-pill-btn");
    }
    refresh.set_tooltip_text(Some("Refresh"));
    refresh.update_property(&[gtk::accessible::Property::Label("Refresh")]);
    let prev = gtk::Button::from_icon_name("go-previous-symbolic");
    prev.set_tooltip_text(Some("Previous page"));
    prev.update_property(&[gtk::accessible::Property::Label("Previous page")]);
    let next = gtk::Button::from_icon_name("go-next-symbolic");
    next.set_tooltip_text(Some("Next page"));
    next.update_property(&[gtk::accessible::Property::Label("Next page")]);
    for button in [&add, &refresh, &prev, &next] {
        button.set_valign(gtk::Align::Center);
    }
    tools.append(&add);
    tools.append(&refresh);
    let pager = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    pager.add_css_class("linked");
    pager.add_css_class("ddb-library-pager");
    pager.set_valign(gtk::Align::Center);
    if albums {
        pager.set_visible(false);
    }
    pager.append(&prev);
    pager.append(&next);
    tools.append(&pager);
    let edit_presets = (!albums).then(|| {
        let edit = gtk::Button::from_icon_name("document-edit-symbolic");
        edit.set_sensitive(false);
        edit.set_tooltip_text(Some("Edit Library Query Presets…"));
        edit.update_property(&[gtk::accessible::Property::Label(
            "Edit Library Query Presets",
        )]);
        tools.append(&edit);
        edit
    });
    panel.append(&tools);
    let scanning_pill = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    scanning_pill.add_css_class("ddb-scan-pill");
    scanning_pill.set_valign(gtk::Align::Center);
    scanning_pill.set_halign(gtk::Align::Start);
    scanning_pill.set_visible(false);
    let scanning_spinner = gtk::Spinner::new();
    scanning_spinner.set_size_request(14, 14);
    let scanning = gtk::Label::builder()
        .label("Refreshing Media Library…")
        .xalign(0.0)
        .build();
    let scanning_bar = gtk::ProgressBar::new();
    scanning_bar.add_css_class("ddb-scan-progress");
    scanning_bar.set_width_request(76);
    scanning_bar.set_valign(gtk::Align::Center);
    scanning_bar.set_visible(false);
    let scanning_stop = gtk::Button::from_icon_name("media-playback-stop-symbolic");
    scanning_stop.add_css_class("flat");
    scanning_stop.add_css_class("circular");
    scanning_stop.add_css_class("ddb-scan-stop");
    scanning_stop.set_valign(gtk::Align::Center);
    scanning_stop.set_tooltip_text(Some("Stop scanning"));
    scanning_stop.update_property(&[gtk::accessible::Property::Label("Stop scanning")]);
    scanning_pill.append(&scanning_spinner);
    scanning_pill.append(&scanning);
    scanning_pill.append(&scanning_bar);
    scanning_pill.append(&scanning_stop);
    if !detach_scanning {
        panel.append(&scanning_pill);
    }
    let notice = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .visible(false)
        .build();
    panel.append(&notice);
    let preset_notice = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .visible(false)
        .build();
    preset_notice.add_css_class("error");
    if !albums {
        panel.append(&preset_notice);
    }
    let view = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hexpand(true)
        .build();
    view.add_css_class("ddb-library-frame");
    view.set_overflow(gtk::Overflow::Hidden);
    panel.append(&view);
    let state = Rc::new(Panel {
        service,
        albums,
        cover_size: Cell::new(128),
        preset: Cell::new(LibraryViewPreset::Folders),
        inventory: RefCell::default(),
        stock_catalog: RefCell::default(),
        preset_controls: picker
            .as_ref()
            .zip(edit_presets.as_ref())
            .map(|(picker, edit)| PresetControls {
                picker: picker.downgrade(),
                edit: edit.downgrade(),
                previous: prev.downgrade(),
                next: next.downgrade(),
            }),
        preset_editor: RefCell::new(crate::overlay_dialog::WeakSheet::default()),
        saving_preset: Cell::new(false),
        pending_preset: Cell::new(None),
        restoring_preset: Cell::new(false),
        offset: Cell::new(0),
        has_more: Cell::new(false),
        generation: Cell::new(0),
        rendered_revision: Cell::new(None),
        retained_grid: Cell::new(None),
        texture_cache: RefCell::default(),
        runtime: runtime::Runtime::default(),
        runtime_controls: Some(RuntimeControls {
            add: add.downgrade(),
            refresh: refresh.downgrade(),
            pager: pager.downgrade(),
            previous: prev.downgrade(),
            next: next.downgrade(),
            scanning_box: scanning_pill.downgrade(),
            scanning_spinner: scanning_spinner.downgrade(),
            scanning_label: scanning.downgrade(),
            scanning_bar: scanning_bar.downgrade(),
            scanning_stop: scanning_stop.downgrade(),
        }),
        stopping_scan: Cell::new(false),
        playing_album: RefCell::default(),
        playing_cards: RefCell::default(),
        expansion: RefCell::default(),
        saved_expansion: Rc::default(),
        restoring_branches: Cell::new(false),
        content: view.downgrade(),
        notice: notice.downgrade(),
        preset_notice: preset_notice.downgrade(),
        search: search.downgrade(),
    });
    if albums {
        const COVER_SIZES: [i32; 7] = [64, 96, 128, 160, 192, 224, 256];
        const DEFAULT_COVER_INDEX: usize = 2; // 128 px

        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        tools.append(&spacer);

        let cover_box = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        cover_box.set_valign(gtk::Align::Center);
        let cover_icon = gtk::Image::from_icon_name("image-x-generic-symbolic");
        cover_icon.add_css_class("dim-label");
        cover_icon.set_valign(gtk::Align::Center);
        cover_icon.set_tooltip_text(Some("Cover size"));

        let stepper = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        stepper.add_css_class("linked");
        stepper.add_css_class("ddb-library-pager");
        stepper.add_css_class("ddb-cover-stepper");
        stepper.set_valign(gtk::Align::Center);
        stepper.set_tooltip_text(Some("Cover size (64–256 px, step 32 px)"));

        let zoom_out = gtk::Button::from_icon_name("list-remove-symbolic");
        zoom_out.set_tooltip_text(Some("Smaller covers"));
        zoom_out.update_property(&[gtk::accessible::Property::Label("Smaller covers")]);

        let reset_btn = gtk::Button::with_label("128 px");
        reset_btn.add_css_class("numeric");
        reset_btn.add_css_class("ddb-cover-readout");
        reset_btn.set_tooltip_text(Some("Reset cover size to 128 px"));
        reset_btn.update_property(&[gtk::accessible::Property::Label("Reset cover size to 128 px")]);

        let zoom_in = gtk::Button::from_icon_name("list-add-symbolic");
        zoom_in.set_tooltip_text(Some("Larger covers"));
        zoom_in.update_property(&[gtk::accessible::Property::Label("Larger covers")]);

        stepper.append(&zoom_out);
        stepper.append(&reset_btn);
        stepper.append(&zoom_in);
        cover_box.append(&cover_icon);
        cover_box.append(&stepper);
        tools.append(&cover_box);

        let index = Rc::new(Cell::new(DEFAULT_COVER_INDEX));
        let resize = Rc::new(Cell::new(0u64));
        let state = Rc::downgrade(&state);
        let apply_cover_size: Rc<dyn Fn(usize)> = {
            let index = index.clone();
            let resize = resize.clone();
            let state = state.clone();
            let zoom_out = zoom_out.downgrade();
            let zoom_in = zoom_in.downgrade();
            let reset_btn = reset_btn.downgrade();
            Rc::new(move |next_idx: usize| {
                let idx = next_idx.min(COVER_SIZES.len() - 1);
                let px = COVER_SIZES[idx];
                index.set(idx);
                if let Some(btn) = reset_btn.upgrade() {
                    btn.set_label(&format!("{px} px"));
                }
                if let Some(btn) = zoom_out.upgrade() {
                    btn.set_sensitive(idx > 0);
                }
                if let Some(btn) = zoom_in.upgrade() {
                    btn.set_sensitive(idx + 1 < COVER_SIZES.len());
                }
                let Some(panel) = state.upgrade() else { return };
                if panel.cover_size.get() == px {
                    return;
                }
                panel.cover_size.set(px);
                let stamp = resize.get().wrapping_add(1);
                resize.set(stamp);
                let (state, resize) = (state.clone(), resize.clone());
                glib::timeout_add_local_once(std::time::Duration::from_millis(60), move || {
                    if resize.get() == stamp {
                        if let Some(state) = state.upgrade() {
                            state.refresh();
                        }
                    }
                });
            })
        };
        {
            let index = index.clone();
            let apply = apply_cover_size.clone();
            zoom_out.connect_clicked(move |_| {
                apply(index.get().saturating_sub(1));
            });
        }
        {
            let index = index.clone();
            let apply = apply_cover_size.clone();
            zoom_in.connect_clicked(move |_| {
                apply((index.get() + 1).min(COVER_SIZES.len() - 1));
            });
        }
        {
            let apply = apply_cover_size.clone();
            reset_btn.connect_clicked(move |_| {
                apply(DEFAULT_COVER_INDEX);
            });
        }
    }
    state.status_placeholder();
    state.sync_runtime_controls();
    let visible = Rc::downgrade(&state);
    view.connect_map(move |_| {
        if let Some(state) = visible.upgrade() {
            let keep_grid = state.albums
                && state.retained_grid.get().is_some()
                && state
                    .content
                    .upgrade()
                    .and_then(|c| c.child())
                    .is_some_and(|w| w.is::<gtk::GridView>());
            if !keep_grid {
                state.status_placeholder();
            }
            if !state.albums {
                let weak = Rc::downgrade(&state);
                state.saved_expansion.load(state.service.clone(), move || {
                    if let Some(state) = weak.upgrade() {
                        state.refresh();
                    }
                });
            }
            state.poll_runtime();
        }
    });
    let visible = Rc::downgrade(&state);
    view.connect_unmap(move |_| {
        if let Some(state) = visible.upgrade() {
            let retain = if state.albums {
                state
                    .runtime
                    .current()
                    .filter(|s| {
                        matches!(
                            s.mode,
                            LibraryRuntimeMode::Ready | LibraryRuntimeMode::Scanning
                        )
                    })
                    .zip(state.rendered_revision.get())
                    .filter(|_| {
                        state
                            .content
                            .upgrade()
                            .and_then(|c| c.child())
                            .is_some_and(|w| w.is::<gtk::GridView>())
                    })
                    .map(|(status, rev)| (status.generation, rev))
            } else {
                None
            };
            state.retained_grid.set(retain);
            state.runtime.unmap();
            if retain.is_none() {
                state.invalidate_view();
            }
            state.sync_runtime_controls();
        }
    });
    if let Some(picker) = picker {
        let update = state.clone();
        picker.connect_selected_notify(move |picker| {
            if update.restoring_preset.get() || !update.can_browse() {
                return;
            }
            if let Some(selected) = update.displayed_mode(picker.selected()) {
                update.use_preset(selected, true);
            }
        });
    }
    if let Some(edit) = edit_presets {
        let update = state.clone();
        let window = window.downgrade();
        edit.connect_clicked(move |_| {
            if !update.can_browse() {
                return;
            }
            let Some(window) = window.upgrade() else {
                return;
            };
            if let Some(previous) = update
                .preset_editor
                .borrow()
                .upgrade()
                .filter(|sheet| sheet.is_visible())
            {
                previous.present();
            } else {
                let editor = custom::manager(&window, &update);
                *update.preset_editor.borrow_mut() = editor.downgrade();
                editor.present();
            }
        });
    }
    fn schedule_runtime_poll(visible: Weak<Panel>, delay: std::time::Duration) {
        glib::timeout_add_local_once(delay, move || {
            let Some(state) = visible.upgrade() else {
                return;
            };
            let is_scanning = state
                .runtime
                .current()
                .is_some_and(|s| s.mode == LibraryRuntimeMode::Scanning);
            if state.mapped() {
                state.poll_runtime();
            }
            let next = if is_scanning {
                std::time::Duration::from_millis(250)
            } else {
                std::time::Duration::from_millis(1000)
            };
            schedule_runtime_poll(Rc::downgrade(&state), next);
        });
    }
    schedule_runtime_poll(Rc::downgrade(&state), std::time::Duration::from_millis(250));
    let update = state.clone();
    search.connect_search_changed(move |_| {
        update.offset.set(0);
        update.refresh();
    });
    let update = state.clone();
    scanning_stop.connect_clicked(move |_| {
        let is_scanning = update.mapped()
            && update
                .runtime
                .current()
                .is_some_and(|status| status.mode == LibraryRuntimeMode::Scanning);
        if !is_scanning || update.stopping_scan.replace(true) {
            return;
        }
        update.sync_runtime_controls();
        let update = update.clone();
        glib::MainContext::default().spawn_local(async move {
            let result = ask(update.service.clone(), FileRequest::LibraryCancelScan).await;
            if let Err(error) = result {
                update.stopping_scan.set(false);
                update.sync_runtime_controls();
                update.notice(&error);
            }
            update.poll_runtime();
        });
    });
    let update = state.clone();
    refresh.connect_clicked(move |_| {
        let Some(scope) = update.begin_folder_action() else {
            return;
        };
        let update = update.clone();
        glib::MainContext::default().spawn_local(async move {
            if update.operation_scope() != Some(scope) || !update.runtime.can_scan() {
                update.end_folder_action();
                return;
            }
            let result = ask(update.service.clone(), FileRequest::LibraryRescan).await;
            update.finish_folder_action(scope, result, false);
        });
    });
    let update = state.clone();
    prev.connect_clicked(move |_| {
        if !update.can_browse() || update.offset.get() == 0 {
            return;
        }
        update.offset.set(update.offset.get().saturating_sub(PAGE));
        update.refresh();
    });
    let update = state.clone();
    next.connect_clicked(move |_| {
        if !update.can_browse() || !update.has_more.get() {
            return;
        }
        update.offset.set(update.offset.get().saturating_add(PAGE));
        update.refresh();
    });
    let window = window.downgrade();
    let playing_weak = Rc::downgrade(&state);
    add.connect_clicked(move |_| {
        let Some(window) = window.upgrade() else {
            return;
        };
        let Some(scope) = state.begin_folder_action() else {
            return;
        };
        let state = state.clone();
        glib::MainContext::default().spawn_local(async move {
            if state.operation_scope() != Some(scope) || !state.runtime.can_scan() {
                state.end_folder_action();
                return;
            }
            let dialog = gtk::FileDialog::builder()
                .title("Add library folder")
                .modal(true)
                .build();
            let chosen = dialog.select_folder_future(Some(&window)).await;
            if state.operation_scope() != Some(scope) || !state.runtime.can_scan() {
                state.end_folder_action();
                return;
            }
            let Ok(dir) = chosen else {
                state.end_folder_action();
                return;
            };
            let Some(path): Option<PathBuf> = dir.path() else {
                state.finish_folder_action(scope, Err("Choose a local folder".into()), true);
                return;
            };
            let result = ask(state.service.clone(), FileRequest::LibraryAdd(path)).await;
            state.finish_folder_action(scope, result, true);
        });
    });
    let update_playing: Rc<dyn Fn(&ddb_core::Snapshot)> = Rc::new(move |snapshot| {
        let Some(panel) = playing_weak.upgrade() else {
            return;
        };
        let next = PlayingAlbum::from_snapshot(snapshot);
        if *panel.playing_album.borrow() == next {
            return;
        }
        *panel.playing_album.borrow_mut() = next;
        let playing = panel.playing_album.borrow();
        panel
            .playing_cards
            .borrow_mut()
            .retain(|card| card.sync(playing.as_ref()));
    });
    (panel, scanning_pill, update_playing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_selection_matches_all_grouped_descendants() {
        let mut root = Folder::default();
        let root_path = PathBuf::from("/some/parent/albums");
        for child in ["", "artist/a", "artist/b"] {
            root.insert(LibraryGroup {
                key: LibraryGroupKey::Folder {
                    root: root_path.clone(),
                    path: root_path.join(child),
                },
                track_count: 1,
                artwork: None,
            });
        }
        let music = &root.children[&root_path];
        assert_eq!(music.name, "albums");
        assert_eq!(music.scope, root_path);
        assert_eq!(music.children[&root_path.join("artist")].children.len(), 2);
    }

    #[test]
    fn folder_track_pages_start_at_zero_and_do_not_count_subfolders() {
        let first = FolderPage::First.begin().unwrap();
        assert_eq!(first, FolderPage::Loading(0));
        assert_eq!(first.begin(), None);
        assert_eq!(first.complete(3, PAGE + 1), None);
        assert_eq!(first.complete(3, PAGE), Some(FolderPage::More(512)));
        assert_eq!(
            FolderPage::More(512).begin(),
            Some(FolderPage::Loading(512))
        );
        assert_eq!(
            FolderPage::Retry(512).begin(),
            Some(FolderPage::Loading(512))
        );
        assert_eq!(
            FolderPage::Loading(512).complete(3, 2),
            Some(FolderPage::Done(514)),
        );
        assert_eq!(FolderPage::Done(514).begin(), None);
        assert_eq!(
            FolderPage::Loading(512).complete(3, 0),
            Some(FolderPage::Done(512))
        );
        assert_eq!(FolderPage::Loading(u32::MAX - 1).complete(3, 0), None);
    }

    #[test]
    fn folder_track_selection_preserves_scope_stream_and_range() {
        use ddb_plugin_api::{TrackKey, TrackRange};
        let root = PathBuf::from("/synthetic/music");
        let path = root.join("image");
        let scope = Rc::new(FolderScope {
            root: root.clone(),
            path: path.clone(),
        });
        let first = TrackKey {
            uri: "file:///synthetic/music/image/gapless.flac".into(),
            stream: Some(3),
            range: TrackRange {
                start: 0,
                end: Some(96_000),
            },
        };
        let second = TrackKey {
            range: TrackRange {
                start: 96_000,
                end: Some(192_000),
            },
            ..first.clone()
        };
        let select = |key| {
            FolderRow::Track(
                scope.clone(),
                LibraryFolderTrack {
                    key,
                    title: "Same title".into(),
                },
            )
            .selection()
        };
        assert_eq!(
            select(second.clone()),
            Some(LibraryGroupKey::FolderTrack {
                root,
                path,
                track: second.clone(),
            }),
        );
        assert_ne!(select(first), select(second));
        assert_eq!(FolderRow::More(Weak::new(), "Load more…").selection(), None);
    }

    #[test]
    fn library_preset_keys_preserve_the_exact_parent_album_and_disc() {
        use LibraryViewPreset::{Albums, Genres};
        let album = |disc: &str| LibraryPresetKey::Album {
            category: Some("Jazz".into()),
            title: Some("Live".into()),
            artist: Some("Aster".into()),
            disc: Some(disc.into()),
        };
        let row = LibraryPresetNode {
            key: LibraryPresetKey::Track {
                category: Some("Jazz".into()),
                title: Some("Live".into()),
                artist: Some("Aster".into()),
                disc: Some("2".into()),
                track: ddb_plugin_api::TrackKey {
                    uri: "/synthetic/exact.flac".into(),
                    stream: None,
                    range: Default::default(),
                },
            },
            title: "Track".into(),
            track_count: 1,
            expandable: false,
        };
        assert!(child_of(Genres, Some(&album("2")), &row));
        assert!(!child_of(Genres, Some(&album("1")), &row));
        assert!(!child_of(Genres, None, &row));
        assert!(!child_of(Albums, Some(&album("2")), &row));
    }

    #[test]
    fn albums_preset_accepts_only_album_branches_at_root_and_their_exact_leaves() {
        use LibraryPresetKey::{Album, Category, Track};
        use LibraryViewPreset::{Albums, Artists, Folders, Genres};
        let album = |category: Option<&str>, artist: &str, disc: &str| Album {
            category: category.map(str::to_owned),
            artist: Some(artist.into()),
            title: Some("Live".into()),
            disc: Some(disc.into()),
        };
        let branch = LibraryPresetNode {
            key: album(None, "Aster", "2"),
            title: "Aster · Live (Disc 2)".into(),
            track_count: 1,
            expandable: true,
        };
        assert!(child_of(Albums, None, &branch));
        for view in [Folders, Artists, Genres] {
            assert!(!child_of(view, None, &branch));
        }
        let mut invalid = branch.clone();
        invalid.expandable = false;
        assert!(!child_of(Albums, None, &invalid));
        invalid.expandable = true;
        invalid.key = album(Some("Jazz"), "Aster", "2");
        assert!(!child_of(Albums, None, &invalid));
        invalid.key = Category(None);
        assert!(!child_of(Albums, None, &invalid));
        assert!(!child_of(Albums, Some(&invalid.key), &branch));

        let mut leaf = LibraryPresetNode {
            key: Track {
                category: None,
                artist: Some("Aster".into()),
                title: Some("Live".into()),
                disc: Some("2".into()),
                track: ddb_plugin_api::TrackKey {
                    uri: "/synthetic/disc2.flac".into(),
                    stream: None,
                    range: Default::default(),
                },
            },
            title: "Track".into(),
            track_count: 1,
            expandable: false,
        };
        assert!(child_of(Albums, Some(&branch.key), &leaf));
        assert!(!child_of(Albums, None, &leaf));
        for sibling in [album(None, "Birch", "2"), album(None, "Aster", "1")] {
            assert!(!child_of(Albums, Some(&sibling), &leaf));
        }
        leaf.expandable = true;
        assert!(!child_of(Albums, Some(&branch.key), &leaf));
    }

    #[test]
    fn library_preset_gtk_queries_only_expanded_branches_and_selects_a_fresh_revision() {
        use std::{
            sync::{
                atomic::{AtomicBool, Ordering},
                Mutex,
            },
            time::{Duration, Instant},
        };

        if std::env::var("DDB_TEST_LIBRARY_PRESET_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        type Query = (
            LibraryViewPreset,
            String,
            Option<LibraryPresetKey>,
            Option<u64>,
        );
        #[derive(Default)]
        struct Probe {
            artists_child_started: AtomicBool,
            release_artists: AtomicBool,
            queries: Mutex<Vec<Query>>,
            selected: Mutex<Vec<LibrarySelection>>,
            saved: Mutex<Vec<LibraryViewPreset>>,
        }
        impl FileControl for Probe {
            fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
                match request {
                    FileRequest::LibraryCustomPresets => {
                        Ok(FileReply::LibraryCustomPresets(Vec::new()))
                    }
                    FileRequest::LibraryPresetViewLoad => {
                        Ok(FileReply::LibraryPresetView(LibraryViewPreset::Artists))
                    }
                    FileRequest::LibraryPresetViewSave(mode) => {
                        self.saved.lock().unwrap().push(mode);
                        Ok(FileReply::LibraryPresetView(mode))
                    }
                    FileRequest::LibraryGroups { .. } => {
                        Ok(FileReply::LibraryGroups(crate::files::LibraryPage {
                            revision: 71,
                            groups: Vec::new(),
                            has_more: false,
                        }))
                    }
                    FileRequest::LibraryRuntimeStatus => {
                        Ok(FileReply::LibraryRuntimeStatus(LibraryRuntimeStatus {
                            generation: 1,
                            mode: LibraryRuntimeMode::Ready,
                            revision: Some(if self.saved.lock().unwrap().is_empty() {
                                71
                            } else {
                                72
                            }),
                            progress: None,
                        }))
                    }
                    FileRequest::LibraryPresetChildren {
                        view,
                        filter,
                        parent,
                        revision,
                        offset,
                    } => {
                        assert_eq!(offset, 0);
                        self.queries
                            .lock()
                            .unwrap()
                            .push((view, filter, parent.clone(), revision));
                        let artists = view == LibraryViewPreset::Artists;
                        let category: Option<String> =
                            Some(if artists { "Aster" } else { "Jazz" }.into());
                        let revision = if self.saved.lock().unwrap().is_empty() {
                            71
                        } else {
                            72
                        };
                        let key = match parent {
                            None => LibraryPresetKey::Category(category.clone()),
                            Some(LibraryPresetKey::Category(_)) if artists => {
                                self.artists_child_started.store(true, Ordering::Release);
                                let end = Instant::now() + Duration::from_secs(6);
                                while !self.release_artists.load(Ordering::Acquire) {
                                    if Instant::now() > end {
                                        return Err("fixture timed out".into());
                                    }
                                    std::thread::sleep(Duration::from_millis(3));
                                }
                                LibraryPresetKey::Album {
                                    category,
                                    artist: Some("Aster".into()),
                                    title: Some("Before switch".into()),
                                    disc: Some("2".into()),
                                }
                            }
                            _ => return Err("unexpected branch".into()),
                        };
                        let title = if artists { "Aster" } else { "Jazz" };
                        Ok(FileReply::LibraryPresetChildren {
                            revision,
                            nodes: vec![LibraryPresetNode {
                                key,
                                title: title.into(),
                                track_count: 2,
                                expandable: true,
                            }],
                        })
                    }
                    FileRequest::LibrarySelect {
                        selection,
                        play: false,
                    } => {
                        self.selected.lock().unwrap().push(selection);
                        Ok(FileReply::Done)
                    }
                    _ => Err("unexpected request".into()),
                }
            }
        }
        let probe = Arc::new(Probe::default());
        let window = gtk::ApplicationWindow::builder()
            .default_width(460)
            .default_height(460)
            .build();
        let surface = panel(&window, probe.clone(), false);
        window.set_child(Some(&surface));
        window.present();
        let search = surface
            .first_child()
            .unwrap()
            .downcast::<gtk::SearchEntry>()
            .unwrap();
        let picker = search
            .next_sibling()
            .unwrap()
            .downcast::<gtk::DropDown>()
            .unwrap();
        let scrolled = surface
            .last_child()
            .unwrap()
            .downcast::<gtk::ScrolledWindow>()
            .unwrap();
        let results = || {
            let view = scrolled.child().and_downcast::<gtk::ListView>()?;
            let selection = view.model().and_downcast::<gtk::SingleSelection>()?;
            let tree = selection.model().and_downcast::<gtk::TreeListModel>()?;
            Some((selection, tree))
        };
        #[track_caller]
        fn settle(mut ready: impl FnMut() -> bool) {
            let context = glib::MainContext::default();
            let end = Instant::now() + Duration::from_secs(8);
            while !ready() {
                for _ in 0..32 {
                    if !context.pending() {
                        break;
                    }
                    context.iteration(false);
                }
                assert!(Instant::now() < end, "library view did not settle");
                std::thread::sleep(Duration::from_millis(3));
            }
        }
        // A one-row root can still contain the non-expandable Loading marker.
        // Wait for the actual scoped category before issuing the expand action.
        let aster = LibraryPresetKey::Category(Some("Aster".into()));
        settle(|| {
            picker.selected() == 1
                && results().is_some_and(|(_, tree)| {
                    tree.n_items() == 1
                        && tree.row(0).is_some_and(|row| {
                            row.is_expandable()
                                && row.item().and_downcast::<glib::BoxedAnyObject>().is_some_and(
                                    |item| matches!(&*item.borrow::<PresetRow>(), PresetRow::Node(node, _) if node.key == aster),
                                )
                        })
                })
        });
        assert!(!probe.artists_child_started.load(Ordering::Acquire));
        let (_, artists) = results().unwrap();
        artists.row(0).unwrap().set_expanded(true);
        settle(|| probe.artists_child_started.load(Ordering::Acquire));
        assert!(probe
            .queries
            .lock()
            .unwrap()
            .iter()
            .any(
                |(view, _, parent, revision)| *view == LibraryViewPreset::Artists
                    && parent.is_some()
                    && *revision == Some(71)
            ));

        search.set_text("live");
        picker.set_selected(2);
        probe.release_artists.store(true, Ordering::Release);
        settle(|| {
            probe.saved.lock().unwrap().contains(&LibraryViewPreset::Genres)
                && results().is_some_and(|(_, tree)| {
                    tree.row(0).and_then(|row| row.item().and_downcast::<glib::BoxedAnyObject>())
                        .is_some_and(|item| matches!(&*item.borrow::<PresetRow>(), PresetRow::Node(node, _) if node.title == "Jazz"))
                })
        });
        assert_eq!(search.text(), "live");
        // Let SearchEntry's delayed search-changed publish the current filter
        // again before choosing a fresh row, not the superseded model.
        let after_search = Instant::now() + Duration::from_millis(350);
        settle(|| {
            Instant::now() >= after_search
                && probe.queries.lock().unwrap().iter().any(|(view, filter, parent, revision)| {
                    *view == LibraryViewPreset::Genres && filter == "live" && parent.is_none() && *revision == Some(72)
                })
                && results().is_some_and(|(_, tree)| {
            tree.row(0).and_then(|row| row.item().and_downcast::<glib::BoxedAnyObject>())
                .is_some_and(|item| matches!(&*item.borrow::<PresetRow>(), PresetRow::Node(node, _) if node.title == "Jazz"))
        })
        });
        let (selection, genres) = results().unwrap();
        assert_eq!(genres.n_items(), 1);
        selection.set_selected(0);
        settle(|| !probe.selected.lock().unwrap().is_empty());
        let selections = probe.selected.lock().unwrap();
        assert_eq!(selections[0].revision, 72);
        assert_eq!(selections[0].filter, "live");
        assert_eq!(
            selections[0].key,
            LibraryGroupKey::Preset {
                view: LibraryViewPreset::Genres,
                node: LibraryPresetKey::Category(Some("Jazz".into())),
            }
        );
        drop(selections);
        window.close();
        super::runtime_test::check_gtk_lifecycle();
    }
}
