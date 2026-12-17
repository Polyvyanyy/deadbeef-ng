//! DSD presentation as delay-compensated, seekable 32-bit PCM.
use crate::Fir;
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format, TrackRange};
use std::io::{self, ErrorKind};

fn error(kind: ErrorKind, msg: &str) -> io::Error {
    io::Error::new(kind, msg)
}

/// Explicit DSD-to-PCM playback settings. Automatic playback remains
/// available through `PcmDecoder::for_playback`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PcmPlaybackOptions {
    /// DSD bits per output frame, one of 8, 16, or 32.
    pub divisor: u32,
    /// FIR design cutoff, in hertz. This is not a flat passband limit.
    pub cutoff_hz: u32,
    /// Gain before the playback headroom guard, from 0 to +6 dB.
    pub gain_db: f64,
}

impl PcmPlaybackOptions {
    pub const CUTOFF_PRESETS_HZ: [u32; 4] = [24_000, 30_000, 40_000, 50_000];

    /// Validate an explicit configuration against the source; return its
    /// exact output clock. No cutoff, divisor, or rate is substituted.
    pub fn validate(self, source: Format) -> io::Result<u32> {
        source.validate()?;
        if source.encoding != Encoding::DsdMsb || source.channels > 6 {
            return Err(error(
                ErrorKind::Unsupported,
                "DSD FIR playback requires one to six native DSD channels",
            ));
        }
        if !matches!(self.divisor, 8 | 16 | 32) || source.rate % self.divisor != 0 {
            return Err(error(
                ErrorKind::InvalidInput,
                "DSD playback requires exact 8:1, 16:1 or 32:1 decimation",
            ));
        }
        if !(0.0..=6.0).contains(&self.gain_db) {
            return Err(error(
                ErrorKind::InvalidInput,
                "DSD playback gain must be finite and between 0 and +6 dB",
            ));
        }
        let rate = source.rate / self.divisor;
        if rate > 768_000 {
            return Err(error(
                ErrorKind::Unsupported,
                "selected DSD divisor exceeds the 768 kHz playback limit",
            ));
        }
        if !(24_000..=50_000).contains(&self.cutoff_hz) {
            return Err(error(
                ErrorKind::InvalidInput,
                "DSD playback cutoff must be between 24 and 50 kHz",
            ));
        }
        if u64::from(self.cutoff_hz) * 100 >= u64::from(rate) * 48 {
            return Err(error(
                ErrorKind::InvalidInput,
                "selected DSD cutoff leaves too little transition band below PCM Nyquist",
            ));
        }
        Ok(rate)
    }
}

/// Provenance of the analysis PCM. The FIR cutoff is not the Nyquist
/// frequency; readings near or above it include the filter's attenuation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DsdAnalysis {
    pub source_bit_rate: u32,
    pub pcm_rate: u32,
    pub fir_cutoff_hz: f64,
}

/// PCM frame zero is the compensated input origin. The integer presentation
/// delay is rounded to the nearest output frame; the residual phase error is
/// at most half one PCM frame. Seeks reproduce sequential output samples,
/// because the decoder re-reads the entire finite FIR history on the same
/// source-sample lattice before emitting the requested frame.
pub struct PcmDecoder {
    source: Box<dyn Decoder>,
    fir: Fir,
    format: Format,
    divisor: u64,
    discard: u64,
    total_bits: Option<u64>,
    pos: u64,
    next: u64,
    input_bits: u64,
    exhausted: bool,
    input: Vec<u8>,
    float: Vec<f32>,
    int: Vec<i32>,
    first: u64,
    block_frames: usize,
}
impl PcmDecoder {
    /// Standard DSD64/128/256/512 play at 88.2 kHz on the ordinary PCM path.
    pub fn for_playback(source: Box<dyn Decoder>) -> io::Result<Self> {
        let rate = source.format().rate;
        let mut divisor = 8;
        while rate / divisor > 96_000 && divisor < 256 && rate % (divisor * 2) == 0 {
            divisor *= 2;
        }
        let cutoff = 30_000.0f64.min(f64::from(rate / divisor) * 0.4);
        Self::new(source, divisor, cutoff, 0.0, Encoding::F32)
    }

    /// Configure the playback FIR while preserving its source timing.
    /// Processing remains f64 until the F32 presentation. After the
    /// selected gain, amplitudes up to 0.875 full scale are unchanged;
    /// a symmetric soft knee compresses only the remaining headroom and
    /// smoothly approaches ±1. This guard is specific to explicit playback.
    pub fn for_playback_with_options(
        source: Box<dyn Decoder>,
        options: PcmPlaybackOptions,
    ) -> io::Result<Self> {
        options.validate(source.format())?;
        let mut decoder = Self::new(
            source,
            options.divisor,
            f64::from(options.cutoff_hz),
            options.gain_db,
            Encoding::F32,
        )?;
        decoder.fir.enable_playback_soft_clip();
        Ok(decoder)
    }

    /// Wideband 32-bit float presentation for offline analysis, not
    /// playback. Preserves ultrasonic components in the FIR passband and
    /// publishes the actual rate and cutoff. Map native bit ranges using
    /// `map_range` before passing the PCM to an analyzer.
    pub fn for_analysis(source: Box<dyn Decoder>) -> io::Result<(Self, DsdAnalysis)> {
        let format = source.format();
        if format.encoding != Encoding::DsdMsb {
            return Err(error(
                ErrorKind::InvalidInput,
                "DSD analysis requires native DSD",
            ));
        }
        let (pcm_rate, divisor) = [352_800, 384_000]
            .into_iter()
            .find_map(|rate| {
                let ratio = format.rate / rate;
                (format.rate % rate == 0 && matches!(ratio, 8 | 16 | 32 | 64))
                    .then_some((rate, ratio))
            })
            .ok_or_else(|| error(ErrorKind::Unsupported, "unsupported DSD analysis bit rate"))?;
        let fir_cutoff_hz = 120_000.0;
        let pcm = Self::new(source, divisor, fir_cutoff_hz, 0.0, Encoding::F32)?;
        Ok((
            pcm,
            DsdAnalysis {
                source_bit_rate: format.rate,
                pcm_rate,
                fir_cutoff_hz,
            },
        ))
    }

    pub fn new(
        source: Box<dyn Decoder>,
        divisor: u32,
        cutoff_hz: f64,
        gain_db: f64,
        encoding: Encoding,
    ) -> io::Result<Self> {
        if !matches!(encoding, Encoding::F32 | Encoding::S32 { valid_bits: 32 }) {
            return Err(error(
                ErrorKind::InvalidInput,
                "DSD conversion requires F32 or S32 PCM",
            ));
        }
        let input = source.format();
        let fir = Fir::new(input, divisor, cutoff_hz, gain_db)?;
        let ch = usize::from(input.channels);
        let format = Format {
            rate: fir.rate(),
            encoding,
            ..input
        };
        let total_bits = source.total_frames();
        let discard = ((fir.delay_bits() + 1.0) / f64::from(divisor) - 1.0)
            .round()
            .max(0.0) as u64;
        let output_capacity = (4096usize * 8).div_ceil(divisor as usize);
        let float = if format.encoding == Encoding::F32 {
            vec![0.0; output_capacity * ch]
        } else {
            Vec::new()
        };
        let int = if format.encoding == Encoding::F32 {
            Vec::new()
        } else {
            vec![0; output_capacity * ch]
        };
        if source.position() != 0 {
            return Err(error(
                ErrorKind::InvalidInput,
                "start DSD conversion at source origin",
            ));
        }
        Ok(Self {
            source,
            fir,
            format,
            divisor: u64::from(divisor),
            discard,
            total_bits,
            pos: 0,
            next: 0,
            input_bits: 0,
            exhausted: false,
            input: vec![0; 4096 * ch],
            float,
            int,
            first: 0,
            block_frames: 0,
        })
    }

    /// Convert source bit coordinates to this presentation lattice. Applying
    /// the same ceil rule to both edges preserves adjacent half-open ranges.
    pub fn map_range(&self, range: TrackRange) -> io::Result<TrackRange> {
        TrackRange::new(range.start, range.end)?;
        TrackRange::new(
            range.start.div_ceil(self.divisor),
            range.end.map(|n| n.div_ceil(self.divisor)),
        )
    }

    /// Compensated FIR delay in whole output frames.
    pub fn delay_frames(&self) -> u64 {
        self.discard
    }

    fn produce(&mut self) -> io::Result<bool> {
        self.block_frames = 0;
        self.first = self.next;
        let ch = usize::from(self.format.channels);
        let max_groups = self.input.len() / ch;
        loop {
            let groups = if self.exhausted || self.total_bits.is_some_and(|n| n == self.input_bits)
            {
                self.exhausted = true;
                let total = self
                    .total_bits
                    .unwrap_or(self.input_bits)
                    .div_ceil(self.divisor);
                let last = total.checked_add(self.discard).ok_or_else(|| {
                    error(ErrorKind::InvalidData, "DSD presentation length overflow")
                })?;
                if self.next >= last {
                    return Ok(false);
                }
                // Enough idle bits to empty the compensated presentation tail,
                // never more than one bounded conversion block.
                let groups = ((last - self.next).min(max_groups as u64) * (self.divisor / 8))
                    .min(max_groups as u64) as usize;
                self.input[..groups * ch].fill(0x69);
                groups
            } else {
                let count = self.source.read(AudioMut::Dsd(&mut self.input))?;
                if count > max_groups * 8 {
                    return Err(error(
                        ErrorKind::InvalidData,
                        "DSD decoder exceeded output capacity",
                    ));
                }
                if count == 0 {
                    if self.total_bits.is_some_and(|n| n != self.input_bits) {
                        return Err(error(
                            ErrorKind::UnexpectedEof,
                            "DSD source ended before its declared length",
                        ));
                    }
                    self.total_bits = Some(self.input_bits);
                    self.exhausted = true;
                    continue;
                }
                self.input_bits = self
                    .input_bits
                    .checked_add(count as u64)
                    .ok_or_else(|| error(ErrorKind::InvalidData, "DSD input position overflow"))?;
                if self.total_bits.is_some_and(|n| self.input_bits > n) {
                    return Err(error(
                        ErrorKind::InvalidData,
                        "DSD source exceeded its declared length",
                    ));
                }
                if count % 8 != 0 && self.total_bits == Some(self.input_bits) {
                    self.exhausted = true;
                } else if count % 8 != 0 && self.total_bits.is_none() {
                    // The Decoder contract only permits a partial group at EOF.
                    self.exhausted = true;
                    self.total_bits = Some(self.input_bits);
                } else if count % 8 != 0 {
                    return Err(error(
                        ErrorKind::InvalidData,
                        "partial DSD byte before end of source",
                    ));
                }
                count.div_ceil(8)
            };
            let dst = if self.format.encoding == Encoding::F32 {
                AudioMut::F32(&mut self.float)
            } else {
                AudioMut::S32(&mut self.int)
            };
            self.block_frames = self.fir.push(&self.input[..groups * ch], dst)?;
            self.next = self
                .next
                .checked_add(self.block_frames as u64)
                .ok_or_else(|| error(ErrorKind::InvalidData, "DSD PCM position overflow"))?;
            if self.block_frames != 0 {
                return Ok(true);
            }
        }
    }

    fn block_at(&mut self, frame: u64) -> io::Result<Option<usize>> {
        let causal = frame
            .checked_add(self.discard)
            .ok_or_else(|| error(ErrorKind::InvalidInput, "DSD PCM position overflow"))?;
        while !(self.first..self.next).contains(&causal) {
            if self.total_frames().is_some_and(|n| frame >= n) || !self.produce()? {
                return Ok(None);
            }
        }
        if self.total_frames().is_some_and(|n| frame >= n) {
            return Ok(None);
        }
        Ok(Some((causal - self.first) as usize))
    }
}
impl Decoder for PcmDecoder {
    fn source_codec(&self) -> Option<ddb_plugin_api::SourceCodec> { Some(ddb_plugin_api::SourceCodec::Dsd) }
    fn format(&self) -> Format {
        self.format
    }
    fn total_frames(&self) -> Option<u64> {
        self.total_bits.map(|n| n.div_ceil(self.divisor))
    }
    fn position(&self) -> u64 {
        self.pos
    }

    fn seek(&mut self, pos: u64) -> io::Result<()> {
        if self.total_frames().is_some_and(|n| pos > n) {
            return Err(error(
                ErrorKind::InvalidInput,
                "seek past DSD PCM presentation",
            ));
        }
        if self.pos == pos {
            return Ok(());
        }
        if self.total_frames() == Some(pos) {
            self.pos = pos;
            return Ok(());
        }
        let output = pos
            .checked_add(self.discard)
            .and_then(|n| n.checked_add(1))
            .and_then(|n| n.checked_mul(self.divisor))
            .ok_or_else(|| error(ErrorKind::InvalidInput, "DSD PCM seek overflow"))?;
        let history = (2.0 * self.fir.delay_bits()).ceil() as u64 + 1;
        let anchor = output.saturating_sub(history) / self.divisor * self.divisor;
        self.source.seek(anchor)?;
        self.fir.reset();
        self.input_bits = anchor;
        self.next = anchor / self.divisor;
        self.first = self.next;
        self.block_frames = 0;
        self.exhausted = false;
        if self.block_at(pos)?.is_none() && self.total_frames() != Some(pos) {
            return Err(error(
                ErrorKind::UnexpectedEof,
                "seek past available DSD PCM",
            ));
        }
        self.pos = pos;
        Ok(())
    }
    fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
        let ch = usize::from(self.format.channels);
        let capacity = match (&dst, self.format.encoding) {
            (AudioMut::F32(b), Encoding::F32) => b.len() / ch,
            (AudioMut::S32(b), Encoding::S32 { valid_bits: 32 }) => b.len() / ch,
            _ => {
                return Err(error(
                    ErrorKind::InvalidInput,
                    "wrong DSD PCM output buffer",
                ))
            }
        };
        if capacity == 0 {
            return Err(error(
                ErrorKind::InvalidInput,
                "no complete DSD PCM frame fits",
            ));
        }
        let Some(offset) = self.block_at(self.pos)? else {
            return Ok(0);
        };
        let n = (self.block_frames - offset).min(capacity);
        let n = self
            .total_frames()
            .map_or(n, |total| (total - self.pos).min(n as u64) as usize);
        let span = offset * ch..(offset + n) * ch;
        match dst {
            AudioMut::F32(b) => b[..n * ch].copy_from_slice(&self.float[span]),
            AudioMut::S32(b) => b[..n * ch].copy_from_slice(&self.int[span]),
            AudioMut::Dsd(_) => {
                return Err(error(ErrorKind::InvalidInput, "DSD PCM emits PCM only"))
            }
        }
        self.pos += n as u64;
        Ok(n)
    }
}
