//! Ordered optional effects between the pinned graphic EQ and the timed stages.
use ddb_dsp::{Bs2bPreset, FirImpulse, PeqPreset};
use ddb_plugin_api::WireFormat;
use std::io;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmStageKind {
    ParametricEq,
    Fir,
    Bs2b,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PcmStageSpec {
    ParametricEq(PeqPreset),
    Fir(FirImpulse),
    Bs2b(Bs2bPreset),
}

impl PcmStageSpec {
    pub fn kind(&self) -> PcmStageKind {
        match self {
            Self::ParametricEq(_) => PcmStageKind::ParametricEq,
            Self::Fir(_) => PcmStageKind::Fir,
            Self::Bs2b(_) => PcmStageKind::Bs2b,
        }
    }
}

const DEFAULT_ORDER: [PcmStageKind; 3] = [
    PcmStageKind::ParametricEq,
    PcmStageKind::Fir,
    PcmStageKind::Bs2b,
];

#[derive(Clone, Copy)]
pub(crate) struct PostEqOrder(pub(crate) [PcmStageKind; 3]);

impl Default for PostEqOrder {
    fn default() -> Self {
        Self(DEFAULT_ORDER)
    }
}

/// A validated set of up to three typed stages, one of each kind. Omitted
/// kinds are disabled. The pinned SuperEQ and all rate/timing stages are
/// outside this chain.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PcmPostEqChain(Vec<PcmStageSpec>);

impl PcmPostEqChain {
    pub fn new(stages: Vec<PcmStageSpec>) -> io::Result<Self> {
        if stages.len() > DEFAULT_ORDER.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "at most three post-EQ stages are supported",
            ));
        }
        for (index, stage) in stages.iter().enumerate() {
            if stages[..index]
                .iter()
                .any(|prior| prior.kind() == stage.kind())
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "a post-EQ stage may appear only once",
                ));
            }
            if let PcmStageSpec::ParametricEq(preset) = stage {
                preset.validate()?;
            }
        }
        Ok(Self(stages))
    }

    pub fn stages(&self) -> &[PcmStageSpec] {
        &self.0
    }

    pub fn into_stages(self) -> Vec<PcmStageSpec> {
        self.0
    }

    pub(crate) fn order(&self) -> PostEqOrder {
        // Internally keep one slot for each kind. Absent stages do not run;
        // the appended slots let existing individual setters still add a
        // stage deterministically without reshuffling previously listed ones.
        let mut order = DEFAULT_ORDER;
        let listed = self.0.iter().map(PcmStageSpec::kind);
        let missing = DEFAULT_ORDER
            .into_iter()
            .filter(|kind| !self.0.iter().any(|stage| stage.kind() == *kind));
        for (slot, kind) in order.iter_mut().zip(listed.chain(missing)) {
            *slot = kind;
        }
        PostEqOrder(order)
    }
}

/// Actual post-EQ order for one ordinary PCM transport epoch, rather than a
/// saved configuration. Arrays are compact, followed by trailing `None`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PcmPostEqSnapshot {
    pub epoch: u64,
    pub wire: WireFormat,
    pub prepared: [Option<PcmStageKind>; 3],
    /// Same order, once media frames (not just transport silence) have reached
    /// the output callback. This says nothing about downstream processing.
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

        let too_many = PcmPostEqChain::new(vec![Bs2b(Bs2bPreset::Default); 4]);
        assert!(too_many.is_err());

        let bad_peq = PeqPreset {
            preamp_db: f64::NAN,
            bands: Vec::new(),
        };
        assert!(PcmPostEqChain::new(vec![ParametricEq(bad_peq)]).is_err());
        assert_eq!(PcmPostEqChain::default().order().0, DEFAULT_ORDER);
    }
}
