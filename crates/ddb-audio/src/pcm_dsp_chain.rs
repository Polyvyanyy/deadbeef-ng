//! Ordered PCM effects before the fixed timing and output stages.
use ddb_dsp::{Bs2bPreset, FirImpulse, PeqPreset};
use ddb_plugin_api::{CrossfadeCurve, PcmRackDither, WireFormat};
use std::io;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmStageKind {
    GraphicEq,
    ParametricEq,
    Fir,
    Bs2b,
    Limiter,
    ChannelMatrix,
    Tempo,
    Resampler,
    Dither,
    Crossfade,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PcmStageSpec {
    /// Position of the existing global/per-entry SuperEQ, not a second EQ
    /// instance or a preset. Omit it from a custom chain to bypass SuperEQ.
    GraphicEq,
    ParametricEq(PeqPreset),
    Fir(FirImpulse),
    Bs2b(Bs2bPreset),
    Bs2bCustom {
        cutoff_hz: f32,
        feed_db: f32,
    },
    FirMix {
        impulse: FirImpulse,
        wet: f32,
    },
    Limiter {
        threshold_dbfs: f32,
        release_ms: f32,
    },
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

impl PcmStageSpec {
    pub fn kind(&self) -> PcmStageKind {
        match self {
            Self::GraphicEq => PcmStageKind::GraphicEq,
            Self::ParametricEq(_) => PcmStageKind::ParametricEq,
            Self::Fir(_) | Self::FirMix { .. } => PcmStageKind::Fir,
            Self::Bs2b(_) | Self::Bs2bCustom { .. } => PcmStageKind::Bs2b,
            Self::Limiter { .. } => PcmStageKind::Limiter,
            Self::ChannelMatrix { .. } => PcmStageKind::ChannelMatrix,
            Self::Tempo { .. } => PcmStageKind::Tempo,
            Self::Resampler { .. } => PcmStageKind::Resampler,
            Self::Dither(_) => PcmStageKind::Dither,
            Self::Crossfade { .. } => PcmStageKind::Crossfade,
        }
    }
}

const DEFAULT_ORDER: [PcmStageKind; 4] = [
    PcmStageKind::GraphicEq,
    PcmStageKind::ParametricEq,
    PcmStageKind::Fir,
    PcmStageKind::Bs2b,
];

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct PcmDspOrder {
    pub(crate) stages: [PcmStageKind; 4],
    pub(crate) graphic_index: Option<usize>,
}

impl Default for PcmDspOrder {
    fn default() -> Self {
        Self {
            stages: DEFAULT_ORDER,
            graphic_index: Some(0),
        }
    }
}

/// A validated PCM chain, one of each kind. An explicitly constructed chain
/// runs only its listed effects. Omitting GraphicEq bypasses both global and
/// per-entry SuperEQ without changing those saved settings.
#[derive(Clone, Debug, PartialEq)]
pub struct PcmDspChain(Vec<PcmStageSpec>, bool);

impl Default for PcmDspChain {
    fn default() -> Self {
        Self(vec![PcmStageSpec::GraphicEq], false)
    }
}

/// Compatibility input for callers that configure only the stages after the
/// legacy pinned SuperEQ. Use `PcmDspChain` for explicit placement/removal.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PcmPostEqChain(Vec<PcmStageSpec>);

impl PcmPostEqChain {
    pub fn new(stages: Vec<PcmStageSpec>) -> io::Result<Self> {
        if stages.iter().any(|stage| {
            !matches!(
                stage,
                PcmStageSpec::ParametricEq(_) | PcmStageSpec::Bs2b(_) | PcmStageSpec::Fir(_)
            )
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "extended stages and SuperEQ require the full PCM chain",
            ));
        }
        Ok(Self(PcmDspChain::new(stages)?.into_stages()))
    }

    pub fn stages(&self) -> &[PcmStageSpec] {
        &self.0
    }

    pub fn into_stages(self) -> Vec<PcmStageSpec> {
        self.0
    }
}

impl From<PcmPostEqChain> for PcmDspChain {
    fn from(chain: PcmPostEqChain) -> Self {
        let mut stages = chain.into_stages();
        stages.insert(0, PcmStageSpec::GraphicEq);
        Self(stages, false)
    }
}

impl PcmDspChain {
    pub fn new(stages: Vec<PcmStageSpec>) -> io::Result<Self> {
        if stages.len() > 10 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "at most ten PCM stage kinds are supported",
            ));
        }
        for (index, stage) in stages.iter().enumerate() {
            if stages[..index]
                .iter()
                .any(|prior| prior.kind() == stage.kind())
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "a PCM stage kind may appear only once",
                ));
            }
            if let PcmStageSpec::ParametricEq(preset) = stage {
                preset.validate()?;
            }
        }
        let full = stages.iter().any(|spec| {
            !matches!(
                spec,
                PcmStageSpec::GraphicEq
                    | PcmStageSpec::ParametricEq(_)
                    | PcmStageSpec::Fir(_)
                    | PcmStageSpec::Bs2b(_)
            )
        });
        let chain = Self(stages, full);
        if full {
            crate::PreparedPcmRack::validate(&chain)?;
        }
        Ok(chain)
    }

    /// Explicit full-rack recipe, including a recipe containing only legacy effects.
    pub fn new_full(stages: Vec<PcmStageSpec>) -> io::Result<Self> {
        let mut chain = Self::new(stages)?;
        chain.1 = true;
        crate::PreparedPcmRack::validate(&chain)?;
        Ok(chain)
    }

    pub(crate) fn is_full(&self) -> bool {
        self.1
    }

    pub(crate) fn tempo_ratio(&self) -> f64 {
        self.0
            .iter()
            .find_map(|stage| match stage {
                PcmStageSpec::Tempo {
                    tempo_percent,
                    rate_percent,
                    ..
                } => Some(f64::from(*tempo_percent) * f64::from(*rate_percent) / 10_000.0),
                _ => None,
            })
            .unwrap_or(1.0)
    }

    pub fn stages(&self) -> &[PcmStageSpec] {
        &self.0
    }

    pub fn into_stages(self) -> Vec<PcmStageSpec> {
        self.0
    }

    pub(crate) fn order(&self) -> PcmDspOrder {
        let mut order = PcmDspOrder {
            graphic_index: self
                .0
                .iter()
                .position(|stage| stage.kind() == PcmStageKind::GraphicEq),
            ..PcmDspOrder::default()
        };
        let listed = self
            .0
            .iter()
            .map(PcmStageSpec::kind)
            .filter(|kind| DEFAULT_ORDER.contains(kind));
        // The tail holds inactive effects and keeps existing individual
        // PEQ/FIR/BS2B setters deterministic if they later enable a kind.
        // An unlisted SuperEQ slot is never prepared.
        let inactive = DEFAULT_ORDER
            .into_iter()
            .filter(|&kind| !self.0.iter().any(|stage| stage.kind() == kind));
        for (slot, kind) in order.stages.iter_mut().zip(listed.chain(inactive)) {
            *slot = kind;
        }
        order
    }
}

/// Outcome of changing post-SuperEQ PCM effects without replacing the
/// timeline or resetting a retained processor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LivePcmDspUpdate {
    StaleEpoch,
    FormatMismatch,
    /// Strict PCM, Native DSD, and DoP remain unchanged.
    Bypassed,
    /// The safe live guards failed, or the prepared request has a stale
    /// rack revision. No part of the requested change was applied.
    NeedsNewPlan,
    Unchanged,
    Staged {
        /// Zero-based media frame boundary in the current transport FIFO:
        /// this many prior frames retain the old chain, including bytes
        /// already formatted but not published. Transport pre-roll and
        /// underrun padding are excluded. This is not a position on the DAC.
        first_output_frame: u64,
    },
}

/// Actual prepared and most recently submitted PCM order for an open
/// transport epoch. These can differ in both order and membership.
/// A reserved, flat GraphicEq can be present without altering amplitudes.
/// Arrays are compact and followed by trailing `None`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PcmDspSnapshot {
    pub epoch: u64,
    pub wire: WireFormat,
    pub prepared: [Option<PcmStageKind>; 4],
    pub submitted: [Option<PcmStageKind>; 4],
}

/// Actual post-EQ order for one ordinary PCM transport epoch, rather than a
/// saved configuration. Arrays are compact, followed by trailing `None`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PcmPostEqSnapshot {
    pub epoch: u64,
    pub wire: WireFormat,
    pub prepared: [Option<PcmStageKind>; 3],
    /// Order on the latest media frames observed at the output callback.
    /// Transport silence alone does not qualify. This says nothing about
    /// downstream processing.
    pub submitted: [Option<PcmStageKind>; 3],
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_chain_rejects_duplicate_and_invalid_peq_before_any_publication() {
        use PcmStageSpec::*;
        let duplicate =
            PcmPostEqChain::new(vec![Bs2b(Bs2bPreset::Default), Bs2b(Bs2bPreset::ChuMoy)]);
        assert!(duplicate.is_err());

        let too_many = PcmPostEqChain::new(vec![Bs2b(Bs2bPreset::Default); 5]);
        assert!(too_many.is_err());

        let bad_peq = PeqPreset {
            preamp_db: f64::NAN,
            bands: Vec::new(),
        };
        assert!(PcmPostEqChain::new(vec![ParametricEq(bad_peq)]).is_err());
        assert!(PcmDspChain::new(vec![GraphicEq, GraphicEq]).is_err());
        assert!(PcmPostEqChain::new(vec![GraphicEq]).is_err());
        assert_eq!(PcmDspChain::default().order().stages, DEFAULT_ORDER);
        assert_eq!(PcmDspChain::default().order().graphic_index, Some(0));
        assert_eq!(
            PcmDspChain::from(PcmPostEqChain::default())
                .order()
                .graphic_index,
            Some(0),
        );
        assert_eq!(
            PcmDspChain::new(Vec::new()).unwrap().order().graphic_index,
            None
        );
    }
}
