//! Playback preparation and the real-time transport timeline.
#![forbid(unsafe_code)]

mod abx;
mod abx_playback;
mod abx_prepare;
mod live_visual;
mod pcm_dsp_chain;
mod prepared_pcm_rack;
pub use prepared_pcm_rack::PreparedPcmRack;
mod pcm_plan_format;
mod pcm_precision;
mod pcm_rate;
mod timeline;
mod visual;

pub use abx::{
    abx_binomial_p, AbxAnswer, AbxExcerpt, AbxListen, AbxProgress, AbxRender, AbxResult,
    AbxSession, MAX_ABX_PAIR_BYTES, MAX_ABX_SECONDS, MAX_ABX_TRIALS,
};
pub use abx_playback::{AbxPlayback, AbxPlaybackError, AbxPlaybackState};
pub use abx_prepare::{AbxPcmPair, MAX_ABX_PEQ_WARMUP_SECONDS};

pub use ddb_dsp::EqPreset;
pub use ddb_dsp::{
    Bs2bPreset, DitherMode, FirImpulse, LiveChannelLevel, LiveLevels, PeqBand, PeqKind,
    PeqParseError, PeqPreset, ReplayGain, ReplayGainMode, ReplayGainProcessing, MAX_FIR_FRAMES,
    MAX_IR_WAV_BYTES, MAX_PEQ_BANDS,
};
pub use live_visual::{
    LiveOscilloscope, LiveSpectrum, LiveViews, LiveVisualSnapshot, LiveVisualizer, LiveWaveform,
    WaveformColumn,
};
pub use pcm_dsp_chain::{
    LivePcmDspUpdate, PcmDspChain, PcmDspSnapshot, PcmPostEqChain, PcmPostEqSnapshot, PcmStageKind,
    PcmStageSpec,
};
pub use pcm_plan_format::PcmPlanFormat;
pub use pcm_precision::{PcmPrecision, PcmPrecisionPolicy};
pub use pcm_rate::PcmRatePolicy;
pub use timeline::{timeline, AudioProducer, AudioRender, RenderStats};
pub use visual::{VisualRead, VisualWindow};

mod playback;
pub use playback::EqOverrideRemoval;
pub use playback::{
    DsdMode, GlobalEqualizerUpdate, LivePcmDspPreparation, LivePlaybackSwap, OutgoingPcmTail,
    PcmBoundaryKind, PcmExtendedSignal, PcmProcessingSnapshot, PcmStages, Playback, PlaybackError,
    PlaybackOptions, PlaybackPosition, PlaybackSegment, PlaybackStartError, PlaybackStatus,
    PreparedLivePcmDspChange, PreparedPcmRepeat, PreparedPlayback, PreparedPlaybackSettings,
    ReleasedPlayback, ReplayGainEvidence, ReplayGainProtection, RetiredPlayback,
};

mod fallback;
pub use fallback::FallbackOutput;

mod output_recovery;
pub use output_recovery::{
    OutputPolicyControl, OutputRecoveryControl, PcmBackend, RecoveringOutput,
};
