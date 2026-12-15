//! DST frame decoding for stereo and five-channel DSD64 with one shared
//! segment and table mapping, with literal or second-order Rice-coded tables.
//! Plain frames also support other interleaved DSD64 layouts.
//! No history carries between frames.

use std::io::{self, ErrorKind};

pub(super) const BYTES_PER_CHANNEL: usize = 4704;
const MAX_CODED_CHANNELS: usize = 5;

pub(super) fn supports_coded_channels(channels: usize) -> bool {
    matches!(channels, 2 | 5)
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, reason)
}

struct Bits<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl Bits<'_> {
    fn read(&mut self, n: usize) -> io::Result<u32> {
        if n > self.left() {
            return Err(invalid("truncated DST frame header"));
        }
        Ok(self.code(n))
    }

    fn left(&self) -> usize {
        (self.bytes.len() * 8).saturating_sub(self.offset)
    }

    // The arithmetic code is zero-extended; header fields are not.
    fn code(&mut self, n: usize) -> u32 {
        let mut value = 0;
        for _ in 0..n {
            let byte = self.bytes.get(self.offset / 8).copied().unwrap_or(0);
            value = (value << 1) | u32::from((byte >> (7 - self.offset % 8)) & 1);
            self.offset += 1;
        }
        value
    }

    fn rice(&mut self, parameter: usize) -> io::Result<i32> {
        let mut quotient = 0;
        while self.read(1)? == 0 {
            quotient += 1;
            // A legal table entry and its bounded predictor cannot
            // produce a larger residual, even at Rice parameter zero.
            if quotient > 1024 {
                return Err(invalid("DST table residual out of range"));
            }
        }
        let magnitude = (quotient << parameter) + self.read(parameter)? as i32;
        if magnitude != 0 && self.read(1)? != 0 {
            Ok(-magnitude)
        } else {
            Ok(magnitude)
        }
    }
}

#[derive(Clone, Copy)]
enum TableKind {
    Filter,
    Probability,
}

impl TableKind {
    fn literal(self, bits: &mut Bits<'_>) -> io::Result<i32> {
        match self {
            Self::Filter => Ok((bits.read(9)? as i32 + 256) % 512 - 256),
            Self::Probability => Ok(bits.read(7)? as i32 + 1),
        }
    }

    fn read(self, bits: &mut Bits<'_>) -> io::Result<Vec<i32>> {
        let length = bits.read(match self {
            Self::Filter => 7,
            Self::Probability => 6,
        })? as usize
            + 1;
        if matches!(self, Self::Probability) && length == 1 {
            return Ok(vec![128]);
        }
        let mut values = Vec::with_capacity(length);
        if bits.read(1)? == 0 {
            for _ in 0..length {
                values.push(self.literal(bits)?);
            }
            return Ok(values);
        }
        match bits.read(2)? {
            1 => {}
            3 => return Err(invalid("invalid DST table predictor")),
            _ => {
                return Err(io::Error::new(
                    ErrorKind::Unsupported,
                    "only second-order DST table coding is supported",
                ))
            }
        }
        let taps = &[-16, 8];
        if taps.len() >= length {
            return Err(invalid("DST table predictor exceeds order"));
        }
        for _ in taps {
            values.push(self.literal(bits)?);
        }
        let rice = bits.read(3)? as usize;
        let valid = match self {
            Self::Filter => -256..=255,
            Self::Probability => 1..=128,
        };
        while values.len() < length {
            let difference = bits.rice(rice)?;
            let estimate: i32 = values.iter().rev().zip(taps).map(|(a, b)| a * b).sum();
            let value = difference - (estimate + 4).div_euclid(8);
            if !valid.contains(&value) {
                return Err(invalid("DST reconstructed table entry out of range"));
            }
            values.push(value);
        }
        Ok(values)
    }
}

struct Predictor(Vec<[i32; 256]>);

impl Predictor {
    fn from_taps(taps: &[i32]) -> Self {
        // A table represents the contributions of eight consecutive
        // history bits. Accumulate in i32 before the format's i16 wrap.
        let rows = taps
            .chunks(8)
            .map(|chunk| {
                std::array::from_fn(|history| {
                    chunk
                        .iter()
                        .enumerate()
                        .map(|(i, &gain)| if history >> i & 1 == 0 { -gain } else { gain })
                        .sum()
                })
            })
            .collect();
        Self(rows)
    }

    fn estimate(&self, history: u128) -> i16 {
        let value: i32 = self
            .0
            .iter()
            .zip(history.to_le_bytes())
            .map(|(table, byte)| table[usize::from(byte)])
            .sum();
        value as i16
    }
}

struct Arithmetic<'a> {
    range: u32,
    point: u32,
    bits: Bits<'a>,
}

impl Arithmetic<'_> {
    fn start(mut bits: Bits<'_>) -> io::Result<Arithmetic<'_>> {
        if bits.code(1) != 0 {
            return Err(invalid("invalid DST arithmetic prefix"));
        }
        let point = bits.code(12);
        if point >= 4095 {
            return Err(invalid("DST arithmetic point out of range"));
        }
        Ok(Arithmetic {
            range: 4095,
            point,
            bits,
        })
    }

    fn next(&mut self, probability: u32) -> u8 {
        let base = (self.range >> 8) | ((self.range >> 7) & 1);
        let zero = base * probability;
        let one = self.range - zero;
        let bit = self.point < one;
        if bit {
            self.range = one;
        } else {
            self.range = zero;
            self.point -= one;
        }
        while self.range < 2048 {
            self.range <<= 1;
            self.point = (self.point << 1) | self.bits.code(1);
        }
        u8::from(bit)
    }
}

pub(super) fn decode(frame: &[u8], channels: usize, out: &mut [u8]) -> io::Result<()> {
    let [header, data @ ..] = frame else {
        return Err(invalid("empty DST frame"));
    };
    if data.is_empty() {
        return Err(invalid("short DST frame"));
    }
    if header & 128 == 0 {
        if header & 63 != 0 {
            return Err(invalid("invalid plain DST frame stuffing"));
        }
        let take = out.len().min(data.len());
        out[..take].copy_from_slice(&data[..take]);
        out[take..].fill(0);
        return Ok(());
    }
    // Coded, shared filter/probability segmentation, one segment for
    // all channels, shared mapping, and one table for every channel.
    if !supports_coded_channels(channels) || header & 0xfc != 0xfc {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "DST coded frames require stereo or five channels with one shared segment and mapping",
        ));
    }
    let mut bits = Bits {
        bytes: frame,
        offset: 6,
    };
    let mut half_prob = [false; MAX_CODED_CHANNELS];
    for flag in &mut half_prob[..channels] {
        *flag = bits.read(1)? != 0;
    }
    let filter = TableKind::Filter.read(&mut bits)?;
    let probabilities = TableKind::Probability.read(&mut bits)?;
    let prediction = Predictor::from_taps(&filter);
    let mut code = Arithmetic::start(bits)?;
    let x_probability = ((filter[0] as u8).reverse_bits() >> 1) + 1;
    code.next(u32::from(x_probability));
    let mut history = [u128::from_le_bytes([0xaa; 16]); MAX_CODED_CHANNELS];
    out.fill(0);
    for i in 0..BYTES_PER_CHANNEL * 8 {
        for ch in 0..channels {
            let sample = prediction.estimate(history[ch]);
            let probability = if half_prob[ch] && i < filter.len() {
                128
            } else {
                let bin = (usize::from(sample.unsigned_abs()) >> 3).min(probabilities.len() - 1);
                probabilities[bin] as u32
            };
            let bit = u8::from(sample < 0) ^ code.next(probability);
            history[ch] = (history[ch] << 1) | u128::from(bit);
            out[(i / 8) * channels + ch] |= bit << (7 - i % 8);
        }
    }
    if code.bits.left() > 7 {
        return Err(invalid("unused bytes in DST arithmetic payload"));
    }
    Ok(())
}
