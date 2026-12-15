//! Explicit QuickTime chapter snapshots for short, sample-clocked AAC-LC.

use super::{
    bad, boxes, bytes, children, clock, find, require, table, text_chapters, unsupported, Atom,
    TrackMedia,
};
use crate::{
    exact_aac::{checkpoint, MAX_SECONDS, PRIMING},
    prepare_exact_aac_range, resolve_chapter_ranges, ChapterRange, ExactAacRange,
};
use ddb_plugin_api::{Decoder, Format, Media, TrackRange};
use std::{
    io::{self, Cursor, ErrorKind, Read, Seek, SeekFrom},
    sync::atomic::AtomicBool,
};

const MAX_INPUT: u64 = 8 * 1024 * 1024;

/// An immutable, fully decoded source with its current half-open chapter ranges.
/// This is not a persistent assertion about a file that may later be replaced.
#[derive(Debug)]
pub struct ExactAacChapters {
    stream: u32,
    ranges: Vec<ChapterRange>,
    decoder: ExactAacRange,
}

impl ExactAacChapters {
    pub fn stream(&self) -> u32 {
        self.stream
    }

    pub fn ranges(&self) -> &[ChapterRange] {
        &self.ranges
    }

    pub fn format(&self) -> Format {
        self.decoder.format()
    }

    pub fn total_frames(&self) -> u64 {
        self.decoder.source_total_frames()
    }

    /// Open an authored range in absolute source coordinates. The caller
    /// enforces the exclusive end and may continue seamlessly into the next
    /// chapter. Recreate the snapshot before restoring a saved selection.
    pub fn into_decoder(mut self, expected: TrackRange) -> io::Result<ExactAacRange> {
        if !self.ranges.iter().any(|entry| entry.range == expected) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "selected AAC chapter range is no longer present; refresh chapters",
            ));
        }
        self.decoder.seek(expected.start)?;
        Ok(self.decoder)
    }
}

/// Validate the selected AAC-LC stream and its sole associated QuickTime
/// text track, then decode the entire presentation once from the beginning.
/// Only seekable isom MP4 up to 8 MiB and 30 seconds, mono/stereo
/// at 44.1 or 48 kHz, with one chunk per track, one 1024-frame audio trim,
/// exact matching clocks and no competing chapter tables are supported.
/// No ordinary packet seek can substitute for this decoder on a later open.
pub fn prepare_exact_aac_chapters(
    mut source: Box<dyn Media>,
    stream: Option<u32>,
    cancel: &AtomicBool,
) -> io::Result<ExactAacChapters> {
    checkpoint(cancel)?;
    let len = source
        .byte_len()
        .filter(|&n| (8..=MAX_INPUT).contains(&n) && source.is_seekable())
        .ok_or_else(|| unsupported("AAC chapters require seekable MP4 within 8 MiB"))?;
    source.rewind()?;
    // Both parsers and the native decoder must see the same bytes, even
    // when the caller's file changes while we are decoding.
    let mut data = vec![0; len as usize];
    for chunk in data.chunks_mut(64 * 1024) {
        checkpoint(cancel)?;
        source.read_exact(chunk)?;
    }
    if source.read(&mut [0])? != 0 {
        return Err(bad("AAC chapter input changed length"));
    }
    drop(source);
    checkpoint(cancel)?;
    let mut r = Snapshot(Cursor::new(data));
    let file = children(&mut r, 0, len)?;
    let movie = require(&file, b"moov")?;
    if bytes::<4>(&mut r, require(&file, b"ftyp")?, 0)? != *b"isom"
        || movie.end - movie.begin > 512 * 1024
        || r.0.get_ref()[movie.begin as usize..movie.end as usize]
            .windows(8)
            .any(|tag| tag == b"iTunSMPB")
    {
        return Err(unsupported(
            "unsupported AAC chapter movie or competing trim",
        ));
    }
    let mdat = require(&file, b"mdat")?;
    let tree = boxes(&mut r, movie)?;
    for &udta in tree.iter().filter(|a| &a.id == b"udta") {
        if find(&boxes(&mut r, udta)?, b"chpl")?.is_some() {
            return Err(unsupported("competing Nero and QuickTime chapters"));
        }
    }
    let (rate, frames) = clock(&mut r, require(&tree, b"mvhd")?)?;
    if !matches!(rate, 44_100 | 48_000) || frames > MAX_SECONDS * u64::from(rate) {
        return Err(unsupported(
            "AAC chapters require a short native movie clock",
        ));
    }
    let tracks: Vec<_> = tree.iter().filter(|a| &a.id == b"trak").collect();
    if tracks.len() != 2 {
        return Err(unsupported(
            "AAC chapters require one audio and one text track",
        ));
    }
    if find(&tree, b"chpl")?.is_some() {
        return Err(unsupported("unexpected movie-level Nero chapter table"));
    }
    let mut audio = None;
    let mut text = None;
    for (index, &track) in tracks.into_iter().enumerate() {
        let track = boxes(&mut r, track)?;
        let tkhd = require(&track, b"tkhd")?;
        let flags = bytes::<4>(&mut r, tkhd, 0)?;
        let id = u32::from_be_bytes(bytes(&mut r, tkhd, 12)?);
        if flags[0] != 0
            || id == 0
            || u64::from(u32::from_be_bytes(bytes(&mut r, tkhd, 20)?)) != frames
        {
            return Err(unsupported("AAC chapter track header or duration mismatch"));
        }
        let media = boxes(&mut r, require(&track, b"mdia")?)?;
        match &bytes::<4>(&mut r, require(&media, b"hdlr")?, 8)? {
            b"soun" if flags[3] & 1 != 0 => {
                let references = boxes(&mut r, require(&track, b"tref")?)?;
                let chap = require(&references, b"chap")?;
                if references.len() != 1
                    || chap.end - chap.begin != 4
                    || clock(&mut r, require(&media, b"mdhd")?)? != (rate, frames + PRIMING)
                {
                    return Err(unsupported(
                        "ambiguous AAC chapter reference or audio clock",
                    ));
                }
                let target = u32::from_be_bytes(bytes(&mut r, chap, 0)?);
                let minf = boxes(&mut r, require(&media, b"minf")?)?;
                let stbl = boxes(&mut r, require(&minf, b"stbl")?)?;
                let channels = aac_lc(&mut r, &stbl, rate)?;
                let span = single_chunk(&mut r, &stbl, true)?;
                audio = Some((index as u32, id, target, span, channels));
            }
            b"text" if find(&track, b"tref")?.is_none() => {
                let media = TrackMedia::read(&mut r, &track, &media, rate)?;
                if media.kind != *b"text" || media.rate != rate || media.duration != frames {
                    return Err(unsupported(
                        "AAC chapter text does not share the audible clock",
                    ));
                }
                let span = single_chunk(&mut r, &media.table, false)?;
                text = Some((id, media, span));
            }
            _ => return Err(unsupported("unexpected AAC chapter track")),
        }
    }
    let (track, id, target, audio_span, channels) =
        audio.ok_or_else(|| unsupported("missing enabled AAC track"))?;
    let (text_id, text, text_span) = text.ok_or_else(|| unsupported("missing chapter text"))?;
    if stream.is_some_and(|s| s != track) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "wrong AAC chapter stream",
        ));
    }
    if id == text_id
        || target != text_id
        || text_span.0 != mdat.begin
        || text_span.1 != audio_span.0
        || audio_span.1 != mdat.end
    {
        return Err(unsupported(
            "AAC chapter association or physical layout mismatch",
        ));
    }

    let chapters = text_chapters(&mut r, &text, rate, &[mdat])?;
    let ranges = resolve_chapter_ranges(&chapters, rate, Some(frames))?;
    // The common preparation path also checks elst, dref, stts, and the
    // decoder's actual presentation length before any range is returned.
    let decoder = prepare_exact_aac_range(
        Box::new(r),
        Some(track),
        TrackRange::new(0, Some(frames))?,
        cancel,
    )?;
    if decoder.format().channels != channels || decoder.source_total_frames() != frames {
        return Err(bad(
            "AAC chapter presentation differs from the decoded source",
        ));
    }
    Ok(ExactAacChapters {
        stream: track,
        ranges,
        decoder,
    })
}

struct Snapshot(Cursor<Vec<u8>>);
impl Read for Snapshot {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}
impl Seek for Snapshot {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.0.seek(pos)
    }
}
impl Media for Snapshot {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        Some(self.0.get_ref().len() as u64)
    }
}

// Each track occupies one contiguous chunk. Reject offsets, sample
// descriptions or sizes which could alias another track or leave a gap.
fn single_chunk(r: &mut dyn Media, atoms: &[Atom], audio: bool) -> io::Result<(u64, u64)> {
    let offsets = table::<4>(r, require(atoms, b"stco")?)?;
    let runs = table::<12>(r, require(atoms, b"stsc")?)?;
    // At most 30 seconds of AAC-LC, including one priming packet.
    let limit = if audio {
        (MAX_SECONDS * 48_000).div_ceil(PRIMING) as usize + 1
    } else {
        super::MAX_ENTRIES
    };
    let sizes = super::sizes(r, require(atoms, b"stsz")?, limit)?;
    let n = sizes.len() as u32;
    if offsets.len() != 1
        || runs.len() != 1
        || find(atoms, b"co64")?.is_some()
        || find(atoms, b"stz2")?.is_some()
        || runs[0][..4] != 1u32.to_be_bytes()
        || runs[0][4..8] != n.to_be_bytes()
        || runs[0][8..] != 1u32.to_be_bytes()
    {
        return Err(unsupported(
            "AAC chapters require one unambiguous chunk per track",
        ));
    }
    if audio {
        // One version-one roll group with recovery distance -1, mapped
        // to all packets. This corroborates, but does not replace, elst.
        let sgpd = require(atoms, b"sgpd")?;
        let sbgp = require(atoms, b"sbgp")?;
        let grouping = bytes::<20>(r, sbgp, 0)?;
        if sgpd.end - sgpd.begin != 18
            || sbgp.end - sbgp.begin != 20
            || bytes::<18>(r, sgpd, 0)? != *b"\x01\0\0\0roll\0\0\0\x02\0\0\0\x01\xff\xff"
            || grouping[..12] != *b"\0\0\0\0roll\0\0\0\x01"
            || grouping[12..16] != n.to_be_bytes()
            || grouping[16..] != 1u32.to_be_bytes()
        {
            return Err(unsupported(
                "AAC chapters require one packet of roll recovery",
            ));
        }
    }
    let start = u64::from(u32::from_be_bytes(offsets[0]));
    let mut end = start;
    for size in sizes {
        if !(1..=16_384).contains(&size) {
            return Err(bad("invalid AAC chapter sample size"));
        }
        end += u64::from(size);
    }
    Ok((start, end))
}

// Accept MPEG-4 Audio with one LC AudioSpecificConfig and no SBR/PS,
// dependency, URL or alternate elementary stream.
fn aac_lc(r: &mut dyn Media, atoms: &[Atom], rate: u32) -> io::Result<u16> {
    let stsd = require(atoms, b"stsd")?;
    bytes::<8>(r, stsd, 0)?;
    let descriptions = children(r, stsd.begin + 8, stsd.end)?;
    let entry = require(&descriptions, b"mp4a")?;
    if descriptions.len() != 1 || u32::from_be_bytes(bytes(r, entry, 24)?) != rate << 16 {
        return Err(unsupported("AAC chapter sample description mismatch"));
    }
    let config = children(r, entry.begin + 28, entry.end)?;
    let esds = require(&config, b"esds")?;
    if config.iter().any(|a| !matches!(&a.id, b"esds" | b"btrt"))
        || esds.end - esds.begin > 96
        || bytes::<4>(r, esds, 0)? != [0; 4]
    {
        return Err(unsupported("unsupported AAC elementary stream description"));
    }
    let mut buf = [0; 92];
    let buf = &mut buf[..(esds.end - esds.begin - 4) as usize];
    r.seek(SeekFrom::Start(esds.begin + 4))?;
    r.read_exact(buf)?;
    let mut root: &[u8] = buf;
    let es = descriptor(&mut root, 3)?;
    let mut fields = es
        .get(3..)
        .ok_or_else(|| bad("short AAC stream descriptor"))?;
    let config = descriptor(&mut fields, 4)?;
    if !root.is_empty()
        || es[2] != 0
        || descriptor(&mut fields, 6)? != [2]
        || !fields.is_empty()
        || !config.starts_with(&[0x40, 0x15])
    {
        return Err(unsupported("unsupported AAC stream descriptor"));
    }
    let mut fields = config
        .get(13..)
        .ok_or_else(|| bad("short AAC codec descriptor"))?;
    let asc = descriptor(&mut fields, 5)?;
    if !fields.is_empty() || !(asc.len() == 2 || asc.len() == 5 && asc[2..] == [0x56, 0xe5, 0]) {
        return Err(unsupported("unsupported AAC configuration extension"));
    }
    let config = u16::from_be_bytes([asc[0], asc[1]]);
    let channels = (config >> 3) & 15;
    // AAC-LC, indexed rate, channel configuration, zero GASpecificConfig flags.
    let index = if rate == 48_000 { 3 } else { 4 };
    if !matches!(channels, 1 | 2) || config != (2 << 11) | (index << 7) | (channels << 3) {
        return Err(unsupported("AAC chapters require mono or stereo AAC-LC"));
    }
    Ok(channels)
}

fn descriptor<'a>(input: &mut &'a [u8], tag: u8) -> io::Result<&'a [u8]> {
    if input.first() != Some(&tag) {
        return Err(bad("missing AAC descriptor"));
    }
    let mut n = 0;
    for i in 1..=4 {
        let b = *input.get(i).ok_or_else(|| bad("short AAC descriptor"))?;
        n = (n << 7) | usize::from(b & 127);
        if b & 128 == 0 {
            let (value, rest) = input[i + 1..]
                .split_at_checked(n)
                .ok_or_else(|| bad("truncated AAC descriptor"))?;
            *input = rest;
            return Ok(value);
        }
    }
    Err(bad("invalid AAC descriptor size"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_refuses_oversize_before_reading_and_checks_descriptor_lengths() {
        let source = Snapshot(Cursor::new(vec![0; MAX_INPUT as usize + 1]));
        let error = prepare_exact_aac_chapters(Box::new(source), None, &AtomicBool::new(false))
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported);
        assert!(error.to_string().contains("8 MiB"));
        for bytes in [
            &[5][..],
            &[5, 0x80, 0x80, 0x80, 0x80, 2, 3, 4],
            &[5, 0x80, 0x80, 0x80, 3, 1, 2],
            &[4, 2, 1, 2],
        ] {
            assert!(descriptor(&mut &bytes[..], 5).is_err());
        }
        let mut bytes = &[5, 2, 1, 2, 3][..];
        assert_eq!(descriptor(&mut bytes, 5).unwrap(), [1, 2]);
        assert_eq!(bytes, [3]);
    }
}
