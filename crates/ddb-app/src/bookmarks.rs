//! Local, opt-in checkpoints. The playback controller supplies only positions
//! it has observed; serialization and replacement occur on a separate writer.
use ddb_core::{
    bookmarks::{
        BookmarkCommit, BookmarkFlush, BookmarkPolicy, BookmarkSource, Bookmarks, Observation,
    },
    config::{Paths, Preferences},
};
#[cfg(feature = "gtk4")]
use ddb_plugin_api::{Decoder, EntryId, TrackKey};
use ddb_plugin_api::{Format, Track};
use std::{
    fs::Metadata,
    io,
    path::PathBuf,
    sync::{
        mpsc::{self, Receiver, SyncSender, TryRecvError},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[cfg(feature = "gtk4")]
use std::sync::Weak;

const RETRY_DELAY: Duration = Duration::from_secs(10);
const MIN_AUTO_DURATION: u64 = 60;
const MAX_AUTO_DURATION: u64 = 86_400;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct AutoPolicy {
    enabled: bool,
    min_duration: Duration,
}

#[cfg(feature = "gtk4")]
impl AutoPolicy {
    pub(crate) fn new(enabled: bool, min_duration_seconds: u64) -> io::Result<Self> {
        if !(MIN_AUTO_DURATION..=MAX_AUTO_DURATION).contains(&min_duration_seconds) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Bookmark threshold must be between 60 and 86400 seconds",
            ));
        }
        Ok(Self {
            enabled,
            min_duration: Duration::from_secs(min_duration_seconds),
        })
    }
}

struct LivePolicy {
    wanted: AutoPolicy,
    #[cfg(feature = "gtk4")]
    generation: u64,
    disabled_at: u64,
    after_epoch: Option<u64>,
    storage_ready: bool,
}

impl LivePolicy {
    fn for_epoch(&self, epoch: u64) -> Option<Duration> {
        (self.storage_ready
            && self.wanted.enabled
            && self.after_epoch.is_none_or(|floor| epoch > floor))
        .then_some(self.wanted.min_duration)
    }
}

/// A saved preference can reach only the one already-loaded bookmark store.
#[cfg(feature = "gtk4")]
#[derive(Clone)]
pub(crate) struct PolicyControl(Weak<Mutex<LivePolicy>>);

#[cfg(feature = "gtk4")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PolicyApply {
    Unchanged,
    Disabled,
    NextEligible,
    Unavailable,
}

#[cfg(feature = "gtk4")]
impl PolicyControl {
    /// Publish after the caller has saved successfully under its write lock.
    /// Read the current play epoch inside the publication boundary so an
    /// already selected or buffering track cannot be backdated.
    pub(crate) fn publish_after_save(
        &self,
        wanted: AutoPolicy,
        current_epoch: impl FnOnce() -> u64,
    ) -> PolicyApply {
        let Some(mailbox) = self.0.upgrade() else {
            return PolicyApply::Unavailable;
        };
        let Ok(mut live) = mailbox.lock() else {
            return PolicyApply::Unavailable;
        };
        if wanted == live.wanted {
            return if live.storage_ready {
                PolicyApply::Unchanged
            } else {
                PolicyApply::Unavailable
            };
        }
        let Some(generation) = live.generation.checked_add(1) else {
            live.wanted.enabled = false;
            live.storage_ready = false;
            return PolicyApply::Unavailable;
        };
        live.after_epoch = Some(current_epoch());
        live.generation = generation;
        live.wanted = wanted;
        // Preserve a disable even if a later enable arrives before the
        // controller processes another observation.
        if !wanted.enabled {
            live.disabled_at = generation;
        }
        if !live.storage_ready {
            PolicyApply::Unavailable
        } else if wanted.enabled {
            PolicyApply::NextEligible
        } else {
            PolicyApply::Disabled
        }
    }
}

pub(crate) struct Config {
    path: PathBuf,
    policy: BookmarkPolicy,
    autosave: bool,
}

pub(crate) fn settings(prefs: &Preferences) -> (bool, u64) {
    let values = prefs.components.get("bookmarks");
    let autosave = values
        .and_then(|values| values.get("autosave"))
        .and_then(|v| v.as_bool())
        == Some(true);
    let seconds = values
        .and_then(|values| values.get("min_duration_seconds"))
        .and_then(|v| v.as_u64())
        .filter(|seconds| (MIN_AUTO_DURATION..=MAX_AUTO_DURATION).contains(seconds))
        .unwrap_or(BookmarkPolicy::default().min_duration.as_secs());
    (autosave, seconds)
}

impl Config {
    pub fn from_preferences(
        prefs: &Preferences,
        paths: Option<&Paths>,
        manual: bool,
    ) -> Option<Self> {
        let (autosave, seconds) = settings(prefs);
        if !autosave && !manual {
            return None;
        }
        Some(Self {
            path: paths?.bookmarks(),
            policy: BookmarkPolicy {
                min_duration: Duration::from_secs(seconds),
                ..BookmarkPolicy::default()
            },
            autosave,
        })
    }
}

#[cfg(feature = "gtk4")]
pub(crate) struct LoadedSource {
    pub decoder: Box<dyn Decoder>,
    pub metadata: Metadata,
    pub codec: Option<ddb_core::SourceCodec>,
    pub file_kbps: Option<u32>,
}

#[cfg(feature = "gtk4")]
pub(crate) enum Request {
    Set {
        entry: EntryId,
        epoch: u64,
        key: TrackKey,
    },
    Clear {
        entry: EntryId,
        key: TrackKey,
    },
    Resume {
        entry: EntryId,
        key: TrackKey,
        source: LoadedSource,
    },
}

#[cfg(feature = "gtk4")]
pub(crate) type Reply = mpsc::Sender<Result<(), String>>;

#[cfg(feature = "gtk4")]
pub(crate) struct Requester(SyncSender<(Request, Reply)>);
#[cfg(feature = "gtk4")]
pub(crate) type Requests = Receiver<(Request, Reply)>;

#[cfg(feature = "gtk4")]
pub(crate) fn channel() -> (Requester, Requests) {
    let (send, recv) = mpsc::sync_channel(4);
    (Requester(send), recv)
}

#[cfg(feature = "gtk4")]
impl Requester {
    pub fn submit(&self, request: Request) -> io::Result<()> {
        let (tx, rx) = mpsc::channel();
        self.0.try_send((request, tx)).map_err(|err| match err {
            mpsc::TrySendError::Full(_) => {
                io::Error::other("Another bookmark operation is in progress")
            }
            mpsc::TrySendError::Disconnected(_) => {
                io::Error::other("Bookmark storage is unavailable")
            }
        })?;
        // The FileControl runs on a GTK-independent worker. Keep the result
        // unambiguous: a timeout must not claim an irreversible save failed.
        rx.recv()
            .map_err(|_| io::Error::other("Playback closed before confirming the bookmark action"))?
            .map_err(io::Error::other)
    }
}

pub(crate) struct Coordinator {
    state: Bookmarks,
    send: SyncSender<BookmarkFlush>,
    result: Receiver<io::Result<BookmarkCommit>>,
    worker: JoinHandle<()>,
    pending: bool,
    retry: Option<Instant>,
    active: Option<Active>,
    policy: Arc<Mutex<LivePolicy>>,
    seen_disable: u64,
    #[cfg(feature = "gtk4")]
    mutations: Vec<Reply>,
}

struct Active {
    epoch: u64,
    source_start: u64,
    source_len: u64,
    #[cfg(feature = "gtk4")]
    identity: BookmarkSource,
    #[cfg(feature = "gtk4")]
    key: TrackKey,
}

impl Active {
    fn position(&self, relative: u64, divisor: u64) -> u64 {
        if relative == 0 {
            return 0;
        }
        self.source_start
            .div_ceil(divisor)
            .saturating_add(relative)
            .saturating_mul(divisor)
            .saturating_sub(self.source_start)
            .min(self.source_len)
    }
}

impl Coordinator {
    pub fn start(config: Config) -> io::Result<Self> {
        // On corrupt state do not replace it with a new, empty store.
        let state = Bookmarks::load(&config.path, config.policy)?;
        let policy = Arc::new(Mutex::new(LivePolicy {
            wanted: AutoPolicy {
                enabled: config.autosave,
                min_duration: config.policy.min_duration,
            },
            #[cfg(feature = "gtk4")]
            generation: 0,
            disabled_at: 0,
            after_epoch: None,
            storage_ready: true,
        }));
        let (send, receiver) = mpsc::sync_channel::<BookmarkFlush>(1);
        let (reply, result) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("bookmark-writer".into())
            .spawn(move || {
                for work in receiver {
                    if reply.send(work.write_to(&config.path)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            state,
            send,
            result,
            worker,
            pending: false,
            retry: None,
            active: None,
            policy,
            seen_disable: 0,
            #[cfg(feature = "gtk4")]
            mutations: Vec::new(),
        })
    }

    #[cfg(feature = "gtk4")]
    pub(crate) fn policy_control(&self) -> PolicyControl {
        PolicyControl(Arc::downgrade(&self.policy))
    }

    fn cancel_automatic(&mut self) {
        if let Some(active) = &self.active {
            // Failed drops the automatic observation only; it cannot create,
            // clear or flush a point. Keep the verified manual source live.
            self.state
                .observe(active.epoch, Observation::Failed, Instant::now());
        }
    }

    /// Serialize the decision to record an automatic point with policy
    /// publication. This is the control thread, and no file I/O is done here.
    fn with_policy<T>(&mut self, act: impl FnOnce(&mut Self, Option<&LivePolicy>) -> T) -> T {
        let mailbox = Arc::clone(&self.policy);
        let live = mailbox.lock().ok();
        let current = live.as_deref();
        if let Some(current) = current {
            if !current.storage_ready
                || !current.wanted.enabled
                || self.seen_disable != current.disabled_at
            {
                self.cancel_automatic();
            }
            self.seen_disable = current.disabled_at;
        } else {
            self.cancel_automatic();
        }
        act(self, current)
    }

    fn storage_status(&mut self, ready: bool) {
        if let Ok(mut mailbox) = self.policy.lock() {
            mailbox.storage_ready = ready;
        }
        if !ready {
            self.cancel_automatic();
        }
    }

    pub fn begin(
        &mut self,
        epoch: u64,
        track: &Track,
        source: Format,
        total: Option<u64>,
        metadata: Option<&Metadata>,
    ) {
        let start = track.key.range.start;
        let candidate =
            metadata.and_then(|metadata| source_identity(track, source, total, metadata));
        self.with_policy(|coordinator, live| {
            let threshold = live.and_then(|policy| policy.for_epoch(epoch));
            let automatic = threshold
                .and(candidate.as_ref())
                .map(|(identity, _)| identity.clone());
            coordinator
                .state
                .begin_with_min_duration(epoch, automatic, Instant::now(), threshold);
            coordinator.active = candidate.map(|(_identity, source_len)| Active {
                epoch,
                source_start: start,
                source_len,
                #[cfg(feature = "gtk4")]
                identity: _identity,
                #[cfg(feature = "gtk4")]
                key: track.key.clone(),
            });
        });
    }

    #[cfg(feature = "gtk4")]
    pub fn set_manual(
        &mut self,
        epoch: u64,
        key: &TrackKey,
        position: u64,
        divisor: u64,
    ) -> io::Result<bool> {
        let active = self
            .active
            .as_ref()
            .filter(|active| active.epoch == epoch && active.key == *key)
            .ok_or_else(|| {
                io::Error::other("The current track is not a verified seekable local file")
            })?;
        self.state
            .set_manual(active.identity.clone(), active.position(position, divisor))
    }

    #[cfg(feature = "gtk4")]
    pub fn clear(&mut self, key: &TrackKey) -> io::Result<bool> {
        if !self.state.clear(key) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "There is no bookmark for this track",
            ));
        }
        if let Some(active) = self.active.as_ref().filter(|active| active.key == *key) {
            // Keep the exact loaded source usable for a manual Set, but don't
            // resurrect a user-cleared auto point in this same playing epoch.
            self.state
                .observe(active.epoch, Observation::Failed, Instant::now());
        }
        Ok(true)
    }

    #[cfg(feature = "gtk4")]
    pub fn reply_after_mutation(&mut self, reply: Reply, change: io::Result<bool>) {
        match change {
            Err(error) => {
                let _ = reply.send(Err(error.to_string()));
            }
            Ok(_) if self.state.flush_snapshot().is_none() => {
                let _ = reply.send(Ok(()));
            }
            Ok(_) => self.mutations.push(reply),
        }
    }

    #[cfg(feature = "gtk4")]
    fn resolve_mutations(&mut self, result: Result<(), String>) {
        for reply in self.mutations.drain(..) {
            let _ = reply.send(result.clone());
        }
    }

    #[cfg(feature = "gtk4")]
    pub fn resume_point(&self, track: &Track, loaded: &LoadedSource) -> io::Result<u64> {
        let (identity, _) = source_identity(
            track,
            loaded.decoder.format(),
            loaded.decoder.total_frames(),
            &loaded.metadata,
        )
        .ok_or_else(|| io::Error::other("Bookmark resume requires a verified finite local file"))?;
        self.state.resume_point(&identity).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "No bookmark matches this exact file and track range",
            )
        })
    }

    pub fn position(&mut self, epoch: u64, relative: u64, divisor: u64, seek: bool) {
        self.with_policy(|coordinator, _| {
            if let Some(active) = coordinator
                .active
                .as_ref()
                .filter(|active| active.epoch == epoch)
            {
                let pos = active.position(relative, divisor);
                let observed = if seek {
                    Observation::Seeked(pos)
                } else {
                    Observation::Progress(pos)
                };
                coordinator.state.observe(epoch, observed, Instant::now());
            }
        });
    }

    pub fn event(&mut self, observation: Observation) {
        self.with_policy(|coordinator, _| {
            if let Some(active) = &coordinator.active {
                coordinator
                    .state
                    .observe(active.epoch, observation, Instant::now());
                if matches!(
                    observation,
                    Observation::Stopped | Observation::Ended | Observation::Failed
                ) {
                    coordinator.active = None;
                }
            }
        });
    }

    pub fn pulse(&mut self) {
        match self.result.try_recv() {
            Ok(Ok(commit)) => {
                self.pending = false;
                self.storage_status(true);
                if self.state.acknowledge_flush(&commit) {
                    #[cfg(feature = "gtk4")]
                    self.resolve_mutations(Ok(()));
                }
            }
            Ok(Err(err)) => {
                self.pending = false;
                self.storage_status(false);
                self.retry = Some(Instant::now() + RETRY_DELAY);
                eprintln!("deadbeef-ng: cannot save playback bookmark: {err}");
                #[cfg(feature = "gtk4")]
                self.resolve_mutations(Err(format!(
                    "Bookmark changed in this run, but could not be saved: {err}"
                )));
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.storage_status(false);
                #[cfg(feature = "gtk4")]
                self.resolve_mutations(Err("Bookmark storage is not responding".into()));
                return;
            }
        }
        if !self.pending && self.retry.is_none_or(|next| Instant::now() >= next) {
            if let Some(work) = self.state.flush_snapshot() {
                self.pending = self.send.try_send(work).is_ok();
            }
        }
    }

    pub fn shutdown(mut self) {
        self.event(Observation::Stopped);
        // The last checkpoint must follow any older writes, even with the
        // controller stopping. This blocking handoff happens only at exit.
        if let Some(work) = self.state.flush_snapshot() {
            if self.pending {
                if let Ok(Ok(commit)) = self.result.recv() {
                    if self.state.acknowledge_flush(&commit) {
                        drop(self.send);
                        let _ = self.worker.join();
                        return;
                    }
                }
            }
            if self.send.send(work).is_ok() {
                if let Ok(Err(err)) = self.result.recv() {
                    eprintln!("deadbeef-ng: cannot save final playback bookmark: {err}");
                }
            }
        }
        drop(self.send);
        let _ = self.worker.join();
    }
}

fn source_identity(
    track: &Track,
    format: Format,
    total: Option<u64>,
    metadata: &Metadata,
) -> Option<(BookmarkSource, u64)> {
    let total = total?;
    let start = track.key.range.start;
    let end = track.key.range.end.unwrap_or(total);
    // Do not treat malformed virtual ranges ending after actual EOF as evidence.
    if end > total {
        return None;
    }
    let len = end.checked_sub(start)?;
    let identity =
        BookmarkSource::from_file_metadata(track.key.clone(), metadata, format.rate, len).ok()?;
    Some((identity, len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_plugin_api::{Encoding, TrackRange};

    #[test]
    fn autosave_requires_explicit_opt_in_and_a_real_state_path() {
        let mut prefs = Preferences::default();
        let paths = Paths::resolve(Some(std::path::Path::new("."))).unwrap();
        assert!(Config::from_preferences(&prefs, Some(&paths), false).is_none());
        prefs.set(Some("bookmarks"), "autosave", true.into());
        assert!(Config::from_preferences(&prefs, None, true).is_none());
        prefs.set(Some("bookmarks"), "min_duration_seconds", 120.into());
        let config = Config::from_preferences(&prefs, Some(&paths), false).unwrap();
        assert_eq!(config.path, paths.bookmarks());
        assert_eq!(config.policy.min_duration, Duration::from_secs(120));
    }

    #[cfg(feature = "gtk4")]
    struct LocalFixture {
        track: Track,
        format: Format,
        metadata: Metadata,
        source: BookmarkSource,
        frames: u64,
    }

    #[cfg(feature = "gtk4")]
    impl LocalFixture {
        fn new(root: &std::path::Path, name: &str, duration_seconds: u64) -> io::Result<Self> {
            let path = root.join(name);
            std::fs::write(&path, b"fixture identity only")?;
            let track = ddb_playlist::uri_track(path.to_str().unwrap());
            let format = Format {
                rate: 48_000,
                channels: 2,
                channel_mask: 0,
                encoding: Encoding::S32 { valid_bits: 16 },
            };
            let metadata = std::fs::metadata(path)?;
            let frames = duration_seconds * u64::from(format.rate);
            let source = BookmarkSource::from_file_metadata(
                track.key.clone(),
                &metadata,
                format.rate,
                frames,
            )?;
            Ok(Self {
                track,
                format,
                metadata,
                source,
                frames,
            })
        }

        fn begin(&self, coordinator: &mut Coordinator, epoch: u64) {
            coordinator.begin(
                epoch,
                &self.track,
                self.format,
                Some(self.frames),
                Some(&self.metadata),
            );
        }

        fn seek(&self, coordinator: &mut Coordinator, epoch: u64, seconds: u64) {
            coordinator.position(epoch, self.position(seconds), 1, true);
        }

        fn position(&self, seconds: u64) -> u64 {
            u64::from(self.format.rate) * seconds
        }
    }

    #[cfg(feature = "gtk4")]
    fn enabled_store(dir: &std::path::Path) -> io::Result<Coordinator> {
        Coordinator::start(Config {
            path: dir.join("bookmarks.json"),
            policy: BookmarkPolicy {
                min_duration: Duration::from_secs(60),
                ..BookmarkPolicy::default()
            },
            autosave: true,
        })
    }

    #[cfg(feature = "gtk4")]
    #[test]
    fn disabling_automatic_bookmarks_does_not_clear_a_point_or_block_manual() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fixture = LocalFixture::new(dir.path(), "a.wav", 180)?;
        let next = LocalFixture::new(dir.path(), "b.wav", 180)?;
        let mut coordinator = enabled_store(dir.path())?;
        let policy = coordinator.policy_control();
        fixture.begin(&mut coordinator, 3);
        fixture.seek(&mut coordinator, 3, 20);
        assert_eq!(
            coordinator.state.resume_point(&fixture.source),
            Some(fixture.position(20))
        );

        assert_eq!(
            policy.publish_after_save(AutoPolicy::new(false, 60)?, || 3),
            PolicyApply::Disabled
        );
        fixture.seek(&mut coordinator, 3, 45);
        coordinator.event(Observation::Paused);
        coordinator.event(Observation::Ended);
        assert_eq!(
            coordinator.state.resume_point(&fixture.source),
            Some(fixture.position(20))
        );

        next.begin(&mut coordinator, 4);
        next.seek(&mut coordinator, 4, 20);
        assert_eq!(coordinator.state.resume_point(&next.source), None);
        assert!(coordinator.set_manual(4, &next.track.key, next.position(35), 1)?);
        coordinator.shutdown();
        let saved = Bookmarks::load(
            &dir.path().join("bookmarks.json"),
            BookmarkPolicy {
                min_duration: Duration::from_secs(60),
                ..BookmarkPolicy::default()
            },
        )?;
        assert_eq!(
            saved.resume_point(&fixture.source),
            Some(fixture.position(20))
        );
        assert_eq!(saved.resume_point(&next.source), Some(next.position(35)));
        assert_eq!(
            policy.publish_after_save(AutoPolicy::new(true, 60)?, || 5),
            PolicyApply::Unavailable
        );
        Ok(())
    }

    #[cfg(feature = "gtk4")]
    #[test]
    fn confirmed_threshold_applies_to_a_new_epoch_not_an_active_reopen() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let a = LocalFixture::new(dir.path(), "a.wav", 90)?;
        let b = LocalFixture::new(dir.path(), "b.wav", 90)?;
        let c = LocalFixture::new(dir.path(), "c.wav", 90)?;
        let mut coordinator = enabled_store(dir.path())?;
        let policy = coordinator.policy_control();
        a.begin(&mut coordinator, 7);
        assert_eq!(
            policy.publish_after_save(AutoPolicy::new(true, 120)?, || 7),
            PolicyApply::NextEligible
        );
        a.begin(&mut coordinator, 7); // same epoch reopen, not a new start
        a.seek(&mut coordinator, 7, 30);
        assert_eq!(
            coordinator.state.resume_point(&a.source),
            Some(a.position(30))
        );
        coordinator.event(Observation::Stopped);
        b.begin(&mut coordinator, 8);
        b.seek(&mut coordinator, 8, 30);
        assert_eq!(coordinator.state.resume_point(&b.source), None);
        assert_eq!(
            policy.publish_after_save(AutoPolicy::new(true, 60)?, || 8),
            PolicyApply::NextEligible
        );
        b.begin(&mut coordinator, 8);
        b.seek(&mut coordinator, 8, 40);
        assert_eq!(coordinator.state.resume_point(&b.source), None);
        coordinator.event(Observation::Stopped);
        c.begin(&mut coordinator, 9);
        assert_eq!(coordinator.state.resume_point(&c.source), None);
        c.seek(&mut coordinator, 9, 25);
        assert_eq!(
            coordinator.state.resume_point(&c.source),
            Some(c.position(25))
        );
        assert_eq!(
            coordinator.state.resume_point(&a.source),
            Some(a.position(30))
        );
        coordinator.shutdown();
        Ok(())
    }

    #[cfg(feature = "gtk4")]
    #[test]
    fn rapid_disable_enable_is_not_lost_and_cannot_rearm_the_current_epoch() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let a = LocalFixture::new(dir.path(), "a.wav", 180)?;
        let b = LocalFixture::new(dir.path(), "b.wav", 180)?;
        let mut coordinator = enabled_store(dir.path())?;
        let policy = coordinator.policy_control();
        a.begin(&mut coordinator, 3);
        a.seek(&mut coordinator, 3, 20);
        assert_eq!(
            policy.publish_after_save(AutoPolicy::new(false, 60)?, || 3),
            PolicyApply::Disabled
        );
        assert_eq!(
            policy.publish_after_save(AutoPolicy::new(true, 60)?, || 3),
            PolicyApply::NextEligible
        );
        assert_eq!(
            policy.publish_after_save(AutoPolicy::new(true, 60)?, || panic!("no-op epoch probe")),
            PolicyApply::Unchanged
        );
        a.seek(&mut coordinator, 3, 40);
        a.begin(&mut coordinator, 3);
        coordinator.event(Observation::Paused);
        assert_eq!(
            coordinator.state.resume_point(&a.source),
            Some(a.position(20))
        );
        coordinator.event(Observation::Stopped);
        b.begin(&mut coordinator, 4);
        coordinator.position(4, b.position(20), 1, false);
        assert_eq!(coordinator.state.resume_point(&b.source), None);
        b.seek(&mut coordinator, 4, 25);
        assert_eq!(
            coordinator.state.resume_point(&b.source),
            Some(b.position(25))
        );
        coordinator.shutdown();
        Ok(())
    }

    #[cfg(feature = "gtk4")]
    #[test]
    fn unavailable_storage_blocks_automatic_observations() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let a = LocalFixture::new(dir.path(), "a.wav", 180)?;
        let mut coordinator = enabled_store(dir.path())?;
        let policy = coordinator.policy_control();
        a.begin(&mut coordinator, 2);
        coordinator.storage_status(false);
        assert_eq!(
            policy.publish_after_save(AutoPolicy::new(true, 120)?, || 2),
            PolicyApply::Unavailable
        );
        a.seek(&mut coordinator, 2, 25);
        assert_eq!(coordinator.state.resume_point(&a.source), None);
        coordinator.storage_status(true);
        a.seek(&mut coordinator, 2, 35);
        assert_eq!(coordinator.state.resume_point(&a.source), None);
        a.begin(&mut coordinator, 3);
        a.seek(&mut coordinator, 3, 45);
        assert_eq!(
            coordinator.state.resume_point(&a.source),
            Some(a.position(45))
        );
        coordinator.shutdown();
        Ok(())
    }

    #[test]
    fn flushes_observed_ranged_dsd_in_source_clock_without_modifying_the_file() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let media = dir.path().join("synthetic.dsf");
        std::fs::write(&media, b"identity only, no sample parsing")?;
        let path = dir.path().join("bookmarks.json");
        let mut track = ddb_playlist::uri_track(media.to_str().unwrap());
        track.key.range = TrackRange {
            start: 19,
            end: Some(80_019),
        };
        let encoding = Format {
            rate: 2_822_400,
            channels: 2,
            channel_mask: 0,
            encoding: Encoding::DsdMsb,
        };
        let policy = BookmarkPolicy {
            min_duration: Duration::ZERO,
            min_position: Duration::ZERO,
            end_margin: Duration::ZERO,
            autosave_interval: Duration::from_secs(30),
        };
        let (_, meta) = ddb_vfs::open_local_with_metadata(&track.key.uri)?;
        let mut coordinator = Coordinator::start(Config {
            path: path.clone(),
            policy,
            autosave: true,
        })?;
        coordinator.begin(2, &track, encoding, Some(100_000), Some(&meta));
        coordinator.position(1, 1000, 16, false); // stale epoch, no write.
        coordinator.position(2, 0, 16, false); // rounded origin alone, no write.
        coordinator.position(2, 499, 16, false);
        coordinator.event(Observation::Paused);
        coordinator.pulse(); // Asynchronous write may already be in progress.
        coordinator.position(2, 700, 16, false);
        coordinator.shutdown(); // Newer revision must win.
        let source = BookmarkSource::from_file_metadata(track.key, &meta, encoding.rate, 80_000)?;
        assert_eq!(
            Bookmarks::load(&path, policy)?.resume_point(&source),
            Some(11_213)
        );
        assert_eq!(std::fs::read(media)?, b"identity only, no sample parsing");
        Ok(())
    }

    #[cfg(all(feature = "gtk4", feature = "null-output"))]
    #[test]
    fn manual_bookmark_is_durable_resumes_exact_local_file_and_rejects_replacement(
    ) -> io::Result<()> {
        use ddb_cli::Output;
        use ddb_core::{Command, Control, PlaybackStatus, Player, SeekTarget};
        use ddb_gtk4::files::{BookmarkAction, FileControl, FileReply, FileRequest};
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        struct StopThread(Arc<AtomicBool>, Option<JoinHandle<()>>);
        impl Drop for StopThread {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
                if let Some(worker) = self.1.take() {
                    let _ = worker.join();
                }
            }
        }
        fn wait_for(
            player: &Player,
            predicate: impl Fn(ddb_core::Playhead) -> bool,
        ) -> io::Result<()> {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if predicate(player.snapshot().playhead) {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(io::Error::other(format!(
                "Not ready: {:?}",
                player.snapshot().playhead
            )))
        }
        fn wave(samples: u32) -> Vec<u8> {
            let size = samples * 2;
            let mut file = b"RIFF".to_vec();
            file.extend((36 + size).to_le_bytes());
            file.extend(b"WAVEfmt ");
            file.extend(16_u32.to_le_bytes());
            file.extend(1_u16.to_le_bytes()); // PCM
            file.extend(1_u16.to_le_bytes());
            file.extend(8000_u32.to_le_bytes());
            file.extend(16000_u32.to_le_bytes());
            file.extend(2_u16.to_le_bytes());
            file.extend(16_u16.to_le_bytes());
            file.extend(b"data");
            file.extend(size.to_le_bytes());
            file.resize((44 + size) as usize, 0x01);
            file
        }

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("witness.wav");
        let native_len = 40_000;
        let wav = wave(native_len);
        std::fs::write(&path, &wav)?;
        let paths = Paths::resolve(Some(dir.path()))?;
        let prefs = Preferences::default();
        let (output, options, profile) =
            crate::preferences::audio_setup(Some(Output::Null), None, &prefs)?;
        let player = Arc::new(Player::new());
        let tab = player.snapshot().active.unwrap();
        let track = ddb_playlist::uri_track(path.to_str().unwrap());
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![track.clone()],
        })?;
        let entry = player.snapshot().tabs[0].entries[0].id;
        let config = Config::from_preferences(&prefs, Some(&paths), true).unwrap();
        assert!(!config.autosave);
        let stop = Arc::new(AtomicBool::new(false));
        let start = crate::playback::start(
            player.clone(),
            stop.clone(),
            output,
            crate::playback::Startup {
                output_binding: crate::output_binding::OutputBinding::Ordinary,
                options,
                profile,
                dither: ddb_audio::DitherMode::Off,
                pcm_rate_policy: Ok(ddb_audio::PcmRatePolicy::Original),
                pcm_precision_policy: Ok(ddb_audio::PcmPrecisionPolicy::default()),
                dsp: crate::dsp_settings::Settings::default().prepare(),
                bookmarks: Some(config),
                #[cfg(feature = "dsd")]
                dsd_pcm_fir: Ok(None),
                headless: false,
                visual: None,
            },
        )?;
        let _stop = StopThread(stop, Some(start.audio));
        let files = crate::files::GtkFiles::new(player.clone()).with_bookmarks(start.bookmarks);
        let request = |action| {
            files
                .execute(FileRequest::Bookmark {
                    action,
                    entry,
                    key: track.key.clone(),
                })
                .map_err(io::Error::other)
        };
        assert!(request(BookmarkAction::SetCurrent).is_err());
        assert!(!paths.bookmarks().exists());
        player.apply(Command::PlayEntry(entry))?;
        wait_for(&player, |h| h.rate_hz == 8000 && h.seekable)?;
        let epoch = player.snapshot().playhead.epoch;
        player.apply(Command::Seek {
            epoch,
            target: SeekTarget::AbsoluteFrames(8000),
        })?;
        wait_for(&player, |h| h.position_frames >= 8500)?;
        player.apply(Command::Pause)?;
        wait_for(&player, |h| h.status == PlaybackStatus::Paused)?;
        assert!(matches!(
            request(BookmarkAction::SetCurrent)?,
            FileReply::Done
        ));
        let (_, meta) = ddb_vfs::open_local_with_metadata(&track.key.uri)?;
        let source =
            BookmarkSource::from_file_metadata(track.key.clone(), &meta, 8000, native_len.into())?;
        let saved = Bookmarks::load(&paths.bookmarks(), BookmarkPolicy::default())?
            .resume_point(&source)
            .expect("success means the save is already durable");
        assert!(saved >= 8500, "{saved}");
        player.apply(Command::Stop)?;
        wait_for(&player, |h| h.status == PlaybackStatus::Stopped)?;
        assert!(matches!(request(BookmarkAction::Resume)?, FileReply::Done));
        let head = player.snapshot().playhead;
        assert_eq!(head.entry, Some(entry));
        assert!(
            head.position_frames >= saved && head.position_frames < saved + 512,
            "{head:?}"
        );
        assert_eq!(std::fs::read(&path)?, wav);
        player.apply(Command::Stop)?;
        wait_for(&player, |h| h.status == PlaybackStatus::Stopped)?;
        std::fs::rename(&path, dir.path().join("old.wav"))?;
        std::fs::write(&path, &wav)?; // same contents but a different physical source
        let before = player.snapshot().playhead;
        assert!(request(BookmarkAction::Resume)
            .unwrap_err()
            .to_string()
            .contains("exact file"));
        assert_eq!(player.snapshot().playhead, before);
        assert!(matches!(request(BookmarkAction::Clear)?, FileReply::Done));
        assert_eq!(
            Bookmarks::load(&paths.bookmarks(), BookmarkPolicy::default())?.resume_point(&source),
            None
        );
        Ok(())
    }

    #[test]
    fn corrupt_state_is_not_written_over() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bookmarks.json");
        std::fs::write(&path, b"broken legacy state")?;
        let config = Config {
            path: path.clone(),
            policy: BookmarkPolicy::default(),
            autosave: true,
        };
        assert!(Coordinator::start(config).is_err());
        assert_eq!(std::fs::read(path)?, b"broken legacy state");
        Ok(())
    }
}
