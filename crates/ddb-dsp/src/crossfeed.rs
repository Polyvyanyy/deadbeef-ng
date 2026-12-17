use crate::db_to_linear;
use ddb_plugin_api::{Dsp, Encoding, Format};
use std::{f64::consts::TAU, io};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bs2bPreset {
    Default,
    ChuMoy,
    JanMeier,
}

impl Bs2bPreset {
    /// Low-pass cutoff in Hz and low-frequency interaural level difference in dB.
    pub const fn parameters(self) -> (u32, f64) {
        match self {
            Self::Default => (700, 4.5),
            Self::ChuMoy => (700, 6.0),
            Self::JanMeier => (650, 9.5),
        }
    }
}

struct Response {
    cross_pole: f64,
    direct_pole: f64,
    cross_gain: f64,
    direct_low_loss: f64,
    normalization: f64,
}

impl Response {
    fn new(cutoff: f64, feed_db: f64, rate: u32) -> Self {
        // BS2B's two first-order responses: low-pass to the opposite ear
        // and high shelf in the original ear, normalized at stereo-mono DC.
        let direct_loss_db = (18.0 - feed_db) / 6.0;
        let cross_attenuation_db = direct_loss_db + feed_db;
        let direct_dc = db_to_linear(-direct_loss_db);
        let cross_gain = db_to_linear(-cross_attenuation_db);
        let direct_low_loss = 1.0 - direct_dc;
        let direct_cutoff =
            cutoff * 2_f64.powf((-cross_attenuation_db - 20.0 * direct_low_loss.log10()) / 12.0);
        let pole = |hz: f64| (-TAU * hz / f64::from(rate)).exp();
        Self {
            cross_pole: pole(cutoff),
            direct_pole: pole(direct_cutoff),
            cross_gain,
            direct_low_loss,
            normalization: 1.0 / (direct_dc + cross_gain),
        }
    }
}

#[derive(Default)]
struct Ear {
    cross: f64,
    direct: f64,
}

impl Ear {
    fn filtered(&mut self, input: f32, response: &Response) -> (f64, f64) {
        let input = if input.is_finite() {
            f64::from(input)
        } else {
            *self = Self::default();
            0.0
        };
        self.cross = response.cross_pole * self.cross + (1.0 - response.cross_pole) * input;
        self.direct = response.direct_pole * self.direct + (1.0 - response.direct_pole) * input;
        (
            input - response.direct_low_loss * self.direct,
            response.cross_gain * self.cross,
        )
    }
}

/// Headphone crossfeed for ordinary stereo PCM only. The filters operate in
/// place with independent state for both ears and no allocations in processing.
pub struct Bs2bCrossfeed {
    cutoff: f64,
    feed_db: f64,
    response: Option<Response>,
    left: Ear,
    right: Ear,
}

impl Bs2bCrossfeed {
    pub fn new(preset: Bs2bPreset) -> Self {
        let (cutoff, feed_db) = preset.parameters();
        Self {
            cutoff: f64::from(cutoff),
            feed_db,
            response: None,
            left: Ear::default(),
            right: Ear::default(),
        }
    }

    pub fn with_parameters(cutoff: f32, feed_db: f32) -> io::Result<Self> {
        if !(200.0..=2_000.0).contains(&cutoff) || !(1.0..=15.0).contains(&feed_db) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "BS2B cutoff must be 200–2000 Hz and feed 1–15 dB",
            ));
        }
        Ok(Self {
            cutoff: f64::from(cutoff),
            feed_db: f64::from(feed_db),
            ..Self::new(Bs2bPreset::Default)
        })
    }

    pub fn supports(format: Format) -> bool {
        format.encoding != Encoding::DsdMsb
            && format.channels == 2
            && matches!(format.channel_mask, 0 | 3)
            && (8_000..=768_000).contains(&format.rate)
    }
}

impl Dsp for Bs2bCrossfeed {
    fn prepare(&mut self, format: Format) -> io::Result<()> {
        if !Self::supports(format) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "BS2B crossfeed requires stereo PCM",
            ));
        }
        self.response = Some(Response::new(self.cutoff, self.feed_db, format.rate));
        self.reset();
        Ok(())
    }

    fn process(&mut self, samples: &mut [f32]) {
        let Some(response) = &self.response else {
            return;
        };
        let bounded = |sample: f64| sample.clamp(f64::from(f32::MIN), f64::from(f32::MAX)) as f32;
        for frame in samples.chunks_exact_mut(2) {
            let (left, left_cross) = self.left.filtered(frame[0], response);
            let (right, right_cross) = self.right.filtered(frame[1], response);
            frame[0] = bounded(response.normalization * (left + right_cross));
            frame[1] = bounded(response.normalization * (right + left_cross));
        }
    }

    fn reset(&mut self) {
        self.left = Ear::default();
        self.right = Ear::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stereo() -> Format {
        Format {
            rate: 48_000,
            channels: 2,
            channel_mask: 3,
            encoding: Encoding::F32,
        }
    }

    #[test]
    fn presets_match_independent_libbs2b_impulse_measurements() {
        for (preset, expected) in [
            (
                Bs2bPreset::Default,
                [0.0789381846, 0.0032685151, -0.0019861708, 0.0029823333],
            ),
            (
                Bs2bPreset::ChuMoy,
                [0.0817953563, 0.0029231868, -0.0018190090, 0.0026672410],
            ),
            (
                Bs2bPreset::JanMeier,
                [0.0867119025, 0.0020466191, -0.0013046089, 0.0018796854],
            ),
        ] {
            let mut dsp = Bs2bCrossfeed::new(preset);
            dsp.prepare(stereo()).unwrap();
            let mut impulse = [0.1, 0.0, 0.0, 0.0];
            dsp.process(&mut impulse);
            for (sample, want) in impulse.into_iter().zip(expected) {
                assert!(
                    (f64::from(sample) - want).abs() < 2e-8,
                    "{preset:?}: {sample} != {want}"
                );
            }

            dsp.reset();
            let mut mirrored = [0.0, 0.1, 0.0, 0.0];
            dsp.process(&mut mirrored[..2]);
            dsp.process(&mut mirrored[2..]);
            assert_eq!(mirrored, [impulse[1], impulse[0], impulse[3], impulse[2]]);

            dsp.reset();
            let mut mono = [0.25; 2048];
            dsp.process(&mut mono);
            assert!((mono[2047] - 0.25).abs() < 1e-6);
        }
    }

    #[test]
    fn rejects_non_stereo_and_native_dsd_formats() {
        let mut dsp = Bs2bCrossfeed::new(Bs2bPreset::Default);
        assert!(dsp
            .prepare(Format {
                channels: 1,
                channel_mask: 4,
                ..stereo()
            })
            .is_err());
        assert!(dsp
            .prepare(Format {
                channels: 6,
                channel_mask: 0x3f,
                ..stereo()
            })
            .is_err());
        assert!(dsp
            .prepare(Format {
                rate: 2_822_400,
                encoding: Encoding::DsdMsb,
                ..stereo()
            })
            .is_err());
    }
}
