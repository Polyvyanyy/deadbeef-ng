//! Linked-channel peak limiter with five milliseconds of lookahead.
use std::{collections::VecDeque, io};

pub struct PeakLimiter {
    channels: usize,
    limit: f32,
    release: f32,
    gain: f32,
    peaks: VecDeque<(usize, f32)>,
    delay: Vec<f32>,
    position: usize,
    frames_in: usize,
    frames_out: usize,
}

impl PeakLimiter {
    pub fn new(rate: u32, channels: u16, threshold_dbfs: f32, release_ms: f32) -> io::Result<Self> {
        if !(8_000..=768_000).contains(&rate)
            || !(1..=32).contains(&channels)
            || !(-60.0..=0.0).contains(&threshold_dbfs)
            || !(1.0..=5_000.0).contains(&release_ms)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid peak limiter settings",
            ));
        }
        let lookahead = (rate as usize).div_ceil(200);
        let channels = usize::from(channels);
        Ok(Self {
            channels,
            limit: 10_f32.powf(threshold_dbfs / 20.0),
            release: (-1_000.0 / (release_ms * rate as f32)).exp(),
            gain: 1.0,
            peaks: VecDeque::with_capacity(lookahead + 1),
            delay: vec![0.0; lookahead * channels],
            position: 0,
            frames_in: 0,
            frames_out: 0,
        })
    }

    fn frame(&mut self, frame: &[f32], out: &mut Vec<f32>) {
        let sequence = self.frames_in;
        self.frames_in += 1;
        let peak = frame
            .iter()
            .copied()
            .filter(|s| s.is_finite())
            .map(f32::abs)
            .fold(0.0, f32::max);
        while self.peaks.back().is_some_and(|p| p.1 <= peak) {
            self.peaks.pop_back();
        }
        self.peaks.push_back((sequence, peak));
        let delay = self.delay.len() / self.channels;
        if sequence >= delay {
            let peak = self.peaks.front().map_or(0.0, |p| p.1);
            let x = (peak / self.limit).max(1e-12).log10() * 20.0;
            // Three dB on either side of threshold, continuous slope.
            let attenuation = if x < -3.0 {
                0.0
            } else if x > 3.0 {
                x
            } else {
                (x + 3.0).powi(2) / 12.0
            };
            let target = 10_f32.powf(-attenuation / 20.0);
            self.gain = target.min(1.0 - (1.0 - self.gain) * self.release);
            for sample in &self.delay[self.position..self.position + self.channels] {
                out.push((sample * self.gain).clamp(-self.limit, self.limit));
            }
            if self.peaks.front().is_some_and(|p| p.0 == sequence - delay) {
                self.peaks.pop_front();
            }
            self.frames_out += 1;
        }
        for (slot, sample) in self.delay[self.position..self.position + self.channels]
            .iter_mut()
            .zip(frame)
        {
            *slot = if sample.is_finite() { *sample } else { 0.0 };
        }
        self.position = (self.position + self.channels) % self.delay.len();
    }

    pub fn push(&mut self, input: &[f32], out: &mut Vec<f32>) {
        for frame in input.chunks_exact(self.channels) {
            self.frame(frame, out);
        }
    }

    pub fn finish(&mut self, out: &mut Vec<f32>) {
        let frames = self.frames_in;
        let silent = [0.0; 32];
        while self.frames_out < frames {
            self.frame(&silent[..self.channels], out);
        }
        self.frames_in = self.frames_out;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linked_lookahead_keeps_duration_and_limits_across_blocks() {
        let mut limiter = PeakLimiter::new(8_000, 2, -6.0, 50.0).unwrap();
        let mut signal = vec![0.25; 202];
        signal[100] = 2.0;
        let mut output = Vec::new();
        for block in signal.chunks(14) {
            limiter.push(block, &mut output);
        }
        limiter.finish(&mut output);
        assert_eq!(output.len(), signal.len());
        assert!(output.iter().all(|sample| sample.abs() <= 0.502));
        assert!(output[101] < 0.1);
    }
}
