use ddb_dsp::{analyze_spectrogram, SpectrogramOptions};
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format, TrackRange};
use std::io::{self, ErrorKind};

struct Signal {
    rate: u32,
    encoding: Encoding,
    pos: u64,
    end: u64,
    known: bool,
    tone: fn(u64) -> f32,
}
impl Decoder for Signal {
    fn format(&self) -> Format {
        Format {
            rate: self.rate,
            encoding: self.encoding,
            channels: 2,
            channel_mask: 3,
        }
    }
    fn position(&self) -> u64 {
        self.pos
    }
    fn total_frames(&self) -> Option<u64> {
        self.known.then_some(self.end)
    }
    fn seek(&mut self, pos: u64) -> io::Result<()> {
        if pos > self.end {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "past synthetic source",
            ));
        }
        self.pos = pos;
        Ok(())
    }
    fn read(&mut self, out: AudioMut<'_>) -> io::Result<usize> {
        let got = |bytes: usize| (bytes / 2).min((self.end - self.pos) as usize).min(115);
        let n = match out {
            AudioMut::S32(out) if matches!(self.encoding, Encoding::S32 { .. }) => {
                let n = got(out.len());
                for (i, out) in out[..n * 2].chunks_exact_mut(2).enumerate() {
                    let sample = (f64::from((self.tone)(self.pos + i as u64)) * 2_147_483_648.0)
                        .round() as i32;
                    out[0] = sample;
                    out[1] = -sample;
                }
                n
            }
            AudioMut::F32(out) if self.encoding == Encoding::F32 => {
                let n = got(out.len());
                for (i, out) in out[..n * 2].chunks_exact_mut(2).enumerate() {
                    out[0] = (self.tone)(self.pos + i as u64);
                    out[1] = -out[0];
                }
                n
            }
            _ => {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "wrong test encoding",
                ))
            }
        };
        self.pos += n as u64;
        Ok(n)
    }
}

fn sine(pos: u64, bin: u64, peak: f64) -> f32 {
    (peak * (std::f64::consts::TAU * ((pos * bin) % 1024) as f64 / 1024.0).sin()) as f32
}

#[test]
fn high_rate_antiphase_pcm_keeps_ultrasonic_bins_without_resampling() {
    for encoding in [Encoding::F32, Encoding::S32 { valid_bits: 32 }] {
        let mut signal = Signal {
            rate: 384_000,
            encoding,
            pos: 0,
            end: 16_384,
            known: true,
            tone: |n| sine(n, 224, 0.5), // 84 kHz in two opposite-phase channels.
        };
        let options = SpectrogramOptions {
            fft_size: 1024,
            max_columns: 8,
            floor_dbfs: -140.0,
        };
        let image =
            analyze_spectrogram(&mut signal, TrackRange::default(), options, || false).unwrap();
        assert_eq!(image.sample_rate, 384_000);
        assert_eq!(image.bin_hz(224), Some(84_000.0));
        assert_eq!(image.bin_hz(512), Some(192_000.0));
        assert_eq!(image.bin_hz(513), None);
        assert_eq!(image.bins, 513);
        assert_eq!(image.columns, 8);
        assert_eq!(image.dbfs.len(), 513 * 8);
        assert_eq!(signal.position(), 16_384);
        for col in 1..7 {
            let row = image.column(col).unwrap();
            assert!((row[224] + 6.0206).abs() < 0.001, "{}", row[224]);
            assert!(row[30] < -120.0, "{}", row[30]);
            assert_eq!(
                row.iter()
                    .enumerate()
                    .max_by(|(_, a), (_, b)| a.total_cmp(b))
                    .unwrap()
                    .0,
                224
            );
        }
    }
}

#[test]
fn time_pooling_and_bounds_stay_on_the_requested_source_frames() {
    let mut signal = Signal {
        rate: 48_000,
        encoding: Encoding::F32,
        pos: 0,
        end: 30_000,
        known: true,
        tone: |n| {
            if n < 8000 {
                sine(n, 20, 0.5)
            } else {
                sine(n, 121, 0.25)
            }
        },
    };
    let range = TrackRange::new(1003, Some(17_390)).unwrap();
    let opts = SpectrogramOptions {
        fft_size: 1024,
        max_columns: 4,
        floor_dbfs: -120.0,
    };
    let image = analyze_spectrogram(&mut signal, range, opts, || false).unwrap();
    assert_eq!(image.analyzed_range, range);
    assert_eq!(image.columns, 4);
    assert_eq!(
        image.column_range(0),
        Some(TrackRange {
            start: 1003,
            end: Some(5611)
        })
    );
    assert_eq!(
        image.column_range(3),
        Some(TrackRange {
            start: 14_827,
            end: Some(17_390)
        })
    );
    assert_eq!(image.column_range(4), None);
    assert_eq!(signal.position(), 17_390);
    let first = image.column(0).unwrap();
    let last = image.column(3).unwrap();
    assert!((first[20] + 6.0206).abs() < 0.01);
    assert!(first[121] < -50.0);
    assert!((last[121] + 12.0412).abs() < 0.01);
    assert!(last[20] < -50.0);
}

#[test]
fn cancellation_unknown_length_and_non_audio_words_are_explicit() {
    let mut signal = Signal {
        rate: 48_000,
        encoding: Encoding::F32,
        pos: 0,
        end: 48_000,
        known: false,
        tone: |_| 0.0,
    };
    let opts = SpectrogramOptions::default();
    assert_eq!(
        analyze_spectrogram(&mut signal, TrackRange::default(), opts, || false)
            .unwrap_err()
            .kind(),
        ErrorKind::Unsupported,
    );
    let range = TrackRange::new(5000, Some(8000)).unwrap();
    assert_eq!(
        analyze_spectrogram(&mut signal, range, opts, || true)
            .unwrap_err()
            .kind(),
        ErrorKind::Interrupted,
    );
    assert_eq!(signal.position(), 0);
    let mut checks = 0;
    assert_eq!(
        analyze_spectrogram(&mut signal, range, opts, || {
            checks += 1;
            checks > 10
        })
        .unwrap_err()
        .kind(),
        ErrorKind::Interrupted,
    );
    assert!((5000..8000).contains(&signal.position()));
    let image = analyze_spectrogram(&mut signal, range, opts, || false).unwrap();
    assert!(image.dbfs.iter().all(|v| *v == opts.floor_dbfs));
    signal.encoding = Encoding::DsdMsb;
    assert_eq!(
        analyze_spectrogram(&mut signal, range, opts, || false)
            .unwrap_err()
            .kind(),
        ErrorKind::Unsupported,
    );
}
