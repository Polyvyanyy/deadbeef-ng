//! Immutable scan inputs and a short publication boundary.
use super::{lock, MediaLibrary};
use ddb_medialib::{Library, Root};
use std::{
    fs, io,
    ops::Deref,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
};

#[derive(Clone)]
pub(super) struct Scope {
    pub(super) generation: u64,
    roots: Arc<[Root]>,
    pub(super) follow_links: bool,
}

impl Scope {
    pub(super) fn new(paths: impl IntoIterator<Item = PathBuf>, follow_links: bool) -> Self {
        Self {
            generation: 0,
            roots: paths
                .into_iter()
                .map(|path| Root { path, follow_links })
                .collect(),
            follow_links,
        }
    }

    pub(super) fn validated(paths: Vec<PathBuf>, follow_links: bool) -> io::Result<Self> {
        let scope = Self::new(paths, follow_links);
        if scope
            .iter()
            .any(|root| !root.path.is_absolute() || root.path.to_str().is_none())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Music folders must have absolute UTF-8 paths",
            ));
        }
        Ok(scope)
    }

    pub(super) fn next_generation(&self) -> io::Result<u64> {
        self.generation
            .checked_add(1)
            .ok_or_else(|| io::Error::other("Media Library configuration revisions are exhausted"))
    }

    pub(super) fn same_roots(&self, other: &Self) -> bool {
        self.follow_links == other.follow_links
            && self
                .iter()
                .map(|root| &root.path)
                .eq(other.iter().map(|root| &root.path))
    }
}

impl Deref for Scope {
    type Target = [Root];

    fn deref(&self) -> &Self::Target {
        &self.roots
    }
}

pub(super) struct Publication {
    pub(super) index: Arc<Library>,
    pub(super) generation: u64,
    pub(super) desired: u64,
    pub(super) enabled: bool,
    pub(super) activation: u64,
    pub(super) indexed_activation: Option<u64>,
    pub(super) trusted: bool,
    pub(super) worker_available: bool,
    pub(super) watching: bool,
    pub(super) automatic_scan: bool,
    pub(super) reconcile: bool,
}

impl Publication {
    pub(super) fn new(index: Option<Library>, enabled: bool, scan_on_launch: bool) -> Self {
        let trusted = index.is_some();
        Self {
            index: Arc::new(index.unwrap_or_default()),
            generation: 0,
            desired: 0,
            enabled,
            activation: 0,
            indexed_activation: trusted.then_some(0),
            trusted,
            worker_available: true,
            watching: false,
            automatic_scan: scan_on_launch,
            reconcile: enabled,
        }
    }

    pub(super) fn check_active(&self) -> io::Result<()> {
        if !self.enabled {
            Err(io::Error::other(
                "Media Library is disabled in Preferences.",
            ))
        } else if !self.worker_available {
            Err(io::Error::other("Media Library worker is unavailable."))
        } else {
            Ok(())
        }
    }

    pub(super) fn ready(&self) -> bool {
        self.enabled
            && self.worker_available
            && self.generation == self.desired
            && self.indexed_activation == Some(self.activation)
    }
}

pub(super) struct Work {
    pub(super) scope: Scope,
    pub(super) previous: Arc<Library>,
    pub(super) pending: bool,
    pub(super) activation: u64,
    cancellation: u64,
    cold: bool,
}

struct Lease<'a> {
    scanning: &'a AtomicBool,
    done: &'a AtomicU64,
    total: &'a AtomicU64,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        self.done.store(0, Ordering::Relaxed);
        self.total.store(0, Ordering::Relaxed);
        self.scanning.store(false, Ordering::Release);
    }
}

#[derive(Debug, Default, Eq, PartialEq)]
struct RootWitness(Option<(PathBuf, u64, u64, bool)>);

impl RootWitness {
    fn capture(path: &Path) -> Self {
        let Some(path) = path.canonicalize().ok() else {
            return Self::default();
        };
        let Some(metadata) = path.metadata().ok().filter(fs::Metadata::is_dir) else {
            return Self::default();
        };
        let mountpoint = path
            .parent()
            .and_then(|parent| parent.metadata().ok())
            .is_some_and(|parent| parent.dev() != metadata.dev());
        Self(Some((path, metadata.dev(), metadata.ino(), mountpoint)))
    }
}

fn witnesses(scope: &Scope, cancelled: &dyn Fn() -> bool) -> io::Result<Vec<RootWitness>> {
    scope
        .iter()
        .map(|root| {
            if cancelled() {
                return Err(superseded());
            }
            Ok(RootWitness::capture(&root.path))
        })
        .collect()
}

/// Serialize and sync the cache away from the configured-scope lock. An
/// obsolete scan drops only this private cache stage, never the published file.
pub(super) struct CacheStage {
    directory: tempfile::TempDir,
}

impl CacheStage {
    pub(super) fn new(index: &Library, cache: &Path) -> io::Result<Self> {
        let parent = cache
            .parent()
            .ok_or_else(|| io::Error::other("invalid library cache path"))?;
        fs::create_dir_all(parent)?;
        let directory = tempfile::Builder::new()
            .prefix(".library-stage-")
            .tempdir_in(parent)?;
        let stage = Self { directory };
        index.save(&stage.path())?;
        Ok(stage)
    }

    fn path(&self) -> PathBuf {
        self.directory.path().join("index.json")
    }
}

impl MediaLibrary {
    /// The caller has durably saved these fields under the Preferences write
    /// lock. This only schedules the existing service; it does no traversal.
    pub(crate) fn apply_saved_scan_configuration(
        &self,
        paths: Vec<PathBuf>,
        follow_links: bool,
    ) -> io::Result<bool> {
        let mut next = Scope::validated(paths, follow_links)?;
        let mut scope = lock(&self.roots);
        if scope.same_roots(&next) {
            return Ok(false);
        }
        next.generation = scope.next_generation()?;
        let mut publication = lock(&self.index);
        self.invalidate_scan()?;
        publication.desired = next.generation;
        publication.automatic_scan = publication.enabled;
        let old = std::mem::replace(&mut *scope, next);
        drop(publication);
        drop(scope);
        drop(old);
        self.lifecycle_wake.notify_one();
        Ok(true)
    }

    /// Called only under the publication lock.
    pub(super) fn invalidate_scan(&self) -> io::Result<()> {
        let next = self
            .cancellation
            .load(Ordering::Relaxed)
            .checked_add(1)
            .ok_or_else(|| io::Error::other("Media Library scan generations are exhausted"))?;
        self.cancellation.store(next, Ordering::Release);
        Ok(())
    }

    pub fn cancel_scan(&self) -> io::Result<()> {
        let mut publication = lock(&self.index);
        publication.automatic_scan = false;
        if self.scanning.load(Ordering::Acquire) {
            self.invalidate_scan()?;
        }
        Ok(())
    }

    pub(super) fn scan_work(&self) -> io::Result<Work> {
        let scope = lock(&self.roots);
        let publication = lock(&self.index);
        publication.check_active()?;
        Ok(Work {
            scope: scope.clone(),
            previous: publication.index.clone(),
            pending: !publication.ready(),
            activation: publication.activation,
            cancellation: self.cancellation.load(Ordering::Acquire),
            cold: !publication.trusted,
        })
    }

    fn matches_scan(&self, publication: &Publication, work: &Work) -> bool {
        publication.enabled
            && publication.worker_available
            && publication.activation == work.activation
            && publication.desired == work.scope.generation
            && self.cancellation.load(Ordering::Relaxed) == work.cancellation
            && Arc::ptr_eq(&publication.index, &work.previous)
    }

    pub(super) fn publish_scan(
        &self,
        work: &Work,
        next: Arc<Library>,
        staged: Option<CacheStage>,
    ) -> bool {
        let cache = self.paths.session.with_file_name("library.json");
        let mut publication = lock(&self.index);
        if !self.matches_scan(&publication, work) {
            return false;
        }
        // Only the final same-filesystem rename is inside the publication
        // boundary. Database writes from superseded scopes never reach cache.
        let save = staged.as_ref().map(|stage| fs::rename(stage.path(), cache));
        publication.generation = work.scope.generation;
        publication.indexed_activation = Some(work.activation);
        publication.trusted = true;
        publication.automatic_scan = false;
        publication.reconcile = true;
        let old = std::mem::replace(&mut publication.index, next);
        drop(publication);
        drop(old);
        if let Some(Err(error)) = save {
            eprintln!("deadbeef-ng: library index wasn't saved: {error}");
        }
        true
    }

    #[cfg(test)]
    fn scan_with(
        &self,
        probe: impl Fn(&Path) -> io::Result<Vec<ddb_medialib::ProbedTrack>>,
    ) -> io::Result<()> {
        self.scan_with_until_for(None, probe)
    }

    #[cfg(test)]
    fn scan_with_until_for(
        &self,
        expected: Option<super::lifecycle::WatchScope>,
        probe: impl Fn(&Path) -> io::Result<Vec<ddb_medialib::ProbedTrack>>,
    ) -> io::Result<()> {
        self.scanning
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "Media Library scan is already running",
                )
            })?;
        self.scan_done.store(0, Ordering::Relaxed);
        self.scan_total.store(0, Ordering::Relaxed);
        let _lease = Lease {
            scanning: &self.scanning,
            done: &self.scan_done,
            total: &self.scan_total,
        };
        let work = self.scan_work()?;
        if expected.is_some_and(|key| key != (work.activation, work.scope.generation)) {
            return Err(superseded());
        }
        let cancelled = || self.cancellation.load(Ordering::Acquire) != work.cancellation;
        let before = witnesses(&work.scope, &cancelled)?;
        let cache = self.paths.session.with_file_name("library.json");
        let mut index = if work.cold {
            Library::load(&cache).unwrap_or_default()
        } else {
            (*work.previous).clone()
        };
        index.refresh_with_formats_until(&work.scope, &probe, &cancelled)?;
        let changed = &index != work.previous.as_ref();
        if !work.pending && !changed {
            let mut publication = lock(&self.index);
            if !self.matches_scan(&publication, &work) {
                return Err(superseded());
            }
            publication.automatic_scan = false;
            publication.reconcile = true;
            return Ok(());
        }
        if work.pending && index.revision() == work.previous.revision() {
            index.advance_scope_revision()?;
        }
        if cancelled() {
            return Err(superseded());
        }
        let stage = if changed {
            match CacheStage::new(&index, &cache) {
                Ok(stage) => Some(stage),
                Err(error) => {
                    eprintln!("deadbeef-ng: library index wasn't prepared: {error}");
                    None
                }
            }
        } else {
            None
        };
        if witnesses(&work.scope, &cancelled)? != before {
            return Err(io::Error::other(
                "Media Library folders changed during the scan; scan again",
            ));
        }
        if !self.publish_scan(&work, Arc::new(index), stage) {
            return Err(superseded());
        }
        Ok(())
    }

    pub(super) fn scan_with_for(
        &self,
        expected: Option<super::lifecycle::WatchScope>,
        probe: impl Fn(&Path) -> io::Result<Vec<ddb_medialib::ProbedTrack>> + Sync,
    ) -> io::Result<()> {
        self.scanning
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "Media Library scan is already running",
                )
            })?;
        self.scan_done.store(0, Ordering::Relaxed);
        self.scan_total.store(0, Ordering::Relaxed);
        let _lease = Lease {
            scanning: &self.scanning,
            done: &self.scan_done,
            total: &self.scan_total,
        };
        let work = self.scan_work()?;
        if expected.is_some_and(|key| key != (work.activation, work.scope.generation)) {
            return Err(superseded());
        }
        let cancelled = || self.cancellation.load(Ordering::Acquire) != work.cancellation;
        let before = witnesses(&work.scope, &cancelled)?;
        let cache = self.paths.session.with_file_name("library.json");
        // A service disabled at launch has not opened its cache. A later
        // authorized scan can still use it for existing offline-root identity.
        let mut index = if work.cold {
            Library::load(&cache).unwrap_or_default()
        } else {
            (*work.previous).clone()
        };
        index.refresh_with_formats_parallel(&work.scope, &probe, &cancelled, &|p| {
            self.scan_done.store(p.done, Ordering::Relaxed);
            self.scan_total.store(p.total, Ordering::Relaxed);
        })?;
        if let Some(thumb_dir) = self.thumb_dir.as_deref() {
            super::warm_preview_thumbnails(&index, &work.scope, thumb_dir, &cancelled);
            if cancelled() {
                return Err(superseded());
            }
        }
        let changed = &index != work.previous.as_ref();
        if !work.pending && !changed {
            let mut publication = lock(&self.index);
            if !self.matches_scan(&publication, &work) {
                return Err(superseded());
            }
            publication.automatic_scan = false;
            publication.reconcile = true;
            return Ok(());
        }
        if work.pending && index.revision() == work.previous.revision() {
            index.advance_scope_revision()?;
        }
        if cancelled() {
            return Err(superseded());
        }
        let stage = if changed {
            match CacheStage::new(&index, &cache) {
                Ok(stage) => Some(stage),
                Err(error) => {
                    eprintln!("deadbeef-ng: library index wasn't prepared: {error}");
                    None
                }
            }
        } else {
            None
        };
        if witnesses(&work.scope, &cancelled)? != before {
            return Err(io::Error::other(
                "Media Library folders changed during the scan; scan again",
            ));
        }
        if !self.publish_scan(&work, Arc::new(index), stage) {
            return Err(superseded());
        }
        Ok(())
    }
}

fn superseded() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "Media Library scan was superseded by newer settings",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_core::{config::Paths, Command, Control, Player};
    use ddb_gtk4::files::LibrarySelection;
    use ddb_medialib::ProbedTrack;

    fn media(directory: &Path, name: &str) -> io::Result<PathBuf> {
        fs::create_dir_all(directory)?;
        let path = directory.join(name);
        fs::write(&path, b"synthetic probe data")?;
        Ok(path)
    }

    fn library(dir: &Path, root: &Path) -> MediaLibrary {
        MediaLibrary::from_snapshot(
            Paths {
                preferences: dir.join("preferences.json"),
                session: dir.join("session.json"),
            },
            Scope::new([root.to_owned()], false),
            Library::default(),
            None,
        )
    }

    fn probe(path: &Path) -> io::Result<Vec<ProbedTrack>> {
        let mut track = ddb_playlist::uri_track(
            path.to_str()
                .ok_or_else(|| io::Error::other("fixture requires UTF-8"))?,
        );
        track.tags.insert(
            "album".into(),
            vec![path.file_stem().unwrap().to_string_lossy().into_owned()],
        );
        Ok(vec![ProbedTrack {
            track,
            source_format: None,
        }])
    }

    #[test]
    fn obsolete_scan_cannot_replace_index_cache_or_publish_selection() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let first = scratch.path().join("first");
        let second = scratch.path().join("second");
        let a = media(&first, "old.flac")?;
        let b = media(&second, "new.flac")?;
        let lib = library(scratch.path(), &first);
        lib.scan_with(probe)?;
        let old_index = lib.index();
        let page = lib.groups(true, "", 0)?;
        let old_selection = LibrarySelection {
            revision: page.revision,
            key: page.groups[0].key.clone(),
            filter: String::new(),
        };
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![ddb_playlist::uri_track("independent.flac")],
        })?;
        let before = player.snapshot();

        let old_cache = scratch.path().join("library.json");
        let old_bytes = fs::read(&old_cache)?;
        let extra = media(&first, "obsolete-candidate.flac")?;
        let obsolete = lib
            .scan_with(|path| {
                lib.apply_saved_scan_configuration(vec![second.clone()], false)?;
                probe(path)
            })
            .unwrap_err();
        assert!(matches!(
            obsolete.kind(),
            io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
        ));
        assert!(Arc::ptr_eq(&lib.index(), &old_index));
        assert_eq!(fs::read(&old_cache)?, old_bytes);
        assert_eq!(
            fs::read_dir(scratch.path())?
                .filter_map(Result::ok)
                .filter(|entry| entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".library-stage-"))
                .count(),
            0
        );
        assert!(lib.groups(true, "", 0).is_err());
        assert!(lib.with_current_index(&old_index, || Ok(())).is_err());
        assert!(lib.select(&player, old_selection.clone(), true).is_err());

        lib.scan_with(probe)?;
        let newest = lib.groups(true, "", 0)?;
        assert!(newest.revision > page.revision);
        assert_eq!(newest.groups.len(), 1);
        assert!(matches!(&newest.groups[0].key,
            ddb_gtk4::files::LibraryGroupKey::Album { title: Some(title), .. } if title == "new"));
        assert!(lib.select(&player, old_selection, false).is_err());
        assert_eq!(player.snapshot().tabs[0].entries, before.tabs[0].entries);
        assert_eq!(player.snapshot().active, before.active);
        assert_eq!(player.snapshot().queue, before.queue);
        assert_eq!(player.snapshot().playhead, before.playhead);
        for file in [a, b, extra] {
            assert_eq!(fs::read(file)?.as_slice(), b"synthetic probe data");
        }
        Ok(())
    }

    #[test]
    fn equal_rows_have_a_new_scope_revision_and_an_old_ticket_cannot_aba() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let direct = scratch.path().join("direct");
        media(&direct, "same.flac")?;
        let lib = library(scratch.path(), &direct);
        lib.scan_with(probe)?;
        let old = lib.groups(true, "", 0)?;
        let untouched = lib.scan_work()?;
        assert!(!lib.apply_saved_scan_configuration(vec![direct.clone()], false)?);
        assert!(lib.apply_saved_scan_configuration(vec![direct.clone()], true)?);
        assert!(lib.apply_saved_scan_configuration(vec![direct], false)?);
        assert!(!lib.publish_scan(&untouched, untouched.previous.clone(), None));
        assert!(lib.ready_index().is_err());
        lib.scan_with(probe)?;
        let current = lib.groups(true, "", 0)?;
        assert!(current.revision > old.revision);
        assert_eq!(current.groups.len(), old.groups.len());
        assert_eq!(current.groups[0].key, old.groups[0].key);
        assert!(lib
            .select(
                &Player::new(),
                LibrarySelection {
                    revision: old.revision,
                    key: old.groups[0].key.clone(),
                    filter: String::new(),
                },
                false
            )
            .is_err());
        Ok(())
    }

    #[test]
    fn enable_does_not_schedule_a_startup_scan_or_replace_an_unknown_cache() -> io::Result<()> {
        use crate::library::LibraryMode;
        let scratch = tempfile::tempdir()?;
        let root = scratch.path().join("music");
        media(&root, "unread.flac")?;
        let cache = scratch.path().join("library.json");
        let sentinel = b"unknown cache that must not be rewritten";
        fs::write(&cache, sentinel)?;
        let lib = MediaLibrary::with_lifecycle(
            Paths {
                preferences: scratch.path().join("preferences.json"),
                session: scratch.path().join("session.json"),
            },
            None,
            Scope::new([root.clone()], false),
            None,
            None,
            false,
            false,
        );
        assert_eq!(lib.status().mode, LibraryMode::Disabled);
        assert!(!lock(&lib.index).watching);
        assert!(lib
            .scan_with(|_| panic!("disabled scan cannot probe"))
            .is_err());

        let enabled = lib.apply_saved_lifecycle(true, vec![root], false)?;
        assert_eq!(enabled.mode, LibraryMode::NeedsScan);
        assert_eq!(enabled.generation, 1);
        assert_eq!(enabled.revision, None);
        assert!(!lock(&lib.index).automatic_scan);
        lib.reopen_cached_view((enabled.generation, 0))?;
        assert!(lib.ready_index().is_err());
        assert_eq!(fs::read(&cache)?.as_slice(), sentinel.as_slice());

        lib.scan_with(probe)?;
        assert_eq!(lib.status().mode, LibraryMode::Ready);
        assert_eq!(lib.groups(true, "", 0)?.groups.len(), 1);
        Ok(())
    }

    #[test]
    fn disable_during_a_probe_cancels_next_probe_and_preserves_original_cache() -> io::Result<()> {
        use crate::library::LibraryMode;
        use std::cell::Cell;
        let scratch = tempfile::tempdir()?;
        let root = scratch.path().join("music");
        media(&root, "a.flac")?;
        media(&root, "z.flac")?;
        let lib = library(scratch.path(), &root);
        lib.scan_with(probe)?;
        let cache = scratch.path().join("library.json");
        let original_bytes = fs::read(&cache)?;
        let original_index = lib.index();
        let pre_disable = lib.groups(true, "", 0)?;

        let calls = Cell::new(0);
        let stop = lib
            .scan_with(|path| {
                calls.set(calls.get() + 1);
                assert_eq!(calls.get(), 1, "a subsequent source must not be probed");
                assert_eq!(
                    lib.apply_saved_lifecycle(false, vec![root.clone()], false)?
                        .mode,
                    LibraryMode::Stopping
                );
                probe(path)
            })
            .unwrap_err();
        assert_eq!(stop.kind(), io::ErrorKind::Interrupted);
        assert_eq!(calls.get(), 1);
        assert_eq!(lib.status().mode, LibraryMode::Disabled);
        assert!(lib.ready_index().is_err());
        assert!(lib.with_current_index(&original_index, || Ok(())).is_err());
        assert_eq!(fs::read(&cache)?, original_bytes);

        let reenabled = lib.apply_saved_lifecycle(true, vec![root], false)?;
        lib.reopen_cached_view((reenabled.generation, 0))?;
        assert_eq!(lib.status().mode, LibraryMode::Ready);
        let view = lib.groups(true, "", 0)?;
        assert_eq!(view.groups.len(), pre_disable.groups.len());
        assert!(view.revision > pre_disable.revision);
        assert!(!lock(&lib.index).reconcile);
        assert_eq!(fs::read(&cache)?, original_bytes);
        Ok(())
    }

    #[test]
    fn rapid_off_on_rejects_old_watcher_events_and_staged_cache() -> io::Result<()> {
        use crate::library::LibraryMode;
        let scratch = tempfile::tempdir()?;
        let root = scratch.path().join("music");
        media(&root, "track.flac")?;
        let lib = library(scratch.path(), &root);
        lib.scan_with(probe)?;
        let old = lib.scan_work()?;
        let cache = scratch.path().join("library.json");
        let original = fs::read(&cache)?;
        let stage = CacheStage::new(&Library::default(), &cache)?;
        lock(&lib.index).watching = true; // model the bound owner, no actual watcher
        assert_eq!(
            lib.apply_saved_lifecycle(false, vec![root.clone()], false)?
                .mode,
            LibraryMode::Stopping
        );
        let active = lib.apply_saved_lifecycle(true, vec![root.clone()], false)?;
        assert_eq!(active.generation, 2);
        assert_eq!(active.mode, LibraryMode::NeedsScan);
        let stale = lib
            .scan_with_for(Some((old.activation, old.scope.generation)), |_| {
                panic!("stale watcher event cannot start a probe")
            })
            .unwrap_err();
        assert_eq!(stale.kind(), io::ErrorKind::WouldBlock);
        assert!(!lib.publish_scan(&old, old.previous.clone(), Some(stage)));
        assert_eq!(fs::read(&cache)?, original);
        assert!(!lock(&lib.index).automatic_scan);
        lib.reopen_cached_view((active.generation, old.scope.generation))?;
        assert_eq!(lib.status().mode, LibraryMode::Ready);
        assert_eq!(fs::read(&cache)?, original);
        Ok(())
    }

    #[test]
    fn follow_links_changes_scan_policy_without_following_outside_the_root() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let root = scratch.path().join("root");
        let actual = root.join("subfolder");
        media(&actual, "inside.flac")?;
        let outside = scratch.path().join("outside");
        media(&outside, "outside.flac")?;
        std::os::unix::fs::symlink(actual, root.join("inside-link"))?;
        std::os::unix::fs::symlink(outside, root.join("outside-link"))?;
        let lib = library(scratch.path(), &root);
        lib.scan_with(probe)?;
        let first = lib.groups(true, "", 0)?;
        assert_eq!(first.groups.len(), 1);
        assert_eq!(first.groups[0].track_count, 1);

        assert!(lib.apply_saved_scan_configuration(vec![root.clone()], true)?);
        assert!(lib.scan_work()?.scope.iter().all(|root| root.follow_links));
        lib.scan_with(probe)?;
        let second = lib.groups(true, "", 0)?;
        assert!(second.revision > first.revision);
        assert_eq!(second.groups.len(), 1);
        assert_eq!(second.groups[0].track_count, 1);

        // The established offline-cache behavior keeps the last known index
        // for an unavailable root without treating an empty mountpoint as data.
        fs::rename(&root, scratch.path().join("now-offline"))?;
        assert!(lib.apply_saved_scan_configuration(vec![root.clone()], false)?);
        lib.scan_with(probe)?;
        let index = lib.ready_index()?;
        assert!(index.offline.contains(&root));
        assert_eq!(lib.groups(true, "", 0)?.groups.len(), 1);
        Ok(())
    }
}
