//! Playback commands and immutable snapshots shared by player front ends.
#![forbid(unsafe_code)]

use ddb_plugin_api::{
    AlsaRoute, Entry, EntryId, Format, OutputDiagnostics, PlaylistId, Track, TrackKey, WireFormat,
};
use std::sync::{mpsc::Receiver, Arc};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PlaybackStatus {
    #[default]
    Stopped,
    Buffering,
    Playing,
    Paused,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LoopMode {
    #[default]
    None,
    Track,
    Album,
    Playlist,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ShuffleMode {
    #[default]
    None,
    Tracks,
    Albums,
    Folders,
    /// A fresh draw on each transition; only an immediate same-row repeat is avoided.
    RandomTracks,
    /// Shuffle a single cycle of occurrences across all open playlists.
    AllPlaylists,
}

pub use ddb_plugin_api::SourceCodec;

mod release_controls;
pub use release_controls::*;
mod batch_two;
pub use batch_two::*;
pub use player::{
    LiveRouteIntent, PlaybackBoundaryCommit, PlaybackBoundaryKind, PlaybackBoundaryReceipt,
    ScreenLockPause, TrackStatisticsIndex,
};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Playhead {
    pub epoch: u64,
    pub entry: Option<EntryId>,
    /// Relative to the beginning of the selected track, not the containing file.
    pub position_frames: u64,
    pub length_frames: Option<u64>,
    pub rate_hz: u32,
    /// Decoder-reported format before conversion; separate from the playhead clock.
    pub source_format: Option<Format>,
    /// Codec evidence for this playback epoch, if reported by the decoder.
    pub source_codec: Option<SourceCodec>,
    /// Average local FLAC file bitrate for this exact source epoch, in kb/s.
    /// This is independent of output carrier or physical link bitrate.
    pub source_file_kbps: Option<u32>,
    /// Transport format accepted by the output; it does not describe the graph or DAC.
    pub wire_format: Option<WireFormat>,
    pub seekable: bool,
    pub status: PlaybackStatus,
    pub linear_gain: f64,
    pub volume_writable: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SeekTarget {
    AbsoluteFrames(u64),
    RelativeFrames(i64),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SortDirection {
    Ascending,
    Descending,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PlaylistSort {
    /// A stable, one-time sort; the playlist's manual order stays available.
    TitleFormat {
        expression: String,
        direction: SortDirection,
    },
    /// Sort ascending by full legacy date (year/DATE), with missing values first.
    Date,
    /// Compare canonical statistics timestamps without filesystem I/O.
    DateAdded(SortDirection),
    /// Persist a one-time random permutation without changing playback shuffle.
    Random,
    /// Restore the playlist's saved manual order and turn off autosort.
    OriginalOrder,
}

/// Upper bound for newly marked occurrence IDs in a Core view or membership edit.
pub const MAX_PLAYLIST_SELECTION_MARKS: usize = 1_000_000;

/// Small selection budget for existing eager views and selected-track tools.
/// This is not the limit on ordinary playlist marks in the player.
pub const MAX_EXPLICIT_PLAYLIST_MARKS: usize = 128;

/// Capacity of the legacy interactive playback queue. This does not cap
/// internal queue recovery, existing saved queues, or playlist imports.
pub const MAX_INTERACTIVE_PLAYBACK_QUEUE: usize = 100;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlaybackQueueEdit {
    PlayNext,
    PlayLater,
    /// Remove every queued repeat of the requested live occurrences.
    Remove,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlaylistSelectionDisposition {
    RemoveMarked,
    /// Crop the playlist to the marked occurrences.
    KeepMarked,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Play,
    PlayEntry(EntryId),
    /// Replay only if the logged source is still bound to this exact entry.
    PlayHistoryEntry {
        entry: EntryId,
        key: TrackKey,
    },
    /// Replay a logged track from any live playlist entry matching `key`, or
    /// re-add it from the recorded track into a "Last Played" playlist tab.
    PlayHistoryTrack {
        key: TrackKey,
    },
    /// Clear playback history and Previous navigation, not the current session.
    ClearHistory,
    Pause,
    Toggle,
    Stop,
    Next,
    Prev,
    Seek {
        epoch: u64,
        target: SeekTarget,
    },
    SetGain(f64),
    SetLoop(LoopMode),
    SetShuffle(ShuffleMode),
    /// Queue indices refer to this exact ordered list of live occurrences.
    EditPlaybackQueue {
        expected: Arc<[EntryId]>,
        edit: QueueChange,
    },
    /// Arm or clear Stop After without starting or interrupting playback.
    SetStopAfter(StopAfter),
    SetPlaybackFollowsCursor(bool),
    SetPreviousRestartThresholdMs(u32),
    SetStopAfterAdvance(bool),
    SetRepeatA {
        epoch: u64,
        frame: u64,
    },
    SetRepeatB {
        epoch: u64,
        frame: u64,
    },
    ClearRepeatAB {
        epoch: u64,
    },
    StartSleepTimer(SleepTimerSpec),
    CancelSleepTimer,
    SkipAlbum(AlbumDirection),
    RemoveDeadItems {
        tab: PlaylistId,
        revision: u64,
        missing: Vec<ReviewedOccurrence>,
    },
    RemoveDuplicates {
        tab: PlaylistId,
        revision: u64,
    },
    SetPlaylistLocked {
        tab: PlaylistId,
        locked: bool,
    },
    AddEntriesToPlaylist {
        tab: PlaylistId,
        entries: Vec<EntryId>,
    },
    SortPlaylist {
        tab: PlaylistId,
        sort: PlaylistSort,
    },
    Insert {
        tab: PlaylistId,
        at: Option<EntryId>,
        tracks: Vec<Track>,
    },
    Move {
        src: PlaylistId,
        dst: PlaylistId,
        entries: Vec<EntryId>,
        before: Option<EntryId>,
    },
    Replace {
        tab: PlaylistId,
        tracks: Vec<Track>,
    },
    /// Clear the currently active writable playlist only at the reviewed
    /// structural revision. This is one undo edit, not media deletion.
    ClearPlaylist {
        tab: PlaylistId,
        revision: u64,
    },
    /// Edit the reviewed active playlist at its exact structural revision.
    /// The distinct IDs are the caller's captured visual marks. They need
    /// not match the Core selection; survivor order is not mark order.
    EditPlaylistSelection {
        tab: PlaylistId,
        revision: u64,
        marked: Vec<EntryId>,
        disposition: PlaylistSelectionDisposition,
    },
    /// Activate the tab and replace its selection with the requested existing
    /// row occurrences. This does not move keyboard focus or start playback.
    Select {
        tab: PlaylistId,
        entries: Vec<EntryId>,
    },
    Undo,
    Redo,
    Shutdown,
}

/// Exact playlist occurrence to reveal and focus.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionFocus {
    pub tab: PlaylistId,
    pub entry: EntryId,
}

/// A genuine newly playing occurrence. Saved-session resume and a seek
/// within an existing epoch do not offer an automatic playlist follow.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlaybackFollowStart {
    pub epoch: u64,
    pub entry: EntryId,
}

/// A single-use authorization for the exact tab/view observed at song start.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlaybackFollowScope {
    pub target: SessionFocus,
    pub revision: u64,
    pub foreground: bool,
    start: PlaybackFollowStart,
    view_authority: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlaybackFollowApplied {
    pub target: SessionFocus,
    pub revision: u64,
    pub marks_changed: bool,
    /// The active view may reveal this exact row with its own input guard.
    pub scroll_foreground: bool,
    /// A background or currently unmapped playlist stored an intended anchor.
    pub background_viewport_changed: bool,
}

/// The first visible track and the fraction of its row above the viewport.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlaylistViewport {
    pub anchor: EntryId,
    /// Logical row inset in thousandths, in the range 0..=999.
    pub row_offset_per_mille: u16,
}

impl PlaylistViewport {
    const fn valid_offset(self) -> bool {
        self.row_offset_per_mille < 1000
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TabSnapshot {
    pub id: PlaylistId,
    pub revision: u64,
    pub title: String,
    pub entries: Arc<[Entry]>,
    /// Distinct selected occurrences in current row order. Keyboard focus and
    /// playback identity are not inferred from the first selected entry.
    pub selected: Arc<[EntryId]>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SignalProcessing {
    #[default]
    Unknown,
    Bypassed,
    Pcm,
    DsdToPcm,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignalDither {
    Tpdf,
    NoiseShaped,
}

/// Listed PCM processors; this does not attempt to infer segment-specific
/// EQ or ReplayGain or anything downstream of the application's output.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SignalDspStages {
    pub parametric_eq: bool,
    pub bs2b: bool,
    pub fir_convolver: bool,
    pub pitch_tempo: bool,
    pub limiter: bool,
    pub channel_matrix: bool,
    pub crossfade: bool,
    pub resampler: bool,
    pub dither: Option<SignalDither>,
}

impl SignalDspStages {
    pub fn is_empty(self) -> bool {
        self == Self::default()
    }

    pub(crate) fn subset_of(self, prepared: Self) -> bool {
        (!self.parametric_eq || prepared.parametric_eq)
            && (!self.bs2b || prepared.bs2b)
            && (!self.fir_convolver || prepared.fir_convolver)
            && (!self.pitch_tempo || prepared.pitch_tempo)
            && (!self.limiter || prepared.limiter)
            && (!self.channel_matrix || prepared.channel_matrix)
            && (!self.crossfade || prepared.crossfade)
            && (!self.resampler || prepared.resampler)
            && (self.dither.is_none() || self.dither == prepared.dither)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SignalReplayGain {
    /// No non-unity adjustment has been confirmed on this transport.
    #[default]
    NotObserved,
    /// A non-unity adjustment changed at least one submitted PCM frame.
    Applied,
    /// The processing stages do not allow exact attribution on this path.
    Untracked,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignalRackStage {
    GraphicEq,
    ParametricEq,
    Fir,
    Bs2b,
}

/// Order observed inside the player's PCM rack. Some stages can be flat or
/// inactive for a segment. This is not downstream or hardware evidence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SignalDspRack {
    pub prepared: [Option<SignalRackStage>; 4],
    pub submitted: [Option<SignalRackStage>; 4],
}

impl SignalDspRack {
    pub(crate) fn valid(self) -> bool {
        fn compact_unique(stages: [Option<SignalRackStage>; 4]) -> bool {
            !stages.iter().enumerate().any(|(index, entry)| {
                entry.is_some()
                    && (stages[..index].contains(&None) || stages[..index].contains(entry))
            })
        }
        compact_unique(self.prepared) && compact_unique(self.submitted)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SignalDsp {
    /// Prepared for this transport, not yet necessarily rendered.
    pub prepared: SignalDspStages,
    /// Confirmed on media submitted within this transport, not at the DAC.
    pub submitted: SignalDspStages,
    pub replaygain: SignalReplayGain,
    pub rack: Option<SignalDspRack>,
}

impl SignalDsp {
    pub(crate) fn valid(self) -> bool {
        let Some(rack) = self.rack else {
            return self.submitted.subset_of(self.prepared);
        };
        fn matches(order: [Option<SignalRackStage>; 4], flags: SignalDspStages) -> bool {
            use SignalRackStage::*;
            order.contains(&Some(ParametricEq)) == flags.parametric_eq
                && order.contains(&Some(Fir)) == flags.fir_convolver
                && order.contains(&Some(Bs2b)) == flags.bs2b
        }
        // A previous topology can still own the last callback-confirmed
        // frame. Its evidence must not be rewritten to match the new plan.
        rack.valid()
            && matches(rack.prepared, self.prepared)
            && matches(rack.submitted, self.submitted)
            && (!self.submitted.pitch_tempo || self.prepared.pitch_tempo)
            && (!self.submitted.limiter || self.prepared.limiter)
            && (!self.submitted.channel_matrix || self.prepared.channel_matrix)
            && (!self.submitted.crossfade || self.prepared.crossfade)
            && (!self.submitted.resampler || self.prepared.resampler)
            && (self.submitted.dither.is_none() || self.submitted.dither == self.prepared.dither)
    }
}

/// Observations for one active playback epoch; an absent value is unknown.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SignalBackend {
    #[default]
    Unknown,
    PipeWire,
    Alsa,
    Null,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SignalPath {
    pub epoch: u64,
    pub source: Option<Format>,
    pub wire: Option<WireFormat>,
    pub output: OutputDiagnostics,
    pub backend: SignalBackend,
    pub alsa_route: Option<AlsaRoute>,
    pub requested_sink: Option<String>,
    pub actual_sink: Option<String>,
    pub processing: SignalProcessing,
    pub dsp: Option<SignalDsp>,
    pub expected_dop_rate_hz: Option<u32>,
}

/// The last terminal attempt, separate from the active signal path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignalPathFailure {
    pub attempted: SignalPath,
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub version: u64,
    pub playhead: Playhead,
    pub playback_follow_start: Option<PlaybackFollowStart>,
    pub tabs: Arc<[TabSnapshot]>,
    pub active: Option<PlaylistId>,
    pub queue: Arc<[EntryId]>,
    pub playing: Option<Arc<Track>>,
    pub loop_mode: LoopMode,
    pub shuffle: ShuffleMode,
    pub stop_after: StopAfter,
    pub stop_after_policy: StopAfterPolicy,
    /// Read the immutable state after Event::Changed. Failures use Event::Failure.
    pub playback_controls: PlaybackControls,
    pub signal_path: Option<Arc<SignalPath>>,
    pub signal_path_failure: Option<Arc<SignalPathFailure>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RequestId(pub u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BusyOrClosed {
    Busy,
    Closed,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Changed {
        version: u64,
    },
    Seeked {
        epoch: u64,
        position_frames: u64,
    },
    Failure {
        request_id: RequestId,
        reason: String,
    },
    Ended {
        epoch: u64,
    },
    /// Emits once per qualifying play, after 50 percent of the track or 240 seconds.
    ListenQualified {
        epoch: u64,
        entry: EntryId,
        key: TrackKey,
    },
    Shutdown,
}

/// Control-plane interface only. A lagging subscriber can always fetch the latest snapshot.
pub trait Control: Send + Sync {
    fn try_command(&self, cmd: Command) -> Result<RequestId, BusyOrClosed>;
    fn snapshot(&self) -> Arc<Snapshot>;
    fn subscribe(&self, capacity: usize) -> Receiver<Event>;
    /// A saved occurrence to reveal in the chosen tab once its projection is
    /// ready. Never overrides explicit marks or starts or resumes playback.
    fn startup_focus(&self) -> Option<SessionFocus> {
        None
    }
    /// Activate the current occurrence's owning playlist and mark only that
    /// row, if the observed playback epoch and occurrence are still current.
    /// Even a successful no-op returns the row for the view to scroll to.
    /// This never starts, pauses or seeks playback and does not edit the
    /// playlist, queue or history.
    fn jump_to_current_track(
        &self,
        _expected_epoch: u64,
        _expected_entry: EntryId,
    ) -> std::io::Result<SessionFocus> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "jumping to the current track is unavailable",
        ))
    }
    /// Resolve the exact live tab offered by a genuine song-start marker.
    /// A newer user view edit makes the marker unavailable, not retargetable.
    fn playback_follow_scope(&self, _start: PlaybackFollowStart) -> Option<PlaybackFollowScope> {
        None
    }
    /// Independently follow cursor and scrolling without activating the
    /// playlist or changing transport. An absent active view may remember an
    /// intended anchor just like a background playlist. Final onscreen
    /// scrolling also requires the frontend's own unchanged input scope.
    fn follow_playback(
        &self,
        _scope: &PlaybackFollowScope,
        _cursor: bool,
        _scroll: bool,
        _allow_foreground: bool,
        _has_foreground_view: bool,
    ) -> std::io::Result<PlaybackFollowApplied> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "following the current track is unavailable",
        ))
    }
    /// Replace explicit view marks only if this is still the active tab at
    /// the observed structural revision and its ordered marks equal
    /// `expected`. That slice comes unchanged from the caller's snapshot;
    /// new marks may be unordered, but may not repeat or name foreign rows.
    /// An update can mark up to [MAX_PLAYLIST_SELECTION_MARKS] live rows.
    /// A no-op keeps the current selection and emits no change notification.
    fn replace_playlist_marks(
        &self,
        _tab: PlaylistId,
        _revision: u64,
        _expected: &[EntryId],
        _marks: &[EntryId],
    ) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "checked playlist selection is unavailable",
        ))
    }
    /// Read-only eligibility for a playlist's context menu. This is not an
    /// authorization; recheck the exact rows and revision when invoked.
    fn can_edit_playback_queue(&self, _tab: PlaylistId, _expected_revision: u64) -> bool {
        false
    }
    /// Apply a playback queue action to exact visible rows of the active
    /// ordinary playlist. The caller supplies distinct EntryIds in captured
    /// view order. Repeated actions may queue the same occurrence again.
    /// Return the number inserted or removed; zero has no state notification.
    /// This never starts playback or changes tabs, marks, history or Undo.
    fn edit_playback_queue(
        &self,
        _tab: PlaylistId,
        _expected_revision: u64,
        _visible: &[EntryId],
        _edit: PlaybackQueueEdit,
    ) -> std::io::Result<usize> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "playlist playback queue actions are unavailable",
        ))
    }
    /// Read a supported backend's playlist edit lock without any media I/O.
    fn is_playlist_locked(&self, _tab: PlaylistId) -> Option<bool> {
        None
    }

    /// Rename exactly this writable playlist revision, even when inactive.
    /// The title is trimmed, nonempty, control-free, and at most 256 UTF-8
    /// bytes. A matching no-op does not make an Undo entry or publish a change.
    fn rename_playlist_matching(
        &self,
        _tab: PlaylistId,
        _expected_revision: u64,
        _name: String,
    ) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "checked playlist rename is unavailable",
        ))
    }
    /// Close exactly this playlist revision; dirty content requires explicit
    /// discard. Closing a background tab does not activate it or operate the
    /// transport or queue. Closing the active tab keeps the usual fallback tab.
    fn close_playlist_matching(
        &self,
        _tab: PlaylistId,
        _expected_revision: u64,
        _discard: bool,
    ) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "checked playlist close is unavailable",
        ))
    }
    /// A saved viewport for the exact live playlist revision. This does not
    /// change marks or focus; a one-shot startup focus takes precedence.
    fn playlist_viewport(
        &self,
        _tab: PlaylistId,
        _expected_revision: u64,
    ) -> Option<PlaylistViewport> {
        None
    }
    /// Remember an explicit tab's viewport, not implicitly the current tab.
    /// Record only a settled user position, not programmatic resets while
    /// projecting a new model. This does not edit the playlist or emit events.
    fn set_playlist_viewport(
        &self,
        _tab: PlaylistId,
        _expected_revision: u64,
        _viewport: Option<PlaylistViewport>,
    ) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "playlist viewport persistence is unavailable",
        ))
    }
    /// Sort the same active playlist revision the caller displayed and
    /// return the accepted revision, including a successful no-op.
    fn sort_playlist_matching(
        &self,
        _tab: PlaylistId,
        _expected_revision: u64,
        _sort: PlaylistSort,
    ) -> std::io::Result<u64> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "checked playlist sorting is unavailable",
        ))
    }
    /// Fetch one immutable baseline for this exact row snapshot, not per row.
    /// A stale snapshot or a dynamic playlist has no manual baseline to read.
    fn original_order(&self, _tab: &TabSnapshot) -> Option<OriginalOrder> {
        None
    }
    /// A bounded, newest-first log from existing in-memory state only.
    fn recent_history(&self, _limit: usize) -> Arc<[RecentTrack]> {
        Arc::from([])
    }
}

pub mod bookmarks;
mod player;
mod recent_history;
pub mod tf;

#[cfg(target_os = "linux")]
pub use player::session::{ExistingSessionSlot, FreshSessionSlot, RecoverySessionBase};
pub use player::session::{SessionCheckpointStale, SessionExitReview};
pub use player::{
    CrossFileCueCompletion, HistoryEntry, IncomingPlaylist, IncomingPlaylistApplied,
    IncomingPlaylistMode, IncomingPlaylistTarget, LocalRelocationPlan, LocalRelocationRow,
    LocalRelocationScope, OriginalOrder, Player, SmartTabSnapshot, SmartTabToken, StopAfter,
    StopAfterPolicy, StoppedOutputIntent,
};
pub use player::{PlaylistSaveConflict, PlaylistSaveCopyReview};
pub use recent_history::{HistoryTarget, RecentTrack};

mod ingest;
pub use ingest::*;

pub mod config;
pub mod cue_preferences;
pub mod device_profiles;
pub mod migration;
pub mod playlist_export;
pub mod playlist_paste;
pub mod search;
pub mod smart_playlist;
pub mod track_eq;
#[cfg(target_os = "linux")]
pub use player::{front_cover_write, local_trash, replaygain_write};
