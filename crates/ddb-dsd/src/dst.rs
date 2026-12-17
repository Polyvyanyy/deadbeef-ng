//! DST frame decoding for one to six channels with literal or Rice-coded
//! tables with shared or independent segmentation and mappings.
//! No history carries between frames.

use std::io::{self, ErrorKind};

pub(super) const BYTES_PER_CHANNEL: usize = 4704;
const MAX_CODED_CHANNELS: usize = 6;

pub(super) fn supports_coded_channels(channels: usize) -> bool {
    (1..=MAX_CODED_CHANNELS).contains(&channels)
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
        let taps: &[i32] = match (self, bits.read(2)?) {
            (_, 0) => &[-8],
            (_, 1) => &[-16, 8],
            (Self::Filter, 2) => &[-9, -5, 6],
            (Self::Probability, 2) => &[-24, 24, -8],
            _ => return Err(invalid("invalid DST table predictor")),
        };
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

// ISO/IEC 14496-3 Amendment 6: explicit lengths are in byte multiples.
type Geometry = Vec<Vec<usize>>;
fn segments(
    bits: &mut Bits<'_>,
    channels: usize,
    frame_bytes: usize,
    minimum: usize,
    max_count: usize,
) -> io::Result<Geometry> {
    let shared = bits.read(1)? != 0;
    let mut resolution = None;
    let mut geometry = Vec::with_capacity(channels);
    for _ in 0..if shared { 1 } else { channels } {
        let mut boundaries = Vec::new();
        let mut end = 0;
        while bits.read(1)? == 0 {
            if boundaries.len() >= max_count {
                return Err(invalid("too many DST segments"));
            }
            let capacity = frame_bytes
                .checked_sub(end + minimum)
                .ok_or_else(|| invalid("invalid DST segment geometry"))?;
            let units = match resolution {
                Some(units) => units,
                None => {
                    let max = frame_bytes - minimum;
                    let units = bits.read((usize::BITS - max.leading_zeros()) as usize)? as usize;
                    if !(1..=max).contains(&units) {
                        return Err(invalid("invalid DST segment resolution"));
                    }
                    resolution = Some(units);
                    units
                }
            };
            let max_length = capacity / units;
            let width = (usize::BITS - max_length.leading_zeros()) as usize;
            let length = bits.read(width)? as usize * units;
            if !(minimum..=capacity).contains(&length) {
                return Err(invalid("invalid DST segment length"));
            }
            end += length;
            boundaries.push(end * 8);
        }
        if boundaries.len() >= max_count {
            return Err(invalid("too many DST segments"));
        }
        boundaries.push(frame_bytes * 8);
        geometry.push(boundaries);
    }
    if shared {
        geometry.resize(channels, geometry[0].clone());
    }
    Ok(geometry)
}

fn mapping(bits: &mut Bits<'_>, channels: &Geometry) -> io::Result<(Geometry, usize)> {
    let shared = bits.read(1)? != 0;
    let mut mapping = Vec::with_capacity(channels.len());
    let mut count = 1usize;
    for (ch, geometry) in channels.iter().enumerate() {
        if ch != 0 && shared {
            let base: &Vec<usize> = &mapping[0];
            if geometry.len() != base.len() {
                return Err(invalid("shared DST mapping has different segment counts"));
            }
            mapping.push(base.clone());
            continue;
        }
        let mut table = Vec::with_capacity(geometry.len());
        for segment in 0..geometry.len() {
            if ch == 0 && segment == 0 {
                table.push(0);
            } else {
                let value = bits.read(count.ilog2() as usize + 1)? as usize;
                if value > count {
                    return Err(invalid("non-sequential DST table index"));
                }
                if value == count {
                    count += 1;
                }
                table.push(value);
            }
        }
        mapping.push(table);
    }
    Ok((mapping, count))
}

pub(super) fn decode(frame: &[u8], channels: usize, out: &mut [u8]) -> io::Result<()> {
    if !supports_coded_channels(channels) || out.len() % channels != 0 {
        return Err(invalid("invalid DST channel layout"));
    }
    let bits_per_channel = out.len() / channels * 8;
    if ![
        BYTES_PER_CHANNEL * 8,
        BYTES_PER_CHANNEL * 16,
        BYTES_PER_CHANNEL * 32,
    ]
    .contains(&bits_per_channel)
    {
        return Err(invalid("invalid DST frame geometry"));
    }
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
    let mut bits = Bits {
        bytes: frame,
        offset: 1,
    };
    let same_segmentation = bits.read(1)? != 0;
    let frame_bytes = bits_per_channel / 8;
    let filters_geometry = segments(&mut bits, channels, frame_bytes, 128, 4)?;
    let probability_geometry = if same_segmentation {
        filters_geometry.clone()
    } else {
        segments(&mut bits, channels, frame_bytes, 4, 8)?
    };
    let same_mapping = bits.read(1)? != 0;
    let (filter_map, filter_count) = mapping(&mut bits, &filters_geometry)?;
    let (probability_map, probability_count) = if same_mapping {
        if filter_map
            .iter()
            .zip(&probability_geometry)
            .any(|(map, geometry)| map.len() != geometry.len())
        {
            return Err(invalid("shared DST mapping has different segment counts"));
        }
        (filter_map.clone(), filter_count)
    } else {
        mapping(&mut bits, &probability_geometry)?
    };
    let mut half_probability = [false; MAX_CODED_CHANNELS];
    for flag in &mut half_probability[..channels] {
        *flag = bits.read(1)? != 0;
    }
    let filters = (0..filter_count)
        .map(|_| TableKind::Filter.read(&mut bits))
        .collect::<io::Result<Vec<_>>>()?;
    let probabilities = (0..probability_count)
        .map(|_| TableKind::Probability.read(&mut bits))
        .collect::<io::Result<Vec<_>>>()?;
    let predictors: Vec<_> = filters
        .iter()
        .map(|taps| Predictor::from_taps(taps))
        .collect();
    let mut code = Arithmetic::start(bits)?;
    let x_probability = (((filters[0][0] as u8 & 127).reverse_bits()) >> 1) + 1;
    code.next(u32::from(x_probability));
    let mut history = [u128::from_le_bytes([0xaa; 16]); MAX_CODED_CHANNELS];
    let mut filter_segment = [0; MAX_CODED_CHANNELS];
    let mut probability_segment = [0; MAX_CODED_CHANNELS];
    out.fill(0);
    for i in 0..bits_per_channel {
        for ch in 0..channels {
            if i == filters_geometry[ch][filter_segment[ch]] {
                filter_segment[ch] += 1;
            }
            if i == probability_geometry[ch][probability_segment[ch]] {
                probability_segment[ch] += 1;
            }
            let filter = filter_map[ch][filter_segment[ch]];
            let sample = predictors[filter].estimate(history[ch]);
            let probability = if half_probability[ch] && i < filters[filter_map[ch][0]].len() {
                128
            } else {
                let table = &probabilities[probability_map[ch][probability_segment[ch]]];
                let bin = (usize::from(sample.unsigned_abs()) >> 3).min(table.len() - 1);
                table[bin] as u32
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
