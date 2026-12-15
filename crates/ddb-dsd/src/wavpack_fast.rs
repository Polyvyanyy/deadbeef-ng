//! WavPack DSD mode 1: static byte probabilities conditioned on the
//! previous byte of the same stored channel.

use std::io::{self, ErrorKind};

const SYMBOLS: usize = 256;
const MAX_HISTORY_BITS: u8 = 5;
type Model = [u32; SYMBOLS + 1];

fn bad(reason: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, reason)
}

struct Payload<'a>(&'a [u8]);

impl Payload<'_> {
    fn bytes<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let Some((front, back)) = self.0.split_at_checked(N) else {
            return Err(bad("truncated WavPack DSD fast payload"));
        };
        self.0 = back;
        let mut bytes = [0; N];
        bytes.copy_from_slice(front);
        Ok(bytes)
    }

    fn next(&mut self) -> io::Result<u8> {
        Ok(self.bytes::<1>()?[0])
    }

    fn models(&mut self) -> io::Result<Vec<Model>> {
        let [history_bits, literal_limit] = self.bytes()?;
        if history_bits > MAX_HISTORY_BITS {
            return Err(bad("invalid WavPack DSD fast history width"));
        }
        let mut models = vec![[0; SYMBOLS + 1]; 1 << history_bits];
        let mut zeros = 0;
        for row in &mut models {
            for symbol in 0..SYMBOLS {
                let weight = if literal_limit == u8::MAX {
                    self.next()?
                } else if zeros != 0 {
                    zeros -= 1;
                    0
                } else {
                    match self.next()? {
                        0 => return Err(bad("incomplete WavPack DSD fast probability table")),
                        n if n > literal_limit => {
                            zeros = n - literal_limit - 1;
                            0
                        }
                        n => n,
                    }
                };
                row[symbol + 1] = row[symbol] + u32::from(weight);
            }
        }
        if literal_limit != u8::MAX && (zeros != 0 || self.next()? != 0) {
            return Err(bad("invalid WavPack DSD fast probability table end"));
        }
        Ok(models)
    }
}

/// Four octets select a point in an inclusive interval. When both ends
/// share their first octet it no longer distinguishes any candidates.
struct Interval {
    first: u32,
    last: u32,
    code: u32,
}

impl Interval {
    fn start(payload: &mut Payload<'_>) -> io::Result<Self> {
        Ok(Self {
            first: 0,
            last: u32::MAX,
            code: u32::from_be_bytes(payload.bytes()?),
        })
    }

    fn symbol(&mut self, model: &Model, payload: &mut Payload<'_>) -> io::Result<u8> {
        let total = model[SYMBOLS];
        if total == 0 {
            return Err(bad("empty WavPack DSD fast history model"));
        }
        // If the current interval cannot assign one integer to each
        // frequency unit, mode 1 starts a fresh four-octet interval.
        if self.last - self.first < total {
            *self = Self::start(payload)?;
        }
        let step = (self.last - self.first) / total;
        let rank = self
            .code
            .checked_sub(self.first)
            .filter(|_| self.code <= self.last)
            .map(|delta| delta / step)
            .filter(|&rank| rank < total)
            .ok_or_else(|| bad("WavPack DSD fast code outside interval"))?;
        // Find the cumulative interval that contains the rank. Repeated
        // boundaries represent symbols with weight zero.
        let symbol = model.partition_point(|&end| end <= rank) - 1;
        self.last = self.first + step * model[symbol + 1] - 1;
        self.first += step * model[symbol];
        while self.first >> 24 == self.last >> 24 {
            self.first <<= 8;
            self.last = self.last << 8 | 0xff;
            self.code = self.code << 8 | u32::from(payload.next()?);
        }
        Ok(symbol as u8)
    }
}

pub(super) fn decode(bytes: &[u8], decoded_len: usize, stereo: bool) -> io::Result<Vec<u8>> {
    let mut payload = Payload(bytes);
    let models = payload.models()?;
    let mask = models.len() - 1;
    let mut code = Interval::start(&mut payload)?;
    let mut previous = [0; 2];
    let channel_mask = usize::from(stereo);
    let mut decoded = Vec::with_capacity(decoded_len);
    for i in 0..decoded_len {
        let channel = i & channel_mask;
        let byte = code.symbol(&models[previous[channel]], &mut payload)?;
        previous[channel] = usize::from(byte) & mask;
        decoded.push(byte);
    }
    Ok(decoded)
}
