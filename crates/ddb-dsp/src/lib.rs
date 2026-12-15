//! PCM processing stages. Transport-encoded DSD never enters this crate.
#![forbid(unsafe_code)]

mod equalizer;
mod resample;

pub use equalizer::{EqPreset, SuperEq, EQ_BANDS_HZ};
pub use resample::SincResampler;

use ddb_plugin_api::{Dsp, Encoding, Format, TagMap};
use std::io;

pub fn linear_to_db(linear: f64) -> f64 {
    20.0 * linear.log10()
}
pub fn db_to_linear(db: f64) -> f64 {
    10.0_f64.powf(db / 20.0)
}
pub fn linear_to_percent(linear: f64) -> f64 {
    100.0 * linear.cbrt()
}
pub fn percent_to_linear(percent: f64) -> f64 {
    (percent / 100.0).powi(3)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReplayGainMode {
    #[default]
    Disabled,
    Track,
    Album,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ReplayGain {
    pub mode: ReplayGainMode,
    pub preamp_db: f64,
    pub missing_preamp_db: f64,
    pub prevent_clip: bool,
}

impl ReplayGain {
    /// Resolve gain and peak independently. If a preferred value is absent,
    /// use the other mode's valid value rather than the untagged preamp.
    pub fn factor(self, tags: &TagMap) -> f64 {
        if self.mode == ReplayGainMode::Disabled {
            return 1.0;
        }
        fn parse(tags: &TagMap, key: &str) -> Option<f64> {
            tags.iter()
                .find(|(tag, _)| tag.eq_ignore_ascii_case(key))?
                .1
                .first()?
                .split_whitespace()
                .next()?
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite())
        }
        let track = ("REPLAYGAIN_TRACK_GAIN", "REPLAYGAIN_TRACK_PEAK");
        let album = ("REPLAYGAIN_ALBUM_GAIN", "REPLAYGAIN_ALBUM_PEAK");
        let (preferred, alternate) = if self.mode == ReplayGainMode::Track {
            (track, album)
        } else {
            (album, track)
        };
        let gain = parse(tags, preferred.0).or_else(|| parse(tags, alternate.0));
        let preamp = |db: f64| if db.is_finite() { db } else { 0.0 };
        let factor = db_to_linear(
            gain.map_or_else(
                || preamp(self.missing_preamp_db),
                |g| preamp(self.preamp_db) + g,
            )
            .clamp(-120.0, 48.0),
        );
        if self.prevent_clip {
            if let Some(peak) = parse(tags, preferred.1)
                .filter(|p| *p > 0.0)
                .or_else(|| parse(tags, alternate.1).filter(|p| *p > 0.0))
            {
                return factor.min(peak.recip());
            }
        }
        factor
    }
}

#[derive(Clone, Debug)]
pub struct ChannelMatrix {
    input: usize,
    output: usize,
    coefficients: Vec<f32>,
}

impl ChannelMatrix {
    pub fn new(input: usize, output: usize, coefficients: Vec<f32>) -> io::Result<Self> {
        if !(1..=32).contains(&input)
            || !(1..=32).contains(&output)
            || coefficients.len() != input * output
            || coefficients.iter().any(|x| !x.is_finite())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid channel mapping",
            ));
        }
        Ok(Self {
            input,
            output,
            coefficients,
        })
    }

    pub fn mono_to_stereo(left: f32, right: f32) -> io::Result<Self> {
        Self::new(1, 2, vec![left, right])
    }

    pub fn stereo_to_mono(left_only: bool) -> Self {
        Self {
            input: 2,
            output: 1,
            coefficients: if left_only {
                vec![1.0, 0.0]
            } else {
                vec![0.5, 0.5]
            },
        }
    }

    /// Applies a row-major speaker map; returns complete output frames.
    pub fn process(&self, input: &[f32], output: &mut [f32]) -> usize {
        let mut frames = 0;
        for (src, dst) in input
            .chunks_exact(self.input)
            .zip(output.chunks_exact_mut(self.output))
        {
            for (value, row) in dst
                .iter_mut()
                .zip(self.coefficients.chunks_exact(self.input))
            {
                *value = src.iter().zip(row).map(|(x, gain)| x * gain).sum();
            }
            frames += 1;
        }
        frames
    }
}

pub struct Crossfeed {
    amount: f32,
    cutoff_hz: f32,
    coeff: f32,
    memory: [f32; 2],
}

impl Crossfeed {
    pub fn new(amount: f32, cutoff_hz: f32) -> io::Result<Self> {
        if !(0.0..=0.5).contains(&amount) || !(20.0..=4000.0).contains(&cutoff_hz) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid crossfeed settings",
            ));
        }
        Ok(Self {
            amount,
            cutoff_hz,
            coeff: 0.0,
            memory: [0.0; 2],
        })
    }
}

impl Dsp for Crossfeed {
    fn prepare(&mut self, format: Format) -> io::Result<()> {
        format.validate()?;
        if format.channels != 2 || format.encoding == Encoding::DsdMsb {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "crossfeed requires stereo PCM",
            ));
        }
        self.coeff = 1.0 - (-std::f32::consts::TAU * self.cutoff_hz / format.rate as f32).exp();
        self.reset();
        Ok(())
    }

    fn process(&mut self, samples: &mut [f32]) {
        for frame in samples.chunks_exact_mut(2) {
            self.memory[0] += (frame[0] - self.memory[0]) * self.coeff;
            self.memory[1] += (frame[1] - self.memory[1]) * self.coeff;
            let c = (self.memory[1] - self.memory[0]) * self.amount;
            frame[0] += c;
            frame[1] -= c;
        }
    }

    fn reset(&mut self) {
        self.memory = [0.0; 2];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaygain_falls_back_with_clipping_guard() {
        let tags = TagMap::from([
            ("REplaygain_track_gain".into(), vec!["+6.0 dB".into()]),
            ("REPLAYGAIN_TRACK_PEAK".into(), vec!["1.25".into()]),
        ]);
        let gain = ReplayGain {
            mode: ReplayGainMode::Album,
            prevent_clip: true,
            missing_preamp_db: -80.0,
            ..ReplayGain::default()
        };
        assert_eq!(gain.factor(&tags), 0.8);
        assert!((gain.factor(&TagMap::new()) - 0.0001).abs() < 1e-10);
    }

    #[test]
    fn channel_routes_and_volume_scale() {
        let mut out = [0.0; 2];
        let stereo = [0.25, -0.25, 0.5, -0.5];
        assert_eq!(
            ChannelMatrix::stereo_to_mono(false).process(&stereo, &mut out),
            2
        );
        assert_eq!(out, [0.0; 2]);
        ChannelMatrix::stereo_to_mono(true).process(&stereo, &mut out);
        assert_eq!(out, [0.25, 0.5]);
        assert!((linear_to_percent(percent_to_linear(73.0)) - 73.0).abs() < 1e-10);
    }
}

mod spectrum;
pub use spectrum::Spectrum;

mod tempo;
pub use tempo::PitchTempo;
