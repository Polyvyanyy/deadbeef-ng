//! A stable runtime handle, with one owner for watcher subscriptions.
use super::{lock, MediaLibrary, Scope};
use crate::smart_playlists::Reconciler;
use ddb_core::Player;
use std::{
    io,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

pub(super) type WatchScope = (u64, u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LibraryMode {
    Disabled,
    Stopping,
    NeedsScan,
    Scanning,
    Ready,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LibraryStatus {
    pub(crate) generation: u64,
    pub(crate) mode: LibraryMode,
    pub(crate) revision: Option<u64>,
    pub(crate) progress: Option<(u64, u64)>,
}

impl MediaLibrary {
    /// Persist only exact absolute folder keys under a configured root.
    /// Filtered/transient tree branches should not be included by GTK.
    fn checked_folder_expansion(&self, folders: Vec<PathBuf>) -> io::Result<Vec<PathBuf>> {
        const LIMIT: usize = 256;
        if folders.len() > LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "too many expanded library folders",
            ));
        }
        let scope = lock(&self.roots);
        let mut result = std::collections::BTreeSet::new();
        for folder in folders {
            if !folder.is_absolute()
                || folder.as_os_str().len() > 4096
                || folder
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid expanded library folder",
                ));
            }
            if scope.iter().any(|root| folder.starts_with(&root.path)) {
                result.insert(folder);
            }
        }
        Ok(result.into_iter().collect())
    }

    pub(crate) fn load_folder_expansion(&self) -> io::Result<Vec<PathBuf>> {
        use std::io::Read;
        let path = self.paths.session.with_file_name("library-expanded.json");
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        const MAX_BYTES: u64 = 6 * 1024 * 1024;
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "library expansion file exceeds its limit",
            ));
        }
        self.checked_folder_expansion(serde_json::from_slice(&bytes)?)
    }

    pub(crate) fn save_folder_expansion(&self, folders: Vec<PathBuf>) -> io::Result<Vec<PathBuf>> {
        use std::io::Write;
        let folders = self.checked_folder_expansion(folders)?;
        let path = self.paths.session.with_file_name("library-expanded.json");
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("no library expansion directory"))?;
        std::fs::create_dir_all(parent)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(&mut file, &folders)?;
        file.flush()?;
        file.as_file().sync_all()?;
        file.persist(&path)?;
        Ok(folders)
    }

    pub(crate) fn status(&self) -> LibraryStatus {
        let state = lock(&self.index);
        let scanning = self.scanning.load(Ordering::Acquire);
        let mode = if !state.enabled {
            if state.watching || scanning {
                LibraryMode::Stopping
            } else {
                LibraryMode::Disabled
            }
        } else if !state.worker_available {
            LibraryMode::Unavailable
        } else if scanning {
            LibraryMode::Scanning
        } else if state.ready() {
            LibraryMode::Ready
        } else {
            LibraryMode::NeedsScan
        };
        LibraryStatus {
            generation: state.activation,
            mode,
            revision: state.ready().then_some(state.index.revision()),
            progress: scanning.then(|| {
                (
                    self.scan_done.load(Ordering::Relaxed),
                    self.scan_total.load(Ordering::Relaxed),
                )
            }),
        }
    }

    /// Apply only after the corresponding preferences have been saved. A
    /// live Enable does not request a startup or configuration scan, even
    /// when that save also changed roots or the link rule.
    pub(crate) fn apply_saved_lifecycle(
        &self,
        enabled: bool,
        paths: Vec<PathBuf>,
        follow_links: bool,
    ) -> io::Result<LibraryStatus> {
        let mut next = Scope::validated(paths, follow_links)?;
        let mut configured = lock(&self.roots);
        let mut state = lock(&self.index);
        let new_scope = !configured.same_roots(&next);
        let toggled = state.enabled != enabled;
        if new_scope || toggled {
            let activation = if toggled {
                state.activation.checked_add(1).ok_or_else(|| {
                    io::Error::other("Media Library activation generations are exhausted")
                })?
            } else {
                state.activation
            };
            next.generation = if new_scope {
                configured.next_generation()?
            } else {
                configured.generation
            };
            self.invalidate_scan()?;
            state.enabled = enabled;
            state.activation = activation;
            state.desired = next.generation;
            state.automatic_scan = enabled && new_scope && !toggled;
            if toggled {
                state.indexed_activation = None;
                state.reconcile = false;
            }
            let old = std::mem::replace(&mut *configured, next);
            drop(state);
            drop(configured);
            drop(old);
            self.lifecycle_wake.notify_one();
        } else {
            drop(state);
            drop(configured);
        }
        Ok(self.status())
    }

    fn watch_settings(&self) -> Option<(WatchScope, Scope)> {
        let scope = lock(&self.roots);
        let state = lock(&self.index);
        state
            .enabled
            .then(|| ((state.activation, state.desired), scope.clone()))
    }

    fn watch_scope_is(&self, key: WatchScope) -> bool {
        let state = lock(&self.index);
        state.enabled && (state.activation, state.desired) == key
    }

    fn mark_watching(&self, key: WatchScope) -> bool {
        let mut state = lock(&self.index);
        let current = state.enabled && (state.activation, state.desired) == key;
        state.watching = current;
        current
    }

    fn park_disabled(&self, stop: &AtomicBool) {
        let mut state = lock(&self.index);
        state.watching = false;
        drop(
            self.lifecycle_wake
                .wait_timeout_while(state, Duration::from_millis(250), |state| {
                    !state.enabled && !stop.load(Ordering::Acquire)
                }),
        );
    }

    /// Reissue a trusted same-scope in-memory cache without probing anything.
    /// A disabled-at-launch or changed scope has no eligible prior view.
    pub(super) fn reopen_cached_view(&self, key: WatchScope) -> io::Result<()> {
        let previous = {
            let state = lock(&self.index);
            if !state.enabled
                || (state.activation, state.desired) != key
                || state.ready()
                || !state.trusted
                || state.generation != state.desired
                || self.scanning.load(Ordering::Acquire)
            {
                return Ok(());
            }
            state.index.clone()
        };
        let mut next = (*previous).clone();
        next.advance_scope_revision()?;
        let mut state = lock(&self.index);
        if state.enabled
            && (state.activation, state.desired) == key
            && !state.ready()
            && state.generation == state.desired
            && Arc::ptr_eq(&state.index, &previous)
            && !self.scanning.load(Ordering::Acquire)
        {
            state.index = Arc::new(next);
            state.indexed_activation = Some(key.0);
            // Only an authorized scan, not a lifecycle switch, should restart
            // reconciliation from a new index publication.
        }
        Ok(())
    }

    fn scan_watched(&self, key: WatchScope) {
        if let Err(error) = self.scan_for(Some(key)) {
            if !matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) {
                eprintln!("deadbeef-ng: {error}");
            }
        }
    }

    pub(super) fn watch(&self, stop: Arc<AtomicBool>, player: &Player) {
        let mut binding = None;
        let mut watcher = None;
        let mut last_scan = None;
        let mut reconcile = Reconciler::default();
        while !stop.load(Ordering::Acquire) {
            let Some((key, scope)) = self.watch_settings() else {
                // Release the notify registrations before reporting Disabled.
                watcher = None;
                binding = None;
                last_scan = None;
                self.park_disabled(&stop);
                continue;
            };
            if binding != Some(key) {
                drop(watcher.take());
                if !self.mark_watching(key) {
                    continue;
                }
                watcher = ddb_medialib::watch(&scope).ok();
                binding = Some(key);
                last_scan = None;
            }
            if let Err(error) = self.reopen_cached_view(key) {
                eprintln!("deadbeef-ng: Could not reopen Media Library view: {error}");
            }
            let (reconcile_ready, scan_due) = {
                let state = lock(&self.index);
                let current = state.enabled && (state.activation, state.desired) == key;
                let ready = current && state.ready() && state.reconcile;
                (
                    ready,
                    current && (state.automatic_scan || ready && !state.index.offline.is_empty()),
                )
            };
            if reconcile_ready {
                reconcile.update(self, player);
            }
            if scan_due
                && last_scan.is_none_or(|last: Instant| last.elapsed() >= Duration::from_secs(5))
            {
                last_scan = Some(Instant::now());
                self.scan_watched(key);
            }
            if let Some((_, events)) = &watcher {
                if events.recv_timeout(Duration::from_millis(250)).is_ok()
                    && self.watch_scope_is(key)
                {
                    // Wait for a quiet window, but never let sustained
                    // downloads or tag edits starve the next rescan.
                    let deadline = Instant::now() + Duration::from_millis(1_500);
                    while self.watch_scope_is(key) && !stop.load(Ordering::Acquire) {
                        let wait = deadline
                            .saturating_duration_since(Instant::now())
                            .min(Duration::from_millis(200));
                        if wait.is_zero() || events.recv_timeout(wait).is_err() {
                            break;
                        }
                    }
                    if self.watch_scope_is(key) && !stop.load(Ordering::Acquire) {
                        last_scan = Some(Instant::now());
                        self.scan_watched(key);
                    }
                }
            } else {
                std::thread::sleep(Duration::from_millis(250));
            }
        }
        drop(watcher);
        let mut state = lock(&self.index);
        state.watching = false;
        state.worker_available = false;
    }
}
