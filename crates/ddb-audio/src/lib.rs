//! Playback preparation and the real-time transport timeline.
#![forbid(unsafe_code)]

mod timeline;

pub use ddb_dsp::{
    Bs2bPreset, DitherMode, FirImpulse, PeqBand, PeqKind, PeqParseError, PeqPreset, ReplayGain,
    ReplayGainMode, ReplayGainProcessing, MAX_FIR_FRAMES, MAX_IR_WAV_BYTES, MAX_PEQ_BANDS,
};
pub use timeline::{timeline, AudioProducer, AudioRender, RenderStats};

mod playback;
pub use playback::{
    DsdMode, Playback, PlaybackError, PlaybackOptions, PlaybackPosition, PlaybackSegment,
    PlaybackStatus,
};

mod fallback;
pub use fallback::FallbackOutput;
