use crate::dff_dst::DffDst;
use ddb_plugin_api::{AudioMut, BitOrder, Decoder, DecoderFactory, Encoding, Format, Media};
use std::io::{self, ErrorKind, Read, SeekFrom};

fn invalid(message: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}
fn unsupported(message: &str) -> io::Error {
    io::Error::new(ErrorKind::Unsupported, message)
}
pub(super) fn get<const N: usize>(r: &mut (impl Read + ?Sized)) -> io::Result<[u8; N]> {
    let mut b = [0; N];
    r.read_exact(&mut b)?;
    Ok(b)
}
fn span(at: u64, n: u64, limit: u64) -> io::Result<u64> {
    at.checked_add(n)
        .filter(|end| *end <= limit)
        .ok_or_else(|| invalid("DSD chunk outside container"))
}

pub struct DsdFactory;
impl DecoderFactory for DsdFactory {
    fn probe(&self, b: &[u8], _: Option<&str>) -> u8 {
        if crate::wavpack::probe(b)
            || b.starts_with(b"DSD ")
            || (b.starts_with(b"FRM8") && b.get(12..16) == Some(b"DSD "))
        {
            100
        } else {
            0
        }
    }
    fn open(
        &self,
        mut source: Box<dyn Media>,
        stream: Option<u32>,
    ) -> io::Result<Box<dyn Decoder>> {
        if stream.is_some_and(|id| id != 0) {
            return Err(invalid("unknown DSD stream"));
        }
        if !source.is_seekable() {
            return Err(unsupported("DSF/DSDIFF require seeking"));
        }
        let desc = match &get::<4>(&mut source)? {
            b"DSD " => dsf(source.as_mut())?,
            b"FRM8" => dff(source.as_mut())?,
            b"wvpk" => {
                source.seek(SeekFrom::Start(0))?;
                return crate::wavpack::open(source);
            }
            _ => return Err(invalid("not a DSD container")),
        };
        Ok(Box::new(Raw {
            source,
            desc,
            pos: 0,
            input: Vec::new(),
            scratch: Vec::new(),
        }))
    }
}

enum Packing {
    Block { bytes: u64, lsb: bool },
    Interleaved,
    Dst(DffDst),
}
struct Descriptor {
    format: Format,
    start: u64,
    bits: u64,
    packing: Packing,
}

/// Physical DSF source properties. The format describes the decoder's
/// canonical MSB-first samples; the on-disk packing can differ.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DsfSourceInfo {
    pub format: Format,
    pub total_bits_per_channel: u64,
    pub storage_bit_order: BitOrder,
}

impl DsfSourceInfo {
    /// Each DSD sample is one bit; a storage octet contains eight samples.
    pub const fn bits_per_sample(self) -> u8 {
        1
    }

    /// Audio payload only, excluding container overhead, padding and tags.
    /// This is not a PCM, DoP or native transport rate.
    pub fn nominal_payload_bits_per_second(self) -> u64 {
        u64::from(self.format.rate) * u64::from(self.format.channels)
    }
}

/// Inspect a finite, seekable DSF's header and data bounds without reading
/// audio bytes or trailing ID3 tags. Restores the caller's cursor on
/// success or failure, and does not identify DFF or WavPack as DSF.
pub fn inspect_dsf_source(source: &mut dyn Media) -> io::Result<Option<DsfSourceInfo>> {
    if !source.is_seekable() || source.byte_len().is_none() {
        return Ok(None);
    }
    let at = source.stream_position()?;
    let result = (|| {
        source.rewind()?;
        match get::<4>(source) {
            Ok(magic) if &magic == b"DSD " => {}
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        }
        let descriptor = dsf(source)?;
        let Packing::Block { lsb, .. } = descriptor.packing else {
            return Err(invalid("invalid DSF block descriptor"));
        };
        Ok(Some(DsfSourceInfo {
            format: descriptor.format,
            total_bits_per_channel: descriptor.bits,
            storage_bit_order: if lsb {
                BitOrder::LsbFirst
            } else {
                BitOrder::MsbFirst
            },
        }))
    })();
    source.seek(SeekFrom::Start(at))?;
    result
}

fn dsf(r: &mut dyn Media) -> io::Result<Descriptor> {
    if u64::from_le_bytes(get(r)?) != 28 {
        return Err(invalid("DSF header size"));
    }
    let file_end = u64::from_le_bytes(get(r)?);
    let metadata = u64::from_le_bytes(get(r)?);
    span(28, 0, file_end)?;
    span(0, file_end, r.byte_len().unwrap_or(file_end))?;
    let end = if metadata != 0 {
        span(metadata, 10, file_end)?;
        metadata
    } else {
        file_end
    };
    if get::<4>(r)? != *b"fmt " {
        return Err(invalid("missing DSF fmt chunk"));
    }
    let n = u64::from_le_bytes(get(r)?);
    if n < 52 {
        return Err(invalid("short DSF fmt chunk"));
    }
    let fmt_end = span(28, n, end)?;
    let version = u32::from_le_bytes(get(r)?);
    let id = u32::from_le_bytes(get(r)?);
    let kind = u32::from_le_bytes(get(r)?);
    let channels =
        u16::try_from(u32::from_le_bytes(get(r)?)).map_err(|_| invalid("DSF channels"))?;
    let rate = u32::from_le_bytes(get(r)?);
    let bps = u32::from_le_bytes(get(r)?);
    let bits = u64::from_le_bytes(get(r)?);
    let bytes = u64::from(u32::from_le_bytes(get(r)?));
    if version != 1 || id != 0 || !matches!(bps, 1 | 8) || !(1..=65_536).contains(&bytes) {
        return Err(unsupported("DSF packing"));
    }
    let channel_mask = match (kind, channels) {
        (1, 1) => 4,
        (2, 2) => 3,
        (3, 3) => 7,
        (4, 4) => 0x33,
        (5, 4) => 0x107,
        (6, 5) => 0x37,
        (7, 6) => 0x3f,
        _ => return Err(invalid("DSF channel configuration")),
    };
    let format = Format {
        rate,
        channels,
        channel_mask,
        encoding: Encoding::DsdMsb,
    };
    format.validate()?;
    r.seek(SeekFrom::Start(fmt_end))?;
    let start = span(fmt_end, 12, end)?;
    if get::<4>(r)? != *b"data" {
        return Err(invalid("missing DSF data"));
    }
    let len = u64::from_le_bytes(get(r)?)
        .checked_sub(12)
        .ok_or_else(|| invalid("DSF data length"))?;
    span(start, len, end)?;
    let needed = bits
        .div_ceil(8)
        .div_ceil(bytes)
        .checked_mul(bytes * u64::from(channels))
        .ok_or_else(|| invalid("DSF sample count"))?;
    if needed > len {
        return Err(invalid("DSF missing audio blocks"));
    }
    Ok(Descriptor {
        format,
        start,
        bits,
        packing: Packing::Block {
            bytes,
            lsb: bps == 1,
        },
    })
}

pub(super) fn chunk(
    r: &mut dyn Media,
    pos: u64,
    limit: u64,
) -> io::Result<([u8; 4], u64, u64, u64)> {
    let start = span(pos, 12, limit)?;
    r.seek(SeekFrom::Start(pos))?;
    let id = get(r)?;
    let size = u64::from_be_bytes(get(r)?);
    let end = span(start, size, limit)?;
    Ok((id, start, size, span(end, size % 2, limit)?))
}

fn dff(r: &mut dyn Media) -> io::Result<Descriptor> {
    let n = u64::from_be_bytes(get(r)?);
    let limit = span(12, n, r.byte_len().unwrap_or(u64::MAX))?;
    if n < 4 || get::<4>(r)? != *b"DSD " {
        return Err(invalid("not a DSDIFF form"));
    }
    let (mut rate, mut channels, mut channel_mask) = (0, 0, 0);
    let mut compression = None;
    let mut data = None;
    let mut pos = 16;
    while pos < limit {
        let (id, start, size, next) = chunk(r, pos, limit)?;
        match &id {
            b"PROP" if size >= 4 && get::<4>(r)? == *b"SND " => {
                let mut prop = start + 4;
                while prop < start + size {
                    let (id, _, size, next) = chunk(r, prop, start + size)?;
                    match &id {
                        b"FS  " if size == 4 => rate = u32::from_be_bytes(get(r)?),
                        b"CMPR" if size >= 4 => compression = Some(get::<4>(r)?),
                        b"CHNL" if size >= 2 => {
                            channels = u16::from_be_bytes(get(r)?);
                            if !(1..=6).contains(&channels) || size < 2 + 4 * u64::from(channels) {
                                return Err(invalid("DSDIFF channel table"));
                            }
                            let mut prev = 0;
                            let mut ordered = true;
                            channel_mask = 0;
                            for _ in 0..channels {
                                let mask = match &get::<4>(r)? {
                                    b"SLFT" | b"MLFT" => 1,
                                    b"SRGT" | b"MRGT" => 2,
                                    b"C   " => 4,
                                    b"LFE " => 8,
                                    b"LS  " => 16,
                                    b"RS  " => 32,
                                    _ => 0,
                                };
                                ordered &= mask > prev;
                                prev = mask;
                                channel_mask |= mask;
                            }
                            if !ordered {
                                channel_mask = 0;
                            }
                        }
                        _ => {}
                    }
                    prop = next;
                }
            }
            b"DSD " | b"DST " if data.is_none() => data = Some((id, start, size)),
            b"DSD " | b"DST " => return Err(invalid("duplicate DSDIFF data")),
            _ => {}
        }
        pos = next;
    }
    let format = Format {
        rate,
        channels,
        channel_mask,
        encoding: Encoding::DsdMsb,
    };
    format.validate()?;
    let Some(encoding @ (b"DSD " | b"DST ")) = compression.as_ref() else {
        return Err(unsupported("unsupported DSDIFF compression"));
    };
    let (id, start, len) = data.ok_or_else(|| invalid("missing DSDIFF audio"))?;
    if &id != encoding {
        return Err(invalid("DSDIFF audio does not match its compression type"));
    }
    if &id == b"DST " {
        let dst = DffDst::open(r, format, start, len)?;
        return Ok(Descriptor {
            format,
            start,
            bits: dst.bits(),
            packing: Packing::Dst(dst),
        });
    }
    let c = u64::from(channels);
    if len % c != 0 {
        return Err(invalid("partial DSDIFF channel group"));
    }
    let bits = (len / c)
        .checked_mul(8)
        .ok_or_else(|| invalid("DSDIFF sample count"))?;
    Ok(Descriptor {
        format,
        start,
        bits,
        packing: Packing::Interleaved,
    })
}

struct Raw {
    source: Box<dyn Media>,
    desc: Descriptor,
    pos: u64,
    input: Vec<u8>,
    scratch: Vec<u8>,
}

impl Raw {
    fn fetch(&mut self, first: u64, groups: usize) -> io::Result<()> {
        let ch = usize::from(self.desc.format.channels);
        self.input.resize(groups * ch, 0);
        match &mut self.desc.packing {
            Packing::Interleaved => {
                self.source
                    .seek(SeekFrom::Start(self.desc.start + first * ch as u64))?;
                self.source.read_exact(&mut self.input)?;
            }
            Packing::Dst(track) => track.fetch(self.source.as_mut(), first, &mut self.input)?,
            Packing::Block { bytes, lsb } => {
                let (bytes, lsb) = (*bytes, *lsb);
                let mut done = 0;
                while done < groups {
                    let offset = first + done as u64;
                    let within = offset % bytes;
                    let count = (groups - done).min((bytes - within) as usize);
                    let base = self.desc.start + offset / bytes * bytes * ch as u64 + within;
                    self.scratch.resize(count, 0);
                    for c in 0..ch {
                        self.source.seek(SeekFrom::Start(base + bytes * c as u64))?;
                        self.source.read_exact(&mut self.scratch)?;
                        for (i, b) in self.scratch.iter().copied().enumerate() {
                            self.input[(done + i) * ch + c] =
                                if lsb { b.reverse_bits() } else { b };
                        }
                    }
                    done += count;
                }
            }
        }
        Ok(())
    }
}

impl Decoder for Raw {
    fn source_codec(&self) -> Option<ddb_plugin_api::SourceCodec> { Some(ddb_plugin_api::SourceCodec::Dsd) }
    fn format(&self) -> Format {
        self.desc.format
    }
    fn total_frames(&self) -> Option<u64> {
        Some(self.desc.bits)
    }
    fn position(&self) -> u64 {
        self.pos
    }
    fn seek(&mut self, absolute: u64) -> io::Result<()> {
        if absolute > self.desc.bits {
            return Err(io::Error::new(ErrorKind::InvalidInput, "seek past DSD EOF"));
        }
        self.pos = absolute;
        Ok(())
    }
    fn read(&mut self, out: AudioMut<'_>) -> io::Result<usize> {
        let AudioMut::Dsd(out) = out else {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "DSD buffer required",
            ));
        };
        let ch = usize::from(self.format().channels);
        if self.pos == self.desc.bits {
            return Ok(0);
        }
        let groups = (out.len() / ch).min(16_384);
        if groups == 0 {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "no DSD channel group fits",
            ));
        }
        let n = (self.desc.bits - self.pos).min(groups as u64 * 8) as usize;
        let shift = (self.pos % 8) as usize;
        self.fetch(self.pos / 8, (n + shift).div_ceil(8))?;
        let out = &mut out[..n.div_ceil(8) * ch];
        for (i, b) in out.iter_mut().enumerate() {
            let a = self.input[i];
            let b2 = self.input.get(i + ch).copied().unwrap_or(0);
            *b = if shift == 0 {
                a
            } else {
                (a << shift) | (b2 >> (8 - shift))
            };
        }
        if n % 8 != 0 {
            let start = out.len() - ch;
            let mask = 0xff << (8 - n % 8);
            for b in &mut out[start..] {
                *b = (*b & mask) | (0x69 & !mask);
            }
        }
        self.pos += n as u64;
        Ok(n)
    }
}
