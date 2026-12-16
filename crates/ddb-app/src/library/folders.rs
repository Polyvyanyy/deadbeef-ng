//! Bounded pages of indexed tracks directly in an expanded folder.
use super::{lock, presets, MediaLibrary, PAGE};
use ddb_core::tf::{Context, Program};
use ddb_gtk4::files::LibraryFolderTrack;
use ddb_medialib::{Group, GroupKey, Library, Query, Root};
use ddb_plugin_api::{Track, TrackKey};
use std::{
    cmp::Ordering,
    io,
    path::{Component, Path, PathBuf},
    sync::{Arc, OnceLock, Weak},
};

const MAX_FORMATTED_ROWS: usize = 100_000;
const MAX_FORMATTED_BYTES: usize = 64 * 1024 * 1024;

pub(super) struct FolderCache {
    index: Weak<Library>,
    filter: String,
    query: Arc<Query>,
    formatted: Option<FormattedFolder>,
}

struct FormattedFolder {
    path: PathBuf,
    levels: Vec<String>,
    rows: Arc<[OrderedLeaf]>,
}

struct OrderedLeaf {
    track: Arc<Track>,
    label: String,
}

/// Folder recipes do not turn rendered text into paths or grouping keys.
/// Their last TF level labels a leaf, while the ordered levels together
/// determine order inside each already indexed directory.
pub(super) struct FolderFormat {
    levels: Vec<String>,
    sort: Program,
    leaf: Program,
}

impl FolderFormat {
    pub(super) fn compile(levels: &[String], default_leaf: &str) -> io::Result<Self> {
        let leaf = Program::compile(levels.last().map_or(default_leaf, String::as_str))?;
        let sort = if levels.is_empty() {
            leaf.clone()
        } else {
            // Compile the combined sort program, not each evaluated column
            // independently: local TF variables can cross sort levels.
            Program::compile(&levels.join("'/'"))?
        };
        Ok(Self {
            levels: levels.to_vec(),
            sort,
            leaf,
        })
    }

    fn sorted(
        &self,
        tracks: &[Arc<Track>],
        budget: &mut FolderBudget,
    ) -> io::Result<Vec<OrderedLeaf>> {
        budget.reserve_rows(tracks.len())?;
        let mut rows = tracks
            .iter()
            .map(|track| {
                let sort = self
                    .sort
                    .render(&Context {
                        track: Some(track),
                        sortable_track_number: true,
                        ..Context::default()
                    })?
                    .text
                    .to_lowercase();
                let label = self
                    .leaf
                    .render(&Context {
                        track: Some(track),
                        ..Context::default()
                    })?
                    .text;
                budget.reserve_strings(sort.len().saturating_add(label.len()))?;
                Ok((
                    sort,
                    OrderedLeaf {
                        track: track.clone(),
                        label,
                    },
                ))
            })
            .collect::<io::Result<Vec<_>>>()?;
        if self.levels.is_empty() {
            rows.sort_by(|a, b| leading_number_order(&a.0, &b.0));
        } else {
            rows.sort_by(|a, b| a.0.cmp(&b.0));
        }
        Ok(rows.into_iter().map(|(_, row)| row).collect())
    }
}

#[derive(Default)]
struct FolderBudget {
    rows: usize,
    bytes: usize,
}

impl FolderBudget {
    fn reserve_rows(&mut self, amount: usize) -> io::Result<()> {
        self.rows = self.rows.saturating_add(amount);
        if self.rows > MAX_FORMATTED_ROWS {
            return Err(io::Error::other(
                "Folder formatting exceeds the track limit",
            ));
        }
        Ok(())
    }

    fn reserve_strings(&mut self, amount: usize) -> io::Result<()> {
        self.bytes = self.bytes.saturating_add(amount);
        if self.bytes > MAX_FORMATTED_BYTES {
            return Err(io::Error::other("Folder formatting exceeds the text limit"));
        }
        Ok(())
    }
}

fn leading_number_order(a: &str, b: &str) -> Ordering {
    fn parts(s: &str) -> Option<(&str, &str)> {
        let digits = s.bytes().take_while(u8::is_ascii_digit).count();
        (digits != 0).then(|| (s[..digits].trim_start_matches('0'), &s[digits..]))
    }
    match (parts(a), parts(b)) {
        (Some((a_n, a_suffix)), Some((b_n, b_suffix))) => a_n
            .len()
            .cmp(&b_n.len())
            .then_with(|| a_n.cmp(b_n))
            .then_with(|| a_suffix.cmp(b_suffix)),
        _ => a.cmp(b),
    }
}

#[derive(Clone, Copy)]
pub(super) struct FolderPath<'a> {
    pub(super) root: &'a Path,
    pub(super) path: &'a Path,
    pub(super) filter: &'a str,
}

/// A request is scoped to the root under which this path was displayed (the
/// longest matching root if configured folders are nested). It never opens a
/// path or traverses the filesystem.
fn validate_scope(roots: &[Root], root: &Path, path: &Path, filter: &str) -> io::Result<()> {
    if filter.len() > 2048 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Library filter exceeds 2048 bytes",
        ));
    }
    let owner = folder_owner(roots, path);
    if !path.is_absolute()
        || path.components().any(|part| part == Component::ParentDir)
        || owner.is_none_or(|entry| entry.path != root)
    {
        return Err(io::Error::other(
            "This library folder is no longer configured.",
        ));
    }
    Ok(())
}

fn folder_owner<'a>(roots: &'a [Root], path: &Path) -> Option<&'a Root> {
    roots
        .iter()
        .filter(|entry| path.starts_with(&entry.path))
        .max_by_key(|entry| entry.path.components().count())
}

fn folder_label(track: &Track) -> String {
    static PREFIX: OnceLock<Option<Program>> = OnceLock::new();
    let prefix = PREFIX
        .get_or_init(|| Program::compile("[%album artist% - ][%album% - ]").ok())
        .as_ref()
        .and_then(|program| {
            program
                .render(&Context {
                    track: Some(track),
                    ..Context::default()
                })
                .ok()
        })
        .map(|display| display.text)
        .unwrap_or_default();
    prefix + &presets::track_label(track)
}

impl MediaLibrary {
    pub(super) fn folder_query(&self, index: &Arc<Library>, filter: &str) -> Arc<Query> {
        let weak = Arc::downgrade(index);
        if let Some(cached) = lock(&self.folder_query)
            .as_ref()
            .filter(|cached| cached.filter == filter && Weak::ptr_eq(&weak, &cached.index))
        {
            return cached.query.clone();
        }
        let query = Arc::new(index.query(Group::Folder, filter));
        // Cache only the pinned index/filter. Holding an old result does not
        // keep its index alive or publish it for a new revision.
        *lock(&self.folder_query) = Some(FolderCache {
            index: weak,
            filter: filter.into(),
            query: query.clone(),
            formatted: None,
        });
        query
    }

    pub(crate) fn folder_tracks(
        &self,
        root: &Path,
        path: &Path,
        filter: &str,
        revision: u64,
        offset: usize,
    ) -> io::Result<(u64, Vec<LibraryFolderTrack>)> {
        let index = self.index();
        if index.revision() != revision {
            return Ok((index.revision(), Vec::new()));
        }
        validate_scope(&lock(&self.roots), root, path, filter)?;
        let query = self.folder_query(&index, filter);
        let tracks = query
            .group_tracks(&GroupKey::Folder(path.to_owned()))
            .iter()
            .skip(offset)
            .take(PAGE)
            .map(|track| LibraryFolderTrack {
                key: track.key.clone(),
                title: folder_label(track),
            })
            .collect();
        let roots = lock(&self.roots);
        validate_scope(&roots, root, path, filter)?;
        self.with_current_index(&index, || Ok((revision, tracks)))
    }

    pub(super) fn with_folder_scope<T>(
        &self,
        folder: FolderPath<'_>,
        run: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        let roots = lock(&self.roots);
        validate_scope(&roots, folder.root, folder.path, folder.filter)?;
        run()
    }

    pub(super) fn formatted_folder_tracks(
        &self,
        index: &Arc<Library>,
        folder: FolderPath<'_>,
        format: &FolderFormat,
        offset: usize,
    ) -> io::Result<Vec<LibraryFolderTrack>> {
        validate_scope(&lock(&self.roots), folder.root, folder.path, folder.filter)?;
        let query = self.folder_query(index, folder.filter);
        let rows = self.formatted_folder_rows(&query, folder.path, format)?;
        Ok(rows
            .iter()
            .skip(offset)
            .take(PAGE)
            .map(|row| LibraryFolderTrack {
                key: row.track.key.clone(),
                title: row.label.clone(),
            })
            .collect())
    }

    fn formatted_folder_rows(
        &self,
        query: &Arc<Query>,
        path: &Path,
        format: &FolderFormat,
    ) -> io::Result<Arc<[OrderedLeaf]>> {
        if let Some(rows) = lock(&self.folder_query)
            .as_ref()
            .filter(|entry| Arc::ptr_eq(&entry.query, query))
            .and_then(|entry| entry.formatted.as_ref())
            .filter(|entry| entry.path == path && entry.levels == format.levels)
            .map(|entry| entry.rows.clone())
        {
            return Ok(rows);
        }
        let rows: Arc<[_]> = format
            .sorted(
                query.group_tracks(&GroupKey::Folder(path.to_owned())),
                &mut FolderBudget::default(),
            )?
            .into();
        if let Some(entry) = lock(&self.folder_query)
            .as_mut()
            .filter(|entry| Arc::ptr_eq(&entry.query, query))
        {
            entry.formatted = Some(FormattedFolder {
                path: path.to_owned(),
                levels: format.levels.clone(),
                rows: rows.clone(),
            });
        }
        Ok(rows)
    }

    pub(super) fn select_formatted_leaf(
        &self,
        index: &Arc<Library>,
        folder: FolderPath<'_>,
        format: &FolderFormat,
        key: &TrackKey,
    ) -> io::Result<Vec<Arc<Track>>> {
        validate_scope(&lock(&self.roots), folder.root, folder.path, folder.filter)?;
        let query = self.folder_query(index, folder.filter);
        self.formatted_folder_rows(&query, folder.path, format)?
            .iter()
            .find(|row| row.track.key == *key)
            .map(|row| vec![row.track.clone()])
            .ok_or_else(|| io::Error::other("This track is not in the filtered folder"))
    }

    pub(super) fn select_formatted_folder(
        &self,
        index: &Arc<Library>,
        folder: FolderPath<'_>,
        format: &FolderFormat,
    ) -> io::Result<Vec<Arc<Track>>> {
        let roots = lock(&self.roots).clone();
        validate_scope(&roots, folder.root, folder.path, folder.filter)?;
        let query = self.folder_query(index, folder.filter);
        let mut budget = FolderBudget::default();
        let mut tracks = Vec::new();
        for (key, _) in query.groups(0, usize::MAX) {
            let GroupKey::Folder(path) = key else {
                continue;
            };
            if !path.starts_with(folder.path)
                || folder_owner(&roots, path).is_none_or(|owner| owner.path != folder.root)
            {
                continue;
            }
            tracks.extend(
                format
                    .sorted(query.group_tracks(key), &mut budget)?
                    .into_iter()
                    .map(|row| row.track),
            );
        }
        Ok(tracks)
    }

    pub(super) fn select_folder_track(
        &self,
        index: &Arc<Library>,
        root: &Path,
        path: &Path,
        filter: &str,
        track: &TrackKey,
    ) -> io::Result<Vec<Arc<Track>>> {
        validate_scope(&lock(&self.roots), root, path, filter)?;
        let query = self.folder_query(index, filter);
        let selected = query
            .group_tracks(&GroupKey::Folder(path.to_owned()))
            .iter()
            .find(|entry| entry.key == *track)
            .map(|entry| vec![entry.clone()])
            .unwrap_or_default();
        validate_scope(&lock(&self.roots), root, path, filter)?;
        Ok(selected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_core::{config::Paths, Control, Player};
    use ddb_gtk4::files::{
        LibraryCustomEdit, LibraryCustomFolderScope, LibraryCustomTree, LibraryGroupKey,
        LibrarySelection, LibraryStockEdit, LibraryStockScope, LibraryStockTree, LibraryViewPreset,
    };
    use ddb_plugin_api::TrackRange;
    use std::sync::{atomic::AtomicU64, Mutex};

    #[test]
    fn folder_leaves_page_and_select_exact_filtered_ranges() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let root = scratch.path().join("music");
        let folder = root.join("current");
        let child = folder.join("child");
        std::fs::create_dir_all(&child)?;
        let source = folder.join("album.flac");
        std::fs::write(&source, [])?;
        std::fs::write(child.join("other.flac"), [])?;
        let roots = vec![Root {
            path: root.clone(),
            follow_links: false,
        }];
        let mut index = Library::default();
        index.refresh(&roots, &|path| {
            let uri = path
                .to_str()
                .ok_or_else(|| io::Error::other("non-UTF-8 fixture"))?;
            let track = ddb_playlist::uri_track(uri);
            if path != source {
                return Ok(vec![track]);
            }
            Ok((0..2)
                .map(|row| {
                    let mut track = track.clone();
                    track.key.range = TrackRange {
                        start: row * 100,
                        end: Some((row + 1) * 100),
                    };
                    track
                        .tags
                        .insert("title".into(), vec!["Shared caption".into()]);
                    track.tags.insert(
                        "track".into(),
                        vec![if row == 0 { "10".into() } else { "2".into() }],
                    );
                    track
                })
                .collect())
        });
        let revision = index.revision();
        let library = MediaLibrary {
            paths: Paths {
                preferences: scratch.path().join("preferences.json"),
                session: scratch.path().join("session.json"),
            },
            roots: Mutex::new(roots),
            index: Mutex::new(Arc::new(index)),
            scanning: Mutex::new(()),
            roots_revision: AtomicU64::new(0),
            selection: Mutex::new(None),
            drafts: Mutex::default(),
            preset_query: Mutex::default(),
            folder_query: Mutex::default(),
            custom_access: Mutex::default(),
            custom_query: Mutex::default(),
        };
        let filter = "shared caption";
        let (_, tracks) = library.folder_tracks(&root, &folder, "", revision, 0)?;
        assert_eq!(tracks.len(), 2, "direct tracks only");
        assert_eq!(tracks[0].title, "10. Shared caption");
        assert_eq!(tracks[1].title, "2. Shared caption");
        assert_ne!(tracks[0].key, tracks[1].key);
        let (_, more) = library.folder_tracks(&root, &folder, filter, revision, 1)?;
        assert_eq!(more, tracks[1..]);
        assert!(library
            .folder_tracks(&root, &folder, "not a match", revision, 0)?
            .1
            .is_empty());
        assert_eq!(
            library.folder_tracks(&root, &folder, "", revision.wrapping_add(1), 0)?,
            (revision, Vec::new())
        );
        assert!(library
            .folder_tracks(&root, &folder.join("../elsewhere"), "", revision, 0)
            .is_err());

        let player = Player::new();
        let mut selection = LibrarySelection {
            key: LibraryGroupKey::FolderTrack {
                root: root.clone(),
                path: folder.clone(),
                track: tracks[1].key.clone(),
            },
            filter: "not a match".into(),
            revision,
        };
        assert!(library.select(&player, selection.clone(), false).is_err());
        assert_eq!(player.snapshot().tabs.len(), 1);
        selection.filter = filter.into();
        library.select(&player, selection, false)?;
        let state = player.snapshot();
        assert_eq!(state.tabs[1].entries.len(), 1);
        assert_eq!(state.tabs[1].entries[0].track.key, tracks[1].key);
        assert!(state.playing.is_none());
        assert!(state.queue.is_empty());

        let view = LibraryViewPreset::Folders;
        let stock_before = LibraryStockScope {
            view,
            generation: 1,
        };
        let catalog = library.edit_stock_catalog(
            1,
            LibraryStockEdit::Replace {
                view,
                generation: 1,
                name: "Folders".into(),
                expressions: vec![
                    "%folder_tree%".into(),
                    "%tracknumber%".into(),
                    "%title%".into(),
                ],
            },
        )?;
        let row = catalog.rows.iter().find(|row| row.view == view).unwrap();
        assert_eq!(row.tree, LibraryStockTree::FolderTree);
        let scope = LibraryStockScope {
            view,
            generation: row.generation,
        };
        assert!(library
            .stock_folder_tracks(stock_before, &root, &folder, filter, revision, 0)
            .is_err());
        let edited = library
            .stock_folder_tracks(scope, &root, &folder, filter, revision, 0)?
            .1;
        assert_eq!(edited.len(), 2);
        assert_eq!(edited[0].key.range.start, 100);
        assert_eq!(edited[1].key.range.start, 0);
        assert!(edited.iter().all(|row| row.title == "Shared caption"));
        assert_eq!(
            library
                .stock_folder_tracks(scope, &root, &folder, filter, revision, 1)?
                .1,
            edited[1..],
        );
        assert!(library
            .stock_folder_tracks(scope, &root, &folder, "missing", revision, 0)?
            .1
            .is_empty());

        let mut edited_selection = LibrarySelection {
            revision,
            filter: filter.into(),
            key: LibraryGroupKey::Stock {
                scope,
                node: Box::new(LibraryGroupKey::Folder {
                    root: root.clone(),
                    path: folder.clone(),
                }),
            },
        };
        library.select(&player, edited_selection.clone(), false)?;
        let state = player.snapshot();
        assert_eq!(
            state.tabs[1]
                .entries
                .iter()
                .map(|entry| &entry.track.key)
                .collect::<Vec<_>>(),
            [&edited[0].key, &edited[1].key]
        );
        assert!(state.playing.is_none());
        assert!(state.queue.is_empty());

        edited_selection.key = LibraryGroupKey::Stock {
            scope,
            node: Box::new(LibraryGroupKey::FolderTrack {
                root: root.clone(),
                path: folder.clone(),
                track: edited[1].key.clone(),
            }),
        };
        library.select(&player, edited_selection.clone(), false)?;
        assert_eq!(
            player.snapshot().tabs[1].entries[0].track.key,
            edited[1].key
        );

        library.edit_stock_catalog(
            catalog.revision,
            LibraryStockEdit::Duplicate {
                view,
                generation: scope.generation,
                name: "Edited folders duplicate".into(),
            },
        )?;
        let duplicate = library.custom_presets()?.remove(0);
        assert_eq!(duplicate.tree, LibraryCustomTree::FolderTree);
        let duplicate_scope = LibraryCustomFolderScope {
            id: duplicate.id,
            generation: duplicate.generation,
        };
        assert_eq!(
            library
                .custom_folder_tracks(duplicate_scope, &root, &folder, filter, revision, 0)?
                .1,
            edited,
        );
        assert_eq!(
            library
                .custom_folder_tracks(duplicate_scope, &root, &folder, filter, revision, 1)?
                .1,
            edited[1..],
        );
        let duplicate_selection = LibrarySelection {
            revision,
            filter: filter.into(),
            key: LibraryGroupKey::CustomFolder {
                scope: duplicate_scope,
                node: Box::new(LibraryGroupKey::FolderTrack {
                    root: root.clone(),
                    path: folder.clone(),
                    track: edited[0].key.clone(),
                }),
            },
        };
        library.select(&player, duplicate_selection.clone(), false)?;
        assert_eq!(
            player.snapshot().tabs[1].entries[0].track.key,
            edited[0].key
        );

        let catalog = library.edit_stock_catalog(
            catalog.revision,
            LibraryStockEdit::RestoreDefault {
                view,
                generation: scope.generation,
            },
        )?;
        let restored = catalog.rows.iter().find(|row| row.view == view).unwrap();
        assert_eq!(restored.tree, LibraryStockTree::Native(view));
        assert_ne!(restored.generation, scope.generation);
        assert!(library.select(&player, edited_selection, true).is_err());
        assert!(player.snapshot().playing.is_none());
        let fresh_scope = LibraryStockScope {
            view,
            generation: restored.generation,
        };
        let default = library
            .stock_folder_tracks(fresh_scope, &root, &folder, filter, revision, 0)?
            .1;
        assert_eq!(default, tracks);

        // Stock Restore must not change either the typed snapshot or page
        // ordering of the independent structural copy.
        assert_eq!(
            library
                .custom_folder_tracks(duplicate_scope, &root, &folder, filter, revision, 0)?
                .1,
            edited,
        );
        library.edit_custom_presets(LibraryCustomEdit::Replace {
            id: duplicate.id,
            generation: duplicate.generation,
            name: "Renamed folder copy".into(),
            expressions: duplicate.expressions,
        })?;
        let mut stale = duplicate_selection;
        stale.filter = "missing".into();
        assert!(library.select(&player, stale.clone(), true).is_err());
        stale.filter = filter.into();
        assert!(library.select(&player, stale, true).is_err());
        assert!(player.snapshot().playing.is_none());

        library.edit_stock_catalog(
            catalog.revision,
            LibraryStockEdit::Duplicate {
                view,
                generation: restored.generation,
                name: "Native folder duplicate".into(),
            },
        )?;
        let native = library.custom_presets()?.remove(1);
        assert_eq!(native.tree, LibraryCustomTree::FolderTree);
        assert_eq!(
            library
                .custom_folder_tracks(
                    LibraryCustomFolderScope {
                        id: native.id,
                        generation: native.generation
                    },
                    &root,
                    &folder,
                    filter,
                    revision,
                    0,
                )?
                .1,
            default,
        );
        Ok(())
    }

    #[test]
    fn marker_only_keeps_the_default_leaf_and_combined_levels_share_tf_variables() -> io::Result<()>
    {
        let make = |track: &str, number: &str| {
            let mut item = ddb_playlist::uri_track(track);
            item.tags.insert("track".into(), vec![number.into()]);
            Arc::new(item)
        };
        let first = make("a.flac", "10");
        let second = make("b.flac", "2");
        let tracks = [first, second];
        let format = FolderFormat::compile(&[], "[%tracknumber%. ]%title%")?;
        let rows = format.sorted(&tracks, &mut FolderBudget::default())?;
        assert_eq!(rows[0].track.key, tracks[1].key);
        assert_eq!(rows[0].label, "02. b");
        let format = FolderFormat::compile(
            &[
                "$puts(ordinal,%tracknumber%)".into(),
                "$get(ordinal)".into(),
                "%title%".into(),
            ],
            "%title%",
        )?;
        let rows = format.sorted(&tracks, &mut FolderBudget::default())?;
        assert_eq!(rows[0].track.key, tracks[1].key);
        assert_eq!(rows[0].label, "b");
        Ok(())
    }
}
