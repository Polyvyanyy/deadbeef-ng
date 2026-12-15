//! Offline, bounded-memory spectrograms on the original PCM clock.

use crate::Spectrum;
use ddb_plugin_api::{AudioMut, Decoder, Encoding, TrackRange};
use std::io::{self, ErrorKind};

const MAX_COLUMNS: usize = 4096;
const MAX_CELLS: usize = 4 * 1024 * 1024;
const READ_FRAMES: usize = 4096;
const MAX_CHANNELS: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpectrogramOptions {
    pub fft_size: usize,
    pub max_columns: usize,
    pub floor_dbfs: f32,
}

impl Default for SpectrogramOptions {
    fn default() -> Self {
        Self {
            fft_size: 4096,
            max_columns: 1024,
            floor_dbfs: -120.0,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Spectrogram {
    pub sample_rate: u32,
    /// Actual half-open source PCM range. The end is always known.
    pub analyzed_range: TrackRange,
    pub fft_size: usize,
    /// One-sided FFT bins including DC and Nyquist.
    pub bins: usize,
    pub columns: usize,
    pub frames_per_column: u64,
    pub floor_dbfs: f32,
    /// Column-major positive-frequency amplitude in dBFS. Each cell is
    /// the maximum over contributing windows and channels, not a
    /// downmix or an average. A bin-centered full-scale sine is 0 dBFS.
    pub dbfs: Vec<f32>,
}

impl Spectrogram {
    pub fn bin_hz(&self, bin: usize) -> Option<f64> {
        (bin < self.bins).then(|| bin as f64 * f64::from(self.sample_rate) / self.fft_size as f64)
    }

    pub fn column(&self, column: usize) -> Option<&[f32]> {
        if column >= self.columns {
            return None;
        }
        let first = column.checked_mul(self.bins)?;
        self.dbfs.get(first..first.checked_add(self.bins)?)
    }

    pub fn column_range(&self, column: usize) -> Option<TrackRange> {
        if column >= self.columns {
            return None;
        }
        let start = self
            .analyzed_range
            .start
            .checked_add(self.frames_per_column.checked_mul(column as u64)?)?;
        let end = start
            .saturating_add(self.frames_per_column)
            .min(self.analyzed_range.end?);
        Some(TrackRange {
            start,
            end: Some(end),
        })
    }
}

fn error(kind: ErrorKind, reason: &'static str) -> io::Error {
    io::Error::new(kind, reason)
}

fn check_cancel(cancelled: &mut impl FnMut() -> bool) -> io::Result<()> {
    if cancelled() {
        Err(error(ErrorKind::Interrupted, "spectrogram cancelled"))
    } else {
        Ok(())
    }
}

/// Analyze a complete, finite PCM interval on a caller-owned worker, never
/// on a rendering or device callback. No sample-rate conversion is used.
/// Overlapping Hann windows are centered every half-window, with zero
/// padding outside the interval. Adjacent time windows share source
/// samples and large images pool peaks into bounded columns. The decoder
/// is left at the interval's end on success. DSD requires a separately
/// labeled PCM presentation; encoded bits are not amplitudes.
pub fn analyze_spectrogram(
    decoder: &mut dyn Decoder,
    range: TrackRange,
    options: SpectrogramOptions,
    mut cancelled: impl FnMut() -> bool,
) -> io::Result<Spectrogram> {
    check_cancel(&mut cancelled)?;
    let format = decoder.format();
    format.validate()?;
    let ch = usize::from(format.channels);
    if ch > MAX_CHANNELS || format.encoding == Encoding::DsdMsb {
        return Err(error(
            ErrorKind::Unsupported,
            "spectrogram requires up to 32 PCM channels",
        ));
    }
    if !(1..=MAX_COLUMNS).contains(&options.max_columns)
        || !(-200.0..=0.0).contains(&options.floor_dbfs)
    {
        return Err(error(
            ErrorKind::InvalidInput,
            "invalid spectrogram options",
        ));
    }
    let total = decoder.total_frames();
    let end = range
        .end
        .or(total)
        .ok_or_else(|| error(ErrorKind::Unsupported, "spectrogram needs a finite range"))?;
    let length = end
        .checked_sub(range.start)
        .filter(|&n| n != 0 && total.is_none_or(|t| end <= t))
        .ok_or_else(|| {
            error(
                ErrorKind::InvalidInput,
                "empty or out-of-source spectrogram range",
            )
        })?;
    let n = options.fft_size;
    let mut analyzer = Spectrum::new(n)?;
    let hop = n / 2;
    let bins = hop + 1;
    let windows = length.div_ceil(hop as u64);
    let limit = options.max_columns.min(MAX_CELLS / bins);
    let windows_per_column = windows.div_ceil(limit as u64);
    let columns = windows.div_ceil(windows_per_column) as usize;
    let frames_per_column = windows_per_column.saturating_mul(hop as u64);
    let mut amplitudes = vec![0.0_f32; bins * columns];
    let mut window = vec![0.0_f32; n * ch];
    let mut samples = vec![0.0_f32; n];
    let mut magnitudes = vec![0.0_f32; bins];
    let mut integer = if matches!(format.encoding, Encoding::S32 { .. }) {
        vec![0; READ_FRAMES.min(hop) * ch]
    } else {
        Vec::new()
    };
    if decoder.position() != range.start {
        decoder.seek(range.start)?;
    }
    let mut remaining = length;

    // Start with a center at the interval origin, then add one tail window
    // so frames near the right edge aren't lost at the taper's zero.
    for i in 0..=windows {
        check_cancel(&mut cancelled)?;
        let half = hop * ch;
        if i != 0 {
            window.copy_within(half.., 0);
        }
        window[half..].fill(0.0);
        let fill = remaining.min(hop as u64) as usize;
        let mut offset = 0;
        while offset < fill {
            check_cancel(&mut cancelled)?;
            let n = (fill - offset).min(READ_FRAMES);
            let out = &mut window[half + offset * ch..half + (offset + n) * ch];
            let got = if integer.is_empty() {
                decoder.read(AudioMut::F32(out))?
            } else {
                let buf = &mut integer[..n * ch];
                let got = decoder.read(AudioMut::S32(buf))?;
                for (dst, v) in out.iter_mut().zip(buf.iter().take(got.saturating_mul(ch))) {
                    *dst = (*v as f64 / 2_147_483_648.0) as f32;
                }
                got
            };
            if got == 0 {
                return Err(error(ErrorKind::UnexpectedEof, "short spectrogram source"));
            }
            if got > n || out[..got * ch].iter().any(|v| !v.is_finite()) {
                return Err(error(
                    ErrorKind::InvalidData,
                    "invalid spectrogram PCM block",
                ));
            }
            offset += got;
        }
        remaining -= fill as u64;
        let col = (i.min(windows - 1) / windows_per_column) as usize;
        let bucket = &mut amplitudes[col * bins..(col + 1) * bins];
        for c in 0..ch {
            check_cancel(&mut cancelled)?;
            for (dst, frame) in samples.iter_mut().zip(window.chunks_exact(ch)) {
                *dst = frame[c];
            }
            analyzer.analyze(&samples, &mut magnitudes);
            for (maximum, &value) in bucket.iter_mut().zip(&magnitudes) {
                if !value.is_finite() {
                    return Err(error(
                        ErrorKind::InvalidData,
                        "spectrogram amplitude overflow",
                    ));
                }
                *maximum = maximum.max(value);
            }
        }
    }
    for row in amplitudes.chunks_exact_mut(bins) {
        check_cancel(&mut cancelled)?;
        for value in row {
            *value = (20.0 * value.log10()).max(options.floor_dbfs);
        }
    }
    Ok(Spectrogram {
        sample_rate: format.rate,
        analyzed_range: TrackRange {
            start: range.start,
            end: Some(end),
        },
        fft_size: n,
        bins,
        columns,
        frames_per_column,
        floor_dbfs: options.floor_dbfs,
        dbfs: amplitudes,
    })
}
