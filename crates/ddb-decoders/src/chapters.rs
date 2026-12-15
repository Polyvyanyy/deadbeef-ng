//! Embedded chapter metadata on the source's presentation timeline.

use crate::mp4_trim::{children, first, get, Atom};
use ddb_plugin_api::{Media, TrackRange};
use std::{
    io::{self, ErrorKind, SeekFrom},
    time::Duration,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Chapter {
    pub title: String,
    /// Exact source presentation time, relative to the first audible frame.
    pub start: Duration,
    /// An explicit exclusive end, or the next chapter start / source end.
    pub end: Option<Duration>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChapterRange {
    pub title: String,
    /// Half-open interval in the PCM decoder's original frame coordinates.
    pub range: TrackRange,
}

fn malformed(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

pub(super) fn validate(chapters: &[Chapter]) -> io::Result<()> {
    for (i, c) in chapters.iter().enumerate() {
        if c.end.is_some_and(|end| end <= c.start) {
            return Err(malformed("reversed or empty chapter interval"));
        }
        if let Some(next) = chapters.get(i + 1) {
            if next.start <= c.start || c.end.is_some_and(|end| end > next.start) {
                return Err(malformed("unordered or overlapping chapters"));
            }
        }
    }
    Ok(())
}

/// Build exact half-open PCM ranges. Uses the same integer round-to-nearest
/// rule for both sides of a chapter boundary. Pass the decoder's presentation
/// rate and total frame count, after any container-specific trim. Empty,
/// overlapping, and out-of-source intervals are rejected rather than clipped.
pub fn resolve_chapter_ranges(
    chapters: &[Chapter],
    sample_rate: u32,
    total_frames: Option<u64>,
) -> io::Result<Vec<ChapterRange>> {
    if sample_rate == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "zero chapter sample rate",
        ));
    }
    validate(chapters)?;
    let frame = |t: Duration| {
        u64::try_from((t.as_nanos() * u128::from(sample_rate) + 500_000_000) / 1_000_000_000)
            .map_err(|_| malformed("chapter position exceeds frame limits"))
    };
    chapters
        .iter()
        .enumerate()
        .map(|(i, chapter)| {
            let start = frame(chapter.start)?;
            let end = chapter
                .end
                .or_else(|| chapters.get(i + 1).map(|c| c.start))
                .map(frame)
                .transpose()?
                .or(total_frames);
            if end.is_some_and(|p| p <= start)
                || total_frames.is_some_and(|n| start >= n || end.is_some_and(|p| p > n))
            {
                return Err(malformed("empty or out-of-source PCM chapter"));
            }
            Ok(ChapterRange {
                title: chapter.title.clone(),
                range: TrackRange { start, end },
            })
        })
        .collect()
}

/// Read embedded chapters without decoding audio or running an external
/// demuxer. The media cursor is restored. Movie-level MP4/M4B Nero chapters
/// apply to every audio stream; QuickTime text chapters are distinct and
/// currently return `Unsupported`. Ogg Vorbis and Opus use the comment
/// header from the requested logical stream, or the default audio stream
/// in the first Ogg link. Matroska uses the default (or first) simple
/// edition. Alternate timelines, nested, linked, and track-specific chapter
/// atoms are not resolved. Other formats yield an empty list.
pub fn read_chapters(source: &mut dyn Media, stream: Option<u32>) -> io::Result<Vec<Chapter>> {
    if !source.is_seekable() {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "chapter discovery requires seekable media",
        ));
    }
    let position = source.stream_position()?;
    let parsed = (|| {
        let Some(length) = source.byte_len().filter(|&n| n >= 8) else {
            return Ok(Vec::new());
        };
        let prefix = get::<8>(source, 0)?;
        if &prefix[..4] == b"OggS" {
            source.seek(SeekFrom::Start(0))?;
            return crate::ogg_chapters::read(source, stream);
        }
        if prefix[..4] == [0x1a, 0x45, 0xdf, 0xa3] {
            return crate::matroska_chapters::read(source, length);
        }
        if &prefix[4..] == b"ftyp" {
            return mp4_chapters(source, length);
        }
        Ok(Vec::new())
    })();
    source.seek(SeekFrom::Start(position))?;
    parsed
}

fn mp4_chapters(r: &mut dyn Media, length: u64) -> io::Result<Vec<Chapter>> {
    let movie = Atom {
        id: *b"root",
        begin: 0,
        end: length,
    };
    let movie = first(r, movie, b"moov")?.ok_or_else(|| malformed("missing MP4 movie box"))?;
    let mut chpl = None;
    for udta in children(r, movie.begin, movie.end)?
        .into_iter()
        .filter(|a| &a.id == b"udta")
    {
        for table in children(r, udta.begin, udta.end)?
            .into_iter()
            .filter(|a| &a.id == b"chpl")
        {
            if chpl.replace(table).is_some() {
                return Err(malformed("duplicate MP4 chapter tables"));
            }
        }
    }
    if let Some(table) = chpl {
        let chapters = read_chpl(r, table)?;
        if !chapters.is_empty() {
            return Ok(chapters);
        }
    }
    for track in children(r, movie.begin, movie.end)?
        .into_iter()
        .filter(|a| &a.id == b"trak")
    {
        if let Some(reference) = first(r, track, b"tref")? {
            if first(r, reference, b"chap")?.is_some() {
                return Err(io::Error::new(
                    ErrorKind::Unsupported,
                    "MP4 QuickTime chapter text tracks are not supported",
                ));
            }
        }
    }
    Ok(Vec::new())
}

fn read_chpl(r: &mut dyn Media, table: Atom) -> io::Result<Vec<Chapter>> {
    // Nero atom: full-box header, reserved word (version 1), u8 count.
    // Each entry is a timestamp at 10 MHz and a length-prefixed UTF-8 title.
    const TICKS_PER_SECOND: u64 = 10_000_000;
    const MAX_BYTES: u64 = 9 + 255 * (9 + 255);
    let n = table.end - table.begin;
    if !(5..=MAX_BYTES).contains(&n) {
        return Err(malformed("invalid MP4 chapter table size"));
    }
    let mut data = vec![0; n as usize];
    r.seek(SeekFrom::Start(table.begin))?;
    r.read_exact(&mut data)?;
    let count_at = match &data[..4] {
        [0, 0, 0, 0] => 4,
        [1, 0, 0, 0] => 8,
        _ => {
            return Err(io::Error::new(
                ErrorKind::Unsupported,
                "MP4 chapter table version",
            ))
        }
    };
    let mut entries = data
        .get(count_at..)
        .ok_or_else(|| malformed("short MP4 chapter header"))?;
    let Some((&count, rest)) = entries.split_first() else {
        return Err(malformed("missing MP4 chapter count"));
    };
    entries = rest;
    let mut chapters = Vec::with_capacity(usize::from(count));
    for _ in 0..count {
        let Some((head, rest)) = entries.split_at_checked(9) else {
            return Err(malformed("short MP4 chapter entry"));
        };
        let ticks = u64::from_be_bytes(head[..8].try_into().unwrap());
        let Some((text, rest)) = rest.split_at_checked(usize::from(head[8])) else {
            return Err(malformed("short MP4 chapter title"));
        };
        let title = std::str::from_utf8(text)
            .ok()
            .filter(|s| !s.contains('\0'))
            .ok_or_else(|| malformed("invalid MP4 chapter title"))?;
        chapters.push(Chapter {
            title: title.to_owned(),
            start: Duration::new(
                ticks / TICKS_PER_SECOND,
                (ticks % TICKS_PER_SECOND) as u32 * 100,
            ),
            end: None,
        });
        entries = rest;
    }
    if !entries.is_empty() {
        return Err(malformed("unexpected bytes in MP4 chapter table"));
    }
    validate(&chapters)?;
    Ok(chapters)
}
