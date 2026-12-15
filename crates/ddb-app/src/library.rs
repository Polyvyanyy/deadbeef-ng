//! Own the local library state and its background scans.
use crate::playback;
use ddb_core::{
    config::{Paths, Preferences},
    Command, Control, Player,
};
use ddb_medialib::{Group, Library, Root};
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

    pub fn groups(
        &self,
        albums: bool,
        filter: &str,
        offset: usize,
    ) -> Vec<ddb_gtk4::files::LibraryGroup> {
        let roots = lock(&self.roots).clone();
        let index = lock(&self.index).clone();
        let group = if albums { Group::Album } else { Group::Folder };
        let results = index.query(group, filter);
        results
            .groups(offset, PAGE)
            .map(|(key, track_count)| {
                let artwork = if albums {
                    results.selection([key]).first().and_then(|track| {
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
                    })
                } else {
                    None
                };
                ddb_gtk4::files::LibraryGroup {
                    key: key.to_owned(),
                    track_count,
                    artwork,
                }
            })
            .collect()
    }

    pub fn select(
        &self,
        player: &Player,
        albums: bool,
        groups: &[String],
        play: bool,
    ) -> io::Result<()> {
        let index = lock(&self.index).clone();
        let group = if albums { Group::Album } else { Group::Folder };
        let query = index.query(group, "");
        let tracks = if albums {
            query.selection(groups.iter().map(String::as_str))
        } else {
            query.selection(
                query
                    .groups(0, usize::MAX)
                    .map(|(name, _)| name)
                    .filter(|name| {
                        groups
                            .iter()
                            .any(|parent| Path::new(name).starts_with(parent))
                    }),
            )
        };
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
        index.refresh(&roots, &|path| {
            ddb_core::import_media_paths(
                &[path.to_path_buf()],
                &Default::default(),
                &playback::probe,
            )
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
