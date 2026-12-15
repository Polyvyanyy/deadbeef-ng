//! Local, opt-in resume points in a track's native source clock.
use crate::player::session::write_atomic;
use ddb_plugin_api::{TrackKey, TrackRange};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashSet, VecDeque},
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const MAX_RECORDS: usize = 512;
const MAX_URI_BYTES: usize = 2048;
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BookmarkPolicy {
    pub min_duration: Duration,
    pub min_position: Duration,
    pub end_margin: Duration,
    pub autosave_interval: Duration,
}

impl Default for BookmarkPolicy {
    fn default() -> Self {
        Self {
            min_duration: Duration::from_secs(10 * 60),
            min_position: Duration::from_secs(15),
            end_margin: Duration::from_secs(15),
            autosave_interval: Duration::from_secs(30),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct SourceStamp {
    device: u64,
    inode: u64,
    bytes: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "TrackRange")]
struct RangeWire {
    start: u64,
    end: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "TrackKey")]
struct KeyWire {
    uri: String,
    stream: Option<u32>,
    #[serde(with = "RangeWire")]
    range: TrackRange,
}

/// Evidence for a seekable, finite local source. Supply metadata from the actual
/// open file, not from a separate path probe. Positions are relative to the range
/// start in decoder source frames (DSD bits), never PCM output/DoP wire frames.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BookmarkSource {
    #[serde(with = "KeyWire")]
    key: TrackKey,
    source_stamp: SourceStamp,
    rate_hz: u32,
    length_frames: u64,
}

impl BookmarkSource {
    /// Use the decoder's exact native clock and known track length. The caller
    /// must also confirm that this decoder is seekable before constructing it.
    #[cfg(unix)]
    pub fn from_file_metadata(
        key: TrackKey,
        metadata: &fs::Metadata,
        rate_hz: u32,
        length_frames: u64,
    ) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        if !metadata.is_file() {
            return Err(invalid("bookmarks require an open regular media file"));
        }
        let source = Self {
            key,
            source_stamp: SourceStamp {
                device: metadata.dev(),
                inode: metadata.ino(),
                bytes: metadata.len(),
                modified: (metadata.mtime(), metadata.mtime_nsec()),
                changed: (metadata.ctime(), metadata.ctime_nsec()),
            },
            rate_hz,
            length_frames,
        };
        source.validate()?;
        Ok(source)
    }

    fn validate(&self) -> io::Result<()> {
        let key = &self.key;
        let file_url_has_suffix = key
            .uri
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"))
            && key.uri.contains(['?', '#']);
        if file_url_has_suffix
            || key.uri.len() > MAX_URI_BYTES
            || key.uri.chars().any(char::is_control)
            || !ddb_vfs::local_path(&key.uri).is_ok_and(|path| path.is_absolute())
            || self.rate_hz == 0
            || self.length_frames == 0
            || key.range.start.checked_add(self.length_frames).is_none()
            || key
                .range
                .end
                .is_some_and(|end| end.checked_sub(key.range.start) != Some(self.length_frames))
        {
            return Err(invalid(
                "bookmark source must be a finite local track with an exact clock",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Observation {
    /// Confirmed decoder position relative to the start of the track range.
    Progress(u64),
    /// An applied seek, not merely a request. Backwards moves require this event.
    Seeked(u64),
    Paused,
    Stopped,
    Ended,
    Failed,
}

#[derive(Serialize, Deserialize)]
struct Record {
    source: BookmarkSource,
    frames: u64,
}

#[derive(Serialize, Deserialize)]
struct Stored<T> {
    version: u8,
    records: T,
}

struct Active {
    source: BookmarkSource,
    position: Option<u64>,
    checkpoint: Instant,
}

pub struct Bookmarks {
    records: VecDeque<Record>,
    policy: BookmarkPolicy,
    epoch: Option<u64>,
    active: Option<Active>,
    dirty: bool,
}

impl Default for Bookmarks {
    fn default() -> Self {
        Self::new(BookmarkPolicy::default()).expect("valid default bookmark policy")
    }
}

impl Bookmarks {
    pub fn new(policy: BookmarkPolicy) -> io::Result<Self> {
        if policy.autosave_interval.is_zero() {
            return Err(invalid("bookmark autosave interval must be positive"));
        }
        Ok(Self {
            records: VecDeque::new(),
            policy,
            epoch: None,
            active: None,
            dirty: false,
        })
    }

    /// Restore only saved points, never a playing epoch or seek action.
    pub fn load(path: &Path, policy: BookmarkPolicy) -> io::Result<Self> {
        let mut result = Self::new(policy)?;
        let Some(file) = regular_if_present(path)? else {
            return Ok(result);
        };
        let mut bytes = Vec::new();
        fs::File::open(file)?
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(invalid("bookmark file exceeds its size limit"));
        }
        let stored: Stored<VecDeque<Record>> =
            serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        if stored.version != 1 || stored.records.len() > MAX_RECORDS {
            return Err(invalid("unsupported bookmark state"));
        }
        let mut seen = HashSet::new();
        for record in &stored.records {
            record.source.validate()?;
            if record.frames == 0
                || record.frames >= record.source.length_frames
                || !seen.insert(&record.source.key)
            {
                return Err(invalid("invalid or duplicate bookmark"));
            }
        }
        result.records = stored.records;
        Ok(result)
    }

    /// Write a changed snapshot atomically and retain it as dirty on failure.
    /// Call off the playback / audio thread.
    pub fn save_if_dirty(&mut self, path: &Path) -> io::Result<bool> {
        if !self.dirty {
            return Ok(false);
        }
        let data = serde_json::to_vec(&Stored {
            version: 1,
            records: &self.records,
        })
        .map_err(io::Error::other)?;
        if data.len() as u64 >= MAX_FILE_BYTES {
            return Err(invalid("bookmark file exceeds its size limit"));
        }
        let file = regular_if_present(path)?;
        write_atomic(file.as_deref().unwrap_or(path), |out| {
            out.write_all(&data)?;
            out.write_all(b"\n")
        })?;
        self.dirty = false;
        Ok(true)
    }

    /// Offer a relative position for this confirmed source, not a seek request.
    /// A changed source identity, range, clock, or duration never resumes.
    pub fn resume_point(&self, source: &BookmarkSource) -> Option<u64> {
        self.records
            .iter()
            .find(|record| record.source == *source)
            .map(|record| record.frames)
            .filter(|position| self.eligible(source) && self.in_resume_window(source, *position))
    }

    pub fn clear(&mut self, key: &TrackKey) -> bool {
        if let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.source.key == *key)
        {
            active.position = None;
        }
        let before = self.records.len();
        self.records.retain(|record| record.source.key != *key);
        let changed = self.records.len() != before;
        self.dirty |= changed;
        changed
    }

    /// Bind a new epoch after confirming the source. Pass None for ineligible
    /// playback to invalidate old reports. The caller closes previous epochs with
    /// Stopped/Ended/Failed before beginning the next one.
    pub fn begin(&mut self, epoch: u64, source: Option<BookmarkSource>, now: Instant) -> bool {
        if self.epoch.is_some_and(|previous| epoch <= previous) {
            return false;
        }
        self.epoch = Some(epoch);
        self.active = source
            .filter(|source| source.validate().is_ok() && self.eligible(source))
            .map(|source| Active {
                source,
                position: None,
                checkpoint: now,
            });
        self.active.is_some()
    }

    /// Apply a confirmed event for the active epoch; return whether saved points
    /// changed. This method does not open files, save, seek, or start playback.
    pub fn observe(&mut self, epoch: u64, event: Observation, now: Instant) -> bool {
        if self.epoch != Some(epoch) {
            return false;
        }
        let Some(mut active) = self.active.take() else {
            return false;
        };
        let mut keep_active = true;
        let changed = match event {
            Observation::Progress(pos)
                if pos <= active.source.length_frames
                    && (pos != 0 || active.position.is_some())
                    && active.position.is_none_or(|current| pos >= current) =>
            {
                active.position = Some(pos);
                if now.saturating_duration_since(active.checkpoint) >= self.policy.autosave_interval
                {
                    active.checkpoint = now;
                    self.checkpoint(&active, false)
                } else {
                    false
                }
            }
            Observation::Seeked(pos) if pos <= active.source.length_frames => {
                active.position = Some(pos);
                active.checkpoint = active.checkpoint.max(now);
                self.checkpoint(&active, true)
            }
            Observation::Paused => {
                active.checkpoint = active.checkpoint.max(now);
                self.checkpoint(&active, false)
            }
            Observation::Stopped => {
                keep_active = false;
                self.checkpoint(&active, false)
            }
            Observation::Ended => {
                keep_active = false;
                self.clear_source(&active.source)
            }
            Observation::Failed => {
                keep_active = false;
                false
            }
            _ => false,
        };
        if keep_active {
            self.active = Some(active);
        }
        self.dirty |= changed;
        changed
    }

    fn eligible(&self, source: &BookmarkSource) -> bool {
        at_least(
            source.length_frames,
            source.rate_hz,
            self.policy.min_duration,
        )
    }

    fn in_resume_window(&self, source: &BookmarkSource, pos: u64) -> bool {
        pos != 0
            && pos < source.length_frames
            && at_least(pos, source.rate_hz, self.policy.min_position)
            && at_least(
                source.length_frames - pos,
                source.rate_hz,
                self.policy.end_margin,
            )
    }

    fn clear_source(&mut self, source: &BookmarkSource) -> bool {
        self.records
            .iter()
            .position(|record| record.source == *source)
            .and_then(|i| self.records.remove(i))
            .is_some()
    }

    fn checkpoint(&mut self, active: &Active, explicit_seek: bool) -> bool {
        let Some(pos) = active.position else {
            return false;
        };
        let source = &active.source;
        if !self.in_resume_window(source, pos) {
            // An early pause/stop after opening from the beginning must not
            // erase meaningful progress; an explicit seek or near-EOF can.
            return (explicit_seek
                || pos == source.length_frames
                || !at_least(
                    source.length_frames - pos,
                    source.rate_hz,
                    self.policy.end_margin,
                ))
                && self.clear_source(source);
        }
        if let Some(index) = self
            .records
            .iter()
            .position(|record| record.source.key == source.key)
        {
            let old = &self.records[index];
            if old.source == *source && old.frames == pos {
                return false;
            }
            self.records.remove(index);
        }
        if self.records.len() == MAX_RECORDS {
            self.records.pop_front();
        }
        self.records.push_back(Record {
            source: source.clone(),
            frames: pos,
        });
        true
    }
}

fn at_least(frames: u64, rate: u32, duration: Duration) -> bool {
    u128::from(frames) * 1_000_000_000 >= duration.as_nanos() * u128::from(rate)
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

fn regular_if_present(path: &Path) -> io::Result<Option<PathBuf>> {
    match fs::symlink_metadata(path) {
        Ok(_) => {
            let file = fs::canonicalize(path)?;
            if !fs::metadata(&file)?.is_file() {
                return Err(invalid("bookmark state is not a regular file"));
            }
            Ok(Some(file))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::config::Paths;

    const RATE: u32 = 44_100;
    const ONE_SEC: u64 = RATE as u64;
    const LONG: u64 = 1200 * ONE_SEC;

    fn key(path: &Path, stream: Option<u32>, start: u64, end: Option<u64>) -> TrackKey {
        TrackKey {
            uri: path.to_str().unwrap().to_owned(),
            stream,
            range: TrackRange { start, end },
        }
    }

    fn source(path: &Path, key: TrackKey, rate: u32, frames: u64) -> io::Result<BookmarkSource> {
        let file = fs::File::open(path)?;
        BookmarkSource::from_file_metadata(key, &file.metadata()?, rate, frames)
    }

    #[test]
    fn checkpointing_is_thresholded_epoch_scoped_and_opt_in_after_reload() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths {
            preferences: dir.path().join("preferences.json"),
            session: dir.path().join("session.json"),
        };
        let state = paths.bookmarks();
        assert_eq!(state, dir.path().join("bookmarks.json"));
        let media = dir.path().join("synthetic.flac");
        fs::write(&media, b"synthetic metadata witness")?;
        let source_key = key(&media, None, 0, None);
        let long = source(&media, source_key.clone(), RATE, LONG)?;
        let short = source(&media, source_key, RATE, 60 * ONE_SEC)?;
        let mut bookmarks = Bookmarks::load(&state, BookmarkPolicy::default())?;
        let now = Instant::now();
        let at = |seconds| now + Duration::from_secs(seconds);
        assert!(!bookmarks.begin(1, Some(short), now));
        assert!(!bookmarks.observe(1, Observation::Progress(40 * ONE_SEC), at(40)));
        assert!(!bookmarks.save_if_dirty(&state)?);
        assert!(!state.exists());

        assert!(bookmarks.begin(2, Some(long.clone()), at(40)));
        assert!(!bookmarks.observe(2, Observation::Progress(10 * ONE_SEC), at(50)));
        assert!(!bookmarks.observe(2, Observation::Paused, at(50)));
        assert!(!bookmarks.observe(2, Observation::Progress(35 * ONE_SEC), at(79)));
        assert!(bookmarks.observe(2, Observation::Progress(36 * ONE_SEC), at(80)));
        assert_eq!(bookmarks.resume_point(&long), Some(36 * ONE_SEC));
        assert!(bookmarks.save_if_dirty(&state)?);
        assert!(!state.with_file_name("session.json").exists());
        assert!(!state.with_file_name("preferences.json").exists());
        assert!(!bookmarks.save_if_dirty(&state)?);

        let seek = 21 * ONE_SEC + 17;
        assert!(bookmarks.observe(2, Observation::Seeked(seek), at(81)));
        assert!(!bookmarks.observe(2, Observation::Progress(20 * ONE_SEC), at(82)));
        assert!(!bookmarks.observe(1, Observation::Ended, at(82)));
        assert!(!bookmarks.begin(1, Some(long.clone()), at(82)));
        let stop = seek + 41;
        assert!(!bookmarks.observe(2, Observation::Progress(stop), at(83)));
        assert!(bookmarks.observe(2, Observation::Stopped, at(83)));
        assert!(!bookmarks.observe(2, Observation::Ended, at(84)));
        assert!(bookmarks.save_if_dirty(&state)?);

        let mut reopened = Bookmarks::load(&state, BookmarkPolicy::default())?;
        assert_eq!(reopened.resume_point(&long), Some(stop));
        assert!(!reopened.observe(1, Observation::Stopped, at(85)));
        assert!(reopened.begin(1, Some(long.clone()), at(85)));
        assert!(!reopened.observe(1, Observation::Stopped, at(85)));
        assert_eq!(reopened.resume_point(&long), Some(stop));

        assert!(reopened.begin(2, Some(long.clone()), at(90)));
        assert!(!reopened.observe(2, Observation::Progress(40 * ONE_SEC), at(93)));
        assert!(reopened.observe(2, Observation::Paused, at(93)));
        assert_eq!(reopened.resume_point(&long), Some(40 * ONE_SEC));
        assert!(!reopened.observe(2, Observation::Failed, at(94)));
        assert!(reopened.begin(3, Some(long.clone()), at(97)));
        assert!(reopened.observe(3, Observation::Ended, at(98)));
        assert_eq!(reopened.resume_point(&long), None);
        assert!(reopened.save_if_dirty(&state)?);
        assert_eq!(
            Bookmarks::load(&state, BookmarkPolicy::default())?.resume_point(&long),
            None
        );
        Ok(())
    }

    #[test]
    fn exact_chapter_range_and_open_file_identity_are_required() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let media = dir.path().join("chaptered.m4b");
        fs::write(&media, b"first representation")?;
        let chapter_key = key(&media, Some(2), LONG, Some(2 * LONG));
        let chapter = source(&media, chapter_key.clone(), RATE, LONG)?;
        let before = source(&media, key(&media, Some(2), 0, Some(LONG)), RATE, LONG)?;
        let parallel = source(
            &media,
            key(&media, Some(3), LONG, Some(2 * LONG)),
            RATE,
            LONG,
        )?;
        let other_clock = source(&media, chapter_key.clone(), 48_000, LONG)?;
        assert!(source(&media, chapter_key.clone(), RATE, LONG + 1).is_err());

        let mut book = Bookmarks::default();
        let now = Instant::now();
        assert!(book.begin(1, Some(chapter.clone()), now));
        let relative = 17 * ONE_SEC + 9;
        assert!(book.observe(1, Observation::Seeked(relative), now));
        assert_eq!(book.resume_point(&chapter), Some(relative));
        assert_eq!(book.resume_point(&before), None);
        assert_eq!(book.resume_point(&parallel), None);
        assert_eq!(book.resume_point(&other_clock), None);
        assert!(book.observe(1, Observation::Seeked(LONG - 2 * ONE_SEC), now));
        assert_eq!(book.resume_point(&chapter), None);
        assert!(book.observe(1, Observation::Seeked(relative), now));

        let replacement = dir.path().join("replacement");
        fs::write(&replacement, b"first representatioN")?;
        fs::rename(replacement, &media)?;
        let changed = source(&media, chapter_key, RATE, LONG)?;
        assert_eq!(book.resume_point(&changed), None);
        assert_eq!(book.resume_point(&chapter), Some(relative));
        assert!(book.begin(2, Some(changed.clone()), now));
        assert!(!book.observe(1, Observation::Seeked(relative + 1), now));
        assert!(book.observe(2, Observation::Seeked(relative + 7), now));
        assert_eq!(book.resume_point(&chapter), None);
        assert_eq!(book.resume_point(&changed), Some(relative + 7));

        let remote = TrackKey {
            uri: "https://example.invalid/podcast".into(),
            ..changed.key.clone()
        };
        assert!(source(&media, remote, RATE, LONG).is_err());
        Ok(())
    }

    #[test]
    fn bookmark_history_is_bounded_and_evicts_the_oldest_checkpoint() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let media = dir.path().join("fixture.flac");
        fs::write(&media, b"synthetic")?;
        let first = source(&media, key(&media, Some(0), 0, None), RATE, LONG)?;
        let mut book = Bookmarks::default();
        let now = Instant::now();
        for index in 0..=MAX_RECORDS {
            let row = source(&media, key(&media, Some(index as u32), 0, None), RATE, LONG)?;
            assert!(book.begin(index as u64, Some(row), now));
            assert!(book.observe(index as u64, Observation::Seeked(30 * ONE_SEC), now));
        }
        assert_eq!(book.records.len(), MAX_RECORDS);
        assert_eq!(book.resume_point(&first), None);
        let recent = source(
            &media,
            key(&media, Some(MAX_RECORDS as u32), 0, None),
            RATE,
            LONG,
        )?;
        assert_eq!(book.resume_point(&recent), Some(30 * ONE_SEC));
        Ok(())
    }

    #[test]
    fn failed_storage_write_retains_checkpoint_and_invalid_data_is_not_loaded() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let media = dir.path().join("fixture.flac");
        fs::write(&media, b"synthetic")?;
        let source = source(&media, key(&media, None, 0, None), RATE, LONG)?;
        let now = Instant::now();
        let mut book = Bookmarks::default();
        assert!(book.begin(1, Some(source.clone()), now));
        assert!(book.observe(1, Observation::Seeked(18 * ONE_SEC), now));
        assert!(book.save_if_dirty(dir.path()).is_err());

        let state = dir.path().join("bookmarks.json");
        assert!(book.save_if_dirty(&state)?);
        assert_eq!(
            Bookmarks::load(&state, BookmarkPolicy::default())?.resume_point(&source),
            Some(18 * ONE_SEC)
        );
        fs::write(&state, br#"{"version":0,"records":[]}"#)?;
        assert!(Bookmarks::load(&state, BookmarkPolicy::default()).is_err());
        fs::write(&state, vec![b' '; MAX_FILE_BYTES as usize + 1])?;
        assert!(Bookmarks::load(&state, BookmarkPolicy::default()).is_err());
        Ok(())
    }
}
