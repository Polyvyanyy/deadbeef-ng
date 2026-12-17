//! AIFF and uncompressed AIFF-C PCM with exact sound-data bounds.
use crate::err;
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format, Media};
use std::io::{self, ErrorKind, SeekFrom};

fn invalid(message: &str) -> io::Error {
    err(ErrorKind::InvalidData, message)
}

enum Storage {
    Integer { little: bool },
    Float { width: usize },
    MuLaw,
    ALaw,
}

pub(crate) struct Parts {
    format: Format,
    storage: Storage,
    width: usize,
    start: u64,
    frames: u64,
}

impl Parts {
    pub(super) fn header(&self) -> (Format, u64) { (self.format, self.frames) }
}

pub(crate) fn inspect_au(r: &mut dyn Media) -> io::Result<Option<Parts>> {
    if !r.is_seekable() {
        return Ok(None);
    }
    r.seek(SeekFrom::Start(0))?;
    let mut header = [0; 24];
    let parsed = r.read_exact(&mut header);
    r.seek(SeekFrom::Start(0))?;
    if parsed.is_err() || !header.starts_with(b".snd") {
        return Ok(None);
    }
    let start = u64::from(be32(&header, 4));
    let size = be32(&header, 8);
    let physical = r.byte_len().map_or_else(|| r.seek(SeekFrom::End(0)), Ok)?;
    if !(24..=physical).contains(&start) {
        return Err(invalid("invalid AU data offset"));
    }
    let size = if size == u32::MAX {
        physical - start
    } else {
        u64::from(size)
    };
    let (storage, width, encoding) = match be32(&header, 12) {
        1 => (Storage::MuLaw, 1, Encoding::S32 { valid_bits: 16 }),
        2..=5 => {
            let width = (be32(&header, 12) - 1) as usize;
            (
                Storage::Integer { little: false },
                width,
                Encoding::S32 {
                    valid_bits: 8 * width as u8,
                },
            )
        }
        6 => (Storage::Float { width: 4 }, 4, Encoding::F32),
        7 => (Storage::Float { width: 8 }, 8, Encoding::F32),
        27 => (Storage::ALaw, 1, Encoding::S32 { valid_bits: 16 }),
        _ => {
            return Err(err(
                ErrorKind::Unsupported,
                "unsupported AU sample encoding",
            ))
        }
    };
    let rate = be32(&header, 16);
    let channels = u16::try_from(be32(&header, 20)).unwrap_or(0);
    let align = width * usize::from(channels);
    if rate == 0
        || !(1..=32).contains(&channels)
        || size > physical - start
        || size % align as u64 != 0
    {
        return Err(invalid("invalid AU audio dimensions or payload extent"));
    }
    let channel_mask = match channels {
        1 => 4,
        2 => 3,
        _ => 0,
    };
    r.seek(SeekFrom::Start(start))?;
    Ok(Some(Parts {
        format: Format {
            rate,
            channels,
            channel_mask,
            encoding,
        },
        storage,
        width,
        start,
        frames: size / align as u64,
    }))
}

/// The common and sound chunks may appear in either order. Unknown compression
/// types remain the responsibility of the ordinary container registry.
pub(crate) fn inspect(r: &mut dyn Media) -> io::Result<Option<Parts>> {
    if !r.is_seekable() {
        return Ok(None);
    }
    let mut top = [0; 12];
    let header = r.read_exact(&mut top);
    r.seek(SeekFrom::Start(0))?;
    if let Err(e) = header {
        if e.kind() == ErrorKind::UnexpectedEof {
            return Ok(None);
        }
        return Err(e);
    }
    if &top[..4] != b"FORM" || !matches!(&top[8..], b"AIFF" | b"AIFC") {
        return Ok(None);
    }
    let form_end = 8 + u64::from(be32(&top, 4));
    if form_end < 12 || r.byte_len().is_some_and(|size| size < form_end) {
        return Err(invalid("AIFF container length"));
    }
    let aifc = &top[8..] == b"AIFC";
    let (mut comm, mut sound) = (None, None);
    let mut pos = 12;
    let mut chunks = 0;
    while pos < form_end {
        chunks += 1;
        if chunks > 65_536 || form_end - pos < 8 {
            return Err(invalid("AIFF chunk table"));
        }
        r.seek(SeekFrom::Start(pos))?;
        let mut header = [0; 8];
        r.read_exact(&mut header)?;
        let len = u64::from(be32(&header, 4));
        let payload = pos + 8;
        let next = payload + len + len % 2;
        if next > form_end {
            return Err(invalid("AIFF chunk exceeds container"));
        }
        match &header[..4] {
            b"COMM" => {
                if len < if aifc { 22 } else { 18 } || comm.is_some() {
                    return Err(invalid("invalid AIFF common chunk"));
                }
                let mut value = [0; 22];
                r.read_exact(&mut value[..if aifc { 22 } else { 18 }])?;
                let storage = match &value[18..] {
                    _ if !aifc => Storage::Integer { little: false },
                    b"NONE" | b"none" | b"twos" | b"TWOS" => Storage::Integer { little: false },
                    b"sowt" | b"SOWT" => Storage::Integer { little: true },
                    b"fl32" | b"FL32" => Storage::Float { width: 4 },
                    b"fl64" | b"FL64" => Storage::Float { width: 8 },
                    _ => {
                        r.seek(SeekFrom::Start(0))?;
                        return Ok(None);
                    }
                };
                let channels = be16(&value, 0);
                if !(1..=32).contains(&channels) {
                    return Err(invalid("unsupported AIFF channel count"));
                }
                let rate = sample_rate(&value[8..18])?;
                let frames = u64::from(be32(&value, 2));
                let bits = be16(&value, 6);
                let (encoding, width) = match storage {
                    Storage::Integer { .. } if (1..=32).contains(&bits) => (
                        Encoding::S32 {
                            valid_bits: bits as u8,
                        },
                        usize::from(bits.div_ceil(8)),
                    ),
                    Storage::MuLaw | Storage::ALaw => unreachable!(),
                    Storage::Float { width } if usize::from(bits) == width * 8 => {
                        (Encoding::F32, width)
                    }
                    _ => {
                        return Err(invalid(
                            "AIFF sample width incompatible with compression type",
                        ))
                    }
                };
                let format = Format {
                    rate,
                    channels,
                    channel_mask: match channels {
                        1 => 4,
                        2 => 3,
                        _ => 0,
                    },
                    encoding,
                };
                comm = Some((format, storage, width, frames));
            }
            b"SSND" => {
                if len < 8 || sound.is_some() {
                    return Err(invalid("invalid AIFF sound chunk"));
                }
                let mut value = [0; 8];
                r.read_exact(&mut value)?;
                let offset = u64::from(be32(&value, 0));
                let available = len
                    .checked_sub(8 + offset)
                    .ok_or_else(|| invalid("AIFF sound offset exceeds chunk"))?;
                sound = Some((payload + 8 + offset, available));
            }
            _ => {}
        }
        pos = next;
    }
    let (format, storage, width, frames) =
        comm.ok_or_else(|| invalid("missing AIFF common chunk"))?;
    let (start, available) = sound.ok_or_else(|| invalid("missing AIFF sound data"))?;
    let declared = frames * u64::from(format.channels) * width as u64;
    if declared > available {
        return Err(invalid("AIFF sound data shorter than declared frame count"));
    }
    r.seek(SeekFrom::Start(start))?;
    Ok(Some(Parts {
        format,
        storage,
        width,
        start,
        frames,
    }))
}

fn be16(b: &[u8], i: usize) -> u16 {
    u16::from_be_bytes([b[i], b[i + 1]])
}
fn be32(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

fn sample_rate(b: &[u8]) -> io::Result<u32> {
    let exponent = be16(b, 0);
    let mantissa = u64::from_be_bytes(
        b[2..]
            .try_into()
            .map_err(|_| invalid("AIFF sample-rate width"))?,
    );
    // AIFF uses a binary extended value. Represent exact positive integer
    // rates rather than rounding the source clock advertised by the file.
    if !(0x3fff..=0x401e).contains(&exponent) || mantissa >> 63 != 1 {
        return Err(invalid("unsupported AIFF sample rate"));
    }
    let shift = 63 - u32::from(exponent - 0x3fff);
    if (mantissa >> shift) << shift != mantissa {
        return Err(invalid("fractional AIFF sample rate"));
    }
    u32::try_from(mantissa >> shift).map_err(|_| invalid("AIFF sample rate out of range"))
}

pub(crate) fn decoder(source: Box<dyn Media>, parts: Parts) -> Box<dyn Decoder> {
    Box::new(Aiff {
        source,
        parts,
        buffer: Vec::new(),
        pos: 0,
    })
}

struct Aiff {
    source: Box<dyn Media>,
    parts: Parts,
    buffer: Vec<u8>,
    pos: u64,
}

impl Decoder for Aiff {
    fn format(&self) -> Format {
        self.parts.format
    }
    fn total_frames(&self) -> Option<u64> {
        Some(self.parts.frames)
    }
    fn position(&self) -> u64 {
        self.pos
    }

    fn seek(&mut self, pos: u64) -> io::Result<()> {
        if pos > self.parts.frames {
            return Err(err(ErrorKind::InvalidInput, "seek beyond AIFF audio"));
        }
        let offset = pos * u64::from(self.parts.format.channels) * self.parts.width as u64;
        self.source
            .seek(SeekFrom::Start(self.parts.start + offset))?;
        self.pos = pos;
        Ok(())
    }

    fn read(&mut self, target: AudioMut<'_>) -> io::Result<usize> {
        let lanes = usize::from(self.parts.format.channels);
        let capacity = match (&target, self.parts.format.encoding) {
            (AudioMut::S32(out), Encoding::S32 { .. }) => out.len() / lanes,
            (AudioMut::F32(out), Encoding::F32) => out.len() / lanes,
            _ => return Err(err(ErrorKind::InvalidInput, "wrong AIFF PCM buffer")),
        };
        let left = self.parts.frames - self.pos;
        if left == 0 {
            return Ok(0);
        }
        if capacity == 0 {
            return Err(err(ErrorKind::InvalidInput, "no complete AIFF frame fits"));
        }
        let frames = left.min(capacity.min(4096) as u64) as usize;
        let width = self.parts.width;
        self.buffer.resize(frames * lanes * width, 0);
        self.source.read_exact(&mut self.buffer)?;
        match (target, &self.parts.storage, self.parts.format.encoding) {
            (AudioMut::S32(out), Storage::Integer { little }, Encoding::S32 { valid_bits }) => {
                let mask = u32::MAX << (32 - valid_bits);
                for (output, s) in out.iter_mut().zip(self.buffer.chunks_exact(width)) {
                    let mut msb = [0; 4];
                    for (i, sample) in msb[..width].iter_mut().enumerate() {
                        *sample = s[if *little { width - i - 1 } else { i }];
                    }
                    *output = (u32::from_be_bytes(msb) & mask) as i32;
                }
            }
            (AudioMut::S32(out), Storage::MuLaw | Storage::ALaw, _) => {
                for (o, &byte) in out.iter_mut().zip(&self.buffer) {
                    let unscaled = if matches!(self.parts.storage, Storage::MuLaw) {
                        let code = !byte;
                        let amplitude = ((i32::from(code & 15) << 3) + 132) << ((code >> 4) & 7);
                        if code & 128 == 0 {
                            amplitude - 132
                        } else {
                            132 - amplitude
                        }
                    } else {
                        let code = byte ^ 0x55;
                        let segment = (code >> 4) & 7;
                        let amplitude =
                            (i32::from(code & 15) << 4) + if segment == 0 { 8 } else { 264 };
                        let amplitude = amplitude << segment.saturating_sub(1);
                        if code & 128 != 0 {
                            amplitude
                        } else {
                            -amplitude
                        }
                    };
                    *o = unscaled << 16;
                }
            }
            (AudioMut::F32(out), Storage::Float { .. }, _) => {
                for (output, s) in out.iter_mut().zip(self.buffer.chunks_exact(width)) {
                    *output = if width == 4 {
                        f32::from_bits(be32(s, 0))
                    } else {
                        f64::from_be_bytes(
                            s.try_into()
                                .map_err(|_| invalid("invalid float AIFF width"))?,
                        ) as f32
                    };
                }
            }
            _ => return Err(invalid("AIFF packing configuration")),
        }
        self.pos += frames as u64;
        Ok(frames)
    }
}
