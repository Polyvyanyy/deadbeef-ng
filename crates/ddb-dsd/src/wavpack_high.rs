//! WavPack DSD mode 3: a shared adaptive bit distribution driven by
//! independent fixed-point predictors for the stored channels.

use std::io::{self, ErrorKind, Read};

const CURVE_SIZE: usize = 256;
const FLOOR: i64 = 0x0001_0000;
const CEILING: i64 = 0x0100_00fe;
const MIDPOINT: i64 = 0x0080_8000;
const MIRROR: i64 = 0x0100_ffff;
const UNIT: i64 = 1 << 20;
const CURVE_RATE: u8 = 20;

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, reason)
}

fn field<const N: usize>(input: &mut &[u8]) -> io::Result<[u8; N]> {
    let mut value = [0; N];
    input
        .read_exact(&mut value)
        .map_err(|_| invalid("truncated WavPack DSD high payload"))?;
    Ok(value)
}

struct Distribution([i64; CURVE_SIZE]);

impl Distribution {
    fn seed(seed: u8) -> Self {
        fn soften(value: &mut i64, rounds: u64) {
            for _ in 0..rounds {
                if *value == FLOOR {
                    break;
                }
                *value -= (*value - FLOOR + 255) / 256;
            }
        }

        let mut bins = [0; CURVE_SIZE];
        let mut value = MIDPOINT;
        let mut pace = u64::from(seed) * 256;
        soften(&mut value, u64::from(seed));
        for i in 0..CURVE_SIZE / 2 {
            bins[i] = value;
            bins[CURVE_SIZE - 1 - i] = MIRROR - value;
            if value != FLOOR {
                pace += (pace * u64::from(CURVE_RATE) + 128) / 256;
                soften(&mut value, (pace + 64) / 128);
            }
        }
        Self(bins)
    }

    fn bin(&mut self, prediction: i64) -> &mut i64 {
        &mut self.0[((prediction >> 8) & 255) as usize]
    }
}

struct Interval {
    low: u32,
    high: u32,
    point: u32,
}

impl Interval {
    fn load(input: &mut &[u8]) -> io::Result<Self> {
        Ok(Self {
            low: 0,
            high: u32::MAX,
            point: u32::from_be_bytes(field(input)?),
        })
    }

    fn bit(&mut self, probability: &mut i64, input: &mut &[u8]) -> io::Result<bool> {
        // The lower interval represents one; probabilities use
        // eight fractional bits at the split, and sixteen for learning.
        let width = self.high - self.low;
        let split = self.low + (width >> 8) * ((*probability >> 16) as u32);
        let bit = self.point <= split;
        if bit {
            self.high = split;
        } else {
            self.low = split + 1;
        }
        let target = if bit { CEILING } else { FLOOR };
        *probability += (target - *probability) >> 8;
        while self.high >> 24 == self.low >> 24 {
            self.point = (self.point << 8) | u32::from(field::<1>(input)?[0]);
            self.low <<= 8;
            self.high = (self.high << 8) | 0xff;
        }
        Ok(bit)
    }
}

fn smooth(current: &mut i64, goal: i64, shift: u32) -> i64 {
    let change = (goal - *current) >> shift;
    *current += change;
    change
}

#[derive(Default)]
struct Predictor {
    signal: i64,
    envelope: [i64; 4],
    motion: i64,
    coefficient: i64,
}

impl Predictor {
    fn load(input: &mut &[u8]) -> io::Result<Self> {
        let [signal, a, b, c, d, lo, hi] = field(input)?;
        let fixed = |x| i64::from(x) << 12;
        Ok(Self {
            signal: fixed(signal),
            envelope: [a, b, c, d].map(fixed),
            motion: 0,
            coefficient: i64::from(i16::from_le_bytes([lo, hi])),
        })
    }

    fn estimate(&self) -> i64 {
        self.signal - self.envelope[3] + ((self.motion * self.coefficient) >> 2)
    }

    fn learn(&mut self, prediction: i64, bit: bool) {
        // A small change to the adaptive term is useful only if it
        // can move the estimate across the decision boundary.
        let tilt = self.motion * 8;
        let forward = prediction + tilt;
        let backward = prediction - tilt;
        if (forward < 0) != (backward < 0) {
            self.coefficient += if (forward < 0) == bit { 1 } else { -1 };
        }
        let signal = if bit { UNIT } else { 0 };
        smooth(&mut self.signal, signal, 6);
        let mut level = signal;
        let mut change = 0;
        for pole in &mut self.envelope {
            change = smooth(pole, level, 4);
            level = *pole;
        }
        smooth(&mut self.motion, change, 3);
    }

    fn end_byte(&mut self) {
        self.coefficient -= (self.coefficient + 512) >> 10;
    }
}

pub(super) fn decode(mut payload: &[u8], decoded_len: usize, stereo: bool) -> io::Result<Vec<u8>> {
    let [seed, slope] = field(&mut payload)?;
    if slope != CURVE_RATE {
        return Err(invalid("invalid WavPack DSD high probability curve"));
    }
    let mut channels = [Predictor::load(&mut payload)?, Predictor::default()];
    let stored_channels = if stereo {
        channels[1] = Predictor::load(&mut payload)?;
        2
    } else {
        1
    };
    let mut model = Distribution::seed(seed);
    let mut interval = Interval::load(&mut payload)?;
    let mut decoded = vec![0; decoded_len];
    for samples in decoded.chunks_exact_mut(stored_channels) {
        // Channels alternate for each bit within a byte frame, not
        // after the entire left octet has been decoded.
        for _ in 0..8 {
            for (predictor, octet) in channels.iter_mut().zip(&mut *samples) {
                let prediction = predictor.estimate();
                let bit = interval.bit(model.bin(prediction), &mut payload)?;
                *octet = *octet << 1 | u8::from(bit);
                predictor.learn(prediction, bit);
            }
        }
        for predictor in &mut channels[..stored_channels] {
            predictor.end_byte();
        }
    }
    Ok(decoded)
}
