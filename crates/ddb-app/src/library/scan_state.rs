//! Immutable scan inputs and a short publication boundary.
use super::{lock, MediaLibrary};
use ddb_medialib::{Library, Root};
use std::{
    fs, io,
    ops::Deref,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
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

    fn same_roots(&self, other: &Self) -> bool {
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
}

impl Publication {
    pub(super) fn new(index: Library) -> Self {
        Self {
            index: Arc::new(index),
            generation: 0,
            desired: 0,
        }
    }

    pub(super) fn ready(&self) -> bool {
        self.generation == self.desired
    }
}

pub(super) struct Work {
    pub(super) scope: Scope,
    pub(super) previous: Arc<Library>,
    pub(super) pending: bool,
}

struct Lease<'a>(&'a AtomicBool);

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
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

fn witnesses(scope: &Scope) -> Vec<RootWitness> {
    scope
        .iter()
        .map(|root| RootWitness::capture(&root.path))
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
        let mut next = Scope::new(paths, follow_links);
        if next
            .iter()
            .any(|root| !root.path.is_absolute() || root.path.to_str().is_none())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Music folders must have absolute UTF-8 paths",
            ));
        }
        let mut scope = lock(&self.roots);
        if scope.same_roots(&next) {
            return Ok(false);
        }
        next.generation = scope.generation.checked_add(1).ok_or_else(|| {
            io::Error::other("Media Library configuration revisions are exhausted")
        })?;
        let mut publication = lock(&self.index);
        publication.desired = next.generation;
        let old = std::mem::replace(&mut *scope, next);
        drop(publication);
        drop(scope);
        drop(old);
        Ok(true)
    }

    pub(super) fn scan_work(&self) -> Work {
        let scope = lock(&self.roots);
        let publication = lock(&self.index);
        Work {
            scope: scope.clone(),
            previous: publication.index.clone(),
            pending: !publication.ready(),
        }
    }

    pub(super) fn publish_scan(
        &self,
        work: &Work,
        next: Arc<Library>,
        staged: Option<CacheStage>,
    ) -> bool {
        let cache = self.paths.session.with_file_name("library.json");
        let mut publication = lock(&self.index);
        if publication.desired != work.scope.generation
            || !Arc::ptr_eq(&publication.index, &work.previous)
        {
            return false;
        }
        // Only the final same-filesystem rename is inside the publication
        // boundary. Database writes from superseded scopes never reach cache.
        let save = staged.as_ref().map(|stage| fs::rename(stage.path(), cache));
        publication.generation = work.scope.generation;
        let old = std::mem::replace(&mut publication.index, next);
        drop(publication);
        drop(old);
        if let Some(Err(error)) = save {
            eprintln!("deadbeef-rs: library index wasn't saved: {error}");
        }
        true
    }

    pub(super) fn scan_with(
        &self,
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
        let _lease = Lease(&self.scanning);
        let work = self.scan_work();
        let before = witnesses(&work.scope);
        let mut index = (*work.previous).clone();
        index.refresh_with_formats(&work.scope, &probe);
        let changed = &index != work.previous.as_ref();
        if !work.pending && !changed {
            return self.with_current_index(&work.previous, || Ok(()));
        }
        if work.pending && index.revision() == work.previous.revision() {
            index.advance_scope_revision()?;
        }
        let cache = self.paths.session.with_file_name("library.json");
        let stage = if changed {
            match CacheStage::new(&index, &cache) {
                Ok(stage) => Some(stage),
                Err(error) => {
                    eprintln!("deadbeef-rs: library index wasn't prepared: {error}");
                    None
                }
            }
        } else {
            None
        };
        if witnesses(&work.scope) != before {
            return Err(io::Error::other(
                "Media Library folders changed during the scan; scan again",
            ));
        }
        if !self.publish_scan(&work, Arc::new(index), stage) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Media Library scan was superseded by newer settings",
            ));
        }
        Ok(())
    }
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
        assert_eq!(obsolete.kind(), io::ErrorKind::WouldBlock);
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
        let untouched = lib.scan_work();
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
        assert!(lib.scan_work().scope.iter().all(|root| root.follow_links));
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
