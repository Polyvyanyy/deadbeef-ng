//! GUI boundary for one bounded, explicitly started blind PCM comparison.
use crate::files::TrackActionTarget;
use std::sync::{atomic::AtomicBool, Arc};

#[derive(Clone, Debug)]
pub enum AbxSource {
    Tracks([TrackActionTarget; 2]),
    /// Active parametric EQ versus bypass, from the same source range.
    Peq(TrackActionTarget),
    PeqPresets {
        target: TrackActionTarget,
        presets: [String; 2],
    },
    DspRacks {
        target: TrackActionTarget,
        presets: [String; 2],
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AbxExcerptRequest {
    pub offset_ms: u32,
    pub length_ms: u32,
    pub trials: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbxLane {
    A,
    B,
    X,
    Y,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbxAction {
    Listen(AbxLane),
    Pause,
    Resume,
    Replay,
    /// Common offset in frames; must point within the prepared excerpt.
    Seek(u64),
    AnswerA,
    AnswerB,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbxState {
    Playing,
    Paused,
    Exhausted,
    Complete,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AbxScore {
    pub correct: u16,
    pub trials: u16,
    pub p_value: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AbxView {
    pub state: AbxState,
    pub lane: AbxLane,
    /// Frames submitted for this common excerpt, not a hardware timestamp.
    pub position_frames: u64,
    pub length_frames: u64,
    pub rate_hz: u32,
    pub answered: u16,
    pub trials: u16,
    /// True after the renderer submitted nonzero frames in mode X this trial.
    /// This does not certify physical playback.
    pub can_answer: bool,
    /// Exposed only when the last trial is answered.
    pub result: Option<AbxScore>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AbxCapabilities {
    pub device_label: String,
    pub null_output: bool,
    pub peq_comparison: bool,
}

pub trait AbxControl: Send + Sync {
    /// Only startup capabilities, no device or file I/O.
    fn capabilities(&self) -> Result<AbxCapabilities, String>;

    /// Stored PEQ and PCM rack names, queried off GTK before choosing a source.
    fn preset_names(&self) -> Result<(Vec<String>, Vec<String>), String> {
        Ok((Vec::new(), Vec::new()))
    }

    /// Run off the GTK main thread. Use a new false token for each start.
    /// Closing the dialog sets that token permanently true with Release.
    fn start(
        &self,
        source: AbxSource,
        excerpt: AbxExcerptRequest,
        cancel: Arc<AtomicBool>,
    ) -> Result<AbxView, String>;

    /// Run off GTK. Actions are only delivered to the exact live token.
    fn act(&self, cancel: Arc<AtomicBool>, action: AbxAction) -> Result<AbxView, String>;

    /// A nonblocking cached observation. No source labels, hidden assignment,
    /// per-lane metrics, device calls or disk access are exposed here.
    fn latest(&self, cancel: &Arc<AtomicBool>) -> Result<Option<AbxView>, String>;
}
