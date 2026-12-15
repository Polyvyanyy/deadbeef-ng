//! Playback preparation and the real-time transport timeline.
#![forbid(unsafe_code)]

mod timeline;

pub use timeline::{timeline, AudioProducer, AudioRender, RenderStats};

mod playback;
pub use playback::{
    DsdMode, Playback, PlaybackError, PlaybackOptions, PlaybackPosition, PlaybackSegment,
    PlaybackStatus,
};

mod fallback;
pub use fallback::FallbackOutput;
