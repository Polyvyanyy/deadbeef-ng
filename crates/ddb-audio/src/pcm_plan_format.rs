//! Local format request for one new ordinary PCM playback plan.

use crate::{PcmPrecision, PcmPrecisionPolicy, PcmRatePolicy};
use std::io;

/// An atomically validated sample-rate and forced integer-depth request.
/// It replaces those two defaults for one new PCM plan only. The independent
/// widening settings are retained and apply when the forced depth is absent.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PcmPlanFormat {
    rate: PcmRatePolicy,
    forced_precision: Option<PcmPrecision>,
}

impl PcmPlanFormat {
    pub fn new(rate: PcmRatePolicy, forced_precision: Option<PcmPrecision>) -> io::Result<Self> {
        rate.validate()?;
        Ok(Self {
            rate,
            forced_precision,
        })
    }

    pub(crate) fn rate(self) -> PcmRatePolicy {
        self.rate
    }

    pub(crate) fn precision_on(self, baseline: PcmPrecisionPolicy) -> PcmPrecisionPolicy {
        PcmPrecisionPolicy {
            override_precision: self.forced_precision,
            ..baseline
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_plugin_api::Encoding;

    #[test]
    fn plan_format_validation_and_depth_do_not_change_independent_widening() {
        assert_eq!(
            PcmPlanFormat::new(PcmRatePolicy::Fixed(7_999), Some(PcmPrecision::S32))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        let baseline = PcmPrecisionPolicy {
            widen_8_to_16: true,
            widen_16_to_24: true,
            override_precision: Some(PcmPrecision::S32),
        };
        let clear = PcmPlanFormat::default().precision_on(baseline);
        assert_eq!(
            clear.explicit_target(Encoding::S32 { valid_bits: 8 }),
            Some(PcmPrecision::S24)
        );
        assert_eq!(
            baseline.explicit_target(Encoding::S32 { valid_bits: 8 }),
            Some(PcmPrecision::S32)
        );
    }
}
