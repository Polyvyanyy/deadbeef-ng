use crate::SincResampler;
use std::io;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "invalid pitch or tempo")
}

struct Stretch {
    channels: usize,
    hop: usize,
    search: usize,
    speed: f64,
    input: Vec<f32>,
    base: usize,
    frames_in: usize,
    frames_out: usize,
    tail: Vec<f32>,
}

impl Stretch {
    fn new(rate: u32, channels: usize, speed: f64) -> Self {
        let hop = (rate as usize / 100).max(32);
        Self {
            channels,
            hop,
            search: hop * 3 / 4,
            speed,
            input: Vec::with_capacity(5 * hop * channels),
            base: 0,
            frames_in: 0,
            frames_out: 0,
            tail: vec![0.0; hop * channels],
        }
    }

    fn sample(&self, frame: usize, channel: usize) -> f32 {
        frame
            .checked_sub(self.base)
            .and_then(|r| self.input.get(r * self.channels + channel))
            .copied()
            .unwrap_or_default()
    }

    fn choose(&self, expected: usize) -> usize {
        let first = expected.saturating_sub(self.search).max(self.base);
        let last = expected.saturating_add(self.search);
        let mut best = expected.max(self.base);
        let mut best_score = f32::NEG_INFINITY;
        // At high sample rates decimate the correlation, then refine the
        // winning placement at full sample resolution.
        let stride = (self.hop / 192).max(1);
        let score = |offset: usize| {
            let (mut dot, mut left, mut right) = (0.0, 0.0, 0.0);
            for frame in (0..self.hop).step_by(stride) {
                for ch in 0..self.channels {
                    let a = self.tail[frame * self.channels + ch];
                    let b = self.sample(offset + frame, ch);
                    dot += a * b;
                    left += a * a;
                    right += b * b;
                }
            }
            let norm = (left * right).sqrt();
            let similarity = if norm > 1e-12 { dot / norm } else { 0.0 };
            similarity - (offset.abs_diff(expected) as f32) * 1e-6
        };
        for offset in (first..=last).step_by(stride) {
            let s = score(offset);
            if s > best_score {
                best = offset;
                best_score = s;
            }
        }
        for offset in best.saturating_sub(stride).max(first)..=best.saturating_add(stride).min(last)
        {
            let s = score(offset);
            if s > best_score {
                best = offset;
                best_score = s;
            }
        }
        best
    }

    fn push(&mut self, input: &[f32], output: &mut Vec<f32>, eof: bool) {
        self.input.extend_from_slice(input);
        self.frames_in += input.len() / self.channels;
        let target = (self.frames_in as f64 / self.speed).round() as usize;
        loop {
            let frames = target.saturating_sub(self.frames_out).min(self.hop);
            if frames == 0 || (!eof && frames < self.hop) {
                break;
            }
            let initial = self.frames_out == 0;
            let expected = (self.frames_out as f64 * self.speed).round() as usize;
            let need = expected + 2 * self.hop + if initial { 0 } else { self.search };
            if !eof && need > self.frames_in {
                break;
            }
            let chosen = if initial {
                self.base
            } else {
                self.choose(expected)
            };
            for frame in 0..frames {
                let weight = frame as f32 / (self.hop - 1) as f32;
                for ch in 0..self.channels {
                    let sample = self.sample(chosen + frame, ch);
                    let tail = self.tail[frame * self.channels + ch];
                    output.push(if initial {
                        sample
                    } else {
                        tail + (sample - tail) * weight
                    });
                }
            }
            for frame in 0..self.hop {
                for ch in 0..self.channels {
                    let value = self.sample(chosen + self.hop + frame, ch);
                    self.tail[frame * self.channels + ch] = value;
                }
            }
            self.frames_out += frames;
        }
        let next = (self.frames_out as f64 * self.speed).round() as usize;
        let forget = next.saturating_sub(self.search).min(self.frames_in);
        if forget > self.base {
            self.input.drain(..(forget - self.base) * self.channels);
            self.base = forget;
        }
    }
}

/// Windowed overlap-add time scaling plus sinc pitch shifting. Tempo changes
/// duration independently of pitch. Semitones can be fractional.
pub struct PitchTempo {
    stretch: Option<Stretch>,
    resample: Option<SincResampler>,
    stage: Vec<f32>,
    channels: usize,
    tempo: f64,
    frames_in: usize,
    frames_out: usize,
    finished: bool,
}

impl PitchTempo {
    pub fn new(rate: u32, channels: usize, tempo: f64, semitones: f64) -> io::Result<Self> {
        if !(0.5..=2.0).contains(&tempo) || !(-12.0..=12.0).contains(&semitones) {
            return Err(invalid());
        }
        Self::with_combined_controls(rate, channels, tempo, semitones)
    }

    /// Effective time/pitch ratios after combining the independent rate control.
    pub fn with_combined_controls(
        rate: u32,
        channels: usize,
        tempo: f64,
        semitones: f64,
    ) -> io::Result<Self> {
        if !(8_000..=768_000).contains(&rate)
            || !(1..=32).contains(&channels)
            || !(0.25..=4.0).contains(&tempo)
            || !(-24.0..=24.0).contains(&semitones)
        {
            return Err(invalid());
        }
        let pitch = 2_f64.powf(semitones / 12.0);
        let stretch_rate = tempo / pitch;
        let stretch =
            ((stretch_rate - 1.0).abs() > 1e-9).then(|| Stretch::new(rate, channels, stretch_rate));
        let resample = if semitones == 0.0 {
            None
        } else {
            Some(SincResampler::new(
                (96_000.0 * pitch).round() as u32,
                96_000,
                channels,
            )?)
        };
        Ok(Self {
            stretch,
            resample,
            stage: Vec::new(),
            channels,
            tempo,
            frames_in: 0,
            frames_out: 0,
            finished: false,
        })
    }

    pub fn push(&mut self, samples: &[f32], output: &mut Vec<f32>) -> io::Result<()> {
        if self.finished || samples.len() % self.channels != 0 {
            return Err(invalid());
        }
        self.frames_in += samples.len() / self.channels;
        let initial = output.len();
        self.push_stage(samples, output, false)?;
        self.frames_out += (output.len() - initial) / self.channels;
        Ok(())
    }

    fn push_stage(&mut self, samples: &[f32], output: &mut Vec<f32>, eof: bool) -> io::Result<()> {
        let stage = if let Some(stretch) = &mut self.stretch {
            self.stage.clear();
            stretch.push(samples, &mut self.stage, eof);
            &self.stage
        } else {
            samples
        };
        if let Some(resample) = &mut self.resample {
            resample.push(stage, output)?;
            if eof {
                resample.finish(output)?;
            }
        } else {
            output.extend_from_slice(stage);
        }
        Ok(())
    }

    pub fn finish(&mut self, output: &mut Vec<f32>) -> io::Result<()> {
        if self.finished {
            return Ok(());
        }
        let initial = output.len();
        self.push_stage(&[], output, true)?;
        let expected = (self.frames_in as f64 / self.tempo).round() as usize;
        // The two resampling stages round their lengths independently.
        output.resize(
            initial + expected.saturating_sub(self.frames_out) * self.channels,
            0.0,
        );
        self.finished = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_pitch_and_tempo_independently_across_block_sizes() {
        let rate = 24_000;
        let samples: Vec<_> = (0..rate)
            .map(|n| (2.0 * std::f32::consts::PI * 440.0 / rate as f32 * n as f32).sin())
            .collect();
        let run = |chunk| {
            let mut stretch = PitchTempo::new(rate, 1, 1.25, 6.5).unwrap();
            let mut out = Vec::new();
            for block in samples.chunks(chunk) {
                stretch.push(block, &mut out).unwrap();
            }
            stretch.finish(&mut out).unwrap();
            out
        };
        let flat = run(samples.len());
        assert_eq!(flat, run(93));
        assert_eq!(flat.len(), 19_200);
        let signals = &flat[2_400..16_800];
        let rising = signals
            .windows(2)
            .filter(|p| p[0] < 0.0 && p[1] >= 0.0)
            .count() as f64;
        let hz = rising * f64::from(rate) / signals.len() as f64;
        assert!((hz - 440.0 * 2_f64.powf(6.5 / 12.0)).abs() < 30.0, "{hz}");
    }
}
