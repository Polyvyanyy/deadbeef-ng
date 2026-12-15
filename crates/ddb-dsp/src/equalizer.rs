use ddb_plugin_api::{Dsp, Encoding, Format};
use rustfft::{num_complex::Complex64, Fft, FftPlanner};
use std::{f64::consts::PI, io, sync::Arc};

pub const EQ_BANDS_HZ: [u32; 18] = [
    55, 77, 110, 156, 220, 311, 440, 622, 880, 1200, 1800, 2500, 3500, 5000, 7000, 10_000, 14_000,
    20_000,
];

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EqPreset {
    pub bands_db: [f64; 18],
    pub preamp_db: f64,
}

impl EqPreset {
    /// Read eighteen gains and, for the native text preset, a final preamp.
    pub fn from_text(input: &str) -> io::Result<Self> {
        let mut values = input.split_whitespace();
        let mut preset = Self::default();
        for band in &mut preset.bands_db {
            *band = Self::gain(values.next())?;
        }
        if let Some(preamp) = values.next() {
            preset.preamp_db = Self::gain(Some(preamp))?;
        }
        if values.next().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "too many equalizer gains",
            ));
        }
        Ok(preset)
    }

    fn gain(text: Option<&str>) -> io::Result<f64> {
        text.and_then(|v| v.parse().ok())
            .filter(|v| (-60.0..=24.0).contains(v))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid equalizer gain"))
    }

    pub fn to_text(self) -> String {
        self.bands_db
            .into_iter()
            .chain(std::iter::once(self.preamp_db))
            .map(|gain| format!("{gain}\n"))
            .collect()
    }
}

fn cutoff_kernel(frequency: f64, time: f64, rate: f64) -> f64 {
    if time == 0.0 {
        2.0 * frequency / rate
    } else {
        (2.0 * PI * frequency / rate * time).sin() / (PI * time)
    }
}

fn i0(value: f64) -> f64 {
    let mut term = 1.0;
    let mut result = term;
    for k in 1..=24 {
        term *= (value * value * 0.25) / f64::from(k * k);
        result += term;
        if term < 1e-14 * result {
            break;
        }
    }
    result
}

fn build_kernel(rate: u32, preset: EqPreset, taps: usize) -> Vec<f64> {
    let hz = f64::from(rate);
    let gains = preset
        .bands_db
        .map(|db| crate::db_to_linear(db + preset.preamp_db));
    let edges: Vec<_> = (0..17)
        .map(|band| 65.406392 * 2_f64.powf(f64::from(band) / 2.0))
        .collect();
    let active = edges.partition_point(|&f| f < hz * 0.5);
    let center = (taps / 2) as f64;
    let bessel = i0(9.62);
    (0..taps)
        .map(|i| {
            let x = i as f64 - center;
            let window = i0(9.62 * (1.0 - (x / center).powi(2)).max(0.0).sqrt()) / bessel;
            let impulse = if x == 0.0 { gains[active] } else { 0.0 };
            let correction: f64 = edges
                .iter()
                .take(active)
                .enumerate()
                .map(|(b, &f)| (gains[b] - gains[b + 1]) * cutoff_kernel(f, x, hz))
                .sum();
            (impulse + correction) * window
        })
        .collect()
}

const HOP: usize = 256;

struct Partition {
    input: Vec<f64>,
    pending: Vec<f64>,
    overlap: Vec<f64>,
    block: Vec<Complex64>,
    kernel: Vec<Complex64>,
    forward: Arc<dyn Fft<f64>>,
    inverse: Arc<dyn Fft<f64>>,
    scratch: Vec<Complex64>,
    channels: usize,
    at: usize,
    taps: usize,
}

impl Partition {
    fn new(channels: usize, impulse: &[f64]) -> Self {
        let taps = impulse.len();
        let nfft = (taps + HOP - 1).next_power_of_two();
        let mut planner = FftPlanner::new();
        let forward = planner.plan_fft_forward(nfft);
        let inverse = planner.plan_fft_inverse(nfft);
        let scratch_len = forward
            .get_inplace_scratch_len()
            .max(inverse.get_inplace_scratch_len());
        let mut engine = Self {
            input: vec![0.0; channels * HOP],
            pending: vec![0.0; channels * HOP],
            overlap: vec![0.0; channels * nfft],
            block: vec![Complex64::default(); nfft],
            kernel: vec![Complex64::default(); nfft],
            forward,
            inverse,
            scratch: vec![Complex64::default(); scratch_len],
            channels,
            at: 0,
            taps,
        };
        engine.set_impulse(impulse);
        engine
    }

    fn set_impulse(&mut self, impulse: &[f64]) {
        self.kernel.fill(Complex64::default());
        for (slot, tap) in self.kernel.iter_mut().zip(impulse) {
            slot.re = *tap;
        }
        self.forward
            .process_with_scratch(&mut self.kernel, &mut self.scratch);
    }

    fn filter_block(&mut self) {
        let nfft = self.block.len();
        let scale = (nfft as f64).recip();
        for channel in 0..self.channels {
            let input = &self.input[channel * HOP..(channel + 1) * HOP];
            let tail = &mut self.overlap[channel * nfft..(channel + 1) * nfft];
            self.block.fill(Complex64::default());
            for (slot, sample) in self.block.iter_mut().zip(input) {
                slot.re = *sample;
            }
            self.forward
                .process_with_scratch(&mut self.block, &mut self.scratch);
            for (bin, kernel) in self.block.iter_mut().zip(&self.kernel) {
                *bin *= *kernel;
            }
            self.inverse
                .process_with_scratch(&mut self.block, &mut self.scratch);
            for (overlap, bin) in tail.iter_mut().zip(&self.block) {
                *overlap += bin.re * scale;
            }
            self.pending[channel * HOP..(channel + 1) * HOP].copy_from_slice(&tail[..HOP]);
            tail.copy_within(HOP.., 0);
            tail[nfft - HOP..].fill(0.0);
        }
    }

    fn reset(&mut self) {
        self.at = 0;
        self.input.fill(0.0);
        self.pending.fill(0.0);
        self.overlap.fill(0.0);
    }
}

/// Windowed linear-phase graphic equalizer with the 18-band preset layout.
/// Overlap-add FFT blocks preserve filter state across arbitrary decode
/// partitions and avoid a multiply for every tap of every output sample.
pub struct SuperEq {
    preset: EqPreset,
    channels: usize,
    partition: Option<Partition>,
    rate: u32,
    keep_latency: bool,
}

impl SuperEq {
    pub fn new(preset: EqPreset) -> Self {
        Self {
            preset,
            channels: 0,
            partition: None,
            rate: 0,
            keep_latency: false,
        }
    }

    /// Keep one fixed delay for an active chain even on a flat track preset.
    pub fn keep_latency(&mut self, enabled: bool) {
        self.keep_latency = enabled;
    }

    pub fn set_preset(&mut self, preset: EqPreset) -> io::Result<()> {
        if !preset
            .bands_db
            .iter()
            .chain(std::iter::once(&preset.preamp_db))
            .all(|v| (-60.0..=24.0).contains(v))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid equalizer gains",
            ));
        }
        self.preset = preset;
        if self.rate == 0 || (!self.keep_latency && self.is_flat()) {
            self.partition = None;
        } else {
            let taps = if self.rate < 96_000 { 1023 } else { 1535 };
            let impulse = build_kernel(self.rate, preset, taps);
            if let Some(partition) = self
                .partition
                .as_mut()
                .filter(|p| p.channels == self.channels && p.taps == taps)
            {
                partition.set_impulse(&impulse);
            } else {
                self.partition = Some(Partition::new(self.channels, &impulse));
            }
        }
        Ok(())
    }

    fn is_flat(&self) -> bool {
        self.preset.bands_db.iter().all(|&v| v == 0.0) && self.preset.preamp_db == 0.0
    }

    pub fn latency_frames(&self) -> usize {
        self.partition.as_ref().map_or(0, |p| HOP + p.taps / 2)
    }
}

impl Dsp for SuperEq {
    fn prepare(&mut self, format: Format) -> io::Result<()> {
        format.validate()?;
        if format.encoding == Encoding::DsdMsb || format.channels > 32 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "equalizer requires PCM",
            ));
        }
        self.channels = usize::from(format.channels);
        self.rate = format.rate;
        self.set_preset(self.preset)?;
        self.reset();
        Ok(())
    }

    fn process(&mut self, samples: &mut [f32]) {
        let Some(p) = self.partition.as_mut() else {
            return;
        };
        for frame in samples.chunks_exact_mut(self.channels) {
            for (ch, sample) in frame.iter_mut().enumerate() {
                let i = ch * HOP + p.at;
                p.input[i] = f64::from(*sample);
                *sample = p.pending[i] as f32;
            }
            p.at += 1;
            if p.at == HOP {
                p.filter_block();
                p.at = 0;
            }
        }
    }

    fn reset(&mut self) {
        if let Some(p) = &mut self.partition {
            p.reset();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_roundtrips_and_flat_eq_is_bit_exact() {
        let mut preset = EqPreset::default();
        preset.bands_db[0] = 9.25;
        preset.preamp_db = -4.5;
        assert_eq!(EqPreset::from_text(&preset.to_text()).unwrap(), preset);
        assert!(EqPreset::from_text("0 1").is_err());
        let fmt = Format {
            rate: 48_000,
            channels: 1,
            channel_mask: 0,
            encoding: Encoding::F32,
        };
        let mut eq = SuperEq::new(EqPreset::default());
        eq.prepare(fmt).unwrap();
        let mut sample = f32::from_bits(0x3e001234);
        eq.process(std::slice::from_mut(&mut sample));
        assert_eq!(sample.to_bits(), 0x3e001234);
        eq.set_preset(EqPreset {
            preamp_db: -6.0,
            ..EqPreset::default()
        })
        .unwrap();
        let delay = eq.latency_frames();
        let mut input = vec![0.0; 2 * delay + 1];
        input[0] = 1.0;
        eq.process(&mut input);
        assert!((f64::from(input[delay]) - crate::db_to_linear(-6.0)).abs() < 1e-7);
    }
}
