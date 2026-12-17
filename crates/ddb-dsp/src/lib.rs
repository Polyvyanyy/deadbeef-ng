//! PCM processing stages. Transport-encoded DSD never enters this crate.
#![forbid(unsafe_code)]

mod convolver;
mod crossfeed;
mod dither;
mod equalizer;
mod parametric;
mod resample;

pub use convolver::{FirConvolver, FirImpulse, MAX_FIR_FRAMES, MAX_IR_WAV_BYTES};
pub use crossfeed::{Bs2bCrossfeed, Bs2bPreset};
pub use dither::{DitherMode, IntegerDither};
pub use equalizer::{EqPreset, SuperEq, EQ_BANDS_HZ};
pub use parametric::{ParametricEq, PeqBand, PeqKind, PeqParseError, PeqPreset, MAX_PEQ_BANDS};
pub use resample::SincResampler;

use ddb_plugin_api::{Dsp, Encoding, Format, TagMap};
use std::io;

pub fn linear_to_db(linear: f64) -> f64 {
    20.0 * linear.log10()
}
pub fn db_to_linear(db: f64) -> f64 {
    10.0_f64.powf(db / 20.0)
}
/// Display the normalized player gain on the shared cubic volume control.
pub fn linear_to_percent(linear: f64) -> f64 {
    if linear.is_nan() {
        return 0.0;
    }
    100.0 * linear.clamp(0.0, 1.0).cbrt()
}

/// Convert a UI or CLI volume percentage to normalized player gain.
pub fn percent_to_linear(percent: f64) -> f64 {
    if percent.is_nan() {
        return 0.0;
    }
    (percent.clamp(0.0, 100.0) / 100.0).powi(3)
}

pub fn db_to_percent(db: f64) -> f64 {
    linear_to_percent(db_to_linear(db))
}

pub fn percent_to_db(percent: f64) -> f64 {
    linear_to_db(percent_to_linear(percent))
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReplayGainMode {
    #[default]
    Disabled,
    Track,
    Album,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReplayGainProcessing {
    #[default]
    Gain,
    PreventClipping,
    GainAndPreventClipping,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ReplayGain {
    pub mode: ReplayGainMode,
    pub processing: ReplayGainProcessing,
    pub preamp_db: f64,
    pub missing_preamp_db: f64,
}

/// A resolved per-entry gain and sample peak guard. This stage precedes
/// other DSP and software volume; it is not a true-peak limiter.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReplayGainAdjustment {
    factor: f64,
    prevent_clipping: bool,
}

impl Default for ReplayGainAdjustment {
    fn default() -> Self {
        Self {
            factor: 1.0,
            prevent_clipping: false,
        }
    }
}

impl ReplayGainAdjustment {
    pub fn is_identity(self) -> bool {
        self.factor == 1.0 && !self.prevent_clipping
    }

    /// Whether the resolved multiplier itself is non-unity, independently
    /// of any sample clipping guard.
    pub fn has_nonunity_gain(self) -> bool {
        self.factor != 1.0
    }

    pub fn apply(self, sample: f64) -> f64 {
        let sample = sample * self.factor;
        if self.prevent_clipping {
            if sample.is_finite() {
                sample.clamp(-1.0, 1.0)
            } else {
                0.0
            }
        } else {
            sample
        }
    }
}

impl ReplayGain {
    /// Resolve gain and peak independently. If a preferred value is absent,
    /// use the other mode's valid value rather than the untagged preamp.
    pub fn resolve(self, tags: &TagMap) -> ReplayGainAdjustment {
        if self.mode == ReplayGainMode::Disabled {
            return ReplayGainAdjustment::default();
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
        let prevent_clipping = self.processing != ReplayGainProcessing::Gain;
        let mut factor = 1.0;
        if self.processing != ReplayGainProcessing::PreventClipping {
            let gain = parse(tags, preferred.0).or_else(|| parse(tags, alternate.0));
            let preamp = |db: f64| if db.is_finite() { db } else { 0.0 };
            factor = db_to_linear(
                gain.map_or_else(
                    || preamp(self.missing_preamp_db),
                    |g| preamp(self.preamp_db) + g,
                )
                .clamp(-120.0, 48.0),
            );
        }
        if prevent_clipping {
            if let Some(peak) = parse(tags, preferred.1)
                .filter(|p| *p > 0.0)
                .or_else(|| parse(tags, alternate.1).filter(|p| *p > 0.0))
            {
                factor = factor.min(peak.recip());
            }
        }
        ReplayGainAdjustment {
            factor,
            prevent_clipping,
        }
    }

    /// The gain multiplier alone, before the optional sample peak guard.
    pub fn factor(self, tags: &TagMap) -> f64 {
        self.resolve(tags).factor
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
            processing: ReplayGainProcessing::GainAndPreventClipping,
            missing_preamp_db: -80.0,
            ..ReplayGain::default()
        };
        assert_eq!(gain.factor(&tags), 0.8);
        assert!((gain.factor(&TagMap::new()) - 0.0001).abs() < 1e-10);
    }

    #[test]
    fn clipping_only_ignores_gain_and_both_preamps() {
        let tags = TagMap::from([
            ("REPLAYGAIN_TRACK_GAIN".into(), vec!["-20 dB".into()]),
            ("REPLAYGAIN_TRACK_PEAK".into(), vec!["2".into()]),
            ("REPLAYGAIN_ALBUM_GAIN".into(), vec!["+2 dB".into()]),
            ("REPLAYGAIN_ALBUM_PEAK".into(), vec!["4".into()]),
        ]);
        let options = ReplayGain {
            mode: ReplayGainMode::Track,
            processing: ReplayGainProcessing::PreventClipping,
            preamp_db: -12.0,
            missing_preamp_db: -12.0,
        };
        assert_eq!(options.factor(&tags), 0.5);
        assert_eq!(
            ReplayGain {
                mode: ReplayGainMode::Album,
                ..options
            }
            .factor(&tags),
            0.25
        );
        assert_eq!(options.factor(&TagMap::new()), 1.0);
        assert_eq!(options.resolve(&TagMap::new()).apply(2.0), 1.0);
        assert_eq!(options.resolve(&TagMap::new()).apply(-2.0), -1.0);
        assert!(ReplayGain {
            mode: ReplayGainMode::Disabled,
            ..options
        }
        .resolve(&tags)
        .is_identity());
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

mod limiter;
pub use limiter::PeakLimiter;
mod tempo;
pub use tempo::PitchTempo;

mod spectrogram;
pub use spectrogram::{analyze_spectrogram, Spectrogram, SpectrogramOptions};

mod live_meter;
pub use live_meter::{LiveChannelLevel, LiveLevels, LiveMeter};

mod waveform;
pub use waveform::{analyze_waveform, WaveformColumn, WaveformOptions, WaveformOverview};

mod waveform_cache;
pub use waveform_cache::{analyze_waveform_cached, WaveformCacheSource};
