//! The requested application-side output clock for ordinary PCM.
use std::io;

/// A PCM output-rate request, not an observed hardware/graph clock.
///
/// The decoder's presentation clock and seek positions do not change.
/// Strict bit-perfect PCM and raw native DSD/DoP do not use this policy.
/// A DSD-to-PCM decoder provides an ordinary PCM presentation rate.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PcmRatePolicy {
    /// Leave the decoded presentation rate unchanged.
    #[default]
    Original,
    Fixed(u32),
    /// c371-compatible family selection. Test the 48 kHz family first,
    /// then 44.1 kHz, and use the configured fallback for all other rates.
    Family {
        fallback_hz: u32,
        hz_44100_family: u32,
        hz_48000_family: u32,
    },
}

impl PcmRatePolicy {
    /// Validate every requested target before storing the policy. The actual
    /// backend may still deny a valid target; no source-rate fallback is implied.
    pub fn validate(self) -> io::Result<()> {
        let target = |rate| (8_000..=768_000).contains(&rate);
        let valid = match self {
            Self::Original => true,
            Self::Fixed(rate) => target(rate),
            Self::Family {
                fallback_hz,
                hz_44100_family,
                hz_48000_family,
            } => target(fallback_hz) && target(hz_44100_family) && target(hz_48000_family),
        };
        if valid {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid PCM output sample rate (expected 8000–768000 Hz)",
            ))
        }
    }

    pub(crate) fn target_hz(self, presentation_hz: u32) -> u32 {
        match self {
            Self::Original => presentation_hz,
            Self::Fixed(rate) => rate,
            Self::Family {
                fallback_hz,
                hz_44100_family,
                hz_48000_family,
            } => {
                if presentation_hz % 48_000 == 0 {
                    hz_48000_family
                } else if presentation_hz % 44_100 == 0 {
                    hz_44100_family
                } else {
                    fallback_hz
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_family_precedence_and_fallback_are_exact() {
        let family = PcmRatePolicy::Family {
            fallback_hz: 64_000,
            hz_44100_family: 88_200,
            hz_48000_family: 192_000,
        };
        for (presentation, expected) in [
            (44_100, 88_200),
            (176_400, 88_200),
            (48_000, 192_000),
            (384_000, 192_000),
            (32_000, 64_000),
            (22_050, 64_000),
            (7_056_000, 192_000), // divisible by both families
        ] {
            assert_eq!(family.target_hz(presentation), expected);
        }
        assert_eq!(PcmRatePolicy::Original.target_hz(44_100), 44_100);
        assert_eq!(PcmRatePolicy::Fixed(96_000).target_hz(44_100), 96_000);
    }

    #[test]
    fn all_targets_are_validated_even_when_not_currently_selected() {
        assert!(PcmRatePolicy::Fixed(8_000).validate().is_ok());
        assert!(PcmRatePolicy::Fixed(768_000).validate().is_ok());
        for (fallback_hz, hz_44100_family, hz_48000_family) in [
            (7_999, 44_100, 48_000),
            (48_000, 768_001, 48_000),
            (48_000, 44_100, 0),
        ] {
            assert_eq!(
                PcmRatePolicy::Family {
                    fallback_hz,
                    hz_44100_family,
                    hz_48000_family,
                }
                .validate()
                .unwrap_err()
                .kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }
}
