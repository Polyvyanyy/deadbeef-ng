use ddb_dsd::{PcmDecoder, PcmPlaybackOptions};
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format, TrackRange};
use std::io;

struct Dsd {
    rate: u32,
    pos: u64,
    bits: u64,
    known: bool,
    group: usize,
}
impl Decoder for Dsd {
    fn format(&self) -> Format {
        Format {
            rate: self.rate,
            channels: 2,
            channel_mask: 3,
            encoding: Encoding::DsdMsb,
        }
    }
    fn position(&self) -> u64 {
        self.pos
    }
    fn total_frames(&self) -> Option<u64> {
        self.known.then_some(self.bits)
    }
    fn seek(&mut self, n: u64) -> io::Result<()> {
        if n > self.bits || n % 8 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid test seek",
            ));
        }
        self.pos = n;
        Ok(())
    }
    fn read(&mut self, b: AudioMut<'_>) -> io::Result<usize> {
        let AudioMut::Dsd(b) = b else {
            panic!("DSD expected");
        };
        let n = (self.bits - self.pos).min((b.len() / 2).min(self.group) as u64 * 8) as usize;
        for i in 0..n.div_ceil(8) {
            let at = self.pos / 8 + i as u64;
            b[i * 2] = if at % 197 < 74 { 0x71 } else { 0x69 };
            b[i * 2 + 1] = if at % 71 < 40 { 0xea } else { 0x69 };
        }
        if n % 8 != 0 {
            let i = (n / 8) * 2;
            let mask = 0xff << (8 - n % 8);
            b[i] = (b[i] & mask) | (0x69 & !mask);
            b[i + 1] = (b[i + 1] & mask) | (0x69 & !mask);
        }
        self.pos += n as u64;
        Ok(n)
    }
}
#[test]
fn compensated_presentation_seeks_bit_identically_and_preserves_rate() {
    let bits = 65_537;
    let source = || {
        Box::new(Dsd {
            rate: 2_822_400,
            pos: 0,
            bits,
            known: true,
            group: 83,
        })
    };
    let mut d = PcmDecoder::for_playback(source()).unwrap();
    let n = bits.div_ceil(32);
    assert_eq!(d.total_frames(), Some(n));
    let left = d.map_range(TrackRange::new(0, Some(33)).unwrap()).unwrap();
    let right = d
        .map_range(TrackRange::new(33, Some(bits)).unwrap())
        .unwrap();
    assert_eq!(left.end, Some(right.start));
    assert_eq!(right.end, Some(n));
    assert_eq!(
        d.format(),
        Format {
            rate: 88_200,
            channels: 2,
            channel_mask: 3,
            encoding: Encoding::F32
        }
    );
    let mut linear = Vec::new();
    let mut b = [0.0; 3014];
    loop {
        let frames = d.read(AudioMut::F32(&mut b)).unwrap();
        if frames == 0 {
            break;
        }
        linear.extend_from_slice(&b[..frames * 2]);
    }
    assert_eq!(linear.len(), n as usize * 2);
    assert!(linear.iter().any(|&x| x.abs() > 0.001));
    for pos in [1029, 19, 1700, 0, n - 25] {
        d.seek(pos).unwrap();
        assert_eq!(d.position(), pos);
        let mut result = Vec::new();
        while result.len() < 50 {
            let count = d.read(AudioMut::F32(&mut b[..50 - result.len()])).unwrap();
            assert_ne!(count, 0);
            result.extend_from_slice(&b[..count * 2]);
        }
        assert_eq!(
            result,
            linear[pos as usize * 2..pos as usize * 2 + 50],
            "seek at {pos}"
        );
    }
    assert_eq!(d.read(AudioMut::F32(&mut b)).unwrap(), 0);
}

#[test]
fn unknown_length_odd_tail_is_bounded_and_dsd512_uses_f32() {
    let bits = 11_997;
    let mut d = PcmDecoder::for_playback(Box::new(Dsd {
        rate: 22_579_200,
        pos: 0,
        bits,
        known: false,
        group: 29,
    }))
    .unwrap();
    assert_eq!(d.total_frames(), None);
    assert_eq!(d.format().rate, 88_200);
    assert_eq!(d.format().encoding, Encoding::F32);
    let mut b = [0.0; 42];
    let mut count = 0;
    loop {
        let n = d.read(AudioMut::F32(&mut b)).unwrap();
        if n == 0 {
            break;
        }
        count += n as u64;
    }
    assert_eq!(count, bits.div_ceil(256));
    assert_eq!(d.total_frames(), Some(count));
}

#[test]
fn dsd_analysis_reports_its_own_clock_and_shared_range_boundary() {
    for base in [2_822_400, 3_072_000] {
        for multiple in [1, 2, 4, 8] {
            let rate = base * multiple;
            let bits = 8193;
            let (d, meta) = PcmDecoder::for_analysis(Box::new(Dsd {
                rate,
                pos: 0,
                bits,
                known: true,
                group: 17,
            }))
            .unwrap();
            assert_eq!(d.format().rate, base / 8);
            assert_eq!(d.format().encoding, Encoding::F32);
            assert_eq!(meta.source_bit_rate, rate);
            assert_eq!(meta.pcm_rate, base / 8);
            assert_eq!(meta.fir_cutoff_hz, 120_000.0);
            assert_eq!(
                d.total_frames(),
                Some(bits.div_ceil(u64::from(8 * multiple)))
            );
            let left = d.map_range(TrackRange::new(0, Some(123)).unwrap()).unwrap();
            let right = d
                .map_range(TrackRange::new(123, Some(bits)).unwrap())
                .unwrap();
            assert_eq!(left.end, Some(right.start));
            assert_eq!(right.end, d.total_frames());
        }
    }
    let rejected = PcmDecoder::for_analysis(Box::new(Dsd {
        rate: 2_800_000,
        pos: 0,
        bits: 100,
        known: true,
        group: 1,
    }));
    assert_eq!(rejected.err().unwrap().kind(), io::ErrorKind::Unsupported);
}

struct DsdTone {
    pos: u64,
    groups: Vec<u8>,
}

impl Decoder for DsdTone {
    fn format(&self) -> Format {
        Format {
            rate: 2_822_400,
            encoding: Encoding::DsdMsb,
            channels: 1,
            channel_mask: 4,
        }
    }
    fn position(&self) -> u64 {
        self.pos
    }
    fn total_frames(&self) -> Option<u64> {
        Some(self.groups.len() as u64 * 8)
    }
    fn seek(&mut self, to: u64) -> io::Result<()> {
        assert_eq!(to % 8, 0);
        self.pos = to;
        Ok(())
    }
    fn read(&mut self, out: AudioMut<'_>) -> io::Result<usize> {
        let AudioMut::Dsd(out) = out else {
            panic!("native bits expected")
        };
        let start = (self.pos / 8) as usize;
        let n = out.len().min(self.groups.len() - start);
        out[..n].copy_from_slice(&self.groups[start..start + n]);
        self.pos += n as u64 * 8;
        Ok(n * 8)
    }
}

#[test]
fn dsd_analysis_preserves_80khz_but_discloses_its_filtering() {
    // Generate a synthetic first-order sigma-delta stream with a known
    // amplitude at 5 kHz, at 80 kHz, and above the analysis FIR cutoff.
    let freqs = [5_000.0, 80_000.0, 150_000.0];
    let mut error = 0.0;
    let mut groups = vec![0; 35_280];
    for i in 0..groups.len() * 8 {
        let signal = freqs
            .iter()
            .map(|&f| 0.15 * (i as f64 * std::f64::consts::TAU * f / 2_822_400.0).sin())
            .sum::<f64>();
        error += signal;
        if error >= 0.0 {
            groups[i / 8] |= 0x80 >> (i % 8);
            error -= 1.0;
        } else {
            error += 1.0;
        }
    }
    let (mut d, meta) = PcmDecoder::for_analysis(Box::new(DsdTone { pos: 0, groups })).unwrap();
    let mut out = vec![0.0; d.total_frames().unwrap() as usize];
    let mut n = 0;
    while n < out.len() {
        let count = d.read(AudioMut::F32(&mut out[n..])).unwrap();
        assert_ne!(count, 0);
        n += count;
    }
    let stable = &out[3_528..31_752];
    let levels = freqs.map(|f| {
        let (cos, sin) = stable
            .iter()
            .enumerate()
            .fold((0.0, 0.0), |(c, s), (i, &v)| {
                let angle = i as f64 * std::f64::consts::TAU * f / f64::from(meta.pcm_rate);
                (
                    c + f64::from(v) * angle.cos(),
                    s + f64::from(v) * angle.sin(),
                )
            });
        2.0 * cos.hypot(sin) / stable.len() as f64
    });
    assert!((0.135..0.165).contains(&levels[0]), "{levels:?}");
    assert!((0.135..0.165).contains(&levels[1]), "{levels:?}");
    assert!(levels[2] < 0.005, "{levels:?}");
}

fn playback_options(divisor: u32, cutoff_hz: u32, gain_db: f64) -> PcmPlaybackOptions {
    PcmPlaybackOptions {
        divisor,
        cutoff_hz,
        gain_db,
    }
}

fn analytic_dsd(tones: &[(f64, f64)]) -> Box<dyn Decoder> {
    // Original deterministic first-order sigma-delta test signal. The
    // PCM oracle below only projects onto known analytic frequencies.
    let mut error = 0.0;
    let mut groups = vec![0; 35_280];
    for i in 0..groups.len() * 8 {
        let value = tones
            .iter()
            .map(|&(peak, hz)| peak * (std::f64::consts::TAU * hz * i as f64 / 2_822_400.0).sin())
            .sum::<f64>();
        error += value;
        if error >= 0.0 {
            groups[i / 8] |= 0x80 >> (i % 8);
            error -= 1.0;
        } else {
            error += 1.0;
        }
    }
    Box::new(DsdTone { pos: 0, groups })
}

fn read_presentation(source: &mut dyn Decoder) -> Vec<f32> {
    assert_eq!(source.format().encoding, Encoding::F32);
    let mut data =
        vec![0.0; source.total_frames().unwrap() as usize * usize::from(source.format().channels)];
    let mut at = 0;
    while at < data.len() {
        let n = source.read(AudioMut::F32(&mut data[at..])).unwrap();
        assert_ne!(n, 0);
        at += n * usize::from(source.format().channels);
    }
    let mut end = [0.0; 6];
    assert_eq!(source.read(AudioMut::F32(&mut end)).unwrap(), 0);
    data
}

fn projection(data: &[f32], rate: u32, hz: f64) -> f64 {
    let margin = (rate / 100) as usize;
    let steady = &data[margin..data.len() - margin];
    let (i, q) = steady
        .iter()
        .enumerate()
        .fold((0.0, 0.0), |(i, q), (n, &y)| {
            let a = std::f64::consts::TAU * hz * n as f64 / f64::from(rate);
            let (s, c) = a.sin_cos();
            (i + f64::from(y) * c, q + f64::from(y) * s)
        });
    2.0 * i.hypot(q) / steady.len() as f64
}

#[test]
fn explicit_playback_rejects_bad_cutoffs_rates_and_gains_without_substitution() {
    let input = Format {
        rate: 2_822_400,
        channels: 2,
        channel_mask: 3,
        encoding: Encoding::DsdMsb,
    };
    assert_eq!(
        PcmPlaybackOptions::CUTOFF_PRESETS_HZ,
        [24_000, 30_000, 40_000, 50_000]
    );
    for (divisor, rate) in [(8, 352_800), (16, 176_400), (32, 88_200)] {
        for cutoff in PcmPlaybackOptions::CUTOFF_PRESETS_HZ {
            let opt = playback_options(divisor, cutoff, 1.5);
            if divisor == 32 && cutoff == 50_000 {
                assert_eq!(
                    opt.validate(input).unwrap_err().kind(),
                    io::ErrorKind::InvalidInput
                );
            } else {
                assert_eq!(opt.validate(input).unwrap(), rate);
            }
        }
    }
    for options in [
        playback_options(0, 30_000, 0.0),
        playback_options(64, 30_000, 0.0),
        playback_options(32, 42_336, 0.0), // exactly 48% of the PCM clock
        playback_options(8, 23_999, 0.0),
        playback_options(8, 50_001, 0.0),
        playback_options(8, 30_000, -0.1),
        playback_options(8, 30_000, 6.0001),
        playback_options(8, 30_000, f64::NAN),
        playback_options(8, 30_000, f64::INFINITY),
    ] {
        assert_eq!(
            options.validate(input).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
    let dsd512 = Format {
        rate: 22_579_200,
        ..input
    };
    assert_eq!(
        playback_options(32, 50_000, 6.0).validate(dsd512).unwrap(),
        705_600
    );
    assert_eq!(
        playback_options(16, 30_000, 0.0)
            .validate(dsd512)
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );
    let family48 = Format {
        rate: 3_072_000,
        ..input
    };
    assert_eq!(
        playback_options(8, 50_000, 6.0).validate(family48).unwrap(),
        384_000
    );
    let non_integral = Format {
        rate: 2_822_401,
        ..input
    };
    assert_eq!(
        playback_options(16, 30_000, 0.0)
            .validate(non_integral)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn explicit_dsd_fir_follows_cutoff_gain_and_does_not_narrow_pcm() {
    let tones = [(0.10, 5_000.0), (0.10, 37_000.0), (0.10, 70_000.0)];
    let mut narrow = PcmDecoder::for_playback_with_options(
        analytic_dsd(&tones),
        playback_options(32, 24_000, 0.0),
    )
    .unwrap();
    let low = read_presentation(&mut narrow);
    let p5 = projection(&low, 88_200, 5_000.0);
    assert!((p5 - 0.10).abs() < 0.003, "{p5}");
    let stopband = projection(&low, 88_200, 37_000.0);
    assert!(stopband < 0.001);
    // 70 kHz would alias to 18.2 kHz without anti-alias filtering.
    let alias = projection(&low, 88_200, 18_200.0);
    assert!(alias < 0.001);

    let mut wide = PcmDecoder::for_playback_with_options(
        analytic_dsd(&tones),
        playback_options(16, 50_000, 6.0),
    )
    .unwrap();
    let high = read_presentation(&mut wide);
    let ratio_db = 20.0 * (projection(&high, 176_400, 5_000.0) / p5).log10();
    assert!((ratio_db - 6.0).abs() < 0.12, "{ratio_db}");
    let pass37 = projection(&high, 176_400, 37_000.0);
    assert!((0.188..0.212).contains(&pass37));
    let high_stop = projection(&high, 176_400, 70_000.0);
    assert!(high_stop < 0.002);
    eprintln!("24 kHz: 5k={p5:.7}, 37k={stopband:.7}, 18.2k alias={alias:.7}; 50 kHz: gain={ratio_db:.4}dB, 37k={pass37:.7}, 70k={high_stop:.7}");
    assert!(high
        .iter()
        .any(|&value| ((value * 32768.0).round() - value * 32768.0).abs() > 0.05));
}

#[test]
fn explicit_playback_soft_limits_and_seeks_without_changing_automatic_output() {
    let tones = [(0.85, 5_000.0)];
    let mut soft = PcmDecoder::for_playback_with_options(
        analytic_dsd(&tones),
        playback_options(32, 30_000, 6.0),
    )
    .unwrap();
    let samples = read_presentation(&mut soft);
    assert!(samples.iter().all(|x| x.is_finite() && x.abs() < 1.0));
    let peak = samples.iter().map(|&x| x.abs()).fold(0.0, f32::max);
    assert!(peak > 0.97, "{peak}");
    assert!(samples.iter().any(|&x| (0.90..0.96).contains(&x)));
    assert!(samples.iter().any(|&x| (-0.96..-0.90).contains(&x)));
    let mut hard = PcmDecoder::new(analytic_dsd(&tones), 32, 30_000.0, 6.0, Encoding::F32).unwrap();
    let fixed = read_presentation(&mut hard);
    assert!(fixed.contains(&1.0) && fixed.contains(&-1.0));
    assert!(samples
        .iter()
        .zip(&fixed)
        .filter(|&(_, &original)| original.abs() <= 0.875)
        .all(|(&limited, &original)| limited == original));

    // Auto must continue using its prior 88.2-kHz presentation and
    // legacy output policy rather than implicitly selecting the new guard.
    let loud = [(0.94, 5_000.0)];
    let mut auto = PcmDecoder::for_playback(analytic_dsd(&loud)).unwrap();
    let mut prior = PcmDecoder::new(analytic_dsd(&loud), 32, 30_000.0, 0.0, Encoding::F32).unwrap();
    assert_eq!(read_presentation(&mut auto), read_presentation(&mut prior));

    for divisor in [8, 16, 32] {
        let input = || {
            Box::new(Dsd {
                rate: 2_822_400,
                pos: 0,
                bits: 65_537,
                known: true,
                group: 83,
            })
        };
        let mut d =
            PcmDecoder::for_playback_with_options(input(), playback_options(divisor, 40_000, 3.0))
                .unwrap();
        assert_eq!(d.format().rate, 2_822_400 / divisor);
        let linear = read_presentation(&mut d);
        let boundary = 137;
        let a = d
            .map_range(TrackRange::new(0, Some(boundary)).unwrap())
            .unwrap();
        let b = d
            .map_range(TrackRange::new(boundary, Some(65_537)).unwrap())
            .unwrap();
        assert_eq!(a.end, Some(b.start));
        assert_eq!(b.end, Some(65_537u64.div_ceil(u64::from(divisor))));
        for pos in [419, 3, 989, 17, b.end.unwrap() - 25] {
            d.seek(pos).unwrap();
            let mut x = [0.0; 50];
            let mut at = 0;
            while at < x.len() {
                let read = d.read(AudioMut::F32(&mut x[at..])).unwrap();
                assert_ne!(read, 0);
                at += 2 * read;
            }
            assert_eq!(
                &x,
                &linear[pos as usize * 2..pos as usize * 2 + 50],
                "divisor {divisor}, frame {pos}"
            );
        }
    }
}
