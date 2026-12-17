//! Durable library statistics and an off-audio-callback listen accumulator.
use super::*;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Read,
    io::Write,
    path::Component,
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MIN_LISTEN_NS: u128 = 240_000_000_000;
const NANOS_PER_SECOND: u128 = 1_000_000_000;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
struct Identity {
    uri: String,
    stream: Option<u32>,
    start: u64,
    end: Option<u64>,
}

impl Identity {
    fn from_track(key: &TrackKey) -> Self {
        Self {
            uri: normalized_uri(&key.uri),
            stream: key.stream,
            start: key.range.start,
            end: key.range.end,
        }
    }
}

fn normalized_uri(uri: &str) -> String {
    if let Ok(path) = ddb_vfs::local_path(uri) {
        let mut normalized = PathBuf::new();
        for component in path.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir
                    if matches!(
                        normalized.components().next_back(),
                        Some(Component::Normal(_))
                    ) =>
                {
                    normalized.pop();
                }
                Component::ParentDir if normalized.has_root() => {}
                other => normalized.push(other.as_os_str()),
            }
        }
        return normalized
            .into_os_string()
            .into_string()
            .unwrap_or_else(|_| uri.to_owned());
    }
    let Some((scheme, rest)) = uri.split_once("://") else {
        return uri.to_owned();
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return uri.to_owned();
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    let (auth, host) = authority
        .rsplit_once('@')
        .map_or(("", authority), |(auth, host)| {
            (&authority[..auth.len() + 1], host)
        });
    let scheme = scheme.to_ascii_lowercase();
    let host = host.to_ascii_lowercase();
    let host = match scheme.as_str() {
        "http" => host.strip_suffix(":80").unwrap_or(&host),
        _ => host.strip_suffix(":443").unwrap_or(&host),
    };
    let path = path.split('#').next().unwrap_or("");
    let leading_slash = if path.starts_with('/') { "" } else { "/" };
    format!("{scheme}://{auth}{host}{leading_slash}{path}")
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| now.as_secs())
}

#[derive(Default)]
pub(super) struct Statistics {
    values: BTreeMap<Identity, TrackStatistics>,
    current: Option<Identity>,
    elapsed_ns: u128,
    rate: u32,
    rate_frames: u128,
    qualified: bool,
    revision: u64,
}

#[derive(Deserialize, Serialize)]
struct Stored {
    version: u8,
    tracks: Vec<(Identity, TrackStatistics)>,
}

impl Statistics {
    pub(super) fn added(&mut self, track: &Track, now: u64) {
        let stats = self
            .values
            .entry(Identity::from_track(&track.key))
            .or_default();
        let before = *stats;
        stats.added_unix_secs.get_or_insert(now);
        if stats.rating.is_none() {
            stats.rating = track
                .tags
                .get("rating")
                .and_then(|v| v.first())
                .and_then(|v| v.parse::<u8>().ok())
                .filter(|value| *value <= 5);
        }
        if *stats != before {
            self.revision = self.revision.wrapping_add(1);
        }
    }

    pub(super) fn begin(&mut self, track: &Track) {
        self.current = Some(Identity::from_track(&track.key));
        self.elapsed_ns = 0;
        self.rate = 0;
        self.rate_frames = 0;
        self.qualified = false;
    }

    fn audible(&mut self, frames: u64, rate: u32, length: Option<u64>) -> bool {
        if self.qualified || rate == 0 || frames == 0 {
            return false;
        }
        let Some(key) = self.current.as_ref() else {
            return false;
        };
        if self.rate != rate {
            if self.rate != 0 {
                self.elapsed_ns = self.elapsed_ns.saturating_add(
                    self.rate_frames.saturating_mul(NANOS_PER_SECOND) / u128::from(self.rate),
                );
            }
            self.rate = rate;
            self.rate_frames = 0;
        }
        self.rate_frames = self.rate_frames.saturating_add(u128::from(frames));
        let elapsed = self
            .elapsed_ns
            .saturating_add(self.rate_frames.saturating_mul(NANOS_PER_SECOND) / u128::from(rate));
        // Compare same-rate frame totals directly to avoid truncating an
        // exactly-half listen below the qualification line.
        let half_reached = length.filter(|frames| *frames != 0).is_some_and(|length| {
            let carried_frames =
                self.elapsed_ns.saturating_mul(u128::from(rate)) / NANOS_PER_SECOND;
            self.rate_frames.saturating_add(carried_frames) >= u128::from(length).div_ceil(2)
        });
        if !half_reached && elapsed < MIN_LISTEN_NS {
            return false;
        }
        self.qualified = true;
        let now = unix_seconds();
        let entry = self.values.entry(key.clone()).or_default();
        entry.play_count = entry.play_count.saturating_add(1);
        entry.first_played_unix_secs.get_or_insert(now);
        entry.last_played_unix_secs = Some(now);
        self.revision = self.revision.wrapping_add(1);
        true
    }
}

impl State {
    pub(super) fn record_listen_progress(&mut self, from: u64, to: u64) {
        if self.restoring_saved || self.playhead.status != PlaybackStatus::Playing {
            return;
        }
        if to > from {
            self.failed_http_attempts = 0;
        }
        if self.statistics.audible(
            to.saturating_sub(from),
            self.playhead.rate_hz,
            self.playhead.length_frames,
        ) {
            if let Some(playing) = &self.playing {
                self.notify(Event::ListenQualified {
                    epoch: self.playhead.epoch,
                    entry: playing.id,
                    key: playing.track.key.clone(),
                });
            }
        }
    }

    pub(super) fn apply_playback_queue_change(
        &mut self,
        expected: &[EntryId],
        edit: QueueChange,
    ) -> io::Result<bool> {
        let (visible, raw_slots) =
            self.with_live_queue(|queue| (queue.entries.clone(), queue.indices.clone()));
        if visible.as_ref() != expected {
            return Err(bad("playback queue changed; review the visible rows again"));
        }
        match edit {
            QueueChange::Move { from, to } => {
                if from >= visible.len() || to >= visible.len() {
                    return Err(bad("playback queue move is out of range"));
                }
                if from == to {
                    return Ok(false);
                }
                let mut order = visible.to_vec();
                let entry = order.remove(from);
                order.insert(to, entry);
                if order.as_slice() == expected {
                    return Ok(false);
                }
                for (slot, entry) in raw_slots.into_iter().zip(order) {
                    self.queue[slot] = entry;
                }
                Ok(true)
            }
            QueueChange::Remove { positions } => {
                let mut indices = BTreeSet::new();
                for pos in positions {
                    let raw = *raw_slots
                        .get(pos)
                        .ok_or_else(|| bad("playback queue position is out of range"))?;
                    if !indices.insert(raw) {
                        return Err(bad("playback queue indices must be distinct"));
                    }
                }
                for raw in indices.iter().rev() {
                    self.queue.remove(*raw);
                }
                Ok(!indices.is_empty())
            }
            QueueChange::Clear => {
                for &raw in raw_slots.iter().rev() {
                    self.queue.remove(raw);
                }
                Ok(!raw_slots.is_empty())
            }
        }
    }

    pub(super) fn statistics_for(&self, key: &TrackKey) -> TrackStatistics {
        self.statistics
            .values
            .get(&Identity::from_track(key))
            .copied()
            .unwrap_or_default()
    }

    pub(super) fn added_tracks(&mut self, entries: &[Entry]) {
        let now = unix_seconds();
        for entry in entries {
            self.statistics.added(&entry.track, now);
        }
    }
}

/// Proof that this player, rather than the user, paused this exact occurrence.
#[derive(Debug)]
pub struct ScreenLockPause {
    epoch: u64,
    entry: EntryId,
    revision: u64,
    owner: Weak<()>,
}

/// An immutable view for ranking media library results off the player lock.
pub struct TrackStatisticsIndex(BTreeMap<Identity, TrackStatistics>);

impl TrackStatisticsIndex {
    pub fn get(&self, key: &TrackKey) -> TrackStatistics {
        self.0
            .get(&Identity::from_track(key))
            .copied()
            .unwrap_or_default()
    }
}

impl Player {
    /// Register when media was first seen by the library, not each time a
    /// playlist projects the same tracks. Normalize outside the player lock.
    pub fn record_library_additions(&self, keys: impl IntoIterator<Item = TrackKey>) {
        let identities: BTreeSet<_> = keys
            .into_iter()
            .map(|key| Identity::from_track(&key))
            .collect();
        let now = unix_seconds();
        let mut state = self.lock();
        if state.closed {
            return;
        }
        let mut changed = false;
        for key in identities {
            let value = state.statistics.values.entry(key).or_default();
            if value.added_unix_secs.is_none() {
                value.added_unix_secs = Some(now);
                changed = true;
            }
        }
        if changed {
            state.statistics.revision = state.statistics.revision.wrapping_add(1);
            state.changed();
        }
    }

    pub fn statistics_revision(&self) -> u64 {
        self.lock().statistics.revision
    }

    pub fn track_statistics_index(&self) -> TrackStatisticsIndex {
        TrackStatisticsIndex(self.lock().statistics.values.clone())
    }

    pub fn pause_for_screen_lock(&self, epoch: u64, entry: EntryId) -> Option<ScreenLockPause> {
        let mut state = self.lock();
        if !state.accept_audio_report(epoch)
            || state.playhead.entry != Some(entry)
            || state.playhead.status != PlaybackStatus::Playing
        {
            return None;
        }
        state.transport_revision = state.transport_revision.wrapping_add(1);
        let revision = state.transport_revision;
        state.playhead.status = PlaybackStatus::Paused;
        state.changed();
        Some(ScreenLockPause {
            epoch,
            entry,
            revision,
            owner: Arc::downgrade(&state.session_identity),
        })
    }

    pub fn resume_from_screen_lock(&self, permit: ScreenLockPause) -> bool {
        let mut state = self.lock();
        if !state.accept_audio_report(permit.epoch)
            || state.playhead.entry != Some(permit.entry)
            || !permit
                .owner
                .ptr_eq(&Arc::downgrade(&state.session_identity))
            || state.transport_revision != permit.revision
            || state.playhead.status != PlaybackStatus::Paused
        {
            return false;
        }
        state.transport_revision = state.transport_revision.wrapping_add(1);
        state.playhead.status = PlaybackStatus::Playing;
        state.changed();
        true
    }

    pub fn track_statistics(&self, key: &TrackKey) -> TrackStatistics {
        self.lock().statistics_for(key)
    }

    /// Atomically write a snapshot taken under a brief lock, from a non-realtime worker.
    pub fn save_track_statistics(&self, path: &Path) -> io::Result<()> {
        let tracks = self
            .lock()
            .statistics
            .values
            .iter()
            .map(|(key, value)| (key.clone(), *value))
            .collect();
        let bytes = serde_json::to_vec(&Stored { version: 1, tracks })?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(bad("statistics exceed size limit"));
        }
        let parent = path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        temp.write_all(&bytes)?;
        temp.as_file().sync_all()?;
        temp.persist(path)?;
        Ok(())
    }

    /// Load at startup before starting the playback worker. An absent file
    /// leaves just-imported Added information intact.
    pub fn load_track_statistics(&self, path: &Path) -> io::Result<()> {
        let file = match fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(bad("statistics exceed size limit"));
        }
        let saved: Stored = serde_json::from_slice(&bytes)?;
        if saved.version != 1 {
            return Err(bad("unsupported statistics version"));
        }
        let mut state = self.lock();
        Self::ensure_open(&state)?;
        for (key, mut value) in saved.tracks {
            value.rating = value.rating.filter(|rating| *rating <= 5);
            state.statistics.values.insert(key, value);
        }
        state.statistics.revision = state.statistics.revision.wrapping_add(1);
        Ok(())
    }

    pub fn set_track_rating(&self, key: &TrackKey, rating: Option<u8>) -> io::Result<()> {
        if rating.is_some_and(|rating| rating > 5) {
            return Err(bad("rating must be between zero and five stars"));
        }
        let identity = Identity::from_track(key);
        let mut state = self.lock();
        Self::ensure_open(&state)?;
        let value = state.statistics.values.entry(identity).or_default();
        if std::mem::replace(&mut value.rating, rating) != rating {
            state.statistics.revision = state.statistics.revision.wrapping_add(1);
            state.changed();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qualified_listen_is_range_scoped_and_does_not_count_seeks() -> io::Result<()> {
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let mut track = ddb_playlist::uri_track("/tmp/music/./song.flac");
        track.key.range = ddb_plugin_api::TrackRange::new(200, Some(1_200))?;
        let key = track.key.clone();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![track],
        })?;
        let events = player.subscribe(64);
        player.apply(Command::Play)?;
        let epoch = player.snapshot().playhead.epoch;
        assert!(player.report_ready(epoch, 100, Some(1_000), true));
        assert!(player.report_position(epoch, 100));
        player.apply(Command::Seek {
            epoch,
            target: SeekTarget::AbsoluteFrames(600),
        })?;
        assert!(player.report_position(epoch, 700));
        assert_eq!(player.track_statistics(&key).play_count, 0);
        assert!(player.report_position(epoch, 1_000));
        assert!(player.report_ended(epoch));
        assert_eq!(player.track_statistics(&key).play_count, 1);
        assert_eq!(
            events
                .try_iter()
                .filter(|event| matches!(event, Event::ListenQualified { .. }))
                .count(),
            1
        );
        let canonical = TrackKey {
            uri: "file:///tmp/music/song.flac".into(),
            ..key.clone()
        };
        assert_eq!(player.track_statistics(&canonical).play_count, 1);
        let sibling = TrackKey {
            range: ddb_plugin_api::TrackRange::new(1_200, Some(2_000))?,
            ..canonical
        };
        assert_eq!(player.track_statistics(&sibling).play_count, 0);
        Ok(())
    }
}
