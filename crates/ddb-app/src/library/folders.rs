//! Bounded pages of indexed tracks directly in an expanded folder.
use super::{lock, presets, MediaLibrary, PAGE};
use ddb_core::tf::{Context, Program};
use ddb_gtk4::files::LibraryFolderTrack;
use ddb_medialib::{Group, GroupKey, Library, Query, Root};
use ddb_plugin_api::{Track, TrackKey};
use std::{
    io,
    path::{Component, Path},
    sync::{Arc, OnceLock, Weak},
};

pub(super) struct FolderCache {
    index: Weak<Library>,
    filter: String,
    query: Arc<Query>,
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
    let owner = roots
        .iter()
        .filter(|entry| path.starts_with(&entry.path))
        .max_by_key(|entry| entry.path.components().count());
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
    use ddb_gtk4::files::{LibraryGroupKey, LibrarySelection};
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
        assert_eq!(tracks[0].title, tracks[1].title);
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
                path: folder,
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
        Ok(())
    }
}
