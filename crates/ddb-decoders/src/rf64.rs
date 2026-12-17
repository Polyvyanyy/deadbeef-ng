//! Seekable single-data RF64/WAVE for signed PCM16/24/32 and IEEE float32.
//!
//! The 32-bit size markers and mandatory ds64 header follow EBU Tech 3306.
//! Extra 64-bit chunk-table entries and non-PCM WAVE subtypes are not supported.
use crate::err;
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format, Media};
use std::io::{self, ErrorKind, Read, SeekFrom};

const SIZE64: u32 = u32::MAX;
const MAX_CHUNKS: usize = 4096;
const PCM_GUID: [u8; 16] = [
    1, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
];
const FLOAT_GUID: [u8; 16] = [
    3, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
];

fn invalid(message: &str) -> io::Error {
    err(ErrorKind::InvalidData, message)
}

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes(b[i..i + 2].try_into().unwrap())
}

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}

fn read<const N: usize>(r: &mut (impl Read + ?Sized)) -> io::Result<[u8; N]> {
    let mut buf = [0; N];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

fn extent(start: u64, size: u64) -> io::Result<u64> {
    start
        .checked_add(size)
        .and_then(|end| end.checked_add(size % 2))
        .ok_or_else(|| invalid("RF64 chunk file offset overflow"))
}

pub(crate) fn signature(prefix: &[u8]) -> bool {
    prefix.starts_with(b"RF64") && prefix.get(8..12) == Some(b"WAVE")
}

struct PcmFormat {
    audio: Format,
    width: usize,
    align: usize,
}

impl PcmFormat {
    fn read(r: &mut dyn Media, len: u64) -> io::Result<Self> {
        if len < 16 {
            return Err(invalid("truncated RF64 PCM format"));
        }
        let base = read::<16>(r)?;
        let tag = u16_at(&base, 0);
        let channels = u16_at(&base, 2);
        let rate = u32_at(&base, 4);
        let byte_rate = u32_at(&base, 8);
        let align = usize::from(u16_at(&base, 12));
        let bits = u16_at(&base, 14);
        let width = usize::from(bits / 8);
        let (kind, valid, channel_mask) = if tag == 0xfffe {
            if len < 40 {
                return Err(invalid("truncated RF64 extensible format"));
            }
            let ext = read::<24>(r)?;
            let size = u16_at(&ext, 0);
            if size < 22 || 18 + u64::from(size) > len {
                return Err(invalid("invalid RF64 extensible format length"));
            }
            let kind = match &ext[8..] {
                guid if guid == PCM_GUID => 1,
                guid if guid == FLOAT_GUID => 3,
                _ => {
                    return Err(err(
                        ErrorKind::Unsupported,
                        "RF64 WAVE subformat is not PCM",
                    ))
                }
            };
            let mask = u32_at(&ext, 4);
            if mask & !0x0003_ffff != 0 {
                return Err(err(
                    ErrorKind::Unsupported,
                    "RF64 non-speaker channel layout",
                ));
            }
            if mask != 0 && mask.count_ones() != u32::from(channels) {
                return Err(invalid("RF64 channel mask does not match PCM channels"));
            }
            (kind, u16_at(&ext, 2), mask)
        } else {
            (
                tag,
                bits,
                match channels {
                    1 => 4,
                    2 => 3,
                    _ => 0,
                },
            )
        };
        let encoding = match (kind, bits) {
            (1, 8 | 16 | 24 | 32) if (1..=bits).contains(&valid) => Encoding::S32 {
                valid_bits: valid as u8,
            },
            (3, 32) if valid == 32 => Encoding::F32,
            (1, 8 | 16 | 24 | 32) | (3, 32) => return Err(invalid("invalid RF64 PCM precision")),
            _ => {
                return Err(err(
                    ErrorKind::Unsupported,
                    "unsupported RF64 PCM storage format",
                ))
            }
        };
        if !(1..=32).contains(&channels)
            || rate == 0
            || align != width * usize::from(channels)
            || u64::from(byte_rate) != u64::from(rate) * align as u64
        {
            return Err(invalid("invalid RF64 PCM format or block alignment"));
        }
        Ok(Self {
            audio: Format {
                channels,
                rate,
                channel_mask,
                encoding,
            },
            width,
            align,
        })
    }
}

pub(crate) struct Parts {
    pcm: PcmFormat,
    start: u64,
    frames: u64,
}

impl Parts {
    pub(super) fn header(&self) -> (Format, u64) { (self.pcm.audio, self.frames) }
}

pub(super) fn inspect_riff_pcm(r: &mut dyn Media) -> io::Result<Option<Parts>> {
    if !r.is_seekable() { return Ok(None); }
    r.seek(SeekFrom::Start(0))?;
    let header = read::<12>(r);
    r.seek(SeekFrom::Start(0))?;
    let Ok(header) = header else { return Ok(None) };
    if &header[..4] != b"RIFF" || &header[8..] != b"WAVE" { return Ok(None); }
    let end = 8 + u64::from(u32_at(&header, 4));
    if r.byte_len().is_some_and(|bytes| end > bytes) { return Err(invalid("WAV container exceeds source")); }
    let mut at = 12;
    let (mut pcm, mut data) = (None, None);
    for _ in 0..MAX_CHUNKS {
        if end.saturating_sub(at) < 8 { break; }
        r.seek(SeekFrom::Start(at))?;
        let head = read::<8>(r)?;
        let size = u64::from(u32_at(&head, 4));
        let start = at + 8;
        at = extent(start, size)?;
        if at > end { return Err(invalid("WAV chunk exceeds its container")); }
        match &head[..4] {
            b"fmt " if pcm.is_none() => pcm = Some(PcmFormat::read(r, size)?),
            b"data" if data.is_none() => data = Some((start, size)),
            _ => {}
        }
        if let (Some(pcm), Some((start, size))) = (pcm.as_ref(), data) {
            if size % pcm.align as u64 != 0 { return Err(invalid("incomplete WAV PCM frame")); }
            let frames = size / pcm.align as u64;
            return Ok(Some(Parts { pcm: PcmFormat { audio: pcm.audio, width: pcm.width, align: pcm.align }, start, frames }));
        }
    }
    Ok(None)
}

pub(crate) fn inspect(r: &mut dyn Media) -> io::Result<Option<Parts>> {
    if !r.is_seekable() {
        return Ok(None);
    }
    r.seek(SeekFrom::Start(0))?;
    let top = read::<12>(r);
    if !top.as_ref().is_ok_and(|top| signature(top)) {
        r.seek(SeekFrom::Start(0))?;
        return match top {
            Err(e) if e.kind() != ErrorKind::UnexpectedEof => Err(e),
            _ => Ok(None),
        };
    }
    let top = top?;
    let head = read::<8>(r)?;
    let ds_len = u64::from(u32_at(&head, 4));
    if &head[..4] != b"ds64" || ds_len < 28 {
        return Err(invalid("missing mandatory RF64 ds64 chunk"));
    }
    let ds = read::<28>(r)?;
    let table_count = u64::from(u32_at(&ds, 24));
    if ds_len != 28 + table_count * 12 {
        return Err(invalid("invalid RF64 ds64 table length"));
    }
    if table_count != 0 {
        return Err(err(
            ErrorKind::Unsupported,
            "RF64 extended chunk tables are not supported",
        ));
    }
    let top_size = u32_at(&top, 4);
    let riff_size = if top_size == SIZE64 {
        u64_at(&ds, 0)
    } else {
        u64::from(top_size)
    };
    let end = 8u64
        .checked_add(riff_size)
        .ok_or_else(|| invalid("RF64 container size overflow"))?;
    let mut pos = extent(20, ds_len)?;
    let physical = match r.byte_len() {
        Some(bytes) => bytes,
        None => r.seek(SeekFrom::End(0))?,
    };
    if !(pos..=physical).contains(&end) {
        return Err(invalid("RF64 container exceeds the source"));
    }
    let (mut pcm, mut data, mut fact) = (None, None, None);
    for _ in 0..MAX_CHUNKS {
        if pos == end {
            break;
        }
        if end - pos < 8 {
            return Err(invalid("truncated RF64 chunk header"));
        }
        r.seek(SeekFrom::Start(pos))?;
        let chunk = read::<8>(r)?;
        let tag = &chunk[..4];
        let size = u32_at(&chunk, 4);
        let payload = pos + 8;
        let len = match (tag, size) {
            (b"data", SIZE64) => u64_at(&ds, 8),
            (_, SIZE64) => return Err(invalid("missing RF64 extended chunk size")),
            _ => u64::from(size),
        };
        pos = extent(payload, len)?;
        if pos > end {
            return Err(invalid("RF64 chunk exceeds the container"));
        }
        match tag {
            b"ds64" => return Err(invalid("repeated RF64 ds64 chunk")),
            b"fmt " if pcm.is_none() => pcm = Some(PcmFormat::read(r, len)?),
            b"data" if data.is_none() => data = Some((payload, len)),
            b"fact" if fact.is_none() && len >= 4 => fact = Some(u32_at(&read::<4>(r)?, 0)),
            b"fmt " | b"data" | b"fact" => {
                return Err(invalid("duplicate or invalid RF64 audio chunk"))
            }
            _ => {}
        }
    }
    if pos != end {
        return Err(err(
            ErrorKind::Unsupported,
            "RF64 audio chunk count exceeds the scan limit",
        ));
    }
    let pcm = pcm.ok_or_else(|| invalid("missing RF64 format"))?;
    let (start, bytes) = data.ok_or_else(|| invalid("missing RF64 PCM data"))?;
    if bytes % pcm.align as u64 != 0 {
        return Err(invalid("RF64 audio data ends with an incomplete PCM frame"));
    }
    let frames = bytes / pcm.align as u64;
    let reported_frames = match fact {
        Some(n) if n != SIZE64 => u64::from(n),
        _ => u64_at(&ds, 16),
    };
    if reported_frames != 0 && reported_frames != frames {
        return Err(invalid("RF64 sample count does not match PCM data"));
    }
    r.seek(SeekFrom::Start(start))?;
    Ok(Some(Parts { pcm, start, frames }))
}

pub(crate) fn inspect_wave64(r: &mut dyn Media) -> io::Result<Option<Parts>> {
    const RIFF_TAIL: [u8; 12] = [
        0x2e, 0x91, 0xcf, 0x11, 0xa5, 0xd6, 0x28, 0xdb, 0x04, 0xc1, 0x00, 0x00,
    ];
    const CHUNK_TAIL: [u8; 12] = [
        0xf3, 0xac, 0xd3, 0x11, 0x8c, 0xd1, 0x00, 0xc0, 0x4f, 0x8e, 0xdb, 0x8a,
    ];
    if !r.is_seekable() {
        return Ok(None);
    }
    r.seek(SeekFrom::Start(0))?;
    let top = read::<40>(r);
    r.seek(SeekFrom::Start(0))?;
    let Ok(top) = top else { return Ok(None) };
    if top[..4] != *b"riff" || top[4..16] != RIFF_TAIL {
        return Ok(None);
    }
    let end = u64_at(&top, 16);
    let physical = r.byte_len().map_or_else(|| r.seek(SeekFrom::End(0)), Ok)?;
    if !(40..=physical).contains(&end) || top[24..28] != *b"wave" || top[28..40] != CHUNK_TAIL {
        return Err(invalid("invalid Wave64 container"));
    }
    let (mut pcm, mut data) = (None, None);
    let mut at = 40;
    for _ in 0..MAX_CHUNKS {
        if at == end {
            break;
        }
        if end - at < 24 {
            return Err(invalid("short Wave64 chunk"));
        }
        r.seek(SeekFrom::Start(at))?;
        let head = read::<24>(r)?;
        let size = u64_at(&head, 16);
        let start = at + 24;
        if !(24..=end - at).contains(&size) {
            return Err(invalid("invalid Wave64 chunk length"));
        }
        let len = size - 24;
        at = at
            .checked_add(size)
            .and_then(|pos| pos.checked_add((8 - pos % 8) % 8))
            .filter(|&pos| pos <= end)
            .ok_or_else(|| invalid("invalid Wave64 chunk alignment"))?;
        if head[4..16] != CHUNK_TAIL {
            continue;
        }
        match &head[..4] {
            b"fmt " if pcm.is_none() => pcm = Some(PcmFormat::read(r, len)?),
            b"data" if data.is_none() => data = Some((start, len)),
            b"fmt " | b"data" => return Err(invalid("duplicate Wave64 audio chunk")),
            _ => {}
        }
    }
    if at != end {
        return Err(err(
            ErrorKind::Unsupported,
            "Wave64 chunk count exceeds scan limit",
        ));
    }
    let pcm = pcm.ok_or_else(|| invalid("missing Wave64 format"))?;
    let (start, size) = data.ok_or_else(|| invalid("missing Wave64 audio payload"))?;
    if size % pcm.align as u64 != 0 {
        return Err(invalid("incomplete Wave64 PCM frame"));
    }
    let frames = size / pcm.align as u64;
    r.seek(SeekFrom::Start(start))?;
    Ok(Some(Parts { pcm, start, frames }))
}

pub(crate) fn decoder(source: Box<dyn Media>, parts: Parts) -> Box<dyn Decoder> {
    Box::new(Rf64 {
        source,
        parts,
        bytes: Vec::new(),
        pos: 0,
    })
}

struct Rf64 {
    source: Box<dyn Media>,
    parts: Parts,
    bytes: Vec<u8>,
    pos: u64,
}

impl Decoder for Rf64 {
    fn format(&self) -> Format {
        self.parts.pcm.audio
    }

    fn total_frames(&self) -> Option<u64> {
        Some(self.parts.frames)
    }

    fn position(&self) -> u64 {
        self.pos
    }

    fn seek(&mut self, pos: u64) -> io::Result<()> {
        if pos > self.parts.frames {
            return Err(err(ErrorKind::InvalidInput, "seek beyond RF64 audio"));
        }
        // The complete extent was checked, so the last frame fits in a u64.
        self.source.seek(SeekFrom::Start(
            self.parts.start + pos * self.parts.pcm.align as u64,
        ))?;
        self.pos = pos;
        Ok(())
    }

    fn read(&mut self, target: AudioMut<'_>) -> io::Result<usize> {
        let channels = usize::from(self.format().channels);
        let encoding = self.format().encoding;
        let samples = match (&target, encoding) {
            (AudioMut::S32(out), Encoding::S32 { .. }) => out.len(),
            (AudioMut::F32(out), Encoding::F32) => out.len(),
            _ => return Err(err(ErrorKind::InvalidInput, "wrong RF64 PCM buffer")),
        };
        let frames = (self.parts.frames - self.pos).min((samples / channels).min(4096) as u64);
        if frames == 0 {
            return if self.pos == self.parts.frames {
                Ok(0)
            } else {
                Err(err(
                    ErrorKind::InvalidInput,
                    "no complete RF64 PCM frame fits",
                ))
            };
        }
        self.bytes.resize(frames as usize * self.parts.pcm.align, 0);
        self.source.read_exact(&mut self.bytes)?;
        let width = self.parts.pcm.width;
        match target {
            AudioMut::S32(out) => {
                let Encoding::S32 { valid_bits } = encoding else {
                    unreachable!()
                };
                let mask = u32::MAX << (32 - valid_bits);
                for (sample, raw) in out.iter_mut().zip(self.bytes.chunks_exact(width)) {
                    let mut bytes = [0; 4];
                    bytes[4 - width..].copy_from_slice(raw);
                    if width == 1 {
                        bytes[3] ^= 0x80;
                    }
                    *sample = (u32::from_le_bytes(bytes) & mask) as i32;
                }
            }
            AudioMut::F32(out) => {
                for (sample, raw) in out.iter_mut().zip(self.bytes.chunks_exact(width)) {
                    *sample = f32::from_bits(u32_at(raw, 0));
                }
            }
            AudioMut::Dsd(_) => unreachable!(),
        }
        self.pos += frames;
        Ok(frames as usize)
    }
}
