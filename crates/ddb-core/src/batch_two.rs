//! Core contracts for playlist queue management and durable play statistics.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum QueueChange {
    /// Both positions refer to the live playback queue, not playlist rows.
    Move {
        from: usize,
        to: usize,
    },
    Remove {
        positions: Vec<usize>,
    },
    Clear,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
pub struct TrackStatistics {
    pub play_count: u64,
    pub first_played_unix_secs: Option<u64>,
    pub last_played_unix_secs: Option<u64>,
    pub added_unix_secs: Option<u64>,
    /// An optional user rating, zero through five stars.
    pub rating: Option<u8>,
}
