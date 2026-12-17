//! MP3 as a bounded RIFF/WAVE data substream, and MPEG Layer III frame
//! header bitrate inspection independent of tags and container size.
use crate::err;
use ddb_plugin_api::Media;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};

pub(super) fn inspect(media: &mut dyn Media) -> io::Result<Option<(u64, u64)>> {
    if !media.is_seekable() {
        return Ok(None);
    }
    let mut head = [0; 12];
    media.seek(SeekFrom::Start(0))?;
    if media.read_exact(&mut head).is_err() || &head[..4] != b"RIFF" || &head[8..] != b"WAVE" {
        media.seek(SeekFrom::Start(0))?;
        return Ok(None);
    }
    let end = 8 + u64::from(u32::from_le_bytes(head[4..8].try_into().unwrap()));
    let physical = media
        .byte_len()
        .map_or_else(|| media.seek(SeekFrom::End(0)), Ok)?;
    let (mut at, mut mp3, mut data) = (12, false, None);
    for _ in 0..4096 {
        if end.saturating_sub(at) < 8 || end > physical {
            break;
        }
        media.seek(SeekFrom::Start(at))?;
        let mut header = [0; 8];
        media.read_exact(&mut header)?;
        let n = u64::from(u32::from_le_bytes(header[4..].try_into().unwrap()));
        let start = at + 8;
        at = start + n + n % 2;
        if at > end {
            break;
        }
        match &header[..4] {
            b"fmt " if n >= 16 => {
                let mut tag = [0; 2];
                media.read_exact(&mut tag)?;
                mp3 = u16::from_le_bytes(tag) == 0x55;
                if !mp3 {
                    break;
                }
            }
            b"data" if n > 4 => {
                data = Some((start, n));
            }
            _ => {}
        }
        if mp3 && data.is_some() {
            break;
        }
    }
    media.seek(SeekFrom::Start(0))?;
    Ok(mp3.then_some(data).flatten())
}

pub(super) fn section(
    mut media: Box<dyn Media>,
    start: u64,
    length: u64,
) -> io::Result<Box<dyn Media>> {
    media.seek(SeekFrom::Start(start))?;
    Ok(Box::new(Section {
        media,
        start,
        length,
        pos: 0,
    }))
}

struct Section {
    media: Box<dyn Media>,
    start: u64,
    length: u64,
    pos: u64,
}
impl Read for Section {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        let limit = dst
            .len()
            .min((self.length - self.pos).min(usize::MAX as u64) as usize);
        let n = self.media.read(&mut dst[..limit])?;
        self.pos += n as u64;
        Ok(n)
    }
}
impl Seek for Section {
    fn seek(&mut self, offset: SeekFrom) -> io::Result<u64> {
        let to = match offset {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(n) => self.length.checked_add_signed(n),
            SeekFrom::Current(n) => self.pos.checked_add_signed(n),
        }
        .filter(|&n| n <= self.length)
        .ok_or_else(|| err(ErrorKind::InvalidInput, "seek outside MPEG audio chunk"))?;
        self.media.seek(SeekFrom::Start(self.start + to))?;
        self.pos = to;
        Ok(to)
    }
}
impl Media for Section {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        Some(self.length)
    }
}

#[derive(Eq, PartialEq)]
struct Header {
    kbps: u32,
    sample_rate: u32,
    frame_bytes: usize,
}
fn frame_header(bytes: &[u8]) -> Option<Header> {
    const MPEG1: [u32; 16] = [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0,
    ];
    const MPEG2: [u32; 16] = [
        0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0,
    ];
    let mut header = [0; 4];
    header.copy_from_slice(bytes.get(..4)?);
    let header = u32::from_be_bytes(header);
    let version = (header >> 19) & 3;
    if header >> 21 != 0x7ff || (header >> 17) & 3 != 1 || version == 1 {
        return None;
    }
    let n = ((header >> 12) & 15) as usize;
    let kbps = if version == 3 { MPEG1[n] } else { MPEG2[n] };
    let sample_rate = *[44100, 48000, 32000].get(((header >> 10) & 3) as usize)?
        / match version {
            0 => 4,
            2 => 2,
            _ => 1,
        };
    if kbps == 0 {
        return None;
    }
    let coefficient = if version == 3 { 144_000 } else { 72_000 };
    let frame_bytes = (coefficient * kbps / sample_rate + ((header >> 9) & 1)) as usize;
    Some(Header {
        kbps,
        sample_rate,
        frame_bytes,
    })
}

/// Read a bounded initial run of MPEG Layer III frames. A valid constant
/// header run gives the exact nominal kbps; VBR/Xing inputs are not guessed.
pub fn mp3_header_bitrate(source: &mut dyn Media) -> io::Result<Option<u32>> {
    if !source.is_seekable() {
        return Ok(None);
    }
    let previous = source.stream_position()?;
    let read = (|| {
        let section = inspect(source)?;
        let (base, limit) = section.unwrap_or((0, source.byte_len().unwrap_or(u64::MAX)));
        source.seek(SeekFrom::Start(base))?;
        let mut id3 = [0; 10];
        if source.read_exact(&mut id3).is_err() {
            return Ok(None);
        }
        let skip = if id3.starts_with(b"ID3") && id3[6..].iter().all(|b| b & 128 == 0) {
            10 + id3[6..].iter().fold(0, |n, b| (n << 7) | u64::from(*b))
                + u64::from(id3[3] == 4 && id3[5] & 0x10 != 0) * 10
        } else {
            0
        };
        if skip >= limit {
            return Ok(None);
        }
        source.seek(SeekFrom::Start(base + skip))?;
        let mut data = Vec::new();
        source
            .take((limit - skip).min(128 * 1024))
            .read_to_end(&mut data)?;
        let Some(first) = frame_header(&data) else {
            return Ok(None);
        };
        if data
            .get(..first.frame_bytes)
            .is_some_and(|p| p.windows(4).any(|w| w == b"Xing" || w == b"VBRI"))
        {
            return Ok(None);
        }
        let mut at = 0;
        for _ in 0..5 {
            let Some(h) = data.get(at..).and_then(frame_header) else {
                return Ok(None);
            };
            if h.kbps != first.kbps || h.sample_rate != first.sample_rate {
                return Ok(None);
            }
            at += h.frame_bytes;
        }
        Ok(Some(first.kbps))
    })();
    source.seek(SeekFrom::Start(previous))?;
    read
}
