//! Bounded off-thread preparation of exact PCM excerpts for ABX.

use crate::abx::{abx_pcm_format, abx_sample_count, AbxExcerpt};
use ddb_dsp::{ParametricEq, PeqPreset};
use ddb_plugin_api::{AudioMut, Decoder, Dsp, Encoding, Format, TrackRange};
use std::io::{self, ErrorKind};

const READ_FRAMES: usize = 4096;
/// Maximum amount of explicit preceding source audio used to warm PEQ state.
pub const MAX_ABX_PEQ_WARMUP_SECONDS: u32 = 2;

/// Two exact-length, aligned F32 PCM excerpts before loudness matching.
/// There is no session or blind assignment yet. These slices are intended
/// for measuring the same integrated loudness metric on each excerpt.
pub struct AbxPcmPair {
    format: Format,
    lanes: [Vec<f32>; 2],
}

impl AbxPcmPair {
    /// Load half-open absolute ranges on two caller-owned seekable decoders.
    /// Both must have the same rate, channel count, mask, and range length.
    /// A missing end means the decoder's known total; an explicit end is
    /// verified by reading exactly to it. Signed PCM is converted from
    /// left-aligned i32 to the ABX F32 presentation; there is no resampling,
    /// remixing, DSD conversion or output connection.
    ///
    /// Use separate local decoders on a worker, never the playback decoder,
    /// audio callback, or GUI thread. This function opens no files or URIs.
    /// Cancellation is cooperative between bounded reads; a pending decoder
    /// call can still block. The decoders are not rewound on error.
    pub fn from_decoder_ranges(
        a: (&mut dyn Decoder, TrackRange),
        b: (&mut dyn Decoder, TrackRange),
        mut cancelled: impl FnMut() -> bool,
    ) -> io::Result<Self> {
        check_cancel(&mut cancelled)?;
        let source_a = a.0.format();
        let source_b = b.0.format();
        let format = abx_pcm_format(source_a)?;
        if format != abx_pcm_format(source_b)? {
            return Err(invalid(
                "ABX sources must have a common sample rate and layout",
            ));
        }
        let end_a = range_end(a.0, a.1)?;
        let end_b = range_end(b.0, b.1)?;
        let frames = end_a - a.1.start;
        if frames != end_b - b.1.start {
            return Err(invalid("ABX ranges must have an equal frame count"));
        }
        let mut pair = Self::allocate(format, frames)?;
        let [a_lane, b_lane] = &mut pair.lanes;
        load_range(a.0, source_a, a.1.start..end_a, &mut cancelled, a_lane)?;
        load_range(b.0, source_b, b.1.start..end_b, &mut cancelled, b_lane)?;
        Ok(pair)
    }

    /// Prepare two PEQ presets from the exact same PCM range and decoder
    /// pass. A default preset represents bypass. Each filter state starts
    /// independently and consumes exactly `warmup_frames` preceding frames
    /// from this source before the first audible frame. Warmup is explicit:
    /// no missing history is padded, and none of it enters either excerpt.
    /// No filter tail is added after the range. This is a PCM comparison of
    /// these presets only, not a claim about the active playback or DAC path.
    ///
    /// The decoder, finite range and worker/cancellation requirements are
    /// the same as for [Self::from_decoder_ranges].
    pub fn from_peq_range(
        decoder: &mut dyn Decoder,
        range: TrackRange,
        warmup_frames: u32,
        a: &PeqPreset,
        b: &PeqPreset,
        mut cancelled: impl FnMut() -> bool,
    ) -> io::Result<Self> {
        check_cancel(&mut cancelled)?;
        let source = decoder.format();
        let format = abx_pcm_format(source)?;
        let end = range_end(decoder, range)?;
        let origin = range
            .start
            .checked_sub(u64::from(warmup_frames))
            .filter(|_| warmup_frames <= format.rate * MAX_ABX_PEQ_WARMUP_SECONDS)
            .ok_or_else(|| invalid("ABX PEQ warmup exceeds available history or 2 seconds"))?;
        // Validate both presets before cloning their bounded filter lists.
        a.validate()?;
        b.validate()?;
        let mut filters = [ParametricEq::new(a.clone())?, ParametricEq::new(b.clone())?];
        for filter in &mut filters {
            filter.prepare(format)?;
        }
        let mut pair = Self::allocate(format, end - range.start)?;
        let mut reader = PcmReader::seek(decoder, source, origin, &mut cancelled)?;
        let mut work = vec![0.0_f32; READ_FRAMES * usize::from(format.channels)];
        let mut process = |samples: &[f32], keep: bool| -> io::Result<()> {
            let work = &mut work[..samples.len()];
            for (filter, lane) in filters.iter_mut().zip(&mut pair.lanes) {
                work.copy_from_slice(samples);
                filter.process(work);
                check_finite(work)?;
                if keep {
                    lane.extend_from_slice(work);
                }
            }
            Ok(())
        };
        reader.read_until(range.start, &mut cancelled, |samples| {
            process(samples, false)
        })?;
        reader.read_until(end, &mut cancelled, |samples| process(samples, true))?;
        Ok(pair)
    }

    /// Render the same finite PCM excerpt through two independent DSP racks
    /// on the worker. Output geometries must be compatible; time effects may
    /// differ, in which case only their common audible duration is compared.
    pub fn from_rack_range(
        decoder: &mut dyn Decoder,
        range: TrackRange,
        chains: [&crate::PcmDspChain; 2],
        graphic: Option<crate::EqPreset>,
        mut cancelled: impl FnMut() -> bool,
    ) -> io::Result<Self> {
        check_cancel(&mut cancelled)?;
        let source = decoder.format();
        abx_pcm_format(source)?;
        let end = range_end(decoder, range)?;
        abx_sample_count(source, end - range.start)?;
        let mut a = crate::PreparedPcmRack::prepare(chains[0], source, graphic)?;
        let mut b = crate::PreparedPcmRack::prepare(chains[1], source, graphic)?;
        let format = abx_pcm_format(a.output_format())?;
        if format != abx_pcm_format(b.output_format())? {
            return Err(invalid(
                "ABX DSP racks must produce a common rate and channel layout",
            ));
        }
        let mut lanes = [Vec::new(), Vec::new()];
        let [left, right] = &mut lanes;
        let mut reader = PcmReader::seek(decoder, source, range.start, &mut cancelled)?;
        let channels = usize::from(format.channels);
        let limit = (crate::MAX_ABX_SECONDS as usize * format.rate as usize * channels)
            .min(crate::MAX_ABX_PAIR_BYTES / 8);
        reader.read_until(end, &mut cancelled, |samples| {
            a.push(samples, left)?;
            b.push(samples, right)?;
            if left.len() > 4 * limit || right.len() > 4 * limit {
                return Err(invalid("DSP comparison exceeded its sample budget"));
            }
            Ok(())
        })?;
        a.finish(left)?;
        b.finish(right)?;
        let samples = left.len().min(right.len()).min(limit);
        let samples = samples - samples % channels;
        if samples < format.rate as usize * channels {
            return Err(invalid(
                "The rendered excerpts need at least one second in common",
            ));
        }
        for lane in &mut lanes {
            lane.truncate(samples);
            check_finite(lane)?;
        }
        Ok(Self { format, lanes })
    }

    pub fn format(&self) -> Format {
        self.format
    }

    /// Interleaved A and B, before loudness matching, with no warmup frames.
    pub fn samples(&self) -> [&[f32]; 2] {
        [&self.lanes[0], &self.lanes[1]]
    }

    /// Move the measured pair into inputs for `AbxSession::prepare`.
    /// Use one measurement method on these exact slices; do not reuse
    /// whole-track tags or measurements made before PEQ.
    pub fn into_excerpts(self, integrated_lufs: [f64; 2]) -> [AbxExcerpt; 2] {
        let Self { format, lanes } = self;
        let [a, b] = lanes;
        let [lufs_a, lufs_b] = integrated_lufs;
        [
            AbxExcerpt {
                format,
                samples: a,
                integrated_lufs: lufs_a,
            },
            AbxExcerpt {
                format,
                samples: b,
                integrated_lufs: lufs_b,
            },
        ]
    }

    fn allocate(format: Format, frames: u64) -> io::Result<Self> {
        let count = abx_sample_count(format, frames)?;
        let mut lanes = [Vec::new(), Vec::new()];
        for lane in &mut lanes {
            lane.try_reserve_exact(count).map_err(io::Error::other)?;
        }
        Ok(Self { format, lanes })
    }
}

fn load_range(
    decoder: &mut dyn Decoder,
    source: Format,
    range: std::ops::Range<u64>,
    cancelled: &mut impl FnMut() -> bool,
    lane: &mut Vec<f32>,
) -> io::Result<()> {
    let mut reader = PcmReader::seek(decoder, source, range.start, cancelled)?;
    reader.read_until(range.end, cancelled, |samples| {
        lane.extend_from_slice(samples);
        Ok(())
    })
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message)
}

fn range_end(decoder: &dyn Decoder, range: TrackRange) -> io::Result<u64> {
    let total = decoder.total_frames();
    let end = range
        .end
        .or(total)
        .ok_or_else(|| io::Error::new(ErrorKind::Unsupported, "ABX requires a finite PCM range"))?;
    if end <= range.start || total.is_some_and(|total| end > total) {
        return Err(invalid("empty, reversed, or out-of-source ABX range"));
    }
    Ok(end)
}

fn check_cancel(cancelled: &mut impl FnMut() -> bool) -> io::Result<()> {
    if cancelled() {
        return Err(io::Error::new(
            ErrorKind::Interrupted,
            "ABX preparation cancelled",
        ));
    }
    Ok(())
}

fn check_finite(samples: &[f32]) -> io::Result<()> {
    if samples.iter().any(|sample| !sample.is_finite()) {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "non-finite ABX sample",
        ));
    }
    Ok(())
}

struct PcmReader<'a> {
    decoder: &'a mut dyn Decoder,
    format: Format,
    position: u64,
    float: Vec<f32>,
    integer: Option<Vec<i32>>,
}

impl<'a> PcmReader<'a> {
    fn seek(
        decoder: &'a mut dyn Decoder,
        format: Format,
        start: u64,
        cancelled: &mut impl FnMut() -> bool,
    ) -> io::Result<Self> {
        check_cancel(cancelled)?;
        decoder.seek(start)?;
        check_cancel(cancelled)?;
        if decoder.position() != start || decoder.format() != format {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "decoder did not seek to the exact ABX frame and format",
            ));
        }
        let count = READ_FRAMES * usize::from(format.channels);
        Ok(Self {
            decoder,
            format,
            position: start,
            float: vec![0.0; count],
            integer: matches!(format.encoding, Encoding::S32 { .. }).then(|| vec![0; count]),
        })
    }

    fn read_until(
        &mut self,
        end: u64,
        cancelled: &mut impl FnMut() -> bool,
        mut visit: impl FnMut(&[f32]) -> io::Result<()>,
    ) -> io::Result<()> {
        let channels = usize::from(self.format.channels);
        while self.position < end {
            check_cancel(cancelled)?;
            let request = (end - self.position).min(READ_FRAMES as u64) as usize;
            let samples = request * channels;
            let got = if let Some(integer) = &mut self.integer {
                self.decoder.read(AudioMut::S32(&mut integer[..samples]))?
            } else {
                self.decoder
                    .read(AudioMut::F32(&mut self.float[..samples]))?
            };
            check_cancel(cancelled)?;
            if got == 0 {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "source ended before the exact ABX boundary",
                ));
            }
            if got > request
                || self.decoder.position() != self.position + got as u64
                || self.decoder.format() != self.format
            {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "invalid ABX decoder frame count or format",
                ));
            }
            let count = got * channels;
            let chunk = &mut self.float[..count];
            if let Some(integer) = &self.integer {
                for (out, &value) in chunk.iter_mut().zip(&integer[..count]) {
                    *out = (f64::from(value) / 2_147_483_648.0) as f32;
                }
            }
            check_finite(chunk)?;
            visit(chunk)?;
            self.position += got as u64;
        }
        check_cancel(cancelled)
    }
}
