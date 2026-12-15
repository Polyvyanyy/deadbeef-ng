//! Local, opt-in checkpoints. The playback controller supplies only positions
//! it has observed; serialization and replacement occur on a separate writer.
use ddb_core::{
    bookmarks::{
        BookmarkCommit, BookmarkFlush, BookmarkPolicy, BookmarkSource, Bookmarks, Observation,
    },
    config::{Paths, Preferences},
};
use ddb_plugin_api::{Format, Track};
use std::{
    fs::Metadata,
    io,
    path::PathBuf,
    sync::mpsc::{self, Receiver, SyncSender, TryRecvError},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const RETRY_DELAY: Duration = Duration::from_secs(10);

pub(crate) struct Config {
    path: PathBuf,
    policy: BookmarkPolicy,
}

impl Config {
    pub fn from_preferences(prefs: &Preferences, paths: Option<&Paths>) -> Option<Self> {
        let values = prefs.components.get("bookmarks")?;
        if values.get("autosave").and_then(|v| v.as_bool()) != Some(true) {
            return None;
        }
        let mut policy = BookmarkPolicy::default();
        if let Some(seconds) = values
            .get("min_duration_seconds")
            .and_then(|v| v.as_u64())
            .filter(|seconds| (60..=86_400).contains(seconds))
        {
            policy.min_duration = Duration::from_secs(seconds);
        }
        Some(Self {
            path: paths?.bookmarks(),
            policy,
        })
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
}

struct Active {
    epoch: u64,
    source_start: u64,
    source_len: u64,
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
        })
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
        // An explicit range requires a real source duration too: do not treat
        // malformed virtual ranges ending after EOF as valid resume evidence.
        let len = total
            .and_then(|total| {
                let end = track.key.range.end.unwrap_or(total);
                (end <= total).then_some(end)
            })
            .and_then(|end| end.checked_sub(start));
        let point = metadata.zip(len).and_then(|(metadata, len)| {
            BookmarkSource::from_file_metadata(track.key.clone(), metadata, source.rate, len).ok()
        });
        self.active = match (self.state.begin(epoch, point, Instant::now()), len) {
            (true, Some(source_len)) => Some(Active {
                epoch,
                source_start: start,
                source_len,
            }),
            _ => None,
        };
    }

    pub fn position(&mut self, epoch: u64, relative: u64, divisor: u64, seek: bool) {
        if let Some(active) = self.active.as_ref().filter(|active| active.epoch == epoch) {
            let pos = active.position(relative, divisor);
            let observed = if seek {
                Observation::Seeked(pos)
            } else {
                Observation::Progress(pos)
            };
            self.state.observe(epoch, observed, Instant::now());
        }
    }

    pub fn event(&mut self, observation: Observation) {
        if let Some(active) = &self.active {
            self.state
                .observe(active.epoch, observation, Instant::now());
            if matches!(
                observation,
                Observation::Stopped | Observation::Ended | Observation::Failed
            ) {
                self.active = None;
            }
        }
    }

    pub fn pulse(&mut self) {
        match self.result.try_recv() {
            Ok(Ok(commit)) => {
                self.pending = false;
                self.state.acknowledge_flush(&commit);
            }
            Ok(Err(err)) => {
                self.pending = false;
                self.retry = Some(Instant::now() + RETRY_DELAY);
                eprintln!("deadbeef-rs: cannot save playback bookmark: {err}");
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => return,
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
                    eprintln!("deadbeef-rs: cannot save final playback bookmark: {err}");
                }
            }
        }
        drop(self.send);
        let _ = self.worker.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_plugin_api::{Encoding, TrackRange};

    #[test]
    fn autosave_requires_explicit_opt_in_and_a_real_state_path() {
        let mut prefs = Preferences::default();
        let paths = Paths::resolve(Some(std::path::Path::new("."))).unwrap();
        assert!(Config::from_preferences(&prefs, Some(&paths)).is_none());
        prefs.set(Some("bookmarks"), "autosave", true.into());
        assert!(Config::from_preferences(&prefs, None).is_none());
        prefs.set(Some("bookmarks"), "min_duration_seconds", 120.into());
        let config = Config::from_preferences(&prefs, Some(&paths)).unwrap();
        assert_eq!(config.path, paths.bookmarks());
        assert_eq!(config.policy.min_duration, Duration::from_secs(120));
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

    #[test]
    fn corrupt_state_is_not_written_over() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bookmarks.json");
        std::fs::write(&path, b"broken legacy state")?;
        let config = Config {
            path: path.clone(),
            policy: BookmarkPolicy::default(),
        };
        assert!(Coordinator::start(config).is_err());
        assert_eq!(std::fs::read(path)?, b"broken legacy state");
        Ok(())
    }
}
