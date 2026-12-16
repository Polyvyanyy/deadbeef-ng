use crate::files::{
    ask, FileControl, FileReply, FileRequest, LibraryGroup, LibraryGroupKey, LibrarySelection,
};
use gtk::{gio, glib, prelude::*};
use std::{cell::Cell, collections::BTreeMap, path::PathBuf, rc::Rc, sync::Arc};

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
        return row
            .item()
            .and_downcast::<glib::BoxedAnyObject>()
            .map(|item| {
                let folder = item.borrow::<Folder>();
                LibraryGroupKey::Folder {
                    root: folder.root.clone(),
                    path: folder.scope.clone(),
                }
            });
    }
    item.downcast_ref::<glib::BoxedAnyObject>()
        .map(|item| item.borrow::<LibraryGroup>().key.clone())
}

fn group_label(group: &LibraryGroup) -> String {
    match &group.key {
        LibraryGroupKey::Album { artist, title } => format!(
            "{} – {} ({})",
            artist.as_deref().unwrap_or("Unknown Artist"),
            title.as_deref().unwrap_or("Unknown Album"),
            group.track_count
        ),
        LibraryGroupKey::Folder { path, .. } => {
            format!("{} ({})", path.display(), group.track_count)
        }
    }
}

fn folder_store(folder: &Folder) -> gio::ListStore {
    let store = gio::ListStore::new::<glib::BoxedAnyObject>();
    for child in folder.children.values() {
        store.append(&glib::BoxedAnyObject::new(child.clone()));
    }
    store
}

fn folder_view(groups: Vec<LibraryGroup>, selection: &gtk::SingleSelection) -> gtk::Widget {
    let mut root = Folder::default();
    for group in groups {
        root.insert(group);
    }
    let model = gtk::TreeListModel::new(folder_store(&root), false, false, |item| {
        let entry = item.downcast_ref::<glib::BoxedAnyObject>()?;
        let folder = entry.borrow::<Folder>();
        (!folder.children.is_empty()).then(|| folder_store(&folder).upcast())
    });
    selection.set_model(Some(&model));
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        if let Some(item) = item.downcast_ref::<gtk::ListItem>() {
            let row = gtk::TreeExpander::new();
            row.set_child(Some(&gtk::Label::builder().xalign(0.0).build()));
            item.set_child(Some(&row));
        }
    });
    factory.connect_bind(|_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let (Some(row), Some(expander)) = (
            item.item().and_downcast::<gtk::TreeListRow>(),
            item.child().and_downcast::<gtk::TreeExpander>(),
        ) else {
            return;
        };
        expander.set_list_row(Some(&row));
        if let (Some(folder), Some(label)) = (
            row.item().and_downcast::<glib::BoxedAnyObject>(),
            expander.child().and_downcast::<gtk::Label>(),
        ) {
            label.set_label(&folder.borrow::<Folder>().name);
        }
    });
    factory.connect_unbind(|_, item| {
        if let Some(expander) = item
            .downcast_ref::<gtk::ListItem>()
            .and_then(|item| item.child())
            .and_downcast::<gtk::TreeExpander>()
        {
            expander.set_list_row(None::<&gtk::TreeListRow>);
        }
    });
    gtk::ListView::new(Some(selection.clone()), Some(factory)).upcast()
}

fn cover_grid(
    groups: Vec<LibraryGroup>,
    selection: &gtk::SingleSelection,
    service: Arc<dyn FileControl>,
    revision: u64,
    filter: String,
) -> gtk::Widget {
    let store = gio::ListStore::new::<glib::BoxedAnyObject>();
    for group in groups {
        store.append(&glib::BoxedAnyObject::new(group));
    }
    selection.set_model(Some(&store));
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        if let Some(row) = item.downcast_ref::<gtk::ListItem>() {
            let panel = gtk::Box::new(gtk::Orientation::Vertical, 4);
            panel.set_size_request(136, 151);
            panel.add_css_class("ddb-cover");
            panel.append(
                &gtk::Picture::builder()
                    .width_request(128)
                    .height_request(128)
                    .can_shrink(true)
                    .build(),
            );
            panel.append(&gtk::Label::builder().wrap(true).max_width_chars(20).build());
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
            label.set_label(&group_label(&group));
        }
        let Some(picture) = panel.first_child().and_downcast::<gtk::Picture>() else {
            return;
        };
        picture.set_paintable(None::<&gtk::gdk::Paintable>);
        let path = group.artwork.clone();
        let target = LibrarySelection {
            revision,
            filter: filter.clone(),
            key: group.key.clone(),
        };
        let weak_item = item.downgrade();
        let weak_row = row.downgrade();
        let service = service.clone();
        glib::MainContext::default().spawn_local(async move {
            use crate::files::LibraryArtwork;
            let artwork = match path {
                Some(path) => LibraryArtwork::LocalFile(path),
                None => match ask(service, FileRequest::LibraryArtwork(target)).await {
                    Ok(FileReply::LibraryArtwork(Some(artwork))) => artwork,
                    _ => return,
                },
            };
            let loaded = gio::spawn_blocking(move || {
                let pixbuf = match artwork {
                    LibraryArtwork::LocalFile(path) => {
                        gtk::gdk_pixbuf::Pixbuf::from_file_at_scale(path, 128, 128, true)
                    }
                    LibraryArtwork::Embedded(image) => {
                        let stream =
                            gio::MemoryInputStream::from_bytes(&glib::Bytes::from_owned(image));
                        gtk::gdk_pixbuf::Pixbuf::from_stream_at_scale(
                            &stream,
                            128,
                            128,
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
            if row.item().as_ref() == Some(item.upcast_ref()) {
                if let Ok(Ok(texture)) = loaded {
                    picture.set_paintable(Some(&texture));
                }
            }
        });
    });
    gtk::GridView::builder()
        .model(selection)
        .factory(&factory)
        .min_columns(1)
        .max_columns(8)
        .build()
        .upcast()
}

struct Panel {
    service: Arc<dyn FileControl>,
    albums: bool,
    offset: Cell<usize>,
    generation: Cell<u64>,
    rendered_revision: Cell<Option<u64>>,
    checking_revision: Cell<bool>,
    content: glib::WeakRef<gtk::ScrolledWindow>,
    notice: glib::WeakRef<gtk::Label>,
    search: glib::WeakRef<gtk::SearchEntry>,
}

impl Panel {
    fn notice(&self, message: &str) {
        if let Some(label) = self.notice.upgrade() {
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
    ) {
        if self.generation.get() != generation {
            return;
        }
        let Some(key) = model.model().and_then(|model| group_at(&model, position)) else {
            return;
        };
        let selection = LibrarySelection {
            revision,
            filter: filter.to_owned(),
            key,
        };
        let this = Rc::downgrade(self);
        let service = self.service.clone();
        glib::MainContext::default().spawn_local(async move {
            if let Err(error) = ask(service, FileRequest::LibrarySelect { selection, play }).await {
                if let Some(this) = this
                    .upgrade()
                    .filter(|this| this.generation.get() == generation)
                {
                    this.notice(&error);
                }
            }
        });
    }

    fn update_when_index_changes(self: &Rc<Self>) {
        if self
            .content
            .upgrade()
            .is_none_or(|content| !content.is_mapped())
            || self.rendered_revision.get().is_none()
            || self.checking_revision.replace(true)
        {
            return;
        }
        let weak = Rc::downgrade(self);
        let service = self.service.clone();
        let generation = self.generation.get();
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(service, FileRequest::LibraryRevision).await;
            let Some(this) = weak.upgrade() else {
                return;
            };
            this.checking_revision.set(false);
            if let Ok(FileReply::LibraryRevision(revision)) = reply {
                if this.generation.get() == generation
                    && this.rendered_revision.get() != Some(revision)
                {
                    this.refresh();
                }
            }
        });
    }

    fn refresh(self: &Rc<Self>) {
        let this = self.clone();
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        let filter: String = self
            .search
            .upgrade()
            .map(|entry| entry.text().into())
            .unwrap_or_default();
        let offset = self.offset.get();
        glib::MainContext::default().spawn_local(async move {
            let result = ask(
                this.service.clone(),
                FileRequest::LibraryGroups {
                    albums: this.albums,
                    filter: filter.clone(),
                    offset,
                },
            )
            .await;
            if this.generation.get() != generation {
                return;
            }
            let Some(content) = this.content.upgrade() else {
                return;
            };
            match result {
                Ok(FileReply::LibraryGroups(page)) => {
                    let selection = gtk::SingleSelection::builder()
                        .autoselect(false)
                        .can_unselect(true)
                        .build();
                    let total = page.groups.len();
                    let child = if this.albums {
                        cover_grid(
                            page.groups,
                            &selection,
                            this.service.clone(),
                            page.revision,
                            filter.clone(),
                        )
                    } else {
                        folder_view(page.groups, &selection)
                    };
                    // Selection and activation are bound to the same displayed query.
                    let revision = page.revision;
                    this.rendered_revision.set(Some(revision));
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
                            );
                        }
                    });
                    let weak = Rc::downgrade(&this);
                    let activate = move |position: u32| {
                        if let Some(this) = weak.upgrade() {
                            this.select(generation, revision, &filter, &selection, position, true);
                        }
                    };
                    if let Some(view) = child.downcast_ref::<gtk::GridView>() {
                        view.connect_activate(move |_, position| activate(position));
                    } else if let Some(view) = child.downcast_ref::<gtk::ListView>() {
                        view.connect_activate(move |_, position| activate(position));
                    }
                    content.set_child(Some(&child));
                    this.notice(if total == 0 { "No matching music" } else { "" });
                }
                Err(error) => this.notice(&error),
                _ => {}
            }
        });
    }
}

pub fn panel(
    window: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    albums: bool,
) -> gtk::Box {
    let panel = gtk::Box::new(gtk::Orientation::Vertical, 3);
    panel.set_vexpand(true);
    let tools = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    let search = gtk::SearchEntry::new();
    search.set_placeholder_text(Some("Search library"));
    search.set_width_chars(12);
    search.set_hexpand(true);
    panel.append(&search);
    let add = gtk::Button::with_label("Add folder…");
    let refresh = gtk::Button::from_icon_name("view-refresh-symbolic");
    refresh.set_tooltip_text(Some("Refresh"));
    refresh.update_property(&[gtk::accessible::Property::Label("Refresh")]);
    let prev = gtk::Button::from_icon_name("go-previous-symbolic");
    prev.set_tooltip_text(Some("Previous page"));
    prev.update_property(&[gtk::accessible::Property::Label("Previous page")]);
    let next = gtk::Button::from_icon_name("go-next-symbolic");
    next.set_tooltip_text(Some("Next page"));
    next.update_property(&[gtk::accessible::Property::Label("Next page")]);
    for button in [&add, &refresh, &prev, &next] {
        tools.append(button);
    }
    panel.append(&tools);
    let notice = gtk::Label::builder().xalign(0.0).wrap(true).build();
    panel.append(&notice);
    let view = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hexpand(true)
        .build();
    panel.append(&view);
    let state = Rc::new(Panel {
        service,
        albums,
        offset: Cell::new(0),
        generation: Cell::new(0),
        rendered_revision: Cell::new(None),
        checking_revision: Cell::new(false),
        content: view.downgrade(),
        notice: notice.downgrade(),
        search: search.downgrade(),
    });
    state.refresh();
    let visible = Rc::downgrade(&state);
    glib::timeout_add_local(std::time::Duration::from_secs(1), move || {
        let Some(state) = visible.upgrade() else {
            return glib::ControlFlow::Break;
        };
        state.update_when_index_changes();
        glib::ControlFlow::Continue
    });
    let update = state.clone();
    search.connect_search_changed(move |_| {
        update.offset.set(0);
        update.refresh();
    });
    let update = state.clone();
    refresh.connect_clicked(move |_| {
        let update = update.clone();
        glib::MainContext::default().spawn_local(async move {
            match ask(update.service.clone(), FileRequest::LibraryRescan).await {
                Ok(_) => update.refresh(),
                Err(err) => update.notice(&err),
            }
        });
    });
    let update = state.clone();
    prev.connect_clicked(move |_| {
        update.offset.set(update.offset.get().saturating_sub(PAGE));
        update.refresh();
    });
    let update = state.clone();
    next.connect_clicked(move |_| {
        update.offset.set(update.offset.get().saturating_add(PAGE));
        update.refresh();
    });
    let window = window.downgrade();
    add.connect_clicked(move |_| {
        let Some(window) = window.upgrade() else {
            return;
        };
        let state = state.clone();
        glib::MainContext::default().spawn_local(async move {
            let dialog = gtk::FileDialog::builder()
                .title("Add library folder")
                .modal(true)
                .build();
            let Ok(dir) = dialog.select_folder_future(Some(&window)).await else {
                return;
            };
            let Some(path): Option<PathBuf> = dir.path() else {
                state.notice("Choose a local folder");
                return;
            };
            match ask(state.service.clone(), FileRequest::LibraryAdd(path)).await {
                Ok(_) => {
                    state.offset.set(0);
                    state.refresh();
                }
                Err(err) => state.notice(&err),
            }
        });
    });
    panel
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
}
