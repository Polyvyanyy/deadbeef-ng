use rustfft::{num_complex::Complex32, Fft, FftPlanner};
use std::{f32::consts::TAU, io, sync::Arc};

/// Fixed-size windowed spectrum. Feeding samples can use a dedicated analysis
/// thread: neither the UI frame clock nor FFT execution drives the output.
pub struct Spectrum {
    fft: Arc<dyn Fft<f32>>,
    buffer: Vec<Complex32>,
    scratch: Vec<Complex32>,
    window: Vec<f32>,
    scale: f32,
}

impl Spectrum {
    pub fn new(size: usize) -> io::Result<Self> {
        if !(32..=65_536).contains(&size) || !size.is_power_of_two() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid analysis window",
            ));
        }
        let mut planner = FftPlanner::new();
        let fft = planner.plan_fft_forward(size);
        let window: Vec<_> = (0..size)
            .map(|n| 0.5 - 0.5 * (TAU * n as f32 / size as f32).cos())
            .collect();
        let scale = 2.0 / window.iter().sum::<f32>();
        Ok(Self {
            scratch: vec![Complex32::default(); fft.get_inplace_scratch_len()],
            fft,
            buffer: vec![Complex32::default(); size],
            window,
            scale,
        })
    }

    pub fn size(&self) -> usize {
        self.buffer.len()
    }

    /// Takes a mono window and emits one-sided amplitude bins including DC
    /// and Nyquist. Short inputs are zero-padded, and short output is allowed.
    pub fn analyze(&mut self, samples: &[f32], bins: &mut [f32]) -> usize {
        for (i, (bin, win)) in self.buffer.iter_mut().zip(&self.window).enumerate() {
            let sample = samples
                .get(i)
                .copied()
                .filter(|s| s.is_finite())
                .unwrap_or_default();
            *bin = Complex32::new(sample * win, 0.0);
        }
        self.fft
            .process_with_scratch(&mut self.buffer, &mut self.scratch);
        let nyquist = self.buffer.len() / 2;
        let count = bins.len().min(nyquist + 1);
        for (i, (value, computed)) in bins.iter_mut().zip(&self.buffer).take(count).enumerate() {
            let edge = if i == 0 || i == nyquist { 0.5 } else { 1.0 };
            *value = computed.norm() * self.scale * edge;
        }
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fft_finds_known_tone_and_resets_short_window() {
        let mut spectrum = Spectrum::new(1024).unwrap();
        let x: Vec<_> = (0..1024)
            .map(|i| (TAU * i as f32 * 23.0 / 1024.0).sin())
            .collect();
        let mut bins = [0.0; 513];
        assert_eq!(spectrum.analyze(&x, &mut bins), 513);
        assert!((bins[23] - 1.0).abs() < 1e-4);
        spectrum.analyze(&[], &mut bins);
        assert!(bins.iter().all(|&b| b == 0.0));
    }
}
