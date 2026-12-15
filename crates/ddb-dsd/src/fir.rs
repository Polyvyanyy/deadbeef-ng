use ddb_plugin_api::{AudioMut, Encoding, Format};
use std::{f64::consts::PI, io};

fn bad(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn low_pass(n: usize, cutoff: f64) -> Vec<f64> {
    let mid = (n - 1) as f64 / 2.0;
    let mut taps: Vec<_> = (0..n)
        .map(|i| {
            let x = i as f64 - mid;
            let sinc = if x == 0.0 {
                2.0 * cutoff
            } else {
                (2.0 * PI * cutoff * x).sin() / (PI * x)
            };
            let a = 2.0 * PI * i as f64 / (n - 1) as f64;
            sinc * (0.42 - 0.5 * a.cos() + 0.08 * (2.0 * a).cos())
        })
        .collect();
    let sum = taps.iter().sum::<f64>();
    for tap in &mut taps {
        *tap /= sum;
    }
    taps
}

struct Stage {
    taps: Vec<f64>,
    ring: Vec<f64>,
    cursor: usize,
    phase: bool,
}

// The next write index is also the oldest group. Splitting there preserves
// chronological tap order without indexing the ring modulo its length per tap.
fn history<T>(ring: &[T], cursor: usize, channels: usize) -> impl Iterator<Item = &[T]> {
    let (head, tail) = ring.split_at(cursor);
    tail.chunks_exact(channels)
        .chain(head.chunks_exact(channels))
}

/// Streaming 64-bit FIR decimator. The first stage processes byte groups using
/// an exact lookup of the weighted sum of eight one-bit samples. Further stages
/// halve the sample rate with anti-aliasing. State is kept across read blocks.
pub struct Fir {
    rate: u32,
    channels: usize,
    tables: Vec<[f64; 256]>,
    bytes: Vec<u8>,
    cursor: usize,
    stages: Vec<Stage>,
    work: Vec<f64>,
    divisor: usize,
    phase: usize,
    gain: f64,
    playback_soft_clip: bool,
}

impl Fir {
    pub fn new(dsd: Format, divisor: u32, cutoff_hz: f64, gain_db: f64) -> io::Result<Self> {
        dsd.validate()?;
        if dsd.encoding != Encoding::DsdMsb
            || (!divisor.is_power_of_two() || !(8..=256).contains(&divisor))
            || dsd.channels > 6
            || dsd.rate % divisor != 0
            || !cutoff_hz.is_finite()
            || cutoff_hz <= 0.0
            || cutoff_hz >= f64::from(dsd.rate / divisor) * 0.48
            || !(0.0..=6.0).contains(&gain_db)
        {
            return Err(bad("invalid DSD FIR specification"));
        }
        let channels = usize::from(dsd.channels);
        let first_cutoff = if divisor == 8 {
            cutoff_hz
        } else {
            f64::from(dsd.rate) / 24.0
        };
        // A narrow output cutoff at a high DSD rate needs longer support.
        let n = ((f64::from(dsd.rate) * 7.0 / first_cutoff).ceil() as usize)
            .clamp(256, 8192)
            .div_ceil(8)
            * 8;
        let taps = low_pass(n, first_cutoff / f64::from(dsd.rate));
        let tables = taps
            .chunks_exact(8)
            .map(|h| {
                std::array::from_fn(|byte| {
                    h.iter()
                        .enumerate()
                        .map(|(bit, mul)| {
                            if byte & (0x80 >> bit) == 0 {
                                -*mul
                            } else {
                                *mul
                            }
                        })
                        .sum()
                })
            })
            .collect();
        let mut stages = Vec::new();
        let mut rate = dsd.rate / 8;
        while rate > dsd.rate / divisor {
            let nyquist = f64::from(rate) / 4.0;
            let cut = if rate / 2 == dsd.rate / divisor {
                cutoff_hz
            } else {
                nyquist * 0.75
            };
            let len =
                ((7.0 * f64::from(rate) / (nyquist - cut)).ceil() as usize).clamp(63, 2047) | 1;
            stages.push(Stage {
                taps: low_pass(len, cut / f64::from(rate)),
                ring: vec![0.0; len * channels],
                cursor: 0,
                phase: false,
            });
            rate /= 2;
        }
        Ok(Self {
            rate,
            channels,
            tables,
            bytes: vec![0x69; n / 8 * channels],
            cursor: 0,
            stages,
            work: vec![0.0; channels],
            divisor: divisor as usize,
            phase: 0,
            gain: 10.0_f64.powf(gain_db / 20.0),
            playback_soft_clip: false,
        })
    }

    pub(super) fn enable_playback_soft_clip(&mut self) {
        self.playback_soft_clip = true;
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// Linear-phase group delay in native DSD bits per channel.
    pub fn delay_bits(&self) -> f64 {
        let delay = (self.tables.len() * 8 - 1) as f64 / 2.0;
        self.stages.iter().enumerate().fold(delay, |d, (i, s)| {
            d + ((s.taps.len() - 1) / 2 * (8 << i)) as f64
        })
    }

    pub fn reset(&mut self) {
        self.bytes.fill(0x69);
        self.cursor = 0;
        self.phase = 0;
        for stage in &mut self.stages {
            stage.ring.fill(0.0);
            stage.cursor = 0;
            stage.phase = false;
        }
    }

    /// Convert all complete interleaved input byte groups. The output must be
    /// large enough for the corresponding decimated PCM frames. Input tail
    /// padding and presentation delay are handled by the caller.
    pub fn push(&mut self, input: &[u8], mut output: AudioMut<'_>) -> io::Result<usize> {
        let ch = self.channels;
        if input.len() % ch != 0 {
            return Err(bad("partial DSD channel group"));
        }
        let capacity = match &output {
            AudioMut::F32(b) => b.len(),
            AudioMut::S32(b) => b.len(),
            _ => return Err(bad("FIR needs PCM output")),
        };
        let groups = input.len() / ch;
        let byte_divisor = self.divisor / 8;
        let needed = (groups + self.phase) / byte_divisor;
        if needed > capacity / ch {
            return Err(bad("FIR output too short"));
        }
        self.phase = (groups + self.phase) % byte_divisor;
        let mut written = 0;
        for group in input.chunks_exact(ch) {
            self.bytes[self.cursor..self.cursor + ch].copy_from_slice(group);
            self.cursor = (self.cursor + ch) % self.bytes.len();
            self.work.fill(0.0);
            for (table, bytes) in self
                .tables
                .iter()
                .zip(history(&self.bytes, self.cursor, ch))
            {
                for (v, &byte) in self.work.iter_mut().zip(bytes) {
                    *v += table[usize::from(byte)];
                }
            }
            let mut ready = true;
            for s in &mut self.stages {
                s.ring[s.cursor..s.cursor + ch].copy_from_slice(&self.work);
                s.cursor = (s.cursor + ch) % s.ring.len();
                s.phase = !s.phase;
                if s.phase {
                    ready = false;
                    break;
                }
                self.work.fill(0.0);
                for (coef, samples) in s.taps.iter().zip(history(&s.ring, s.cursor, ch)) {
                    for (v, &sample) in self.work.iter_mut().zip(samples) {
                        *v += coef * sample;
                    }
                }
            }
            if ready {
                for v in &self.work {
                    let value = v * self.gain;
                    let value = if self.playback_soft_clip {
                        playback_soft_clip(value)
                    } else {
                        value.clamp(-1.0, 1.0)
                    };
                    match &mut output {
                        AudioMut::F32(b) => b[written] = value as f32,
                        AudioMut::S32(b) => b[written] = (value * 2_147_483_648.0).round() as i32,
                        _ => return Err(bad("FIR needs PCM output")),
                    }
                    written += 1;
                }
            }
        }
        Ok(written / ch)
    }
}

fn playback_soft_clip(sample: f64) -> f64 {
    const KNEE: f64 = 0.875;
    const HEADROOM: f64 = 1.0 - KNEE;
    let over = sample.abs() - KNEE;
    if over <= 0.0 {
        sample
    } else {
        // Continuous value and slope at the knee. The remaining headroom
        // is approached smoothly, rather than hitting a hard ceiling.
        (KNEE + HEADROOM * (over / (HEADROOM + over))).copysign(sample)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> Format {
        Format {
            rate: 2_822_400,
            channels: 1,
            channel_mask: 4,
            encoding: Encoding::DsdMsb,
        }
    }

    #[test]
    fn wrapped_history_keeps_tap_order_and_channel_groups() {
        const ROWS: usize = 17;
        for channels in 1..=6 {
            let ring: Vec<_> = (0..ROWS * channels).collect();
            for cursor in (0..ring.len()).step_by(channels) {
                let mut rows = history(&ring, cursor, channels);
                for tap in 0..ROWS {
                    let at = (cursor + tap * channels) % ring.len();
                    assert_eq!(rows.next(), Some(&ring[at..at + channels]));
                }
                assert_eq!(rows.next(), None);
            }
        }
    }

    #[test]
    fn fir_split_matches_whole_and_is_not_16_bit() {
        let mut one = Fir::new(source(), 16, 30_000.0, 0.0).unwrap();
        let mut split = Fir::new(source(), 16, 30_000.0, 0.0).unwrap();
        let input: Vec<_> = (0..1600)
            .map(|i| if i % 13 == 1 { 0x6b } else { 0x69 })
            .collect();
        let (mut expected, mut got) = ([0; 800], [0; 800]);
        assert_eq!(one.push(&input, AudioMut::S32(&mut expected)).unwrap(), 800);
        assert_eq!(split.push(&input[..3], AudioMut::S32(&mut got)).unwrap(), 1);
        assert_eq!(
            split
                .push(&input[3..], AudioMut::S32(&mut got[1..]))
                .unwrap(),
            799
        );
        assert_eq!(expected, got);
        assert!(got[500..].iter().any(|n| n & 0xffff != 0));
    }
    #[test]
    fn explicit_playback_knee_is_symmetric_smooth_and_bounded() {
        let shape = super::playback_soft_clip;
        for x in [-0.875, -0.125, 0.0, 0.25, 0.875] {
            assert_eq!(shape(x), x);
        }
        let h = 1.0e-7;
        assert!(((shape(0.875 + h) - shape(0.875)) / h - 1.0).abs() < 1.0e-5);
        let (mut prior, mut over) = (0.875, 0.9);
        while over <= 16.0 {
            let y = shape(over);
            assert!(prior < y && y < 1.0);
            assert_eq!(shape(-over), -y);
            prior = y;
            over += 0.1;
        }
    }

    #[test]
    fn idle_rejects_the_high_frequency_carrier() {
        let mut fir = Fir::new(source(), 32, 24_000.0, 0.0).unwrap();
        let mut output = [0.0; 512];
        fir.push(&[0x69; 2048], AudioMut::F32(&mut output)).unwrap();
        assert!(output[256..].iter().all(|x| x.abs() < 0.000_002));
    }
}
