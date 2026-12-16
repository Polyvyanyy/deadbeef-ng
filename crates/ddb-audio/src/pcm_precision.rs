//! Explicit application-side integer precision for ordinary PCM.
use ddb_plugin_api::{Encoding, WireEncoding};

/// Supported signed, little-endian PCM transport precision. Packed 24 and
/// 24 valid bits in a 32-bit container are the same precision, not S32 PCM.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmPrecision {
    S16,
    S24,
    S32,
}

impl PcmPrecision {
    pub(crate) fn encodings(self) -> &'static [WireEncoding] {
        match self {
            Self::S16 => &[WireEncoding::S16Le],
            Self::S24 => &[WireEncoding::S24PackedLe, WireEncoding::S24Le],
            Self::S32 => &[WireEncoding::S32Le],
        }
    }
}

/// An opt-in PCM transport request, not an observation about the output
/// graph or DAC. No request preserves normal transport negotiation.
/// Strict bit-perfect PCM and native DSD/DoP bypass this policy.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PcmPrecisionPolicy {
    pub widen_8_to_16: bool,
    pub widen_16_to_24: bool,
    /// A hard override takes priority over both widening rules.
    pub override_precision: Option<PcmPrecision>,
}

impl PcmPrecisionPolicy {
    pub(crate) fn explicit_target(self, source: Encoding) -> Option<PcmPrecision> {
        if source == Encoding::DsdMsb {
            return None;
        }
        if let Some(precision) = self.override_precision {
            return Some(precision);
        }
        let Encoding::S32 { valid_bits } = source else {
            return None;
        };
        // Legacy order is consequential: both enabled means 8 -> 16 -> 24.
        let widened_to_16 = self.widen_8_to_16 && valid_bits == 8;
        if self.widen_16_to_24 && (valid_bits == 16 || widened_to_16) {
            Some(PcmPrecision::S24)
        } else if widened_to_16 {
            Some(PcmPrecision::S16)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequential_widening_uses_source_precision_and_hard_override_wins() {
        let auto = PcmPrecisionPolicy {
            widen_8_to_16: true,
            widen_16_to_24: true,
            ..Default::default()
        };
        let integer = |valid_bits| Encoding::S32 { valid_bits };
        assert_eq!(
            PcmPrecisionPolicy::default().explicit_target(integer(8)),
            None
        );
        assert_eq!(auto.explicit_target(integer(8)), Some(PcmPrecision::S24));
        assert_eq!(auto.explicit_target(integer(12)), None);
        assert_eq!(auto.explicit_target(integer(16)), Some(PcmPrecision::S24));
        assert_eq!(auto.explicit_target(integer(24)), None);
        assert_eq!(auto.explicit_target(Encoding::F32), None);
        assert_eq!(auto.explicit_target(Encoding::DsdMsb), None);

        let first = PcmPrecisionPolicy {
            widen_16_to_24: false,
            ..auto
        };
        assert_eq!(first.explicit_target(integer(8)), Some(PcmPrecision::S16));
        assert_eq!(first.explicit_target(integer(16)), None);

        let hard = PcmPrecisionPolicy {
            override_precision: Some(PcmPrecision::S32),
            ..auto
        };
        assert_eq!(hard.explicit_target(integer(8)), Some(PcmPrecision::S32));
        assert_eq!(hard.explicit_target(Encoding::F32), Some(PcmPrecision::S32));
        assert_eq!(hard.explicit_target(Encoding::DsdMsb), None);
    }
}
