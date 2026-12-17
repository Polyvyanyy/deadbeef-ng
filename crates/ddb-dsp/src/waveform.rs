//! Offline waveform overview on a seekable PCM presentation clock.

use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format, TrackRange};
use std::io::{self, ErrorKind};

const MAX_COLUMNS: usize = 8192;
const MAX_SAMPLES: u64 = 4_000_000_000;
const MAX_CHANNELS: usize = 32;
const READ_FRAMES: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WaveformOptions {
    /// Maximum output width. At most one column per source frame.
    pub max_columns: usize,
    /// Hard scan budget counted over all channels, not per-channel frames.
    pub max_samples: u64,
}

impl Default for WaveformOptions {
    fn default() -> Self {
        Self {
            max_columns: 1024,
            max_samples: 1_000_000_000,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaveformColumn {
    /// Signed minimum and maximum over every frame and lane in this column.
    /// No downmix, average, or sampling stride can hide a transient.
    pub min: f64,
    pub max: f64,
}

/// A complete finite PCM envelope. Coordinates are absolute PCM frames per
/// channel on the decoder clock, not samples on the playback device clock.
#[derive(Clone, Debug, PartialEq)]
pub struct WaveformOverview {
    format: Format,
    origin: u64,
    length: u64,
    columns: Vec<WaveformColumn>,
}

impl WaveformOverview {
    pub(crate) fn from_verified_cache(
        format: Format,
        origin: u64,
        length: u64,
        columns: Vec<WaveformColumn>,
    ) -> Self {
        Self {
            format,
            origin,
            length,
            columns,
        }
    }

    pub fn format(&self) -> Format {
        self.format
    }

    pub fn analyzed_range(&self) -> TrackRange {
        TrackRange {
            start: self.origin,
            end: Some(self.origin + self.length),
        }
    }

    pub fn columns(&self) -> &[WaveformColumn] {
        &self.columns
    }

    /// Exact half-open interval of a column. Adjacent columns meet without
    /// overlap, even when the length is not divisible by the column count.
    pub fn column_range(&self, index: usize) -> Option<TrackRange> {
        let count = self.columns.len();
        (index < count).then(|| {
            let start = edge(self.length, index as u64, count as u64);
            let end = edge(self.length, index as u64 + 1, count as u64);
            TrackRange {
                start: self.origin + start,
                end: Some(self.origin + end),
            }
        })
    }

    /// Resolve a normalized seekbar coordinate without f64 frame rounding.
    /// 0 selects the first frame; 1 selects the last playable frame, never the
    /// exclusive end. Invalid ratios return None.
    pub fn seek_frame_at(&self, numerator: u64, denominator: u64) -> Option<u64> {
        (denominator != 0 && numerator <= denominator)
            .then(|| self.origin + edge(self.length, numerator, denominator).min(self.length - 1))
    }
}

fn edge(length: u64, numerator: u64, denominator: u64) -> u64 {
    (u128::from(length) * u128::from(numerator) / u128::from(denominator)) as u64
}

fn err(kind: ErrorKind, message: &'static str) -> io::Error {
    io::Error::new(kind, message)
}

fn check_cancel(cancelled: &mut impl FnMut() -> bool) -> io::Result<()> {
    if cancelled() {
        return Err(err(ErrorKind::Interrupted, "waveform scan cancelled"));
    }
    Ok(())
}

enum Buffer {
    Float(Vec<f32>),
    Integer(Vec<i32>),
}

impl Buffer {
    fn extend_column(
        &mut self,
        decoder: &mut dyn Decoder,
        frames: usize,
        channels: usize,
        out: &mut WaveformColumn,
    ) -> io::Result<usize> {
        let samples = frames * channels;
        let got = match self {
            Self::Integer(buffer) => {
                let got = decoder.read(AudioMut::S32(&mut buffer[..samples]))?;
                check_count(got, frames)?;
                for &value in &buffer[..got * channels] {
                    let pcm = f64::from(value) / 2_147_483_648.0;
                    out.min = out.min.min(pcm);
                    out.max = out.max.max(pcm);
                }
                got
            }
            Self::Float(buffer) => {
                let got = decoder.read(AudioMut::F32(&mut buffer[..samples]))?;
                check_count(got, frames)?;
                for &value in &buffer[..got * channels] {
                    if !value.is_finite() {
                        return Err(err(ErrorKind::InvalidData, "non-finite waveform sample"));
                    }
                    let pcm = f64::from(value);
                    out.min = out.min.min(pcm);
                    out.max = out.max.max(pcm);
                }
                got
            }
        };
        Ok(got)
    }
}

fn check_count(got: usize, requested: usize) -> io::Result<()> {
    if got == 0 {
        return Err(err(
            ErrorKind::UnexpectedEof,
            "source ended before the waveform range",
        ));
    }
    if got > requested {
        return Err(err(
            ErrorKind::InvalidData,
            "decoder exceeded the waveform read size",
        ));
    }
    Ok(())
}

/// Scan all PCM in the selected range on a separate caller-owned decoder.
/// Run this blocking function on a worker, not GTK, playback or render
/// threads. Cancellation is checked between bounded reads; a pending decoder
/// call can still take as long as its own I/O. Do not use a live stream.
///
/// The whole-file range requires a known finite duration. An explicit finite
/// selection can be verified by reading to its end, even when the decoder
/// cannot state the full duration. The decoder must seek to the start even
/// when that start is zero. EOF or failure never returns a partial envelope.
/// Native DSD requires an explicitly mapped PCM presentation from the caller.
pub fn analyze_waveform(
    decoder: &mut dyn Decoder,
    range: TrackRange,
    options: WaveformOptions,
    mut cancelled: impl FnMut() -> bool,
) -> io::Result<WaveformOverview> {
    check_cancel(&mut cancelled)?;
    if !(1..=MAX_COLUMNS).contains(&options.max_columns)
        || !(1..=MAX_SAMPLES).contains(&options.max_samples)
    {
        return Err(err(
            ErrorKind::InvalidInput,
            "invalid waveform display or scan budget",
        ));
    }
    let format = decoder.format();
    format.validate()?;
    let channels = usize::from(format.channels);
    if channels > MAX_CHANNELS || format.encoding == Encoding::DsdMsb {
        return Err(err(
            ErrorKind::Unsupported,
            "waveform requires up to 32 seekable PCM channels",
        ));
    }
    let total = decoder.total_frames();
    let end = range
        .end
        .or(total)
        .ok_or_else(|| err(ErrorKind::Unsupported, "waveform needs a finite range"))?;
    let length = end
        .checked_sub(range.start)
        .filter(|&n| n != 0 && total.is_none_or(|total| end <= total))
        .ok_or_else(|| {
            err(
                ErrorKind::InvalidInput,
                "empty or out-of-source waveform range",
            )
        })?;

    if length > options.max_samples / u64::from(format.channels) {
        return Err(err(
            ErrorKind::InvalidInput,
            "waveform exceeds the PCM scan budget",
        ));
    }
    decoder.seek(range.start)?;
    check_cancel(&mut cancelled)?;
    if decoder.position() != range.start {
        return Err(err(
            ErrorKind::InvalidData,
            "decoder did not seek to the requested waveform frame",
        ));
    }

    let count = (options.max_columns as u64).min(length);
    let buffer_samples = length.min(READ_FRAMES as u64) as usize * channels;
    let mut buffer = if format.encoding == Encoding::F32 {
        Buffer::Float(vec![0.0; buffer_samples])
    } else {
        Buffer::Integer(vec![0; buffer_samples])
    };
    let mut columns = Vec::with_capacity(count as usize);
    let mut pos = 0;
    for col in 1..=count {
        let end = edge(length, col, count);
        let mut env = WaveformColumn {
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
        };
        while pos < end {
            check_cancel(&mut cancelled)?;
            let frames = (end - pos).min(READ_FRAMES as u64) as usize;
            pos += buffer.extend_column(decoder, frames, channels, &mut env)? as u64;
        }
        columns.push(env);
    }
    check_cancel(&mut cancelled)?;
    Ok(WaveformOverview {
        format,
        origin: range.start,
        length,
        columns,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy)]
    enum Samples<'a> {
        Float(&'a [f32]),
        Int(&'a [i32]),
    }

    struct Pcm<'a> {
        samples: Samples<'a>,
        format: Format,
        known_frames: Option<u64>,
        at: u64,
        seeks: usize,
        reads: usize,
        seekable: bool,
        overread: bool,
    }

    impl<'a> Pcm<'a> {
        fn new(samples: Samples<'a>, channels: u16) -> Self {
            let (len, encoding) = match samples {
                Samples::Float(data) => (data.len(), Encoding::F32),
                Samples::Int(data) => (data.len(), Encoding::S32 { valid_bits: 32 }),
            };
            Self {
                samples,
                format: Format {
                    rate: 44_100,
                    channels,
                    channel_mask: 0,
                    encoding,
                },
                known_frames: Some(len as u64 / u64::from(channels)),
                at: 0,
                seeks: 0,
                reads: 0,
                seekable: true,
                overread: false,
            }
        }
    }

    impl Decoder for Pcm<'_> {
        fn format(&self) -> Format {
            self.format
        }
        fn total_frames(&self) -> Option<u64> {
            self.known_frames
        }
        fn position(&self) -> u64 {
            self.at
        }
        fn seek(&mut self, frame: u64) -> io::Result<()> {
            if !self.seekable {
                return Err(err(ErrorKind::Unsupported, "test stream cannot seek"));
            }
            self.seeks += 1;
            self.at = frame;
            Ok(())
        }
        fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
            self.reads += 1;
            let channels = usize::from(self.format.channels);
            let offset = self.at as usize * channels;
            fn transfer<T: Copy>(src: &[T], dst: &mut [T], at: usize, channels: usize) -> usize {
                let frames = (dst.len() / channels)
                    .min(src.len().saturating_sub(at) / channels)
                    .min(2); // Force short reads independently of column boundaries.
                dst[..frames * channels].copy_from_slice(&src[at..at + frames * channels]);
                frames
            }
            let got = match (self.samples, dst) {
                (Samples::Float(src), AudioMut::F32(dst)) if !self.overread => {
                    transfer(src, dst, offset, channels)
                }
                (Samples::Int(src), AudioMut::S32(dst)) if !self.overread => {
                    transfer(src, dst, offset, channels)
                }
                (Samples::Float(_), AudioMut::F32(dst)) => dst.len() / channels + 1,
                _ => panic!("incorrect PCM buffer"),
            };
            self.at += got as u64;
            Ok(got)
        }
    }

    fn options(max_columns: usize) -> WaveformOptions {
        WaveformOptions {
            max_columns,
            ..WaveformOptions::default()
        }
    }

    #[test]
    fn whole_and_cue_envelopes_keep_every_transient_without_neighbor_leakage() {
        let samples: [f32; 20] = [
            -1.0, 0.5, 0.0, 0.25, 0.125, -0.125, 0.5, -0.375, 0.75, -0.75, 0.25, 0.125, -0.5,
            -0.25, 0.0, 0.5, 0.25, -0.625, 1.25, 0.0,
        ];
        let original = samples.map(f32::to_bits);
        let mut decoder = Pcm::new(Samples::Float(&samples), 2);
        let cue = TrackRange::new(2, Some(9)).unwrap();
        let selected = analyze_waveform(&mut decoder, cue, options(3), || false).unwrap();
        assert_eq!(selected.format().rate, 44_100);
        assert_eq!(selected.format().channels, 2);
        assert_eq!(selected.analyzed_range(), cue);
        assert_eq!(
            selected.columns(),
            [
                WaveformColumn {
                    min: -0.375,
                    max: 0.5
                },
                WaveformColumn {
                    min: -0.75,
                    max: 0.75
                },
                WaveformColumn {
                    min: -0.625,
                    max: 0.5
                },
            ]
        );
        assert_eq!(selected.column_range(0), TrackRange::new(2, Some(4)).ok());
        assert_eq!(selected.column_range(1), TrackRange::new(4, Some(6)).ok());
        assert_eq!(selected.column_range(2), TrackRange::new(6, Some(9)).ok());
        assert_eq!(selected.column_range(3), None);
        assert_eq!(selected.seek_frame_at(0, 1), Some(2));
        assert_eq!(selected.seek_frame_at(1, 3), Some(4));
        assert_eq!(selected.seek_frame_at(2, 3), Some(6));
        assert_eq!(selected.seek_frame_at(1, 1), Some(8));
        assert_eq!(selected.seek_frame_at(0, 0), None);
        assert_eq!(selected.seek_frame_at(2, 1), None);
        assert_eq!(decoder.position(), 9);

        let whole =
            analyze_waveform(&mut decoder, TrackRange::default(), options(1), || false).unwrap();
        assert_eq!(whole.analyzed_range().end, Some(10));
        assert_eq!(
            whole.columns(),
            [WaveformColumn {
                min: -1.0,
                max: 1.25
            }]
        );
        assert_eq!(whole.seek_frame_at(1, 1), Some(9));
        assert_eq!(decoder.position(), 10);
        assert_eq!(decoder.seeks, 2);
        assert_eq!(samples.map(f32::to_bits), original);
    }

    #[test]
    fn integer_edges_are_exact_and_short_selections_never_get_fake_columns() {
        let samples = [i32::MAX, 0x4000_0001, i32::MIN, 0, -9, -8];
        let mut decoder = Pcm::new(Samples::Int(&samples), 2);
        let result =
            analyze_waveform(&mut decoder, TrackRange::default(), options(8192), || false).unwrap();
        assert_eq!(result.columns().len(), 3);
        assert_eq!(
            result.columns()[0],
            WaveformColumn {
                min: f64::from(0x4000_0001) / 2_147_483_648.0,
                max: f64::from(i32::MAX) / 2_147_483_648.0,
            }
        );
        assert_eq!(
            result.columns()[1],
            WaveformColumn {
                min: -1.0,
                max: 0.0
            }
        );
        assert_eq!(
            result.columns()[2],
            WaveformColumn {
                min: -9.0 / 2_147_483_648.0,
                max: -8.0 / 2_147_483_648.0,
            }
        );
        for i in 0..3 {
            assert_eq!(
                result.column_range(i),
                TrackRange::new(i as u64, Some(i as u64 + 1)).ok()
            );
        }

        let near_max = WaveformOverview {
            origin: u64::MAX - 3,
            ..result
        };
        assert_eq!(
            near_max.seek_frame_at(u64::MAX - 1, u64::MAX),
            Some(u64::MAX - 1)
        );
        assert_eq!(near_max.seek_frame_at(1, 1), Some(u64::MAX - 1));
        assert_eq!(near_max.column_range(2).unwrap().end, Some(u64::MAX));
    }

    #[test]
    fn rejects_unknown_duration_nonseekable_dsd_and_budget_before_reading() {
        let mut source = Pcm::new(Samples::Float(&[0.0; 8]), 2);
        source.known_frames = None;
        assert_eq!(
            analyze_waveform(&mut source, TrackRange::default(), options(1), || false)
                .unwrap_err()
                .kind(),
            ErrorKind::Unsupported
        );
        assert_eq!((source.seeks, source.reads), (0, 0));
        let range = TrackRange::new(0, Some(4)).unwrap();
        source.seekable = false;
        assert_eq!(
            analyze_waveform(&mut source, range, options(1), || false)
                .unwrap_err()
                .kind(),
            ErrorKind::Unsupported
        );
        source.seekable = true;
        source.format.encoding = Encoding::DsdMsb;
        assert_eq!(
            analyze_waveform(&mut source, range, options(1), || false)
                .unwrap_err()
                .kind(),
            ErrorKind::Unsupported
        );
        source.format.encoding = Encoding::F32;
        assert_eq!(
            analyze_waveform(
                &mut source,
                range,
                WaveformOptions {
                    max_columns: 1,
                    max_samples: 7
                },
                || false
            )
            .unwrap_err()
            .kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!((source.seeks, source.reads), (0, 0));
        assert_eq!(
            analyze_waveform(&mut source, range, options(1), || false)
                .unwrap()
                .analyzed_range(),
            range
        );
    }

    #[test]
    fn cancellation_and_malformed_sources_never_return_partial_results() {
        let mut decoder = Pcm::new(Samples::Float(&[0.0; 32]), 2);
        let mut checks = 0;
        let result = analyze_waveform(&mut decoder, TrackRange::default(), options(3), || {
            checks += 1;
            checks == 5
        });
        assert_eq!(result.unwrap_err().kind(), ErrorKind::Interrupted);
        assert_eq!(
            (decoder.seeks, decoder.reads, decoder.position()),
            (1, 2, 4)
        );
        decoder.known_frames = Some(20);
        assert_eq!(
            analyze_waveform(&mut decoder, TrackRange::default(), options(3), || false)
                .unwrap_err()
                .kind(),
            ErrorKind::UnexpectedEof
        );
        decoder.overread = true;
        assert_eq!(
            analyze_waveform(&mut decoder, TrackRange::default(), options(3), || false)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );
        let mut non_finite = Pcm::new(Samples::Float(&[f32::NAN]), 1);
        assert_eq!(
            analyze_waveform(&mut non_finite, TrackRange::default(), options(1), || false)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );
    }
}
