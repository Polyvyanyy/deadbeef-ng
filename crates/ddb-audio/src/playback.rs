use crate::{
    pcm_dsp_chain::PcmDspOrder, timeline, AudioProducer, AudioRender, LivePcmDspUpdate,
    PcmDspChain, PcmDspSnapshot, PcmPlanFormat, PcmPostEqChain, PcmPostEqSnapshot, PcmPrecision,
    PcmPrecisionPolicy, PcmRatePolicy, PcmStageKind, PcmStageSpec, PreparedPcmRack, VisualRead,
};
use ddb_dsp::{
    Bs2bCrossfeed, Bs2bPreset, DitherMode, EqPreset, FirConvolver, FirImpulse, IntegerDither,
    ParametricEq, PeqPreset, PitchTempo, ReplayGain, ReplayGainAdjustment, SincResampler, SuperEq,
};
use ddb_plugin_api::{
    AlsaRoute, AudioMut, AudioOutput, BitOrder, CrossfadeCurve, Decoder, DsdWord, Dsp, Encoding,
    EntryId, Format, OutputDevice, OutputDiagnostics, OutputError, PcmBufferPreferences,
    PcmRackDither, TagMap, TrackRange, WireEncoding, WireFormat,
};
use std::{
    collections::BTreeMap,
    error::Error,
    fmt, io,
    sync::Arc,
    time::{Duration, Instant},
};

mod continuity;
use continuity::{CrossfadeClock, RepeatPcm};
pub use continuity::{PcmBoundaryKind, PreparedPcmRepeat};
mod release;
pub use release::{
    LivePlaybackSwap, PreparedPlayback, PreparedPlaybackSettings, ReleasedPlayback, RetiredPlayback,
};

const BLOCK: usize = 4096;
// DSD positions are bit frames, but its decoder fills bytes. A PCM-sized
// bit block starves high-rate DoP/native within the bounded producer pump.
const DSD_BLOCK_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DsdMode {
    #[default]
    Auto,
    Native,
    Dop,
}

#[derive(Clone, Debug)]
pub struct PlaybackOptions {
    pub device: Option<String>,
    pub buffer_ms: u32,
    pub pause_release: Duration,
    pub dsd_mode: DsdMode,
}

impl Default for PlaybackOptions {
    fn default() -> Self {
        Self {
            device: None,
            buffer_ms: 100,
            pause_release: Duration::from_secs(1),
            dsd_mode: DsdMode::Auto,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PlaybackStatus {
    #[default]
    Stopped,
    Buffering,
    Playing,
    Paused,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PlaybackPosition {
    pub epoch: u64,
    pub entry: Option<EntryId>,
    pub absolute_frames: u64,
    pub position_frames: u64,
    pub length_frames: Option<u64>,
    pub rate_hz: u32,
    pub status: PlaybackStatus,
    pub ended: bool,
    pub volume_writable: bool,
    pub underrun_frames: u64,
}

/// Observed PCM stages on the application's side of the selected output.
/// This is not an exhaustive chain: segment-local SuperEQ and software
/// volume are not reported here. ReplayGain has a separate evidence field.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PcmStages {
    pub parametric_eq: bool,
    pub bs2b: bool,
    pub fir_convolver: bool,
    pub pitch_tempo: bool,
    /// The application resampler, not any output-side rate conversion.
    pub resampler: bool,
    /// The integer quantizer's mode, never an inferred property of the sink.
    pub dither: Option<DitherMode>,
}

/// Extended rack signal-path facts, independent of the legacy four-slot list.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PcmExtendedSignal {
    pub limiter: bool,
    pub channel_matrix: bool,
    pub crossfade: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReplayGainProtection {
    #[default]
    Peak,
    Limiter,
}

/// Evidence of a non-unity ReplayGain multiplier in submitted PCM.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReplayGainEvidence {
    /// No altered direct PCM sample confirmed in this epoch. This includes
    /// bypass, silence, unity gain and a unity multiplier with a clip guard.
    NotObserved,
    /// This path has stateful PCM processing or an armed randomized
    /// quantizer, so it is not tracked. This does not say whether ReplayGain
    /// was enabled or used.
    Untracked,
    /// At least one submitted direct PCM frame differed from the same
    /// frame without ReplayGain in the chosen wire format. This observation
    /// remains true for the epoch, regardless of later entries or settings.
    Applied,
}

/// Stage observations for one open transport epoch. This does not describe
/// processing downstream in the audio server, adapter, or DAC.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PcmProcessingSnapshot {
    pub epoch: u64,
    pub wire: WireFormat,
    /// Stages set up for this session. An armed integer quantizer may still
    /// be bypassed by PCM already representable at the accepted precision.
    pub prepared: PcmStages,
    /// Effects on the most recently submitted media frames, as observed by
    /// the last control-side poll. Dither is cumulative evidence from any
    /// submitted frame in the epoch. Transport pre-roll and underrun padding
    /// alone do not qualify. This is not a claim about heard sound.
    pub submitted: PcmStages,
    /// Conservative proof for the direct non-unity ReplayGain multiplier.
    pub replaygain: ReplayGainEvidence,
}

/// One track's physical frames with independent authored silence before them.
/// For a stored INDEX 00, include the audio in the surrounding source range;
/// it does not belong in pregap_frames.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlaybackSegment {
    pub entry: EntryId,
    pub range: TrackRange,
    pub pregap_frames: u64,
}

/// Optional physical continuation of the outgoing decoder after its visible
/// program. Units are per-channel frames on that decoder's unchanged PCM
/// clock. The authored silence is separate from both source and format pre-roll.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OutgoingPcmTail {
    pub range: TrackRange,
    pub authored_silence_frames: u64,
}

/// Result of removing one playlist entry's graphic EQ override.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EqOverrideRemoval {
    Removed,
    AlreadyInherited,
    /// The requested transport epoch is no longer current; nothing changed.
    StaleEpoch,
}

/// Result of editing the global graphic EQ for one transport epoch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GlobalEqualizerUpdate {
    StaleEpoch,
    /// No eligible prepared stage in the current plan. Nothing changed.
    NeedsNewPlan,
    /// Exact PCM, native DSD and DoP bypass graphic EQ. Nothing changed.
    Bypassed,
    /// The change is available to future decoded blocks in this plan.
    /// Existing per-entry overrides still take priority.
    Staged,
}

#[derive(Debug)]
pub enum PlaybackError {
    Decode(io::Error),
    Output(OutputError),
}

impl From<io::Error> for PlaybackError {
    fn from(e: io::Error) -> Self {
        Self::Decode(e)
    }
}

impl From<OutputError> for PlaybackError {
    fn from(e: OutputError) -> Self {
        Self::Output(e)
    }
}

impl fmt::Display for PlaybackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decode(e) => e.fmt(f),
            Self::Output(e) => e.fmt(f),
        }
    }
}

impl Error for PlaybackError {}

/// Where starting a new plan failed. Negotiation starts only after the
/// previous output has been stopped, before the new session can submit audio.
#[derive(Debug)]
pub enum PlaybackStartError {
    OutputNegotiation(OutputError),
    Other(PlaybackError),
}

impl PlaybackStartError {
    pub fn into_playback_error(self) -> PlaybackError {
        match self {
            Self::OutputNegotiation(error) => PlaybackError::Output(error),
            Self::Other(error) => error,
        }
    }
}

impl From<PlaybackError> for PlaybackStartError {
    fn from(error: PlaybackError) -> Self {
        Self::Other(error)
    }
}

impl From<io::Error> for PlaybackStartError {
    fn from(error: io::Error) -> Self {
        PlaybackError::from(error).into()
    }
}

fn invalid(message: &str) -> PlaybackError {
    io::Error::new(io::ErrorKind::InvalidInput, message).into()
}

fn candidates(input: Format, mode: DsdMode, precision: Option<PcmPrecision>) -> Vec<WireFormat> {
    let wire = |encoding, units| {
        (input.rate % units == 0).then_some(WireFormat {
            rate: input.rate / units,
            channels: input.channels,
            channel_mask: input.channel_mask,
            encoding,
        })
    };
    use WireEncoding::*;
    let mut result = Vec::new();
    if input.encoding == Encoding::DsdMsb {
        if mode != DsdMode::Dop {
            for (word, units) in [
                (DsdWord::U32Le, 32),
                (DsdWord::U32Be, 32),
                (DsdWord::U16Be, 16),
                (DsdWord::U16Le, 16),
                (DsdWord::U8, 8),
            ] {
                for order in [BitOrder::MsbFirst, BitOrder::LsbFirst] {
                    result.extend(wire(NativeDsd { word, order }, units));
                }
            }
        }
        if mode != DsdMode::Native {
            result.extend(wire(DopS32Le, 16).filter(|f| f.rate <= 768_000));
            result.extend(wire(Dop24PackedLe, 16).filter(|f| f.rate <= 768_000));
        }
    } else {
        let encodings: &[WireEncoding] = if let Some(precision) = precision {
            precision.encodings()
        } else {
            match input.encoding {
                Encoding::S32 { valid_bits: 1..=16 } => &[S16Le, S24PackedLe, S24Le, S32Le, F32Le],
                Encoding::S32 {
                    valid_bits: 17..=24,
                } => &[S24PackedLe, S24Le, S32Le, F32Le],
                Encoding::S32 { .. } => &[S32Le],
                Encoding::F32 => &[F32Le, S32Le],
                Encoding::DsdMsb => &[],
            }
        };
        result.extend(encodings.iter().filter_map(|e| wire(*e, 1)));
    }
    result
}

fn source_per_output(format: WireFormat) -> u32 {
    match format.encoding {
        WireEncoding::Dop24PackedLe | WireEncoding::DopS32Le => 16,
        WireEncoding::NativeDsd { word, .. } => match word {
            DsdWord::U8 => 8,
            DsdWord::U16Be | DsdWord::U16Le => 16,
            DsdWord::U32Be | DsdWord::U32Le => 32,
        },
        _ => 1,
    }
}

struct DsdPacking {
    // Each channel keeps an identical count of pending source bits. The sample
    // order differs from the wire word order, so never reinterpret u32 memory.
    words: Vec<u32>,
    bits: u32,
}

impl DsdPacking {
    fn new(channels: u16) -> Self {
        Self {
            words: vec![0; channels.into()],
            bits: 0,
        }
    }

    fn emit(&self, format: WireFormat, out: &mut Vec<u8>) {
        for word in &self.words {
            match format.encoding {
                WireEncoding::Dop24PackedLe => {
                    out.extend_from_slice(&[*word as u8, (*word >> 8) as u8, 0])
                }
                WireEncoding::DopS32Le => {
                    out.extend_from_slice(&[0, *word as u8, (*word >> 8) as u8, 0])
                }
                WireEncoding::NativeDsd {
                    word: encoding,
                    order,
                } => {
                    let mut word = word.to_be_bytes();
                    if order == BitOrder::LsbFirst {
                        word.iter_mut().for_each(|b| *b = b.reverse_bits());
                    }
                    match encoding {
                        DsdWord::U8 => out.push(word[3]),
                        DsdWord::U16Be => out.extend_from_slice(&word[2..]),
                        DsdWord::U16Le => out.extend_from_slice(&[word[3], word[2]]),
                        DsdWord::U32Be => out.extend_from_slice(&word),
                        DsdWord::U32Le => {
                            word.reverse();
                            out.extend_from_slice(&word);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn push(&mut self, wire: WireFormat, input: &[u8], mut bits: usize, out: &mut Vec<u8>) {
        let frame = source_per_output(wire);
        for group in input.chunks_exact(self.words.len()) {
            let n = bits.min(8);
            if n == 0 {
                break;
            }
            bits -= n;
            if n == 8 && self.bits % 8 == 0 {
                for (word, byte) in self.words.iter_mut().zip(group) {
                    *word = (*word << 8) | u32::from(*byte);
                }
                self.bits += 8;
                if self.bits == frame {
                    self.emit(wire, out);
                    self.bits = 0;
                }
            } else {
                for shift in (8 - n..8).rev() {
                    for (word, byte) in self.words.iter_mut().zip(group) {
                        *word = (*word << 1) | u32::from((byte >> shift) & 1);
                    }
                    self.bits += 1;
                    if self.bits == frame {
                        self.emit(wire, out);
                        self.bits = 0;
                    }
                }
            }
        }
    }

    fn finish(&mut self, wire: WireFormat, out: &mut Vec<u8>) {
        if self.bits == 0 {
            return;
        }
        while self.bits < source_per_output(wire) {
            let bit = (0x69 >> (7 - self.bits % 8)) & 1;
            for word in &mut self.words {
                *word = (*word << 1) | bit;
            }
            self.bits += 1;
        }
        self.emit(wire, out);
        self.bits = 0;
    }
}

fn sample_f32(value: i32) -> f32 {
    (f64::from(value) / 2_147_483_648.0) as f32
}
fn scaled_int(value: f64) -> i32 {
    (value * 2_147_483_648.0).round() as i32
}

fn integer_wire_bits(wire: WireEncoding) -> Option<u8> {
    match wire {
        WireEncoding::S16Le => Some(16),
        WireEncoding::S24PackedLe | WireEncoding::S24Le => Some(24),
        WireEncoding::S32Le => Some(32),
        _ => None,
    }
}

fn append_s32(dst: &mut Vec<u8>, value: i32, wire: WireEncoding) {
    let bytes = value.to_le_bytes();
    match wire {
        WireEncoding::S16Le => dst.extend_from_slice(&bytes[2..]),
        WireEncoding::S24PackedLe => dst.extend_from_slice(&bytes[1..]),
        WireEncoding::S24Le => dst.extend_from_slice(&(value >> 8).to_le_bytes()),
        WireEncoding::S32Le => dst.extend_from_slice(&bytes),
        WireEncoding::F32Le => dst.extend_from_slice(&sample_f32(value).to_le_bytes()),
        _ => {}
    }
}

// Compare the direct, deterministic wire sample at the same software volume.
// The gain stage is not responsible for differences due to dither or latency.
fn changed_by_replaygain(before: f64, after: f64, source: Encoding, wire: WireEncoding) -> bool {
    if before == after || !before.is_finite() || !after.is_finite() {
        return false;
    }
    if wire == WireEncoding::F32Le {
        if source == Encoding::F32 {
            (before as f32) != (after as f32)
        } else {
            sample_f32(scaled_int(before)) != sample_f32(scaled_int(after))
        }
    } else {
        integer_wire_bits(wire).is_some_and(|bits| {
            let shift = 32 - bits;
            (scaled_int(before) >> shift) != (scaled_int(after) >> shift)
        })
    }
}

/// Authored silence is counted on a source clock, but does not move the
/// file position. A resume checkpoint needs both coordinates.
#[derive(Clone, Copy)]
struct AuthoredPregap {
    segment: usize,
    start: u64,
    frames: u64,
}

#[derive(Clone, Copy)]
struct OutgoingTail {
    plan: OutgoingPcmTail,
    silence_at_entry: u64,
    committed: bool,
}

#[derive(Clone, Copy)]
struct TailCheckpoint {
    position: u64,
    remaining: OutgoingTail,
}

struct DspOrderBoundary {
    old_stages: [Option<PcmStageKind>; 4],
    old_post_eq: [Option<PcmStageKind>; 3],
    first_output_frame: u64,
}

enum LiveStageEdit<Spec, State> {
    Keep,
    Remove,
    Add { spec: Spec, state: State },
}

impl<Spec: PartialEq> LiveStageEdit<Spec, ()> {
    fn plan(current: &Option<Spec>, requested: Option<Spec>) -> Result<Self, LivePcmDspUpdate> {
        match (current.as_ref(), requested) {
            (None, None) => Ok(Self::Keep),
            (Some(current), Some(spec)) if current == &spec => Ok(Self::Keep),
            (None, Some(spec)) => Ok(Self::Add { spec, state: () }),
            (Some(_), None) => Ok(Self::Remove),
            (Some(_), Some(_)) => Err(LivePcmDspUpdate::NeedsNewPlan),
        }
    }

    fn prepare<State>(
        self,
        build: impl FnOnce(&Spec) -> io::Result<State>,
    ) -> io::Result<LiveStageEdit<Spec, State>> {
        match self {
            Self::Keep => Ok(LiveStageEdit::Keep),
            Self::Remove => Ok(LiveStageEdit::Remove),
            Self::Add { spec, .. } => {
                let state = build(&spec)?;
                Ok(LiveStageEdit::Add { spec, state })
            }
        }
    }
}

impl<Spec, State> LiveStageEdit<Spec, State> {
    fn apply(self, setting: &mut Option<Spec>, stage: &mut Option<State>) {
        match self {
            Self::Keep => {}
            Self::Remove => {
                *setting = None;
                *stage = None;
            }
            Self::Add { spec, state } => {
                *setting = Some(spec);
                *stage = Some(state);
            }
        }
    }
}

struct LiveDspToken {
    transport: Arc<()>,
    epoch: u64,
    revision: u64,
    source: Format,
    wire: WireFormat,
    order: PcmDspOrder,
}

/// Owned request for a guarded PCM DSP membership change. Prepare it outside
/// the playback poll thread; allocating/planning a FIR kernel can take time.
/// One request per playback owner should be in flight.
pub struct LivePcmDspPreparation {
    token: LiveDspToken,
    peq: LiveStageEdit<PeqPreset, ()>,
    fir: LiveStageEdit<FirImpulse, ()>,
    bs2b: LiveStageEdit<Bs2bPreset, ()>,
    full: Option<(PcmDspChain, EqPreset)>,
}

/// Prepared, single-use request for the same transport and rack revision.
/// Carry back to that playback owner; a later epoch or edit invalidates it.
pub struct PreparedLivePcmDspChange {
    token: LiveDspToken,
    peq: LiveStageEdit<PeqPreset, ParametricEq>,
    fir: LiveStageEdit<FirImpulse, FirConvolver>,
    bs2b: LiveStageEdit<Bs2bPreset, Bs2bCrossfeed>,
    full: Option<(PreparedPcmRack, PcmDspChain)>,
}

impl LivePcmDspPreparation {
    /// Check and prepare only the added stages against the exact presentation
    /// format. On any error no part of the current playback chain changes.
    pub fn prepare(self) -> io::Result<PreparedLivePcmDspChange> {
        let source = self.token.source;
        Ok(PreparedLivePcmDspChange {
            token: self.token,
            full: self
                .full
                .map(|(chain, preset)| {
                    let prepared = PreparedPcmRack::prepare(&chain, source, Some(preset))?;
                    Ok::<_, io::Error>((prepared, chain))
                })
                .transpose()?,
            peq: self.peq.prepare(|preset| {
                let mut stage = ParametricEq::new(preset.clone())?;
                stage.prepare(source)?;
                Ok(stage)
            })?,
            fir: self.fir.prepare(|impulse| {
                let mut stage = FirConvolver::new(impulse.clone());
                stage.prepare(source)?;
                Ok(stage)
            })?,
            bs2b: self.bs2b.prepare(|&preset| {
                let mut stage = Bs2bCrossfeed::new(preset);
                stage.prepare(source)?;
                Ok(stage)
            })?,
        })
    }
}

struct PcmOverlap {
    next: EntryId,
    start: u64,
    frames: usize,
    samples: Vec<f32>,
    curve: CrossfadeCurve,
    replaygain: ReplayGainAdjustment,
    mixed: usize,
    continuation: Option<(Box<dyn Decoder>, TrackRange)>,
}

impl PcmOverlap {
    fn blend(&self, outgoing: f64, absolute: u64, channel: usize, channels: usize) -> f64 {
        let Some(index) = absolute
            .checked_sub(self.start)
            .and_then(|frame| usize::try_from(frame).ok())
            .filter(|frame| *frame < self.frames)
        else {
            return outgoing;
        };
        let blend = index as f64 / (self.frames - 1) as f64;
        let (fade_out, fade_in) = match self.curve {
            CrossfadeCurve::Linear => (1.0 - blend, blend),
            CrossfadeCurve::EqualPower => {
                let (sin, cos) = (blend * std::f64::consts::FRAC_PI_2).sin_cos();
                (cos, sin)
            }
        };
        outgoing * fade_out
            + self
                .replaygain
                .apply(f64::from(self.samples[index * channels + channel]))
                * fade_in
    }
}

struct Session {
    decoder: Box<dyn Decoder>,
    source: Format,
    segments: Vec<(EntryId, TrackRange)>,
    pregaps: Vec<u64>,
    written_gaps: Vec<AuthoredPregap>,
    paused_pregap: Option<AuthoredPregap>,
    outgoing_tail: Option<OutgoingTail>,
    overlap: Option<PcmOverlap>,
    repeat_pcm: Option<RepeatPcm>,
    repeat_wrap_count: u64,
    crossfade_clock: Option<CrossfadeClock>,
    crossfade_started: Option<EntryId>,
    incoming_replaygain: Option<(EntryId, ReplayGainAdjustment)>,
    pcm_media_in: u64,
    pcm_media_base: u64,
    paused_tail: Option<TailCheckpoint>,
    gap_seen: Option<usize>,
    gap_pending: u64,
    active_segment: usize,
    wire: WireFormat,
    // A one-plan format request pins the accepted wire, not another opportunity
    // to negotiate the requested depth through a different container on seek.
    pin_pcm_wire: bool,
    producer: AudioProducer,
    render: Option<AudioRender>,
    baseline: u64,
    next: u64,
    output: Vec<u8>,
    output_sent: usize,
    decoded_i32: Vec<i32>,
    decoded_f32: Vec<f32>,
    decoded_dsd: Vec<u8>,
    dsd: DsdPacking,
    dither: Option<IntegerDither>,
    dither_mode: Option<DitherMode>,
    output_dithered: bool,
    first_dithered_frame: Option<u64>,
    output_replaygain_frame: Option<usize>,
    first_replaygain_frame: Option<u64>,
    submitted_frames: u64,
    submitted_float_processing: bool,
    eq: Option<SuperEq>,
    peq: Option<ParametricEq>,
    bs2b: Option<Bs2bCrossfeed>,
    convolver: Option<FirConvolver>,
    full_rack: Option<PreparedPcmRack>,
    dsp_order: PcmDspOrder,
    live_dsp_boundary: Option<DspOrderBoundary>,
    dsp_edit_transport: Arc<()>,
    dsp_edit_revision: u64,
    eq_preset: EqPreset,
    eq_delay: usize,
    resampler: Option<SincResampler>,
    tempo: Option<PitchTempo>,
    tempo_samples: Vec<f32>,
    tempo_ratio: f64,
    pcm: Vec<f32>,
    converted: Vec<f32>,
    finalized: bool,
    buffering_frames: usize,
}

impl Session {
    fn start(
        decoder: Box<dyn Decoder>,
        segments: Vec<(EntryId, TrackRange)>,
        pregaps: Vec<u64>,
        wire: WireFormat,
        epoch: u64,
        buffer_ms: u32,
        effects: &Effects,
    ) -> Result<Self, PlaybackError> {
        let source = decoder.format();
        let initial = segments
            .first()
            .ok_or_else(|| invalid("empty playback plan"))?
            .1
            .start;
        let frames = ((wire.rate as u64 * u64::from(buffer_ms.clamp(10, 30_000))) / 1000)
            .clamp(256, (64 * 1024 * 1024 / wire.frame_bytes()) as u64)
            as usize;
        let (producer, render) = timeline(wire, frames, epoch)?;
        let samples = BLOCK * usize::from(source.channels);
        let buffering_frames = effects.buffering.prebuffer_ms.map_or(frames / 2, |ms| {
            (u64::from(wire.rate) * u64::from(ms))
                .div_ceil(1_000)
                .min(frames as u64) as usize
        });
        let full_chain = effects
            .full_chain
            .as_ref()
            .filter(|_| !wire.is_passthrough() && !effects.bit_perfect);
        let full_rack = full_chain
            .map(|chain| PreparedPcmRack::prepare(chain, source, Some(effects.eq_default)))
            .transpose()?;
        let processed = full_rack
            .as_ref()
            .map_or(source, PreparedPcmRack::output_format);
        let rack_dither = full_rack.as_ref().and_then(PreparedPcmRack::dither);
        let dither_setting = match rack_dither {
            Some(PcmRackDither::Tpdf) => DitherMode::Tpdf,
            Some(PcmRackDither::NoiseShaped) => DitherMode::NoiseShaped,
            None if full_rack.is_some() => DitherMode::Off,
            None => effects.dither,
        };
        let mut eq = None;
        let mut eq_delay = 0;
        if full_rack.is_none()
            && effects.needs_eq()
            && !wire.is_passthrough()
            && !effects.bit_perfect
        {
            let mut filter = SuperEq::new(EqPreset::default());
            filter.keep_latency(true);
            filter.prepare(source)?;
            eq_delay = filter.latency_frames();
            eq = Some(filter);
        }
        let peq = if full_rack.is_none() && !wire.is_passthrough() && !effects.bit_perfect {
            effects
                .peq
                .as_ref()
                .map(|preset| {
                    let mut stage = ParametricEq::new(preset.clone())?;
                    stage.prepare(source)?;
                    Ok::<_, io::Error>(stage)
                })
                .transpose()?
        } else {
            None
        };
        let convolver = if full_rack.is_none() && !wire.is_passthrough() && !effects.bit_perfect {
            effects
                .convolver
                .as_ref()
                .map(|impulse| {
                    let mut stage = FirConvolver::new(impulse.clone());
                    stage.prepare(source)?;
                    Ok::<_, io::Error>(stage)
                })
                .transpose()?
        } else {
            None
        };
        let bs2b = effects
            .bs2b
            .filter(|_| {
                full_rack.is_none()
                    && !wire.is_passthrough()
                    && !effects.bit_perfect
                    && Bs2bCrossfeed::supports(source)
            })
            .map(|preset| {
                let mut stage = Bs2bCrossfeed::new(preset);
                stage.prepare(source)?;
                Ok::<_, io::Error>(stage)
            })
            .transpose()?;
        let resampler = if !wire.is_passthrough() && wire.rate != processed.rate {
            Some(SincResampler::new(
                processed.rate,
                wire.rate,
                processed.channels.into(),
            )?)
        } else {
            None
        };
        let tempo = if full_rack.is_some() || wire.is_passthrough() || effects.bit_perfect {
            None
        } else {
            effects.tempo
        };
        let dither = integer_wire_bits(wire.encoding)
            .filter(|_| !effects.bit_perfect && dither_setting != DitherMode::Off)
            .map(|bits| {
                IntegerDither::new(
                    dither_setting,
                    bits,
                    usize::from(wire.channels),
                    0x0123_4567_89ab_cdef ^ epoch,
                )
            })
            .transpose()?;
        let tempo_ratio = full_chain.map_or_else(
            || tempo.map_or(1.0, |setting| setting.0),
            PcmDspChain::tempo_ratio,
        );
        let tempo = tempo
            .map(|(speed, semitones)| {
                PitchTempo::new(source.rate, source.channels.into(), speed, semitones)
            })
            .transpose()?;
        Ok(Self {
            decoder,
            source,
            segments,
            pregaps,
            written_gaps: Vec::new(),
            paused_pregap: None,
            outgoing_tail: None,
            overlap: None,
            repeat_pcm: None,
            repeat_wrap_count: 0,
            crossfade_clock: None,
            crossfade_started: None,
            incoming_replaygain: None,
            pcm_media_in: 0,
            pcm_media_base: 0,
            paused_tail: None,
            gap_seen: None,
            gap_pending: 0,
            active_segment: 0,
            wire,
            pin_pcm_wire: false,
            producer,
            render: Some(render),
            baseline: initial,
            next: initial,
            output: Vec::with_capacity(BLOCK * wire.frame_bytes()),
            output_sent: 0,
            decoded_i32: vec![0; samples],
            decoded_f32: vec![0.0; samples],
            decoded_dsd: if source.encoding == Encoding::DsdMsb {
                vec![0; DSD_BLOCK_BYTES * usize::from(source.channels)]
            } else {
                Vec::new()
            },
            dsd: DsdPacking::new(source.channels),
            dither_mode: dither.as_ref().map(|_| dither_setting),
            dither,
            output_dithered: false,
            first_dithered_frame: None,
            output_replaygain_frame: None,
            first_replaygain_frame: None,
            submitted_frames: 0,
            submitted_float_processing: false,
            eq,
            peq,
            bs2b,
            convolver,
            full_rack,
            dsp_order: effects.dsp_order,
            live_dsp_boundary: None,
            dsp_edit_transport: Arc::new(()),
            dsp_edit_revision: 0,
            eq_preset: if full_chain.is_some() {
                effects.eq_default
            } else {
                EqPreset::default()
            },
            eq_delay,
            resampler,
            tempo,
            tempo_samples: Vec::new(),
            tempo_ratio,
            pcm: Vec::with_capacity(samples),
            converted: Vec::new(),
            finalized: false,
            buffering_frames,
        })
    }

    fn set_explicit_cursor(&mut self, segment: usize, absolute: u64) {
        self.active_segment = segment;
        self.gap_seen = Some(segment);
        self.baseline = absolute;
        self.next = absolute;
    }

    fn float_processing(&self) -> bool {
        self.full_rack.is_some()
            || self.eq.is_some()
            || self.peq.is_some()
            || self.bs2b.is_some()
            || self.convolver.is_some()
            || self.resampler.is_some()
            || self.tempo.is_some()
    }

    fn full_has(&self, kind: PcmStageKind) -> bool {
        self.full_rack
            .as_ref()
            .is_some_and(|rack| rack.has_stage(kind))
    }

    fn prepared_dsp_order<const N: usize>(
        &self,
        stages: &[PcmStageKind],
    ) -> [Option<PcmStageKind>; N] {
        if let Some(rack) = &self.full_rack {
            let mut prepared = [None; N];
            for (slot, kind) in prepared.iter_mut().zip(rack.active_stages().filter(|kind| {
                // The legacy snapshot has room for these original slots.
                stages.contains(kind)
            })) {
                *slot = Some(kind);
            }
            return prepared;
        }
        let mut prepared = [None; N];
        let actual = stages.iter().copied().filter(|kind| match kind {
            PcmStageKind::GraphicEq => self.eq.is_some(),
            PcmStageKind::ParametricEq => self.peq.is_some(),
            PcmStageKind::Fir => self.convolver.is_some(),
            PcmStageKind::Bs2b => self.bs2b.is_some(),
            _ => false,
        });
        for (slot, kind) in prepared.iter_mut().zip(actual) {
            *slot = Some(kind);
        }
        prepared
    }

    fn note_submitted_frames(&mut self, media_frames: u64) {
        self.submitted_frames = media_frames;
        if self
            .live_dsp_boundary
            .as_ref()
            .is_some_and(|boundary| media_frames > boundary.first_output_frame)
        {
            self.live_dsp_boundary = None;
        }
        if media_frames != 0 && !self.submitted_float_processing {
            self.submitted_float_processing = self.tempo.is_some()
                || self.resampler.is_some()
                || self.submitted_dsp_stages().iter().any(Option::is_some);
        }
    }

    fn prepared_post_eq(&self) -> [Option<PcmStageKind>; 3] {
        if let Some(rack) = &self.full_rack {
            let mut stages = [None; 3];
            let mut after_eq = !rack.has_graphic_eq();
            let mut kinds = rack.active_stages().filter(|kind| {
                if *kind == PcmStageKind::GraphicEq {
                    after_eq = true;
                    return false;
                }
                after_eq
                    && matches!(
                        kind,
                        PcmStageKind::ParametricEq | PcmStageKind::Fir | PcmStageKind::Bs2b
                    )
            });
            for (slot, kind) in stages.iter_mut().zip(&mut kinds) {
                *slot = Some(kind);
            }
            return stages;
        }
        let after_eq = self.dsp_order.graphic_index.map_or(0, |i| i + 1);
        self.prepared_dsp_order(&self.dsp_order.stages[after_eq..])
    }

    fn submitted_dsp_stages(&self) -> [Option<PcmStageKind>; 4] {
        if self.submitted_frames == 0 {
            [None; 4]
        } else if let Some(boundary) = &self.live_dsp_boundary {
            boundary.old_stages
        } else {
            self.prepared_dsp_order(&self.dsp_order.stages)
        }
    }

    fn begin_live_dsp_change(&mut self, order: PcmDspOrder, first_output_frame: u64) {
        self.live_dsp_boundary = Some(DspOrderBoundary {
            old_stages: self.prepared_dsp_order(&self.dsp_order.stages),
            old_post_eq: self.prepared_post_eq(),
            first_output_frame,
        });
        self.dsp_edit_revision = self.dsp_edit_revision.wrapping_add(1);
        self.dsp_order = order;
    }

    fn safe_live_order_boundary(&self) -> Option<u64> {
        if self.segments.len() != 1
            || self.pregaps.iter().any(|&frames| frames != 0)
            || self.outgoing_tail.is_some()
            || self.overlap.is_some()
            || self.repeat_pcm.is_some()
            || self.finalized
            || self.tempo.is_some()
            || self.resampler.is_some()
            || self.eq_delay != 0
            || self.source.rate != self.wire.rate
            || self.source.channel_mask != self.wire.channel_mask
            || self.source.channels != self.wire.channels
            || self.submitted_frames == 0
            || self.live_dsp_boundary.is_some()
        {
            return None;
        }

        // Do not claim a live change for EOF or any unresolved source tail.
        let end = match (self.range().end, self.decoder.total_frames()) {
            (Some(range), Some(total)) => range.min(total),
            (Some(end), None) | (None, Some(end)) => end,
            (None, None) => return None,
        };
        if self.next >= end {
            return None;
        }

        let frame_bytes = self.wire.frame_bytes();
        let pending = self.output.len().checked_sub(self.output_sent)?;
        if pending % frame_bytes != 0 {
            return None;
        }
        self.producer
            .written_frames()
            .checked_add((pending / frame_bytes) as u64)
    }

    fn pcm_dsp_snapshot(&self, epoch: u64) -> PcmDspSnapshot {
        PcmDspSnapshot {
            epoch,
            wire: self.wire,
            prepared: self.prepared_dsp_order(&self.dsp_order.stages),
            submitted: self.submitted_dsp_stages(),
        }
    }

    fn pcm_post_eq_snapshot(&self, epoch: u64) -> PcmPostEqSnapshot {
        let prepared = self.prepared_post_eq();
        PcmPostEqSnapshot {
            epoch,
            wire: self.wire,
            prepared,
            submitted: if self.submitted_frames == 0 {
                [None; 3]
            } else if let Some(boundary) = &self.live_dsp_boundary {
                boundary.old_post_eq
            } else {
                prepared
            },
        }
    }

    fn pcm_processing(&self, epoch: u64) -> PcmProcessingSnapshot {
        let prepared = PcmStages {
            parametric_eq: self.peq.is_some() || self.full_has(PcmStageKind::ParametricEq),
            bs2b: self.bs2b.is_some() || self.full_has(PcmStageKind::Bs2b),
            fir_convolver: self.convolver.is_some() || self.full_has(PcmStageKind::Fir),
            pitch_tempo: self.tempo.is_some() || self.full_has(PcmStageKind::Tempo),
            resampler: self.resampler.is_some() || self.full_has(PcmStageKind::Resampler),
            dither: self.dither_mode,
        };
        let submitted_order = self.submitted_dsp_stages();
        let submitted = PcmStages {
            parametric_eq: submitted_order.contains(&Some(PcmStageKind::ParametricEq)),
            bs2b: submitted_order.contains(&Some(PcmStageKind::Bs2b)),
            fir_convolver: submitted_order.contains(&Some(PcmStageKind::Fir)),
            pitch_tempo: self.submitted_frames != 0 && prepared.pitch_tempo,
            resampler: self.submitted_frames != 0 && prepared.resampler,
            dither: self
                .first_dithered_frame
                .filter(|&frame| frame < self.submitted_frames)
                .and(self.dither_mode),
        };
        let replaygain = if self
            .first_replaygain_frame
            .is_some_and(|frame| frame < self.submitted_frames)
        {
            // Once a direct block proves a change, adding a stage does not
            // undo that proof. Conversely, removing the last float stage
            // cannot turn its earlier untracked blocks into direct evidence.
            ReplayGainEvidence::Applied
        } else if self.float_processing()
            || self.submitted_float_processing
            || self.dither.is_some()
        {
            ReplayGainEvidence::Untracked
        } else {
            ReplayGainEvidence::NotObserved
        };
        PcmProcessingSnapshot {
            epoch,
            wire: self.wire,
            prepared,
            submitted,
            replaygain,
        }
    }

    fn range(&self) -> TrackRange {
        self.segments[self.active_segment].1
    }

    fn stage_pregap(&mut self, frames: u64) {
        self.gap_pending = frames;
        if frames != 0 {
            self.written_gaps.push(AuthoredPregap {
                segment: self.active_segment,
                start: self.next,
                frames,
            });
        }
    }

    fn source_position(&self, heard: u64) -> (u64, Option<AuthoredPregap>) {
        if let Some((source, _)) = self.repeat_pcm.as_ref().and_then(|pcm| pcm.audible(heard)) {
            return (source, None);
        }
        if let Some(clock) = self
            .crossfade_clock
            .as_ref()
            .filter(|clock| heard < clock.at)
        {
            return (
                clock.previous_base + heard.saturating_sub(clock.previous_media),
                None,
            );
        }
        let heard = heard.saturating_sub(self.pcm_media_base);
        let offset = u128::from(heard) * u128::from(self.source.rate) / u128::from(self.wire.rate);
        let offset = if self.tempo_ratio == 1.0 {
            u64::try_from(offset).unwrap_or(u64::MAX)
        } else {
            (offset as f64 * self.tempo_ratio).floor() as u64
        };
        let mut source = self.baseline.saturating_add(offset);
        // Transport consumes authored silence while the file stays at its
        // next physical sample during the entire virtual segment.
        for &gap in &self.written_gaps {
            if source < gap.start {
                break;
            }
            if source < gap.start.saturating_add(gap.frames) {
                let frames = gap.frames - (source - gap.start);
                return (gap.start, Some(AuthoredPregap { frames, ..gap }));
            }
            source -= gap.frames;
        }
        (source.min(self.next), None)
    }

    fn can_checkpoint_pregap(&self) -> bool {
        // A resampler or time stretcher has its own fractional history.
        // Do not guess a count to restore when its timeline is not 1:1.
        self.source.encoding != Encoding::DsdMsb
            && self.source.rate == self.wire.rate
            && self.tempo.is_none()
            && self.pregaps.iter().any(|&frames| frames != 0)
    }

    fn remember_paused_pregap(&mut self, output_delay: u64) {
        self.paused_pregap = None;
        let Ok((stats, heard)) = self.producer.position(output_delay) else {
            return;
        };
        if stats.complete {
            return;
        }
        let (source, remaining) = self.source_position(heard);
        self.paused_pregap = remaining.or_else(|| {
            // At the exact start, the producer may not have staged even
            // the first silent frame yet. A direct seek marks the segment
            // already seen, so it must not accidentally arm that gap.
            let segment = self.gap_seen.map_or(0, |seen| seen + 1);
            let (_, range) = self.segments.get(segment)?;
            let frames = self.pregaps[segment];
            (source == range.start && frames != 0).then_some(AuthoredPregap {
                segment,
                start: range.start,
                frames,
            })
        });
    }

    fn can_hold_outgoing_tail(&self) -> bool {
        let exact_precision = match self.source.encoding {
            Encoding::S32 { valid_bits } => {
                integer_wire_bits(self.wire.encoding).is_some_and(|bits| bits >= valid_bits)
            }
            Encoding::F32 => self.wire.encoding == WireEncoding::F32Le,
            Encoding::DsdMsb => false,
        };
        exact_precision
            && self.source.rate == self.wire.rate
            && self.source.channels == self.wire.channels
            && self.source.channel_mask == self.wire.channel_mask
            && !self.float_processing()
    }

    fn remember_paused_tail(&mut self, output_delay: u64) -> Result<(), PlaybackError> {
        let Some(tail) = self.outgoing_tail else {
            return Ok(());
        };
        let (_, heard) = self.producer.position(output_delay)?;
        let (position, gap) = self.source_position(heard);
        let silence_at_entry = if !tail.committed || position < tail.plan.range.start {
            tail.silence_at_entry
        } else {
            gap.map_or(0, |gap| gap.frames)
        };
        self.paused_tail = Some(TailCheckpoint {
            position,
            remaining: OutgoingTail {
                silence_at_entry,
                committed: false,
                ..tail
            },
        });
        Ok(())
    }

    fn switch_prepared_crossfade(
        &mut self,
        allow: &mut impl FnMut(PcmBoundaryKind) -> bool,
    ) -> bool {
        let Some(overlap) = self
            .overlap
            .as_mut()
            .filter(|fade| fade.continuation.is_some() && fade.mixed == fade.frames)
        else {
            return false;
        };
        if !allow(PcmBoundaryKind::Crossfade { next: overlap.next }) {
            return false;
        }
        let Some((decoder, range)) = overlap.continuation.take() else {
            return false;
        };
        let next = overlap.next;
        let start = range.start + overlap.frames as u64;
        self.crossfade_clock = Some(CrossfadeClock {
            previous_entry: self.segments[0].0,
            previous_range: self.segments[0].1,
            previous_base: self.baseline,
            previous_media: self.pcm_media_base,
            at: self.pcm_media_in,
        });
        self.crossfade_started = None;
        self.incoming_replaygain = Some((next, overlap.replaygain));
        self.decoder = decoder;
        self.segments[0] = (next, range);
        self.baseline = start;
        self.pcm_media_base = self.pcm_media_in;
        self.next = start;
        self.overlap = None;
        true
    }

    fn decode(
        &mut self,
        gain: &mut f64,
        requested_gain: f64,
        effects: &Effects,
        allow_tail: &mut impl FnMut(OutgoingPcmTail) -> bool,
        allow_pcm: &mut impl FnMut(PcmBoundaryKind) -> bool,
    ) -> Result<(), PlaybackError> {
        // Never seek or restart at an adjacent segment in the same image.
        let end = loop {
            if self.gap_seen != Some(self.active_segment) {
                self.gap_seen = Some(self.active_segment);
                self.stage_pregap(self.pregaps[self.active_segment]);
            }
            if self.gap_pending > 0 {
                let n = self.gap_pending.min(BLOCK as u64) as usize;
                self.gap_pending -= n as u64;
                if self.float_processing() {
                    self.pcm.resize(n * usize::from(self.source.channels), 0.0);
                    self.process_float()?;
                } else {
                    self.output.resize(n * self.wire.frame_bytes(), 0);
                }
                return Ok(());
            }
            if let Some(pcm) = self.repeat_pcm.as_mut().filter(|pcm| pcm.exit.is_none()) {
                if self.next == pcm.end {
                    if pcm.cancelled
                        || !allow_pcm(PcmBoundaryKind::RepeatAb {
                            start: pcm.start,
                            end: pcm.end,
                        })
                    {
                        if pcm.first_wrap.is_some() {
                            pcm.exit = Some(self.pcm_media_in);
                        } else {
                            self.repeat_pcm = None;
                        }
                    } else {
                        pcm.first_wrap.get_or_insert(self.pcm_media_in);
                        self.next = pcm.start;
                        break Some(pcm.end);
                    }
                } else {
                    break Some(pcm.end);
                }
            }
            if let Some(fade) = self
                .overlap
                .as_ref()
                .filter(|fade| fade.continuation.is_some() && fade.mixed == 0)
            {
                if self.next < fade.start {
                    break Some(fade.start);
                }
                if !allow_pcm(PcmBoundaryKind::Crossfade { next: fade.next }) {
                    self.overlap = None;
                    continue;
                }
            }
            let program_end = self.range().end.or_else(|| {
                self.overlap
                    .as_ref()
                    .and_then(|_| self.decoder.total_frames())
            });
            if self.active_segment + 1 == self.segments.len() {
                if program_end.is_none_or(|end| self.next < end) {
                    break program_end;
                }
                if let Some(tail) = self.outgoing_tail.as_mut() {
                    if !tail.committed {
                        if !allow_tail(tail.plan) {
                            self.outgoing_tail = None;
                            self.finish()?;
                            return Ok(());
                        }
                        tail.committed = true;
                        let silence = tail.silence_at_entry;
                        self.stage_pregap(silence);
                        continue;
                    }
                    if tail.plan.range.end.is_some_and(|end| self.next < end) {
                        break tail.plan.range.end;
                    }
                }
                if self.switch_prepared_crossfade(allow_pcm) {
                    continue;
                }
                self.finish()?;
                return Ok(());
            }
            if program_end != Some(self.next) {
                break program_end;
            }
            self.active_segment += 1;
        };
        let block_units = if self.source.encoding == Encoding::DsdMsb {
            DSD_BLOCK_BYTES * 8
        } else {
            BLOCK
        };
        let units = end.map_or(block_units, |end| {
            (end - self.next).min(block_units as u64) as usize
        });
        let channels = usize::from(self.source.channels);
        let samples = units * channels;
        let cached_repeat = self
            .repeat_pcm
            .as_ref()
            .filter(|pcm| pcm.first_wrap.is_some() && pcm.exit.is_none());
        let count = if let Some(pcm) = cached_repeat {
            pcm.fill(
                self.next,
                &mut self.decoded_i32,
                &mut self.decoded_f32,
                units,
            )
        } else {
            match self.source.encoding {
                Encoding::S32 { .. } => self
                    .decoder
                    .read(AudioMut::S32(&mut self.decoded_i32[..samples]))?,
                Encoding::F32 => self
                    .decoder
                    .read(AudioMut::F32(&mut self.decoded_f32[..samples]))?,
                Encoding::DsdMsb => {
                    let want = units.div_ceil(8) * channels;
                    self.decoder
                        .read(AudioMut::Dsd(&mut self.decoded_dsd[..want]))?
                        .min(units)
                }
            }
        };
        if count > units {
            return Err(invalid("decoder returned more frames than requested"));
        }
        if count == 0 {
            if self.outgoing_tail.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "outgoing PCM source ended before its verified extent",
                )
                .into());
            }
            self.finish()?;
            return Ok(());
        }
        let entry = self.segments[self.active_segment].0;
        // A ReplayGain plan belongs to a decoded entry, not to the volume
        // control. Applying it before the volume ramp prevents the outgoing
        // track's gain from leaking across a buffered gapless boundary.
        let replay = if effects.bit_perfect || self.wire.is_passthrough() {
            ReplayGainAdjustment::default()
        } else {
            self.incoming_replaygain
                .filter(|(id, _)| *id == entry)
                .map(|(_, gain)| gain)
                .or_else(|| effects.replaygain.get(&entry).copied())
                .unwrap_or_default()
        };
        let ramp = 1.0 / (f64::from(self.source.rate) * 0.012).max(1.0);
        let volume_adjusted = !effects.bit_perfect && (*gain != 1.0 || requested_gain != 1.0);
        let modified = volume_adjusted
            || !replay.is_identity()
            || self.overlap.is_some()
            || (effects.buffering.force_f32_before_soft_volume
                && !effects.bit_perfect
                && !self.wire.is_passthrough());
        let float_processing = self.float_processing();
        let mut observe_replaygain = !float_processing
            && self.dither.is_none()
            && self.overlap.is_none()
            && self.first_replaygain_frame.is_none()
            && replay.has_nonunity_gain();
        let (source_encoding, wire_encoding) = (self.source.encoding, self.wire.encoding);
        let mut apply_gain = |original: f64, volume: f64, frame_index: usize, channel: usize| {
            let before_volume = replay.apply(original);
            let before_volume = self.overlap.as_ref().map_or(before_volume, |overlap| {
                overlap.blend(
                    before_volume,
                    self.next + frame_index as u64,
                    channel,
                    channels,
                )
            });
            let scaled = if effects.buffering.force_f32_before_soft_volume
                && !effects.bit_perfect
                && !self.wire.is_passthrough()
            {
                f64::from((before_volume as f32) * (volume as f32))
            } else {
                before_volume * volume
            };
            if observe_replaygain
                && changed_by_replaygain(original * volume, scaled, source_encoding, wire_encoding)
            {
                self.output_replaygain_frame = Some(frame_index);
                observe_replaygain = false;
            }
            scaled
        };
        let mut volume = || {
            if volume_adjusted {
                *gain += (requested_gain - *gain) * ramp;
                if (*gain - requested_gain).abs() < 1e-9 {
                    *gain = requested_gain;
                }
                *gain
            } else {
                1.0
            }
        };
        match self.source.encoding {
            Encoding::S32 { valid_bits } => {
                let narrowing = self
                    .dither
                    .as_ref()
                    .is_some_and(|q| valid_bits > q.target_bits());
                self.output_dithered =
                    !float_processing && self.dither.is_some() && (modified || narrowing);
                for (frame_index, frame) in self.decoded_i32[..count * channels]
                    .chunks_exact(channels)
                    .enumerate()
                {
                    let volume = volume();
                    for (channel, &value) in frame.iter().enumerate() {
                        if float_processing || modified || narrowing {
                            let scaled = apply_gain(
                                f64::from(value) / 2_147_483_648.0,
                                volume,
                                frame_index,
                                channel,
                            );
                            if float_processing {
                                self.pcm.push(scaled as f32);
                            } else {
                                let code = self.dither.as_mut().map_or_else(
                                    || scaled_int(scaled),
                                    |quantizer| quantizer.quantize(scaled, channel),
                                );
                                append_s32(&mut self.output, code, self.wire.encoding);
                            }
                        } else {
                            append_s32(&mut self.output, value, self.wire.encoding);
                        }
                    }
                }
            }
            Encoding::F32 => {
                // A quantizer only exists for an integer transport.
                self.output_dithered = !float_processing && self.dither.is_some();
                for (frame_index, frame) in self.decoded_f32[..count * channels]
                    .chunks_exact(channels)
                    .enumerate()
                {
                    let volume = volume();
                    for (channel, &value) in frame.iter().enumerate() {
                        if !modified
                            && !float_processing
                            && self.wire.encoding == WireEncoding::F32Le
                        {
                            self.output.extend_from_slice(&value.to_le_bytes());
                            continue;
                        }
                        let scaled = apply_gain(f64::from(value), volume, frame_index, channel);
                        if float_processing {
                            self.pcm.push(scaled as f32);
                        } else if self.wire.encoding == WireEncoding::F32Le {
                            self.output
                                .extend_from_slice(&(scaled as f32).to_le_bytes());
                        } else {
                            let code = self.dither.as_mut().map_or_else(
                                || scaled_int(scaled),
                                |quantizer| quantizer.quantize(scaled, channel),
                            );
                            append_s32(&mut self.output, code, self.wire.encoding);
                        }
                    }
                }
            }
            Encoding::DsdMsb => {
                self.dsd
                    .push(self.wire, &self.decoded_dsd, count, &mut self.output)
            }
        }
        if float_processing {
            if self.eq.is_some()
                || self
                    .full_rack
                    .as_ref()
                    .is_some_and(PreparedPcmRack::has_graphic_eq)
            {
                let preset = effects
                    .eq_per_track
                    .get(&entry)
                    .copied()
                    .unwrap_or(effects.eq_default);
                if preset != self.eq_preset {
                    if let Some(eq) = &mut self.eq {
                        eq.set_preset(preset)?;
                    }
                    if let Some(rack) = &mut self.full_rack {
                        rack.set_graphic_eq(preset)?;
                    }
                    self.eq_preset = preset;
                }
            }
            self.process_float()?;
        }
        self.next = self.next.saturating_add(count as u64);
        self.pcm_media_in = self.pcm_media_in.saturating_add(count as u64);
        if let Some(overlap) = &mut self.overlap {
            overlap.mixed = self
                .next
                .saturating_sub(overlap.start)
                .min(overlap.frames as u64) as usize;
        }
        // The decoder contract returns source bits; if an unaligned request
        // at a track boundary read ahead, restore the exact starting bit.
        if !self
            .repeat_pcm
            .as_ref()
            .is_some_and(|pcm| pcm.first_wrap.is_some() && pcm.exit.is_none())
            && self.decoder.position() != self.next
        {
            if self.outgoing_tail.is_some() {
                return Err(invalid(
                    "outgoing PCM decoder did not keep its exact cursor",
                ));
            }
            self.decoder.seek(self.next)?;
        }
        Ok(())
    }

    fn format_samples(
        out: &mut Vec<u8>,
        samples: &[f32],
        wire: WireFormat,
        dither: &mut Option<IntegerDither>,
    ) {
        for (index, sample) in samples.iter().enumerate() {
            if wire.encoding == WireEncoding::F32Le {
                out.extend_from_slice(&sample.to_le_bytes());
            } else {
                let value = f64::from(*sample);
                let code = dither.as_mut().map_or_else(
                    || scaled_int(value),
                    |q| q.quantize(value, index % usize::from(wire.channels)),
                );
                append_s32(out, code, wire.encoding);
            }
        }
    }

    fn feed_float(
        samples: &[f32],
        resampler: &mut Option<SincResampler>,
        converted: &mut Vec<f32>,
        output: &mut Vec<u8>,
        wire: WireFormat,
        dither: &mut Option<IntegerDither>,
    ) -> io::Result<()> {
        if let Some(resampler) = resampler {
            resampler.push(samples, converted)?;
            Self::format_samples(output, converted, wire, dither);
            converted.clear();
        } else {
            Self::format_samples(output, samples, wire, dither);
        }
        Ok(())
    }

    fn process_float(&mut self) -> io::Result<()> {
        if let Some(rack) = &mut self.full_rack {
            rack.push(&self.pcm, &mut self.tempo_samples)?;
            Self::feed_float(
                &self.tempo_samples,
                &mut self.resampler,
                &mut self.converted,
                &mut self.output,
                self.wire,
                &mut self.dither,
            )?;
            self.output_dithered |= self.dither.is_some();
            self.pcm.clear();
            self.tempo_samples.clear();
            return Ok(());
        }
        self.process_float_from(0)
    }

    fn process_float_from(&mut self, first_stage: usize) -> io::Result<()> {
        let channels = self.source.channels as usize;
        let mut skip_samples = 0;
        for stage in self.dsp_order.stages.into_iter().skip(first_stage) {
            let valid = &mut self.pcm[skip_samples..];
            match stage {
                PcmStageKind::GraphicEq => {
                    if let Some(eq) = &mut self.eq {
                        eq.process(valid);
                        let skip_frames = self.eq_delay.min(valid.len() / channels);
                        self.eq_delay -= skip_frames;
                        skip_samples += skip_frames * channels;
                    }
                }
                PcmStageKind::ParametricEq => {
                    if let Some(peq) = &mut self.peq {
                        peq.process(valid);
                    }
                }
                PcmStageKind::Fir => {
                    if let Some(convolver) = &mut self.convolver {
                        convolver.process(valid);
                    }
                }
                PcmStageKind::Bs2b => {
                    if let Some(bs2b) = &mut self.bs2b {
                        bs2b.process(valid);
                    }
                }
                _ => {}
            }
        }
        let valid = &mut self.pcm[skip_samples..];
        let samples = if let Some(tempo) = &mut self.tempo {
            tempo.push(valid, &mut self.tempo_samples)?;
            &self.tempo_samples
        } else {
            &*valid
        };
        Self::feed_float(
            samples,
            &mut self.resampler,
            &mut self.converted,
            &mut self.output,
            self.wire,
            &mut self.dither,
        )?;
        self.output_dithered |= self.dither.is_some();
        self.pcm.clear();
        self.tempo_samples.clear();
        Ok(())
    }

    fn finish(&mut self) -> io::Result<()> {
        self.dsd.finish(self.wire, &mut self.output);
        if let Some(rack) = &mut self.full_rack {
            rack.finish(&mut self.tempo_samples)?;
            Self::feed_float(
                &self.tempo_samples,
                &mut self.resampler,
                &mut self.converted,
                &mut self.output,
                self.wire,
                &mut self.dither,
            )?;
            self.output_dithered |= self.dither.is_some();
            self.tempo_samples.clear();
        }
        if let (Some(eq), Some(graphic_index)) = (&self.eq, self.dsp_order.graphic_index) {
            // Drain only the delay introduced by SuperEQ. Fabricating input
            // for earlier stages would leak their tail into the media and
            // mutate their state. Subsequent stages still process the delayed
            // real frames normally.
            self.pcm
                .resize(eq.latency_frames() * self.source.channels as usize, 0.0);
            self.process_float_from(graphic_index)?;
        }
        if let Some(tempo) = &mut self.tempo {
            tempo.finish(&mut self.tempo_samples)?;
            Self::feed_float(
                &self.tempo_samples,
                &mut self.resampler,
                &mut self.converted,
                &mut self.output,
                self.wire,
                &mut self.dither,
            )?;
            self.output_dithered |= self.dither.is_some();
            self.tempo_samples.clear();
        }
        if let Some(resampler) = &mut self.resampler {
            resampler.finish(&mut self.converted)?;
            Self::format_samples(
                &mut self.output,
                &self.converted,
                self.wire,
                &mut self.dither,
            );
            self.output_dithered |= self.dither.is_some();
            self.converted.clear();
        }
        self.finalized = true;
        Ok(())
    }

    fn push(
        &mut self,
        gain: &mut f64,
        requested: f64,
        effects: &Effects,
        allow_tail: &mut impl FnMut(OutgoingPcmTail) -> bool,
        allow_pcm: &mut impl FnMut(PcmBoundaryKind) -> bool,
    ) -> Result<(), PlaybackError> {
        // Supply equivalent wall-clock audio at high source rates, rather
        // than assuming a 4096-frame read lasts as long as at 48 kHz.
        let block_budget = (16 * u64::from(self.source.rate).div_ceil(48_000)).clamp(16, 64);
        let block_budget = if self.wire.is_passthrough() {
            16
        } else {
            block_budget
        };
        for _ in 0..block_budget {
            if self.output_sent < self.output.len() {
                let first = self.producer.written_frames();
                let written = self.producer.write(&self.output[self.output_sent..]);
                // Classify these already-formatted bytes, not the current
                // DSP chain (which can have changed while the FIFO was full).
                if written != 0 && self.first_dithered_frame.is_none() && self.output_dithered {
                    self.first_dithered_frame = Some(first);
                }
                let frame_bytes = self.wire.frame_bytes();
                if self.first_replaygain_frame.is_none() {
                    if let Some(offset) = self
                        .output_replaygain_frame
                        .and_then(|frame| frame.checked_sub(self.output_sent / frame_bytes))
                        .filter(|&offset| offset < written)
                    {
                        self.first_replaygain_frame = Some(first.saturating_add(offset as u64));
                    }
                }
                self.output_sent += written * frame_bytes;
                if self.output_sent < self.output.len() {
                    break;
                }
            }
            self.output.clear();
            self.output_sent = 0;
            self.output_dithered = false;
            self.output_replaygain_frame = None;
            if self.finalized {
                self.producer.finish();
                break;
            }
            if self.producer.free_frames() == 0 {
                break;
            }
            self.decode(gain, requested, effects, allow_tail, allow_pcm)?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Effects {
    eq_default: EqPreset,
    reserve_global_eq: bool,
    eq_per_track: BTreeMap<EntryId, EqPreset>,
    peq: Option<PeqPreset>,
    bs2b: Option<Bs2bPreset>,
    convolver: Option<FirImpulse>,
    full_chain: Option<PcmDspChain>,
    buffering: PcmBufferPreferences,
    dsp_order: PcmDspOrder,
    dither: DitherMode,
    replaygain: BTreeMap<EntryId, ReplayGainAdjustment>,
    tempo: Option<(f64, f64)>,
    bit_perfect: bool,
}

impl Effects {
    fn matches_prepared_dsp_assets(&self, session: &Session, chain: &PcmDspChain) -> bool {
        let (mut peq, mut fir, mut bs2b) = (None, None, None);
        for stage in chain.stages() {
            match stage {
                PcmStageSpec::GraphicEq => {}
                PcmStageSpec::ParametricEq(p) if session.peq.is_some() => peq = Some(p),
                PcmStageSpec::Fir(impulse) if session.convolver.is_some() => fir = Some(impulse),
                PcmStageSpec::Bs2b(preset) if session.bs2b.is_some() => bs2b = Some(*preset),
                _ => return false,
            }
        }
        peq == self.peq.as_ref() && fir == self.convolver.as_ref() && bs2b == self.bs2b
    }

    fn needs_eq(&self) -> bool {
        self.dsp_order.graphic_index.is_some()
            && (self.reserve_global_eq
                || self.eq_default != EqPreset::default()
                || self
                    .eq_per_track
                    .values()
                    .any(|p| *p != EqPreset::default()))
    }
}

struct Replug {
    cursor: u64,
    wire: WireFormat,
    deadline: Instant,
    next_try: Instant,
    original: OutputError,
}

/// Control-side playback session. Drive it regularly from a player service
/// thread; decoding and format negotiation may perform blocking I/O.
pub struct Playback {
    output: Box<dyn AudioOutput>,
    options: PlaybackOptions,
    session: Option<Session>,
    current: PlaybackPosition,
    last_output_failure: OutputDiagnostics,
    paused_at: Option<Instant>,
    released: bool,
    gain: f64,
    requested_gain: f64,
    pcm_rate_policy: PcmRatePolicy,
    pcm_precision_policy: PcmPrecisionPolicy,
    format_preroll_ms: u32,
    last_started_wire: Option<WireFormat>,
    drained_outgoing_tail_epoch: Option<u64>,
    drained_crossfade: Option<(u64, EntryId, u64)>,
    audible_crossfade: Option<EntryId>,
    effects: Effects,
    pending_full_chain: Option<PcmDspChain>,
    pending_buffering: Option<PcmBufferPreferences>,
    output_recovery: Option<crate::OutputRecoveryControl>,
    alsa_resampling_applied: Option<bool>,
    alsa_resampling_refused: Option<bool>,
    replug: Option<Replug>,
    visualization_enabled: bool,
}

impl Playback {
    pub fn new(output: Box<dyn AudioOutput>, options: PlaybackOptions) -> Self {
        Self {
            output,
            options,
            session: None,
            current: PlaybackPosition::default(),
            last_output_failure: OutputDiagnostics::default(),
            paused_at: None,
            released: false,
            gain: 1.0,
            requested_gain: 1.0,
            pcm_rate_policy: PcmRatePolicy::Original,
            pcm_precision_policy: PcmPrecisionPolicy::default(),
            format_preroll_ms: 0,
            last_started_wire: None,
            drained_outgoing_tail_epoch: None,
            drained_crossfade: None,
            audible_crossfade: None,
            effects: Effects::default(),
            pending_full_chain: None,
            pending_buffering: None,
            output_recovery: None,
            alsa_resampling_applied: None,
            alsa_resampling_refused: None,
            replug: None,
            visualization_enabled: false,
        }
    }

    /// Attach the control belonging to this already constructed PCM wrapper.
    pub fn attach_output_recovery(&mut self, control: crate::OutputRecoveryControl) {
        control.set_exact_pcm(self.effects.bit_perfect);
        self.output_recovery = Some(control);
    }

    pub fn active_pcm_backend(&self) -> Option<crate::PcmBackend> {
        self.output_recovery.as_ref()?.active_backend()
    }

    /// A rejected ALSA setting leaves the last accepted setting active and
    /// is observable by the app rather than silently reopening every poll.
    pub fn refused_alsa_resampling(&self) -> Option<bool> {
        self.alsa_resampling_refused
    }

    fn note_output_policy(&mut self) {
        self.alsa_resampling_applied = self.output_recovery.as_ref().and_then(|control| {
            (control.active_backend() == Some(crate::PcmBackend::Alsa))
                .then(|| control.observed_resampling())
                .flatten()
        });
        self.alsa_resampling_refused = None;
    }

    fn can_rebuild_ordinary_pcm(&self) -> bool {
        !self.effects.bit_perfect
            && self.options.dsd_mode == DsdMode::Auto
            && self.session.as_ref().is_some_and(|session| {
                !session.wire.is_passthrough()
                    && session.source.encoding != Encoding::DsdMsb
                    && session.outgoing_tail.is_none()
                    && session.overlap.is_none()
                    && session.gap_pending == 0
            })
    }

    fn service_alsa_resampling(&mut self) -> Result<(), PlaybackError> {
        let Some(control) = self.output_recovery.clone() else {
            return Ok(());
        };
        if !self.can_rebuild_ordinary_pcm()
            || self.paused_at.is_some()
            || self.current.ended
            || control.active_backend() != Some(crate::PcmBackend::Alsa)
        {
            return Ok(());
        }
        let Some(prior) = self.alsa_resampling_applied else {
            self.note_output_policy();
            return Ok(());
        };
        let requested = control.policy().alsa_resampling;
        if requested == prior {
            self.alsa_resampling_refused = None;
            return Ok(());
        }
        if self.alsa_resampling_refused == Some(requested) {
            return Ok(());
        }
        let target = self.current.absolute_frames;
        self.gain = 0.0;
        self.seek_inner_reconfigure(target, None, None, Some((control, prior)), None)?;
        Ok(())
    }

    /// Configure PCM buffering; the ring geometry changes on the next open.
    pub fn set_pcm_buffer_preferences(
        &mut self,
        preferences: PcmBufferPreferences,
    ) -> Result<(), PlaybackError> {
        self.validate_buffering(preferences)?;
        self.effects.buffering = preferences;
        Ok(())
    }

    fn validate_buffering(&self, preferences: PcmBufferPreferences) -> Result<(), PlaybackError> {
        let buffer = preferences.buffer_ms.unwrap_or(self.options.buffer_ms);
        if !(10..=30_000).contains(&buffer)
            || preferences.prebuffer_ms.is_some_and(|ms| ms > buffer)
        {
            return Err(invalid(
                "audio buffer must be 10–30000 ms, with prebuffer no longer than the buffer",
            ));
        }
        Ok(())
    }

    pub fn stage_pcm_rack_with_buffering(
        &mut self,
        chain: PcmDspChain,
        preferences: PcmBufferPreferences,
    ) -> Result<(), PlaybackError> {
        self.validate_buffering(preferences)?;
        self.pending_buffering = Some(preferences);
        self.stage_pcm_rack_for_next_track(chain);
        Ok(())
    }

    /// Keep an already validated rack for the next normally opened track, even
    /// when the current stream cannot accept a live geometry or timing change.
    pub fn stage_pcm_rack_for_next_track(&mut self, chain: PcmDspChain) {
        self.pending_full_chain = Some(chain);
    }

    /// Configure 0–1000 ms of transport silence for future accepted rate or
    /// PCM/DoP/native transitions. The first stream, same-format seeks, and
    /// uninterrupted gapless boundaries do not insert a new prefix.
    pub fn set_format_preroll_ms(&mut self, millis: u32) -> Result<(), PlaybackError> {
        if millis > 1_000 {
            return Err(invalid("format pre-roll must be between 0 and 1000 ms"));
        }
        self.format_preroll_ms = millis;
        Ok(())
    }

    fn arm_format_preroll(&self, session: &mut Session) {
        fn mode(format: WireFormat) -> u8 {
            match format.encoding {
                WireEncoding::NativeDsd { .. } => 1,
                WireEncoding::Dop24PackedLe | WireEncoding::DopS32Le => 2,
                _ => 0,
            }
        }
        if self.format_preroll_ms > 0
            && self.last_started_wire.is_some_and(|previous| {
                previous.rate != session.wire.rate || mode(previous) != mode(session.wire)
            })
        {
            if let Some(render) = &mut session.render {
                let frames = u64::from(session.wire.rate)
                    .saturating_mul(u64::from(self.format_preroll_ms))
                    .div_ceil(1_000);
                render.prepend_silence(frames);
            }
        }
    }

    pub fn devices(&mut self) -> Result<Vec<OutputDevice>, PlaybackError> {
        Ok(self.output.devices()?)
    }

    /// Format accepted by the currently open output. This can be available
    /// before rendering starts or while the open output is paused. A released,
    /// stopped, or failed output has no negotiated format.
    ///
    /// The rate is in transport frames per second, not the position clock,
    /// a sound server's graph clock, or the DAC's hardware rate.
    pub fn negotiated_format(&self) -> Option<WireFormat> {
        if self.released {
            return None;
        }
        self.session.as_ref().map(|session| session.wire)
    }

    /// DSP stages actually prepared and observed for the current output.
    /// An unreleased paused stream keeps its most recent observations;
    /// stop, release, or terminal failure has no current snapshot. Exact PCM,
    /// DoP, and native DSD expose empty stage sets, not a hardware claim.
    pub fn pcm_processing(&self) -> Option<PcmProcessingSnapshot> {
        if self.released {
            return None;
        }
        self.session
            .as_ref()
            .map(|session| session.pcm_processing(self.current.epoch))
    }

    /// Prepared and submitted stages in the full ordered PCM DSP chain.
    /// Raw transports and released sessions have no snapshot.
    pub fn pcm_dsp_snapshot(&self) -> Option<PcmDspSnapshot> {
        if self.released {
            return None;
        }
        let session = self.session.as_ref().filter(|s| !s.wire.is_passthrough())?;
        Some(session.pcm_dsp_snapshot(self.current.epoch))
    }

    /// Whether the current/full PCM rack will provide clipping protection.
    pub fn configured_pcm_limiter(&self) -> bool {
        !self.effects.bit_perfect && self.effects.full_chain.as_ref().is_some_and(|chain| {
            chain.stages().iter().any(|stage| matches!(stage, PcmStageSpec::Limiter { .. }))
        })
    }

    /// Prepared processor observations and whether this stream has submitted
    /// an ordinary PCM overlap. This does not infer device DSP.
    pub fn pcm_extended_signal(&self) -> Option<(PcmExtendedSignal, PcmExtendedSignal)> {
        let session = self.session.as_ref().filter(|session| {
            !self.released && !self.effects.bit_perfect && !session.wire.is_passthrough()
        })?;
        let prepared = PcmExtendedSignal {
            limiter: session.full_has(PcmStageKind::Limiter),
            channel_matrix: session.full_has(PcmStageKind::ChannelMatrix),
            crossfade: session.overlap.is_some() || session.crossfade_clock.is_some(),
        };
        let heard_overlap = session.crossfade_started.is_some()
            || session.overlap.as_ref().is_some_and(|overlap| {
                let first = session
                    .pcm_media_base
                    .saturating_add(overlap.start.saturating_sub(session.baseline));
                overlap.mixed != 0 && session.submitted_frames > first
            });
        let submitted = if session.submitted_frames == 0 {
            PcmExtendedSignal::default()
        } else {
            PcmExtendedSignal {
                crossfade: heard_overlap,
                ..prepared
            }
        };
        Some((prepared, submitted))
    }

    pub fn active_pcm_rack_stages(&self) -> Option<impl Iterator<Item = PcmStageKind> + '_> {
        if self.released {
            return None;
        }
        Some(self.session.as_ref()?.full_rack.as_ref()?.active_stages())
    }

    /// Prepared and submitted stages following the graphic EQ anchor. Raw transports
    /// and released sessions have no snapshot. Strict PCM stages are empty.
    pub fn pcm_post_eq_snapshot(&self) -> Option<PcmPostEqSnapshot> {
        if self.released {
            return None;
        }
        let session = self.session.as_ref().filter(|s| !s.wire.is_passthrough())?;
        Some(session.pcm_post_eq_snapshot(self.current.epoch))
    }

    /// Latest optional output observations for this open playback session.
    pub fn output_diagnostics(&self) -> OutputDiagnostics {
        if self.negotiated_format().is_some() {
            self.output.diagnostics()
        } else {
            OutputDiagnostics::default()
        }
    }

    /// ALSA PCM handle type observed for the current accepted transport, not
    /// a physical DAC or end-to-end bit-perfect claim. A corked stream retains
    /// its observation; a released, stopped, or failed stream does not.
    pub fn alsa_route(&self) -> Option<AlsaRoute> {
        self.negotiated_format()?;
        self.output.alsa_route()
    }

    /// The observations captured before cleanup following a failed `poll()`.
    /// Starting a new plan or calling `stop()` clears the previous observations.
    pub fn last_output_failure_diagnostics(&self) -> OutputDiagnostics {
        self.last_output_failure
    }

    fn negotiate(
        &mut self,
        input: Format,
        pcm_plan_format: Option<PcmPlanFormat>,
    ) -> Result<WireFormat, OutputError> {
        let mut unsupported = None;
        let mut input = input;
        let explicit_rack_rate = !self.effects.bit_perfect
            && self.effects.full_chain.as_ref().is_some_and(|chain| {
                chain
                    .stages()
                    .iter()
                    .any(|stage| matches!(stage, PcmStageSpec::Resampler { .. }))
            });
        if !self.effects.bit_perfect {
            if let Some(chain) = &self.effects.full_chain {
                input = PreparedPcmRack::geometry(chain, input)
                    .map_err(|error| OutputError::Backend(error.to_string()))?;
            }
        }
        let rate = pcm_plan_format.map_or(self.pcm_rate_policy, PcmPlanFormat::rate);
        let precision = pcm_plan_format.map_or(self.pcm_precision_policy, |p| {
            p.precision_on(self.pcm_precision_policy)
        });
        // A normal ALSA route can stay on its established hardware rate
        // and let the PCM producer resample. The explicit reopen preference
        // instead follows the next source rate; a deliberately fixed rate or
        // an explicit DSP resampler always takes precedence.
        let stable_alsa_rate = self.output_recovery.as_ref().and_then(|control| {
            let policy = control.policy();
            (control.preferred_backend() == crate::PcmBackend::Alsa
                && !policy.reopen_alsa_on_rate_change
                && policy.alsa_resampling
                && rate == PcmRatePolicy::Original
                && pcm_plan_format.is_none()
                && !explicit_rack_rate)
                .then_some(self.last_started_wire)
                .flatten()
                .filter(|wire| {
                    !wire.is_passthrough()
                        && wire.channels == input.channels
                        && wire.channel_mask == input.channel_mask
                })
                .map(|wire| wire.rate)
        });
        let input = if input.encoding != Encoding::DsdMsb && !self.effects.bit_perfect {
            Format {
                rate: if explicit_rack_rate && pcm_plan_format.is_none() {
                    input.rate
                } else {
                    stable_alsa_rate.unwrap_or_else(|| rate.target_hz(input.rate))
                },
                ..input
            }
        } else {
            input
        };
        let precision = if self.effects.bit_perfect {
            None
        } else {
            precision.explicit_target(input.encoding)
        };
        for candidate in candidates(input, self.options.dsd_mode, precision) {
            if self.effects.bit_perfect
                && candidate.encoding == WireEncoding::F32Le
                && input.encoding != Encoding::F32
            {
                continue;
            }
            if self.effects.bit_perfect
                && input.encoding == Encoding::F32
                && candidate.encoding != WireEncoding::F32Le
            {
                continue;
            }
            match self.output.open(self.options.device.as_deref(), candidate) {
                Ok(()) => return Ok(candidate),
                Err(e @ OutputError::Unsupported(_)) => unsupported = Some(e),
                Err(e) => return Err(e),
            }
        }
        Err(unsupported.unwrap_or_else(|| {
            OutputError::Unavailable("no compatible transport for source".into())
        }))
    }

    pub fn play(
        &mut self,
        id: EntryId,
        decoder: Box<dyn Decoder>,
        range: TrackRange,
    ) -> Result<(), PlaybackError> {
        self.play_sequence(decoder, &[(id, range)])
    }

    /// Each consecutive pair must share one already-open decoder, have finite
    /// intermediate bounds and be exactly adjacent in source units.
    pub fn play_sequence(
        &mut self,
        decoder: Box<dyn Decoder>,
        segments: &[(EntryId, TrackRange)],
    ) -> Result<(), PlaybackError> {
        let plan: Vec<_> = segments
            .iter()
            .map(|&(entry, range)| PlaybackSegment {
                entry,
                range,
                pregap_frames: 0,
            })
            .collect();
        self.play_segments(decoder, &plan)
    }

    /// Start a same-source plan with explicit zero-valued PCM gaps. Direct
    /// track selection can use play() with the source's INDEX 01 range.
    pub fn play_segments(
        &mut self,
        decoder: Box<dyn Decoder>,
        plan: &[PlaybackSegment],
    ) -> Result<(), PlaybackError> {
        self.play_segments_detailed(decoder, plan)
            .map_err(PlaybackStartError::into_playback_error)
    }

    /// Same fresh start as [Self::play_segments], with output negotiation
    /// distinguished from decoder, previous-release and session errors.
    pub fn play_segments_detailed(
        &mut self,
        decoder: Box<dyn Decoder>,
        plan: &[PlaybackSegment],
    ) -> Result<(), PlaybackStartError> {
        self.play_segments_inner(decoder, plan, None, None)
    }

    /// Start one new whole PCM program at zero on the already chosen logical
    /// endpoint. This does not replace an active/paused program or update
    /// the playback defaults. A later seek or uncork after release must use
    /// the same accepted wire without renegotiating a substitute.
    ///
    /// The caller must verify a pinned endpoint and original, unconverted
    /// PCM provenance. Compare the supplied original decoder format from
    /// before any conversion with the decoder being handed to this method.
    /// This is not proof of hardware identity or the output graph's clock.
    pub fn play_segments_with_pcm_format(
        &mut self,
        decoder: Box<dyn Decoder>,
        plan: &[PlaybackSegment],
        original_pcm: Format,
        pair: PcmPlanFormat,
    ) -> Result<(), PlaybackStartError> {
        if self.session.is_some() || self.current.status != PlaybackStatus::Stopped {
            return Err(PlaybackError::Output(OutputError::Busy(
                "stop playback before starting a new PCM format plan".into(),
            ))
            .into());
        }
        if !release::explicit_endpoint(self.options.device.as_deref()) {
            return Err(PlaybackError::Output(OutputError::Unavailable(
                "select an explicit endpoint for a new PCM format plan".into(),
            ))
            .into());
        }
        if self.effects.bit_perfect
            || self.options.dsd_mode != DsdMode::Auto
            || original_pcm.encoding == Encoding::DsdMsb
            || decoder.format() != original_pcm
            || decoder.position() != 0
            || !matches!(
                plan,
                [one] if one.range == TrackRange::default() && one.pregap_frames == 0
            )
        {
            return Err(
                invalid("a new PCM format needs a fresh ordinary whole PCM program").into(),
            );
        }
        self.play_segments_inner(decoder, plan, None, Some(pair))
    }

    /// Start a plan at an explicit seek coordinate in its first range.
    ///
    /// The range and its visible position origin stay unchanged. The seek
    /// skips the first authored gap, even at the start of the range. Later
    /// adjacent segments still play their gaps normally.
    pub fn play_segments_from(
        &mut self,
        decoder: Box<dyn Decoder>,
        plan: &[PlaybackSegment],
        absolute: u64,
    ) -> Result<(), PlaybackError> {
        self.play_segments_inner(decoder, plan, Some(absolute), None)
            .map_err(PlaybackStartError::into_playback_error)
    }

    fn play_segments_inner(
        &mut self,
        mut decoder: Box<dyn Decoder>,
        plan: &[PlaybackSegment],
        explicit_start: Option<u64>,
        pcm_plan_format: Option<PcmPlanFormat>,
    ) -> Result<(), PlaybackStartError> {
        let segments: Vec<_> = plan.iter().map(|p| (p.entry, p.range)).collect();
        let pregaps: Vec<_> = plan.iter().map(|p| p.pregap_frames).collect();
        if decoder.format().encoding == Encoding::DsdMsb && pregaps.iter().any(|&n| n != 0) {
            return Err(invalid("authored pregap requires a PCM source").into());
        }
        let &(first_id, first) = segments
            .first()
            .ok_or_else(|| invalid("empty playback plan"))?;
        for &(_, range) in &segments {
            TrackRange::new(range.start, range.end)?;
        }
        for pair in segments.windows(2) {
            if pair[0].1.end != Some(pair[1].1.start) {
                return Err(invalid("playback ranges are not adjacent").into());
            }
        }
        decoder.format().validate()?;
        if decoder.format().channels > 32 {
            return Err(invalid("too many playback channels").into());
        }
        let absolute = explicit_start.unwrap_or(first.start);
        if absolute < first.start || first.end.is_some_and(|end| absolute > end) {
            return Err(invalid("start outside the first playback range").into());
        }
        if explicit_start.is_some() || decoder.position() != absolute {
            decoder.seek(absolute)?;
        }
        self.stop()?;
        if let Some(buffering) = self.pending_buffering.take() {
            self.set_pcm_buffer_preferences(buffering)?;
        }
        if let Some(chain) = self.pending_full_chain.take() {
            self.configure_pcm_dsp_chain(chain)?;
        }
        let source = decoder.format();
        let wire = self
            .negotiate(source, pcm_plan_format)
            .map_err(PlaybackStartError::OutputNegotiation)?;
        let epoch = self.current.epoch;
        self.current.entry = Some(first_id);
        self.current.absolute_frames = absolute;
        self.current.position_frames = absolute - first.start;
        self.current.length_frames = first.len();
        self.current.rate_hz = source.rate;
        self.current.volume_writable = !wire.is_passthrough() && !self.effects.bit_perfect;
        self.current.status = PlaybackStatus::Buffering;
        let mut session = match Session::start(
            decoder,
            segments,
            pregaps,
            wire,
            epoch,
            self.effects
                .buffering
                .buffer_ms
                .unwrap_or(self.options.buffer_ms),
            &self.effects,
        ) {
            Ok(session) => session,
            Err(error) => {
                let _ = self.stop();
                return Err(error.into());
            }
        };
        session.pin_pcm_wire = pcm_plan_format.is_some();
        if explicit_start.is_some() {
            session.set_explicit_cursor(0, absolute);
        }
        session
            .producer
            .set_visualization_enabled(self.visualization_enabled);
        self.arm_format_preroll(&mut session);
        self.session = Some(session);
        self.note_output_policy();
        Ok(())
    }

    pub fn queue_adjacent(
        &mut self,
        entry: EntryId,
        range: TrackRange,
    ) -> Result<(), PlaybackError> {
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| invalid("no track loaded"))?;
        TrackRange::new(range.start, range.end)?;
        if session.finalized
            || session.outgoing_tail.is_some()
            || session.segments.last().and_then(|(_, r)| r.end) != Some(range.start)
        {
            return Err(invalid(
                "cannot append nonadjacent or finalized playback range",
            ));
        }
        session.segments.push((entry, range));
        session.pregaps.push(0);
        Ok(())
    }

    /// Arm one terminal tail against the currently open transport epoch.
    ///
    /// The caller must verify the exact outgoing source and its seekability.
    /// This first path supports a single finite PCM program without an
    /// existing authored gap, at unchanged rate, layout and precision, and
    /// without a float DSP stage. The tail must continue exactly to the
    /// opened decoder's known EOF. A finalized or released session cannot
    /// accept a late tail. Explicit seek or stop discards it.
    pub fn arm_outgoing_pcm_tail(
        &mut self,
        expected_epoch: u64,
        plan: OutgoingPcmTail,
    ) -> Result<(), PlaybackError> {
        if self.current.epoch != expected_epoch || self.released {
            return Err(invalid("outgoing PCM tail transport is no longer current"));
        }
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| invalid("no outgoing PCM program is open"))?;
        if session.finalized
            || session.outgoing_tail.is_some()
            // Preserve the invariant that an armed cross-file program had
            // one processing topology throughout this epoch.
            || session.dsp_edit_revision != 0
            || session.segments.len() != 1
            || session.pregaps[0] != 0
            || !session.can_hold_outgoing_tail()
            || !session.range().len().is_some_and(|len| len > 0)
            || session.range().end != Some(plan.range.start)
            || !plan.range.end.is_some_and(|end| {
                end > plan.range.start
                    && Some(end) == session.decoder.total_frames()
                    && end.checked_add(plan.authored_silence_frames).is_some()
            })
        {
            return Err(invalid("unsupported or nonadjacent outgoing PCM tail"));
        }
        session.outgoing_tail = Some(OutgoingTail {
            plan,
            silence_at_entry: plan.authored_silence_frames,
            committed: false,
        });
        Ok(())
    }

    /// True only after the authorized tail in this epoch reached its full
    /// extent, the output acknowledged drain, and stop succeeded.
    pub fn outgoing_pcm_tail_drained(&self, epoch: u64) -> bool {
        self.drained_outgoing_tail_epoch == Some(epoch)
    }

    /// Nonzero PCM-only crossfade configured for this output route.
    pub fn pcm_crossfade_enabled(&self) -> bool {
        self.crossfade_settings().is_some()
            && self.session.as_ref().is_some_and(|session| {
                !session.wire.is_passthrough() && session.source.encoding != Encoding::DsdMsb
            })
    }

    fn crossfade_settings(&self) -> Option<(u32, CrossfadeCurve)> {
        if self.effects.bit_perfect {
            return None;
        }
        self.effects
            .full_chain
            .as_ref()?
            .stages()
            .iter()
            .find_map(|stage| match stage {
                PcmStageSpec::Crossfade { duration_ms, curve } if *duration_ms != 0 => {
                    Some((*duration_ms, *curve))
                }
                _ => None,
            })
    }

    /// Prepare the incoming prefix on the non-RT control worker before the
    /// outgoing range reaches the overlap. Eligible transitions must be
    /// sequential ordinary PCM, same exact source geometry, and not gapless.
    pub fn arm_pcm_crossfade(
        &mut self,
        next: EntryId,
        incoming: &mut dyn Decoder,
        range: TrackRange,
        replaygain: ReplayGainAdjustment,
    ) -> io::Result<bool> {
        let Some((duration, curve)) = self.crossfade_settings() else {
            return Ok(false);
        };
        let Some(session) = &mut self.session else {
            return Ok(false);
        };
        let Some(end) = session
            .range()
            .end
            .or_else(|| session.decoder.total_frames())
        else {
            return Ok(false);
        };
        let Some(incoming_end) = range.end.or_else(|| incoming.total_frames()) else {
            return Ok(false);
        };
        if session.wire.is_passthrough()
            || session.source.encoding == Encoding::DsdMsb
            || session.source != incoming.format()
            || session.segments.len() != 1
            || session.outgoing_tail.is_some()
            || session.pregaps[0] != 0
            || session.finalized
            || session.overlap.is_some()
        {
            return Ok(false);
        }
        let channels = usize::from(session.source.channels);
        let budget = (64 * 1024 * 1024) / (channels * std::mem::size_of::<f32>());
        let wanted = (u64::from(session.source.rate) * u64::from(duration)).div_ceil(1_000);
        let extent = end
            .saturating_sub(session.next)
            .min(incoming_end.saturating_sub(range.start) / 2)
            .min(wanted)
            .min(budget as u64);
        if extent < 2 {
            return Ok(false);
        }
        let frames = extent as usize;
        if incoming.position() != range.start {
            incoming.seek(range.start)?;
        }
        let mut samples = vec![0.0; frames * channels];
        let mut pcm = vec![0; BLOCK * channels];
        let mut at = 0;
        while at < frames {
            let count = (frames - at).min(BLOCK);
            let target = &mut samples[at * channels..(at + count) * channels];
            let read = match session.source.encoding {
                Encoding::F32 => incoming.read(AudioMut::F32(target))?,
                Encoding::S32 { .. } => {
                    let read = incoming.read(AudioMut::S32(&mut pcm[..target.len()]))?;
                    if read > count {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "incoming PCM returned too many frames",
                        ));
                    }
                    for (sample, int) in target.iter_mut().zip(&pcm[..read * channels]) {
                        *sample = (*int as f64 / 2_147_483_648.0) as f32;
                    }
                    read
                }
                Encoding::DsdMsb => return Ok(false),
            };
            if read == 0 {
                return Ok(false);
            }
            if read > count {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "incoming PCM returned too many frames",
                ));
            }
            at += read;
        }
        session.overlap = Some(PcmOverlap {
            next,
            start: end - extent,
            frames,
            samples,
            curve,
            replaygain,
            mixed: 0,
            continuation: None,
        });
        Ok(true)
    }

    /// The incoming prefix and decoder belong to the same sink epoch.
    /// Ineligible routes do not initiate a stop/reopen crossfade fallback.
    pub fn arm_pcm_crossfade_continuation(
        &mut self,
        next: EntryId,
        mut incoming: Box<dyn Decoder>,
        range: TrackRange,
        replaygain: ReplayGainAdjustment,
    ) -> io::Result<bool> {
        if !self.session.as_ref().is_some_and(|session| {
            session.source.rate == session.wire.rate
                && session.tempo_ratio == 1.0
                && session.resampler.is_none()
                && session.repeat_pcm.is_none()
                && session.crossfade_clock.is_none()
        }) || !self.arm_pcm_crossfade(next, incoming.as_mut(), range, replaygain)?
        {
            return Ok(false);
        }
        let Some(fade) = self
            .session
            .as_mut()
            .and_then(|session| session.overlap.as_mut())
        else {
            return Ok(false);
        };
        if incoming.position() != range.start + fade.frames as u64 {
            self.cancel_uncommitted_pcm_crossfade();
            return Ok(false);
        }
        fade.continuation = Some((incoming, range));
        Ok(true)
    }

    pub fn pcm_crossfade_started(&self) -> Option<EntryId> {
        self.audible_crossfade.or_else(|| {
            self.session
                .as_ref()
                .and_then(|session| session.crossfade_started)
        })
    }

    pub fn acknowledge_pcm_crossfade(&mut self, next: EntryId) {
        if self.audible_crossfade == Some(next) {
            self.audible_crossfade = None;
        }
        if let Some(session) = self
            .session
            .as_mut()
            .filter(|session| session.crossfade_started == Some(next))
        {
            session.crossfade_clock = None;
            session.crossfade_started = None;
        }
    }

    /// Prepare complete original PCM samples on the control/prefetch side.
    /// Only exact 1:1 media/transport clocks and a still-unsubmitted B qualify.
    pub fn arm_pcm_repeat_ab(
        &mut self,
        decoder: &mut dyn Decoder,
        start: u64,
        end: u64,
    ) -> io::Result<bool> {
        Ok(PreparedPcmRepeat::prepare(decoder, start, end)?
            .is_some_and(|prepared| self.install_pcm_repeat_ab(prepared)))
    }

    pub fn install_pcm_repeat_ab(&mut self, prepared: PreparedPcmRepeat) -> bool {
        let Some(session) = self.session.as_mut() else {
            return false;
        };
        let range = session.range();
        let (start, end) = (prepared.repeat.start, prepared.repeat.end);
        if session.wire.is_passthrough()
            || session.source.encoding == Encoding::DsdMsb
            || session.source != prepared.format
            || session.source.rate != session.wire.rate
            || session.tempo_ratio != 1.0
            || session.resampler.is_some()
            || session.tempo.is_some()
            || session.segments.len() != 1
            || session.pregaps[0] != 0
            || session.finalized
            || session.overlap.is_some()
            || session.outgoing_tail.is_some()
            || session.repeat_pcm.is_some()
            || session.crossfade_clock.is_some()
            || start < range.start
            || session.next > end
            || range.end.is_some_and(|limit| end > limit)
        {
            return false;
        }
        session.repeat_wrap_count = 0;
        session.repeat_pcm = Some(prepared.repeat);
        true
    }

    pub fn clear_pcm_repeat_ab(&mut self) {
        if let Some(pcm) = self
            .session
            .as_mut()
            .and_then(|session| session.repeat_pcm.as_mut())
        {
            pcm.cancelled = true;
        }
    }

    pub fn repeat_ab_wrap_count(&self) -> u64 {
        self.session
            .as_ref()
            .map_or(0, |session| session.repeat_wrap_count)
    }

    /// Cancel an uncommitted overlap if the Core successor changed.
    pub fn cancel_uncommitted_pcm_crossfade(&mut self) {
        if let Some(session) = &mut self.session {
            if session
                .overlap
                .as_ref()
                .is_some_and(|overlap| overlap.mixed == 0)
            {
                session.overlap = None;
            }
        }
    }

    /// Once output has drained, frames of this incoming occurrence have
    /// already played and may be skipped at its normal track handoff.
    pub fn drained_pcm_crossfade(&self, epoch: u64, next: EntryId) -> Option<u64> {
        self.drained_crossfade
            .filter(|(owner, entry, _)| *owner == epoch && *entry == next)
            .map(|(_, _, frames)| frames)
    }

    /// Service the producer more often when low buffers or Hi-Res sinks
    /// consume small transport quanta. This is not called from a callback.
    pub fn producer_service_interval(&self) -> Duration {
        let buffer_ms = self
            .effects
            .buffering
            .buffer_ms
            .unwrap_or(self.options.buffer_ms);
        let high_resolution = self
            .session
            .as_ref()
            .is_some_and(|session| !session.wire.is_passthrough() && session.wire.rate >= 176_400);
        Duration::from_millis(u64::from(
            (buffer_ms / 4).clamp(2, if high_resolution { 4 } else { 10 }),
        ))
    }

    pub fn poll(&mut self) -> Result<PlaybackPosition, PlaybackError> {
        self.poll_with_outgoing_pcm_tail(|_, _| false)
    }

    /// Ask the control owner for one admission decision at the program
    /// boundary, before writing any part of the tail. An ordinary poll omits
    /// an unapproved tail. The gate does not run in the render callback;
    /// it must not block on media or device I/O.
    ///
    /// After admission, no queued frames can be revoked by changing the
    /// predicate. Explicit seek or stop discards the stream as usual.
    /// Released pause may recreate the transport and ask again in a new
    /// epoch for only the not-yet-played part; ordinary cork/resume does not.
    pub fn poll_with_outgoing_pcm_tail(
        &mut self,
        allow: impl FnMut(u64, OutgoingPcmTail) -> bool,
    ) -> Result<PlaybackPosition, PlaybackError> {
        self.poll_with_pcm_boundaries(allow, |_| true)
    }

    fn retry_same_output(&mut self) -> Result<PlaybackPosition, PlaybackError> {
        let Some(mut retry) = self.replug.take() else {
            return Ok(self.current);
        };
        let now = Instant::now();
        if now >= retry.deadline {
            return Err(retry.original.into());
        }
        if now < retry.next_try {
            self.replug = Some(retry);
            return Ok(self.current);
        }
        if let Some(control) = &self.output_recovery {
            control.set_exact_pcm(true);
        }
        let result = self.output.open(self.options.device.as_deref(), retry.wire);
        if let Some(control) = &self.output_recovery {
            control.set_exact_pcm(self.effects.bit_perfect);
        }
        match result {
            Ok(()) => {
                self.gain = 0.0;
                self.seek_inner_reconfigure(retry.cursor, None, None, None, Some(retry.wire))?;
            }
            Err(OutputError::Busy(_) | OutputError::Unavailable(_)) => {
                retry.next_try = Instant::now() + Duration::from_millis(250);
                self.replug = Some(retry);
            }
            Err(error) => return Err(error.into()),
        }
        Ok(self.current)
    }

    pub fn poll_with_pcm_boundaries(
        &mut self,
        mut allow_tail: impl FnMut(u64, OutgoingPcmTail) -> bool,
        mut allow_pcm: impl FnMut(PcmBoundaryKind) -> bool,
    ) -> Result<PlaybackPosition, PlaybackError> {
        let epoch = self.current.epoch;
        let retrying = self.replug.is_some();
        let mut result = if retrying {
            self.retry_same_output()
        } else {
            self.poll_inner(&mut |tail| allow_tail(epoch, tail), &mut allow_pcm)
        };
        if result.is_err()
            && self.can_rebuild_ordinary_pcm()
            && self.paused_at.is_none()
            && self
                .output_recovery
                .as_ref()
                .is_some_and(crate::OutputRecoveryControl::accept_backend_retry)
        {
            let absolute = self.current.absolute_frames;
            self.gain = 0.0;
            result = self.seek_inner(absolute, None, None).map(|()| self.current);
        } else if !retrying
            && self.output_recovery.is_some()
            && self.can_rebuild_ordinary_pcm()
            && self.current.status == PlaybackStatus::Playing
            && matches!(
                &result,
                Err(PlaybackError::Output(OutputError::Unavailable(_)))
            )
        {
            // No alternate was admitted. Keep the exact selected route and
            // audible cursor while giving a briefly disconnected DAC time
            // to reappear. Raw/exact paths are never redirected.
            if let (Some(wire), Err(PlaybackError::Output(fault))) =
                (self.negotiated_format(), &result)
            {
                let original = fault.clone();
                if self.output.stop().is_ok() {
                    let now = Instant::now();
                    self.replug = Some(Replug {
                        cursor: self.current.absolute_frames,
                        wire,
                        deadline: now + Duration::from_secs(4),
                        next_try: now + Duration::from_millis(250),
                        original,
                    });
                    self.current.status = PlaybackStatus::Buffering;
                    result = Ok(self.current);
                }
            }
        } else if result.is_ok() && !retrying {
            result = self.service_alsa_resampling().map(|()| self.current);
        }
        if result.is_err() {
            let diagnostics = self.output.diagnostics();
            let _ = self.stop();
            self.last_output_failure = diagnostics;
        }
        result
    }

    fn poll_inner(
        &mut self,
        allow_tail: &mut impl FnMut(OutgoingPcmTail) -> bool,
        allow_pcm: &mut impl FnMut(PcmBoundaryKind) -> bool,
    ) -> Result<PlaybackPosition, PlaybackError> {
        if let Some(error) = self.output.poll_error() {
            return Err(error.into());
        }
        let Some(session) = &mut self.session else {
            return Ok(self.current);
        };
        if let Some(at) = self.paused_at {
            if !self.released && at.elapsed() >= self.options.pause_release {
                self.output.stop()?;
                self.released = true;
            }
            return Ok(self.current);
        }
        session.push(
            &mut self.gain,
            self.requested_gain,
            &self.effects,
            allow_tail,
            allow_pcm,
        )?;
        if session.render.is_some()
            && (session.finalized
                || session.producer.written_frames() >= session.buffering_frames as u64)
        {
            if let Some(source) = session.render.take() {
                self.output.start(Box::new(source))?;
                self.last_started_wire = Some(session.wire);
            }
            self.current.status = PlaybackStatus::Playing;
        }
        let (stats, heard) = session.producer.position(self.output.delay_frames())?;
        session.note_submitted_frames(stats.media_frames);
        if stats.complete {
            // A device may continue to report its fixed graph latency after
            // the source stops submitting frames. Its drain acknowledgment,
            // not a guessed zero delay, confirms the final tail has played.
            self.output.drain()?;
        }
        let absolute = if stats.complete {
            session.next
        } else {
            session.source_position(heard).0
        };
        let repeat = session
            .repeat_pcm
            .as_ref()
            .and_then(|pcm| pcm.audible(heard));
        let repeat_crossed = repeat.is_some_and(|(_, wraps)| wraps > session.repeat_wrap_count);
        if let Some((_, wraps)) = repeat {
            session.repeat_wrap_count = session.repeat_wrap_count.max(wraps);
        }
        if let Some(exit) = session
            .repeat_pcm
            .as_ref()
            .and_then(|pcm| pcm.exit)
            .filter(|exit| heard >= *exit)
        {
            if let Some(pcm) = session.repeat_pcm.take() {
                session.baseline = pcm.end;
                session.pcm_media_base = exit;
            }
        }
        let previous = session
            .crossfade_clock
            .as_ref()
            .filter(|clock| heard < clock.at && !stats.complete);
        if session.crossfade_clock.is_some() && previous.is_none() {
            session.crossfade_started = Some(session.segments[0].0);
            self.audible_crossfade = session.crossfade_started;
        }
        let &(entry, range) = &if let Some(clock) = previous {
            (clock.previous_entry, clock.previous_range)
        } else {
            *session
                .segments
                .iter()
                .rev()
                .find(|(_, range)| range.start <= absolute)
                .ok_or_else(|| invalid("invalid playback coordinate"))?
        };
        let absolute = range.end.map_or(absolute, |end| absolute.min(end));
        let absolute = if self.current.entry == Some(entry) && !repeat_crossed {
            absolute.max(self.current.absolute_frames)
        } else {
            absolute
        };
        self.current.entry = Some(entry);
        self.current.absolute_frames = absolute;
        self.current.position_frames = absolute.saturating_sub(range.start);
        self.current.length_frames = range.len();
        self.current.underrun_frames = stats.underrun_frames;
        if stats.complete {
            self.output.stop()?;
            if session
                .outgoing_tail
                .is_some_and(|tail| tail.committed && tail.plan.range.end == Some(session.next))
            {
                self.drained_outgoing_tail_epoch = Some(self.current.epoch);
            }
            self.drained_crossfade = session
                .overlap
                .as_ref()
                .filter(|overlap| overlap.mixed == overlap.frames)
                .map(|overlap| (self.current.epoch, overlap.next, overlap.frames as u64));
            self.session = None;
            self.current.status = PlaybackStatus::Stopped;
            self.current.ended = true;
        }
        Ok(self.current)
    }

    pub fn pause(&mut self) -> Result<(), PlaybackError> {
        self.replug = None;
        let Some(session) = &mut self.session else {
            return Ok(());
        };
        if self.paused_at.is_some() {
            return Ok(());
        }
        let release = self.current.status != PlaybackStatus::Playing
            || self.output.set_active(false).is_err();
        // Take the checkpoint while corking, before a later release discards
        // the backend's delay. An unreleased resume keeps the same queue.
        if session.outgoing_tail.is_some() {
            if let Err(error) = session.remember_paused_tail(self.output.delay_frames()) {
                self.stop()?;
                return Err(error);
            }
        } else if session.can_checkpoint_pregap() {
            session.remember_paused_pregap(self.output.delay_frames());
        }
        if release {
            self.output.stop()?;
            self.released = true;
        }
        self.current.status = PlaybackStatus::Paused;
        self.paused_at = Some(Instant::now());
        Ok(())
    }

    pub fn resume(&mut self) -> Result<(), PlaybackError> {
        if self.paused_at.take().is_none() {
            return Ok(());
        }
        if self.released {
            self.released = false;
            let tail = self.session.as_ref().and_then(|s| s.paused_tail);
            let pregap = self.session.as_ref().and_then(|s| s.paused_pregap);
            let absolute = tail.map_or_else(
                || pregap.map_or(self.current.absolute_frames, |gap| gap.start),
                |tail| tail.position,
            );
            self.seek_inner(absolute, pregap, tail)?;
        } else {
            self.output.set_active(true)?;
            self.current.status = PlaybackStatus::Playing;
        }
        Ok(())
    }

    pub fn seek(&mut self, absolute: u64) -> Result<(), PlaybackError> {
        self.replug = None;
        self.seek_inner(absolute, None, None)
    }

    fn seek_inner(
        &mut self,
        absolute: u64,
        resume_pregap: Option<AuthoredPregap>,
        resume_tail: Option<TailCheckpoint>,
    ) -> Result<(), PlaybackError> {
        self.seek_inner_reconfigure(absolute, resume_pregap, resume_tail, None, None)
    }

    fn seek_inner_reconfigure(
        &mut self,
        absolute: u64,
        resume_pregap: Option<AuthoredPregap>,
        resume_tail: Option<TailCheckpoint>,
        rollback: Option<(crate::OutputRecoveryControl, bool)>,
        preopened: Option<WireFormat>,
    ) -> Result<(), PlaybackError> {
        let Some(old) = self.session.take() else {
            return Err(invalid("no track loaded"));
        };
        let at = if resume_tail.is_some() {
            Some(0)
        } else if let Some(gap) = resume_pregap {
            Some(gap.segment)
        } else {
            old.segments
                .iter()
                .rposition(|(_, r)| r.start <= absolute && r.end.is_none_or(|end| absolute <= end))
        };
        let Some(at) = at else {
            self.session = Some(old);
            return Err(invalid("seek outside playback plan"));
        };
        if preopened.is_none() {
            if let Err(error) = self.output.stop() {
                self.session = Some(old);
                return Err(error.into());
            }
        }
        let mut decoder = old.decoder;
        let was_paused = self.paused_at.take();
        self.current.epoch = self.current.epoch.wrapping_add(1);
        self.current.status = PlaybackStatus::Stopped;
        self.drained_outgoing_tail_epoch = None;
        self.drained_crossfade = None;
        self.audible_crossfade = None;
        if resume_tail.is_none() || decoder.position() != absolute {
            decoder.seek(absolute)?;
        }
        let reopened = if let Some(wire) = preopened {
            Ok(wire)
        } else if old.pin_pcm_wire || rollback.is_some() {
            if decoder.format() != old.source {
                return Err(invalid("the PCM decoder format changed during seek"));
            }
            self.output
                .open(self.options.device.as_deref(), old.wire)
                .map(|()| old.wire)
        } else {
            self.negotiate(decoder.format(), None)
        };
        let mut refused = None;
        let wire = match (reopened, rollback) {
            (Ok(wire), _) => wire,
            (Err(fault), Some((control, prior))) => {
                // The rejected hw_params left no ALSA stream. Restore the
                // exact previous format/policy without retrying that setting
                // on every poll. Do not overwrite the saved desired setting.
                let requested = control.policy().alsa_resampling;
                control.override_resampling(Some(prior));
                let restored = self.output.open(self.options.device.as_deref(), old.wire);
                control.override_resampling(None);
                if let Err(restoration) = restored {
                    return Err(OutputError::Unavailable(format!("ALSA setting rejected: {fault}; previous stream could not reopen: {restoration}")).into());
                }
                refused = Some((requested, prior));
                old.wire
            }
            (Err(fault), None) => return Err(fault.into()),
        };
        if resume_tail.is_some() && wire != old.wire {
            self.stop()?;
            return Err(invalid(
                "outgoing PCM tail cannot resume on a different wire format",
            ));
        }
        let mut next = match Session::start(
            decoder,
            old.segments,
            old.pregaps,
            wire,
            self.current.epoch,
            self.effects
                .buffering
                .buffer_ms
                .unwrap_or(self.options.buffer_ms),
            &self.effects,
        ) {
            Ok(session) => session,
            Err(error) => {
                let _ = self.stop();
                return Err(error);
            }
        };
        next.pin_pcm_wire = old.pin_pcm_wire;
        next.set_explicit_cursor(at, absolute);
        if let Some(gap) = resume_pregap {
            next.stage_pregap(gap.frames);
        }
        if let Some(tail) = resume_tail {
            if !next.can_hold_outgoing_tail() {
                self.stop()?;
                return Err(invalid("outgoing PCM tail can no longer resume exactly"));
            }
            next.outgoing_tail = Some(tail.remaining);
        }
        let range = next.range();
        let visible = range.end.map_or(absolute, |end| absolute.min(end));
        self.current.entry = Some(next.segments[at].0);
        self.current.absolute_frames = visible;
        self.current.position_frames = visible - range.start;
        self.current.length_frames = range.len();
        self.current.status = PlaybackStatus::Buffering;
        self.current.underrun_frames = 0;
        self.current.volume_writable = !wire.is_passthrough() && !self.effects.bit_perfect;
        next.producer
            .set_visualization_enabled(self.visualization_enabled);
        self.arm_format_preroll(&mut next);
        self.session = Some(next);
        self.note_output_policy();
        if let Some((requested, prior)) = refused {
            self.alsa_resampling_refused = Some(requested);
            self.alsa_resampling_applied = Some(prior);
        }
        self.released = false;
        if was_paused.is_some() {
            self.pause()?;
        }
        Ok(())
    }

    pub fn stop(&mut self) -> Result<(), PlaybackError> {
        self.replug = None;
        let epoch = self.current.epoch.wrapping_add(1);
        self.session = None;
        self.drained_outgoing_tail_epoch = None;
        self.drained_crossfade = None;
        self.audible_crossfade = None;
        self.last_output_failure = OutputDiagnostics::default();
        if let Some(control) = &self.output_recovery {
            control.clear_retry();
        }
        self.alsa_resampling_applied = None;
        self.alsa_resampling_refused = None;
        self.paused_at = None;
        self.released = false;
        self.current = PlaybackPosition {
            epoch,
            ..PlaybackPosition::default()
        };
        self.output.stop()?;
        Ok(())
    }

    pub fn set_gain(&mut self, linear: f64) -> Result<(), PlaybackError> {
        if self.session.is_some() && !self.current.volume_writable {
            return Err(invalid("volume is disabled for DSD passthrough"));
        }
        if !linear.is_finite() || !(0.0..=4.0).contains(&linear) {
            return Err(invalid("invalid volume"));
        }
        self.requested_gain = linear;
        if self.session.is_none() {
            self.gain = linear;
        }
        Ok(())
    }

    /// Configure the next playback plan while stopped. This only changes
    /// application settings: no device is probed or opened and no transport
    /// epoch advances. Playing, paused, and preparing plans are unaffected.
    pub fn configure_pcm_rate_policy(
        &mut self,
        policy: PcmRatePolicy,
    ) -> Result<(), PlaybackError> {
        if self.session.is_some() || self.current.status != PlaybackStatus::Stopped {
            return Err(invalid(
                "stop playback before configuring the next PCM clock policy",
            ));
        }
        policy.validate()?;
        self.pcm_rate_policy = policy;
        Ok(())
    }

    /// Configure the next ordinary PCM plan while stopped. This does not
    /// open/probe the device or change the transport epoch. An explicit
    /// precision can try another container of the same depth on Unsupported,
    /// but does not fall back to a different depth, float, or another rate.
    pub fn configure_pcm_precision_policy(
        &mut self,
        policy: PcmPrecisionPolicy,
    ) -> Result<(), PlaybackError> {
        if self.session.is_some() || self.current.status != PlaybackStatus::Stopped {
            return Err(invalid(
                "stop playback before configuring the next PCM precision policy",
            ));
        }
        self.pcm_precision_policy = policy;
        Ok(())
    }

    /// Legacy immediate fixed-rate control. A change to eligible active PCM
    /// reopens the output from the same source position unless the current
    /// plan pins its own accepted format. Prefer
    /// `configure_pcm_rate_policy` for saved settings that must not reopen it.
    pub fn set_rate_override(&mut self, rate: Option<u32>) -> Result<(), PlaybackError> {
        let policy = rate.map_or(PcmRatePolicy::Original, PcmRatePolicy::Fixed);
        policy.validate()?;
        if self.pcm_rate_policy == policy {
            return Ok(());
        }
        self.pcm_rate_policy = policy;
        if !self.effects.bit_perfect
            && self.session.as_ref().is_some_and(|s| {
                !s.pin_pcm_wire
                    && !s.wire.is_passthrough()
                    && s.wire.rate != policy.target_hz(s.source.rate)
            })
        {
            self.seek(self.current.absolute_frames)?;
        }
        Ok(())
    }

    /// Disable all PCM modifications, leaving device-side transparency to
    /// the selected backend (direct ALSA hw device or an exclusive graph).
    /// A PCM plan that pins an accepted wire must stop before changing mode.
    pub fn set_bit_perfect(&mut self, exact: bool) -> Result<(), PlaybackError> {
        if self.effects.bit_perfect != exact {
            if self.session.as_ref().is_some_and(|s| s.pin_pcm_wire) {
                return Err(OutputError::Busy(
                    "stop playback before changing bit-perfect for a pinned PCM plan".into(),
                )
                .into());
            }
            self.effects.bit_perfect = exact;
            if let Some(control) = &self.output_recovery {
                control.set_exact_pcm(exact);
            }
            if self.session.is_some() {
                self.seek(self.current.absolute_frames)?;
            }
        }
        Ok(())
    }

    pub fn set_pitch_tempo(&mut self, tempo: f64, semitones: f64) -> Result<(), PlaybackError> {
        if !(0.5..=2.0).contains(&tempo) || !(-12.0..=12.0).contains(&semitones) {
            return Err(invalid("invalid pitch or tempo"));
        }
        if self
            .session
            .as_ref()
            .is_some_and(|s| s.wire.is_passthrough())
        {
            return Err(invalid("pitch and tempo are disabled for DSD passthrough"));
        }
        let setting = ((tempo, semitones) != (1.0, 0.0)).then_some((tempo, semitones));
        if self.effects.tempo != setting {
            self.effects.tempo = setting;
            if self.session.is_some() {
                self.seek(self.current.absolute_frames)?;
            }
        }
        Ok(())
    }

    /// Read the transport epoch without pumping the playback controller.
    pub fn transport_epoch(&self) -> u64 {
        self.current.epoch
    }

    /// Configure the global graphic EQ before opening the next plan.
    /// `Some(flat)` still reserves the ordinary PCM stage and its fixed
    /// latency. `None` leaves it off unless a per-entry override needs it.
    pub fn configure_global_equalizer(
        &mut self,
        preset: Option<EqPreset>,
    ) -> Result<(), PlaybackError> {
        if self.session.is_some() || self.current.status != PlaybackStatus::Stopped {
            return Err(invalid(
                "stop playback before configuring the next global equalizer plan",
            ));
        }
        self.store_global_equalizer(preset)
    }

    /// Stage a global preset, or flat to disable it, only in the exact
    /// transport whose PCM chain already has the graphic EQ prepared.
    /// Does not seek, flush queued PCM, reopen the output, or change per-entry
    /// overrides. A flat update keeps the existing delay and overlap; it is
    /// not an assertion of source-bit preservation or an instant switch.
    pub fn update_global_equalizer(
        &mut self,
        expected_epoch: u64,
        preset: Option<EqPreset>,
    ) -> Result<GlobalEqualizerUpdate, PlaybackError> {
        if self.current.epoch != expected_epoch {
            return Ok(GlobalEqualizerUpdate::StaleEpoch);
        }
        if self.effects.bit_perfect
            || self
                .session
                .as_ref()
                .is_some_and(|session| session.wire.is_passthrough())
        {
            return Ok(GlobalEqualizerUpdate::Bypassed);
        }
        if !self.session.as_ref().is_some_and(|session| {
            (session.eq.is_some()
                || session
                    .full_rack
                    .as_ref()
                    .is_some_and(PreparedPcmRack::has_graphic_eq))
                && !session.finalized
        }) {
            return Ok(GlobalEqualizerUpdate::NeedsNewPlan);
        }
        self.store_global_equalizer(preset)?;
        Ok(GlobalEqualizerUpdate::Staged)
    }

    fn store_global_equalizer(&mut self, preset: Option<EqPreset>) -> Result<(), PlaybackError> {
        let next = preset.unwrap_or_default();
        // Validate without preparing a kernel. The decode owner adapts the
        // actual, preallocated stage at a block boundary.
        let mut validation = SuperEq::new(EqPreset::default());
        validation.set_preset(next)?;
        self.effects.eq_default = next;
        self.effects.reserve_global_eq = preset.is_some();
        Ok(())
    }

    pub fn set_equalizer(
        &mut self,
        entry: Option<EntryId>,
        preset: EqPreset,
    ) -> Result<(), PlaybackError> {
        let mut verify = SuperEq::new(EqPreset::default());
        verify.set_preset(preset)?;
        if let Some(entry) = entry {
            self.effects.eq_per_track.insert(entry, preset);
        } else {
            self.effects.eq_default = preset;
        }
        if !self.effects.bit_perfect
            && self.effects.needs_eq()
            && self.session.as_ref().is_some_and(|s| {
                s.eq.is_none() && s.full_rack.is_none() && !s.wire.is_passthrough()
            })
        {
            self.seek(self.current.absolute_frames)?;
        }
        Ok(())
    }

    /// Stop overriding the global graphic EQ for this entry. An explicit
    /// flat preset is different from an inherited (absent) preset.
    ///
    /// The caller supplies the epoch from the current playback position.
    /// In the same open PCM session, subsequent decode blocks use the global
    /// preset when they encounter this entry. This neither flushes already
    /// prepared audio nor resets filter history, seeks, or reopens the sink.
    /// Exact PCM and DSD/DoP continue to bypass the EQ.
    pub fn clear_equalizer_override(
        &mut self,
        expected_epoch: u64,
        entry: EntryId,
    ) -> EqOverrideRemoval {
        if self.current.epoch != expected_epoch {
            return EqOverrideRemoval::StaleEpoch;
        }
        if self.effects.eq_per_track.remove(&entry).is_some() {
            EqOverrideRemoval::Removed
        } else {
            EqOverrideRemoval::AlreadyInherited
        }
    }

    /// Compatibility entry point for stages after the legacy fixed SuperEQ.
    /// See `configure_pcm_dsp_chain` for explicit placement or bypass.
    pub fn configure_pcm_post_eq_chain(
        &mut self,
        chain: PcmPostEqChain,
    ) -> Result<(), PlaybackError> {
        self.configure_pcm_dsp_chain(chain.into())
    }

    /// Configure the next plan's order while stopped, without opening the
    /// output or changing epoch. Custom chains without GraphicEq bypass
    /// SuperEQ; re-adding it reuses the stored global/per-entry settings.
    pub fn configure_pcm_dsp_chain(&mut self, chain: PcmDspChain) -> Result<(), PlaybackError> {
        if self.session.is_some() || self.current.status != PlaybackStatus::Stopped {
            return Err(invalid(
                "stop playback before configuring the next PCM DSP chain",
            ));
        }
        if chain.is_full() {
            PreparedPcmRack::validate(&chain)?;
            self.effects.full_chain = Some(chain);
            self.effects.peq = None;
            self.effects.convolver = None;
            self.effects.bs2b = None;
            return Ok(());
        }
        self.effects.full_chain = None;
        let order = chain.order();
        let (mut peq, mut convolver, mut bs2b) = (None, None, None);
        for stage in chain.into_stages() {
            match stage {
                PcmStageSpec::ParametricEq(preset) if !preset.is_bypass() => peq = Some(preset),
                PcmStageSpec::GraphicEq | PcmStageSpec::ParametricEq(_) => {}
                PcmStageSpec::Fir(impulse) => convolver = Some(impulse),
                PcmStageSpec::Bs2b(preset) => bs2b = Some(preset),
                _ => {}
            }
        }
        self.effects.peq = peq;
        self.effects.convolver = convolver;
        self.effects.bs2b = bs2b;
        self.effects.dsp_order = order;
        Ok(())
    }

    /// Current feedback token for a live order edit. Source is the decoder's
    /// presentation format (PCM after DSD-to-PCM), not its original container
    /// format or the observed hardware clock. This does not promise that the
    /// current plan is eligible to reorder.
    pub fn live_pcm_dsp_target(&self) -> Option<(u64, Format, WireFormat)> {
        if self.released {
            return None;
        }
        self.session
            .as_ref()
            .map(|s| (self.current.epoch, s.source, s.wire))
    }

    /// Reorder already prepared effects after the unchanged SuperEQ anchor.
    /// All stage settings, source/wire geometry, policy, other stage positions
    /// and the current epoch must stay unchanged. Existing filter histories
    /// and every previously formatted FIFO frame are retained. This is not a
    /// crossfade or a promise of an inaudible parameter change.
    ///
    /// Adds/removals, settings changes, moving SuperEQ or changing its prefix,
    /// and plans with gap/tail/clock changes are for the next stopped plan.
    /// Only one staged order change can await observed submission at a time.
    pub fn update_pcm_dsp_order(
        &mut self,
        expected_epoch: u64,
        expected_source: Format,
        expected_wire: WireFormat,
        chain: &PcmDspChain,
    ) -> LivePcmDspUpdate {
        use LivePcmDspUpdate as Update;

        if expected_epoch != self.current.epoch {
            return Update::StaleEpoch;
        }
        let Some(session) = self.session.as_mut() else {
            return Update::NeedsNewPlan;
        };
        if session.source != expected_source || session.wire != expected_wire {
            return Update::FormatMismatch;
        }
        if self.effects.bit_perfect || session.wire.is_passthrough() {
            return Update::Bypassed;
        }
        let old = session.dsp_order;
        let new = chain.order();
        if !self.effects.matches_prepared_dsp_assets(session, chain)
            || old.graphic_index != new.graphic_index
        {
            return Update::NeedsNewPlan;
        }
        let post_eq = old.graphic_index.map_or(0, |i| i + 1);
        if old.stages[..post_eq] != new.stages[..post_eq] {
            return Update::NeedsNewPlan;
        }
        let old_post = session.prepared_dsp_order::<3>(&old.stages[post_eq..]);
        let new_post = session.prepared_dsp_order::<3>(&new.stages[post_eq..]);
        if old_post == new_post {
            return Update::Unchanged;
        }
        if self.current.status != PlaybackStatus::Playing
            || self.paused_at.is_some()
            || self.released
        {
            return Update::NeedsNewPlan;
        }
        let Some(first_output_frame) = session.safe_live_order_boundary() else {
            return Update::NeedsNewPlan;
        };
        session.begin_live_dsp_change(new, first_output_frame);
        self.effects.dsp_order = new;
        Update::Staged { first_output_frame }
    }

    /// Plan a live add/remove/reorder of PEQ, FIR or BS2B after the same
    /// GraphicEq anchor and prefix. Retained stages must keep their settings.
    /// This takes a snapshot of the target; no DSP is constructed or changed.
    /// New processors start with zero history, removed processors stop at the
    /// boundary. No crossfade or guarantee of an inaudible transition.
    pub fn plan_live_pcm_dsp_change(
        &self,
        epoch: u64,
        source: Format,
        wire: WireFormat,
        chain: PcmDspChain,
    ) -> Result<LivePcmDspPreparation, LivePcmDspUpdate> {
        use LivePcmDspUpdate as Update;
        let session = self.live_membership_session(epoch, source, wire)?;
        if chain.is_full() {
            let output =
                PreparedPcmRack::geometry(&chain, source).map_err(|_| Update::NeedsNewPlan)?;
            if output.rate != wire.rate
                || output.channels != wire.channels
                || output.channel_mask != wire.channel_mask
                || session.tempo_ratio != chain.tempo_ratio()
                || session.eq.is_some()
                || session.dither.is_some()
                || chain
                    .stages()
                    .iter()
                    .any(|stage| matches!(stage, PcmStageSpec::Dither(_)))
                || session.safe_live_order_boundary().is_none()
            {
                return Err(Update::NeedsNewPlan);
            }
            return Ok(LivePcmDspPreparation {
                token: LiveDspToken {
                    transport: Arc::clone(&session.dsp_edit_transport),
                    epoch,
                    revision: session.dsp_edit_revision,
                    source,
                    wire,
                    order: session.dsp_order,
                },
                peq: LiveStageEdit::Keep,
                fir: LiveStageEdit::Keep,
                bs2b: LiveStageEdit::Keep,
                full: Some((chain, session.eq_preset)),
            });
        }
        if session.full_rack.is_some() {
            return Err(Update::NeedsNewPlan);
        }
        let order = chain.order();
        let old = session.dsp_order;
        let prefix = old.graphic_index.map_or(0, |i| i + 1);
        if old.graphic_index != order.graphic_index
            || old.stages[..prefix] != order.stages[..prefix]
        {
            return Err(Update::NeedsNewPlan);
        }

        let (mut peq, mut fir, mut bs2b) = (None, None, None);
        for spec in chain.into_stages() {
            match spec {
                PcmStageSpec::ParametricEq(preset) if !preset.is_bypass() => peq = Some(preset),
                PcmStageSpec::GraphicEq | PcmStageSpec::ParametricEq(_) => {}
                PcmStageSpec::Fir(impulse) => fir = Some(impulse),
                PcmStageSpec::Bs2b(preset) => bs2b = Some(preset),
                _ => {}
            }
        }
        let peq = LiveStageEdit::plan(&self.effects.peq, peq)?;
        let fir = LiveStageEdit::plan(&self.effects.convolver, fir)?;
        let bs2b = LiveStageEdit::plan(&self.effects.bs2b, bs2b)?;

        // Removing/enabling a prefix effect is not safe at an already
        // delayed GraphicEq even if an inactive kind kept its array slot.
        if old.stages[..prefix].iter().any(|kind| match kind {
            PcmStageKind::GraphicEq => false,
            PcmStageKind::ParametricEq => !matches!(&peq, LiveStageEdit::Keep),
            PcmStageKind::Fir => !matches!(&fir, LiveStageEdit::Keep),
            PcmStageKind::Bs2b => !matches!(&bs2b, LiveStageEdit::Keep),
            _ => false,
        }) {
            return Err(Update::NeedsNewPlan);
        }
        if matches!(&peq, LiveStageEdit::Keep)
            && matches!(&fir, LiveStageEdit::Keep)
            && matches!(&bs2b, LiveStageEdit::Keep)
            && session.prepared_dsp_order::<4>(&old.stages)
                == session.prepared_dsp_order::<4>(&order.stages)
        {
            return Err(Update::Unchanged);
        }
        session
            .safe_live_order_boundary()
            .ok_or(Update::NeedsNewPlan)?;

        Ok(LivePcmDspPreparation {
            token: LiveDspToken {
                transport: Arc::clone(&session.dsp_edit_transport),
                epoch,
                revision: session.dsp_edit_revision,
                source,
                wire,
                order,
            },
            peq,
            fir,
            bs2b,
            full: None,
        })
    }

    /// Accept a prepared change on the playback control owner (never the
    /// output callback). Recheck the transport, rack revision and FIFO at
    /// application time. No seek, open, pause or drain is performed.
    pub fn apply_live_pcm_dsp_change(
        &mut self,
        change: PreparedLivePcmDspChange,
    ) -> LivePcmDspUpdate {
        use LivePcmDspUpdate as Update;
        let token = change.token;
        let session = match self.live_membership_session(token.epoch, token.source, token.wire) {
            Ok(session) => session,
            Err(outcome) => return outcome,
        };
        if !Arc::ptr_eq(&session.dsp_edit_transport, &token.transport) {
            return Update::StaleEpoch;
        }
        if token.revision != session.dsp_edit_revision {
            return Update::NeedsNewPlan;
        }
        let Some(first_output_frame) = session.safe_live_order_boundary() else {
            return Update::NeedsNewPlan;
        };
        let Some(session) = self.session.as_mut() else {
            return Update::NeedsNewPlan;
        };
        if let Some((mut full, chain)) = change.full {
            if let Some(current) = &mut session.full_rack {
                if !full.inherit_live_prefix(current) {
                    return Update::NeedsNewPlan;
                }
            }
            session.begin_live_dsp_change(token.order, first_output_frame);
            session.full_rack = Some(full);
            session.peq = None;
            session.convolver = None;
            session.bs2b = None;
            self.effects.full_chain = Some(chain);
            self.effects.peq = None;
            self.effects.convolver = None;
            self.effects.bs2b = None;
            return Update::Staged { first_output_frame };
        }
        session.begin_live_dsp_change(token.order, first_output_frame);
        change.peq.apply(&mut self.effects.peq, &mut session.peq);
        change
            .fir
            .apply(&mut self.effects.convolver, &mut session.convolver);
        change.bs2b.apply(&mut self.effects.bs2b, &mut session.bs2b);
        self.effects.dsp_order = token.order;
        Update::Staged { first_output_frame }
    }

    fn live_membership_session(
        &self,
        epoch: u64,
        source: Format,
        wire: WireFormat,
    ) -> Result<&Session, LivePcmDspUpdate> {
        use LivePcmDspUpdate as Update;
        if epoch != self.current.epoch {
            return Err(Update::StaleEpoch);
        }
        let session = self.session.as_ref().ok_or(Update::NeedsNewPlan)?;
        if source != session.source || wire != session.wire {
            return Err(Update::FormatMismatch);
        }
        if self.effects.bit_perfect || session.wire.is_passthrough() {
            return Err(Update::Bypassed);
        }
        if self.current.status != PlaybackStatus::Playing
            || self.paused_at.is_some()
            || self.released
            // Legacy setters can change a dormant option without replacing
            // the transport, e.g. stereo BS2B on an active mono plan.
            || (session.full_rack.is_none() && (self.effects.peq.is_some() != session.peq.is_some()
            || self.effects.convolver.is_some() != session.convolver.is_some()
            || self.effects.bs2b.is_some() != session.bs2b.is_some()))
        {
            return Err(Update::NeedsNewPlan);
        }
        Ok(session)
    }

    /// Configure parametric EQ for ordinary PCM; `None` disables the stage.
    /// Applying a changed preset to an active PCM stream rebuilds its processing
    /// from the current source position. Exact PCM, DoP and native DSD ignore it.
    pub fn set_parametric_eq(&mut self, preset: Option<PeqPreset>) -> Result<(), PlaybackError> {
        if let Some(preset) = &preset {
            preset.validate()?;
        }
        let preset = preset.filter(|p| !p.is_bypass());
        if self.effects.peq == preset {
            return Ok(());
        }
        let live_pcm = self
            .session
            .as_ref()
            .filter(|session| !self.effects.bit_perfect && !session.wire.is_passthrough());
        if let (Some(session), Some(preset)) = (live_pcm, &preset) {
            ParametricEq::new(preset.clone())?.prepare(session.source)?;
        }
        let rebuild = live_pcm.is_some();
        self.effects.peq = preset;
        if rebuild {
            self.seek(self.current.absolute_frames)?;
        }
        Ok(())
    }

    /// Whether the active PCM session actually has a prepared PEQ stage.
    pub fn parametric_eq_active(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|session| session.peq.is_some())
    }

    /// Configure headphone crossfeed for eligible stereo PCM, or disable it
    /// with `None`. It is bypassed for non-stereo, exact PCM and DSD transport.
    pub fn set_bs2b(&mut self, preset: Option<Bs2bPreset>) -> Result<(), PlaybackError> {
        if self.effects.bs2b != preset {
            self.effects.bs2b = preset;
            if !self.effects.bit_perfect
                && self.session.as_ref().is_some_and(|session| {
                    !session.wire.is_passthrough() && Bs2bCrossfeed::supports(session.source)
                })
            {
                self.seek(self.current.absolute_frames)?;
            }
        }
        Ok(())
    }

    /// Whether the active session actually has crossfeed enabled.
    pub fn bs2b_active(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|session| session.bs2b.is_some())
    }

    /// Set an already parsed WAV impulse response for ordinary PCM, or disable
    /// convolution with `None`. The impulse must match the presentation rate.
    /// Native DSD, DoP and bit-perfect PCM never prepare or run this stage.
    pub fn set_convolver(&mut self, impulse: Option<FirImpulse>) -> Result<(), PlaybackError> {
        if self.effects.convolver == impulse {
            return Ok(());
        }
        let live_pcm = self
            .session
            .as_ref()
            .filter(|session| !self.effects.bit_perfect && !session.wire.is_passthrough());
        if let (Some(session), Some(impulse)) = (live_pcm, &impulse) {
            FirConvolver::validate_for_format(impulse, session.source)?;
        }
        let rebuild = live_pcm.is_some();
        self.effects.convolver = impulse;
        if rebuild {
            self.seek(self.current.absolute_frames)?;
        }
        Ok(())
    }

    /// Whether the active session actually has a prepared FIR stage.
    pub fn convolver_active(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|session| session.convolver.is_some())
    }

    /// The configured dither policy, not evidence that the current wire or
    /// any submitted samples were dithered.
    pub fn dither_mode(&self) -> DitherMode {
        self.effects.dither
    }

    /// Change the dither policy for a new stream, on the control side only.
    ///
    /// This does not seek, stop, open, probe, or allocate. A loaded, paused,
    /// corked, or preparing session returns `WouldBlock` without changing
    /// the policy, even when the requested mode equals the current one.
    /// In a stopped player, selecting the existing mode is a no-op.
    /// Session construction still bypasses dither for float, exact PCM and
    /// DSD transport, and the quantizer only runs where conversion needs it.
    pub fn configure_dither_for_next_stream(&mut self, mode: DitherMode) -> io::Result<()> {
        if self.current.status != PlaybackStatus::Stopped
            || self.session.is_some()
            || self.paused_at.is_some()
            || self.released
        {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        if self.effects.dither != mode {
            self.effects.dither = mode;
        }
        Ok(())
    }

    /// Set the mode for integer narrowing. Unmodified PCM already representable
    /// at the sink, float output, exact PCM and DSD transport ignore it.
    pub fn set_dither_mode(&mut self, mode: DitherMode) -> Result<(), PlaybackError> {
        if self.effects.dither != mode {
            self.effects.dither = mode;
            if !self.effects.bit_perfect
                && self
                    .session
                    .as_ref()
                    .is_some_and(|session| integer_wire_bits(session.wire.encoding).is_some())
            {
                self.seek(self.current.absolute_frames)?;
            }
        }
        Ok(())
    }

    /// Register settings before the first poll for every entry in a play
    /// plan. Changes do not rewrite PCM already queued to the sink.
    /// Apply a saved track/album/order policy to subsequent PCM producer
    /// blocks, never reopening or clearing buffered audio. When no limiter is
    /// actually prepared, selecting it retains peak-based clipping protection.
    pub fn set_live_replaygain(
        &mut self,
        epoch: u64,
        entry: EntryId,
        settings: Option<ReplayGain>,
        tags: &TagMap,
        protection: ReplayGainProtection,
    ) -> bool {
        let Some(session) = self.session.as_mut() else {
            return false;
        };
        if self.current.epoch != epoch
            || self.current.entry != Some(entry)
            || self.effects.bit_perfect
            || session.wire.is_passthrough()
            || session.finalized
            || session.segments[session.active_segment].0 != entry
        {
            return false;
        }
        let limiter =
            protection == ReplayGainProtection::Limiter && session.full_has(PcmStageKind::Limiter);
        let adjustment = settings
            .map(|mut settings| {
                if limiter {
                    settings.processing = match settings.processing {
                        ddb_dsp::ReplayGainProcessing::GainAndPreventClipping => {
                            ddb_dsp::ReplayGainProcessing::Gain
                        }
                        ddb_dsp::ReplayGainProcessing::PreventClipping => {
                            return ReplayGainAdjustment::default()
                        }
                        other => other,
                    };
                }
                settings.resolve(tags)
            })
            .unwrap_or_default();
        if adjustment.is_identity() {
            self.effects.replaygain.remove(&entry);
        } else {
            self.effects.replaygain.insert(entry, adjustment);
        }
        if session
            .incoming_replaygain
            .is_some_and(|(id, _)| id == entry)
        {
            session.incoming_replaygain = None;
        }
        true
    }

    pub fn set_replaygain(&mut self, entry: EntryId, settings: ReplayGain, tags: &TagMap) {
        let adjustment = settings.resolve(tags);
        if adjustment.is_identity() {
            self.effects.replaygain.remove(&entry);
        } else {
            self.effects.replaygain.insert(entry, adjustment);
        }
    }

    /// Discard per-entry settings when replacing the play plan. Do not clear
    /// at an audible boundary while the same gapless plan is still active.
    pub fn clear_replaygain(&mut self) {
        self.effects.replaygain.clear();
    }

    /// Enable the PCM-only visual tap while any visual consumer is visible.
    /// This preference persists across playback epochs. Turning it off also
    /// discards buffered visualization samples.
    pub fn set_visualization_enabled(&mut self, enabled: bool) {
        self.visualization_enabled = enabled;
        if let Some(session) = &mut self.session {
            session.producer.set_visualization_enabled(enabled);
        }
    }

    /// Nonblocking copy of interleaved PCM from the submitted wire. Only the
    /// returned whole frames are written. Call from the player service and
    /// keep FFT, metering and widget updates off the render callback.
    pub fn read_visual(&mut self, dst: &mut [f32]) -> VisualRead {
        if !self.visualization_enabled {
            return VisualRead::Disabled;
        }
        let Some(session) = self.session.as_mut().filter(|_| !self.released) else {
            return VisualRead::NoStream;
        };
        let epoch = self.current.epoch;
        let format = session.wire;
        if format.is_passthrough() {
            return VisualRead::Unsupported { epoch, format };
        }
        session
            .producer
            .read_visual(dst)
            .map_or(VisualRead::Pending { epoch, format }, VisualRead::Pcm)
    }

    /// Select the endpoint for the next play. An unchanged selection is a
    /// no-op. Changing it requires no open playback session, including when
    /// paused and the backend has temporarily released its device.
    /// This does not open or probe the selected endpoint.
    pub fn change_device(&mut self, device: Option<String>) -> Result<(), PlaybackError> {
        if device == self.options.device {
            return Ok(());
        }
        if self.session.is_some() {
            return Err(OutputError::Busy(
                "stop playback before changing the output device".into(),
            )
            .into());
        }
        self.options.device = device;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ReplayGainMode, ReplayGainProcessing};
    use ddb_plugin_api::Render;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Trace {
        opens: usize,
        stops: usize,
        requests: Vec<WireFormat>,
        devices: Vec<Option<String>>,
        seeks: Vec<u64>,
        wire: Vec<u8>,
    }

    struct Synthetic {
        pos: u64,
        trace: Arc<Mutex<Trace>>,
    }

    impl Decoder for Synthetic {
        fn format(&self) -> Format {
            Format {
                rate: 192_000,
                channels: 1,
                channel_mask: 0,
                encoding: Encoding::S32 { valid_bits: 32 },
            }
        }
        fn total_frames(&self) -> Option<u64> {
            Some(1000)
        }
        fn position(&self) -> u64 {
            self.pos
        }
        fn seek(&mut self, absolute: u64) -> io::Result<()> {
            self.trace.lock().unwrap().seeks.push(absolute);
            self.pos = absolute;
            Ok(())
        }
        fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
            let AudioMut::S32(samples) = dst else {
                return Err(io::Error::other("unexpected type"));
            };
            let mut n = 0;
            for sample in samples.iter_mut().take(17) {
                *sample = (self.pos as i32).wrapping_mul(31_744_017) | 1;
                self.pos += 1;
                n += 1;
            }
            Ok(n)
        }
    }

    struct FloatPcm {
        rate: u32,
        channels: u16,
        samples: Vec<f32>,
        at: usize,
    }

    impl Decoder for FloatPcm {
        fn format(&self) -> Format {
            Format {
                rate: self.rate,
                channels: self.channels,
                channel_mask: if self.channels == 2 { 3 } else { 0 },
                encoding: Encoding::F32,
            }
        }

        fn total_frames(&self) -> Option<u64> {
            Some(self.samples.len() as u64 / u64::from(self.channels))
        }

        fn position(&self) -> u64 {
            self.at as u64
        }

        fn seek(&mut self, absolute: u64) -> io::Result<()> {
            self.at = usize::try_from(absolute)
                .ok()
                .filter(|at| *at <= self.samples.len() / usize::from(self.channels))
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "test seek beyond EOF")
                })?;
            Ok(())
        }

        fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
            let AudioMut::F32(out) = dst else {
                return Err(io::Error::other("unexpected sample type"));
            };
            let channels = usize::from(self.channels);
            let frames = (out.len() / channels).min(self.samples.len() / channels - self.at);
            let offset = self.at * channels;
            let samples = frames * channels;
            out[..samples].copy_from_slice(&self.samples[offset..offset + samples]);
            self.at += frames;
            Ok(frames)
        }
    }

    #[derive(Default)]
    struct Harness {
        trace: Arc<Mutex<Trace>>,
        reject_rate: Option<u32>,
        reject_encoding: Option<WireEncoding>,
        reject_integer_bits: Option<u8>,
        reject_after_open: bool,
        expected_device: Option<&'static str>,
        fail_open: Option<OutputError>,
        fail_stop: Option<OutputError>,
        fail_after_start: Option<OutputError>,
        observed: OutputDiagnostics,
        observed_alsa_route: Option<AlsaRoute>,
        source: Option<Box<dyn Render>>,
        active: bool,
        quantum_frames: Option<usize>,
        buffer: Vec<u8>,
    }

    impl AudioOutput for Harness {
        fn devices(&mut self) -> Result<Vec<OutputDevice>, OutputError> {
            Ok(Vec::new())
        }
        fn open(&mut self, device: Option<&str>, requested: WireFormat) -> Result<(), OutputError> {
            assert!(matches!(
                requested.encoding,
                WireEncoding::S32Le
                    | WireEncoding::S16Le
                    | WireEncoding::S24PackedLe
                    | WireEncoding::S24Le
                    | WireEncoding::F32Le
                    | WireEncoding::DopS32Le
                    | WireEncoding::Dop24PackedLe
                    | WireEncoding::NativeDsd {
                        word: DsdWord::U32Le,
                        order: BitOrder::MsbFirst,
                    }
            ));
            if let Some(expected) = self.expected_device {
                assert_eq!(device, Some(expected));
            }
            let mut trace = self.trace.lock().unwrap();
            trace.requests.push(requested);
            trace.devices.push(device.map(str::to_owned));
            if let Some(error) = &self.fail_open {
                return Err(error.clone());
            }
            if (self.reject_after_open && trace.opens != 0)
                || self.reject_rate == Some(requested.rate)
                || self.reject_encoding == Some(requested.encoding)
                || self
                    .reject_integer_bits
                    .is_some_and(|bits| integer_wire_bits(requested.encoding) == Some(bits))
            {
                return Err(OutputError::Unsupported(requested));
            }
            trace.opens += 1;
            trace.wire.clear();
            self.buffer.resize(
                self.quantum_frames.unwrap_or(7) * requested.frame_bytes(),
                0,
            );
            Ok(())
        }
        fn start(&mut self, source: Box<dyn Render>) -> Result<(), OutputError> {
            self.source = Some(source);
            self.active = true;
            Ok(())
        }
        fn set_active(&mut self, active: bool) -> Result<(), OutputError> {
            self.active = active;
            Ok(())
        }
        fn delay_frames(&self) -> u64 {
            0
        }
        fn drain(&mut self) -> Result<(), OutputError> {
            Ok(())
        }
        fn stop(&mut self) -> Result<(), OutputError> {
            self.trace.lock().unwrap().stops += 1;
            if let Some(error) = self.fail_stop.take() {
                return Err(error);
            }
            self.source = None;
            self.active = false;
            Ok(())
        }
        fn diagnostics(&self) -> OutputDiagnostics {
            if self.active {
                self.observed
            } else {
                OutputDiagnostics::default()
            }
        }
        fn alsa_route(&self) -> Option<AlsaRoute> {
            self.observed_alsa_route
        }
        fn poll_error(&mut self) -> Option<OutputError> {
            if self.active {
                if let Some(error) = self.fail_after_start.take() {
                    return Some(error);
                }
                if let Some(source) = &mut self.source {
                    let frame_bytes = source.format().frame_bytes();
                    let report = source.render(&mut self.buffer);
                    let mut trace = self.trace.lock().unwrap();
                    trace
                        .wire
                        .extend_from_slice(&self.buffer[..report.output_frames * frame_bytes]);
                    if report.eof {
                        self.active = false;
                    }
                }
            }
            None
        }
    }

    fn trace_f32(trace: &Trace) -> Vec<f32> {
        trace
            .wire
            .chunks_exact(4)
            .map(|sample| f32::from_le_bytes([sample[0], sample[1], sample[2], sample[3]]))
            .collect()
    }

    #[test]
    fn repeat_ab_queues_exact_half_open_pcm_without_reopening() -> Result<(), PlaybackError> {
        let trace = Arc::new(Mutex::new(Trace::default()));
        let mut audio = Playback::new(
            Box::new(Harness {
                trace: trace.clone(),
                ..Harness::default()
            }),
            PlaybackOptions::default(),
        );
        let samples: Vec<f32> = (0..256).map(|n| n as f32 / 256.0).collect();
        let decoder = || FloatPcm {
            rate: 8_000,
            channels: 1,
            samples: samples.clone(),
            at: 0,
        };
        audio.play(EntryId(81), Box::new(decoder()), TrackRange::default())?;
        let before = trace.lock().unwrap().stops;
        assert!(audio.arm_pcm_repeat_ab(&mut decoder(), 3, 9)?);
        for _ in 0..12 {
            audio.poll_with_pcm_boundaries(
                |_, _| false,
                |marker| marker == PcmBoundaryKind::RepeatAb { start: 3, end: 9 },
            )?;
        }
        assert!(audio.repeat_ab_wrap_count() > 0);
        let observed = trace.lock().unwrap();
        let expected = samples[..9]
            .iter()
            .copied()
            .chain(samples[3..9].iter().copied().cycle());
        assert!(trace_f32(&observed)
            .iter()
            .copied()
            .zip(expected)
            .all(|(got, want)| got == want));
        assert!(observed.wire.len() >= 48);
        assert_eq!((observed.opens, observed.stops), (1, before));
        Ok(())
    }

    #[test]
    fn compatible_crossfade_retags_with_same_open_sink() -> Result<(), PlaybackError> {
        let trace = Arc::new(Mutex::new(Trace::default()));
        let mut audio = Playback::new(
            Box::new(Harness {
                trace: trace.clone(),
                ..Harness::default()
            }),
            PlaybackOptions::default(),
        );
        audio.configure_pcm_dsp_chain(PcmDspChain::new_full(vec![PcmStageSpec::Crossfade {
            duration_ms: 10,
            curve: CrossfadeCurve::Linear,
        }])?)?;
        let decoder = |value| FloatPcm {
            rate: 8_000,
            channels: 1,
            samples: vec![value; 640],
            at: 0,
        };
        audio.play(EntryId(82), Box::new(decoder(0.25)), TrackRange::default())?;
        let before = trace.lock().unwrap().stops;
        assert!(audio.arm_pcm_crossfade_continuation(
            EntryId(83),
            Box::new(decoder(-0.25)),
            TrackRange::default(),
            ReplayGainAdjustment::default()
        )?);
        for _ in 0..110 {
            audio.poll_with_pcm_boundaries(
                |_, _| false,
                |marker| marker == PcmBoundaryKind::Crossfade { next: EntryId(83) },
            )?;
            if audio.pcm_crossfade_started() == Some(EntryId(83)) {
                break;
            }
        }
        assert_eq!(audio.pcm_crossfade_started(), Some(EntryId(83)));
        let observed = trace.lock().unwrap();
        assert_eq!((observed.opens, observed.stops), (1, before));
        let samples = trace_f32(&observed);
        assert_eq!(samples[560], 0.25);
        assert_eq!(samples[639], -0.25);
        assert!(samples[600].abs() < 0.01);
        Ok(())
    }

    fn wait_eof(playback: &mut Playback) -> Vec<EntryId> {
        let mut seen = Vec::new();
        for _ in 0..200 {
            let position = playback.poll().unwrap();
            if let Some(entry) = position.entry {
                if seen.last() != Some(&entry) {
                    seen.push(entry);
                }
            }
            if position.ended {
                assert_eq!(position.underrun_frames, 0);
                return seen;
            }
        }
        panic!("test playhead did not reach eof");
    }

    fn expected(start: i32, end: i32) -> Vec<u8> {
        (start..end)
            .flat_map(|i| (i.wrapping_mul(31_744_017) | 1).to_le_bytes())
            .collect()
    }

    #[test]
    fn explicit_plan_start_opens_once_and_plays_from_the_full_range() {
        let first = EntryId(40);
        let next = EntryId(41);
        let plan = [
            PlaybackSegment {
                entry: first,
                range: TrackRange::new(10, Some(100)).unwrap(),
                pregap_frames: 5,
            },
            PlaybackSegment {
                entry: next,
                range: TrackRange::new(100, Some(150)).unwrap(),
                pregap_frames: 7,
            },
        ];
        for start in [None, Some(10), Some(61)] {
            let sink = Harness::default();
            let trace = sink.trace.clone();
            let mut playback = Playback::new(Box::new(sink), PlaybackOptions::default());
            let decoder = || {
                Box::new(Synthetic {
                    pos: 0,
                    trace: trace.clone(),
                })
            };
            if let Some(start) = start {
                playback
                    .play_segments_from(decoder(), &plan, start)
                    .unwrap();
            } else {
                playback.play_segments(decoder(), &plan).unwrap();
            }
            let absolute = start.unwrap_or(10);
            let position = playback.poll().unwrap();
            assert_eq!(position.entry, Some(first));
            assert_eq!(position.absolute_frames, absolute);
            assert_eq!(position.position_frames, absolute - 10);
            assert_eq!(position.length_frames, Some(90));
            assert_eq!(wait_eof(&mut playback), [first, next]);
            let mut bytes = vec![0; if start.is_none() { 5 * 4 } else { 0 }];
            bytes.extend(expected(absolute as i32, 100));
            bytes.extend([0; 7 * 4]);
            bytes.extend(expected(100, 150));
            let trace = trace.lock().unwrap();
            assert_eq!(trace.opens, 1);
            assert_eq!(trace.seeks, [absolute]);
            assert_eq!(trace.wire, bytes);
        }
    }

    #[test]
    fn explicit_plan_start_validates_before_output_and_allows_seek_back() {
        let sink = Harness::default();
        let trace = sink.trace.clone();
        let mut playback = Playback::new(Box::new(sink), PlaybackOptions::default());
        let decoder = || {
            Box::new(Synthetic {
                pos: 0,
                trace: trace.clone(),
            })
        };
        let plan = [PlaybackSegment {
            entry: EntryId(40),
            range: TrackRange::new(10, Some(100)).unwrap(),
            pregap_frames: 5,
        }];
        playback.play_segments_from(decoder(), &plan, 61).unwrap();
        let epoch = playback.poll().unwrap().epoch;
        for target in [9, 101] {
            assert!(playback
                .play_segments_from(decoder(), &plan, target)
                .is_err());
        }
        {
            let trace = trace.lock().unwrap();
            assert_eq!(trace.opens, 1);
            assert_eq!(trace.seeks, [61]);
        }
        assert_eq!(playback.poll().unwrap().epoch, epoch);
        playback.seek(17).unwrap();
        let position = playback.poll().unwrap();
        assert_eq!(position.absolute_frames, 17);
        assert_eq!(position.position_frames, 7);
        assert_eq!(position.length_frames, Some(90));
        assert_eq!(wait_eof(&mut playback), [EntryId(40)]);
        let trace = trace.lock().unwrap();
        assert_eq!(trace.opens, 2);
        assert_eq!(trace.seeks, [61, 17]);
        assert_eq!(trace.wire, expected(17, 100));
    }

    #[test]
    fn dsd_packing_preserves_odd_source_octets_through_middle_of_word() {
        let wire = WireFormat {
            rate: 176_400,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::Dop24PackedLe,
        };
        let mut packing = DsdPacking::new(2);
        let mut bytes = Vec::new();
        packing.push(wire, &[0x12, 0x34], 8, &mut bytes);
        assert!(bytes.is_empty());
        packing.push(wire, &[0x56, 0x78, 0x90, 0xab], 16, &mut bytes);
        assert_eq!(&bytes, &[0x56, 0x12, 0, 0x78, 0x34, 0]);
        packing.finish(wire, &mut bytes);
        assert_eq!(&bytes[6..], &[0x69, 0x90, 0, 0x69, 0xab, 0]);
        let (mut producer, mut render) = timeline(wire, 2, 1).unwrap();
        assert_eq!(producer.write(&bytes), 2);
        producer.finish();
        let mut rendered = [0; 12];
        assert_eq!(render.render(&mut rendered).output_frames, 2);
        assert_eq!(
            rendered,
            [0x56, 0x12, 0x05, 0x78, 0x34, 0x05, 0x69, 0x90, 0xfa, 0x69, 0xab, 0xfa]
        );
    }

    #[test]
    fn native_words_preserve_channel_and_bit_order() {
        let format = WireFormat {
            rate: 88_200,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::NativeDsd {
                word: DsdWord::U32Le,
                order: BitOrder::LsbFirst,
            },
        };
        let mut bytes = Vec::new();
        DsdPacking::new(2).push(
            format,
            &[0x80, 0x40, 0xa0, 0x30, 0x28, 0x02, 0x20, 0x04],
            32,
            &mut bytes,
        );
        assert_eq!(&bytes, &[0x04, 0x14, 0x05, 0x01, 0x20, 0x40, 0x0c, 0x02]);
    }

    struct IntegerPcm {
        valid_bits: u8,
        samples: Vec<i32>,
        at: usize,
    }

    impl Decoder for IntegerPcm {
        fn format(&self) -> Format {
            Format {
                rate: 48_000,
                channels: 1,
                channel_mask: 0,
                encoding: Encoding::S32 {
                    valid_bits: self.valid_bits,
                },
            }
        }

        fn total_frames(&self) -> Option<u64> {
            Some(self.samples.len() as u64)
        }

        fn position(&self) -> u64 {
            self.at as u64
        }

        fn seek(&mut self, absolute: u64) -> io::Result<()> {
            self.at = usize::try_from(absolute)
                .ok()
                .filter(|&frame| frame <= self.samples.len())
                .ok_or_else(|| io::Error::other("test seek outside source"))?;
            Ok(())
        }

        fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
            let AudioMut::S32(dst) = dst else {
                return Err(io::Error::other("test sample type"));
            };
            let count = dst.len().min(self.samples.len() - self.at);
            dst[..count].copy_from_slice(&self.samples[self.at..self.at + count]);
            self.at += count;
            Ok(count)
        }
    }

    fn whole_pcm_for_plan() -> Box<dyn Decoder> {
        Box::new(IntegerPcm {
            valid_bits: 16,
            samples: vec![0x1234_0000; 500],
            at: 0,
        })
    }

    fn single_whole(entry: u64) -> [PlaybackSegment; 1] {
        [PlaybackSegment {
            entry: EntryId(entry),
            range: TrackRange::default(),
            pregap_frames: 0,
        }]
    }

    fn explicit_plan_playback(output: Harness) -> Playback {
        Playback::new(
            Box::new(output),
            PlaybackOptions {
                device: Some("fixture".into()),
                ..PlaybackOptions::default()
            },
        )
    }

    #[test]
    fn next_pcm_format_pair_applies_once_and_retains_exact_wire_on_seek_and_resume() {
        let output = Harness {
            expected_device: Some("fixture"),
            ..Harness::default()
        };
        let trace = output.trace.clone();
        let mut playback = explicit_plan_playback(output);
        playback
            .configure_pcm_precision_policy(PcmPrecisionPolicy {
                widen_16_to_24: true,
                ..Default::default()
            })
            .unwrap();
        let pair =
            PcmPlanFormat::new(PcmRatePolicy::Fixed(96_000), Some(PcmPrecision::S32)).unwrap();
        let original = whole_pcm_for_plan().format();
        playback
            .play_segments_with_pcm_format(whole_pcm_for_plan(), &single_whole(1), original, pair)
            .unwrap();
        let accepted = playback.negotiated_format().unwrap();
        assert_eq!(
            (accepted.rate, accepted.encoding),
            (96_000, WireEncoding::S32Le)
        );
        assert_eq!(playback.current.rate_hz, 48_000);

        {
            let initial = trace.lock().unwrap();
            assert_eq!(initial.requests.as_slice(), &[accepted]);
        }
        let initial = playback.current;
        let stopped = trace.lock().unwrap().stops;
        assert!(matches!(
            playback.play_segments_with_pcm_format(
                whole_pcm_for_plan(),
                &single_whole(2),
                original,
                PcmPlanFormat::default(),
            ),
            Err(PlaybackStartError::Other(PlaybackError::Output(
                OutputError::Busy(_)
            )))
        ));
        assert!(matches!(
            playback.set_bit_perfect(true),
            Err(PlaybackError::Output(OutputError::Busy(_)))
        ));
        assert!(matches!(
            playback.change_device(Some("other".into())),
            Err(PlaybackError::Output(OutputError::Busy(_)))
        ));
        // The legacy setter can update its baseline, not the already
        // accepted plan, and must not cause a surprise seek/open.
        playback.set_rate_override(Some(44_100)).unwrap();
        assert_eq!(playback.current, initial);
        {
            let still_active = trace.lock().unwrap();
            assert_eq!(still_active.stops, stopped);
            assert_eq!(still_active.requests.as_slice(), &[accepted]);
        }

        playback.seek(77).unwrap();
        assert_eq!(playback.current.position_frames, 77);
        assert_eq!(playback.negotiated_format(), Some(accepted));
        playback.pause().unwrap(); // Buffering pause releases this handle.
        assert_eq!(playback.negotiated_format(), None);
        playback.resume().unwrap();
        assert_eq!(playback.current.position_frames, 77);
        assert_eq!(playback.negotiated_format(), Some(accepted));
        {
            let actual = trace.lock().unwrap();
            assert_eq!(actual.requests.as_slice(), &[accepted; 3]);
            assert!(actual
                .devices
                .iter()
                .all(|device| device.as_deref() == Some("fixture")));
        }

        playback.stop().unwrap();
        playback
            .play_segments(whole_pcm_for_plan(), &single_whole(3))
            .unwrap();
        let baseline = playback.negotiated_format().unwrap();
        assert_eq!(
            (baseline.rate, baseline.encoding),
            (44_100, WireEncoding::S24PackedLe)
        );
    }

    #[test]
    fn next_pcm_format_never_renegotiates_the_accepted_24_bit_container_on_reopen() {
        let output = Harness {
            reject_encoding: Some(WireEncoding::S24PackedLe),
            reject_after_open: true,
            expected_device: Some("fixture"),
            ..Harness::default()
        };
        let trace = output.trace.clone();
        let mut playback = explicit_plan_playback(output);
        let pair =
            PcmPlanFormat::new(PcmRatePolicy::Fixed(96_000), Some(PcmPrecision::S24)).unwrap();
        let original = whole_pcm_for_plan().format();
        playback
            .play_segments_with_pcm_format(whole_pcm_for_plan(), &single_whole(1), original, pair)
            .unwrap();
        let accepted = playback.negotiated_format().unwrap();
        assert_eq!(
            (accepted.rate, accepted.encoding),
            (96_000, WireEncoding::S24Le)
        );
        assert_eq!(
            trace.lock().unwrap().requests.as_slice(),
            &[
                WireFormat {
                    encoding: WireEncoding::S24PackedLe,
                    ..accepted
                },
                accepted
            ]
        );

        let result = playback.seek(77);
        assert!(matches!(
            result,
            Err(PlaybackError::Output(OutputError::Unsupported(wire))) if wire == accepted
        ));
        let actual = trace.lock().unwrap();
        assert_eq!(actual.opens, 1);
        assert_eq!(actual.requests.len(), 3);
        assert_eq!(actual.requests[2], accepted);
        assert!(actual
            .devices
            .iter()
            .all(|device| device.as_deref() == Some("fixture")));
    }

    #[test]
    fn next_pcm_format_release_failure_and_unsupport_are_distinct() {
        let pair =
            PcmPlanFormat::new(PcmRatePolicy::Fixed(96_000), Some(PcmPrecision::S24)).unwrap();
        let original = whole_pcm_for_plan().format();
        let output = Harness {
            fail_stop: Some(OutputError::Busy("old output still held".into())),
            reject_integer_bits: Some(24),
            expected_device: Some("fixture"),
            ..Harness::default()
        };
        let trace = output.trace.clone();
        let mut playback = explicit_plan_playback(output);

        assert!(matches!(
            playback.play_segments_with_pcm_format(
                whole_pcm_for_plan(),
                &single_whole(1),
                original,
                pair,
            ),
            Err(PlaybackStartError::Other(PlaybackError::Output(
                OutputError::Busy(_)
            )))
        ));
        assert!(trace.lock().unwrap().requests.is_empty());
        assert!(matches!(
            playback.play_segments_with_pcm_format(
                whole_pcm_for_plan(), &single_whole(1), original, pair,
            ),
            Err(PlaybackStartError::OutputNegotiation(OutputError::Unsupported(wire)))
                if wire.rate == 96_000 && wire.encoding == WireEncoding::S24Le
        ));
        let actual = trace.lock().unwrap();
        assert_eq!(actual.opens, 0);
        assert_eq!(actual.requests.len(), 2);
        assert!(actual.requests.iter().all(|request| {
            request.rate == 96_000 && integer_wire_bits(request.encoding) == Some(24)
        }));
        assert!(actual
            .devices
            .iter()
            .all(|device| device.as_deref() == Some("fixture")));
    }

    #[test]
    fn next_pcm_format_refuses_unpinned_non_pcm_segmented_and_strict_plans() {
        let pair = PcmPlanFormat::default();
        let original = whole_pcm_for_plan().format();
        let raw = Dsd64 { octet: 0 };
        let dsd_format = raw.format();
        let sink = Harness::default();
        let trace = sink.trace.clone();
        let mut playback = Playback::new(Box::new(sink), PlaybackOptions::default());
        assert!(matches!(
            playback.play_segments_with_pcm_format(
                whole_pcm_for_plan(),
                &single_whole(1),
                original,
                pair,
            ),
            Err(PlaybackStartError::Other(PlaybackError::Output(
                OutputError::Unavailable(_)
            )))
        ));
        playback.change_device(Some("fixture".into())).unwrap();
        let mut segment = single_whole(1);
        segment[0].range.end = Some(100);
        for (decoder, plan, source) in [
            (whole_pcm_for_plan(), segment, original),
            (
                Box::new(raw) as Box<dyn Decoder>,
                single_whole(1),
                dsd_format,
            ),
            // A caller who supplies original DSD provenance cannot
            // accidentally use the ordinary PCM rate/depth overlay.
            (whole_pcm_for_plan(), single_whole(1), dsd_format),
        ] {
            assert!(matches!(
                playback.play_segments_with_pcm_format(decoder, &plan, source, pair),
                Err(PlaybackStartError::Other(PlaybackError::Decode(error)))
                    if error.kind() == io::ErrorKind::InvalidInput
            ));
        }

        for mode in [DsdMode::Native, DsdMode::Dop] {
            playback.options.dsd_mode = mode;
            assert!(matches!(
                playback.play_segments_with_pcm_format(
                    whole_pcm_for_plan(), &single_whole(1), original, pair,
                ),
                Err(PlaybackStartError::Other(PlaybackError::Decode(error)))
                    if error.kind() == io::ErrorKind::InvalidInput
            ));
        }
        playback.options.dsd_mode = DsdMode::Auto;
        playback.set_bit_perfect(true).unwrap();
        assert!(matches!(
            playback.play_segments_with_pcm_format(
                whole_pcm_for_plan(), &single_whole(1), original, pair,
            ),
            Err(PlaybackStartError::Other(PlaybackError::Decode(error)))
                if error.kind() == io::ErrorKind::InvalidInput
        ));
        let actual = trace.lock().unwrap();
        assert!(actual.requests.is_empty());
        assert_eq!(actual.stops, 0);
    }

    #[test]
    fn legacy_widening_keeps_exact_codes_in_both_s24_containers_and_override_wins() {
        let widening = PcmPrecisionPolicy {
            widen_8_to_16: true,
            widen_16_to_24: true,
            ..Default::default()
        };
        let hard = PcmPrecisionPolicy {
            override_precision: Some(PcmPrecision::S16),
            ..widening
        };
        for (policy, reject_encoding, wire, expected) in [
            (
                widening,
                None,
                WireEncoding::S24PackedLe,
                &[0, 0, 0x80, 0, 0, 0xff, 0, 0, 1, 0, 0, 0x7f][..],
            ),
            (
                widening,
                Some(WireEncoding::S24PackedLe),
                WireEncoding::S24Le,
                &[
                    0, 0, 0x80, 0xff, 0, 0, 0xff, 0xff, 0, 0, 1, 0, 0, 0, 0x7f, 0,
                ][..],
            ),
            (
                hard,
                None,
                WireEncoding::S16Le,
                &[0, 0x80, 0, 0xff, 0, 1, 0, 0x7f][..],
            ),
        ] {
            let output = Harness {
                reject_encoding,
                ..Default::default()
            };
            let trace = output.trace.clone();
            let mut playback = Playback::new(Box::new(output), PlaybackOptions::default());
            let epoch = playback.transport_epoch();
            playback.configure_pcm_precision_policy(policy).unwrap();
            assert_eq!(playback.transport_epoch(), epoch);
            assert!(trace.lock().unwrap().requests.is_empty());
            // The dither stage is available, but exact widening must not use it.
            playback.set_dither_mode(DitherMode::Tpdf).unwrap();
            playback
                .play(
                    EntryId(1),
                    Box::new(IntegerPcm {
                        valid_bits: 8,
                        samples: vec![i32::MIN, -0x0100_0000, 0x0100_0000, 0x7f00_0000],
                        at: 0,
                    }),
                    TrackRange::default(),
                )
                .unwrap();
            let epoch = playback.transport_epoch();
            assert!(playback.configure_pcm_precision_policy(widening).is_err());
            assert_eq!(playback.transport_epoch(), epoch);
            assert_eq!(playback.negotiated_format().unwrap().encoding, wire);
            wait_eof(&mut playback);
            let trace = trace.lock().unwrap();
            assert_eq!(trace.opens, 1);
            assert_eq!(
                trace.requests.len(),
                if reject_encoding.is_some() { 2 } else { 1 }
            );
            assert_eq!(trace.wire, expected);
        }
    }

    #[test]
    fn forced_precision_refuses_other_depths_and_respects_a_busy_endpoint() {
        for fail_open in [None, Some(OutputError::Busy("selected test device".into()))] {
            let output = Harness {
                reject_integer_bits: Some(24),
                fail_open: fail_open.clone(),
                ..Default::default()
            };
            let trace = output.trace.clone();
            let mut playback = Playback::new(Box::new(output), PlaybackOptions::default());
            playback
                .configure_pcm_precision_policy(PcmPrecisionPolicy {
                    override_precision: Some(PcmPrecision::S24),
                    ..Default::default()
                })
                .unwrap();
            let result = playback.play(
                EntryId(1),
                Box::new(IntegerPcm {
                    valid_bits: 16,
                    samples: vec![0; 32],
                    at: 0,
                }),
                TrackRange::default(),
            );
            let expected: &[WireEncoding] = if fail_open.is_some() {
                assert!(matches!(
                    result,
                    Err(PlaybackError::Output(OutputError::Busy(_)))
                ));
                &[WireEncoding::S24PackedLe]
            } else {
                assert!(matches!(
                    result,
                    Err(PlaybackError::Output(OutputError::Unsupported(f)))
                        if f.encoding == WireEncoding::S24Le
                ));
                &[WireEncoding::S24PackedLe, WireEncoding::S24Le]
            };
            let trace = trace.lock().unwrap();
            assert_eq!(trace.opens, 0);
            assert_eq!(
                trace
                    .requests
                    .iter()
                    .map(|r| r.encoding)
                    .collect::<Vec<_>>(),
                expected
            );
            assert!(trace.requests.iter().all(|r| r.rate == 48_000));
        }
    }

    #[test]
    fn explicit_s32_can_take_float_pcm_without_trying_float_wire() {
        let output = Harness::default();
        let trace = output.trace.clone();
        let mut playback = Playback::new(Box::new(output), PlaybackOptions::default());
        playback
            .configure_pcm_precision_policy(PcmPrecisionPolicy {
                override_precision: Some(PcmPrecision::S32),
                ..Default::default()
            })
            .unwrap();
        playback
            .play(
                EntryId(1),
                Box::new(FloatPcm {
                    rate: 88_200,
                    channels: 1,
                    samples: vec![-0.5, 0.0, 0.5],
                    at: 0,
                }),
                TrackRange::default(),
            )
            .unwrap();
        wait_eof(&mut playback);
        let trace = trace.lock().unwrap();
        assert_eq!(trace.requests.len(), 1);
        assert_eq!(trace.requests[0].encoding, WireEncoding::S32Le);
        assert_eq!(
            trace.wire,
            [-0x4000_0000_i32, 0, 0x4000_0000]
                .into_iter()
                .flat_map(i32::to_le_bytes)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn next_stream_dither_configuration_is_stopped_only_and_has_no_backend_calls() {
        let sink = Harness::default();
        let trace = sink.trace.clone();
        let mut playback = Playback::new(
            Box::new(sink),
            PlaybackOptions {
                pause_release: Duration::ZERO,
                ..PlaybackOptions::default()
            },
        );
        let counters = || {
            let trace = trace.lock().unwrap();
            (
                trace.opens,
                trace.stops,
                trace.requests.len(),
                trace.seeks.len(),
            )
        };
        let untouched = playback.current;
        assert_eq!(playback.dither_mode(), DitherMode::Off);
        for mode in [DitherMode::Tpdf, DitherMode::Tpdf] {
            playback.configure_dither_for_next_stream(mode).unwrap();
            assert_eq!(playback.dither_mode(), mode);
            assert_eq!(playback.current, untouched);
            assert_eq!(counters(), (0, 0, 0, 0));
        }

        playback
            .play(
                EntryId(1),
                Box::new(Synthetic {
                    pos: 0,
                    trace: trace.clone(),
                }),
                TrackRange::new(0, Some(600)).unwrap(),
            )
            .unwrap();
        let rejected_without_side_effect = |playback: &mut Playback, status| {
            let before = counters();
            let cursor = playback.current;
            assert_eq!(cursor.status, status);
            for mode in [DitherMode::NoiseShaped, DitherMode::Tpdf] {
                assert_eq!(
                    playback
                        .configure_dither_for_next_stream(mode)
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::WouldBlock,
                );
                assert_eq!(playback.current, cursor);
                assert_eq!(playback.dither_mode(), DitherMode::Tpdf);
                assert_eq!(counters(), before);
            }
        };
        rejected_without_side_effect(&mut playback, PlaybackStatus::Buffering);
        for _ in 0..200 {
            if playback.poll().unwrap().status == PlaybackStatus::Playing {
                break;
            }
        }
        rejected_without_side_effect(&mut playback, PlaybackStatus::Playing);
        playback.pause().unwrap();
        assert!(!playback.released);
        rejected_without_side_effect(&mut playback, PlaybackStatus::Paused);
        playback.poll().unwrap();
        assert!(playback.released);
        rejected_without_side_effect(&mut playback, PlaybackStatus::Paused);

        playback.stop().unwrap();
        let stopped = playback.current;
        let before = counters();
        playback
            .configure_dither_for_next_stream(DitherMode::Off)
            .unwrap();
        assert_eq!(playback.dither_mode(), DitherMode::Off);
        assert_eq!(playback.current, stopped);
        assert_eq!(counters(), before);
    }

    #[test]
    fn explicit_integer_narrowing_uses_dither_only_when_selected() {
        let render = |mode| {
            let output = Harness::default();
            let trace = output.trace.clone();
            let mut playback = Playback::new(Box::new(output), PlaybackOptions::default());
            playback
                .configure_pcm_precision_policy(PcmPrecisionPolicy {
                    override_precision: Some(PcmPrecision::S16),
                    ..Default::default()
                })
                .unwrap();
            playback.configure_dither_for_next_stream(mode).unwrap();
            playback
                .play(
                    EntryId(1),
                    Box::new(IntegerPcm {
                        valid_bits: 24,
                        samples: vec![0; 150],
                        at: 0,
                    }),
                    TrackRange::default(),
                )
                .unwrap();
            wait_eof(&mut playback);
            let trace = trace.lock().unwrap();
            assert_eq!(trace.opens, 1);
            assert_eq!(trace.requests[0].encoding, WireEncoding::S16Le);
            assert_eq!(trace.wire.len(), 300);
            trace
                .wire
                .chunks_exact(2)
                .map(|bytes| i16::from_le_bytes(bytes.try_into().unwrap()))
                .collect::<Vec<_>>()
        };
        assert_eq!(render(DitherMode::Off), vec![0; 150]);
        let codes = render(DitherMode::Tpdf);
        assert!(codes.iter().all(|&code| (-1..=1).contains(&code)));
        assert!(codes.iter().any(|&code| code != 0));
    }

    #[test]
    fn next_plan_family_changes_wire_not_source_or_the_current_stream() {
        let family = PcmRatePolicy::Family {
            fallback_hz: 64_000,
            hz_44100_family: 88_200,
            hz_48000_family: 96_000,
        };
        let sink = Harness::default();
        let trace = sink.trace.clone();
        let mut playback = Playback::new(Box::new(sink), PlaybackOptions::default());
        let load = |playback: &mut Playback, rate| {
            playback.play(
                EntryId(1),
                Box::new(FloatPcm {
                    rate,
                    channels: 1,
                    samples: vec![0.5; 160],
                    at: 0,
                }),
                TrackRange::new(0, Some(160)).unwrap(),
            )
        };
        let epoch = playback.transport_epoch();
        playback.configure_pcm_rate_policy(family).unwrap();
        assert_eq!(trace.lock().unwrap().opens, 0);
        assert_eq!(playback.transport_epoch(), epoch);

        for (source, wire, frames) in [
            (44_100, 88_200, 320),
            (48_000, 96_000, 320),
            (32_000, 64_000, 320),
        ] {
            let opens = trace.lock().unwrap().opens;
            load(&mut playback, source).unwrap();
            let epoch = playback.transport_epoch();
            assert!(playback
                .configure_pcm_rate_policy(PcmRatePolicy::Original)
                .is_err());
            assert_eq!(playback.transport_epoch(), epoch);
            assert_eq!(playback.negotiated_format().unwrap().rate, wire);
            wait_eof(&mut playback);
            let position = playback.poll().unwrap();
            assert_eq!(position.absolute_frames, 160);
            assert_eq!(position.rate_hz, source);
            {
                let trace = trace.lock().unwrap();
                assert_eq!(trace.opens, opens + 1);
                assert_eq!(trace.wire.len(), 4 * frames);
            }
            playback.stop().unwrap();
        }
        playback.set_bit_perfect(true).unwrap();
        load(&mut playback, 44_100).unwrap();
        assert_eq!(playback.negotiated_format().unwrap().rate, 44_100);
    }

    #[test]
    fn rejected_family_rate_does_not_try_the_original_clock() {
        let sink = Harness {
            reject_rate: Some(96_000),
            ..Default::default()
        };
        let trace = sink.trace.clone();
        let mut playback = Playback::new(Box::new(sink), PlaybackOptions::default());
        playback
            .configure_pcm_rate_policy(PcmRatePolicy::Family {
                fallback_hz: 48_000,
                hz_44100_family: 96_000,
                hz_48000_family: 192_000,
            })
            .unwrap();
        let result = playback.play(
            EntryId(1),
            Box::new(FloatPcm {
                rate: 44_100,
                channels: 1,
                samples: vec![0.5; 160],
                at: 0,
            }),
            TrackRange::default(),
        );
        assert!(matches!(
            result,
            Err(PlaybackError::Output(OutputError::Unsupported(format))) if format.rate == 96_000
        ));
        let trace = trace.lock().unwrap();
        assert!(!trace.requests.is_empty());
        assert!(trace.requests.iter().all(|request| request.rate == 96_000));
        assert_eq!(trace.opens, 0);
    }

    #[test]
    fn pcm_rate_override_changes_transport_without_changing_the_position_clock() {
        const FRAMES: u64 = 200;
        for (presentation, override_rate, wire_rate, wire_frames) in [
            (44_100, None, 44_100, 200),
            (44_100, Some(88_200), 88_200, 400),
            (48_000, Some(192_000), 192_000, 800),
            (48_000, Some(96_000), 96_000, 400),
        ] {
            let sink = Harness::default();
            let trace = sink.trace.clone();
            let mut playback = Playback::new(Box::new(sink), PlaybackOptions::default());
            playback.set_rate_override(override_rate).unwrap();
            playback
                .play(
                    EntryId(1),
                    Box::new(FloatPcm {
                        rate: presentation,
                        channels: 1,
                        samples: vec![0.5; FRAMES as usize],
                        at: 0,
                    }),
                    TrackRange::new(0, Some(FRAMES)).unwrap(),
                )
                .unwrap();
            playback.poll().unwrap();
            if override_rate.is_none() {
                playback.set_rate_override(Some(presentation)).unwrap();
                assert!(playback.set_rate_override(Some(7_999)).is_err());
                assert!(playback.set_rate_override(Some(768_001)).is_err());
            }
            wait_eof(&mut playback);
            let position = playback.poll().unwrap();
            assert_eq!(position.rate_hz, presentation);
            assert_eq!(position.absolute_frames, FRAMES);
            let trace = trace.lock().unwrap();
            assert_eq!(trace.opens, 1);
            assert_eq!(trace.requests[0].rate, wire_rate);
            assert_eq!(trace.requests[0].encoding, WireEncoding::F32Le);
            assert_eq!(trace.wire.len(), 4 * wire_frames);
            assert!(trace
                .wire
                .chunks_exact(4)
                .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
                .any(|sample| (sample - 0.5).abs() < 0.01));
        }
    }

    #[test]
    fn visualization_exports_actual_pcm_and_resets_on_seek_reopen_disable_and_stop() {
        let sink = Harness::default();
        let trace = sink.trace.clone();
        let mut playback = Playback::new(Box::new(sink), PlaybackOptions::default());
        let mut view = [8.0; 4];
        assert_eq!(playback.read_visual(&mut view), VisualRead::Disabled);
        playback.set_visualization_enabled(true);
        assert_eq!(playback.read_visual(&mut view), VisualRead::NoStream);
        playback
            .play(
                EntryId(1),
                Box::new(FloatPcm {
                    rate: 48_000,
                    channels: 1,
                    samples: (1..=64).map(|i| i as f32 / 64.0).collect(),
                    at: 0,
                }),
                TrackRange::default(),
            )
            .unwrap();
        let epoch = playback.poll().unwrap().epoch;
        let format = playback.negotiated_format().unwrap();
        assert_eq!(
            playback.read_visual(&mut view),
            VisualRead::Pending { epoch, format }
        );
        playback.poll().unwrap();
        let VisualRead::Pcm(window) = playback.read_visual(&mut view) else {
            panic!("missing visualization window");
        };
        assert_eq!(
            (
                window.epoch,
                window.format,
                window.first_output_frame,
                window.frames
            ),
            (epoch, format, 0, 4)
        );
        assert_eq!(
            view.into_iter()
                .flat_map(f32::to_le_bytes)
                .collect::<Vec<_>>(),
            trace.lock().unwrap().wire[..16],
        );
        assert_eq!(view, [1.0 / 64.0, 2.0 / 64.0, 3.0 / 64.0, 4.0 / 64.0]);

        // Three old samples remain unread; even the pending state changes epoch.
        playback.seek(32).unwrap();
        let seek_epoch = playback.poll().unwrap().epoch;
        assert_ne!(seek_epoch, epoch);
        assert_eq!(
            playback.read_visual(&mut view),
            VisualRead::Pending {
                epoch: seek_epoch,
                format
            }
        );
        playback.poll().unwrap();
        let VisualRead::Pcm(window) = playback.read_visual(&mut view) else {
            panic!("missing visualization after seek");
        };
        assert_eq!((window.epoch, window.first_output_frame), (seek_epoch, 0));
        assert_eq!(view[0], 33.0 / 64.0);

        playback.set_visualization_enabled(false);
        playback.poll().unwrap();
        assert_eq!(playback.read_visual(&mut view), VisualRead::Disabled);
        playback.set_visualization_enabled(true);
        assert_eq!(
            playback.read_visual(&mut view),
            VisualRead::Pending {
                epoch: seek_epoch,
                format
            }
        );
        playback.poll().unwrap();
        let VisualRead::Pcm(window) = playback.read_visual(&mut view) else {
            panic!("missing visualization after reenable");
        };
        assert_eq!((window.epoch, window.first_output_frame), (seek_epoch, 14));
        playback.stop().unwrap();
        assert_eq!(playback.read_visual(&mut view), VisualRead::NoStream);
    }

    #[test]
    fn live_global_equalizer_applies_at_prepared_boundaries_without_reopening() {
        use GlobalEqualizerUpdate::*;
        let sink = Harness {
            quantum_frames: Some(192),
            expected_device: Some("fixed-pcm"),
            ..Default::default()
        };
        let trace = sink.trace.clone();
        let mut audio = Playback::new(
            Box::new(sink),
            PlaybackOptions {
                device: Some("fixed-pcm".into()),
                buffer_ms: 10,
                pause_release: Duration::from_secs(60),
                ..Default::default()
            },
        );
        audio
            .configure_pcm_dsp_chain(
                PcmDspChain::new(vec![
                    PcmStageSpec::Fir(FirImpulse::from_samples(48_000, 1, vec![1.0]).unwrap()),
                    PcmStageSpec::GraphicEq,
                ])
                .unwrap(),
            )
            .unwrap();
        audio
            .configure_global_equalizer(Some(EqPreset::default()))
            .unwrap();
        let first = EntryId(10);
        let second = EntryId(11);
        audio
            .set_equalizer(Some(first), EqPreset::default())
            .unwrap();
        audio
            .play_sequence(
                Box::new(FloatPcm {
                    rate: 48_000,
                    channels: 1,
                    samples: vec![0.25; 24_576],
                    at: 0,
                }),
                &[
                    (first, TrackRange::new(0, Some(8_192)).unwrap()),
                    (second, TrackRange::new(8_192, Some(24_576)).unwrap()),
                ],
            )
            .unwrap();
        let transport = audio.transport_epoch();
        let wire = audio.negotiated_format().unwrap();
        assert_eq!(
            audio.pcm_dsp_snapshot().unwrap().prepared,
            [
                Some(PcmStageKind::Fir),
                Some(PcmStageKind::GraphicEq),
                None,
                None
            ]
        );
        let preset = EqPreset {
            preamp_db: 20.0 * 2_f64.log10(),
            ..Default::default()
        };
        assert_eq!(
            audio
                .update_global_equalizer(transport - 1, Some(preset))
                .unwrap(),
            StaleEpoch
        );
        assert_eq!(audio.effects.eq_default, EqPreset::default());
        audio.poll().unwrap();
        audio.pause().unwrap();
        assert_eq!(
            audio
                .update_global_equalizer(transport, Some(preset))
                .unwrap(),
            Staged
        );
        assert!(audio.configure_global_equalizer(None).is_err());
        assert_eq!(audio.poll().unwrap().status, PlaybackStatus::Paused);
        audio.resume().unwrap();
        for _ in 0..170 {
            if audio.poll().unwrap().absolute_frames >= 10_000 {
                break;
            }
        }
        assert!(audio.current.absolute_frames >= 10_000);
        assert_eq!(
            audio.update_global_equalizer(transport, None).unwrap(),
            Staged
        );
        assert_eq!(audio.transport_epoch(), transport);
        assert_eq!(audio.negotiated_format(), Some(wire));
        wait_eof(&mut audio);

        let trace = trace.lock().unwrap();
        assert_eq!(trace.opens, 1);
        let samples: Vec<_> = trace
            .wire
            .chunks_exact(4)
            .map(|frame| f32::from_le_bytes(frame.try_into().unwrap()))
            .collect();
        assert_eq!(samples.len(), 24_576);
        for (window, want) in [
            (100..8_000, 0.25),
            (9_000..9_800, 0.5),
            (22_000..24_576, 0.25),
        ] {
            assert!(samples[window]
                .iter()
                .all(|sample| (*sample - want).abs() < 1e-5));
        }
    }

    #[test]
    fn live_global_equalizer_defers_unprepared_pcm_and_bypasses_exact_outputs() {
        use GlobalEqualizerUpdate::*;
        let preset = EqPreset {
            preamp_db: 6.0,
            ..Default::default()
        };
        let sink = Harness::default();
        let trace = sink.trace.clone();
        let mut audio = Playback::new(Box::new(sink), PlaybackOptions::default());
        let pcm = || {
            Box::new(FloatPcm {
                rate: 48_000,
                channels: 1,
                samples: vec![0.25; 5000],
                at: 0,
            })
        };
        audio
            .play(EntryId(1), pcm(), TrackRange::default())
            .unwrap();
        assert_eq!(
            audio
                .update_global_equalizer(audio.transport_epoch(), Some(preset))
                .unwrap(),
            NeedsNewPlan
        );
        assert_eq!(audio.effects.eq_default, EqPreset::default());
        assert_eq!(trace.lock().unwrap().opens, 1);
        audio.stop().unwrap();
        audio.configure_global_equalizer(Some(preset)).unwrap();
        audio.set_bit_perfect(true).unwrap();
        audio
            .play(EntryId(2), pcm(), TrackRange::default())
            .unwrap();
        assert_eq!(
            audio
                .update_global_equalizer(audio.transport_epoch(), None)
                .unwrap(),
            Bypassed
        );
        assert_eq!(audio.effects.eq_default, preset);
        assert!(audio.session.as_ref().unwrap().eq.is_none());
        assert_eq!(trace.lock().unwrap().opens, 2);

        for dsd_mode in [DsdMode::Native, DsdMode::Dop] {
            let mut audio = Playback::new(
                Box::new(Harness::default()),
                PlaybackOptions {
                    device: Some("fixed-dsd".into()),
                    dsd_mode,
                    ..Default::default()
                },
            );
            audio.configure_global_equalizer(Some(preset)).unwrap();
            audio
                .play(
                    EntryId(3),
                    Box::new(Dsd64 { octet: 0 }),
                    TrackRange::default(),
                )
                .unwrap();
            assert!(audio.negotiated_format().unwrap().is_passthrough());
            assert_eq!(
                audio
                    .update_global_equalizer(audio.transport_epoch(), None)
                    .unwrap(),
                Bypassed
            );
            assert_eq!(audio.effects.eq_default, preset);
            assert!(audio.session.as_ref().unwrap().eq.is_none());
        }
    }

    #[test]
    fn negotiated_format_reports_the_candidate_accepted_by_the_fallback_output() {
        let primary = Harness {
            reject_rate: Some(96_000),
            ..Default::default()
        };
        let primary_trace = primary.trace.clone();
        let alternate = Harness {
            reject_encoding: Some(WireEncoding::F32Le),
            ..Default::default()
        };
        let alternate_trace = alternate.trace.clone();
        let mut output = crate::FallbackOutput::default();
        output.register("primary", Box::new(primary)).unwrap();
        output.register("alternate", Box::new(alternate)).unwrap();
        let mut playback = Playback::new(Box::new(output), PlaybackOptions::default());

        playback.set_rate_override(Some(96_000)).unwrap();
        assert_eq!(playback.negotiated_format(), None);
        playback
            .play_segments(
                Box::new(FloatPcm {
                    rate: 44_100,
                    channels: 1,
                    samples: vec![0.5; 200],
                    at: 0,
                }),
                &[PlaybackSegment {
                    entry: EntryId(1),
                    range: TrackRange::new(0, Some(200)).unwrap(),
                    pregap_frames: 0,
                }],
            )
            .unwrap();
        let expected = WireFormat {
            rate: 96_000,
            channels: 1,
            channel_mask: 0,
            encoding: WireEncoding::S32Le,
        };
        assert_eq!(playback.negotiated_format(), Some(expected));
        assert_eq!(playback.poll().unwrap().rate_hz, 44_100);
        assert_eq!(playback.negotiated_format(), Some(expected));
        for (trace, opens) in [(primary_trace, 0), (alternate_trace, 1)] {
            let trace = trace.lock().unwrap();
            assert_eq!(trace.opens, opens);
            assert_eq!(
                trace.requests,
                [
                    WireFormat {
                        encoding: WireEncoding::F32Le,
                        ..expected
                    },
                    expected,
                ]
            );
        }
        playback.stop().unwrap();
        assert_eq!(playback.negotiated_format(), None);
    }

    #[test]
    fn preroll_on_44k_to_192k_transitions_does_not_move_the_playhead() {
        let sink = Harness::default();
        let trace = sink.trace.clone();
        let mut playback = Playback::new(Box::new(sink), PlaybackOptions::default());
        assert!(playback.set_format_preroll_ms(1_001).is_err());
        playback.set_format_preroll_ms(1).unwrap();
        let play = |playback: &mut Playback, id, rate| {
            playback
                .play(
                    EntryId(id),
                    Box::new(FloatPcm {
                        rate,
                        channels: 1,
                        samples: vec![0.5; 14],
                        at: 0,
                    }),
                    TrackRange::default(),
                )
                .unwrap();
        };

        play(&mut playback, 1, 44_100);
        wait_eof(&mut playback);
        assert_eq!(trace.lock().unwrap().wire.len(), 14 * 4);
        playback.stop().unwrap(); // Controller stops at epoch changes.
        play(&mut playback, 2, 192_000);
        assert_eq!(playback.poll().unwrap().absolute_frames, 0);
        for _ in 0..27 {
            let position = playback.poll().unwrap();
            assert_eq!(position.absolute_frames, 0);
            assert_eq!(position.underrun_frames, 0);
            assert!(!position.ended);
        }
        playback.pause().unwrap();
        assert_eq!(playback.poll().unwrap().absolute_frames, 0);
        playback.resume().unwrap();
        // 28 quanta of seven frames: 192 silent frames, then four media frames.
        assert_eq!(playback.poll().unwrap().absolute_frames, 4);
        wait_eof(&mut playback);
        assert_eq!(playback.poll().unwrap().absolute_frames, 14);
        {
            let trace = trace.lock().unwrap();
            let expected: Vec<_> = std::iter::repeat_n(0, 192 * 4)
                .chain(std::iter::repeat_n(0.5_f32.to_le_bytes(), 14).flatten())
                .collect();
            assert_eq!(trace.wire, expected);
        }

        // Same-format replacement still renders without a prefix.
        play(&mut playback, 3, 192_000);
        wait_eof(&mut playback);
        assert_eq!(trace.lock().unwrap().wire.len(), 14 * 4);
    }

    #[test]
    fn a_same_rate_mode_transition_prerolls_and_seeking_cancels_the_old_epoch() {
        let sink = Harness::default();
        let trace = sink.trace.clone();
        let mut playback = Playback::new(
            Box::new(sink),
            PlaybackOptions {
                dsd_mode: DsdMode::Native,
                ..PlaybackOptions::default()
            },
        );
        playback.set_format_preroll_ms(1).unwrap();
        playback
            .play(
                EntryId(1),
                Box::new(FloatPcm {
                    rate: 88_200,
                    channels: 1,
                    samples: vec![0.5; 14],
                    at: 0,
                }),
                TrackRange::default(),
            )
            .unwrap();
        wait_eof(&mut playback);
        playback
            .play(
                EntryId(2),
                Box::new(Dsd64 { octet: 0 }),
                TrackRange::default(),
            )
            .unwrap();
        playback.poll().unwrap();
        assert_eq!(playback.poll().unwrap().absolute_frames, 0);
        assert_eq!(trace.lock().unwrap().wire, vec![0x69; 7 * 4]);

        playback.seek(32).unwrap();
        wait_eof(&mut playback);
        assert_eq!(trace.lock().unwrap().wire, [0x98, 0xba, 0xdc, 0xfe]);
    }

    #[test]
    fn incompatible_rate_override_does_not_open_at_the_source_rate() {
        let sink = Harness {
            reject_rate: Some(96_000),
            ..Default::default()
        };
        let trace = sink.trace.clone();
        let mut playback = Playback::new(Box::new(sink), PlaybackOptions::default());
        playback.set_rate_override(Some(8_000)).unwrap();
        playback.set_rate_override(Some(768_000)).unwrap();
        playback.set_rate_override(Some(96_000)).unwrap();
        let error = playback.play(
            EntryId(1),
            Box::new(FloatPcm {
                rate: 44_100,
                channels: 1,
                samples: vec![0.5],
                at: 0,
            }),
            TrackRange::default(),
        );
        assert!(matches!(
            error,
            Err(PlaybackError::Output(OutputError::Unsupported(format))) if format.rate == 96_000
        ));
        assert_eq!(playback.negotiated_format(), None);
        let trace = trace.lock().unwrap();
        assert_eq!(trace.opens, 0);
        assert_eq!(trace.requests.len(), 2);
        assert!(trace.requests.iter().all(|format| format.rate == 96_000));
    }

    struct Dsd64 {
        octet: usize,
    }
    impl Dsd64 {
        const OCTETS: [u8; 8] = [0x12, 0x34, 0x56, 0x78, 0xfe, 0xdc, 0xba, 0x98];
    }
    impl Decoder for Dsd64 {
        fn format(&self) -> Format {
            Format {
                rate: 2_822_400,
                channels: 1,
                channel_mask: 0,
                encoding: Encoding::DsdMsb,
            }
        }

        fn total_frames(&self) -> Option<u64> {
            Some(Self::OCTETS.len() as u64 * 8)
        }

        fn position(&self) -> u64 {
            self.octet as u64 * 8
        }

        fn seek(&mut self, absolute: u64) -> io::Result<()> {
            if absolute % 8 != 0 || absolute / 8 > Self::OCTETS.len() as u64 {
                return Err(io::Error::other("test DSD seek outside complete octets"));
            }
            self.octet = (absolute / 8) as usize;
            Ok(())
        }

        fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
            let AudioMut::Dsd(dst) = dst else {
                return Err(io::Error::other("unexpected DSD sample type"));
            };
            let count = dst.len().min(Self::OCTETS.len() - self.octet);
            dst[..count].copy_from_slice(&Self::OCTETS[self.octet..self.octet + count]);
            self.octet += count;
            Ok(count * 8)
        }
    }

    #[test]
    fn named_dop_retries_only_an_unsupported_open_and_never_an_output_failure() {
        const TARGET: &str = "explicit.packed.only";
        let s32 = WireFormat {
            rate: 176_400,
            channels: 1,
            channel_mask: 0,
            encoding: WireEncoding::DopS32Le,
        };
        let packed = WireFormat {
            encoding: WireEncoding::Dop24PackedLe,
            ..s32
        };
        let play = |sink: Harness| {
            let trace = sink.trace.clone();
            let mut playback = Playback::new(
                Box::new(sink),
                PlaybackOptions {
                    device: Some(TARGET.into()),
                    dsd_mode: DsdMode::Dop,
                    ..PlaybackOptions::default()
                },
            );
            let started = playback.play(
                EntryId(1),
                Box::new(Dsd64 { octet: 0 }),
                TrackRange::default(),
            );
            (playback, started, trace)
        };

        let (mut playback, started, trace) = play(Harness {
            reject_encoding: Some(WireEncoding::DopS32Le),
            expected_device: Some(TARGET),
            ..Default::default()
        });
        started.unwrap();
        assert_eq!(playback.negotiated_format(), Some(packed));
        wait_eof(&mut playback);
        assert_eq!(trace.lock().unwrap().requests, [s32, packed]);

        for poison in [
            OutputError::Busy("device busy".into()),
            OutputError::Unavailable("named sink changed".into()),
            OutputError::Backend("exact clock or volume guard refused".into()),
        ] {
            let (playback, started, trace) = play(Harness {
                expected_device: Some(TARGET),
                fail_open: Some(poison.clone()),
                ..Default::default()
            });
            assert!(matches!(started, Err(PlaybackError::Output(error)) if error == poison));
            assert_eq!(playback.negotiated_format(), None);
            assert_eq!(trace.lock().unwrap().requests, [s32]);
        }

        // The same Unsupported result after opening is not an offer to
        // restart on another carrier. It can be a revoked raw-link guard.
        let (mut playback, started, trace) = play(Harness {
            expected_device: Some(TARGET),
            fail_after_start: Some(OutputError::Unsupported(s32)),
            ..Default::default()
        });
        started.unwrap();
        playback.poll().unwrap();
        assert!(
            matches!(playback.poll(), Err(PlaybackError::Output(OutputError::Unsupported(wire))) if wire == s32)
        );
        assert_eq!(trace.lock().unwrap().requests, [s32]);
        assert!(trace.lock().unwrap().wire.is_empty());
    }

    #[test]
    fn native_dsd_and_dop_ignore_pcm_rate_override_without_reopening() {
        for (mode, wire_rate, encoding, expected) in [
            (
                DsdMode::Native,
                88_200,
                WireEncoding::NativeDsd {
                    word: DsdWord::U32Le,
                    order: BitOrder::MsbFirst,
                },
                &[0x78, 0x56, 0x34, 0x12, 0x98, 0xba, 0xdc, 0xfe][..],
            ),
            (
                DsdMode::Dop,
                176_400,
                WireEncoding::DopS32Le,
                &[
                    0, 0x34, 0x12, 0x05, 0, 0x78, 0x56, 0xfa, 0, 0xdc, 0xfe, 0x05, 0, 0x98, 0xba,
                    0xfa,
                ][..],
            ),
        ] {
            let sink = Harness::default();
            let trace = sink.trace.clone();
            let mut playback = Playback::new(
                Box::new(sink),
                PlaybackOptions {
                    dsd_mode: mode,
                    ..PlaybackOptions::default()
                },
            );
            playback.set_visualization_enabled(true);
            playback
                .configure_pcm_precision_policy(PcmPrecisionPolicy {
                    override_precision: Some(PcmPrecision::S16),
                    ..Default::default()
                })
                .unwrap();
            playback
                .configure_pcm_rate_policy(PcmRatePolicy::Family {
                    fallback_hz: 48_000,
                    hz_44100_family: 48_000,
                    hz_48000_family: 48_000,
                })
                .unwrap();
            playback.set_replaygain(EntryId(1), replaygain_preamp(6.0), &TagMap::new());
            playback
                .set_equalizer(
                    Some(EntryId(1)),
                    EqPreset {
                        preamp_db: -18.0,
                        ..EqPreset::default()
                    },
                )
                .unwrap();
            playback
                .configure_dither_for_next_stream(DitherMode::NoiseShaped)
                .unwrap();
            playback
                .configure_pcm_dsp_chain(
                    PcmDspChain::new(vec![
                        PcmStageSpec::Fir(FirImpulse::from_samples(48_000, 1, vec![0.5]).unwrap()),
                        PcmStageSpec::GraphicEq,
                        PcmStageSpec::ParametricEq(PeqPreset::parse_apo("Preamp: -21 dB").unwrap()),
                    ])
                    .unwrap(),
                )
                .unwrap();
            playback
                .play(
                    EntryId(1),
                    Box::new(Dsd64 { octet: 0 }),
                    TrackRange::default(),
                )
                .unwrap();
            let wire = WireFormat {
                rate: wire_rate,
                channels: 1,
                channel_mask: 0,
                encoding,
            };
            assert_eq!(playback.negotiated_format(), Some(wire));
            assert!(playback.pcm_post_eq_snapshot().is_none());
            assert!(playback.pcm_dsp_snapshot().is_none());
            assert_eq!(
                playback.update_pcm_dsp_order(
                    playback.transport_epoch(),
                    Dsd64 { octet: 0 }.format(),
                    wire,
                    &PcmDspChain::default(),
                ),
                LivePcmDspUpdate::Bypassed
            );
            assert!(matches!(
                playback.plan_live_pcm_dsp_change(
                    playback.transport_epoch(),
                    Dsd64 { octet: 0 }.format(),
                    wire,
                    PcmDspChain::default(),
                ),
                Err(LivePcmDspUpdate::Bypassed)
            ));
            assert_eq!(
                playback.pcm_processing().unwrap().prepared,
                PcmStages::default()
            );
            assert!(!playback.parametric_eq_active());
            assert!(!playback.convolver_active());
            let pos = playback.poll().unwrap();
            assert_eq!(
                playback.pcm_processing().unwrap().replaygain,
                ReplayGainEvidence::NotObserved
            );
            assert_eq!(
                playback.pcm_processing().unwrap().submitted,
                PcmStages::default()
            );
            assert_eq!(pos.rate_hz, 2_822_400);
            let mut visual = [9.0; 2];
            assert_eq!(
                playback.read_visual(&mut visual),
                VisualRead::Unsupported {
                    epoch: pos.epoch,
                    format: wire
                },
            );
            assert_eq!(visual, [9.0; 2]);
            assert_eq!(
                playback.clear_equalizer_override(pos.epoch, EntryId(1)),
                EqOverrideRemoval::Removed
            );
            playback.set_rate_override(Some(96_000)).unwrap();
            assert_eq!(playback.negotiated_format(), Some(wire));
            wait_eof(&mut playback);
            assert_eq!(playback.negotiated_format(), None);
            let trace = trace.lock().unwrap();
            assert_eq!(trace.opens, 1);
            assert_eq!(trace.requests[0].rate, wire_rate);
            assert!(trace.requests[0].is_passthrough());
            assert_eq!(trace.wire, expected);
        }
    }

    struct DsdStream {
        rate: u32,
        octets: usize,
        at: usize,
    }

    impl DsdStream {
        fn octet(offset: usize, channel: usize) -> u8 {
            (offset.wrapping_mul(67) ^ (offset >> 8) ^ (channel * 173)) as u8
        }
    }

    impl Decoder for DsdStream {
        fn format(&self) -> Format {
            Format {
                rate: self.rate,
                channels: 2,
                channel_mask: 3,
                encoding: Encoding::DsdMsb,
            }
        }

        fn total_frames(&self) -> Option<u64> {
            Some(self.octets as u64 * 8)
        }

        fn position(&self) -> u64 {
            self.at as u64 * 8
        }

        fn seek(&mut self, at: u64) -> io::Result<()> {
            if at % 8 != 0 || at / 8 > self.octets as u64 {
                return Err(io::Error::other("test DSD seek outside complete octets"));
            }
            self.at = (at / 8) as usize;
            Ok(())
        }

        fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
            let AudioMut::Dsd(dst) = dst else {
                return Err(io::Error::other("expected an interleaved DSD byte buffer"));
            };
            let n = (dst.len() / 2).min(self.octets - self.at);
            for (i, pair) in dst[..n * 2].chunks_exact_mut(2).enumerate() {
                pair[0] = Self::octet(self.at + i, 0);
                pair[1] = Self::octet(self.at + i, 1);
            }
            self.at += n;
            Ok(n * 8)
        }
    }

    fn sustained_hires_dsd(encoding: WireEncoding, mode: DsdMode, octets_per_frame: usize) {
        const WIRE_RATE: u32 = 705_600;
        const QUANTUM: usize = WIRE_RATE as usize / 100; // One 10 ms device interval.
        const FRAMES: usize = 90 * QUANTUM + 17; // Include a short final quantum.
        let sink = Harness {
            quantum_frames: Some(QUANTUM),
            reject_encoding: (encoding == WireEncoding::Dop24PackedLe)
                .then_some(WireEncoding::DopS32Le),
            ..Default::default()
        };
        let trace = sink.trace.clone();
        let mut play = Playback::new(
            Box::new(sink),
            PlaybackOptions {
                dsd_mode: mode,
                ..PlaybackOptions::default()
            },
        );
        play.play(
            EntryId(1),
            Box::new(DsdStream {
                rate: WIRE_RATE * (octets_per_frame * 8) as u32,
                octets: FRAMES * octets_per_frame,
                at: 0,
            }),
            TrackRange::default(),
        )
        .unwrap();
        let format = play.negotiated_format().unwrap();
        assert_eq!(format.rate, WIRE_RATE);
        assert_eq!(format.encoding, encoding);
        let mut ended = false;
        for tick in 0..200 {
            let position = play.poll().unwrap();
            assert_eq!(
                position.underrun_frames, 0,
                "DSD producer starved at service tick {tick}"
            );
            if position.ended {
                assert_eq!(
                    position.absolute_frames,
                    (FRAMES * octets_per_frame * 8) as u64
                );
                ended = true;
                break;
            }
        }
        assert!(ended);
        let wire = &trace.lock().unwrap().wire;
        assert_eq!(wire.len(), FRAMES * format.frame_bytes());
        for (index, frame) in wire.chunks_exact(format.frame_bytes()).enumerate() {
            let offset = index * octets_per_frame;
            let marker = if index % 2 == 0 { 0x05 } else { 0xfa };
            for (ch, value) in frame.chunks_exact(format.frame_bytes() / 2).enumerate() {
                let byte = |n: usize| DsdStream::octet(offset + n, ch);
                match encoding {
                    WireEncoding::DopS32Le => assert_eq!(value, [0, byte(1), byte(0), marker]),
                    WireEncoding::Dop24PackedLe => assert_eq!(value, [byte(1), byte(0), marker]),
                    _ => assert_eq!(value, [byte(3), byte(2), byte(1), byte(0)]),
                }
            }
        }
    }

    #[test]
    fn keeps_up_with_dsd256_dop_at_the_player_service_cadence() {
        sustained_hires_dsd(WireEncoding::DopS32Le, DsdMode::Dop, 2);
        sustained_hires_dsd(WireEncoding::Dop24PackedLe, DsdMode::Dop, 2);
    }

    #[test]
    fn keeps_up_with_dsd512_native_at_the_player_service_cadence() {
        sustained_hires_dsd(
            WireEncoding::NativeDsd {
                word: DsdWord::U32Le,
                order: BitOrder::MsbFirst,
            },
            DsdMode::Native,
            4,
        );
    }

    #[test]
    fn bitperfect_bypasses_rate_override_gain_eq_and_replaygain() {
        let sink = Harness::default();
        let trace = sink.trace.clone();
        let mut playback = Playback::new(Box::new(sink), PlaybackOptions::default());
        playback.set_rate_override(Some(44_100)).unwrap();
        playback
            .configure_pcm_precision_policy(PcmPrecisionPolicy {
                override_precision: Some(PcmPrecision::S16),
                ..Default::default()
            })
            .unwrap();
        playback
            .configure_dither_for_next_stream(DitherMode::NoiseShaped)
            .unwrap();
        playback
            .set_convolver(Some(
                FirImpulse::from_samples(48_000, 1, vec![0.5]).unwrap(),
            ))
            .unwrap();
        playback
            .set_parametric_eq(Some(PeqPreset::parse_apo("Preamp: -21 dB").unwrap()))
            .unwrap();
        playback.set_gain(0.25).unwrap();
        playback
            .set_equalizer(
                None,
                EqPreset {
                    preamp_db: -9.0,
                    ..EqPreset::default()
                },
            )
            .unwrap();
        playback.set_replaygain(
            EntryId(8),
            ReplayGain {
                mode: ReplayGainMode::Track,
                processing: ReplayGainProcessing::GainAndPreventClipping,
                preamp_db: 12.0,
                missing_preamp_db: 0.0,
            },
            &TagMap::from([("REPLAYGAIN_TRACK_PEAK".into(), vec!["10".into()])]),
        );
        playback
            .set_equalizer(Some(EntryId(8)), EqPreset::default())
            .unwrap();
        playback.set_bit_perfect(true).unwrap();
        playback
            .play(
                EntryId(8),
                Box::new(Synthetic {
                    pos: 1,
                    trace: trace.clone(),
                }),
                TrackRange::new(1, Some(41)).unwrap(),
            )
            .unwrap();
        assert_eq!(
            playback.clear_equalizer_override(playback.current.epoch, EntryId(8)),
            EqOverrideRemoval::Removed
        );
        assert!(!playback.parametric_eq_active());
        assert!(!playback.convolver_active());
        assert!(playback.set_gain(0.1).is_err());
        assert_eq!(
            playback.pcm_processing().unwrap().prepared,
            PcmStages::default()
        );
        playback.poll().unwrap();
        playback.poll().unwrap();
        assert_eq!(
            playback.pcm_processing().unwrap().submitted,
            PcmStages::default()
        );
        playback.set_rate_override(Some(96_000)).unwrap();
        wait_eof(&mut playback);
        let trace = trace.lock().unwrap();
        assert_eq!(trace.opens, 1);
        assert!(trace.seeks.is_empty());
        assert_eq!(trace.requests[0].rate, 192_000);
        assert_eq!(trace.wire, expected(1, 41));
    }

    #[test]
    fn playback_dithers_float_to_integer_but_not_float_out_or_equal_precision_pcm() {
        let render = |integer: bool, mode| {
            let sink = Harness {
                reject_encoding: integer.then_some(WireEncoding::F32Le),
                ..Harness::default()
            };
            let trace = sink.trace.clone();
            let mut playback = Playback::new(Box::new(sink), PlaybackOptions::default());
            playback.set_dither_mode(mode).unwrap();
            playback
                .play(
                    EntryId(1),
                    Box::new(FloatPcm {
                        rate: 48_000,
                        channels: 1,
                        samples: vec![0.0; 200],
                        at: 0,
                    }),
                    TrackRange::default(),
                )
                .unwrap();
            let expected_mode = (integer && mode != DitherMode::Off).then_some(mode);
            assert_eq!(
                playback.pcm_processing().unwrap().prepared.dither,
                expected_mode
            );
            playback.poll().unwrap();
            assert_eq!(playback.pcm_processing().unwrap().submitted.dither, None);
            playback.poll().unwrap();
            assert_eq!(
                playback.pcm_processing().unwrap().submitted.dither,
                expected_mode
            );
            wait_eof(&mut playback);
            let bytes = trace.lock().unwrap().wire.clone();
            assert_eq!(bytes.len(), 800);
            bytes
        };
        assert_eq!(render(false, DitherMode::Tpdf), vec![0; 800]);
        assert_eq!(render(true, DitherMode::Off), vec![0; 800]);
        let dithered = render(true, DitherMode::Tpdf);
        assert_eq!(dithered, render(true, DitherMode::Tpdf));
        assert!(dithered
            .chunks_exact(4)
            .map(|bytes| i32::from_le_bytes(bytes.try_into().unwrap()))
            .any(|code| code == 1));

        let output = Harness::default();
        let trace = output.trace.clone();
        let mut playback = Playback::new(Box::new(output), PlaybackOptions::default());
        playback.set_dither_mode(DitherMode::NoiseShaped).unwrap();
        playback
            .play(
                EntryId(1),
                Box::new(Synthetic {
                    pos: 1,
                    trace: trace.clone(),
                }),
                TrackRange::new(1, Some(33)).unwrap(),
            )
            .unwrap();
        wait_eof(&mut playback);
        assert_eq!(trace.lock().unwrap().wire, expected(1, 33));
    }

    struct Silence16 {
        at: u64,
    }

    impl Decoder for Silence16 {
        fn format(&self) -> Format {
            Format {
                rate: 48_000,
                channels: 1,
                channel_mask: 0,
                encoding: Encoding::S32 { valid_bits: 16 },
            }
        }
        fn total_frames(&self) -> Option<u64> {
            Some(400)
        }
        fn position(&self) -> u64 {
            self.at
        }
        fn seek(&mut self, absolute: u64) -> io::Result<()> {
            if absolute > 400 {
                return Err(io::Error::other("test seek outside source"));
            }
            self.at = absolute;
            Ok(())
        }
        fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
            let AudioMut::S32(dst) = dst else {
                return Err(io::Error::other("test sample type"));
            };
            let count = dst.len().min((400 - self.at) as usize);
            dst[..count].fill(0);
            self.at += count as u64;
            Ok(count)
        }
    }

    #[test]
    fn pcm_processing_reports_submitted_stages_after_format_preroll_only() {
        let output = Harness {
            quantum_frames: Some(96),
            ..Harness::default()
        };
        let trace = output.trace.clone();
        let mut playback = Playback::new(
            Box::new(output),
            PlaybackOptions {
                buffer_ms: 10,
                pause_release: Duration::ZERO,
                ..PlaybackOptions::default()
            },
        );
        assert_eq!(playback.pcm_processing(), None);
        playback.set_format_preroll_ms(1).unwrap();
        playback
            .play(
                EntryId(1),
                Box::new(FloatPcm {
                    rate: 48_000,
                    channels: 2,
                    samples: vec![0.1; 200],
                    at: 0,
                }),
                TrackRange::default(),
            )
            .unwrap();
        wait_eof(&mut playback);
        playback
            .set_parametric_eq(Some(PeqPreset::parse_apo("Preamp: -6 dB").unwrap()))
            .unwrap();
        playback.set_bs2b(Some(Bs2bPreset::Default)).unwrap();
        playback
            .set_convolver(Some(
                FirImpulse::from_samples(48_000, 1, vec![0.5]).unwrap(),
            ))
            .unwrap();
        playback.set_rate_override(Some(96_000)).unwrap();
        playback.set_pitch_tempo(1.0, 1.0).unwrap();
        playback.set_dither_mode(DitherMode::NoiseShaped).unwrap();
        let mut input = Vec::new();
        for n in 0..8192 {
            input.extend([(std::f32::consts::TAU * n as f32 / 48.0).sin() * 0.25, 0.0]);
        }
        playback
            .play(
                EntryId(2),
                Box::new(FloatPcm {
                    rate: 48_000,
                    channels: 2,
                    samples: input,
                    at: 0,
                }),
                TrackRange::default(),
            )
            .unwrap();
        let prepared = PcmStages {
            parametric_eq: true,
            bs2b: true,
            fir_convolver: true,
            pitch_tempo: true,
            resampler: true,
            dither: None,
        };
        let open = playback.pcm_processing().unwrap();
        assert_eq!(open.prepared, prepared);
        assert_eq!(open.submitted, PcmStages::default());
        assert_eq!(
            (open.wire.rate, open.wire.encoding),
            (96_000, WireEncoding::F32Le)
        );
        for _ in 0..16 {
            assert_eq!(playback.poll().unwrap().position_frames, 0);
            assert_eq!(playback.pcm_processing().unwrap(), open);
            if trace.lock().unwrap().wire.len() == 96 * 8 {
                break;
            }
        }
        assert_eq!(trace.lock().unwrap().wire, [0; 96 * 8]);
        assert!(playback.poll().unwrap().position_frames > 0);
        assert_eq!(playback.pcm_processing().unwrap().submitted, prepared);

        playback.seek(123).unwrap();
        let seeked = playback.pcm_processing().unwrap();
        assert_ne!(seeked.epoch, open.epoch);
        assert_eq!(seeked.prepared, prepared);
        assert_eq!(seeked.submitted, PcmStages::default());
        for _ in 0..16 {
            playback.poll().unwrap();
            if playback.pcm_processing().unwrap().submitted == prepared {
                break;
            }
        }
        let active = playback.pcm_processing().unwrap();
        assert_eq!(active.submitted, prepared);
        playback.pause().unwrap();
        assert_eq!(playback.pcm_processing(), Some(active));
        playback.poll().unwrap();
        assert_eq!(playback.pcm_processing(), None); // transport released
        playback.resume().unwrap();
        assert_ne!(playback.pcm_processing().unwrap().epoch, active.epoch);
        assert_eq!(
            playback.pcm_processing().unwrap().submitted,
            PcmStages::default()
        );
        playback.stop().unwrap();
        assert_eq!(playback.pcm_processing(), None);
    }

    #[test]
    fn pcm_processing_dither_waits_for_the_first_narrowed_frame_at_the_output() {
        let output = Harness {
            quantum_frames: Some(100),
            ..Harness::default()
        };
        let trace = output.trace.clone();
        let mut playback = Playback::new(Box::new(output), PlaybackOptions::default());
        playback.set_dither_mode(DitherMode::NoiseShaped).unwrap();
        playback.set_replaygain(
            EntryId(2),
            ReplayGain {
                mode: ReplayGainMode::Track,
                processing: ReplayGainProcessing::Gain,
                missing_preamp_db: -6.0,
                ..ReplayGain::default()
            },
            &TagMap::new(),
        );
        playback
            .play_sequence(
                Box::new(Silence16 { at: 0 }),
                &[
                    (EntryId(1), TrackRange::new(0, Some(200)).unwrap()),
                    (EntryId(2), TrackRange::new(200, Some(400)).unwrap()),
                ],
            )
            .unwrap();
        let prepared = PcmStages {
            dither: Some(DitherMode::NoiseShaped),
            ..PcmStages::default()
        };
        for offset in [0, 100, 200] {
            playback.poll().unwrap();
            let snapshot = playback.pcm_processing().unwrap();
            assert_eq!(snapshot.wire.encoding, WireEncoding::S16Le);
            assert_eq!(snapshot.prepared, prepared);
            assert_eq!(snapshot.submitted, PcmStages::default());
            assert_eq!(trace.lock().unwrap().wire, vec![0; offset * 2]);
        }
        playback.poll().unwrap();
        assert_eq!(playback.pcm_processing().unwrap().submitted, prepared);
        assert!(trace.lock().unwrap().wire[400..].iter().any(|&b| b != 0));
        wait_eof(&mut playback);
        assert_eq!(playback.pcm_processing(), None);
    }

    #[test]
    fn dsp_precision_narrows_into_s16_but_unprocessed_pcm_does_not() {
        for (gain, mode, expect_noise) in [
            (1.0, DitherMode::Tpdf, false),
            (0.5, DitherMode::Off, false),
            (0.5, DitherMode::Tpdf, true),
        ] {
            let output = Harness::default();
            let trace = output.trace.clone();
            let mut playback = Playback::new(Box::new(output), PlaybackOptions::default());
            playback.set_dither_mode(mode).unwrap();
            playback.set_gain(gain).unwrap();
            playback
                .play(
                    EntryId(1),
                    Box::new(Silence16 { at: 0 }),
                    TrackRange::default(),
                )
                .unwrap();
            wait_eof(&mut playback);
            let trace = trace.lock().unwrap();
            assert_eq!(trace.requests[0].encoding, WireEncoding::S16Le);
            assert_eq!(trace.wire.len(), 800);
            let samples: Vec<_> = trace
                .wire
                .chunks_exact(2)
                .map(|b| i16::from_le_bytes(b.try_into().unwrap()))
                .collect();
            assert!(samples.iter().all(|v| (-1..=1).contains(v)));
            assert_eq!(samples.iter().any(|&v| v != 0), expect_noise);
        }
    }

    #[test]
    fn graphic_eq_clear_inherits_for_later_blocks_without_rewriting_queued_audio() {
        let sink = Harness {
            quantum_frames: Some(240),
            ..Harness::default()
        };
        let trace = sink.trace.clone();
        let mut playback = Playback::new(
            Box::new(sink),
            PlaybackOptions {
                buffer_ms: 10,
                ..PlaybackOptions::default()
            },
        );
        let global = EqPreset {
            preamp_db: -6.0,
            ..EqPreset::default()
        };
        let custom = EqPreset {
            preamp_db: 6.0,
            ..EqPreset::default()
        };
        let first = EntryId(1);
        let sibling = EntryId(2);
        playback.set_equalizer(None, global).unwrap();
        playback.set_equalizer(Some(first), custom).unwrap();
        playback
            .set_equalizer(Some(sibling), EqPreset::default())
            .unwrap();
        let source: Vec<_> = (0..32_768)
            .map(|n| (100 + n % 251) as f32 / 2048.0)
            .collect();
        playback
            .play_sequence(
                Box::new(FloatPcm {
                    rate: 48_000,
                    channels: 1,
                    samples: source.clone(),
                    at: 0,
                }),
                &[
                    (first, TrackRange::new(0, Some(16_384)).unwrap()),
                    (sibling, TrackRange::new(16_384, Some(32_768)).unwrap()),
                ],
            )
            .unwrap();
        let initial = playback.poll().unwrap();
        assert_eq!(initial.absolute_frames, 0);
        assert_eq!(
            playback.clear_equalizer_override(initial.epoch.wrapping_sub(1), first),
            EqOverrideRemoval::StaleEpoch
        );
        assert_eq!(playback.effects.eq_per_track.get(&first), Some(&custom));
        let played = playback.poll().unwrap();
        assert_eq!(played.absolute_frames, 240);
        assert_eq!(
            playback.clear_equalizer_override(played.epoch, first),
            EqOverrideRemoval::Removed
        );
        assert_eq!(
            playback.clear_equalizer_override(played.epoch, first),
            EqOverrideRemoval::AlreadyInherited
        );
        assert_eq!(playback.current, played);
        assert_eq!(playback.effects.eq_default, global);
        assert_eq!(
            playback.effects.eq_per_track.get(&sibling),
            Some(&EqPreset::default())
        );
        assert_eq!(wait_eof(&mut playback), [first, sibling]);
        let got = trace.lock().unwrap();
        assert_eq!(got.opens, 1);
        assert_eq!(got.wire.len(), source.len() * 4);
        let captured: Vec<_> = got
            .wire
            .chunks_exact(4)
            .map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap()))
            .collect();
        let check = |i: usize, gain| {
            let expected = (f64::from(source[i]) * ddb_dsp::db_to_linear(gain)) as f32;
            assert!(
                (captured[i] - expected).abs() < 2e-7,
                "frame {i}: {}",
                captured[i]
            );
        };
        // Distinct interiors, away from the existing convolution transition.
        // Frame 240 and later were already staged; they retain the override.
        for i in 240..2_000 {
            check(i, 6.0);
        }
        for i in 8_000..16_000 {
            check(i, -6.0);
        }
        for i in 18_000..32_768 {
            check(i, 0.0);
        }
    }

    #[test]
    fn post_eq_chain_changes_the_real_fir_crossfeed_order_without_reopening() {
        use PcmStageKind::{Bs2b, Fir};
        const FRAMES: usize = 256;
        let mut source = vec![0.0f32; FRAMES * 2];
        source[0] = 0.5; // Left only, so crossfeed order is externally observable.
        let impulse = FirImpulse::from_samples(48_000, 2, vec![1.0, 0.25]).unwrap();
        let stage = |kind| match kind {
            Fir => PcmStageSpec::Fir(impulse.clone()),
            Bs2b => PcmStageSpec::Bs2b(Bs2bPreset::Default),
            _ => unreachable!(),
        };
        let format = Format {
            rate: 48_000,
            channels: 2,
            channel_mask: 3,
            encoding: Encoding::F32,
        };
        let reference = |order: [PcmStageKind; 2]| {
            let mut samples = source.clone();
            for kind in order {
                match kind {
                    Fir => {
                        let mut fir = FirConvolver::new(impulse.clone());
                        fir.prepare(format).unwrap();
                        fir.process(&mut samples);
                    }
                    Bs2b => {
                        let mut bs2b = Bs2bCrossfeed::new(Bs2bPreset::Default);
                        bs2b.prepare(format).unwrap();
                        bs2b.process(&mut samples);
                    }
                    _ => unreachable!(),
                }
            }
            samples
        };
        let playback_order = |order: [PcmStageKind; 2], legacy: bool| {
            let sink = Harness::default();
            let trace = sink.trace.clone();
            let mut audio = Playback::new(Box::new(sink), PlaybackOptions::default());
            let prior_epoch = audio.transport_epoch();
            if legacy {
                // Setter call order did not determine the original chain.
                audio.set_bs2b(Some(Bs2bPreset::Default)).unwrap();
                audio.set_convolver(Some(impulse.clone())).unwrap();
            } else {
                let chain = PcmPostEqChain::new(order.into_iter().map(stage).collect()).unwrap();
                audio.configure_pcm_post_eq_chain(chain).unwrap();
            }
            assert!(trace.lock().unwrap().requests.is_empty());
            assert_eq!(audio.transport_epoch(), prior_epoch);
            audio
                .play(
                    EntryId(1),
                    Box::new(FloatPcm {
                        rate: format.rate,
                        channels: format.channels,
                        samples: source.clone(),
                        at: 0,
                    }),
                    TrackRange::default(),
                )
                .unwrap();
            let planned = [Some(order[0]), Some(order[1]), None];
            let initial = audio.pcm_post_eq_snapshot().unwrap();
            assert_eq!(initial.prepared, planned);
            assert_eq!(initial.submitted, [None; 3]);
            assert!(audio
                .configure_pcm_post_eq_chain(PcmPostEqChain::default())
                .is_err());
            for _ in 0..4 {
                audio.poll().unwrap();
            }
            let active = audio.pcm_post_eq_snapshot().unwrap();
            assert_eq!(active.epoch, initial.epoch);
            assert_eq!(active.submitted, planned);
            wait_eof(&mut audio);
            assert!(audio.pcm_post_eq_snapshot().is_none());
            let trace = trace.lock().unwrap();
            assert_eq!(trace.opens, 1);
            assert_eq!(trace.wire.len(), FRAMES * 2 * 4);
            trace
                .wire
                .chunks_exact(4)
                .map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap()))
                .collect::<Vec<_>>()
        };

        let legacy = playback_order([Fir, Bs2b], true);
        let original = playback_order([Fir, Bs2b], false);
        let reversed = playback_order([Bs2b, Fir], false);
        assert_eq!(legacy, original);
        for (observed, expected) in [
            (&original, reference([Fir, Bs2b])),
            (&reversed, reference([Bs2b, Fir])),
        ] {
            assert!(observed
                .iter()
                .zip(expected)
                .all(|(&a, b)| (a - b).abs() < 1e-6));
        }
        assert!(original
            .iter()
            .skip(1)
            .step_by(2)
            .zip(reversed.iter().skip(1).step_by(2))
            .any(|(&a, &b)| (a - b).abs() > 0.001));
    }

    #[test]
    fn chain_replacement_preserves_track_eq_and_strict_pcm_bypasses_configured_stages() {
        let sink = Harness::default();
        let trace = sink.trace.clone();
        let mut audio = Playback::new(Box::new(sink), PlaybackOptions::default());
        let eq = EqPreset {
            preamp_db: -2.0,
            ..Default::default()
        };
        audio.set_equalizer(Some(EntryId(1)), eq).unwrap();
        // An omitted stage is removed, even when previously configured by a
        // compatibility setter.
        let impulse = FirImpulse::from_samples(48_000, 1, vec![0.5]).unwrap();
        audio.set_convolver(Some(impulse)).unwrap();
        let peq = PeqPreset::parse_apo("Preamp: -6 dB").unwrap();
        audio
            .configure_pcm_dsp_chain(
                PcmDspChain::new(vec![
                    PcmStageSpec::ParametricEq(peq),
                    PcmStageSpec::GraphicEq,
                ])
                .unwrap(),
            )
            .unwrap();
        let load = |audio: &mut Playback| {
            audio
                .play(
                    EntryId(1),
                    Box::new(FloatPcm {
                        rate: 48_000,
                        channels: 1,
                        samples: vec![0.25; 256],
                        at: 0,
                    }),
                    TrackRange::default(),
                )
                .unwrap();
        };
        audio.set_bit_perfect(true).unwrap();
        load(&mut audio);
        assert_eq!(audio.pcm_dsp_snapshot().unwrap().prepared, [None; 4]);
        assert_eq!(audio.pcm_post_eq_snapshot().unwrap().prepared, [None; 3]);
        assert_eq!(
            audio.update_pcm_dsp_order(
                audio.transport_epoch(),
                Format {
                    rate: 48_000,
                    channels: 1,
                    channel_mask: 0,
                    encoding: Encoding::F32,
                },
                audio.negotiated_format().unwrap(),
                &PcmDspChain::default(),
            ),
            LivePcmDspUpdate::Bypassed
        );
        let (epoch, source, wire) = audio.live_pcm_dsp_target().unwrap();
        assert!(matches!(
            audio.plan_live_pcm_dsp_change(epoch, source, wire, PcmDspChain::default()),
            Err(LivePcmDspUpdate::Bypassed)
        ));
        wait_eof(&mut audio);
        {
            let trace = trace.lock().unwrap();
            assert_eq!(trace.opens, 1);
            assert_eq!(trace.wire, [0.25f32.to_le_bytes(); 256].concat());
        }

        audio.set_bit_perfect(false).unwrap();
        load(&mut audio);
        assert_eq!(
            audio.pcm_dsp_snapshot().unwrap().prepared,
            [
                Some(PcmStageKind::ParametricEq),
                Some(PcmStageKind::GraphicEq),
                None,
                None
            ]
        );
        assert_eq!(audio.pcm_post_eq_snapshot().unwrap().prepared, [None; 3]);
        assert_eq!(audio.effects.eq_per_track.get(&EntryId(1)), Some(&eq));
        audio.stop().unwrap();
        audio
            .configure_pcm_post_eq_chain(PcmPostEqChain::default())
            .unwrap();
        load(&mut audio);
        assert_eq!(audio.pcm_post_eq_snapshot().unwrap().prepared, [None; 3]);
        assert_eq!(audio.effects.eq_per_track.get(&EntryId(1)), Some(&eq));
    }

    #[test]
    fn explicit_remove_bypasses_graphic_eq_and_readd_restores_saved_presets() {
        let sink = Harness {
            quantum_frames: Some(128),
            ..Default::default()
        };
        let trace = sink.trace.clone();
        let mut audio = Playback::new(Box::new(sink), PlaybackOptions::default());
        let entry = EntryId(41);
        let global = EqPreset {
            preamp_db: 20.0 * 2_f64.log10(),
            ..Default::default()
        };
        let track = EqPreset {
            preamp_db: -20.0 * 2_f64.log10(),
            ..Default::default()
        };
        audio.configure_global_equalizer(Some(global)).unwrap();
        audio.set_equalizer(Some(entry), track).unwrap();
        audio
            .configure_pcm_dsp_chain(PcmDspChain::new(Vec::new()).unwrap())
            .unwrap();
        let load = |audio: &mut Playback, entry| {
            audio
                .play(
                    entry,
                    Box::new(FloatPcm {
                        rate: 48_000,
                        channels: 1,
                        samples: vec![0.25; 256],
                        at: 0,
                    }),
                    TrackRange::default(),
                )
                .unwrap();
        };
        load(&mut audio, entry);
        let epoch = audio.transport_epoch();
        assert_eq!(audio.pcm_dsp_snapshot().unwrap().prepared, [None; 4]);
        // Saving an override while a plan excludes EQ must not seek or insert
        // the removed stage.
        audio.set_equalizer(Some(entry), track).unwrap();
        assert_eq!(audio.transport_epoch(), epoch);
        wait_eof(&mut audio);
        {
            let trace = trace.lock().unwrap();
            assert_eq!(trace.opens, 1);
            assert_eq!(trace.wire, [0.25_f32.to_le_bytes(); 256].concat());
        }
        assert_eq!(audio.effects.eq_default, global);
        assert_eq!(audio.effects.eq_per_track.get(&entry), Some(&track));

        audio
            .configure_pcm_dsp_chain(PcmDspChain::new(vec![PcmStageSpec::GraphicEq]).unwrap())
            .unwrap();
        for (entry, gain) in [(entry, 0.125), (EntryId(42), 0.5)] {
            load(&mut audio, entry);
            assert_eq!(
                audio.pcm_dsp_snapshot().unwrap().prepared,
                [Some(PcmStageKind::GraphicEq), None, None, None]
            );
            wait_eof(&mut audio);
            let trace = trace.lock().unwrap();
            assert_eq!(trace.wire.len(), 256 * 4);
            assert!(trace.wire.chunks_exact(4).all(|bytes| {
                let sample = f32::from_le_bytes(bytes.try_into().unwrap());
                (sample - gain).abs() < 1e-6
            }));
        }
        assert_eq!(trace.lock().unwrap().opens, 3);
    }

    #[test]
    fn live_post_eq_reorder_keeps_fifo_bytes_until_the_exact_submitted_boundary() {
        use LivePcmDspUpdate::*;
        use PcmStageKind::{Bs2b, Fir};
        const FRAMES: usize = BLOCK + 1024;
        let input: Vec<f32> = (0..FRAMES)
            .flat_map(|i| {
                [
                    if i % 113 == 0 { 0.3 } else { 0.025 },
                    if i % 71 == 0 { -0.21 } else { -0.0125 },
                ]
            })
            .collect();
        let source = Format {
            rate: 48_000,
            channels: 2,
            channel_mask: 3,
            encoding: Encoding::F32,
        };
        let impulse =
            FirImpulse::from_samples(48_000, 2, vec![0.75, 0.25, 0.125, -0.0625]).unwrap();
        let spec = || PcmStageSpec::Fir(impulse.clone());
        let bs2b = PcmStageSpec::Bs2b(Bs2bPreset::Default);
        let initial = PcmDspChain::new(vec![spec(), bs2b.clone()]).unwrap();
        let reversed = PcmDspChain::new(vec![bs2b.clone(), spec()]).unwrap();
        let output = Harness {
            quantum_frames: Some(128),
            ..Default::default()
        };
        let trace = output.trace.clone();
        let mut audio = Playback::new(
            Box::new(output),
            PlaybackOptions {
                buffer_ms: 10,
                ..Default::default()
            },
        );
        audio.configure_pcm_dsp_chain(initial.clone()).unwrap();
        audio
            .play(
                EntryId(1),
                Box::new(FloatPcm {
                    rate: source.rate,
                    channels: source.channels,
                    samples: input.clone(),
                    at: 0,
                }),
                TrackRange::new(0, Some(FRAMES as u64)).unwrap(),
            )
            .unwrap();
        let epoch = audio.transport_epoch();
        let wire = audio.negotiated_format().unwrap();
        assert_eq!(audio.live_pcm_dsp_target(), Some((epoch, source, wire)));
        assert_eq!(
            audio.update_pcm_dsp_order(epoch, source, wire, &reversed),
            NeedsNewPlan, // Staging before accepted media is outside this proof.
        );
        audio.poll().unwrap();
        audio.poll().unwrap();

        let old_order = [Some(Fir), Some(Bs2b), None, None];
        let new_order = [Some(Bs2b), Some(Fir), None, None];
        let initial_snapshot = audio.pcm_dsp_snapshot().unwrap();
        assert_eq!(initial_snapshot.prepared, old_order);
        assert_eq!(initial_snapshot.submitted, old_order);
        assert_eq!(
            audio.update_pcm_dsp_order(epoch.wrapping_add(1), source, wire, &reversed),
            StaleEpoch
        );
        assert_eq!(
            audio.update_pcm_dsp_order(
                epoch,
                Format {
                    rate: 44_100,
                    ..source
                },
                wire,
                &reversed,
            ),
            FormatMismatch
        );
        let changed_payload = PcmDspChain::new(vec![
            bs2b.clone(),
            PcmStageSpec::Fir(FirImpulse::from_samples(48_000, 2, vec![0.5, 0.5]).unwrap()),
        ])
        .unwrap();
        assert_eq!(
            audio.update_pcm_dsp_order(epoch, source, wire, &changed_payload),
            NeedsNewPlan
        );
        let moved_eq = PcmDspChain::new(vec![bs2b, PcmStageSpec::GraphicEq, spec()]).unwrap();
        assert_eq!(
            audio.update_pcm_dsp_order(epoch, source, wire, &moved_eq),
            NeedsNewPlan
        );
        assert_eq!(audio.pcm_dsp_snapshot().unwrap(), initial_snapshot);
        assert_eq!(
            audio.update_pcm_dsp_order(epoch, source, wire, &initial),
            Unchanged
        );

        let boundary = BLOCK as u64;
        assert_eq!(
            audio.update_pcm_dsp_order(epoch, source, wire, &reversed),
            Staged {
                first_output_frame: boundary
            }
        );
        assert_eq!(
            audio.update_pcm_dsp_order(epoch, source, wire, &initial),
            NeedsNewPlan, // Don't overwrite the still-unobserved boundary.
        );
        let staged = audio.pcm_dsp_snapshot().unwrap();
        assert_eq!(staged.prepared, new_order);
        assert_eq!(staged.submitted, old_order);

        let mut reached_equality = false;
        let mut saw_new = false;
        let mut ended = false;
        for _ in 0..80 {
            let pos = audio.poll().unwrap();
            if pos.ended {
                assert_eq!(pos.absolute_frames, FRAMES as u64);
                assert_eq!(pos.underrun_frames, 0);
                ended = true;
                break;
            }
            let n = audio.session.as_ref().unwrap().submitted_frames;
            reached_equality |= n == boundary;
            saw_new |= n > boundary;
            let snapshot = audio.pcm_dsp_snapshot().unwrap();
            assert_eq!(snapshot.epoch, epoch);
            assert_eq!(snapshot.prepared, new_order);
            assert_eq!(
                snapshot.submitted,
                if n > boundary { new_order } else { old_order }
            );
        }
        assert!(reached_equality && saw_new && ended);

        // Reference uses the same individual DSP kernels, with the two
        // histories retained across the boundary. It is independent of the
        // Playback FIFO and live-order implementation.
        let mut reference = input;
        let mut fir = FirConvolver::new(impulse);
        fir.prepare(source).unwrap();
        let mut bs2b = Bs2bCrossfeed::new(Bs2bPreset::Default);
        bs2b.prepare(source).unwrap();
        let (old, new) = reference.split_at_mut(boundary as usize * 2);
        fir.process(old);
        bs2b.process(old);
        bs2b.process(new);
        fir.process(new);
        let expected = reference
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect::<Vec<_>>();
        let trace = trace.lock().unwrap();
        assert_eq!(trace.opens, 1);
        assert_eq!(trace.requests, [wire]);
        assert_eq!(trace.wire, expected);
    }

    #[test]
    fn live_dsp_membership_preserves_old_frames_and_the_retained_stage_history() {
        use LivePcmDspUpdate::*;
        use PcmStageKind::{Bs2b, Fir, ParametricEq as Peq};
        const FRAMES: usize = BLOCK + 1024;
        let input = (0..FRAMES)
            .flat_map(|i| {
                [
                    if i % 113 == 0 { 0.3 } else { 0.025 },
                    if i % 71 == 0 { -0.21 } else { -0.0125 },
                ]
            })
            .collect::<Vec<f32>>();
        let impulse =
            FirImpulse::from_samples(48_000, 2, vec![0.75, 0.25, 0.125, -0.0625]).unwrap();
        let preset =
            PeqPreset::parse_apo("Preamp: -2 dB\nFilter 1: ON PK Fc 800 Hz Gain 6 dB Q 1").unwrap();
        let crossfeed = PcmStageSpec::Bs2b(Bs2bPreset::Default);
        let old =
            PcmDspChain::new(vec![PcmStageSpec::Fir(impulse.clone()), crossfeed.clone()]).unwrap();
        let new =
            PcmDspChain::new(vec![PcmStageSpec::ParametricEq(preset.clone()), crossfeed]).unwrap();
        let output = Harness {
            quantum_frames: Some(128),
            ..Default::default()
        };
        let trace = output.trace.clone();
        let mut audio = Playback::new(
            Box::new(output),
            PlaybackOptions {
                buffer_ms: 10,
                ..Default::default()
            },
        );
        audio.configure_pcm_dsp_chain(old.clone()).unwrap();
        audio
            .play(
                EntryId(1),
                Box::new(FloatPcm {
                    rate: 48_000,
                    channels: 2,
                    samples: input.clone(),
                    at: 0,
                }),
                TrackRange::new(0, Some(FRAMES as u64)).unwrap(),
            )
            .unwrap();
        audio.poll().unwrap();
        audio.poll().unwrap();
        let (epoch, source, wire) = audio.live_pcm_dsp_target().unwrap();
        let old_order = [Some(Fir), Some(Bs2b), None, None];
        let new_order = [Some(Peq), Some(Bs2b), None, None];
        let before = audio.pcm_dsp_snapshot().unwrap();
        let stop_count = trace.lock().unwrap().stops;
        assert_eq!(before.prepared, old_order);
        assert_eq!(before.submitted, old_order);

        let request = audio
            .plan_live_pcm_dsp_change(epoch, source, wire, new)
            .unwrap();
        assert_eq!(audio.pcm_dsp_snapshot().unwrap(), before);
        // This also checks that the request and prepared DSP can cross a
        // worker boundary without sharing playback ownership.
        let change = std::thread::spawn(move || request.prepare())
            .join()
            .unwrap()
            .unwrap();
        assert_eq!(audio.pcm_dsp_snapshot().unwrap(), before);
        let boundary = BLOCK as u64;
        assert_eq!(
            audio.apply_live_pcm_dsp_change(change),
            Staged {
                first_output_frame: boundary
            },
        );
        assert_eq!(audio.pcm_dsp_snapshot().unwrap().prepared, new_order);
        assert_eq!(audio.pcm_dsp_snapshot().unwrap().submitted, old_order);
        assert!(matches!(
            audio.plan_live_pcm_dsp_change(epoch, source, wire, old),
            Err(NeedsNewPlan),
        ));

        let mut reached_equality = false;
        let mut saw_new = false;
        let mut ended = false;
        for _ in 0..80 {
            let pos = audio.poll().unwrap();
            if pos.ended {
                assert_eq!(pos.absolute_frames, FRAMES as u64);
                assert_eq!(pos.underrun_frames, 0);
                ended = true;
                break;
            }
            let n = audio.session.as_ref().unwrap().submitted_frames;
            reached_equality |= n == boundary;
            saw_new |= n > boundary;
            let observed = if n > boundary { new_order } else { old_order };
            let snapshot = audio.pcm_dsp_snapshot().unwrap();
            assert_eq!(snapshot.epoch, epoch);
            assert_eq!(snapshot.prepared, new_order);
            assert_eq!(snapshot.submitted, observed);
            assert_eq!(
                audio.pcm_post_eq_snapshot().unwrap().submitted.as_slice(),
                &observed[..3]
            );
            let processing = audio.pcm_processing().unwrap();
            assert!(processing.prepared.parametric_eq && !processing.prepared.fir_convolver);
            assert!(processing.prepared.bs2b && processing.submitted.bs2b);
            assert_eq!(processing.submitted.parametric_eq, n > boundary);
            assert_eq!(processing.submitted.fir_convolver, n <= boundary);
            assert_eq!(trace.lock().unwrap().stops, stop_count);
        }
        assert!(reached_equality && saw_new && ended);
        let mut reference = input;
        let mut fir = FirConvolver::new(impulse);
        fir.prepare(source).unwrap();
        let mut peq = ParametricEq::new(preset).unwrap();
        peq.prepare(source).unwrap();
        let mut crossfeed = Bs2bCrossfeed::new(Bs2bPreset::Default);
        crossfeed.prepare(source).unwrap();
        let (old, new) = reference.split_at_mut(boundary as usize * 2);
        fir.process(old);
        crossfeed.process(old);
        peq.process(new);
        crossfeed.process(new); // The same kernel, not a reset at the edit.
        let trace = trace.lock().unwrap();
        assert_eq!(trace.opens, 1);
        assert_eq!(trace.stops, stop_count + 1); // Natural EOF only.
        assert_eq!(trace.requests, [wire]);
        assert_eq!(
            trace.wire,
            reference
                .into_iter()
                .flat_map(f32::to_le_bytes)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn live_dsp_membership_failed_preparation_and_stale_requests_are_non_mutating() {
        use LivePcmDspUpdate::*;
        use PcmStageSpec::{Fir, GraphicEq};
        let make_playing = || {
            let output = Harness {
                quantum_frames: Some(128),
                ..Default::default()
            };
            let trace = output.trace.clone();
            let mut audio = Playback::new(
                Box::new(output),
                PlaybackOptions {
                    buffer_ms: 10,
                    ..Default::default()
                },
            );
            audio
                .play(
                    EntryId(1),
                    Box::new(FloatPcm {
                        rate: 48_000,
                        channels: 2,
                        samples: vec![0.25; BLOCK * 8],
                        at: 0,
                    }),
                    TrackRange::default(),
                )
                .unwrap();
            audio.poll().unwrap();
            audio.poll().unwrap();
            (audio, trace)
        };
        let (mut audio, trace) = make_playing();
        let (epoch, source, wire) = audio.live_pcm_dsp_target().unwrap();
        let before = audio.pcm_dsp_snapshot().unwrap();
        let stop_count = trace.lock().unwrap().stops;
        // This plan could also add PEQ first: failing FIR must not partially
        // install anything or change the next plan's saved effect settings.
        let peq = PcmStageSpec::ParametricEq(PeqPreset::parse_apo("Preamp: -3 dB").unwrap());
        let incompatible = PcmDspChain::new(vec![
            GraphicEq,
            peq.clone(),
            Fir(FirImpulse::from_samples(44_100, 1, vec![0.75, 0.25]).unwrap()),
        ])
        .unwrap();
        let plan = audio
            .plan_live_pcm_dsp_change(epoch, source, wire, incompatible)
            .unwrap();
        let err = plan.prepare().err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("PCM presentation rate"));
        let removed_eq = PcmDspChain::new(vec![peq.clone()]).unwrap();
        assert!(matches!(
            audio.plan_live_pcm_dsp_change(epoch, source, wire, removed_eq),
            Err(NeedsNewPlan)
        )); // Even though this GraphicEq marker is currently dormant.
        let target = PcmDspChain::new(vec![GraphicEq, peq]).unwrap();
        let prepare = |audio: &Playback| {
            audio
                .plan_live_pcm_dsp_change(epoch, source, wire, target.clone())
                .unwrap()
                .prepare()
                .unwrap()
        };

        let (mut unrelated, _) = make_playing();
        assert_eq!(unrelated.live_pcm_dsp_target(), Some((epoch, source, wire)));
        assert_eq!(
            unrelated.apply_live_pcm_dsp_change(prepare(&audio)),
            StaleEpoch
        );
        assert_eq!(audio.pcm_dsp_snapshot().unwrap(), before);
        assert!(audio.effects.peq.is_none() && audio.effects.convolver.is_none());
        assert_eq!(audio.live_pcm_dsp_target(), Some((epoch, source, wire)));
        assert_eq!(trace.lock().unwrap().stops, stop_count);

        let (valid, superseded) = (prepare(&audio), prepare(&audio));
        assert!(matches!(
            audio.apply_live_pcm_dsp_change(valid),
            Staged { .. }
        ));
        let staged = audio.pcm_dsp_snapshot().unwrap();
        assert_eq!(audio.apply_live_pcm_dsp_change(superseded), NeedsNewPlan);
        assert_eq!(audio.pcm_dsp_snapshot().unwrap(), staged);
        assert_eq!(trace.lock().unwrap().opens, 1);
        assert_eq!(trace.lock().unwrap().stops, stop_count);
        assert_eq!(audio.transport_epoch(), epoch);
    }

    #[test]
    fn live_dsp_membership_dither_provenance_belongs_to_formatted_pcm() {
        use LivePcmDspUpdate::*;
        let output = Harness {
            quantum_frames: Some(128),
            ..Default::default()
        };
        let trace = output.trace.clone();
        let mut audio = Playback::new(
            Box::new(output),
            PlaybackOptions {
                buffer_ms: 10,
                ..Default::default()
            },
        );
        audio.set_dither_mode(DitherMode::Tpdf).unwrap();
        audio
            .play(
                EntryId(1),
                Box::new(IntegerPcm {
                    valid_bits: 16,
                    samples: vec![0; BLOCK + 1024],
                    at: 0,
                }),
                TrackRange::default(),
            )
            .unwrap();
        audio.poll().unwrap();
        audio.poll().unwrap();
        let (epoch, source, wire) = audio.live_pcm_dsp_target().unwrap();
        let desired = PcmDspChain::new(vec![
            PcmStageSpec::GraphicEq,
            PcmStageSpec::ParametricEq(PeqPreset::parse_apo("Preamp: -3 dB").unwrap()),
        ])
        .unwrap();
        let edit = audio
            .plan_live_pcm_dsp_change(epoch, source, wire, desired)
            .unwrap()
            .prepare()
            .unwrap();
        assert_eq!(
            audio.apply_live_pcm_dsp_change(edit),
            Staged {
                first_output_frame: BLOCK as u64
            },
        );
        let mut observed_new = false;
        for _ in 0..80 {
            if audio.poll().unwrap().ended {
                break;
            }
            let submitted_frames = audio.session.as_ref().unwrap().submitted_frames;
            let dither = audio.pcm_processing().unwrap().submitted.dither;
            if submitted_frames > BLOCK as u64 {
                observed_new = true;
                assert_eq!(dither, Some(DitherMode::Tpdf));
            } else {
                assert_eq!(dither, None);
            }
        }
        assert!(observed_new && audio.current.ended);
        let trace = trace.lock().unwrap();
        assert_eq!(trace.wire.len(), (BLOCK + 1024) * 2);
        assert!(trace.wire[..BLOCK * 2].iter().all(|&byte| byte == 0));
        assert!(trace.wire[BLOCK * 2..].iter().any(|&byte| byte != 0));
    }

    #[test]
    fn movable_graphic_eq_flush_starts_at_its_input_and_keeps_exact_media_frames() {
        const FRAMES: usize = BLOCK + 17;
        let format = Format {
            rate: 48_000,
            channels: 1,
            channel_mask: 0,
            encoding: Encoding::F32,
        };
        let mut input = vec![0.0; FRAMES];
        input[BLOCK - 1] = -0.25; // Phase/history across a source-block boundary.
        input[FRAMES - 2] = 0.125;
        input[FRAMES - 1] = 0.75; // FIR would emit it only if wrongly flushed.
        let impulse = FirImpulse::from_samples(48_000, 1, vec![0.0, 1.0]).unwrap();
        let mut preset = EqPreset {
            preamp_db: -6.0,
            ..Default::default()
        };
        preset.bands_db[8] = 12.0;

        let reference = |flush_through_pre_fir: bool| {
            let mut eq = SuperEq::new(preset);
            eq.keep_latency(true);
            eq.prepare(format).unwrap();
            let delay = eq.latency_frames();
            assert!(delay > 0);
            let mut fir = FirConvolver::new(impulse.clone());
            fir.prepare(format).unwrap();
            let mut samples = input.clone();
            if flush_through_pre_fir {
                samples.resize(FRAMES + delay, 0.0);
            }
            fir.process(&mut samples);
            if !flush_through_pre_fir {
                samples.resize(FRAMES + delay, 0.0);
            }
            eq.process(&mut samples);
            samples[delay..].to_vec()
        };
        let want = reference(false);
        let leaked = reference(true);
        assert!(want[FRAMES - 20..]
            .iter()
            .zip(&leaked[FRAMES - 20..])
            .any(|(&a, &b)| (a - b).abs() > 1e-4));

        let sink = Harness {
            quantum_frames: Some(127),
            ..Default::default()
        };
        let trace = sink.trace.clone();
        let mut audio = Playback::new(Box::new(sink), PlaybackOptions::default());
        audio.configure_global_equalizer(Some(preset)).unwrap();
        audio
            .configure_pcm_dsp_chain(
                PcmDspChain::new(vec![PcmStageSpec::Fir(impulse), PcmStageSpec::GraphicEq])
                    .unwrap(),
            )
            .unwrap();
        audio
            .play(
                EntryId(1),
                Box::new(FloatPcm {
                    rate: format.rate,
                    channels: format.channels,
                    samples: input,
                    at: 0,
                }),
                TrackRange::default(),
            )
            .unwrap();
        let initial = audio.pcm_dsp_snapshot().unwrap();
        assert_eq!(
            initial.prepared,
            [
                Some(PcmStageKind::Fir),
                Some(PcmStageKind::GraphicEq),
                None,
                None
            ]
        );
        assert_eq!(initial.submitted, [None; 4]);
        for _ in 0..4 {
            audio.poll().unwrap();
        }
        assert_eq!(
            audio.pcm_dsp_snapshot().unwrap().submitted,
            initial.prepared
        );
        wait_eof(&mut audio);
        assert_eq!(audio.poll().unwrap().absolute_frames, FRAMES as u64);
        let trace = trace.lock().unwrap();
        assert_eq!(trace.opens, 1);
        assert_eq!(trace.wire.len(), FRAMES * 4);
        let output = trace
            .wire
            .chunks_exact(4)
            .map(|raw| f32::from_le_bytes(raw.try_into().unwrap()));
        assert!(output.zip(want).all(|(a, b)| (a - b).abs() < 1e-6));
    }

    #[test]
    fn parametric_eq_shapes_pcm_and_preserves_the_media_length() {
        let sink = Harness::default();
        let trace = sink.trace.clone();
        let mut playback = Playback::new(Box::new(sink), PlaybackOptions::default());
        let preset =
            PeqPreset::parse_apo("Preamp: -2 dB\nFilter 1: ON PK Fc 1000 Hz Gain 6 dB Q 1")
                .unwrap();
        playback.set_parametric_eq(Some(preset)).unwrap();
        let input: Vec<_> = (0..960)
            .map(|n| (std::f64::consts::TAU * f64::from(n) / 48.0).sin() as f32 * 0.1)
            .collect();
        playback
            .play(
                EntryId(1),
                Box::new(FloatPcm {
                    rate: 48_000,
                    channels: 1,
                    samples: input.clone(),
                    at: 0,
                }),
                TrackRange::default(),
            )
            .unwrap();
        assert!(playback.parametric_eq_active());
        wait_eof(&mut playback);
        assert!(!playback.parametric_eq_active());
        let trace = trace.lock().unwrap();
        let output: Vec<_> = trace
            .wire
            .chunks_exact(4)
            .map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap()))
            .collect();
        assert_eq!(output.len(), input.len());
        let energy =
            |samples: &[f32]| -> f64 { samples.iter().map(|&x| f64::from(x).powi(2)).sum() };
        let delta_db = 10.0 * (energy(&output[480..]) / energy(&input[480..])).log10();
        assert!((delta_db - 4.0).abs() < 0.03, "{delta_db}");
    }

    #[test]
    fn fir_convolver_is_sample_aligned_and_does_not_append_a_tail() {
        let sink = Harness::default();
        let trace = sink.trace.clone();
        let mut playback = Playback::new(Box::new(sink), PlaybackOptions::default());
        let impulse = FirImpulse::from_samples(48_000, 1, vec![0.5, 0.25]).unwrap();
        playback.set_convolver(Some(impulse)).unwrap();
        playback
            .play(
                EntryId(1),
                Box::new(FloatPcm {
                    rate: 48_000,
                    channels: 2,
                    samples: vec![1.0, -1.0, 0.0, 0.0, 1.0, 0.0],
                    at: 0,
                }),
                TrackRange::default(),
            )
            .unwrap();
        assert!(playback.convolver_active());
        assert!(playback
            .set_convolver(Some(
                FirImpulse::from_samples(44_100, 1, vec![1.0]).unwrap()
            ))
            .is_err());
        wait_eof(&mut playback);
        assert!(!playback.convolver_active());
        let expected = [0.5_f32, -0.5, 0.25, -0.25, 0.5, 0.0];
        assert_eq!(
            trace.lock().unwrap().wire,
            expected
                .into_iter()
                .flat_map(f32::to_le_bytes)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn bs2b_feeds_the_opposite_channel_only_for_ordinary_stereo_pcm() {
        for (channels, exact) in [(2, false), (2, true), (1, false)] {
            let sink = Harness::default();
            let trace = sink.trace.clone();
            let mut playback = Playback::new(Box::new(sink), PlaybackOptions::default());
            playback.set_bs2b(Some(Bs2bPreset::Default)).unwrap();
            playback.set_bit_perfect(exact).unwrap();
            let mut input = vec![0.0_f32; usize::from(channels) * 128];
            input[0] = 0.1;
            playback
                .play(
                    EntryId(1),
                    Box::new(FloatPcm {
                        rate: 48_000,
                        channels,
                        samples: input.clone(),
                        at: 0,
                    }),
                    TrackRange::default(),
                )
                .unwrap();
            assert_eq!(playback.bs2b_active(), channels == 2 && !exact);
            wait_eof(&mut playback);
            let trace = trace.lock().unwrap();
            if channels == 2 && !exact {
                let cross = f32::from_le_bytes(trace.wire[4..8].try_into().unwrap());
                assert!((cross - 0.003268515).abs() < 2e-8);
            } else {
                assert_eq!(
                    trace.wire,
                    input
                        .iter()
                        .flat_map(|x| x.to_le_bytes())
                        .collect::<Vec<_>>()
                );
            }
            assert_eq!(trace.wire.len(), 128 * usize::from(channels) * 4);
        }
    }

    fn replaygain_preamp(gain: f64) -> ReplayGain {
        ReplayGain {
            mode: ReplayGainMode::Track,
            processing: ReplayGainProcessing::Gain,
            missing_preamp_db: gain,
            ..ReplayGain::default()
        }
    }

    #[test]
    fn replaygain_evidence_waits_for_the_first_changed_frame_within_a_queued_block() {
        let sink = Harness {
            quantum_frames: Some(40),
            ..Harness::default()
        };
        let trace = sink.trace.clone();
        let mut playback = Playback::new(
            Box::new(sink),
            PlaybackOptions {
                buffer_ms: 10,
                pause_release: Duration::ZERO,
                ..PlaybackOptions::default()
            },
        );
        let mut samples = vec![0.25; 1600];
        samples[480..1000].fill(0.0);
        playback.set_replaygain(EntryId(2), replaygain_preamp(-6.0), &TagMap::new());
        playback
            .play_sequence(
                Box::new(FloatPcm {
                    rate: 48_000,
                    channels: 1,
                    samples,
                    at: 0,
                }),
                &[
                    (EntryId(1), TrackRange::new(0, Some(480)).unwrap()),
                    (EntryId(2), TrackRange::new(480, Some(1600)).unwrap()),
                ],
            )
            .unwrap();
        for i in 0..=25 {
            let position = playback.poll().unwrap();
            assert_eq!(position.absolute_frames, i * 40);
            assert_eq!(
                playback.pcm_processing().unwrap().replaygain,
                ReplayGainEvidence::NotObserved
            );
        }
        assert_eq!(playback.poll().unwrap().absolute_frames, 1040);
        let applied = playback.pcm_processing().unwrap();
        assert_eq!(applied.replaygain, ReplayGainEvidence::Applied);
        let bytes = trace.lock().unwrap().wire.clone();
        let sample =
            |frame: usize| f32::from_le_bytes(bytes[frame * 4..frame * 4 + 4].try_into().unwrap());
        assert_eq!((sample(479), sample(480), sample(999)), (0.25, 0.0, 0.0));
        assert_eq!(sample(1000), (0.25 * ddb_dsp::db_to_linear(-6.0)) as f32);
        assert_eq!(trace.lock().unwrap().opens, 1);
        playback.pause().unwrap();
        assert_eq!(playback.pcm_processing().unwrap(), applied);
        playback.poll().unwrap();
        assert_eq!(playback.pcm_processing(), None);
        playback.resume().unwrap();
        assert_ne!(playback.pcm_processing().unwrap().epoch, applied.epoch);
        assert_eq!(
            playback.pcm_processing().unwrap().replaygain,
            ReplayGainEvidence::NotObserved
        );
        playback.seek(560).unwrap();
        assert_eq!(
            playback.pcm_processing().unwrap().replaygain,
            ReplayGainEvidence::NotObserved
        );
    }

    #[test]
    fn replaygain_evidence_does_not_light_during_format_preroll() {
        let sink = Harness {
            quantum_frames: Some(48),
            ..Harness::default()
        };
        let trace = sink.trace.clone();
        let mut playback = Playback::new(Box::new(sink), PlaybackOptions::default());
        playback.set_format_preroll_ms(1).unwrap();
        let constant = |rate| {
            Box::new(FloatPcm {
                rate,
                channels: 1,
                samples: vec![0.125; 240],
                at: 0,
            })
        };
        playback
            .play(EntryId(1), constant(44_100), TrackRange::default())
            .unwrap();
        wait_eof(&mut playback);
        playback.set_replaygain(EntryId(2), replaygain_preamp(6.0), &TagMap::new());
        playback
            .play(EntryId(2), constant(48_000), TrackRange::default())
            .unwrap();
        playback.poll().unwrap();
        let prefix = playback.poll().unwrap();
        assert_eq!((prefix.position_frames, prefix.underrun_frames), (0, 0));
        assert_eq!(trace.lock().unwrap().wire, [0; 48 * 4]);
        assert_eq!(
            playback.pcm_processing().unwrap().replaygain,
            ReplayGainEvidence::NotObserved
        );
        assert_eq!(playback.poll().unwrap().position_frames, 48);
        assert_eq!(
            playback.pcm_processing().unwrap().replaygain,
            ReplayGainEvidence::Applied
        );
        wait_eof(&mut playback);
        assert_eq!(playback.pcm_processing(), None);
    }

    #[test]
    fn replaygain_evidence_excludes_unity_limit_only_silence_and_untracked_stages() {
        assert!(!changed_by_replaygain(
            1.0 / 32_768.0,
            1.01 / 32_768.0,
            Encoding::S32 { valid_bits: 16 },
            WireEncoding::S16Le
        )); // the direct result still truncates to the same integer code
        for (signal, settings, mode, equivalent, expected, first_sample) in [
            (
                0.25,
                replaygain_preamp(0.0),
                0,
                false,
                ReplayGainEvidence::NotObserved,
                0.25,
            ),
            (
                0.0,
                replaygain_preamp(6.0),
                0,
                false,
                ReplayGainEvidence::NotObserved,
                0.0,
            ),
            (
                1.5,
                ReplayGain {
                    processing: ReplayGainProcessing::PreventClipping,
                    ..replaygain_preamp(0.0)
                },
                0,
                false,
                ReplayGainEvidence::NotObserved,
                1.0,
            ),
            (
                0.25,
                replaygain_preamp(-6.0),
                0,
                true,
                ReplayGainEvidence::NotObserved,
                0.25,
            ),
            (
                0.25,
                replaygain_preamp(-6.0),
                1,
                false,
                ReplayGainEvidence::Untracked,
                0.0,
            ),
            (
                0.25,
                replaygain_preamp(-6.0),
                2,
                false,
                ReplayGainEvidence::Untracked,
                0.0,
            ),
            (
                0.25,
                replaygain_preamp(-6.0),
                3,
                false,
                ReplayGainEvidence::Applied,
                0.0,
            ),
        ] {
            let sink = Harness {
                reject_encoding: (mode >= 2).then_some(WireEncoding::F32Le),
                ..Harness::default()
            };
            let trace = sink.trace.clone();
            let mut playback = Playback::new(Box::new(sink), PlaybackOptions::default());
            if mode == 1 {
                playback
                    .set_parametric_eq(Some(PeqPreset::parse_apo("Preamp: -1 dB").unwrap()))
                    .unwrap();
            }
            if mode == 2 {
                playback.set_dither_mode(DitherMode::Tpdf).unwrap();
            }
            playback.set_bit_perfect(equivalent).unwrap();
            playback.set_replaygain(EntryId(1), settings, &TagMap::new());
            playback
                .play(
                    EntryId(1),
                    Box::new(FloatPcm {
                        rate: 48_000,
                        channels: 1,
                        samples: vec![signal; 64],
                        at: 0,
                    }),
                    TrackRange::default(),
                )
                .unwrap();
            playback.poll().unwrap();
            assert_eq!(playback.poll().unwrap().position_frames, 7);
            assert_eq!(playback.pcm_processing().unwrap().replaygain, expected);
            if mode == 0 {
                let wire = &trace.lock().unwrap().wire;
                assert_eq!(
                    f32::from_le_bytes(wire[..4].try_into().unwrap()),
                    first_sample
                );
            } else if mode == 3 {
                let wire = &trace.lock().unwrap().wire;
                assert_eq!(
                    i32::from_le_bytes(wire[..4].try_into().unwrap()),
                    (0.25 * 10_f64.powf(-6.0 / 20.0) * 2_147_483_648.0).round() as i32
                );
            }
        }
    }

    #[test]
    fn replaygain_clips_or_amplifies_from_each_entry_first_pcm_frame() {
        let sink = Harness::default();
        let trace = sink.trace.clone();
        let mut playback = Playback::new(Box::new(sink), PlaybackOptions::default());
        let half_db = ddb_dsp::linear_to_db(0.5);
        let tags = TagMap::from([
            ("REPLAYGAIN_TRACK_GAIN".into(), vec!["+6 dB".into()]),
            ("REPLAYGAIN_TRACK_PEAK".into(), vec!["2".into()]),
            (
                "REPLAYGAIN_ALBUM_GAIN".into(),
                vec![format!("{half_db} dB")],
            ),
        ]);
        playback.set_replaygain(
            EntryId(1),
            ReplayGain {
                mode: ReplayGainMode::Track,
                processing: ReplayGainProcessing::GainAndPreventClipping,
                preamp_db: 6.0,
                ..ReplayGain::default()
            },
            &tags,
        );
        playback.set_replaygain(
            EntryId(2),
            ReplayGain {
                mode: ReplayGainMode::Track,
                missing_preamp_db: half_db,
                ..ReplayGain::default()
            },
            &TagMap::new(),
        );
        playback.set_replaygain(
            EntryId(3),
            ReplayGain {
                mode: ReplayGainMode::Album,
                preamp_db: -half_db,
                ..ReplayGain::default()
            },
            &tags,
        );
        playback.set_replaygain(
            EntryId(4),
            ReplayGain {
                mode: ReplayGainMode::Track,
                processing: ReplayGainProcessing::PreventClipping,
                preamp_db: -12.0,
                missing_preamp_db: -12.0,
            },
            &TagMap::new(),
        );

        let levels = |amplitude: f32| [amplitude, -amplitude].repeat(5);
        let input = [levels(2.0), levels(0.5), levels(1.25), levels(2.0)].concat();
        let expected = [levels(1.0), levels(0.25), levels(1.25), levels(1.0)].concat();
        let segments: Vec<_> = (0..4)
            .map(|i| {
                (
                    EntryId(i + 1),
                    TrackRange::new(i * 10, Some((i + 1) * 10)).unwrap(),
                )
            })
            .collect();
        playback
            .play_sequence(
                Box::new(FloatPcm {
                    rate: 48_000,
                    channels: 1,
                    samples: input,
                    at: 0,
                }),
                &segments,
            )
            .unwrap();
        assert_eq!(
            wait_eof(&mut playback),
            [EntryId(1), EntryId(2), EntryId(3), EntryId(4)]
        );
        {
            let trace = trace.lock().unwrap();
            assert_eq!(trace.opens, 1);
            assert_eq!(
                trace.wire,
                expected
                    .iter()
                    .flat_map(|v| v.to_le_bytes())
                    .collect::<Vec<_>>()
            );
        }

        playback.clear_replaygain();
        playback
            .play(
                EntryId(1),
                Box::new(FloatPcm {
                    rate: 48_000,
                    channels: 1,
                    samples: vec![2.0],
                    at: 0,
                }),
                TrackRange::default(),
            )
            .unwrap();
        wait_eof(&mut playback);
        assert_eq!(trace.lock().unwrap().wire, 2.0_f32.to_le_bytes());
    }

    #[test]
    fn adjacent_image_ranges_are_bit_exact_and_share_one_decoder() {
        let sink = Harness::default();
        let trace = sink.trace.clone();
        let mut playback = Playback::new(Box::new(sink), PlaybackOptions::default());
        let decoder = Synthetic {
            pos: 0,
            trace: trace.clone(),
        };
        playback
            .play_sequence(
                Box::new(decoder),
                &[
                    (EntryId(1), TrackRange::new(3, Some(83)).unwrap()),
                    (EntryId(2), TrackRange::new(83, Some(199)).unwrap()),
                ],
            )
            .unwrap();
        assert_eq!(wait_eof(&mut playback), [EntryId(1), EntryId(2)]);
        let trace = trace.lock().unwrap();
        assert_eq!(trace.opens, 1);
        assert_eq!(trace.seeks, [3]);
        assert_eq!(trace.wire, expected(3, 199));
    }

    #[test]
    fn authored_pregap_is_silence_without_skipping_stored_samples() {
        let sink = Harness::default();
        let trace = sink.trace.clone();
        let mut playback = Playback::new(Box::new(sink), PlaybackOptions::default());
        playback
            .play_segments(
                Box::new(Synthetic {
                    pos: 0,
                    trace: trace.clone(),
                }),
                &[
                    PlaybackSegment {
                        entry: EntryId(1),
                        range: TrackRange::new(0, Some(21)).unwrap(),
                        pregap_frames: 11,
                    },
                    PlaybackSegment {
                        entry: EntryId(2),
                        range: TrackRange::new(21, Some(42)).unwrap(),
                        pregap_frames: 13,
                    },
                ],
            )
            .unwrap();
        let mut witness = Vec::new();
        for _ in 0..30 {
            let state = playback.poll().unwrap();
            witness.push(state.absolute_frames);
            if state.ended {
                break;
            }
        }
        assert_eq!(&witness[..3], &[0, 0, 3]);
        assert_eq!(witness.last(), Some(&42));
        let trace = trace.lock().unwrap();
        let reference: Vec<_> = std::iter::repeat_n(0, 11 * 4)
            .chain(expected(0, 21))
            .chain(std::iter::repeat_n(0, 13 * 4))
            .chain(expected(21, 42))
            .collect();
        assert_eq!(trace.seeks, []);
        assert_eq!(trace.wire, reference);
    }

    #[test]
    fn alsa_route_reports_only_the_accepted_output_through_cork_and_release() {
        let mut output = crate::FallbackOutput::default();
        output
            .register(
                "alsa",
                Box::new(Harness {
                    observed_alsa_route: Some(AlsaRoute::SoftwarePlugin),
                    ..Default::default()
                }),
            )
            .unwrap();
        let mut playback = Playback::new(
            Box::new(output),
            PlaybackOptions {
                pause_release: Duration::from_secs(60),
                ..Default::default()
            },
        );
        let play = |playback: &mut Playback| {
            playback.play(
                EntryId(1),
                Box::new(FloatPcm {
                    rate: 48_000,
                    channels: 1,
                    samples: vec![0.5; 128],
                    at: 0,
                }),
                TrackRange::default(),
            )
        };

        assert_eq!(playback.alsa_route(), None);
        play(&mut playback).unwrap();
        let observed = Some(AlsaRoute::SoftwarePlugin);
        assert_eq!(playback.alsa_route(), observed);
        assert_eq!(playback.poll().unwrap().status, PlaybackStatus::Playing);
        playback.pause().unwrap();
        assert_eq!(playback.alsa_route(), observed);

        playback.options.pause_release = Duration::ZERO;
        assert_eq!(playback.poll().unwrap().status, PlaybackStatus::Paused);
        assert_eq!(playback.alsa_route(), None);
        playback.resume().unwrap();
        assert_eq!(playback.alsa_route(), observed);
        playback.stop().unwrap();
        assert_eq!(playback.alsa_route(), None);

        playback.change_device(Some("missing/pcm".into())).unwrap();
        assert!(play(&mut playback).is_err());
        assert_eq!(playback.alsa_route(), None);
    }

    #[test]
    fn output_failure_observations_survive_terminal_cleanup() {
        let observed = OutputDiagnostics {
            graph_rate_hz: Some(48_000),
            sink_volume_unity: Some(false),
            raw_link_verified: Some(true),
        };
        let mut output = crate::FallbackOutput::default();
        output
            .register(
                "mock",
                Box::new(Harness {
                    fail_after_start: Some(OutputError::Backend("test failure".into())),
                    observed,
                    observed_alsa_route: Some(AlsaRoute::SoftwarePlugin),
                    ..Default::default()
                }),
            )
            .unwrap();
        let mut playback = Playback::new(Box::new(output), PlaybackOptions::default());
        playback
            .play(
                EntryId(1),
                Box::new(FloatPcm {
                    rate: 44_100,
                    channels: 1,
                    samples: vec![0.5; 32],
                    at: 0,
                }),
                TrackRange::default(),
            )
            .unwrap();
        playback.poll().unwrap();
        assert_eq!(playback.output_diagnostics(), observed);
        assert_eq!(playback.alsa_route(), Some(AlsaRoute::SoftwarePlugin));
        assert!(playback.pcm_processing().is_some());
        assert!(playback.poll().is_err());
        assert_eq!(playback.negotiated_format(), None);
        assert_eq!(playback.pcm_processing(), None);
        assert_eq!(playback.alsa_route(), None);
        assert_eq!(playback.output_diagnostics(), OutputDiagnostics::default());
        assert_eq!(playback.last_output_failure_diagnostics(), observed);
        playback.stop().unwrap();
        assert_eq!(
            playback.last_output_failure_diagnostics(),
            OutputDiagnostics::default()
        );
    }

    #[test]
    fn output_selection_cannot_displace_a_live_or_corked_session() {
        let output = Harness::default();
        let trace = output.trace.clone();
        let mut playback = Playback::new(
            Box::new(output),
            PlaybackOptions {
                device: Some("old".into()),
                pause_release: Duration::from_secs(60),
                ..PlaybackOptions::default()
            },
        );
        let source = || {
            Box::new(Synthetic {
                pos: 1,
                trace: trace.clone(),
            })
        };
        let range = TrackRange::new(1, Some(41)).unwrap();
        let refused = |result| {
            assert!(matches!(
                result,
                Err(PlaybackError::Output(OutputError::Busy(_)))
            ));
        };
        playback.play(EntryId(1), source(), range).unwrap();
        // Buffering is already an owned session.
        refused(playback.change_device(Some("new".into())));
        playback.poll().unwrap();
        let playing = playback.poll().unwrap();
        assert_eq!(playing.absolute_frames, 8);
        let original_wire = playback.negotiated_format();
        refused(playback.change_device(Some("new".into())));
        refused(playback.change_device(Some("missing".into())));
        refused(playback.change_device(None));
        playback.change_device(Some("old".into())).unwrap();
        assert_eq!(playback.current, playing);
        assert_eq!(playback.negotiated_format(), original_wire);
        playback.pause().unwrap();
        refused(playback.change_device(Some("new".into())));
        assert_eq!(playback.poll().unwrap().absolute_frames, 8);
        assert_eq!(playback.negotiated_format(), original_wire);
        playback.resume().unwrap();
        assert_eq!(playback.poll().unwrap().absolute_frames, 15);
        wait_eof(&mut playback);
        {
            let old = trace.lock().unwrap();
            assert_eq!(old.devices, [Some("old".into())]);
            assert_eq!(old.opens, 1);
            assert!(old.seeks.is_empty());
            assert_eq!(old.wire, expected(1, 41));
        }
        playback.stop().unwrap();
        playback.change_device(Some("new".into())).unwrap();
        assert_eq!(trace.lock().unwrap().opens, 1);
        playback.play(EntryId(1), source(), range).unwrap();
        wait_eof(&mut playback);
        assert_eq!(
            trace.lock().unwrap().devices,
            [Some("old".into()), Some("new".into())]
        );
    }

    #[test]
    fn released_pause_keeps_its_endpoint_until_explicit_stop() {
        let output = Harness::default();
        let trace = output.trace.clone();
        let mut playback = Playback::new(
            Box::new(output),
            PlaybackOptions {
                device: Some("old".into()),
                pause_release: Duration::ZERO,
                ..PlaybackOptions::default()
            },
        );
        playback
            .play(
                EntryId(1),
                Box::new(Synthetic {
                    pos: 1,
                    trace: trace.clone(),
                }),
                TrackRange::new(1, Some(41)).unwrap(),
            )
            .unwrap();
        playback.poll().unwrap();
        let played = playback.poll().unwrap();
        playback.pause().unwrap();
        playback.poll().unwrap();
        assert_eq!(playback.negotiated_format(), None);
        assert!(matches!(
            playback.change_device(Some("new".into())),
            Err(PlaybackError::Output(OutputError::Busy(_)))
        ));
        assert_eq!(
            playback.poll().unwrap().absolute_frames,
            played.absolute_frames
        );
        assert_eq!(trace.lock().unwrap().devices, [Some("old".into())]);
        playback.resume().unwrap();
        wait_eof(&mut playback);
        let old = trace.lock().unwrap();
        assert_eq!(old.devices, [Some("old".into()), Some("old".into())]);
        assert_eq!(old.seeks, [played.absolute_frames]);
        assert_eq!(old.wire, expected(played.absolute_frames as i32, 41));
    }

    fn session_with_pregap(
        gap_frames: u64,
        pause_release: Duration,
    ) -> (Playback, Arc<Mutex<Trace>>) {
        let sink = Harness {
            quantum_frames: Some(10),
            ..Harness::default()
        };
        let trace = sink.trace.clone();
        let mut player = Playback::new(
            Box::new(sink),
            PlaybackOptions {
                pause_release,
                ..PlaybackOptions::default()
            },
        );
        player
            .play_segments(
                Box::new(Synthetic {
                    pos: 1,
                    trace: trace.clone(),
                }),
                &[
                    PlaybackSegment {
                        entry: EntryId(1),
                        range: TrackRange::new(1, Some(21)).unwrap(),
                        pregap_frames: 0,
                    },
                    PlaybackSegment {
                        entry: EntryId(2),
                        range: TrackRange::new(21, Some(41)).unwrap(),
                        pregap_frames: gap_frames,
                    },
                ],
            )
            .unwrap();
        (player, trace)
    }

    #[test]
    fn released_pause_preserves_the_remaining_authored_pregap() {
        let (mut player, trace) = session_with_pregap(1764, Duration::ZERO);
        player.poll().unwrap();
        for _ in 0..12 {
            player.poll().unwrap();
        }
        let before = player.current;
        assert_eq!(
            (before.entry, before.absolute_frames),
            (Some(EntryId(2)), 21)
        );
        {
            let trace = trace.lock().unwrap();
            assert_eq!(trace.wire.len(), 120 * 4);
            assert_eq!(trace.wire[..80], expected(1, 21));
            assert_eq!(trace.wire[80..], [0; 100 * 4]);
        }
        player.pause().unwrap();
        player.poll().unwrap();
        assert_eq!(player.negotiated_format(), None);
        player.resume().unwrap();
        let after = player.poll().unwrap();
        assert_ne!(before.epoch, after.epoch);
        assert_eq!((after.absolute_frames, after.position_frames), (21, 0));
        wait_eof(&mut player);
        let trace = trace.lock().unwrap();
        assert_eq!(trace.opens, 2);
        assert_eq!(trace.wire.len(), (1664 + 20) * 4, "remaining PREGAP frames");
        assert!(trace.wire[..1664 * 4].iter().all(|&b| b == 0));
        assert_eq!(trace.wire[1664 * 4..], expected(21, 41));
    }

    #[test]
    fn corked_pause_keeps_the_same_pregap_queue_and_epoch() {
        let (mut player, trace) = session_with_pregap(60, Duration::from_secs(60));
        player.poll().unwrap();
        for _ in 0..4 {
            player.poll().unwrap();
        }
        let before = player.current;
        player.pause().unwrap();
        assert_eq!(player.poll().unwrap().absolute_frames, 21);
        assert!(player.negotiated_format().is_some());
        player.resume().unwrap();
        assert_eq!(player.poll().unwrap().epoch, before.epoch);
        wait_eof(&mut player);
        let trace = trace.lock().unwrap();
        assert_eq!(trace.opens, 1);
        assert!(trace.seeks.is_empty());
        assert_eq!(trace.wire.len(), (20 + 60 + 20) * 4);
        assert_eq!(trace.wire[..80], expected(1, 21));
        assert_eq!(trace.wire[80..(20 + 60) * 4], [0; 60 * 4]);
        assert_eq!(trace.wire[(20 + 60) * 4..], expected(21, 41));
    }

    #[test]
    fn repeated_releases_only_restore_the_current_pregap_remainder() {
        let (mut player, trace) = session_with_pregap(60, Duration::ZERO);
        player.poll().unwrap();
        for _ in 0..4 {
            player.poll().unwrap();
        }
        player.pause().unwrap();
        player.poll().unwrap();
        player.resume().unwrap();
        player.poll().unwrap();
        player.poll().unwrap();
        assert_eq!(trace.lock().unwrap().wire, [0; 10 * 4]);
        player.pause().unwrap();
        player.poll().unwrap();
        player.resume().unwrap();
        wait_eof(&mut player);
        let trace = trace.lock().unwrap();
        assert_eq!(trace.opens, 3);
        assert_eq!(trace.wire.len(), (30 + 20) * 4);
        assert_eq!(trace.wire[..30 * 4], [0; 30 * 4]);
        assert_eq!(trace.wire[30 * 4..], expected(21, 41));
    }

    #[test]
    fn release_respects_exact_start_and_end_of_authored_pregap() {
        for (elapsed, remaining) in [(0, 60), (60, 0)] {
            let (mut player, trace) = session_with_pregap(60, Duration::ZERO);
            player.poll().unwrap();
            for _ in 0..(20 + elapsed) / 10 {
                player.poll().unwrap();
            }
            assert_eq!(player.current.absolute_frames, 21);
            player.pause().unwrap();
            player.poll().unwrap();
            player.resume().unwrap();
            wait_eof(&mut player);
            let trace = trace.lock().unwrap();
            assert_eq!(trace.wire.len(), (remaining + 20) * 4);
            assert!(trace.wire[..remaining * 4].iter().all(|&byte| byte == 0));
            assert_eq!(trace.wire[remaining * 4..], expected(21, 41));
        }
    }

    #[test]
    fn release_before_a_first_pregap_was_staged_preserves_it_in_full() {
        let sink = Harness::default();
        let trace = sink.trace.clone();
        let mut player = Playback::new(Box::new(sink), PlaybackOptions::default());
        player
            .play_segments(
                Box::new(Synthetic {
                    pos: 1,
                    trace: trace.clone(),
                }),
                &[PlaybackSegment {
                    entry: EntryId(2),
                    range: TrackRange::new(1, Some(21)).unwrap(),
                    pregap_frames: 60,
                }],
            )
            .unwrap();
        player.pause().unwrap();
        assert_eq!(player.negotiated_format(), None);
        player.resume().unwrap();
        wait_eof(&mut player);
        let trace = trace.lock().unwrap();
        assert_eq!(trace.wire.len(), (60 + 20) * 4);
        assert_eq!(trace.wire[..60 * 4], [0; 60 * 4]);
        assert_eq!(trace.wire[60 * 4..], expected(1, 21));
    }

    #[test]
    fn explicit_seek_and_stop_discard_an_old_pause_pregap_checkpoint() {
        for stop in [false, true] {
            let (mut player, trace) = session_with_pregap(60, Duration::ZERO);
            player.poll().unwrap();
            for _ in 0..4 {
                player.poll().unwrap();
            }
            player.pause().unwrap();
            player.poll().unwrap();
            if stop {
                player.stop().unwrap();
                player
                    .play(
                        EntryId(2),
                        Box::new(Synthetic {
                            pos: 21,
                            trace: trace.clone(),
                        }),
                        TrackRange::new(21, Some(41)).unwrap(),
                    )
                    .unwrap();
            } else {
                player.seek(21).unwrap();
                player.resume().unwrap();
            }
            wait_eof(&mut player);
            assert_eq!(trace.lock().unwrap().wire, expected(21, 41));
        }
    }

    #[test]
    fn release_pause_and_seek_discard_old_epoch_samples() {
        let sink = Harness::default();
        let trace = sink.trace.clone();
        let mut playback = Playback::new(
            Box::new(sink),
            PlaybackOptions {
                pause_release: Duration::ZERO,
                ..PlaybackOptions::default()
            },
        );
        playback
            .play(
                EntryId(9),
                Box::new(Synthetic {
                    pos: 0,
                    trace: trace.clone(),
                }),
                TrackRange::new(0, Some(41)).unwrap(),
            )
            .unwrap();
        let wire = playback.negotiated_format().unwrap();
        let epoch = playback.poll().unwrap().epoch;
        assert_eq!(playback.poll().unwrap().absolute_frames, 7);
        playback.pause().unwrap();
        assert_eq!(playback.negotiated_format(), Some(wire));
        assert_eq!(playback.poll().unwrap().status, PlaybackStatus::Paused);
        assert_eq!(playback.negotiated_format(), None);
        playback.seek(13).unwrap();
        assert_eq!(playback.negotiated_format(), None);
        playback.resume().unwrap();
        assert_eq!(playback.negotiated_format(), Some(wire));
        wait_eof(&mut playback);
        assert_eq!(playback.negotiated_format(), None);
        assert_ne!(epoch, playback.poll().unwrap().epoch);
        assert_eq!(trace.lock().unwrap().wire, expected(13, 41));
    }
}
