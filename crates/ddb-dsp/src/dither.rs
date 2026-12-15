use std::io;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DitherMode {
    #[default]
    Off,
    Tpdf,
    NoiseShaped,
}

struct Channel {
    rng: u64,
    feedback: f64,
}

impl Channel {
    fn uniform(&mut self) -> f64 {
        // SplitMix64 gives a deterministic stream whose 53 high bits form a
        // uniform sample in [0, 1). Each channel has independent state.
        self.rng = self.rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut bits = self.rng;
        bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        bits ^= bits >> 31;
        (bits >> 11) as f64 * (1.0 / 9_007_199_254_740_992.0)
    }
}

/// A deterministic integer quantizer for a *narrowing* conversion. Callers
/// retain their byte-exact paths for unchanged PCM, float output and DSD.
/// Output codes use the same signed, left-aligned i32 convention as decoders.
pub struct IntegerDither {
    mode: DitherMode,
    bits: u8,
    scale: f64,
    seed: u64,
    channels: Vec<Channel>,
}

impl IntegerDither {
    pub fn new(mode: DitherMode, target_bits: u8, channels: usize, seed: u64) -> io::Result<Self> {
        if !(2..=32).contains(&target_bits) || !(1..=32).contains(&channels) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "integer dither requires 2–32 bits and 1–32 channels",
            ));
        }
        let mut dither = Self {
            mode,
            bits: target_bits,
            scale: (1_u64 << (target_bits - 1)) as f64,
            seed,
            channels: (0..channels)
                .map(|_| Channel {
                    rng: 0,
                    feedback: 0.0,
                })
                .collect(),
        };
        dither.reset();
        Ok(dither)
    }

    pub fn target_bits(&self) -> u8 {
        self.bits
    }

    /// Restart the deterministic sequence and clear each channel's feedback.
    pub fn reset(&mut self) {
        for (index, ch) in self.channels.iter_mut().enumerate() {
            ch.rng = self.seed ^ (index as u64).wrapping_mul(0xd1b5_4a32_d192_ed03);
            ch.feedback = 0.0;
        }
    }

    pub fn reseed(&mut self, seed: u64) {
        self.seed = seed;
        self.reset();
    }

    /// Quantize a normalized sample. TPDF has a two-LSB peak-to-peak span.
    /// Noise shaping adds bounded first-order error feedback. Hard overload
    /// clips at the integer rails and clears feedback rather than wrapping.
    pub fn quantize(&mut self, sample: f64, channel: usize) -> i32 {
        let state = self.channels.get_mut(channel);
        if !sample.is_finite() {
            if let Some(state) = state {
                state.feedback = 0.0;
            }
            return 0;
        }
        let lo = -self.scale;
        let hi = self.scale - 1.0;
        let sample = sample * self.scale;
        let aligned = |code: f64| ((code as i64) << (32 - self.bits)) as i32;
        if sample <= lo || sample >= hi {
            if let Some(state) = state {
                state.feedback = 0.0;
            }
            return aligned(sample.clamp(lo, hi));
        }
        let Some(state) = state.filter(|_| self.mode != DitherMode::Off) else {
            return aligned(sample.round().clamp(lo, hi));
        };
        let shape = self.mode == DitherMode::NoiseShaped;
        let biased = sample + if shape { 0.85 * state.feedback } else { 0.0 };
        let noise = state.uniform() - state.uniform();
        let rounded = (biased + noise).round();
        let code = rounded.clamp(lo, hi);
        state.feedback = if shape && code == rounded {
            (biased - code).clamp(-2.0, 2.0)
        } else {
            0.0
        };
        aligned(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triangular_dither_is_repeatable_unbiased_and_within_one_lsb_at_zero() {
        let mut quantizer = IntegerDither::new(DitherMode::Tpdf, 16, 2, 42).unwrap();
        let input: Vec<_> = (0..64).map(|_| quantizer.quantize(0.0, 0)).collect();
        quantizer.reset();
        assert_eq!(
            input,
            (0..64)
                .map(|_| quantizer.quantize(0.0, 0))
                .collect::<Vec<_>>()
        );
        assert_ne!(
            input,
            (0..64)
                .map(|_| quantizer.quantize(0.0, 1))
                .collect::<Vec<_>>()
        );
        quantizer.reset();
        let mut histogram = [0; 3];
        for _ in 0..64_000 {
            let q = quantizer.quantize(0.0, 0);
            assert_eq!(q & 0xffff, 0);
            let code = q >> 16;
            assert!((-1..=1).contains(&code));
            histogram[(code + 1) as usize] += 1;
        }
        assert!((7500_isize..=8500).contains(&histogram[0]));
        assert!((7500_isize..=8500).contains(&histogram[2]));
        assert!((histogram[0] - histogram[2]).abs() < 300);
    }

    #[test]
    fn shaped_noise_has_less_low_frequency_error_and_overload_resets_feedback() {
        fn block_energy(mode: DitherMode) -> f64 {
            let mut q = IntegerDither::new(mode, 16, 1, 81).unwrap();
            (0..1024)
                .map(|_| {
                    let total = (0..32)
                        .map(|_| (q.quantize(0.0, 0) >> 16) as f64)
                        .sum::<f64>();
                    total * total
                })
                .sum()
        }
        assert!(block_energy(DitherMode::NoiseShaped) < block_energy(DitherMode::Tpdf) * 0.25);
        let mut q = IntegerDither::new(DitherMode::NoiseShaped, 24, 1, 1).unwrap();
        assert_eq!(q.quantize(1.25, 0), 0x7fff_ff00);
        assert_eq!(q.quantize(-1.25, 0), i32::MIN);
        assert_eq!(q.quantize(f64::NAN, 0), 0);
        assert_eq!(q.channels[0].feedback, 0.0);
        assert_eq!(
            q.quantize(0.0, 0),
            IntegerDither::new(DitherMode::NoiseShaped, 24, 1, 1)
                .unwrap()
                .quantize(0.0, 0)
        );
        let mut off = IntegerDither::new(DitherMode::Off, 32, 1, 7).unwrap();
        assert_eq!(off.quantize(0.25, 0), 0x2000_0000);
        assert_eq!(off.quantize(1.0, 0), i32::MAX);
    }
}
