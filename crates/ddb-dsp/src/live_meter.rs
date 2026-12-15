use ddb_plugin_api::WireFormat;
use ebur128::{Channel, EbuR128, Mode};
use std::{f64::consts::FRAC_1_SQRT_2, io};

const MAX_CHANNELS: usize = 32;
const MAX_LOUDNESS_SAMPLES: u64 = 6 * 1024 * 1024;

// Two critically damped detector poles reach 99% of a steady input in
// approximately 300 ms: (1 + 6.63835) * exp(-6.63835) = 0.01.
const VU_TIME_CONSTANT: f64 = 0.3 / 6.63835;
// Mean of a full-wave rectified sine -> its RMS, before the -18 dBFS reference.
const RECTIFIED_SINE_TO_RMS: f64 = std::f64::consts::FRAC_PI_2 * FRAC_1_SQRT_2;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LiveChannelLevel {
    /// Largest absolute PCM sample since the preceding snapshot.
    pub sample_peak: f32,
    /// A 300 ms VU-style display calibrated to 0 VU at -18 dBFS RMS.
    /// Silence (no finite reading) is None.
    pub vu: Option<f32>,
}

impl LiveChannelLevel {
    /// Sample peak, not oversampled true peak. Silence has no finite dBFS.
    pub fn sample_peak_dbfs(self) -> Option<f32> {
        (self.sample_peak > 0.0).then(|| 20.0 * self.sample_peak.log10())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LiveLevels {
    /// Number of contiguous input frames since start or reset.
    pub measured_frames: u64,
    /// EBU R128 loudness over the most recent 400 ms. Unknown until a full
    /// window, for silence, or when the stream layout cannot be measured.
    pub momentary_lufs: Option<f64>,
    /// EBU R128 loudness over the most recent 3 s. This is not track
    /// integrated loudness. Very large channel/rate combinations skip it.
    pub short_term_lufs: Option<f64>,
    channels: usize,
    levels: [LiveChannelLevel; MAX_CHANNELS],
}

impl LiveLevels {
    pub fn channels(&self) -> &[LiveChannelLevel] {
        &self.levels[..self.channels]
    }
}

#[derive(Clone, Copy, Default)]
struct Detector {
    peak: f32,
    rectified: f64,
    deflection: f64,
}

struct Loudness {
    analyzer: EbuR128,
    block: u64,
    short_term: bool,
    momentary: Option<f64>,
    sampled_m: u64,
    short: Option<f64>,
    sampled_s: u64,
}

impl Loudness {
    fn new(format: WireFormat) -> io::Result<Option<Self>> {
        let Some(layout) = loudness_layout(format) else {
            return Ok(None);
        };
        // ebur128's block is the rounded number of frames in 100 ms.
        let block = (u64::from(format.rate) + 5) / 10;
        let block_samples = block * u64::from(format.channels);
        if block_samples * 4 > MAX_LOUDNESS_SAMPLES {
            return Ok(None);
        }
        let short_term = block_samples * 30 <= MAX_LOUDNESS_SAMPLES;
        let mode = if short_term { Mode::S } else { Mode::M };
        let mut analyzer = EbuR128::new(u32::from(format.channels), format.rate, mode)
            .map_err(io::Error::other)?;
        analyzer
            .set_channel_map(&layout[..usize::from(format.channels)])
            .map_err(io::Error::other)?;
        Ok(Some(Self {
            analyzer,
            block,
            short_term,
            momentary: None,
            sampled_m: 0,
            short: None,
            sampled_s: 0,
        }))
    }

    fn reset(&mut self) {
        self.analyzer.reset();
        self.momentary = None;
        self.sampled_m = 0;
        self.short = None;
        self.sampled_s = 0;
    }

    fn levels(&mut self, frames: u64) -> (Option<f64>, Option<f64>) {
        // ebur128 sums the full windows. Limit work for high rates even
        // when the UI refreshes much more frequently than these readouts.
        if frames >= self.block * 4 && frames.saturating_sub(self.sampled_m) >= self.block {
            self.momentary = self
                .analyzer
                .loudness_momentary()
                .ok()
                .filter(|v| v.is_finite());
            self.sampled_m = frames;
        }
        if self.short_term
            && frames >= self.block * 30
            && frames.saturating_sub(self.sampled_s) >= self.block * 3
        {
            self.short = self
                .analyzer
                .loudness_shortterm()
                .ok()
                .filter(|v| v.is_finite());
            self.sampled_s = frames;
        }
        (self.momentary, self.short)
    }
}

fn loudness_layout(format: WireFormat) -> Option<[Channel; MAX_CHANNELS]> {
    let mut result = [Channel::Unused; MAX_CHANNELS];
    if format.channel_mask == 0 {
        match format.channels {
            1 => result[0] = Channel::Center,
            2 => result[..2].copy_from_slice(&[Channel::Left, Channel::Right]),
            _ => return None, // Do not guess speaker weights for unknown layouts.
        }
        return Some(result);
    }
    if format.channel_mask.count_ones() != u32::from(format.channels) {
        return None;
    }
    for (index, lane) in (0..32)
        .filter(|&bit| format.channel_mask & (1 << bit) != 0)
        .enumerate()
    {
        result[index] = match lane {
            0 => Channel::Left,
            1 => Channel::Right,
            2 => Channel::Center,
            3 => Channel::Unused, // LFE is not counted in BS.1770.
            4 => Channel::Mp135,
            5 => Channel::Mm135,
            6 => Channel::MpSC,
            7 => Channel::MmSC,
            8 => Channel::Mp180,
            9 => Channel::LeftSurround,
            10 => Channel::RightSurround,
            11 => Channel::Tp000,
            12 => Channel::Up030,
            13 => Channel::Up000,
            14 => Channel::Um030,
            15 => Channel::Up135,
            16 => Channel::Up180,
            17 => Channel::Um135,
            _ => return None,
        };
    }
    Some(result)
}

/// Off-render-thread metering of actual interleaved PCM wire samples. Supply
/// contiguous frames and reset on an epoch, dropped visual window, or seek.
pub struct LiveMeter {
    channels: usize,
    frames: u64,
    vu_alpha: f64,
    detectors: [Detector; MAX_CHANNELS],
    loudness: Option<Loudness>,
}

impl LiveMeter {
    pub fn new(format: WireFormat) -> io::Result<Self> {
        let channels = usize::from(format.channels);
        if !(1..=MAX_CHANNELS).contains(&channels)
            || !(8_000..=768_000).contains(&format.rate)
            || format.is_passthrough()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "live metering needs PCM wire geometry",
            ));
        }
        Ok(Self {
            channels,
            frames: 0,
            vu_alpha: -(-1.0 / (f64::from(format.rate) * VU_TIME_CONSTANT)).exp_m1(),
            detectors: [Detector::default(); MAX_CHANNELS],
            loudness: Loudness::new(format)?,
        })
    }

    /// Feed whole frames. Nonfinite and partial samples are rejected, not
    /// replaced with silence that would corrupt measured loudness.
    pub fn push(&mut self, samples: &[f32]) -> io::Result<()> {
        if samples.len() % self.channels != 0 || samples.iter().any(|v| !v.is_finite()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid PCM meter samples",
            ));
        }
        if let Some(loudness) = &mut self.loudness {
            loudness
                .analyzer
                .add_frames_f32(samples)
                .map_err(io::Error::other)?;
        }
        let detectors = &mut self.detectors[..self.channels];
        for frame in samples.chunks_exact(self.channels) {
            for (d, &sample) in detectors.iter_mut().zip(frame) {
                let absolute = sample.abs();
                d.peak = d.peak.max(absolute);
                d.rectified += self.vu_alpha * (f64::from(absolute) - d.rectified);
                d.deflection += self.vu_alpha * (d.rectified - d.deflection);
            }
        }
        self.frames = self
            .frames
            .saturating_add((samples.len() / self.channels) as u64);
        Ok(())
    }

    /// Read live values. Clears only the sample peak accumulators.
    /// Loudness is refreshed at most at 100/300 ms sample-clock intervals.
    pub fn snapshot(&mut self) -> LiveLevels {
        let mut levels = [LiveChannelLevel::default(); MAX_CHANNELS];
        for (d, level) in self.detectors[..self.channels].iter_mut().zip(&mut levels) {
            level.sample_peak = std::mem::take(&mut d.peak);
            level.vu = (d.deflection > 0.0)
                .then(|| (20.0 * (d.deflection * RECTIFIED_SINE_TO_RMS).log10() + 18.0) as f32);
        }
        let (momentary_lufs, short_term_lufs) = self
            .loudness
            .as_mut()
            .map_or((None, None), |loudness| loudness.levels(self.frames));
        LiveLevels {
            measured_frames: self.frames,
            momentary_lufs,
            short_term_lufs,
            channels: self.channels,
            levels,
        }
    }

    pub fn reset(&mut self) {
        self.frames = 0;
        self.detectors.fill(Detector::default());
        if let Some(loudness) = &mut self.loudness {
            loudness.reset();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_plugin_api::WireEncoding;
    use std::f64::consts::TAU;

    fn wire(channels: u16, channel_mask: u32) -> WireFormat {
        WireFormat {
            rate: 48_000,
            channels,
            channel_mask,
            encoding: WireEncoding::F32Le,
        }
    }

    #[test]
    fn genuine_lufs_windows_vu_calibration_and_distinct_channel_peaks() {
        let mut meter = LiveMeter::new(wire(2, 3)).unwrap();
        let peak = 10.0_f64.powf(-18.0 / 20.0) / FRAC_1_SQRT_2;
        let samples: Vec<f32> = (0..48_000)
            .flat_map(|n| {
                let v = (peak * (TAU * n as f64 / 48.0).sin()) as f32;
                [v, -v / 2.0]
            })
            .collect();
        // 399.98 ms is not a complete R128 400 ms measurement window.
        meter.push(&samples[..38_398]).unwrap();
        assert_eq!(meter.snapshot().momentary_lufs, None);
        meter.push(&samples[38_398..]).unwrap();
        let first = meter.snapshot();
        assert_eq!(first.measured_frames, 48_000);
        assert!(first.momentary_lufs.is_some());
        assert_eq!(first.short_term_lufs, None);
        assert!((first.channels()[0].vu.unwrap()).abs() < 0.025);
        assert!((first.channels()[1].vu.unwrap() + 6.0206).abs() < 0.025);
        assert!((first.channels()[0].sample_peak_dbfs().unwrap() + 14.9897).abs() < 0.01);
        assert!((first.channels()[1].sample_peak_dbfs().unwrap() + 21.0103).abs() < 0.01);

        meter.push(&samples).unwrap();
        meter.push(&samples).unwrap();
        let full = meter.snapshot();
        // Independent FFmpeg ebur128 filter on the same 48 kHz stereo fixture.
        assert!((full.momentary_lufs.unwrap() + 17.00).abs() < 0.08);
        assert!((full.short_term_lufs.unwrap() + 17.00).abs() < 0.08);
        assert_eq!(meter.snapshot().channels()[0].sample_peak_dbfs(), None);
        meter.reset();
        let empty = meter.snapshot();
        assert_eq!(empty.measured_frames, 0);
        assert_eq!(empty.momentary_lufs, None);
        assert_eq!(empty.short_term_lufs, None);
        assert!(empty
            .channels()
            .iter()
            .all(|x| *x == LiveChannelLevel::default()));
    }

    #[test]
    fn no_guessed_multichannel_lufs_and_lfe_is_not_loudness() {
        let mut lfe = LiveMeter::new(wire(1, 1 << 3)).unwrap();
        let samples = vec![0.5; 144_000];
        lfe.push(&samples).unwrap();
        let levels = lfe.snapshot();
        assert_eq!(levels.channels()[0].sample_peak, 0.5);
        assert_eq!(levels.momentary_lufs, None);
        assert_eq!(levels.short_term_lufs, None);

        let mut unknown = LiveMeter::new(wire(3, 0)).unwrap();
        assert!(unknown.loudness.is_none());
        assert!(unknown.push(&[0.2, 0.3]).is_err());
        assert!(unknown.push(&[0.2, 0.3, f32::NAN]).is_err());
        assert_eq!(unknown.snapshot().measured_frames, 0);
        unknown.push(&[0.2, 0.3, -0.4]).unwrap();
        let levels = unknown.snapshot();
        assert_eq!(levels.channels()[2].sample_peak, 0.4);
        assert_eq!(levels.momentary_lufs, None);
        assert!(LiveMeter::new(WireFormat {
            encoding: WireEncoding::DopS32Le,
            ..wire(2, 3)
        })
        .is_err());
    }
}
