//! Batch 1 playback policy and checked playlist mutations. No media I/O.
use super::*;
use std::time::{Duration, Instant};

pub(super) enum SleepTimer {
    Clock {
        deadline: Instant,
        action: SleepTimerAction,
        published: u64,
    },
    Tracks {
        remaining: u32,
        action: SleepTimerAction,
    },
}

impl SleepTimer {
    pub(super) fn at_track_boundary(&self) -> bool {
        matches!(self, Self::Tracks { remaining: 1, .. })
    }

    pub(super) fn snapshot(&self) -> SleepTimerSnapshot {
        let (action, remaining) = match *self {
            Self::Clock {
                action, published, ..
            } => (action, SleepTimerRemaining::Seconds(published)),
            Self::Tracks { action, remaining } => (action, SleepTimerRemaining::Tracks(remaining)),
        };
        SleepTimerSnapshot { action, remaining }
    }

    pub(super) fn track_finished(&mut self) -> Option<SleepTimerAction> {
        let Self::Tracks { remaining, action } = self else {
            return None;
        };
        *remaining -= 1;
        (*remaining == 0).then_some(*action)
    }
}

impl State {
    pub(super) fn cursor_successor(
        &self,
        current: Option<EntryId>,
        natural_end: bool,
    ) -> Option<EntryId> {
        if !self.playback_controls.follows_cursor
            || (natural_end && self.loop_mode == LoopMode::Track)
        {
            return None;
        }
        self.tabs
            .get(&self.active)?
            .data
            .selected
            .first()
            .copied()
            .filter(|id| Some(*id) != current && !self.failed.contains(id))
    }

    pub(super) fn previous_restarts(&self) -> bool {
        self.playhead.seekable
            && self.playhead.rate_hz != 0
            && u128::from(self.playhead.position_frames) * 1_000
                > u128::from(self.playhead.rate_hz)
                    * u128::from(self.playback_controls.previous_restart_threshold_ms)
    }

    pub(super) fn seek_to(&mut self, epoch: u64, target: u64) -> io::Result<()> {
        if !self.accept_audio_report(epoch) || !self.playhead.seekable {
            return Err(bad("playhead is stale or unseekable"));
        }
        let target = self
            .playhead
            .length_frames
            .map_or(target, |limit| target.min(limit));
        self.latest_seek = Some((self.seek_generation().wrapping_add(1), target));
        self.playhead.position_frames = target;
        self.follow_pending_from = None;
        self.started_follow = None;
        self.playhead.source_codec = None;
        self.playhead.source_file_kbps = None;
        if self.history_from.is_some() {
            self.history_from = Some(target);
        }
        self.notify(Event::Seeked {
            epoch,
            position_frames: target,
        });
        Ok(())
    }

    fn check_repeat_point(&self, epoch: u64, frame: u64, allow_end: bool) -> io::Result<()> {
        if !self.accept_audio_report(epoch) || !self.playhead.seekable {
            return Err(bad("playhead is stale or unseekable"));
        }
        if self.playhead.length_frames.is_some_and(|end| {
            if allow_end {
                frame > end
            } else {
                frame >= end
            }
        }) {
            return Err(bad("repeat point lies outside this track"));
        }
        Ok(())
    }

    pub(super) fn wrap_repeat_at(&mut self, epoch: u64, generation: u64, frame: u64) -> bool {
        if self.playhead.status != PlaybackStatus::Playing
            || generation != self.seek_generation()
            || self.stop_after != StopAfter::Off
        {
            return false;
        }
        let Some(range) = self.playback_controls.repeat_ab else {
            return false;
        };
        if range.epoch != epoch || range.b.is_none_or(|b| frame < b) {
            return false;
        }
        if let Some(b) = range.b {
            self.record_listen_progress(self.playhead.position_frames, b);
        }
        self.seek_to(epoch, range.a).is_ok()
    }

    pub(super) fn sleep_now(&mut self, action: SleepTimerAction) {
        self.transport_revision = self.transport_revision.wrapping_add(1);
        match action {
            SleepTimerAction::Pause
                if matches!(
                    self.playhead.status,
                    PlaybackStatus::Playing | PlaybackStatus::Buffering
                ) =>
            {
                self.paused_pending = self.playhead.status == PlaybackStatus::Buffering;
                self.playhead.status = PlaybackStatus::Paused;
            }
            SleepTimerAction::Stop if self.playhead.status != PlaybackStatus::Stopped => {
                self.restart_after_stop = false;
                self.stopped_at = self.playhead.entry;
                self.stop();
            }
            _ => {}
        }
    }

    fn start_sleep_timer(&mut self, spec: SleepTimerSpec) -> io::Result<()> {
        self.sleep_timer = Some(match spec.limit {
            SleepTimerLimit::Minutes(minutes) => {
                let seconds = u64::from(minutes.get()) * 60;
                SleepTimer::Clock {
                    deadline: Instant::now()
                        .checked_add(Duration::from_secs(seconds))
                        .ok_or_else(|| bad("sleep deadline exceeds the monotonic clock"))?,
                    action: spec.action,
                    published: seconds,
                }
            }
            SleepTimerLimit::Tracks(tracks) => SleepTimer::Tracks {
                remaining: tracks.get(),
                action: spec.action,
            },
        });
        Ok(())
    }

    fn poll_sleep_timer_at(&mut self, now: Instant) -> bool {
        let Some(SleepTimer::Clock {
            deadline,
            action,
            published,
        }) = &mut self.sleep_timer
        else {
            return false;
        };
        if now >= *deadline {
            let action = *action;
            self.sleep_timer = None;
            self.sleep_now(action);
            return true;
        }
        let duration = deadline.saturating_duration_since(now);
        let seconds = duration.as_secs() + u64::from(duration.subsec_nanos() != 0);
        std::mem::replace(published, seconds) != seconds
    }

    fn at_revision(&self, tab: PlaylistId, revision: u64) -> io::Result<&Tab> {
        let playlist = self.editable(tab)?;
        if playlist.data.revision != revision {
            return Err(bad("playlist changed; review its rows again"));
        }
        Ok(playlist)
    }

    fn remove_rows(&mut self, tab: PlaylistId, remove: &HashSet<EntryId>) -> io::Result<bool> {
        if remove.is_empty() {
            return Ok(false);
        }
        let before = self.editable(tab)?.clone();
        let retained = before
            .data
            .entries
            .iter()
            .filter(|row| !remove.contains(&row.id))
            .cloned()
            .collect();
        let value = self
            .tabs
            .get_mut(&tab)
            .ok_or_else(|| bad("unknown playlist"))?;
        value.manual.retain(|id| !remove.contains(id));
        value.replace(retained);
        if matches!(self.stop_after, StopAfter::Entry(id) if remove.contains(&id) && self.playhead.entry != Some(id))
        {
            self.stop_after = StopAfter::Off;
        }
        self.remember([(tab, before)]);
        Ok(true)
    }

    fn remove_reviewed_rows(
        &mut self,
        tab: PlaylistId,
        revision: u64,
        missing: Vec<ReviewedOccurrence>,
    ) -> io::Result<bool> {
        let playlist = self.at_revision(tab, revision)?;
        let mut expected = HashMap::with_capacity(missing.len());
        for row in missing {
            if ddb_vfs::local_path(&row.key.uri).is_err()
                || expected.insert(row.entry, row.key).is_some()
            {
                return Err(bad("remove-dead proof must name distinct local rows"));
            }
        }
        let remove = playlist
            .data
            .entries
            .iter()
            .filter_map(|row| (expected.get(&row.id) == Some(&row.track.key)).then_some(row.id))
            .collect::<HashSet<_>>();
        if remove.len() != expected.len() {
            return Err(bad("a reviewed missing source changed; scan again"));
        }
        self.remove_rows(tab, &remove)
    }

    fn remove_duplicate_rows(&mut self, tab: PlaylistId, revision: u64) -> io::Result<bool> {
        let playlist = self.at_revision(tab, revision)?;
        let mut known = HashSet::new();
        let remove = playlist
            .data
            .entries
            .iter()
            .filter_map(|row| (!known.insert(&row.track.key)).then_some(row.id))
            .collect();
        self.remove_rows(tab, &remove)
    }

    fn add_entries_to_playlist(
        &mut self,
        tab: PlaylistId,
        entries: Vec<EntryId>,
    ) -> io::Result<bool> {
        let destination = self.editable(tab)?;
        let mut lookup: HashMap<_, _> = entries.iter().copied().map(|id| (id, None)).collect();
        if lookup.len() != entries.len() {
            return Err(bad("add entries expects distinct occurrences"));
        }
        for row in self.tabs.values().flat_map(|tab| tab.data.entries.iter()) {
            if let Some(track) = lookup.get_mut(&row.id) {
                *track = Some(&*row.track);
            }
        }
        let mut tracks: Vec<_> = entries
            .into_iter()
            .map(|id| {
                lookup
                    .remove(&id)
                    .flatten()
                    .cloned()
                    .ok_or_else(|| bad("an added row no longer exists"))
            })
            .collect::<io::Result<_>>()?;
        if destination.duplicate_filter {
            let mut known = destination
                .data
                .entries
                .iter()
                .map(|row| row.track.key.clone())
                .collect::<HashSet<_>>();
            tracks.retain(|row| known.insert(row.key.clone()));
        }
        if tracks.is_empty() {
            return Ok(false);
        }
        self.insert(tab, None, tracks, false)?;
        Ok(true)
    }

    pub(super) fn apply_release_command(&mut self, cmd: Command) -> io::Result<bool> {
        let changed = match cmd {
            Command::SetPlaybackFollowsCursor(enabled) => {
                std::mem::replace(&mut self.playback_controls.follows_cursor, enabled) != enabled
            }
            Command::SetPreviousRestartThresholdMs(ms) => {
                std::mem::replace(
                    &mut self.playback_controls.previous_restart_threshold_ms,
                    ms,
                ) != ms
            }
            Command::SetStopAfterAdvance(enabled) => {
                std::mem::replace(&mut self.playback_controls.stop_after_advance, enabled)
                    != enabled
            }
            Command::SetRepeatA { epoch, frame } => {
                self.check_repeat_point(epoch, frame, false)?;
                let b = self
                    .playback_controls
                    .repeat_ab
                    .filter(|range| range.epoch == epoch)
                    .and_then(|range| range.b)
                    .filter(|b| *b > frame);
                let range = Some(RepeatRange { epoch, a: frame, b });
                std::mem::replace(&mut self.playback_controls.repeat_ab, range) != range
            }
            Command::SetRepeatB { epoch, frame } => {
                self.check_repeat_point(epoch, frame, true)?;
                let range = self
                    .playback_controls
                    .repeat_ab
                    .as_mut()
                    .filter(|range| range.epoch == epoch && range.a < frame)
                    .ok_or_else(|| bad("set repeat point A before B"))?;
                range.b.replace(frame) != Some(frame)
            }
            Command::ClearRepeatAB { epoch } => {
                if !self.accept_audio_report(epoch) {
                    return Err(bad("stale repeat range"));
                }
                self.playback_controls.repeat_ab.take().is_some()
            }
            Command::StartSleepTimer(spec) => {
                self.start_sleep_timer(spec)?;
                true
            }
            Command::CancelSleepTimer => self.sleep_timer.take().is_some(),
            Command::SkipAlbum(direction) => return Ok(self.navigate_ordered(direction, true)),
            Command::RemoveDeadItems {
                tab,
                revision,
                missing,
            } => return self.remove_reviewed_rows(tab, revision, missing),
            Command::RemoveDuplicates { tab, revision } => {
                return self.remove_duplicate_rows(tab, revision)
            }
            Command::SetPlaylistLocked { tab, locked } => {
                let value = self
                    .tabs
                    .get_mut(&tab)
                    .ok_or_else(|| bad("unknown playlist"))?;
                if value.smart.is_some() {
                    return Err(bad("convert the smart playlist to edit its rules"));
                }
                std::mem::replace(&mut value.locked, locked) != locked
            }
            Command::AddEntriesToPlaylist { tab, entries } => {
                return self.add_entries_to_playlist(tab, entries)
            }
            _ => unreachable!("not a batch 1 command"),
        };
        Ok(changed)
    }
}

impl Player {
    /// Call from the playback worker, including when stopped or paused.
    /// Only a countdown boundary or expiry emits Changed; no audio callback.
    pub fn poll_sleep_timer(&self) -> bool {
        let mut state = self.lock();
        if state.closed || !state.poll_sleep_timer_at(Instant::now()) {
            return false;
        }
        state.changed();
        true
    }

    /// Accept a drained B boundary measured in track-relative frames.
    /// Capture seek generation when submitting the bounded [A,B) audio.
    pub fn wrap_repeat_ab(&self, epoch: u64, seek_generation: u64, frame: u64) -> bool {
        let mut state = self.lock();
        if !state.wrap_repeat_at(epoch, seek_generation, frame) {
            return false;
        }
        state.changed();
        true
    }

    /// Read the current lock state without coupling it to selection or
    /// changing the playlist revision.
    pub fn playlist_locked(&self, tab: PlaylistId) -> Option<bool> {
        self.lock().tabs.get(&tab).map(|value| value.locked)
    }

    /// Start the first live row of an opened playlist. Do nothing when the
    /// playlist is empty; explicit queue occurrences remain queued.
    pub fn play_first_entry_of_playlist(&self, tab: PlaylistId) -> io::Result<bool> {
        let mut state = self.lock();
        Self::ensure_open(&state)?;
        let value = state
            .tabs
            .get(&tab)
            .ok_or_else(|| bad("unknown playlist"))?;
        let Some(row) = value.data.entries.first().cloned() else {
            return Ok(false);
        };
        state.start_entry(tab, row);
        state.changed();
        Ok(true)
    }

    /// Change exactly one full-file occurrence. Existing output remains bound
    /// to its old Track and epoch until the next explicit play request.
    pub fn set_entry_stream(
        &self,
        entry: EntryId,
        expected: &TrackKey,
        stream: u32,
        rate_hz: Option<u32>,
    ) -> io::Result<()> {
        if expected.range != ddb_plugin_api::TrackRange::default() || rate_hz == Some(0) {
            return Err(bad(
                "audio stream changes require a full-file occurrence and valid rate",
            ));
        }
        let mut state = self.lock();
        let (id, row) = state
            .entry_matching(entry, expected)
            .ok_or_else(|| bad("audio source changed; choose its stream again"))?;
        if row.track.cue.is_some() {
            return Err(bad("audio stream changes are unavailable for CUE rows"));
        }
        let before = state.editable(id)?.clone();
        if row.track.key.stream == Some(stream)
            && rate_hz.is_none_or(|rate| row.track.sample_rate == Some(rate))
        {
            return Ok(());
        }
        let mut track = (*row.track).clone();
        track.key.stream = Some(stream);
        track.sample_rate = rate_hz;
        for field in [
            "duration",
            "duration_ms",
            "bitrate",
            "bits_per_sample",
            "samplerate",
        ] {
            track.tags.remove(field);
        }
        let tab = state
            .tabs
            .get_mut(&id)
            .ok_or_else(|| bad("unknown playlist"))?;
        if tab.refresh_tracks(&BTreeMap::from([(entry, Arc::new(track))])) {
            tab.data.revision = tab.data.revision.wrapping_add(1);
            if state.resume.is_some_and(|resume| resume.entry == entry) {
                state.resume = None;
            }
            state.remember([(id, before)]);
            state.changed();
        }
        Ok(())
    }

    /// Retarget rows after an off-thread file move. On failure the caller must
    /// roll back the disk move. This operation does not inspect the filesystem.
    pub fn refresh_moved_local_files(
        &self,
        expected: &Snapshot,
        moves: &[(PathBuf, PathBuf)],
    ) -> io::Result<usize> {
        let mut paths = BTreeMap::new();
        let mut destinations = BTreeSet::new();
        for (from, to) in moves {
            if !from.is_absolute()
                || !to.is_absolute()
                || from == to
                || !destinations.insert(to)
                || paths
                    .insert(
                        from.clone(),
                        to.to_str().ok_or_else(|| bad("destination is not UTF-8"))?,
                    )
                    .is_some()
            {
                return Err(bad(
                    "file moves must use distinct absolute source and destination paths",
                ));
            }
        }
        let mut state = self.lock();
        Self::ensure_open(&state)?;
        if state.playhead.status != PlaybackStatus::Stopped || state.playing.is_some() {
            return Err(bad("stop playback before retargeting moved files"));
        }
        if state.tabs.len() != expected.tabs.len()
            || state
                .tabs
                .values()
                .zip(expected.tabs.iter())
                .any(|(live, old)| {
                    live.data.id != old.id
                        || live.data.revision != old.revision
                        || !Arc::ptr_eq(&live.data.entries, &old.entries)
                })
        {
            return Err(bad("playlists changed; review the file moves again"));
        }
        let mut replacements = BTreeMap::<_, BTreeMap<_, _>>::new();
        for (&id, tab) in &state.tabs {
            for row in tab.data.entries.iter() {
                if let Some(destination) = ddb_vfs::local_path(&row.track.key.uri)
                    .ok()
                    .and_then(|from| paths.get(&from).copied())
                {
                    state.editable(id)?;
                    let mut track = (*row.track).clone();
                    track.key.uri = destination.to_owned();
                    replacements
                        .entry(id)
                        .or_default()
                        .insert(row.id, Arc::new(track));
                }
            }
        }
        let count = replacements.values().map(BTreeMap::len).sum();
        if count != 0 {
            for (id, tracks) in replacements {
                if let Some(tab) = state.tabs.get_mut(&id) {
                    tab.refresh_tracks(&tracks);
                    tab.data.revision = tab.data.revision.wrapping_add(1);
                }
            }
            // Undo/redo of earlier playlist edits must not resurrect a stale
            // path. File moves themselves are outside the playlist Undo stack.
            let state = &mut *state;
            for edit in state.undo.iter_mut().chain(&mut state.redo) {
                for tab in edit.before.values_mut().chain(edit.after.values_mut()) {
                    let tracks = tab
                        .data
                        .entries
                        .iter()
                        .filter_map(|row| {
                            let from = ddb_vfs::local_path(&row.track.key.uri).ok()?;
                            let destination = paths.get(&from)?;
                            let mut track = (*row.track).clone();
                            track.key.uri = (*destination).to_owned();
                            Some((row.id, Arc::new(track)))
                        })
                        .collect();
                    tab.refresh_tracks(&tracks);
                }
            }
            state.order_dirty = true;
            state.changed();
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU32;

    #[test]
    fn repeat_is_epoch_bound_and_does_not_consume_sleep_track() -> io::Result<()> {
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![
                ddb_playlist::uri_track("track.flac"),
                ddb_playlist::uri_track("next.flac"),
            ],
        })?;
        player.apply(Command::Play)?;
        let epoch = player.snapshot().playhead.epoch;
        assert!(player.report_ready(epoch, 100, Some(500), true));
        player.apply(Command::StartSleepTimer(SleepTimerSpec {
            limit: SleepTimerLimit::Tracks(NonZeroU32::new(1).unwrap()),
            action: SleepTimerAction::Stop,
        }))?;
        player.apply(Command::SetRepeatA { epoch, frame: 100 })?;
        player.apply(Command::SetRepeatB { epoch, frame: 400 })?;
        assert!(player.wrap_repeat_ab(epoch, 0, 400));
        assert!(!player.wrap_repeat_ab(epoch, 0, 400));
        assert_eq!(player.latest_seek(epoch), Some((1, 100)));
        assert_eq!(
            player
                .snapshot()
                .playback_controls
                .sleep_timer
                .unwrap()
                .remaining,
            SleepTimerRemaining::Tracks(1)
        );
        player.apply(Command::ClearRepeatAB { epoch })?;
        assert!(player.report_ended(epoch));
        let snapshot = player.snapshot();
        assert_eq!(snapshot.playhead.status, PlaybackStatus::Stopped);
        assert_eq!(snapshot.playback_controls.sleep_timer, None);
        assert!(player
            .apply(Command::SetRepeatA { epoch, frame: 100 })
            .is_err());
        Ok(())
    }
}
