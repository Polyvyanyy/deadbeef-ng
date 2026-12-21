use super::*;
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

#[derive(Clone, Debug, PartialEq, Eq)]
enum BranchRead {
    Folder {
        revision: u64,
        path: PathBuf,
        scope: LibraryStockScope,
    },
    Preset {
        revision: u64,
        parent: Option<LibraryPresetKey>,
        filter: String,
    },
}

struct Probe {
    revision: AtomicU64,
    reads: Mutex<Vec<BranchRead>>,
    selects: AtomicU64,
}

fn root() -> PathBuf {
    PathBuf::from("/synthetic/music")
}

fn album(disc: &str) -> LibraryPresetKey {
    LibraryPresetKey::Album {
        category: Some("Aster".into()),
        artist: Some("Aster".into()),
        title: Some("Live".into()),
        disc: Some(disc.into()),
    }
}

fn preset_nodes(parent: Option<LibraryPresetKey>) -> Vec<LibraryPresetNode> {
    let list = match parent {
        None => vec![LibraryPresetKey::Category(Some("Aster".into()))],
        Some(LibraryPresetKey::Category(_)) => vec![album("1"), album("2")],
        _ => Vec::new(),
    };
    list.into_iter()
        .map(|key| LibraryPresetNode {
            key,
            title: "Repeated visible caption".into(),
            track_count: 1,
            expandable: true,
        })
        .collect()
}

impl FileControl for Probe {
    fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
        let current = self.revision.load(Ordering::Relaxed);
        Ok(match request {
            FileRequest::LibraryCustomPresets => FileReply::LibraryCustomPresets(Vec::new()),
            FileRequest::LibraryStockCatalog => {
                FileReply::LibraryStockCatalog(LibraryStockCatalog {
                    revision: 1,
                    rows: PRESETS
                        .iter()
                        .map(|&(name, view)| LibraryStockPreset {
                            view,
                            generation: 1,
                            name: name.into(),
                            visible: true,
                            expressions: if view == LibraryViewPreset::Folders {
                                vec!["%folder_tree%".into(), "%title%".into()]
                            } else {
                                vec!["%album%".into(), "%title%".into()]
                            },
                            tree: LibraryStockTree::Native(view),
                        })
                        .collect(),
                })
            }
            FileRequest::LibraryPresetViewLoad => {
                FileReply::LibraryPresetView(LibraryViewPreset::Folders)
            }
            FileRequest::LibraryPresetViewSave(view) => FileReply::LibraryPresetView(view),
            FileRequest::LibraryRuntimeStatus => {
                FileReply::LibraryRuntimeStatus(LibraryRuntimeStatus {
                    generation: 1,
                    mode: LibraryRuntimeMode::Ready,
                    revision: Some(current),
                    progress: None,
                })
            }
            FileRequest::LibraryGroups {
                albums: false,
                offset: 0,
                ..
            } => {
                let root = root();
                FileReply::LibraryGroups(crate::files::LibraryPage {
                    revision: current,
                    groups: vec![LibraryGroup {
                        key: LibraryGroupKey::Folder {
                            root: root.clone(),
                            path: root.join("Aster").join("Live"),
                        },
                        track_count: 1,
                        artwork: None,
                    }],
                    has_more: false,
                })
            }
            FileRequest::LibraryStockFolderTracks {
                scope,
                path,
                revision,
                offset,
                ..
            } => {
                assert_eq!(offset, 0);
                self.reads.lock().unwrap().push(BranchRead::Folder {
                    revision,
                    path,
                    scope,
                });
                FileReply::LibraryFolderTracks {
                    revision: current,
                    tracks: Vec::new(),
                }
            }
            FileRequest::LibraryStockChildren {
                scope,
                filter,
                parent,
                revision,
                offset,
                ..
            } => {
                assert_eq!(offset, 0);
                assert_eq!(scope.view, LibraryViewPreset::Artists);
                assert_eq!(scope.generation, 1);
                self.reads.lock().unwrap().push(BranchRead::Preset {
                    revision: revision.unwrap_or(current),
                    parent: parent.clone(),
                    filter,
                });
                FileReply::LibraryPresetChildren {
                    revision: current,
                    nodes: preset_nodes(parent),
                }
            }
            FileRequest::LibrarySelect { .. } => {
                self.selects.fetch_add(1, Ordering::Relaxed);
                FileReply::Done
            }
            _ => return Err(format!("Unexpected request: {request:?}")),
        })
    }
}

fn preset_key(row: &gtk::TreeListRow) -> Option<LibraryPresetKey> {
    let item = row.item().and_downcast::<glib::BoxedAnyObject>()?;
    let value = item.borrow::<PresetRow>();
    match &*value {
        PresetRow::Node(node, _) => Some(node.key.clone()),
        _ => None,
    }
}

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
        assert!(Instant::now() < end, "library expansion did not settle");
        std::thread::sleep(Duration::from_millis(3));
    }
}

#[test]
fn same_scope_revision_rebuild_restores_exact_scoped_expanded_branches_without_selecting() {
    if std::env::var("DDB_TEST_LIBRARY_EXPANSION_GTK").as_deref() != Ok("1") {
        return;
    }
    gtk::init().unwrap();
    let probe = Arc::new(Probe {
        revision: AtomicU64::new(70),
        reads: Mutex::default(),
        selects: AtomicU64::new(0),
    });
    let window = gtk::ApplicationWindow::builder()
        .default_width(550)
        .default_height(520)
        .build();
    let body = panel(&window, probe.clone(), false);
    window.set_child(Some(&body));
    window.present();
    let search = body
        .first_child()
        .and_downcast::<gtk::SearchEntry>()
        .unwrap();
    let picker = search
        .next_sibling()
        .and_downcast::<gtk::DropDown>()
        .unwrap();
    let content = body
        .last_child()
        .and_downcast::<gtk::ScrolledWindow>()
        .unwrap();
    let tree = || {
        content
            .child()
            .and_downcast::<gtk::ListView>()?
            .model()
            .and_downcast::<gtk::SingleSelection>()?
            .model()
            .and_downcast::<gtk::TreeListModel>()
    };
    let folder_query = |path: PathBuf, revision| BranchRead::Folder {
        revision,
        path,
        scope: LibraryStockScope {
            view: LibraryViewPreset::Folders,
            generation: 1,
        },
    };
    let has = |wanted: &BranchRead| probe.reads.lock().unwrap().contains(wanted);

    settle(|| picker.is_sensitive() && tree().is_some_and(|model| model.n_items() == 1));
    let docked = Instant::now() + Duration::from_millis(230);
    settle(|| Instant::now() >= docked);
    let folders = tree().unwrap();
    folders.child_row(0).unwrap().set_expanded(true);
    settle(|| has(&folder_query(root(), 70)));
    let artist = folders.child_row(0).unwrap().child_row(0).unwrap();
    artist.set_expanded(true);
    settle(|| has(&folder_query(root().join("Aster"), 70)));
    probe.revision.store(71, Ordering::Relaxed);
    settle(|| has(&folder_query(root().join("Aster"), 71)));
    let fresh = tree().unwrap();
    assert_ne!(fresh, folders);
    let restored_root = fresh.child_row(0).unwrap();
    assert!(restored_root.is_expanded());
    assert!(restored_root.child_row(0).unwrap().is_expanded());
    assert!(!has(&folder_query(root().join("Aster").join("Live"), 71)));

    picker.set_selected(1);
    let root_request = |revision, filter: &str| BranchRead::Preset {
        revision,
        parent: None,
        filter: filter.to_owned(),
    };
    let album_request = |revision| BranchRead::Preset {
        revision,
        parent: Some(album("2")),
        filter: String::new(),
    };
    let category_key = LibraryPresetKey::Category(Some("Aster".into()));
    let has_category = |model: &gtk::TreeListModel| {
        model.n_items() == 1
            && model.child_row(0).as_ref().and_then(preset_key).as_ref() == Some(&category_key)
    };
    // The worker records a request before its reply reaches the GTK model.
    // Both the Loading placeholder and a real category are a one-row root.
    // Never send the expansion to a transient, nonexpandable message.
    settle(|| has(&root_request(71, "")) && tree().is_some_and(|t| t != fresh && has_category(&t)));
    let presets = tree().unwrap();
    let category = presets.child_row(0).unwrap();
    assert!(!category.is_expanded());
    category.set_expanded(true);
    settle(|| category.child_row(1).as_ref().and_then(preset_key).as_ref() == Some(&album("2")));
    category.child_row(1).unwrap().set_expanded(true);
    settle(|| has(&album_request(71)));

    probe.revision.store(72, Ordering::Relaxed);
    settle(|| has(&album_request(72)));
    let rebuilt = tree().unwrap();
    assert_ne!(rebuilt, presets);
    let category = rebuilt.child_row(0).unwrap();
    assert!(category.is_expanded());
    assert!(category.child_row(1).unwrap().is_expanded());
    assert!(!category.child_row(0).unwrap().is_expanded());

    search.set_text("changed");
    settle(|| {
        has(&root_request(72, "changed"))
            && tree().is_some_and(|t| t != rebuilt && has_category(&t))
    });
    let filtered = tree().unwrap();
    assert!(!filtered.child_row(0).unwrap().is_expanded());
    search.set_text("");
    settle(|| tree().is_some_and(|t| t != filtered && has_category(&t)));
    assert!(!tree().unwrap().child_row(0).unwrap().is_expanded());
    assert_eq!(probe.selects.load(Ordering::Relaxed), 0);
    window.close();
}
