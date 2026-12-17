use ddb_plugin_api::{Dsp, Encoding, Format};
use rustfft::{num_complex::Complex64, Fft, FftPlanner};
use std::{io, sync::Arc};

pub const MAX_FIR_FRAMES: usize = 131_072;
pub const MAX_IR_WAV_BYTES: usize = MAX_FIR_FRAMES * 8 + 65_536;
const PARTITION: usize = 256;
const FFT_LEN: usize = PARTITION * 2;

fn bad_wav(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn bad_format(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

/// Immutable FIR coefficients, in mono or interleaved stereo. Coefficients are
/// used as supplied, not normalized, resampled, or mixed between channels.
#[derive(Clone, Debug, PartialEq)]
pub struct FirImpulse {
    rate: u32,
    channels: u16,
    samples: Arc<[f32]>,
}

impl FirImpulse {
    pub fn from_samples(rate: u32, channels: u16, samples: Vec<f32>) -> io::Result<Self> {
        if !(8_000..=192_000).contains(&rate) || !matches!(channels, 1 | 2) {
            return Err(bad_wav("FIR impulse must be mono/stereo at 8000–192000 Hz"));
        }
        let channels_usize = usize::from(channels);
        let frames = samples.len() / channels_usize;
        if samples.len() % channels_usize != 0 || frames == 0 || frames > MAX_FIR_FRAMES {
            return Err(bad_wav("invalid or unsupported FIR impulse length"));
        }
        if !samples.iter().all(|x| x.is_finite() && x.abs() <= 8.0) {
            return Err(bad_wav(
                "FIR coefficients must be finite and within [-8, 8]",
            ));
        }
        Ok(Self {
            rate,
            channels,
            samples: samples.into(),
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.rate
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    pub fn frames(&self) -> usize {
        self.samples.len() / usize::from(self.channels)
    }

    /// Read a bounded little-endian RIFF waveform containing PCM 16/24/32 or
    /// Resample the impulse off the render thread, retaining its channel layout.
    pub fn at_rate(&self, rate: u32) -> io::Result<Self> {
        if rate == self.rate {
            return Ok(self.clone());
        }
        let frames = (self.frames() as u64 * u64::from(rate)).div_ceil(u64::from(self.rate));
        if frames == 0 || frames > MAX_FIR_FRAMES as u64 {
            return Err(bad_format(
                "resampled FIR impulse exceeds the supported size",
            ));
        }
        let mut resampler = crate::SincResampler::new(self.rate, rate, usize::from(self.channels))?;
        let mut output = Vec::new();
        resampler.push(&self.samples, &mut output)?;
        resampler.finish(&mut output)?;
        let compensation = self.rate as f32 / rate as f32;
        for sample in &mut output {
            *sample *= compensation;
        }
        if output.is_empty() || output.iter().any(|sample| !sample.is_finite()) {
            return Err(bad_format("resampled FIR impulse is invalid"));
        }
        Ok(Self {
            rate,
            channels: self.channels,
            samples: output.into(),
        })
    }

    /// IEEE float32, including their mono/stereo WAVE extensible forms.
    pub fn from_wav(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() < 12
            || bytes.len() > MAX_IR_WAV_BYTES
            || &bytes[..4] != b"RIFF"
            || &bytes[8..12] != b"WAVE"
        {
            return Err(bad_wav("invalid or oversized RIFF/WAVE impulse"));
        }
        if 8_usize.checked_add(u32_at(bytes, 4) as usize) != Some(bytes.len()) {
            return Err(bad_wav("incorrect RIFF impulse length"));
        }

        let mut cursor = 12;
        let mut format = None;
        let mut data = None;
        while cursor < bytes.len() {
            let head = bytes
                .get(cursor..cursor + 8)
                .ok_or_else(|| bad_wav("truncated WAV chunk"))?;
            let size = u32_at(head, 4) as usize;
            let start = cursor + 8;
            let end = start
                .checked_add(size)
                .ok_or_else(|| bad_wav("WAV chunk size overflow"))?;
            let body = bytes
                .get(start..end)
                .ok_or_else(|| bad_wav("truncated WAV chunk data"))?;
            cursor = end
                .checked_add(size & 1)
                .filter(|&n| n <= bytes.len())
                .ok_or_else(|| bad_wav("missing WAV chunk padding"))?;
            match &head[..4] {
                b"fmt " if format.is_none() => format = Some(WavLayout::parse(body)?),
                b"data" if data.is_none() => data = Some(body),
                b"fmt " | b"data" => return Err(bad_wav("duplicate WAV fmt or data chunk")),
                _ => {}
            }
        }

        let format = format.ok_or_else(|| bad_wav("missing WAV fmt chunk"))?;
        let data = data.ok_or_else(|| bad_wav("missing WAV data chunk"))?;
        if data.is_empty()
            || data.len() % format.frame_bytes != 0
            || data.len() / format.frame_bytes > MAX_FIR_FRAMES
        {
            return Err(bad_wav("empty, misaligned or oversized WAV impulse"));
        }
        let samples = data
            .chunks_exact(format.width)
            .map(|bytes| {
                match (format.float, format.width) {
                    (true, 4) => f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
                    (false, 2) => f32::from(i16::from_le_bytes([bytes[0], bytes[1]])) / 32_768.0,
                    (false, 3) => {
                        // Sign extend packed little-endian 24-bit into a signed
                        // left-aligned 32-bit value before normalization.
                        (f64::from(i32::from_le_bytes([0, bytes[0], bytes[1], bytes[2]]))
                            / 2_147_483_648.0) as f32
                    }
                    (false, 4) => {
                        (f64::from(i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
                            / 2_147_483_648.0) as f32
                    }
                    _ => unreachable!("validated WAV sample width and encoding"),
                }
            })
            .collect();
        Self::from_samples(format.rate, format.channels, samples)
    }
}

struct WavLayout {
    float: bool,
    rate: u32,
    channels: u16,
    width: usize,
    frame_bytes: usize,
}

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

impl WavLayout {
    fn parse(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() < 16 {
            return Err(bad_wav("truncated WAV fmt chunk"));
        }
        let mut tag = u16_at(bytes, 0);
        let channels = u16_at(bytes, 2);
        let rate = u32_at(bytes, 4);
        let frame_bytes = usize::from(u16_at(bytes, 12));
        let bits = u16_at(bytes, 14);
        let mut valid_bits = bits;
        if tag == 0xfffe {
            if bytes.len() < 40
                || u16_at(bytes, 16) < 22
                || bytes.len() < 18 + usize::from(u16_at(bytes, 16))
                || bytes[28..40] != [0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]
            {
                return Err(bad_wav("invalid WAVE extensible impulse"));
            }
            tag = u16::try_from(u32_at(bytes, 24))
                .map_err(|_| bad_wav("unsupported WAVE extensible subtype"))?;
            valid_bits = u16_at(bytes, 18);
            if !matches!((channels, u32_at(bytes, 20)), (1, 0 | 4) | (2, 0 | 3)) {
                return Err(bad_wav("unsupported WAVE impulse channel layout"));
            }
        }
        let float = tag == 3;
        if !matches!(channels, 1 | 2)
            || !(8_000..=192_000).contains(&rate)
            || !matches!((tag, bits), (1, 16 | 24 | 32) | (3, 32))
            || valid_bits == 0
            || valid_bits > bits
            || (float && valid_bits != 32)
        {
            return Err(bad_wav(
                "unsupported WAV impulse encoding, rate or channels",
            ));
        }
        let width = usize::from(bits / 8);
        if frame_bytes != width * usize::from(channels)
            || u64::from(u32_at(bytes, 8)) != u64::from(rate) * frame_bytes as u64
        {
            return Err(bad_wav(
                "inconsistent WAV impulse block alignment or byte rate",
            ));
        }
        Ok(Self {
            float,
            rate,
            channels,
            width,
            frame_bytes,
        })
    }
}

struct FftWork {
    forward: Arc<dyn Fft<f64>>,
    inverse: Arc<dyn Fft<f64>>,
    scratch: Vec<Complex64>,
    sum: Vec<Complex64>,
}

impl FftWork {
    fn new() -> Self {
        let mut plan = FftPlanner::new();
        let forward = plan.plan_fft_forward(FFT_LEN);
        let inverse = plan.plan_fft_inverse(FFT_LEN);
        let scratch = vec![
            Complex64::default();
            forward
                .get_inplace_scratch_len()
                .max(inverse.get_inplace_scratch_len())
        ];
        Self {
            forward,
            inverse,
            scratch,
            sum: vec![Complex64::default(); FFT_LEN],
        }
    }
}

struct Lane {
    head: Vec<f64>,
    ring: [f64; PARTITION],
    tail: [f64; PARTITION],
    overlap: [f64; PARTITION],
    filters: Vec<Vec<Complex64>>,
    history: Vec<Vec<Complex64>>,
    next: usize,
}

impl Lane {
    fn new(taps: &[f64], work: Option<&mut FftWork>) -> Self {
        let split = taps.len().min(PARTITION);
        let filters = work.map_or_else(Vec::new, |work| {
            taps[split..]
                .chunks(PARTITION)
                .map(|taps| {
                    let mut bins = vec![Complex64::default(); FFT_LEN];
                    for (bin, &tap) in bins.iter_mut().zip(taps) {
                        bin.re = tap;
                    }
                    work.forward
                        .process_with_scratch(&mut bins, &mut work.scratch);
                    bins
                })
                .collect()
        });
        let history = vec![vec![Complex64::default(); FFT_LEN]; filters.len()];
        Self {
            head: taps[..split].to_vec(),
            ring: [0.0; PARTITION],
            tail: [0.0; PARTITION],
            overlap: [0.0; PARTITION],
            filters,
            history,
            next: 0,
        }
    }

    fn next_sample(&mut self, offset: usize, input: f32) -> f32 {
        self.ring[offset] = if input.is_finite() {
            f64::from(input)
        } else {
            0.0
        };
        let direct = self
            .head
            .iter()
            .enumerate()
            .map(|(n, tap)| tap * self.ring[(offset + PARTITION - n) % PARTITION])
            .sum::<f64>();
        (direct + self.tail[offset]).clamp(f64::from(f32::MIN), f64::from(f32::MAX)) as f32
    }

    fn next_partition(&mut self, work: &mut FftWork) {
        let count = self.filters.len();
        if count == 0 {
            return;
        }
        let index = self.next;
        let block = &mut self.history[index];
        for (bin, &sample) in block.iter_mut().zip(&self.ring) {
            *bin = Complex64::new(sample, 0.0);
        }
        block[PARTITION..].fill(Complex64::default());
        work.forward.process_with_scratch(block, &mut work.scratch);

        work.sum.fill(Complex64::default());
        for (partition, filter) in self.filters.iter().enumerate() {
            let delayed = &self.history[(index + count - partition) % count];
            for ((sum, h), x) in work.sum.iter_mut().zip(filter).zip(delayed) {
                *sum += h * x;
            }
        }
        work.inverse
            .process_with_scratch(&mut work.sum, &mut work.scratch);
        let normalization = 1.0 / FFT_LEN as f64;
        for index in 0..PARTITION {
            self.tail[index] = work.sum[index].re * normalization + self.overlap[index];
            self.overlap[index] = work.sum[index + PARTITION].re * normalization;
        }
        self.next = (index + 1) % count;
    }

    fn reset(&mut self) {
        self.ring.fill(0.0);
        self.tail.fill(0.0);
        self.overlap.fill(0.0);
        self.next = 0;
        for block in &mut self.history {
            block.fill(Complex64::default());
        }
    }
}

/// Fixed-length FIR processing. A direct head produces the earliest samples;
/// the prepared FFT tail starts one block later, adding no block delay.
/// Processing preserves the input duration: it does not append a tail at EOF.
pub struct FirConvolver {
    impulse: FirImpulse,
    lanes: Vec<Lane>,
    work: Option<FftWork>,
    offset: usize,
}

impl FirConvolver {
    pub fn new(impulse: FirImpulse) -> Self {
        Self {
            impulse,
            lanes: Vec::new(),
            work: None,
            offset: 0,
        }
    }

    pub fn validate_for_format(impulse: &FirImpulse, format: Format) -> io::Result<()> {
        format.validate()?;
        if format.encoding == Encoding::DsdMsb
            || !matches!(
                (format.channels, format.channel_mask),
                (1, 0 | 4) | (2, 0 | 3)
            )
        {
            return Err(bad_format("FIR convolution requires mono or stereo PCM"));
        }
        if impulse.rate != format.rate {
            return Err(bad_format(
                "FIR impulse rate must match the PCM presentation rate",
            ));
        }
        if impulse.channels != 1 && impulse.channels != format.channels {
            return Err(bad_format("a stereo FIR impulse requires stereo playback"));
        }
        // Keep frequency-domain work bounded even at high sample rates.
        let limit = (MAX_FIR_FRAMES as u64 * 48_000 / u64::from(format.rate))
            .min(MAX_FIR_FRAMES as u64) as usize;
        if impulse.frames() > limit {
            return Err(bad_format("FIR impulse is too long for this PCM rate"));
        }
        Ok(())
    }
}

impl Dsp for FirConvolver {
    fn prepare(&mut self, format: Format) -> io::Result<()> {
        Self::validate_for_format(&self.impulse, format)?;
        let mut work = (self.impulse.frames() > PARTITION).then(FftWork::new);
        let source_channels = usize::from(self.impulse.channels);
        self.lanes = (0..usize::from(format.channels))
            .map(|channel| {
                let filter = self
                    .impulse
                    .samples
                    .chunks_exact(source_channels)
                    .map(|frame| f64::from(frame[channel % source_channels]))
                    .collect::<Vec<_>>();
                Lane::new(&filter, work.as_mut())
            })
            .collect();
        self.work = work;
        self.offset = 0;
        Ok(())
    }

    fn process(&mut self, samples: &mut [f32]) {
        if self.lanes.is_empty() {
            return;
        }
        for frame in samples.chunks_exact_mut(self.lanes.len()) {
            for (sample, lane) in frame.iter_mut().zip(&mut self.lanes) {
                *sample = lane.next_sample(self.offset, *sample);
            }
            self.offset += 1;
            if self.offset == PARTITION {
                self.offset = 0;
                if let Some(work) = &mut self.work {
                    for lane in &mut self.lanes {
                        lane.next_partition(work);
                    }
                }
            }
        }
    }

    fn reset(&mut self) {
        self.offset = 0;
        for lane in &mut self.lanes {
            lane.reset();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav(tag: u16, bits: u16, channels: u16, data: &[u8], extra: &[u8]) -> Vec<u8> {
        fn chunk(out: &mut Vec<u8>, id: &[u8; 4], data: &[u8]) {
            out.extend_from_slice(id);
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(data);
            if data.len() % 2 == 1 {
                out.push(0);
            }
        }

        let mut fmt = Vec::new();
        let align = channels * (bits / 8);
        fmt.extend_from_slice(&tag.to_le_bytes());
        fmt.extend_from_slice(&channels.to_le_bytes());
        fmt.extend_from_slice(&48_000_u32.to_le_bytes());
        fmt.extend_from_slice(&(48_000_u32 * u32::from(align)).to_le_bytes());
        fmt.extend_from_slice(&align.to_le_bytes());
        fmt.extend_from_slice(&bits.to_le_bytes());
        fmt.extend_from_slice(extra);
        let mut wav = b"RIFF\0\0\0\0WAVE".to_vec();
        chunk(&mut wav, b"fmt ", &fmt);
        chunk(&mut wav, b"JUNK", &[7]);
        chunk(&mut wav, b"data", data);
        let size = (wav.len() - 8) as u32;
        wav[4..8].copy_from_slice(&size.to_le_bytes());
        wav
    }

    fn stereo() -> Format {
        Format {
            rate: 48_000,
            channels: 2,
            channel_mask: 3,
            encoding: Encoding::F32,
        }
    }

    #[test]
    fn parses_packed_pcm_float_and_wave_extensible_without_changing_taps() {
        let packed = wav(1, 24, 1, &[0, 0, 0x40, 0, 0, 0x80], &[]);
        let mono = FirImpulse::from_wav(&packed).unwrap();
        assert_eq!(mono.sample_rate(), 48_000);
        assert_eq!(mono.frames(), 2);
        assert_eq!(&*mono.samples, &[0.5, -1.0]);

        let f32_samples = [0.125_f32, -0.25, 0.5, 0.0];
        let f32_bytes: Vec<_> = f32_samples.into_iter().flat_map(f32::to_le_bytes).collect();
        let float = wav(3, 32, 2, &f32_bytes, &[]);
        let stereo = FirImpulse::from_wav(&float).unwrap();
        assert_eq!(stereo.channels(), 2);
        assert_eq!(&*stereo.samples, &f32_samples);

        let mut extension = Vec::new();
        extension.extend_from_slice(&22_u16.to_le_bytes());
        extension.extend_from_slice(&24_u16.to_le_bytes());
        extension.extend_from_slice(&3_u32.to_le_bytes());
        extension.extend_from_slice(&1_u32.to_le_bytes());
        extension.extend_from_slice(&[0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);
        let samples = [0_i32, 1 << 30, -(1 << 30), 1 << 29];
        let bytes: Vec<_> = samples.into_iter().flat_map(i32::to_le_bytes).collect();
        let extensible = FirImpulse::from_wav(&wav(0xfffe, 32, 2, &bytes, &extension)).unwrap();
        assert_eq!(&*extensible.samples, &[0.0, 0.5, -0.5, 0.25]);
    }

    #[test]
    fn malformed_wavs_and_unsafe_coefficients_fail_closed() {
        for broken in [
            wav(1, 8, 1, &[0], &[]),
            wav(1, 16, 2, &[0, 0], &[]),
            wav(1, 16, 1, &[], &[]),
            wav(3, 32, 1, &f32::NAN.to_le_bytes(), &[]),
            wav(3, 32, 1, &8.25_f32.to_le_bytes(), &[]),
        ] {
            assert!(FirImpulse::from_wav(&broken).is_err());
        }
        let mut truncated = wav(1, 16, 1, &[0, 0], &[]);
        truncated.pop();
        assert!(FirImpulse::from_wav(&truncated).is_err());
        assert!(FirImpulse::from_samples(48_000, 1, vec![0.0; MAX_FIR_FRAMES + 1]).is_err());
        let aligned = FirImpulse::from_samples(44_100, 1, vec![1.0]).unwrap();
        let mut dsp = FirConvolver::new(aligned);
        assert!(dsp.prepare(stereo()).is_err());
        let too_long = FirImpulse::from_samples(192_000, 1, vec![0.0; MAX_FIR_FRAMES]).unwrap();
        assert!(FirConvolver::validate_for_format(
            &too_long,
            Format {
                rate: 192_000,
                ..stereo()
            }
        )
        .is_err());
    }

    #[test]
    fn hybrid_tail_matches_direct_reference_at_partition_edges() {
        let mut taps = vec![0.0_f32; 3 * PARTITION + 4];
        for (offset, gain) in [
            (0, 0.7),
            (1, 0.04),
            (PARTITION - 1, -0.125),
            (PARTITION, 0.25),
            (PARTITION + 1, -0.2),
            (2 * PARTITION, 0.1),
            (3 * PARTITION + 3, -0.05),
        ] {
            taps[offset] = gain;
        }
        let source = (0..(6 * PARTITION))
            .flat_map(|i| {
                let raw = ((i * 127 + 37) % 65537) as f32 / 65537.0;
                [raw, -raw / 3.0]
            })
            .collect::<Vec<_>>();
        let mut reference = vec![0.0; source.len()];
        for frame in 0..(reference.len() / 2) {
            for channel in 0..2 {
                reference[2 * frame + channel] = taps
                    .iter()
                    .take(frame + 1)
                    .enumerate()
                    .map(|(k, &tap)| f64::from(tap) * f64::from(source[2 * (frame - k) + channel]))
                    .sum::<f64>() as f32;
            }
        }
        let filter = FirImpulse::from_samples(48_000, 1, taps).unwrap();
        let mut dsp = FirConvolver::new(filter);
        dsp.prepare(stereo()).unwrap();
        let mut output = source.clone();
        dsp.process(&mut output);
        for (i, (&actual, &expected)) in output.iter().zip(&reference).enumerate() {
            assert!(
                (actual - expected).abs() < 2e-7,
                "{i}: {actual} != {expected}"
            );
        }
        dsp.reset();
        let mut split = source;
        for block in split.chunks_mut(146) {
            dsp.process(block);
        }
        assert_eq!(output, split);
    }

    #[test]
    fn stereo_ir_keeps_lanes_separate_and_the_first_tap_is_immediate() {
        let ir = FirImpulse::from_samples(48_000, 2, vec![0.5, 0.0, 0.0, 0.25]).unwrap();
        let mut dsp = FirConvolver::new(ir);
        assert!(dsp
            .prepare(Format {
                channels: 1,
                channel_mask: 4,
                ..stereo()
            })
            .is_err());
        dsp.prepare(stereo()).unwrap();
        let mut signal = [1.0, -1.0, 0.0, 0.0, 1.0, 0.0];
        dsp.process(&mut signal);
        assert_eq!(signal, [0.5, 0.0, 0.0, -0.25, 0.5, 0.0]);
    }
}
