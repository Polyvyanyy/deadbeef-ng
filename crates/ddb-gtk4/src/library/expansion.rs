//! In-memory disclosure intent, scoped to exactly one library query.
use super::FolderBinding;
use crate::files::{LibraryPresetKey, LibraryStockScope, LibraryViewPreset};
use std::{cell::RefCell, path::PathBuf, rc::Rc};

const MAX_BRANCHES: usize = 32;
pub(super) const MAX_FOLDER_ROWS: usize = 8_192;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tree {
    Folders(FolderBinding),
    Preset {
        native: LibraryViewPreset,
        stock: Option<LibraryStockScope>,
        custom_shape: Option<(u64, usize)>,
    },
}

#[derive(PartialEq, Eq)]
pub(super) struct Scope {
    pub(super) view: LibraryViewPreset,
    pub(super) filter: String,
    pub(super) page: usize,
    pub(super) tree: Tree,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum Key {
    Folder { root: PathBuf, path: PathBuf },
    Preset(LibraryPresetKey),
}

impl Key {
    fn is_within(&self, other: &Self) -> bool {
        use LibraryPresetKey::{Album, Category, Custom};
        match (self, other) {
            (
                Self::Folder { root, path },
                Self::Folder {
                    root: ancestor_root,
                    path: ancestor_path,
                },
            ) => root == ancestor_root && path.starts_with(ancestor_path),
            (Self::Preset(Album { category, .. }), Self::Preset(Category(ancestor))) => {
                category == ancestor
            }
            (
                Self::Preset(Custom {
                    generation,
                    parts,
                    track: None,
                }),
                Self::Preset(Custom {
                    generation: ancestor_generation,
                    parts: ancestor_parts,
                    track: None,
                }),
            ) => generation == ancestor_generation && parts.starts_with(ancestor_parts),
            _ => self == other,
        }
    }
}

#[derive(Default)]
pub(super) struct Memory(RefCell<Vec<Key>>);

impl Memory {
    pub(super) fn is_empty(&self) -> bool {
        self.0.borrow().is_empty()
    }

    pub(super) fn retains(&self, key: &Key) -> bool {
        self.0.borrow().contains(key)
    }

    pub(super) fn snapshot(&self) -> Vec<Key> {
        self.0.borrow().clone()
    }

    pub(super) fn record(&self, key: Key, open: bool) {
        let mut branches = self.0.borrow_mut();
        if !open {
            branches.retain(|existing| !existing.is_within(&key));
        } else if branches.len() < MAX_BRANCHES && !branches.contains(&key) {
            branches.push(key);
        }
    }
}

/// Only the current scope is remembered. Returning to a prior filter,
/// preset generation, source panel or page cannot reuse its intent.
#[derive(Default)]
pub(super) struct Session {
    scope: Option<Scope>,
    memory: Rc<Memory>,
}

impl Session {
    pub(super) fn bind(&mut self, scope: Option<Scope>) -> Rc<Memory> {
        if scope.is_none() || self.scope != scope {
            self.scope = scope;
            self.memory = Rc::new(Memory::default());
        }
        self.memory.clone()
    }

    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::LibraryCustomFolderScope;

    fn scope(filter: &str, generation: u64, page: usize) -> Scope {
        Scope {
            view: LibraryViewPreset::Custom(7),
            filter: filter.into(),
            page,
            tree: Tree::Folders(FolderBinding::Custom(LibraryCustomFolderScope {
                id: 7,
                generation,
            })),
        }
    }

    fn folder(root: &str, path: &str) -> Key {
        Key::Folder {
            root: root.into(),
            path: path.into(),
        }
    }

    #[test]
    fn expansion_state_is_per_scope_in_memory_and_never_revived_after_switching() {
        let mut session = Session::default();
        let left = folder("/root", "/root/sub");
        let first = session.bind(Some(scope("", 1, 0)));
        first.record(left.clone(), true);
        assert!(session.bind(Some(scope("", 1, 0))).retains(&left));
        assert!(session.bind(Some(scope("filter", 1, 0))).is_empty());
        assert!(session.bind(Some(scope("", 1, 0))).is_empty());
        session
            .bind(Some(scope("", 1, 0)))
            .record(left.clone(), true);
        assert!(session.bind(Some(scope("", 2, 0))).is_empty());
        session.bind(Some(scope("", 2, 0))).record(left, true);
        assert!(session.bind(Some(scope("", 2, 512))).is_empty());
        assert!(Session::default().bind(Some(scope("", 2, 0))).is_empty());
    }

    #[test]
    fn collapse_forgets_only_exact_folder_or_preset_descendants_and_memory_is_bounded() {
        let memory = Memory::default();
        let parent = folder("/one", "/one/artist");
        let child = folder("/one", "/one/artist/album");
        let other = folder("/one", "/one/artist-live");
        let other_root = folder("/one/artist", "/one/artist/album");
        for key in [&parent, &child, &other, &other_root] {
            memory.record(key.clone(), true);
        }
        memory.record(parent.clone(), false);
        assert!(!memory.retains(&parent) && !memory.retains(&child));
        assert!(memory.retains(&other) && memory.retains(&other_root));

        let custom = |parts, generation| {
            Key::Preset(LibraryPresetKey::Custom {
                generation,
                parts,
                track: None,
            })
        };
        let a = custom(vec![None], 2);
        let ab = custom(vec![None, Some("album".into())], 2);
        let same_other_gen = custom(vec![None, Some("album".into())], 3);
        for key in [&a, &ab, &same_other_gen] {
            memory.record(key.clone(), true);
        }
        memory.record(a.clone(), false);
        assert!(!memory.retains(&a) && !memory.retains(&ab) && memory.retains(&same_other_gen));

        for n in 0..MAX_BRANCHES * 2 {
            memory.record(folder("/another", &format!("/another/{n}")), true);
        }
        assert_eq!(memory.0.borrow().len(), MAX_BRANCHES);
    }
}

/// Durable, unfiltered folder disclosure. Saved paths never replace the
/// scope-local model for custom views, searches or selected library rows.
#[derive(Default)]
pub(super) struct Durable {
    paths: RefCell<Vec<PathBuf>>,
    requested: std::cell::Cell<bool>,
    pending: RefCell<Vec<(PathBuf, bool)>>,
    ready: std::cell::Cell<bool>,
    revision: std::cell::Cell<u64>,
    saving: std::cell::Cell<bool>,
}

impl Durable {
    pub fn is_empty(&self) -> bool {
        self.paths.borrow().is_empty()
    }

    pub fn contains(&self, path: &std::path::Path) -> bool {
        self.paths
            .borrow()
            .iter()
            .any(|expanded| expanded.starts_with(path))
    }

    pub fn load(
        self: &Rc<Self>,
        service: std::sync::Arc<dyn crate::files::FileControl>,
        on_ready: impl FnOnce() + 'static,
    ) {
        use crate::files::{BatchThreeReply, BatchThreeRequest};
        if self.requested.replace(true) {
            return;
        }
        let cache = self.clone();
        gtk::glib::spawn_future_local(async move {
            match crate::batch_three_ui::ask(
                service.clone(),
                BatchThreeRequest::LoadLibraryExpansion,
            )
            .await
            {
                Ok(BatchThreeReply::LibraryExpansion(paths)) => {
                    cache.paths.replace(paths.into_iter().take(256).collect());
                    cache.ready.set(true);
                    let pending = cache.pending.take();
                    for (path, open) in pending {
                        cache.record(service.clone(), path, open);
                    }
                    on_ready();
                }
                _ => {
                    cache.requested.set(false);
                    cache.pending.borrow_mut().clear();
                }
            }
        });
    }

    pub fn record(
        self: &Rc<Self>,
        service: std::sync::Arc<dyn crate::files::FileControl>,
        path: PathBuf,
        open: bool,
    ) {
        if !path.is_absolute() {
            return;
        }
        if !self.ready.get() {
            let mut pending = self.pending.borrow_mut();
            if pending.len() < 256 {
                pending.push((path, open));
            }
            return;
        }
        let changed = {
            let mut paths = self.paths.borrow_mut();
            if open && !paths.contains(&path) && paths.len() < 256 {
                paths.push(path);
                true
            } else if !open {
                let size = paths.len();
                paths.retain(|item| !item.starts_with(&path));
                paths.len() != size
            } else {
                false
            }
        };
        if !changed {
            return;
        }
        let generation = self.revision.get().wrapping_add(1);
        self.revision.set(generation);
        let cache = self.clone();
        gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(130), move || {
            if cache.revision.get() == generation {
                cache.save(service);
            }
        });
    }

    fn save(self: &Rc<Self>, service: std::sync::Arc<dyn crate::files::FileControl>) {
        use crate::files::{BatchThreeReply, BatchThreeRequest};
        if self.saving.replace(true) {
            return;
        }
        let generation = self.revision.get();
        let paths = self.paths.borrow().clone();
        let cache = self.clone();
        gtk::glib::spawn_future_local(async move {
            let reply = crate::batch_three_ui::ask(
                service.clone(),
                BatchThreeRequest::SaveLibraryExpansion(paths),
            )
            .await;
            cache.saving.set(false);
            if cache.revision.get() != generation {
                cache.save(service);
            } else if let Ok(BatchThreeReply::LibraryExpansion(paths)) = reply {
                cache.paths.replace(paths);
            }
        });
    }
}
