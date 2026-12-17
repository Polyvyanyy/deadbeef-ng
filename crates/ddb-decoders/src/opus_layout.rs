//! Bounded single-link Ogg Opus validation for the explicit local helper.

use crate::{err, ogg_chapters::Page};
use std::{
    io::{self, ErrorKind, Read},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

const MAX_FILE_BYTES: usize = 32 * 1024 * 1024;
const MAX_PAGES: usize = 131_072;
const MAX_TAG_BYTES: usize = 1024 * 1024;
const MAX_PACKET_BYTES: usize = 65_535;
const UNSET_GRANULE: u64 = u64::MAX;

pub(super) struct OpusLayout {
    #[cfg(any(feature = "ffmpeg-extra", test))]
    pub channels: u16,
    pub frames: u64,
    #[cfg(feature = "ffmpeg-extra")]
    pub serial: u32,
    #[cfg(feature = "ffmpeg-extra")]
    pub comments: Vec<u8>,
}

fn bad(reason: &'static str) -> io::Error {
    err(ErrorKind::InvalidData, reason)
}

fn unsupported(reason: &'static str) -> io::Error {
    err(ErrorKind::Unsupported, reason)
}

fn checkpoint(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Acquire) {
        return Err(err(ErrorKind::Interrupted, "Opus validation cancelled"));
    }
    Ok(())
}

pub(super) fn scan(
    reader: &mut impl Read,
    file_size: u64,
    expected_serial: Option<u32>,
    cancel: &AtomicBool,
) -> io::Result<OpusLayout> {
    let scan_deadline = Instant::now() + Duration::from_secs(5);
    let mut left = usize::try_from(file_size)
        .ok()
        .filter(|&n| n <= MAX_FILE_BYTES)
        .ok_or_else(|| unsupported("Ogg Opus exceeds the single-link validation budget"))?;
    let mut pages = MAX_PAGES;
    checkpoint(cancel)?;
    let first = Page::read(reader, &mut left, &mut pages)?;
    if first.flags != 2 || first.sequence != 0 || first.granule != 0 {
        return Err(bad("invalid Ogg Opus beginning-of-stream page"));
    }
    let stream = first.serial;
    if expected_serial.is_some_and(|id| id != stream) {
        return Err(err(
            ErrorKind::InvalidInput,
            "requested Opus stream serial does not match",
        ));
    }
    if first.laces.len() != 1 || first.bytes.len() < 19 || !first.bytes.starts_with(b"OpusHead") {
        return Err(unsupported(
            "only single-link mapping-family-0 Ogg Opus is supported",
        ));
    }
    let header = &first.bytes;
    let channels = u16::from(header[9]);
    if header[8] != 1
        || !match header[18] {
            0 => (1..=2).contains(&channels),
            1 => (1..=8).contains(&channels) && header.len() >= 21 + usize::from(channels),
            255 => (1..=32).contains(&channels) && header.len() >= 21 + usize::from(channels),
            _ => false,
        }
    {
        return Err(unsupported("unsupported Opus identification header"));
    }
    // OpusHead's original input sample rate is advisory. These coordinates
    // are always at 48 kHz.
    let skip = u64::from(u16::from_le_bytes([header[10], header[11]]));
    let mut seq = 1;
    let mut pending = Vec::new();
    let mut tags_done = false;
    #[cfg(feature = "ffmpeg-extra")]
    let mut comments = Vec::new();
    let mut duration = 0u64;
    let mut last_granule = 0;
    while left != 0 {
        checkpoint(cancel)?;
        if Instant::now() >= scan_deadline {
            return Err(err(ErrorKind::TimedOut, "Ogg Opus validation timed out"));
        }
        let page = Page::read(reader, &mut left, &mut pages)?;
        if page.flags & 2 != 0 || page.serial != stream {
            return Err(unsupported(
                "chained or multiplexed Ogg Opus is not supported",
            ));
        }
        if page.sequence != seq
            || (page.flags & 1 != 0) == pending.is_empty()
            || page.laces.is_empty()
        {
            return Err(bad("discontinuous Ogg Opus page sequence"));
        }
        seq += 1;
        let eos = page.flags & 4 != 0;
        let mut at = 0;
        let mut complete = 0;
        let audio_page = tags_done;
        for (i, &lace) in page.laces.iter().enumerate() {
            let n = usize::from(lace);
            let max = if tags_done {
                MAX_PACKET_BYTES
            } else {
                MAX_TAG_BYTES
            };
            if pending.len() + n > max {
                return Err(unsupported("Ogg Opus packet exceeds the validation limit"));
            }
            pending.extend_from_slice(&page.bytes[at..at + n]);
            at += n;
            if lace == 255 {
                continue;
            }
            if !tags_done {
                if i + 1 != page.laces.len() {
                    return Err(bad("Opus audio shares a comment-header page"));
                }
                validate_tags(&pending)?;
                #[cfg(feature = "ffmpeg-extra")]
                {
                    comments = std::mem::take(&mut pending);
                }
                tags_done = true;
            } else {
                duration = duration
                    .checked_add(packet_frames(&pending)?)
                    .ok_or_else(|| bad("Ogg Opus duration overflow"))?;
            }
            complete += 1;
            pending.clear();
        }
        if !audio_page {
            if eos || (if complete == 0 { UNSET_GRANULE } else { 0 }) != page.granule {
                return Err(bad("invalid Ogg Opus comment granule position"));
            }
        } else if eos {
            if left != 0 {
                return Err(unsupported("content after Ogg Opus EOS is not supported"));
            }
            if complete == 0
                || !pending.is_empty()
                || page.granule < last_granule
                || page.granule > duration
                || page.granule <= skip
            {
                return Err(bad("invalid Ogg Opus final granule position"));
            }
            return Ok(OpusLayout {
                #[cfg(any(feature = "ffmpeg-extra", test))]
                channels,
                frames: page.granule - skip,
                #[cfg(feature = "ffmpeg-extra")]
                serial: stream,
                #[cfg(feature = "ffmpeg-extra")]
                comments,
            });
        } else if complete == 0 {
            if page.granule != UNSET_GRANULE {
                return Err(bad("Ogg Opus partial packet has a granule position"));
            }
        } else {
            if page.granule != duration {
                return Err(unsupported(
                    "nonzero Opus granule origin or discontinuous audio",
                ));
            }
            last_granule = duration;
        }
    }
    Err(bad("Ogg Opus link has no complete EOS page"))
}

/// Look for validated EOS pages in a small tail window. This does not
/// scan or decode a whole file just to get Opus's audible frame count.
#[cfg(feature = "native-codecs")]
pub(super) fn tail_granules(
    source: &mut dyn ddb_plugin_api::Media,
    size: u64,
) -> io::Result<Vec<(u32, u64)>> {
    let len = size.min(256 * 1024);
    source.seek(std::io::SeekFrom::Start(size - len))?;
    let mut tail = vec![0; len as usize];
    source.read_exact(&mut tail)?;
    let mut result = Vec::new();
    let mut pos = 0;
    let mut pages = 1024;
    while pos + 27 <= tail.len() && pages != 0 {
        let Some(next) = tail[pos..].windows(4).position(|b| b == b"OggS") else {
            break;
        };
        let start = pos + next;
        let mut input = &tail[start..];
        let mut bytes = input.len();
        match Page::read(&mut input, &mut bytes, &mut pages) {
            Ok(page) => {
                if page.flags & 4 != 0 && page.granule != UNSET_GRANULE {
                    result.push((page.serial, page.granule));
                }
                pos = tail.len() - input.len();
            }
            Err(_) => pos = start + 4,
        }
    }
    Ok(result)
}

fn validate_tags(packet: &[u8]) -> io::Result<()> {
    let mut rest = packet
        .strip_prefix(b"OpusTags")
        .ok_or_else(|| bad("missing OpusTags header"))?;
    fn count(data: &mut &[u8]) -> io::Result<usize> {
        let (head, tail) = data
            .split_at_checked(4)
            .ok_or_else(|| bad("short OpusTags field"))?;
        *data = tail;
        Ok(u32::from_le_bytes(head.try_into().unwrap()) as usize)
    }
    let vendor = count(&mut rest)?;
    rest = rest
        .get(vendor..)
        .ok_or_else(|| bad("short OpusTags vendor"))?;
    let comments = count(&mut rest)?;
    if comments > 16_384 || comments > rest.len() / 4 {
        return Err(bad("invalid OpusTags comment count"));
    }
    for _ in 0..comments {
        let size = count(&mut rest)?;
        rest = rest
            .get(size..)
            .ok_or_else(|| bad("short OpusTags comment"))?;
    }
    Ok(())
}

pub(super) fn packet_frames(packet: &[u8]) -> io::Result<u64> {
    let toc = *packet
        .first()
        .ok_or_else(|| bad("empty Opus audio packet"))?;
    let config = usize::from(toc >> 3);
    let frame = match config {
        0..12 => [480, 960, 1920, 2880][config % 4],
        12..16 => [480, 960][config % 2],
        _ => [120, 240, 480, 960][config % 4],
    };
    let count = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => u64::from(*packet.get(1).ok_or_else(|| bad("short Opus frame count"))? & 63),
    };
    let n = frame * count;
    if !(1..=5760).contains(&n) {
        return Err(bad("invalid Opus packet duration"));
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERIAL: u32 = 1729;

    fn page(serial: u32, seq: u32, flags: u8, granule: u64, packet: &[u8]) -> Vec<u8> {
        assert!(packet.len() < 255);
        let mut bytes = b"OggS\0".to_vec();
        bytes.push(flags);
        bytes.extend(granule.to_le_bytes());
        bytes.extend(serial.to_le_bytes());
        bytes.extend(seq.to_le_bytes());
        bytes.extend(0u32.to_le_bytes());
        bytes.extend([1, packet.len() as u8]);
        bytes.extend(packet);
        let mut crc = 0u32;
        for &byte in &bytes {
            crc ^= u32::from(byte) << 24;
            for _ in 0..8 {
                crc = (crc << 1) ^ if crc >> 31 != 0 { 0x04c1_1db7 } else { 0 };
            }
        }
        bytes[22..26].copy_from_slice(&crc.to_le_bytes());
        bytes
    }

    fn header(mapping: u8) -> Vec<u8> {
        let mut header = b"OpusHead".to_vec();
        header.extend([1, 2]);
        header.extend(312u16.to_le_bytes());
        header.extend(44_100u32.to_le_bytes()); // Source hint, not the packet clock.
        header.extend(0i16.to_le_bytes());
        header.push(mapping);
        page(SERIAL, 0, 2, 0, &header)
    }

    fn tags() -> Vec<u8> {
        let mut tags = b"OpusTags".to_vec();
        tags.extend(0u32.to_le_bytes()); // Empty vendor.
        tags.extend(0u32.to_le_bytes()); // No comments.
        page(SERIAL, 1, 0, 0, &tags)
    }

    fn normal_prefix() -> Vec<u8> {
        [header(0), tags(), page(SERIAL, 2, 0, 960, &[0xf8, 0])].concat()
    }

    fn check(bytes: &[u8], serial: Option<u32>) -> io::Result<OpusLayout> {
        scan(
            &mut &bytes[..],
            bytes.len() as u64,
            serial,
            &AtomicBool::new(false),
        )
    }

    fn expect(bytes: &[u8], serial: Option<u32>, kind: ErrorKind) {
        assert_eq!(check(bytes, serial).err().unwrap().kind(), kind);
    }

    #[test]
    fn opus_layout_counts_preskip_final_trim_and_contiguous_audio() {
        let good = [normal_prefix(), page(SERIAL, 3, 4, 1680, &[0xf8, 0])].concat();
        let layout = check(&good, Some(SERIAL)).unwrap();
        assert_eq!((layout.channels, layout.frames), (2, 1680 - 312));
        let only_eos = [header(0), tags(), page(SERIAL, 2, 4, 840, &[0xf8, 0])].concat();
        assert_eq!(check(&only_eos, None).unwrap().frames, 840 - 312);

        for granule in [312, 959, 1921, UNSET_GRANULE] {
            let bad = [normal_prefix(), page(SERIAL, 3, 4, granule, &[0xf8, 0])].concat();
            expect(&bad, None, ErrorKind::InvalidData);
        }
        expect(&normal_prefix(), None, ErrorKind::InvalidData);
        let origin = [header(0), tags(), page(SERIAL, 2, 0, 961, &[0xf8, 0])].concat();
        expect(&origin, None, ErrorKind::Unsupported);
    }

    #[test]
    fn opus_layout_rejects_foreign_streams_mapping_and_invalid_bounds() {
        let good = [normal_prefix(), page(SERIAL, 3, 4, 1680, &[0xf8, 0])].concat();
        expect(&good, Some(SERIAL + 1), ErrorKind::InvalidInput);
        expect(&[header(1), tags()].concat(), None, ErrorKind::Unsupported);
        let foreign = page(SERIAL + 1, 0, 2, 0, b"another stream");
        expect(&[header(0), foreign].concat(), None, ErrorKind::Unsupported);
        expect(
            &[good.clone(), good.clone()].concat(),
            None,
            ErrorKind::Unsupported,
        );

        let mut bad = good;
        let last = bad.len() - 1;
        bad[last] ^= 1;
        expect(&bad, None, ErrorKind::InvalidData);

        assert_eq!(
            scan(
                &mut io::empty(),
                MAX_FILE_BYTES as u64 + 1,
                None,
                &AtomicBool::new(false)
            )
            .err()
            .unwrap()
            .kind(),
            ErrorKind::Unsupported
        );
        for bad in [&[][..], &[0xfb], &[0xfb, 0], &[0xfb, 7]] {
            assert_eq!(
                packet_frames(bad).unwrap_err().kind(),
                ErrorKind::InvalidData
            );
        }
        assert_eq!(packet_frames(&[0x0b, 6]).unwrap(), 5760);
    }
}
