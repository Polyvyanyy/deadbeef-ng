use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format, TrackKey, TrackRange};
use ddb_rg::{scan, Measurement, ScanJob};
use std::{io, sync::atomic::AtomicBool};

#[derive(Clone, Copy)]
struct Signal {
    rate: u32,
    wave: Wave,
    integer: bool,
    frames: u64,
}
#[derive(Clone, Copy)]
enum Wave {
    QuarterRate(f64),
    Sine1k,
    LastPair,
    Silence,
}
struct Pcm {
    signal: Signal,
    pos: u64,
}

impl Signal {
    fn sample(self, frame: u64) -> f64 {
        match self.wave {
            Wave::QuarterRate(amplitude) => {
                let edge = frame.min(self.frames - 1 - frame);
                let ramp = u64::from(self.rate / 100);
                let taper = if edge < ramp {
                    (0.5 * std::f64::consts::PI * edge as f64 / ramp as f64)
                        .sin()
                        .powi(2)
                } else {
                    1.0
                };
                let sign = if frame % 4 < 2 { 1.0 } else { -1.0 };
                sign * amplitude * std::f64::consts::FRAC_1_SQRT_2 * taper
            }
            Wave::Sine1k => {
                let period = u64::from(self.rate / 1000);
                0.5 * (std::f64::consts::TAU * (frame % period) as f64 / period as f64).sin()
            }
            Wave::LastPair if self.frames - frame <= 2 => 0.5,
            Wave::LastPair | Wave::Silence => 0.0,
        }
    }
}

impl Decoder for Pcm {
    fn format(&self) -> Format {
        Format {
            rate: self.signal.rate,
            channels: 2,
            channel_mask: 3,
            encoding: if self.signal.integer {
                Encoding::S32 { valid_bits: 32 }
            } else {
                Encoding::F32
            },
        }
    }

    fn position(&self) -> u64 {
        self.pos
    }

    fn total_frames(&self) -> Option<u64> {
        Some(self.signal.frames)
    }

    fn seek(&mut self, pos: u64) -> io::Result<()> {
        if pos > self.signal.frames {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "past signal"));
        }
        self.pos = pos;
        Ok(())
    }

    fn read(&mut self, out: AudioMut<'_>) -> io::Result<usize> {
        let max = (self.signal.frames - self.pos).min(701) as usize;
        let n = match out {
            AudioMut::F32(out) if !self.signal.integer => {
                let n = (out.len() / 2).min(max);
                for (i, buf) in out[..n * 2].chunks_exact_mut(2).enumerate() {
                    buf.fill(self.signal.sample(self.pos + i as u64) as f32);
                }
                n
            }
            AudioMut::S32(out) if self.signal.integer => {
                let n = (out.len() / 2).min(max);
                for (i, buf) in out[..n * 2].chunks_exact_mut(2).enumerate() {
                    let sample = self.signal.sample(self.pos + i as u64);
                    buf.fill((sample * 2_147_483_648.0).round() as i32);
                }
                n
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "wrong encoding",
                ))
            }
        };
        self.pos += n as u64;
        Ok(n)
    }
}

fn measure(signals: &[Signal], grouped: bool) -> Vec<Measurement> {
    let jobs = signals
        .iter()
        .enumerate()
        .map(|(i, _)| ScanJob {
            key: TrackKey {
                uri: i.to_string(),
                stream: None,
                range: TrackRange::default(),
            },
            album: grouped.then(|| "album".to_owned()),
        })
        .collect::<Vec<_>>();
    scan(
        &jobs,
        Some(2),
        |key| {
            Ok(Box::new(Pcm {
                signal: signals[key.uri.parse::<usize>().unwrap()],
                pos: 0,
            }))
        },
        &AtomicBool::new(false),
    )
    .unwrap()
    .into_iter()
    .map(Result::unwrap)
    .collect()
}

fn assert_near(value: f64, want: f64, epsilon: f64) {
    assert!(
        (value - want).abs() <= epsilon,
        "{value} != {want} ± {epsilon}"
    );
}

#[test]
fn r128_integrated_is_distinct_from_gain_and_oversampled_peak_from_sample_peak() {
    let signals = [
        Signal {
            rate: 48_000,
            frames: 96_000,
            wave: Wave::Sine1k,
            integer: true,
        },
        Signal {
            rate: 48_000,
            frames: 96_000,
            wave: Wave::QuarterRate(0.5),
            integer: false,
        },
        Signal {
            rate: 96_000,
            frames: 192_000,
            wave: Wave::QuarterRate(0.5),
            integer: true,
        },
    ];
    let measured = measure(&signals, false);
    let sine = measured[0];
    let lufs = sine.track_metrics.integrated_lufs.unwrap();
    // 1 kHz K-weighting and BS.1770 offset cancel almost exactly.
    // Identical stereo sine at amplitude 0.5 has summed mean-square 0.25.
    assert_near(lufs, -6.0206, 0.1);
    assert_near(sine.track.db.unwrap(), -18.0 - lufs, 1e-12);
    assert_near(sine.track_metrics.dynamic_range_db.unwrap(), 0.0, 1e-8);
    for m in &measured[1..] {
        let sample_peak_dbfs = 20.0 * m.track.peak.log10();
        let true_peak_dbtp = m.track_metrics.true_peak_dbtp.unwrap();
        assert_near(sample_peak_dbfs, -9.0309, 0.0001);
        assert_near(true_peak_dbtp, -6.0206, 0.2);
        // Independent FFmpeg EBU R128 on both quarter-rate signals: -2.7 LUFS.
        assert_near(m.track_metrics.integrated_lufs.unwrap(), -2.7, 0.15);
        assert!(true_peak_dbtp - sample_peak_dbfs > 2.8);
        assert_eq!(
            m.tags()["REPLAYGAIN_TRACK_PEAK"],
            [format!("{:.8}", m.track.peak)]
        );
        assert_eq!(m.tags().len(), 2);
    }
}

#[test]
fn album_does_not_claim_unmeasured_peaks_and_silence_is_not_zero_db() {
    let low = Signal {
        rate: 48_000,
        frames: 48_000,
        wave: Wave::QuarterRate(0.5),
        integer: false,
    };
    let high = Signal {
        rate: 192_000,
        frames: 192_000,
        wave: Wave::Sine1k,
        integer: true,
    };
    let silence = Signal {
        wave: Wave::Silence,
        ..high
    };
    let values = measure(&[low, high, silence], true);
    assert_eq!(values[2].track.peak, 0.0);
    assert_eq!(values[2].track_metrics.integrated_lufs, None);
    assert_eq!(values[2].track_metrics.true_peak_dbtp, None);
    assert_eq!(values[2].track_metrics.dynamic_range_db, None);
    assert_eq!(values[1].track_metrics.true_peak_dbtp, None);
    assert!(values[1].track_metrics.integrated_lufs.is_some());
    assert!(values[1].track_metrics.dynamic_range_db.is_some());
    let album = values[0].album_metrics.unwrap();
    assert_eq!(album.true_peak_dbtp, None);
    assert!(album.integrated_lufs.is_some());
    assert_near(
        album.dynamic_range_db.unwrap(),
        values[..2]
            .iter()
            .map(|m| m.track_metrics.dynamic_range_db.unwrap())
            .sum::<f64>()
            / 2.0,
        1e-12,
    );

    let with_silence = measure(&[low, silence], true);
    assert_eq!(
        with_silence[0].album_metrics.unwrap().true_peak_dbtp,
        with_silence[0].track_metrics.true_peak_dbtp
    );
}

#[test]
fn tail_oversampling_does_not_add_loudness_frames_or_change_legacy_peak() {
    let signal = Signal {
        rate: 48_000,
        frames: 19_184,
        wave: Wave::LastPair,
        integer: true,
    };
    let m = measure(&[signal], false)[0];
    assert_eq!(m.track.peak, 0.5);
    assert!(m.track_metrics.true_peak_dbtp.unwrap() > -5.5);
    assert_eq!(m.track_metrics.integrated_lufs, None);
    assert_eq!(m.track.db, None);
    assert!(!m.tags().contains_key("REPLAYGAIN_TRACK_GAIN"));
}
