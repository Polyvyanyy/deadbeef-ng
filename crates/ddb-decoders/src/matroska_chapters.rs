//! Read simple chapters without reading the contents of audio/video clusters.

use crate::chapters::{validate, Chapter};
use ddb_plugin_api::Media;
use std::{
    io::{self, ErrorKind, SeekFrom},
    time::Duration,
};

const EBML: u32 = 0x1a45_dfa3;
const DOC_TYPE: u32 = 0x4282;
const SEGMENT: u32 = 0x1853_8067;
const CLUSTER: u32 = 0x1f43_b675;
const CHAPTERS: u32 = 0x1043_a770;
const EDITION_ENTRY: u32 = 0x45b9;
const EDITION_HIDDEN: u32 = 0x45bd;
const EDITION_DEFAULT: u32 = 0x45db;
const EDITION_ORDERED: u32 = 0x45dd;
const CHAPTER_ATOM: u32 = 0xb6;
const CHAPTER_START: u32 = 0x91;
const CHAPTER_END: u32 = 0x92;
const CHAPTER_HIDDEN: u32 = 0x98;
const CHAPTER_ENABLED: u32 = 0x4598;
const CHAPTER_SEGMENT_UUID: u32 = 0x6e67;
const CHAPTER_SEGMENT_EDITION_UID: u32 = 0x6ebc;
const CHAPTER_TRACK: u32 = 0x8f;
const CHAPTER_DISPLAY: u32 = 0x80;
const CHAPTER_STRING: u32 = 0x85;
const CHAPTER_PROCESS: u32 = 0x6944;

const MAX_ELEMENTS: usize = 65_536;
const MAX_CHAPTER_BYTES: u64 = 2 * 1024 * 1024;
const MAX_CHAPTERS: usize = 4096;
const MAX_EDITIONS: usize = 64;
const MAX_TITLE_BYTES: u64 = 16_384;

fn bad(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

fn unsupported(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::Unsupported, message)
}

#[derive(Clone, Copy)]
struct Element {
    id: u32,
    at: u64,
    end: Option<u64>,
}
impl Element {
    fn extent(self) -> io::Result<(u64, u64)> {
        let end = self
            .end
            .ok_or_else(|| bad("unknown Matroska metadata size"))?;
        Ok((self.at, end))
    }
}

struct Children {
    at: u64,
    end: u64,
}
impl Children {
    fn new(element: Element) -> io::Result<Self> {
        let (at, end) = element.extent()?;
        Ok(Self { at, end })
    }

    fn next(&mut self, p: &mut Parser<'_>) -> io::Result<Option<Element>> {
        if self.at == self.end {
            return Ok(None);
        }
        let child = p.element(self.at, self.end)?;
        self.at = child.extent()?.1;
        Ok(Some(child))
    }
}

struct Parser<'a> {
    source: &'a mut dyn Media,
    elements_left: usize,
}

impl Parser<'_> {
    fn vint(&mut self, at: &mut u64, end: u64, max: usize) -> io::Result<(u64, u64)> {
        if *at >= end {
            return Err(bad("short EBML element header"));
        }
        let mut data = [0; 8];
        self.source.read_exact(&mut data[..1])?;
        let width = data[0].leading_zeros() as usize + 1;
        if width > max || end - *at < width as u64 {
            return Err(bad("invalid EBML integer width"));
        }
        self.source.read_exact(&mut data[1..width])?;
        *at += width as u64;
        let word = data[..width]
            .iter()
            .fold(0, |a, &b| (a << 8) | u64::from(b));
        let marker = 1 << (7 * width);
        Ok((word, marker))
    }

    fn element(&mut self, mut at: u64, end: u64) -> io::Result<Element> {
        self.elements_left = self
            .elements_left
            .checked_sub(1)
            .ok_or_else(|| bad("Matroska chapter element limit"))?;
        self.source.seek(SeekFrom::Start(at))?;
        let (id, marker) = self.vint(&mut at, end, 4)?;
        let id_data = id - marker;
        // The one-byte ID 0x80 is valid in Matroska (ChapterDisplay).
        // Longer IDs must use a wider representation than the preceding
        // VINT width can provide; the all-ones value is reserved.
        if id_data == marker - 1 || marker > 0x80 && id_data < (marker >> 7) - 1 {
            return Err(bad("invalid EBML element identifier"));
        }
        let (size, marker) = self.vint(&mut at, end, 8)?;
        let size = size - marker;
        let end = if size == marker - 1 {
            None
        } else {
            Some(
                at.checked_add(size)
                    .filter(|&p| p <= end)
                    .ok_or_else(|| bad("EBML element exceeds its parent"))?,
            )
        };
        Ok(Element {
            id: id as u32,
            at,
            end,
        })
    }

    fn uint(&mut self, e: Element) -> io::Result<u64> {
        let (at, end) = e.extent()?;
        let n = end - at;
        if n > 8 {
            return Err(bad("invalid Matroska unsigned integer length"));
        }
        let mut value = [0; 8];
        self.source.seek(SeekFrom::Start(at))?;
        self.source.read_exact(&mut value[8 - n as usize..])?;
        Ok(u64::from_be_bytes(value))
    }

    fn flag(&mut self, e: Element) -> io::Result<bool> {
        match self.uint(e)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(bad("invalid Matroska chapter flag")),
        }
    }

    fn text(&mut self, e: Element, max: u64) -> io::Result<String> {
        let (at, end) = e.extent()?;
        if end - at > max {
            return Err(bad("Matroska chapter string limit"));
        }
        let mut bytes = vec![0; (end - at) as usize];
        self.source.seek(SeekFrom::Start(at))?;
        self.source.read_exact(&mut bytes)?;
        let text = std::str::from_utf8(&bytes).map_err(|_| bad("invalid Matroska chapter text"))?;
        let unpadded = text.trim_end_matches('\0');
        if unpadded.contains('\0') {
            return Err(bad("embedded NUL in Matroska chapter text"));
        }
        Ok(unpadded.to_owned())
    }
}

fn once<T>(slot: &mut Option<T>, value: T) -> io::Result<()> {
    if slot.replace(value).is_some() {
        return Err(bad("duplicate Matroska chapter field"));
    }
    Ok(())
}

/// A bounded census can publish an exact total only for a complete
/// physical Segment. A parsed packet prefix from an open-ended or
/// truncated Segment does not establish its end. The caller rewinds.
pub(super) fn complete_segment(source: &mut dyn Media, length: u64) -> bool {
    let mut check = || -> io::Result<bool> {
        let mut p = Parser {
            source,
            elements_left: 16,
        };
        let header = p.element(0, length)?;
        if header.id != EBML {
            return Ok(false);
        }
        let mut at = header.extent()?.1;
        while at < length {
            let e = p.element(at, length)?;
            match e.id {
                SEGMENT => return Ok(e.end == Some(length)),
                0xec | 0xbf => at = e.extent()?.1,
                _ => return Ok(false),
            }
        }
        Ok(false)
    };
    check().unwrap_or(false)
}

pub(super) fn read(source: &mut dyn Media, length: u64) -> io::Result<Vec<Chapter>> {
    let mut p = Parser {
        source,
        elements_left: MAX_ELEMENTS,
    };
    let header = p.element(0, length)?;
    let (_, header_end) = header.extent()?;
    if header.id != EBML || header_end > 4096 {
        return Err(bad("invalid Matroska EBML header"));
    }
    let mut doc_type = None;
    let mut header_fields = Children::new(header)?;
    while let Some(e) = header_fields.next(&mut p)? {
        if e.id == DOC_TYPE {
            once(&mut doc_type, p.text(e, 32)?)?;
        }
    }
    match doc_type.as_deref() {
        Some("matroska" | "webm") => {}
        Some(_) => return Ok(Vec::new()),
        None => return Err(bad("missing Matroska DocType")),
    };
    let mut at = header_end;
    let segment = loop {
        if at == length {
            return Err(bad("missing Matroska segment"));
        }
        let e = p.element(at, length)?;
        match e.id {
            SEGMENT => break e,
            0xec | 0xbf => at = e.extent()?.1, // global Void or CRC-32
            _ => return Err(bad("unexpected element before Matroska segment")),
        }
    };
    let limit = segment.end.unwrap_or(length);
    at = segment.at;
    while at < limit {
        let e = p.element(at, limit)?;
        if matches!(e.id, EBML | SEGMENT) {
            // A following EBML document is not part of this Segment.
            if segment.end.is_none() {
                break;
            }
            return Err(bad("unexpected root element in Matroska segment"));
        }
        if e.id == CHAPTERS {
            return read_editions(&mut p, e);
        }
        if e.id == CLUSTER && e.end.is_none() {
            return Err(unsupported(
                "Matroska chapters beyond an unknown-sized cluster",
            ));
        }
        // Skip the payload of sized clusters, tracks, attachments, etc.
        at = e.extent()?.1;
    }
    Ok(Vec::new())
}

#[derive(Default)]
struct Edition {
    default: Option<bool>,
    hidden: Option<bool>,
    ordered: Option<bool>,
    atoms: Vec<Element>,
}

fn edition(p: &mut Parser<'_>, e: Element) -> io::Result<Edition> {
    let mut attrs = Edition::default();
    let mut fields = Children::new(e)?;
    while let Some(e) = fields.next(p)? {
        match e.id {
            EDITION_DEFAULT => once(&mut attrs.default, p.flag(e)?)?,
            EDITION_HIDDEN => once(&mut attrs.hidden, p.flag(e)?)?,
            EDITION_ORDERED => once(&mut attrs.ordered, p.flag(e)?)?,
            CHAPTER_ATOM => {
                if attrs.atoms.len() == MAX_CHAPTERS {
                    return Err(bad("Matroska chapter count limit"));
                }
                attrs.atoms.push(e);
            }
            _ => {}
        }
    }
    if attrs.atoms.is_empty() {
        return Err(bad("empty Matroska chapter edition"));
    }
    Ok(attrs)
}

fn read_editions(p: &mut Parser<'_>, table: Element) -> io::Result<Vec<Chapter>> {
    let (at, end) = table.extent()?;
    if end - at > MAX_CHAPTER_BYTES {
        return Err(bad("Matroska chapter table size limit"));
    }
    let mut fields = Children::new(table)?;
    let (mut chosen, mut editions) = (None, 0);
    while let Some(e) = fields.next(p)? {
        if e.id != EDITION_ENTRY {
            continue;
        }
        editions += 1;
        if editions > MAX_EDITIONS {
            return Err(bad("Matroska edition count limit"));
        }
        let candidate = edition(p, e)?;
        // First default wins, or the first edition if none is default.
        if candidate.default == Some(true) {
            chosen = Some(candidate);
            break;
        }
        if chosen.is_none() {
            chosen = Some(candidate);
        }
    }
    let chosen = chosen.ok_or_else(|| bad("missing Matroska chapter edition"))?;
    if chosen.ordered == Some(true) {
        return Err(unsupported(
            "ordered Matroska chapter editions are not supported",
        ));
    }
    if chosen.hidden == Some(true) {
        return Ok(Vec::new());
    }

    let mut atoms = chosen
        .atoms
        .into_iter()
        .map(|e| atom(p, e))
        .collect::<io::Result<Vec<_>>>()?;
    // Simple chapters mark locations in the physical timeline, not the
    // playback order of a virtual edit. Do not apply a second timescale.
    atoms.sort_by_key(|(_, c)| c.start);
    let mut chapters = Vec::new();
    for (i, (visible, c)) in atoms.iter().enumerate() {
        let next = atoms.get(i + 1).map(|(_, c)| c.start);
        if next.is_some_and(|n| n <= c.start || c.end.is_some_and(|e| e > n)) {
            return Err(bad("overlapping or duplicate Matroska chapters"));
        }
        if *visible {
            let mut chapter = c.clone();
            // Keep a hidden or disabled marker's boundary without showing
            // it or extending the previous visible chapter through it.
            chapter.end = chapter.end.or(next);
            chapters.push(chapter);
        }
    }
    validate(&chapters)?;
    Ok(chapters)
}

fn atom(p: &mut Parser<'_>, e: Element) -> io::Result<(bool, Chapter)> {
    let (mut start, mut end, mut hidden, mut enabled, mut title) = (None, None, None, None, None);
    let mut fields = Children::new(e)?;
    while let Some(e) = fields.next(p)? {
        match e.id {
            CHAPTER_START => once(&mut start, Duration::from_nanos(p.uint(e)?))?,
            CHAPTER_END => once(&mut end, Duration::from_nanos(p.uint(e)?))?,
            CHAPTER_HIDDEN => once(&mut hidden, p.flag(e)?)?,
            CHAPTER_ENABLED => once(&mut enabled, p.flag(e)?)?,
            CHAPTER_DISPLAY if title.is_none() => title = Some(display(p, e)?),
            CHAPTER_ATOM => return Err(unsupported("nested Matroska chapters are not supported")),
            CHAPTER_SEGMENT_UUID | CHAPTER_SEGMENT_EDITION_UID => {
                return Err(unsupported("linked Matroska chapters are not supported"));
            }
            CHAPTER_TRACK => {
                return Err(unsupported(
                    "track-specific Matroska chapters are not supported",
                ));
            }
            CHAPTER_PROCESS => {
                return Err(unsupported("Matroska chapter commands are not supported"));
            }
            _ => {}
        }
    }
    let start = start.ok_or_else(|| bad("missing Matroska chapter start"))?;
    if end.is_some_and(|t| t < start) {
        return Err(bad("reversed Matroska chapter interval"));
    }
    // An instantaneous marker is valid Matroska but not a playable range.
    let visible = hidden != Some(true) && enabled != Some(false) && end != Some(start);
    Ok((
        visible,
        Chapter {
            title: title.unwrap_or_default(),
            start,
            end,
        },
    ))
}

fn display(p: &mut Parser<'_>, e: Element) -> io::Result<String> {
    let mut title = None;
    let mut children = Children::new(e)?;
    while let Some(e) = children.next(p)? {
        if e.id == CHAPTER_STRING {
            once(&mut title, p.text(e, MAX_TITLE_BYTES)?)?;
        }
    }
    title.ok_or_else(|| bad("missing Matroska chapter name"))
}
