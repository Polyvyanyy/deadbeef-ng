//! Own the local library state and its background scans.
use crate::playback;
use ddb_core::{
    config::{Paths, Preferences},
    Command, Control, Player,
};
use ddb_gtk4::files::{LibraryGroup, LibraryGroupKey, LibraryPage, LibrarySelection};
use ddb_medialib::{AlbumKey, Group, GroupKey, Library, Root};
use ddb_plugin_api::PlaylistId;
use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

const SELECTION: &str = "Media Library Selection";
const PAGE: usize = 512;

pub struct MediaLibrary {
    paths: Paths,
    roots: Mutex<Vec<Root>>,
    index: Mutex<Arc<Library>>,
    scanning: Mutex<()>,
    roots_revision: AtomicU64,
    selection: Mutex<Option<PlaylistId>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl MediaLibrary {
    pub fn start(paths: Paths, prefs: &Preferences, stop: Arc<AtomicBool>) -> Arc<Self> {
        let settings = prefs.components.get("medialib");
        let follow_links = settings
            .and_then(|cfg| cfg.get("follow_links"))
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let roots: Vec<_> = settings
            .and_then(|cfg| cfg.get("roots"))
            .and_then(|value| value.as_array())
            .into_iter()
            .flatten()
            .filter_map(|value| value.as_str())
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .map(|path| Root { path, follow_links })
            .collect();
        let selection = settings
            .and_then(|cfg| cfg.get("selection_tab"))
            .and_then(|value| value.as_u64())
            .map(PlaylistId);
        let startup = settings
            .and_then(|cfg| cfg.get("scan_on_startup"))
            .and_then(|value| value.as_bool())
            .unwrap_or(true);
        let mut index =
            Library::load(&paths.session.with_file_name("library.json")).unwrap_or_default();
        index.retain_roots(&roots);
        let library = Arc::new(Self {
            paths,
            roots: Mutex::new(roots),
            index: Mutex::new(Arc::new(index)),
            scanning: Mutex::new(()),
            roots_revision: AtomicU64::new(0),
            selection: Mutex::new(selection),
        });
        let worker = library.clone();
        let _ = std::thread::Builder::new()
            .name("media-library".into())
            .spawn(move || worker.watch(stop, startup));
        library
    }

    pub fn add(&self, path: &Path) -> io::Result<()> {
        let path = path.canonicalize()?;
        if !path.is_dir() {
            return Err(io::Error::other("select a music folder"));
        }
        let mut roots = lock(&self.roots);
        if roots.iter().all(|root| root.path != path) {
            let mut prefs = Preferences::load(&self.paths.preferences)?;
            let follow_links = prefs
                .components
                .get("medialib")
                .and_then(|cfg| cfg.get("follow_links"))
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            let mut new = roots.clone();
            new.push(Root { path, follow_links });
            prefs.set(
                Some("medialib"),
                "roots",
                serde_json::to_value(new.iter().map(|root| &root.path).collect::<Vec<_>>())?,
            );
            prefs.save(&self.paths.preferences)?;
            *roots = new;
            self.roots_revision.fetch_add(1, Ordering::Release);
        }
        drop(roots);
        self.scan();
        Ok(())
    }

    pub fn revision(&self) -> u64 {
        lock(&self.index).revision()
    }

    pub fn groups(&self, albums: bool, filter: &str, offset: usize) -> LibraryPage {
        let roots = lock(&self.roots).clone();
        let index = lock(&self.index).clone();
        let group = if albums { Group::Album } else { Group::Folder };
        let results = index.query(group, filter);
        let groups = results
            .groups(offset, PAGE)
            .filter_map(|(key, track_count)| {
                let (ui_key, artwork) = match key {
                    GroupKey::Album(album) => {
                        let artwork = results.selection([key]).first().and_then(|track| {
                            let file = ddb_vfs::local_path(&track.key.uri).ok()?;
                            let root = roots.iter().find(|root| file.starts_with(&root.path))?;
                            let picture = ddb_desktop::artwork::resolve(
                                &file,
                                &root.path,
                                ddb_desktop::artwork::DEFAULT_PRIORITY,
                                || Ok(None),
                            )?;
                            match picture {
                                ddb_desktop::artwork::Artwork::LocalFile(path) => Some(path),
                                ddb_desktop::artwork::Artwork::Embedded(_) => None,
                            }
                        });
                        (
                            LibraryGroupKey::Album {
                                artist: album.artist.clone(),
                                title: album.title.clone(),
                            },
                            artwork,
                        )
                    }
                    GroupKey::Folder(path) => {
                        let root = roots
                            .iter()
                            .filter(|root| path.starts_with(&root.path))
                            .max_by_key(|root| root.path.components().count())?;
                        (
                            LibraryGroupKey::Folder {
                                root: root.path.clone(),
                                path: path.clone(),
                            },
                            None,
                        )
                    }
                    GroupKey::Name(_) => return None,
                };
                Some(LibraryGroup {
                    key: ui_key,
                    track_count,
                    artwork,
                })
            })
            .collect();
        LibraryPage {
            revision: index.revision(),
            groups,
        }
    }

    pub fn select(
        &self,
        player: &Player,
        selection: LibrarySelection,
        play: bool,
    ) -> io::Result<()> {
        let index = lock(&self.index).clone();
        if index.revision() != selection.revision {
            return Err(io::Error::other(
                "Library results changed; refresh before selecting.",
            ));
        }
        let tracks = match selection.key {
            LibraryGroupKey::Album { artist, title } => index
                .query(Group::Album, &selection.filter)
                .selection([&GroupKey::Album(AlbumKey { artist, title })]),
            LibraryGroupKey::Folder { root, path: parent } => {
                if !parent.starts_with(&root)
                    || !lock(&self.roots).iter().any(|item| item.path == root)
                {
                    return Err(io::Error::other(
                        "This library folder is no longer configured.",
                    ));
                }
                let query = index.query(Group::Folder, &selection.filter);
                query.selection(query.groups(0, usize::MAX).filter_map(|(key, _)| {
                    matches!(key, GroupKey::Folder(path) if path.starts_with(&parent))
                        .then_some(key)
                }))
            }
        };
        if tracks.is_empty() {
            return Err(io::Error::other(
                "This library selection has no matching tracks.",
            ));
        }
        let tracks: Vec<_> = tracks.into_iter().map(|track| (*track).clone()).collect();
        let mut selection = lock(&self.selection);
        let state = player.snapshot();
        let tab = match selection.filter(|id| {
            state
                .tabs
                .iter()
                .any(|tab| tab.id == *id && tab.title == SELECTION)
        }) {
            Some(tab) => tab,
            None => {
                let tab = player.create_tab(SELECTION)?;
                *selection = Some(tab);
                let mut prefs = Preferences::load(&self.paths.preferences)?;
                prefs.set(Some("medialib"), "selection_tab", tab.0.into());
                prefs.save(&self.paths.preferences)?;
                tab
            }
        };
        if state
            .tabs
            .iter()
            .find(|old| old.id == tab)
            .is_none_or(|old| {
                old.entries.len() != tracks.len()
                    || old
                        .entries
                        .iter()
                        .zip(&tracks)
                        .any(|(a, b)| a.track.as_ref() != b)
            })
        {
            player.apply(Command::Replace { tab, tracks })?;
        }
        player.apply(Command::Select {
            tab,
            entries: Vec::new(),
        })?;
        if play {
            let state = player.snapshot();
            if let Some(first) = state
                .tabs
                .iter()
                .find(|t| t.id == tab)
                .and_then(|t| t.entries.first())
            {
                player.apply(Command::PlayEntry(first.id))?;
            }
        }
        Ok(())
    }

    pub fn scan(&self) {
        let _guard = lock(&self.scanning);
        let roots = lock(&self.roots).clone();
        let previous = lock(&self.index).clone();
        let mut index = (*previous).clone();
        let options = match crate::files::cue_options() {
            Ok(options) => options,
            Err(error) => {
                eprintln!("deadbeef-rs: media library scan was not changed: {error}");
                return;
            }
        };
        index.refresh(&roots, &|path| {
            ddb_core::import_media_paths(&[path.to_path_buf()], &options, &playback::probe)
                .map(|result| result.tracks)
        });
        if &index != previous.as_ref() {
            let cache = self.paths.session.with_file_name("library.json");
            if let Some(parent) = cache.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(err) = index.save(&cache) {
                eprintln!("deadbeef-rs: library index wasn't saved: {err}");
            }
            *lock(&self.index) = Arc::new(index);
        }
    }

    fn watch(&self, stop: Arc<AtomicBool>, startup: bool) {
        let mut roots = lock(&self.roots).clone();
        let mut watch = ddb_medialib::watch(&roots).ok();
        let mut revision = self.roots_revision.load(Ordering::Acquire);
        let mut retry = std::time::Instant::now();
        if startup && !roots.is_empty() {
            self.scan();
        }
        while !stop.load(Ordering::Acquire) {
            let requested = self.roots_revision.load(Ordering::Acquire);
            if revision != requested
                || retry.elapsed() >= Duration::from_secs(5)
                    && !lock(&self.index).offline.is_empty()
            {
                roots = lock(&self.roots).clone();
                watch = ddb_medialib::watch(&roots).ok();
                revision = requested;
                retry = std::time::Instant::now();
                self.scan();
            }
            if let Some((_, events)) = &watch {
                if events.recv_timeout(Duration::from_millis(250)).is_ok() {
                    std::thread::sleep(Duration::from_millis(200));
                    for _ in events.try_iter().take(8) {}
                    self.scan();
                }
            } else {
                std::thread::sleep(Duration::from_millis(250));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_preserves_the_visible_album_filter_and_rejects_stale_results() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let media = scratch.path().join("media");
        std::fs::create_dir(&media)?;
        let fixtures = [
            ("01.flac", "Aster", "Obscured"),
            ("02.flac", "Birch", "Current"),
            ("03.flac", "Birch", "Other"),
        ];
        for (name, ..) in fixtures {
            std::fs::write(media.join(name), [])?;
        }
        let roots = vec![Root {
            path: media.clone(),
            follow_links: false,
        }];
        let probe = |path: &Path| {
            let (_, artist, title) = fixtures
                .into_iter()
                .find(|(file, ..)| path.file_name().is_some_and(|name| name == *file))
                .unwrap();
            let mut track = ddb_playlist::uri_track(path.to_str().unwrap());
            for (name, value) in [
                ("artist", artist),
                ("album", "Shared Skies"),
                ("title", title),
            ] {
                track.tags.insert(name.into(), vec![value.into()]);
            }
            Ok(vec![track])
        };
        let mut index = Library::default();
        index.refresh(&roots, &probe);
        let library = MediaLibrary {
            paths: Paths {
                preferences: scratch.path().join("preferences.json"),
                session: scratch.path().join("session.json"),
            },
            roots: Mutex::new(roots.clone()),
            index: Mutex::new(Arc::new(index.clone())),
            scanning: Mutex::new(()),
            roots_revision: AtomicU64::new(0),
            selection: Mutex::new(None),
        };
        let player = Player::new();
        let default = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab: default,
            at: None,
            tracks: vec![ddb_playlist::uri_track("unrelated.flac")],
        })?;
        let originals = player.snapshot().tabs[0].entries.clone();
        assert_eq!(library.groups(true, "", 0).groups.len(), 2);
        let filter = "birch current";
        let page = library.groups(true, filter, 0);
        assert_eq!(page.groups.len(), 1);
        assert_eq!(page.groups[0].track_count, 1);
        let selection = LibrarySelection {
            key: page.groups[0].key.clone(),
            filter: filter.into(),
            revision: page.revision,
        };
        library.select(&player, selection.clone(), false)?;
        let selected = player.snapshot();
        assert_eq!(selected.tabs[0].entries, originals);
        assert_eq!(selected.tabs[1].entries.len(), 1);
        assert_eq!(selected.tabs[1].entries[0].track.tags["title"], ["Current"]);
        assert!(selected.playing.is_none());
        assert!(selected.queue.is_empty());

        std::fs::remove_file(media.join("02.flac"))?;
        index.refresh(&roots, &probe);
        *lock(&library.index) = Arc::new(index);
        assert!(library.select(&player, selection, true).is_err());
        assert_eq!(player.snapshot().tabs[1].entries, selected.tabs[1].entries);
        assert!(player.snapshot().playing.is_none());
        Ok(())
    }
}
