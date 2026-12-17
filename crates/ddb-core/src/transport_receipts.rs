//! Worker-side playback receipts. Never call these locking methods from audio callbacks.
use super::*;
use ddb_plugin_api::WireEncoding;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlaybackBoundaryKind {
    RepeatAb,
    Sequential { next: EntryId },
}

#[derive(Clone, Debug)]
pub struct PlaybackBoundaryReceipt {
    owner: Weak<()>,
    version: u64,
    transport: u64,
    epoch: u64,
    seek: u64,
    marker: u64,
    outgoing: Entry,
    kind: Boundary,
    rate: u32,
    format: Format,
    wire: Option<WireFormat>,
}

#[derive(Clone, Debug)]
enum Boundary {
    Repeat(RepeatRange),
    Next {
        tab: PlaylistId,
        revision: u64,
        entry: Entry,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlaybackBoundaryCommit {
    pub epoch: u64,
    pub seek_generation: u64,
}

#[derive(Clone, Debug)]
pub struct LiveRouteIntent {
    owner: Weak<()>,
    version: u64,
    transport: u64,
    epoch: u64,
    seek: u64,
    playing: Entry,
    position: u64,
    rate: u32,
    status: PlaybackStatus,
}

impl LiveRouteIntent {
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub fn entry(&self) -> EntryId {
        self.playing.id
    }
    pub fn key(&self) -> &TrackKey {
        &self.playing.track.key
    }
    pub fn seek_generation(&self) -> u64 {
        self.seek
    }
    pub fn position_frames(&self) -> u64 {
        self.position
    }
    pub fn rate_hz(&self) -> u32 {
        self.rate
    }
    pub fn status(&self) -> PlaybackStatus {
        self.status
    }
}

fn same_entry(a: &Entry, b: &Entry) -> bool {
    a.id == b.id && Arc::ptr_eq(&a.track, &b.track)
}

impl State {
    pub(super) fn invalidate_boundary(&mut self) {
        self.boundary_revision = self.boundary_revision.wrapping_add(1);
    }

    fn pcm_format(&self) -> Option<Format> {
        let source = self
            .playhead
            .source_format
            .filter(|source| source.encoding != Encoding::DsdMsb)?;
        if self.playhead.wire_format.is_some_and(|wire| {
            matches!(
                wire.encoding,
                WireEncoding::Dop24PackedLe
                    | WireEncoding::DopS32Le
                    | WireEncoding::NativeDsd { .. }
            )
        }) {
            return None;
        }
        Some(source)
    }

    fn boundary_is_current(&self, receipt: &PlaybackBoundaryReceipt) -> bool {
        if !receipt
            .owner
            .ptr_eq(&Arc::downgrade(&self.session_identity))
            || !self.accept_audio_report(receipt.epoch)
            || self.playhead.status != PlaybackStatus::Playing
            || self.playhead.rate_hz != receipt.rate
            || self.pcm_format() != Some(receipt.format)
            || self.playhead.wire_format != receipt.wire
            || self.seek_generation() != receipt.seek
            || self.boundary_revision != receipt.version
            || self.transport_revision != receipt.transport
            || !self
                .playing
                .as_ref()
                .is_some_and(|entry| same_entry(entry, &receipt.outgoing))
            || !self
                .entry(receipt.outgoing.id)
                .is_some_and(|(_, row)| same_entry(&row, &receipt.outgoing))
        {
            return false;
        }
        match &receipt.kind {
            Boundary::Repeat(range) => {
                self.playhead.seekable
                    && self.playback_controls.repeat_ab == Some(*range)
                    && self.stop_after == StopAfter::Off
            }
            Boundary::Next {
                tab,
                revision,
                entry,
            } => {
                self.tabs
                    .get(tab)
                    .is_some_and(|current| current.data.revision == *revision)
                    && self
                        .continuous_next(receipt.outgoing.id)
                        .is_some_and(|next| same_entry(next, entry))
            }
        }
    }

    fn route_intent_is_current(&self, receipt: &LiveRouteIntent) -> bool {
        receipt
            .owner
            .ptr_eq(&Arc::downgrade(&self.session_identity))
            && self.accept_audio_report(receipt.epoch)
            && self.route_revision == receipt.version
            && self.transport_revision == receipt.transport
            && self.seek_generation() == receipt.seek
            && self.playhead.rate_hz == receipt.rate
            && self.playhead.status == receipt.status
            && self
                .playing
                .as_ref()
                .is_some_and(|entry| same_entry(entry, &receipt.playing))
            && self
                .entry(receipt.playing.id)
                .is_some_and(|(_, row)| same_entry(&row, &receipt.playing))
    }
}

impl Player {
    /// Capture a candidate before preparing/staging an audible PCM seam.
    /// The marker must be supplied by the output owner, not elapsed time.
    pub fn prepare_playback_boundary(
        &self,
        epoch: u64,
        marker: u64,
        kind: PlaybackBoundaryKind,
    ) -> Option<PlaybackBoundaryReceipt> {
        let state = self.lock();
        let outgoing = state.playing.as_ref()?.clone();
        let boundary = match kind {
            PlaybackBoundaryKind::RepeatAb => {
                let range = state.playback_controls.repeat_ab?;
                range.b?;
                Boundary::Repeat(range)
            }
            PlaybackBoundaryKind::Sequential { next } => {
                let entry = state
                    .continuous_next(outgoing.id)
                    .filter(|row| row.id == next)?
                    .clone();
                let tab = state.entry(outgoing.id)?.0;
                Boundary::Next {
                    tab,
                    revision: state.tabs.get(&tab)?.data.revision,
                    entry,
                }
            }
        };
        let receipt = PlaybackBoundaryReceipt {
            owner: Arc::downgrade(&state.session_identity),
            version: state.boundary_revision,
            transport: state.transport_revision,
            epoch,
            seek: state.seek_generation(),
            marker,
            outgoing,
            kind: boundary,
            rate: state.playhead.rate_hz,
            format: state.pcm_format()?,
            wire: state.playhead.wire_format,
        };
        state.boundary_is_current(&receipt).then_some(receipt)
    }

    pub fn allows_playback_boundary(&self, receipt: &PlaybackBoundaryReceipt) -> bool {
        self.lock().boundary_is_current(receipt)
    }

    /// Acknowledge the exact marker once, only after device publication. A
    /// stale marker leaves transport state untouched. Call from a worker.
    pub fn commit_playback_boundary(
        &self,
        receipt: &PlaybackBoundaryReceipt,
        observed_marker: u64,
    ) -> Option<PlaybackBoundaryCommit> {
        if observed_marker != receipt.marker {
            return None;
        }
        let mut state = self.lock();
        if !state.boundary_is_current(receipt) {
            return None;
        }
        match &receipt.kind {
            Boundary::Repeat(range) => {
                let previous = state.playhead.position_frames;
                state.record_listen_progress(previous, range.b?);
                // The transport already wrapped in place. Do not ask the
                // decoder to seek again or reset the negotiated signal path.
                state.playhead.position_frames = range.a;
                state.follow_pending_from = None;
                state.started_follow = None;
                if state.history_from.is_some() {
                    state.history_from = Some(range.a);
                }
                state.invalidate_boundary();
                state.changed();
            }
            Boundary::Next { entry, .. } => {
                if state.successor(Some(receipt.outgoing.id), true) != Some(entry.id) {
                    return None;
                }
                state.invalidate_boundary();
                state.finish_current();
            }
        }
        Some(PlaybackBoundaryCommit {
            epoch: state.playhead.epoch,
            seek_generation: state.seek_generation(),
        })
    }

    /// Capture the live transport when preparing a replacement route. Normal
    /// frame progression is permitted; seek, pause, replacement or stop is not.
    pub fn capture_live_route_intent(&self) -> Option<LiveRouteIntent> {
        let state = self.lock();
        let epoch = state.playhead.epoch;
        if !state.accept_audio_report(epoch)
            || !state.playhead.seekable
            || !matches!(
                state.playhead.status,
                PlaybackStatus::Playing | PlaybackStatus::Paused
            )
            || state.playhead.rate_hz == 0
        {
            return None;
        }
        let receipt = LiveRouteIntent {
            owner: Arc::downgrade(&state.session_identity),
            version: state.route_revision,
            transport: state.transport_revision,
            epoch,
            seek: state.seek_generation(),
            playing: state.playing.as_ref()?.clone(),
            position: state.playhead.position_frames,
            rate: state.playhead.rate_hz,
            status: state.playhead.status,
        };
        state.route_intent_is_current(&receipt).then_some(receipt)
    }

    pub fn validate_live_route_intent(&self, receipt: &LiveRouteIntent) -> bool {
        self.lock().route_intent_is_current(receipt)
    }

    pub fn live_route_position(&self, receipt: &LiveRouteIntent) -> Option<u64> {
        let state = self.lock();
        state
            .route_intent_is_current(receipt)
            .then_some(state.playhead.position_frames)
    }

    /// Final short publication check. Closure MUST publish only an already
    /// prepared in-memory result, without I/O or calling back into Player.
    /// The final live position may have advanced while preparation ran.
    pub fn with_live_route_intent<T>(
        &self,
        receipt: &LiveRouteIntent,
        commit: impl FnOnce() -> T,
    ) -> Option<T> {
        let mut state = self.lock();
        if !state.route_intent_is_current(receipt) {
            return None;
        }
        state.route_revision = state.route_revision.wrapping_add(1);
        state.invalidate_boundary();
        Some(commit())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_boundary_accepts_only_the_observed_marker_and_original_queue_intent() -> io::Result<()> {
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: ["first.flac", "second.flac"]
                .into_iter()
                .map(ddb_playlist::uri_track)
                .collect(),
        })?;
        let entries = player.snapshot().tabs[0].entries.clone();
        player.apply(Command::PlayEntry(entries[0].id))?;
        let epoch = player.snapshot().playhead.epoch;
        assert!(player.report_ready(epoch, 48_000, Some(48_000), true));
        assert!(player.report_source_format(
            epoch,
            Format {
                channels: 2,
                rate: 48_000,
                channel_mask: 0,
                encoding: Encoding::F32,
            }
        ));
        let kind = PlaybackBoundaryKind::Sequential {
            next: entries[1].id,
        };
        let stale = player.prepare_playback_boundary(epoch, 41, kind).unwrap();
        assert!(player.commit_playback_boundary(&stale, 40).is_none());
        player.enqueue(&[entries[1].id])?;
        assert!(player.remove_queue_position(0));
        assert!(!player.allows_playback_boundary(&stale));
        assert!(player.commit_playback_boundary(&stale, 41).is_none());
        let exact = player.prepare_playback_boundary(epoch, 42, kind).unwrap();
        assert_eq!(
            player.commit_playback_boundary(&exact, 42).unwrap().epoch,
            epoch.wrapping_add(1)
        );
        assert_eq!(player.snapshot().playhead.entry, Some(entries[1].id));
        assert!(player.commit_playback_boundary(&exact, 42).is_none());
        Ok(())
    }
}
