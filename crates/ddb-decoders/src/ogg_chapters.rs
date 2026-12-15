//! Bounded chapter discovery for Ogg Vorbis, Opus and FLAC.

use crate::chapters::{validate, Chapter};
use ddb_plugin_api::Media;
use std::{
    collections::BTreeMap,
    io::{self, ErrorKind, Read},
    time::{Duration, Instant},
};

const MAX_PREFIX_BYTES: usize = 2 * 1024 * 1024;
const MAX_HEADER_PACKET: usize = 1024 * 1024;
const MAX_PREFIX_PAGES: usize = 256;
const MAX_STREAMS: usize = 64;
const MAX_COMMENTS: usize = 16_384;
const MAX_TITLE_BYTES: usize = 16_384;

fn bad(reason: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, reason)
}

const CRC_TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < table.len() {
        let mut remainder = (i as u32) << 24;
        let mut bit = 0;
        while bit < 8 {
            remainder = (remainder << 1) ^ if remainder >> 31 != 0 { 0x04c1_1db7 } else { 0 };
            bit += 1;
        }
        table[i] = remainder;
        i += 1;
    }
    table
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Codec {
    Vorbis,
    Opus,
    Flac,
}

fn codec(first_packet: &[u8]) -> io::Result<Option<Codec>> {
    if first_packet.starts_with(b"\x01vorbis") {
        if first_packet.len() < 30 {
            return Err(bad("short Ogg Vorbis identification header"));
        }
        Ok(Some(Codec::Vorbis))
    } else if first_packet.starts_with(b"OpusHead") {
        if first_packet.len() < 19 {
            return Err(bad("short Ogg Opus identification header"));
        }
        Ok(Some(Codec::Opus))
    } else if first_packet.starts_with(b"\x7fFLAC") {
        // Ogg FLAC mapping 1.0: the identification packet contains
        // a 34-byte native STREAMINFO block before any comment packet.
        if first_packet.len() != 51 || first_packet.get(9..17) != Some(b"fLaC\0\0\0\x22") {
            return Err(bad("invalid Ogg FLAC identification header"));
        }
        if first_packet[5..7] != [1, 0] {
            return Err(io::Error::new(
                ErrorKind::Unsupported,
                "unsupported Ogg FLAC mapping version",
            ));
        }
        Ok(Some(Codec::Flac))
    } else {
        Ok(None)
    }
}

pub(super) struct Page {
    pub flags: u8,
    pub serial: u32,
    pub sequence: u32,
    pub granule: u64,
    pub laces: Vec<u8>,
    pub bytes: Vec<u8>,
}

impl Page {
    pub(super) fn read(
        r: &mut (impl Read + ?Sized),
        bytes_left: &mut usize,
        pages_left: &mut usize,
    ) -> io::Result<Self> {
        let mut h = [0; 27];
        *pages_left = pages_left
            .checked_sub(1)
            .ok_or_else(|| bad("Ogg page limit"))?;
        *bytes_left = bytes_left
            .checked_sub(h.len())
            .ok_or_else(|| bad("Ogg byte limit"))?;
        r.read_exact(&mut h)?;
        if &h[..5] != b"OggS\0" || h[5] & !7 != 0 {
            return Err(bad("invalid Ogg page header"));
        }
        let n = usize::from(h[26]);
        let mut laces = vec![0; n];
        *bytes_left = bytes_left
            .checked_sub(n)
            .ok_or_else(|| bad("Ogg byte limit"))?;
        r.read_exact(&mut laces)?;
        let n = laces.iter().map(|&n| usize::from(n)).sum::<usize>();
        *bytes_left = bytes_left
            .checked_sub(n)
            .ok_or_else(|| bad("Ogg byte limit"))?;
        let mut bytes = vec![0; n];
        r.read_exact(&mut bytes)?;
        let want = u32::from_le_bytes(h[22..26].try_into().unwrap());
        h[22..26].fill(0);
        let actual = h.iter().chain(&laces).chain(&bytes).fold(0u32, |crc, &b| {
            let i = ((crc >> 24) as u8 ^ b) as usize;
            (crc << 8) ^ CRC_TABLE[i]
        });
        if actual != want {
            return Err(bad("Ogg page checksum mismatch"));
        }
        Ok(Self {
            flags: h[5],
            serial: u32::from_le_bytes(h[14..18].try_into().unwrap()),
            sequence: u32::from_le_bytes(h[18..22].try_into().unwrap()),
            granule: u64::from_le_bytes(h[6..14].try_into().unwrap()),
            laces,
            bytes,
        })
    }
}

/// A first-link comment packet does not establish the whole timeline.
pub(super) fn verify_chapter_link(
    r: &mut dyn Media,
    stream: Option<u32>,
) -> io::Result<(Codec, u64)> {
    const MAX_BYTES: u64 = 128 * 1024 * 1024;
    const MAX_PAGES: usize = 131_072;
    let mut left = r
        .byte_len()
        .filter(|&n| n != 0 && n <= MAX_BYTES)
        .ok_or_else(|| {
            io::Error::new(
                ErrorKind::Unsupported,
                "Ogg chapter link exceeds the verification budget",
            )
        })? as usize;
    let mut pages = MAX_PAGES;
    let deadline = Instant::now() + Duration::from_secs(5);
    r.rewind()?;
    let head = Page::read(r, &mut left, &mut pages)?;
    let unsupported = || {
        io::Error::new(
            ErrorKind::Unsupported,
            "native Ogg chapters require a single Vorbis or FLAC link",
        )
    };
    if head.flags != 2 || head.sequence != 0 || head.granule != 0 {
        return Err(unsupported());
    }
    let kind = match (head.laces.as_slice(), codec(&head.bytes)?) {
        ([30], Some(Codec::Vorbis)) => Codec::Vorbis,
        ([51], Some(Codec::Flac)) => Codec::Flac,
        _ => return Err(unsupported()),
    };
    if stream.is_some_and(|id| id != head.serial) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "unknown Ogg chapter stream",
        ));
    }
    let mut sequence = 1;
    let mut continued = false;
    let mut last_granule = 0;
    while left != 0 {
        if pages == 0 || Instant::now() >= deadline {
            return Err(io::Error::new(
                ErrorKind::Unsupported,
                "Ogg chapter link exceeds the verification budget",
            ));
        }
        let page = Page::read(r, &mut left, &mut pages)?;
        if page.serial != head.serial || page.flags & 2 != 0 {
            return Err(io::Error::new(
                ErrorKind::Unsupported,
                "chained or multiplexed Ogg chapters are not supported",
            ));
        }
        if page.sequence != sequence || (page.flags & 1 != 0) != continued || page.laces.is_empty()
        {
            return Err(bad("discontinuous Ogg chapter link"));
        }
        if kind == Codec::Flac && page.granule != u64::MAX {
            if page.granule < last_granule {
                return Err(bad("nonmonotonic Ogg FLAC granule"));
            }
            last_granule = page.granule;
        }
        sequence += 1;
        continued = page.laces.last() == Some(&255);
        if page.flags & 4 == 0 {
            continue;
        }
        if left != 0 {
            return Err(io::Error::new(
                ErrorKind::Unsupported,
                "content follows the Vorbis chapter link",
            ));
        }
        if continued || page.granule == 0 || page.granule == u64::MAX {
            return Err(bad("missing Ogg chapter EOS granule"));
        }
        return Ok((kind, page.granule));
    }
    Err(bad("missing Ogg chapter EOS page"))
}

pub(super) fn read(r: &mut dyn Media, stream: Option<u32>) -> io::Result<Vec<Chapter>> {
    let (mut bytes_left, mut pages_left) = (MAX_PREFIX_BYTES, MAX_PREFIX_PAGES);
    let mut page = || Page::read(r, &mut bytes_left, &mut pages_left);
    let mut p = page()?;
    if p.flags & 2 == 0 {
        return Err(bad("missing Ogg beginning-of-stream page"));
    }
    let mut streams = BTreeMap::new();
    while p.flags & 2 != 0 {
        if streams.len() == MAX_STREAMS || p.sequence != 0 || p.flags & 1 != 0 {
            return Err(bad("invalid Ogg identification page"));
        }
        let id_packet = p
            .laces
            .iter()
            .position(|&n| n < 255)
            .ok_or_else(|| bad("incomplete Ogg identification packet"))?;
        let id_len = p.laces[..=id_packet]
            .iter()
            .map(|&n| usize::from(n))
            .sum::<usize>();
        let mapped = codec(&p.bytes[..id_len])?;
        if mapped.is_some() && id_packet + 1 != p.laces.len() {
            return Err(bad("extra packets on Ogg identification page"));
        }
        if streams.insert(p.serial, mapped).is_some() {
            return Err(bad("duplicate Ogg logical stream"));
        }
        p = page()?;
    }
    let selected = if let Some(id) = stream {
        let codec = streams
            .get(&id)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "unknown Ogg chapter stream"))?;
        codec.map(|c| (id, c))
    } else {
        // Match default PCM probing: first supported stream in serial order.
        streams.into_iter().find_map(|(id, c)| c.map(|c| (id, c)))
    };
    let Some((id, codec)) = selected else {
        return Ok(Vec::new());
    };
    let mut sequence = 1;
    let mut packet = Vec::new();
    loop {
        if p.flags & 2 != 0 {
            return Err(bad("chapter stream ended before its Ogg comment packet"));
        }
        if p.serial == id {
            if p.sequence != sequence
                || (p.flags & 1 != 0) == packet.is_empty()
                || p.laces.is_empty()
            {
                return Err(bad("discontinuous Ogg comment packet"));
            }
            sequence += 1;
            let mut at = 0;
            for &n in &p.laces {
                let len = usize::from(n);
                if packet.len() + len > MAX_HEADER_PACKET {
                    return Err(bad("Ogg comment packet limit"));
                }
                packet.extend_from_slice(&p.bytes[at..at + len]);
                at += len;
                if n != 255 {
                    return comments(codec, &packet);
                }
            }
            if p.flags & 4 != 0 {
                return Err(bad("truncated Ogg comment packet"));
            }
        }
        p = page()?;
    }
}

fn take_u32(bytes: &mut &[u8]) -> io::Result<usize> {
    let Some((word, tail)) = bytes.split_at_checked(4) else {
        return Err(bad("truncated Ogg comment length"));
    };
    *bytes = tail;
    Ok(u32::from_le_bytes(word.try_into().unwrap()) as usize)
}

fn take_sized<'a>(bytes: &mut &'a [u8]) -> io::Result<&'a [u8]> {
    let n = take_u32(bytes)?;
    let Some((value, tail)) = bytes.split_at_checked(n) else {
        return Err(bad("truncated Ogg comment value"));
    };
    *bytes = tail;
    Ok(value)
}

fn digits(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    bytes.iter().try_fold(0u64, |value, &b| {
        value.checked_mul(10)?.checked_add(u64::from(b - b'0'))
    })
}

fn timecode(raw: &[u8]) -> Option<Duration> {
    let mut parts = raw.split(|&b| b == b':');
    let hours = digits(parts.next()?)?;
    let minutes = digits(parts.next()?)?;
    let mut seconds = parts.next()?.split(|&b| b == b'.');
    let whole = digits(seconds.next()?)?;
    let nanos = if let Some(fraction) = seconds.next() {
        if fraction.len() > 9 {
            return None;
        }
        digits(fraction)? as u32 * 10u32.pow(9 - fraction.len() as u32)
    } else {
        0
    };
    if minutes >= 60 || whole >= 60 || parts.next().is_some() || seconds.next().is_some() {
        return None;
    }
    Some(Duration::new(
        hours.checked_mul(3600)?.checked_add(minutes * 60 + whole)?,
        nanos,
    ))
}

#[cfg(all(feature = "ffmpeg-extra", target_os = "linux"))]
pub(super) fn opus_comments(packet: &[u8]) -> io::Result<Vec<Chapter>> {
    comments(Codec::Opus, packet)
}

fn comments(codec: Codec, packet: &[u8]) -> io::Result<Vec<Chapter>> {
    let mut b = match codec {
        Codec::Flac => {
            let Some((header, payload)) = packet.split_at_checked(4) else {
                return Err(bad("short Ogg FLAC comment block"));
            };
            let declared = u32::from_be_bytes([0, header[1], header[2], header[3]]);
            if header[0] & 0x7f != 4 || declared as usize != payload.len() {
                return Err(bad("invalid Ogg FLAC comment block"));
            }
            payload
        }
        Codec::Vorbis | Codec::Opus => {
            let header = if codec == Codec::Vorbis {
                b"\x03vorbis".as_slice()
            } else {
                b"OpusTags".as_slice()
            };
            packet
                .strip_prefix(header)
                .ok_or_else(|| bad("missing Ogg comment header"))?
        }
    };
    take_sized(&mut b)?; // vendor
    let count = take_u32(&mut b)?;
    if count > MAX_COMMENTS || count > b.len() / 4 {
        return Err(bad("invalid Ogg comment count"));
    }
    let mut map = BTreeMap::<u64, (Option<Duration>, Option<&str>)>::new();
    for _ in 0..count {
        let field = take_sized(&mut b)?;
        let Some(eq) = field.iter().position(|&c| c == b'=') else {
            continue;
        };
        let (key, value) = (&field[..eq], &field[eq + 1..]);
        if !key
            .get(..7)
            .is_some_and(|k| k.eq_ignore_ascii_case(b"CHAPTER"))
        {
            continue;
        }
        let Some(id) = key.get(7..10).and_then(digits) else {
            continue;
        };
        let suffix = &key[10..];
        if suffix.is_empty() {
            let stamp = timecode(value).ok_or_else(|| bad("invalid Ogg chapter timecode"))?;
            if map.entry(id).or_default().0.replace(stamp).is_some() {
                return Err(bad("duplicate Ogg chapter timestamp"));
            }
        } else if suffix.eq_ignore_ascii_case(b"NAME") {
            let text = std::str::from_utf8(value)
                .ok()
                .filter(|s| s.len() <= MAX_TITLE_BYTES && !s.contains('\0'))
                .ok_or_else(|| bad("invalid Ogg chapter title"))?;
            if map.entry(id).or_default().1.replace(text).is_some() {
                return Err(bad("duplicate Ogg chapter title"));
            }
        }
    }
    if codec == Codec::Vorbis && b.first().is_none_or(|flag| flag & 1 == 0) {
        return Err(bad("missing Vorbis comment framing bit"));
    }
    if codec == Codec::Flac && !b.is_empty() {
        return Err(bad("trailing data in Ogg FLAC comment block"));
    }
    let result = map
        .into_values()
        .map(|(start, title)| {
            Ok(Chapter {
                title: title.unwrap_or_default().to_owned(),
                start: start.ok_or_else(|| bad("missing Ogg chapter timestamp"))?,
                end: None,
            })
        })
        .collect::<io::Result<Vec<_>>>()?;
    validate(&result)?;
    Ok(result)
}
