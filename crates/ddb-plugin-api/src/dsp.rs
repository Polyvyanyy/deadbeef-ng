//! Shared persisted PCM rack settings, not DSP processors or RT state.
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmRackStageKind {
    GraphicEq,
    ParametricEq,
    Bs2b,
    Fir,
    Limiter,
    ChannelMatrix,
    Tempo,
    Resampler,
    Dither,
    Crossfade,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PcmRackStage {
    /// Reuse the existing global and per-track SuperEQ editors.
    GraphicEq,
    /// Reuse the existing parametric EQ and AutoEq profile editors.
    ParametricEq,
    Bs2b {
        cutoff_hz: f32,
        feed_db: f32,
    },
    Fir {
        impulse_wav: PathBuf,
        wet: f32,
    },
    Limiter {
        threshold_dbfs: f32,
        release_ms: f32,
    },
    /// Row-major gains: one input row for each output channel.
    ChannelMatrix {
        input_channels: u16,
        output_channels: u16,
        coefficients: Vec<f32>,
    },
    Tempo {
        tempo_percent: f32,
        pitch_semitones: f32,
        rate_percent: f32,
    },
    Resampler {
        rate_hz: u32,
    },
    Dither(PcmRackDither),
    Crossfade {
        duration_ms: u32,
        curve: CrossfadeCurve,
    },
}

impl PcmRackStage {
    pub const fn kind(&self) -> PcmRackStageKind {
        match self {
            Self::GraphicEq => PcmRackStageKind::GraphicEq,
            Self::ParametricEq => PcmRackStageKind::ParametricEq,
            Self::Bs2b { .. } => PcmRackStageKind::Bs2b,
            Self::Fir { .. } => PcmRackStageKind::Fir,
            Self::Limiter { .. } => PcmRackStageKind::Limiter,
            Self::ChannelMatrix { .. } => PcmRackStageKind::ChannelMatrix,
            Self::Tempo { .. } => PcmRackStageKind::Tempo,
            Self::Resampler { .. } => PcmRackStageKind::Resampler,
            Self::Dither(_) => PcmRackStageKind::Dither,
            Self::Crossfade { .. } => PcmRackStageKind::Crossfade,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmRackDither {
    Tpdf,
    NoiseShaped,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CrossfadeCurve {
    Linear,
    EqualPower,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PcmBufferPreferences {
    /// None chooses the backend default.
    pub buffer_ms: Option<u32>,
    pub prebuffer_ms: Option<u32>,
    pub force_f32_before_soft_volume: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PcmRackPreferences {
    pub revision: u64,
    /// One of each kind, in execution order. Omitted stages are bypassed.
    pub stages: Vec<PcmRackStage>,
    pub buffering: PcmBufferPreferences,
}

/// A complete, named rack snapshot. Applying it is a separate action and
/// obtains the current live revision rather than replaying a saved revision.
#[derive(Clone, Debug, PartialEq)]
pub struct NamedPcmRackPreset {
    pub name: String,
    pub rack: PcmRackPreferences,
}
