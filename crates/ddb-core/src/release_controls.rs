use ddb_plugin_api::{EntryId, TrackKey};
use std::num::NonZeroU32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AlbumDirection {
    Previous,
    Next,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SleepTimerLimit {
    Minutes(NonZeroU32),
    Tracks(NonZeroU32),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SleepTimerAction {
    Stop,
    Pause,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SleepTimerSpec {
    pub limit: SleepTimerLimit,
    pub action: SleepTimerAction,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SleepTimerRemaining {
    Seconds(u64),
    Tracks(u32),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SleepTimerSnapshot {
    pub action: SleepTimerAction,
    pub remaining: SleepTimerRemaining,
}

/// Relative to the track range, never the containing file. Clear on a new epoch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RepeatRange {
    pub epoch: u64,
    pub a: u64,
    pub b: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlaybackControls {
    pub follows_cursor: bool,
    pub previous_restart_threshold_ms: u32,
    pub stop_after_advance: bool,
    pub repeat_ab: Option<RepeatRange>,
    pub sleep_timer: Option<SleepTimerSnapshot>,
}

impl Default for PlaybackControls {
    fn default() -> Self {
        Self {
            follows_cursor: false,
            previous_restart_threshold_ms: 3_000,
            stop_after_advance: false,
            repeat_ab: None,
            sleep_timer: None,
        }
    }
}

/// The caller checks filesystem state off the playback thread. The core only
/// removes the same reviewed occurrence and source at the requested revision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReviewedOccurrence {
    pub entry: EntryId,
    pub key: TrackKey,
}
