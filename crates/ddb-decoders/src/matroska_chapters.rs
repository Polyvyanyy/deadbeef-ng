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
const CLUSTER_TIMESTAMP: u32 = 0xe7;
const INFO: u32 = 0x1549_a966;
const TIMESTAMP_SCALE: u32 = 0x2a_d7b1;
const TRACKS: u32 = 0x1654_ae6b;
const TRACK_ENTRY: u32 = 0xae;
const TRACK_NUMBER: u32 = 0xd7;
const TRACK_TYPE: u32 = 0x83;
const CODEC_ID: u32 = 0x86;
const AUDIO: u32 = 0xe1;
const SAMPLING_FREQUENCY: u32 = 0xb5;
const OUTPUT_SAMPLING_FREQUENCY: u32 = 0x78b5;
const TRACK_TIMESTAMP_SCALE: u32 = 0x23_314f;
const TRACK_OFFSET: u32 = 0x537f;
const CODEC_DELAY: u32 = 0x56aa;
const SEEK_PRE_ROLL: u32 = 0x56bb;
const CONTENT_ENCODINGS: u32 = 0x6d80;
const SIMPLE_BLOCK: u32 = 0xa3;
const BLOCK_GROUP: u32 = 0xa0;
const ENCRYPTED_BLOCK: u32 = 0xaf;
const SILENT_TRACKS: u32 = 0x5854;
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

pub(super) const MAX_PCM_CHAPTER_TICK_NS: u32 = 1_000_000;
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

    fn float(&mut self, e: Element) -> io::Result<f64> {
        let (at, end) = e.extent()?;
        self.source.seek(SeekFrom::Start(at))?;
        match end - at {
            4 => {
                let mut bytes = [0; 4];
                self.source.read_exact(&mut bytes)?;
                Ok(f64::from(f32::from_be_bytes(bytes)))
            }
            8 => {
                let mut bytes = [0; 8];
                self.source.read_exact(&mut bytes)?;
                Ok(f64::from_be_bytes(bytes))
            }
            _ => Err(bad("invalid Matroska floating-point field length")),
        }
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

/// Inspect only structure and block headers in an already bounded complete
/// Segment. The default demuxer does not carry every Matroska timing or trim
/// field into its packets, so a PCM packet census alone cannot exclude them.
pub(super) fn simple_pcm_layout(source: &mut dyn Media, length: u64) -> io::Result<bool> {
    const MAX_PCM_LAYOUT_ELEMENTS: usize = 16_384;
    let mut p = Parser {
        source,
        elements_left: MAX_PCM_LAYOUT_ELEMENTS,
    };
    let header = p.element(0, length)?;
    if header.id != EBML {
        return Ok(false);
    }
    let mut at = header.extent()?.1;
    let segment = loop {
        if at == length {
            return Ok(false);
        }
        let e = p.element(at, length)?;
        match e.id {
            SEGMENT if e.end == Some(length) => break e,
            0xec | 0xbf => at = e.extent()?.1,
            _ => return Ok(false),
        }
    };
    let mut roots = Children::new(segment)?;
    let track = loop {
        let Some(e) = roots.next(&mut p)? else {
            return Ok(false);
        };
        if e.id == TRACKS {
            let Some(number) = simple_pcm_track(&mut p, e)? else {
                return Ok(false);
            };
            break number;
        }
    };

    let mut roots = Children::new(segment)?;
    let (mut tracks_seen, mut info_seen) = (false, false);
    while let Some(e) = roots.next(&mut p)? {
        match e.id {
            INFO => {
                if info_seen {
                    return Err(bad("duplicate Matroska PCM Segment Info"));
                }
                info_seen = true;
                let mut tick = None;
                let mut fields = Children::new(e)?;
                while let Some(f) = fields.next(&mut p)? {
                    if f.id == TIMESTAMP_SCALE {
                        once(&mut tick, p.uint(f)?)?;
                    }
                }
                if tick.is_some_and(|n| !(1..=u64::from(MAX_PCM_CHAPTER_TICK_NS)).contains(&n)) {
                    return Err(unsupported(
                        "unsupported Matroska PCM chapter timestamp scale",
                    ));
                }
            }
            TRACKS => {
                if tracks_seen {
                    return Ok(false);
                }
                tracks_seen = true;
            }
            CLUSTER => {
                let mut cluster_time = None;
                let mut fields = Children::new(e)?;
                while let Some(f) = fields.next(&mut p)? {
                    match f.id {
                        CLUSTER_TIMESTAMP => once(&mut cluster_time, p.uint(f)?)?,
                        BLOCK_GROUP | ENCRYPTED_BLOCK | SILENT_TRACKS => return Ok(false),
                        SIMPLE_BLOCK => {
                            let (mut pos, end) = f.extent()?;
                            p.source.seek(SeekFrom::Start(pos))?;
                            let (number, marker) = p.vint(&mut pos, end, 8)?;
                            let number = number - marker;
                            if number != track || end - pos <= 3 {
                                return Ok(false);
                            }
                            let mut header = [0; 3]; // timestamp, then flags
                            p.source.read_exact(&mut header)?;
                            let relative = i16::from_be_bytes([header[0], header[1]]);
                            let valid_time = cluster_time
                                .and_then(|ts| ts.checked_add_signed(i64::from(relative)));
                            if relative < 0 || valid_time.is_none() {
                                return Err(unsupported(
                                    "unsupported Matroska PCM block timestamp",
                                ));
                            }
                            if header[2] & 0x06 != 0 {
                                return Ok(false); // no lacing
                            }
                        }
                        _ => {}
                    }
                }
            }
            EBML | SEGMENT => return Ok(false),
            _ => {}
        }
    }
    Ok(true)
}

fn simple_pcm_track(p: &mut Parser<'_>, e: Element) -> io::Result<Option<u64>> {
    let mut tracks = Children::new(e)?;
    let mut entry = None;
    while let Some(f) = tracks.next(p)? {
        if f.id == TRACK_ENTRY && entry.replace(f).is_some() {
            return Ok(None);
        }
    }
    let Some(entry) = entry else {
        return Ok(None);
    };
    let (mut number, mut kind, mut codec) = (None, None, None);
    let mut explicit_rate = None;
    let mut audio_seen = false;
    let mut fields = Children::new(entry)?;
    while let Some(f) = fields.next(p)? {
        match f.id {
            TRACK_NUMBER => once(&mut number, p.uint(f)?)?,
            TRACK_TYPE => once(&mut kind, p.uint(f)?)?,
            CODEC_ID => once(&mut codec, p.text(f, 64)?)?,
            TRACK_TIMESTAMP_SCALE
            | TRACK_OFFSET
            | CODEC_DELAY
            | SEEK_PRE_ROLL
            | CONTENT_ENCODINGS => return Ok(None),
            AUDIO => {
                if audio_seen {
                    return Ok(None);
                }
                audio_seen = true;
                let mut audio = Children::new(f)?;
                while let Some(field) = audio.next(p)? {
                    match field.id {
                        OUTPUT_SAMPLING_FREQUENCY => return Ok(None),
                        SAMPLING_FREQUENCY => {
                            let rate = p.float(field)?;
                            if !(1.0..=768_000.0).contains(&rate) || rate.fract() != 0.0 {
                                return Ok(None);
                            }
                            once(&mut explicit_rate, rate)?;
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    if kind == Some(2) && codec.as_deref() == Some("A_PCM/INT/LIT") && explicit_rate.is_some() {
        Ok(number.filter(|&n| (1..=u64::from(u32::MAX)).contains(&n)))
    } else {
        Ok(None)
    }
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

// Symphonia delivers audio packets but does not expose Matroska's signed
// DiscardPadding field. Read it separately without copying block payloads.
#[cfg(all(feature = "native-codecs", target_os = "linux"))]
pub(super) fn opus_discard_padding(
    source: &mut dyn Media,
    length: u64,
) -> io::Result<Vec<(u32, u64, i32)>> {
    const BLOCK: u32 = 0xa1;
    const DISCARD: u32 = 0x75a2;
    let mut p = Parser {
        source,
        elements_left: 2_000_000,
    };
    let header = p.element(0, length)?;
    let mut at = header.extent()?.1;
    let segment = loop {
        let e = p.element(at, length)?;
        if e.id == SEGMENT {
            break Element {
                end: Some(e.end.unwrap_or(length)),
                ..e
            };
        }
        at = e.extent()?.1;
    };
    let mut roots = Children::new(segment)?;
    let mut opus = Vec::new();
    while let Some(e) = roots.next(&mut p)? {
        if e.id != TRACKS {
            continue;
        }
        let mut tracks = Children::new(e)?;
        while let Some(track) = tracks.next(&mut p)? {
            if track.id != TRACK_ENTRY {
                continue;
            }
            let (mut number, mut is_opus) = (None, false);
            let mut fields = Children::new(track)?;
            while let Some(field) = fields.next(&mut p)? {
                match field.id {
                    TRACK_NUMBER => number = u32::try_from(p.uint(field)?).ok(),
                    CODEC_ID => is_opus = p.text(field, 64)? == "A_OPUS",
                    _ => {}
                }
            }
            if let (true, Some(number)) = (is_opus, number) {
                opus.push(number);
            }
        }
        break;
    }
    if opus.is_empty() {
        return Ok(Vec::new());
    }
    let mut roots = Children::new(segment)?;
    let mut result = Vec::new();
    while let Some(e) = roots.next(&mut p)? {
        if e.id != CLUSTER {
            continue;
        }
        let mut cluster_time = 0;
        let mut blocks = Children::new(e)?;
        while let Some(block) = blocks.next(&mut p)? {
            if block.id == CLUSTER_TIMESTAMP {
                cluster_time = p.uint(block)?;
            } else if block.id == BLOCK_GROUP {
                let mut children = Children::new(block)?;
                let (mut audio, mut padding) = (None, 0i64);
                while let Some(field) = children.next(&mut p)? {
                    match field.id {
                        BLOCK => audio = Some(field),
                        DISCARD => {
                            let (start, end) = field.extent()?;
                            let n = end - start;
                            if !(1..=8).contains(&n) {
                                return Err(bad("invalid Matroska discard padding width"));
                            }
                            padding = (p.uint(field)? << (64 - n * 8)) as i64 >> (64 - n * 8);
                        }
                        _ => {}
                    }
                }
                let Some(audio) = audio.filter(|_| padding != 0) else {
                    continue;
                };
                let (mut at, end) = audio.extent()?;
                p.source.seek(SeekFrom::Start(at))?;
                let (number, marker) = p.vint(&mut at, end, 8)?;
                let Ok(number) = u32::try_from(number - marker) else {
                    continue;
                };
                if !opus.contains(&number) {
                    continue;
                }
                if end - at < 3 {
                    return Err(bad("short Opus block header"));
                }
                let mut head = [0; 3];
                p.source.read_exact(&mut head)?;
                if head[2] & 6 != 0 {
                    return Err(unsupported("discard padding in a laced Opus block"));
                }
                let timestamp = cluster_time
                    .checked_add_signed(i64::from(i16::from_be_bytes([head[0], head[1]])))
                    .ok_or_else(|| bad("invalid Opus block time"))?;
                let frames = (i128::from(padding).abs() * 48_000 + 500_000_000) / 1_000_000_000;
                if frames > 5760 {
                    return Err(bad("Opus discard padding exceeds maximum packet"));
                }
                let frames = frames as i32 * if padding < 0 { -1 } else { 1 };
                if result.len() >= 8192 {
                    return Err(unsupported("too many Opus padding entries"));
                }
                result.push((number, timestamp, frames));
            }
        }
    }
    Ok(result)
}
