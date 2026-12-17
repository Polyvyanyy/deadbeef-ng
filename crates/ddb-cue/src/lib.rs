#![forbid(unsafe_code)]

mod flac;
pub use flac::read_flac_cuesheet;

use ddb_plugin_api::{CueRef, TagMap, Track, TrackKey, TrackRange};
use encoding_rs::{Encoding, UTF_8};
use std::{collections::BTreeMap, io, path::Path};

const MAX_SHEET_BYTES: usize = 8 * 1024 * 1024;

fn invalid(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.into())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CueIndex {
    pub file: String,
    pub frames: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CueEntry {
    pub number: u32,
    pub kind: String,
    pub indices: BTreeMap<u8, CueIndex>,
    pub tags: TagMap,
    pub pregap: u64,
    pub postgap: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CueSheet {
    pub album: TagMap,
    pub entries: Vec<CueEntry>,
    pub diagnostics: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceInfo {
    pub uri: String,
    pub sample_rate: u32,
    pub total_frames: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CueTrack {
    pub track: Track,
    pub index00: Option<TrackKey>,
    pub pregap_frames: u64,
    pub postgap_frames: u64,
}

/// An explicit supported label, or automatic BOM/UTF-8/detector selection.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CueCharset(Option<&'static str>);

impl CueCharset {
    pub const AUTO: Self = Self(None);

    pub fn named(label: &str) -> io::Result<Self> {
        if latin1(label) {
            return Ok(Self(Some("iso-8859-1")));
        }
        Encoding::for_label_no_replacement(label.as_bytes())
            .map(|codec| Self(Some(codec.name())))
            .ok_or_else(|| invalid("unknown or unsupported CUE encoding"))
    }

    /// Canonical encoding_rs label, absent when using automatic detection.
    pub fn label(self) -> Option<&'static str> {
        self.0
    }
}

fn latin1(label: &str) -> bool {
    ["latin1", "latin-1", "iso-8859-1", "iso_8859-1", "l1"]
        .iter()
        .any(|name| label.trim().eq_ignore_ascii_case(name))
}

#[derive(Clone, Copy)]
enum DecodedCodec {
    UnicodeOrLegacy(&'static Encoding),
    Latin1,
}
impl DecodedCodec {
    fn encode(self, text: &str) -> io::Result<Vec<u8>> {
        match self {
            Self::UnicodeOrLegacy(codec) => encode_text(text, codec),
            Self::Latin1 => text
                .chars()
                .map(|c| {
                    u8::try_from(u32::from(c)).map_err(|_| {
                        invalid("ReplayGain edit cannot preserve Latin-1 CUE encoding")
                    })
                })
                .collect(),
        }
    }
}
fn decode(bytes: &[u8], encoding: Option<&str>) -> io::Result<(String, DecodedCodec, usize)> {
    if bytes.len() > MAX_SHEET_BYTES {
        return Err(invalid("CUE sheet exceeds size limit"));
    }
    let bom = Encoding::for_bom(bytes);
    if encoding.is_some_and(latin1) {
        if bom.is_some() {
            return Err(invalid(
                "selected CUE encoding conflicts with the byte-order mark",
            ));
        }
        return Ok((
            bytes.iter().copied().map(char::from).collect(),
            DecodedCodec::Latin1,
            0,
        ));
    }
    let encoding = if let Some(label) = encoding {
        let selected = Encoding::for_label_no_replacement(label.as_bytes())
            .ok_or_else(|| invalid("unknown or unsupported CUE encoding"))?;
        if bom.is_some_and(|(found, _)| found != selected) {
            return Err(invalid(
                "selected CUE encoding conflicts with the byte-order mark",
            ));
        }
        selected
    } else if let Some((encoding, _)) = bom {
        encoding
    } else if std::str::from_utf8(bytes).is_ok() {
        UTF_8
    } else {
        let mut detector = chardetng::EncodingDetector::new();
        detector.feed(bytes, true);
        detector.guess(None, true)
    };
    let strip = bom
        .filter(|(found, _)| *found == encoding)
        .map_or(0, |(_, n)| n);
    let (value, errors) = encoding.decode_without_bom_handling(&bytes[strip..]);
    if errors {
        return Err(invalid(format!("cannot decode CUE as {}", encoding.name())));
    }
    Ok((
        value.into_owned(),
        DecodedCodec::UnicodeOrLegacy(encoding),
        strip,
    ))
}

fn word(line: &str) -> (&str, &str) {
    let line = line.trim_start();
    line.split_once(char::is_whitespace)
        .map_or((line, ""), |(head, tail)| (head, tail.trim_start()))
}

fn string_value(value: &str) -> &str {
    let value = value.trim();
    let unquoted = value.strip_prefix('"').unwrap_or(value);
    if value.starts_with('"') {
        unquoted.strip_suffix('"').unwrap_or(unquoted)
    } else {
        value
    }
}

fn file_value(value: &str) -> &str {
    let value = value.trim();
    if let Some(quoted) = value.strip_prefix('"') {
        let at = quoted.rfind('"').unwrap_or(quoted.len());
        &quoted[..at]
    } else {
        value
            .rsplit_once(char::is_whitespace)
            .map_or(value, |(file, _)| file.trim_end())
    }
}

fn cue_frames(value: &str) -> io::Result<u64> {
    let mut parts = value.trim().split(':');
    let min: u64 = parts
        .next()
        .and_then(|x| x.parse().ok())
        .ok_or_else(|| invalid("invalid CUE minute"))?;
    let sec: u64 = parts
        .next()
        .and_then(|x| x.parse().ok())
        .filter(|x| *x < 60)
        .ok_or_else(|| invalid("invalid CUE second"))?;
    let frame: u64 = parts
        .next()
        .and_then(|x| x.parse().ok())
        .filter(|x| *x < 75)
        .ok_or_else(|| invalid("invalid CUE frame"))?;
    if parts.next().is_some() {
        return Err(invalid("invalid CUE timestamp"));
    }
    min.checked_mul(4500)
        .and_then(|x| x.checked_add(sec * 75 + frame))
        .ok_or_else(|| invalid("CUE timestamp out of range"))
}

pub fn sample_offset(cue_frames: u64, sample_rate: u32) -> io::Result<u64> {
    if sample_rate == 0 {
        return Err(invalid("zero CUE sample rate"));
    }
    u64::try_from((u128::from(cue_frames) * u128::from(sample_rate) + 37) / 75)
        .map_err(|_| invalid("CUE offset out of range"))
}

pub fn parse(bytes: &[u8], encoding: Option<&str>) -> io::Result<CueSheet> {
    let (text, _, _) = decode(bytes, encoding)?;
    parse_text(&text)
}

fn parse_text(text: &str) -> io::Result<CueSheet> {
    let mut sheet = CueSheet::default();
    let mut file: Option<String> = None;
    for (line_no, line) in text.lines().enumerate() {
        let (command, rest) = word(line);
        let command = command.to_ascii_uppercase();
        let at = |reason: &str| invalid(format!("CUE line {}: {reason}", line_no + 1));
        match command.as_str() {
            "" => (),
            "FILE" => {
                let name = file_value(rest);
                if name.is_empty() {
                    return Err(at("missing FILE name"));
                }
                file = Some(name.to_owned());
            }
            "TRACK" => {
                let (number, kind) = word(rest);
                let number = number
                    .parse()
                    .ok()
                    .filter(|x| *x > 0)
                    .ok_or_else(|| at("invalid track number"))?;
                if sheet.entries.iter().any(|e| e.number == number) {
                    return Err(at("duplicate track number"));
                }
                sheet.entries.push(CueEntry {
                    number,
                    kind: kind.trim().to_ascii_uppercase(),
                    ..CueEntry::default()
                });
            }
            "INDEX" => {
                let track = sheet
                    .entries
                    .last_mut()
                    .ok_or_else(|| at("INDEX outside TRACK"))?;
                let (index, time) = word(rest);
                let index = index
                    .parse::<u8>()
                    .ok()
                    .filter(|x| *x < 100)
                    .ok_or_else(|| at("invalid index number"))?;
                let file = file.clone().ok_or_else(|| at("INDEX before FILE"))?;
                if track
                    .indices
                    .insert(
                        index,
                        CueIndex {
                            file,
                            frames: cue_frames(time)?,
                        },
                    )
                    .is_some()
                {
                    return Err(at("duplicate INDEX"));
                }
            }
            "PREGAP" | "POSTGAP" => {
                let track = sheet
                    .entries
                    .last_mut()
                    .ok_or_else(|| at("gap outside TRACK"))?;
                let frames = cue_frames(rest)?;
                if command == "PREGAP" {
                    track.pregap = frames;
                } else {
                    track.postgap = frames;
                }
            }
            "REM" | "TITLE" | "PERFORMER" | "SONGWRITER" | "CATALOG" | "ISRC" | "FLAGS"
            | "CDTEXTFILE" => {
                let tags = match sheet.entries.last_mut() {
                    Some(track) => &mut track.tags,
                    None => &mut sheet.album,
                };
                let (key, value) = match command.as_str() {
                    "REM" => {
                        let (key, value) = word(rest);
                        (key.to_ascii_lowercase(), value)
                    }
                    "PERFORMER" => ("artist".to_owned(), rest),
                    "SONGWRITER" => ("composer".to_owned(), rest),
                    _ => (command.to_ascii_lowercase(), rest),
                };
                if !key.is_empty() {
                    tags.entry(key)
                        .or_default()
                        .push(string_value(value).to_owned());
                }
            }
            _ => sheet
                .diagnostics
                .push(format!("line {}: unknown command {command}", line_no + 1)),
        }
    }
    if !sheet
        .entries
        .iter()
        .any(|t| t.kind == "AUDIO" && t.indices.contains_key(&1))
    {
        return Err(invalid("CUE contains no indexed audio"));
    }
    Ok(sheet)
}

impl CueSheet {
    pub fn file_names(&self) -> impl Iterator<Item = &str> {
        self.entries
            .iter()
            .flat_map(|track| track.indices.values().map(|index| index.file.as_str()))
    }

    pub fn resolve(
        &self,
        sheet_uri: &str,
        sources: &BTreeMap<String, SourceInfo>,
    ) -> io::Result<Vec<CueTrack>> {
        self.resolve_inner(sheet_uri, sources, false)
    }

    pub fn resolve_embedded(&self, source: &SourceInfo) -> io::Result<Vec<CueTrack>> {
        let names: std::collections::BTreeSet<_> = self.file_names().collect();
        if names.len() != 1 {
            return Err(invalid("embedded CUE must use exactly one source"));
        }
        let sources = names
            .into_iter()
            .map(|name| (name.to_owned(), source.clone()))
            .collect();
        self.resolve_inner(&source.uri, &sources, true)
    }

    fn resolve_inner(
        &self,
        sheet_uri: &str,
        sources: &BTreeMap<String, SourceInfo>,
        embedded: bool,
    ) -> io::Result<Vec<CueTrack>> {
        let get_source = |index: &CueIndex| {
            sources.get(&index.file).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("CUE source not found: {}", index.file),
                )
            })
        };
        let audio_count = self.entries.iter().filter(|t| t.kind == "AUDIO").count();
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.kind == "AUDIO")
            .map(|(i, entry)| {
                let index = entry
                    .indices
                    .get(&1)
                    .ok_or_else(|| invalid("missing INDEX 01"))?;
                let source = get_source(index)?;
                let start = sample_offset(index.frames, source.sample_rate)?;
                let mut end = source.total_frames;
                if let Some(next) = self.entries.get(i + 1) {
                    // The next INDEX 00 belongs to its own source, which may be the tail of this file.
                    if let Some(boundary) = next.indices.get(&0).or_else(|| next.indices.get(&1)) {
                        if boundary.file == index.file {
                            end = sample_offset(boundary.frames, source.sample_rate)?;
                        }
                    }
                }
                if start >= end || end > source.total_frames {
                    return Err(invalid("CUE audio range outside source or out of order"));
                }
                let index00 = entry
                    .indices
                    .get(&0)
                    .map(|earlier| -> io::Result<_> {
                        let gap_source = get_source(earlier)?;
                        let gap_start = sample_offset(earlier.frames, gap_source.sample_rate)?;
                        let gap_end = if earlier.file == index.file {
                            start
                        } else {
                            gap_source.total_frames
                        };
                        if gap_start > gap_end {
                            return Err(invalid("INDEX 00 follows INDEX 01 or source end"));
                        }
                        Ok(TrackKey {
                            uri: gap_source.uri.clone(),
                            stream: None,
                            range: TrackRange::new(gap_start, Some(gap_end))?,
                        })
                    })
                    .transpose()?;
                let mut tags = self.album.clone();
                if let Some(title) = tags.remove("title") {
                    tags.insert("album".into(), title);
                }
                if let Some(artist) = tags.get("artist").cloned() {
                    tags.insert("album artist".into(), artist);
                }
                tags.extend(entry.tags.clone());
                tags.insert("track".into(), vec![entry.number.to_string()]);
                tags.insert("numtracks".into(), vec![audio_count.to_string()]);
                Ok(CueTrack {
                    track: Track {
                        key: TrackKey {
                            uri: source.uri.clone(),
                            stream: None,
                            range: TrackRange::new(start, Some(end))?,
                        },
                        sample_rate: Some(source.sample_rate),
                        tags,
                        cue: Some(CueRef {
                            sheet_uri: sheet_uri.to_owned(),
                            number: entry.number,
                            embedded,
                        }),
                    },
                    index00,
                    pregap_frames: sample_offset(entry.pregap, source.sample_rate)?,
                    postgap_frames: sample_offset(entry.postgap, source.sample_rate)?,
                })
            })
            .collect()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Segment {
    Source(TrackKey),
    Silence(u64),
}

impl CueTrack {
    /// Direct selection begins at INDEX 01; continuous playback includes authored gaps.
    pub fn segments(&self, include_pregap: bool) -> Vec<Segment> {
        let mut spans = Vec::with_capacity(4);
        if include_pregap {
            if self.pregap_frames != 0 {
                spans.push(Segment::Silence(self.pregap_frames));
            }
            if let Some(gap) = self.index00.as_ref().filter(|gap| !gap.range.is_empty()) {
                spans.push(Segment::Source(gap.clone()));
            }
        }
        spans.push(Segment::Source(self.track.key.clone()));
        if self.postgap_frames != 0 {
            spans.push(Segment::Silence(self.postgap_frames));
        }
        spans
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Gain {
    pub db: f32,
    pub peak: f32,
}

fn gains_text(
    original: &str,
    sheet: &CueSheet,
    album: Option<Gain>,
    tracks: &BTreeMap<u32, Gain>,
) -> io::Result<String> {
    use std::collections::BTreeSet;

    if album
        .iter()
        .chain(tracks.values())
        .any(|g| !g.db.is_finite() || !g.peak.is_finite() || g.peak < 0.0)
    {
        return Err(invalid("invalid ReplayGain value"));
    }
    let mut desired = BTreeMap::new();
    if let Some(gain) = album {
        desired.insert(None, gain_fields("ALBUM", gain));
    }
    for (&number, &gain) in tracks {
        if !sheet.entries.iter().any(|entry| {
            entry.number == number && entry.kind == "AUDIO" && entry.indices.contains_key(&1)
        }) {
            return Err(invalid(
                "ReplayGain target is not an indexed CUE audio track",
            ));
        }
        desired.insert(Some(number), gain_fields("TRACK", gain));
    }
    let newline = if original.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut present = BTreeMap::<_, BTreeSet<_>>::new();
    let mut current = None;
    for line in original.lines() {
        let (cmd, rest) = word(line);
        if cmd.eq_ignore_ascii_case("track") {
            current = word(rest).0.parse::<u32>().ok();
        } else if cmd.eq_ignore_ascii_case("rem") {
            let field = word(rest).0.to_ascii_uppercase();
            if desired
                .get(&current)
                .is_some_and(|keys| keys.iter().any(|(key, _)| *key == field))
            {
                present.entry(current).or_default().insert(field);
            }
        }
    }

    let insert_missing = |out: &mut String, scope, indent: &str| {
        if let Some(fields) = desired.get(&scope) {
            for (field, value) in fields {
                if !present.get(&scope).is_some_and(|keys| keys.contains(field)) {
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push_str(newline);
                    }
                    out.push_str(&format!("{indent}REM {field} {value}{newline}"));
                }
            }
        }
    };
    let mut result = String::with_capacity(original.len());
    current = None;
    insert_missing(&mut result, None, "");
    for line in original.split_inclusive('\n') {
        let value_line = line.trim_end_matches(['\r', '\n']);
        let (cmd, rest) = word(value_line);
        if cmd.eq_ignore_ascii_case("track") {
            current = word(rest).0.parse::<u32>().ok();
            let indent: String = line
                .chars()
                .take_while(|ch| matches!(ch, ' ' | '\t'))
                .collect();
            result.push_str(line);
            insert_missing(&mut result, current, &format!("{indent}  "));
            continue;
        }
        if cmd.eq_ignore_ascii_case("rem") {
            let (key, value) = word(rest);
            if let Some((_, replacement)) = desired.get(&current).and_then(|fields| {
                fields
                    .iter()
                    .find(|(field, _)| field.eq_ignore_ascii_case(key))
            }) {
                let start = value_line.len() - value.len();
                let old = value.trim_end();
                let end = start + old.len();
                let quoted = old.len() >= 2 && old.starts_with('"') && old.ends_with('"');
                result.push_str(&line[..start]);
                if value.is_empty() && !value_line.ends_with(char::is_whitespace) {
                    result.push(' ');
                }
                if quoted {
                    result.push('"');
                }
                result.push_str(replacement);
                if quoted {
                    result.push('"');
                }
                result.push_str(&line[end..]);
                continue;
            }
        }
        result.push_str(line);
    }
    Ok(result)
}

fn gain_fields(scope: &str, gain: Gain) -> [(String, String); 2] {
    [
        (
            format!("REPLAYGAIN_{scope}_GAIN"),
            format!("{:+.2} dB", gain.db),
        ),
        (
            format!("REPLAYGAIN_{scope}_PEAK"),
            format!("{:.8}", gain.peak),
        ),
    ]
}

pub fn update_embedded_text(
    text: &str,
    album: Option<Gain>,
    tracks: &BTreeMap<u32, Gain>,
) -> io::Result<String> {
    let sheet = parse(text.as_bytes(), Some("utf-8"))?;
    gains_text(text, &sheet, album, tracks)
}

/// Return proposed CUE bytes only. Keep the source codec and BOM, preserve
/// unrelated lines exactly, and replace existing requested REM values in
/// place. Refuse codecs whose original bytes cannot be round-tripped.
pub fn plan_replaygain(
    original: &[u8],
    charset: CueCharset,
    album: Option<Gain>,
    tracks: &BTreeMap<u32, Gain>,
) -> io::Result<Vec<u8>> {
    let (decoded, codec, bom) = decode(original, charset.label())?;
    let sheet = parse_text(&decoded)?;
    if album.is_none() && tracks.is_empty() {
        return Ok(original.to_vec());
    }
    if codec.encode(&decoded)? != original[bom..] {
        return Err(invalid(
            "ReplayGain edit cannot preserve the original CUE bytes",
        ));
    }
    let result = gains_text(&decoded, &sheet, album, tracks)?;
    let encoded = codec.encode(&result)?;
    if bom + encoded.len() > MAX_SHEET_BYTES {
        return Err(invalid("edited CUE exceeds size limit"));
    }
    let mut proposal = original[..bom].to_vec();
    proposal.extend(encoded);
    Ok(proposal)
}

fn encode_text(text: &str, codec: &'static Encoding) -> io::Result<Vec<u8>> {
    if codec == encoding_rs::UTF_16LE || codec == encoding_rs::UTF_16BE {
        return Ok(text
            .encode_utf16()
            .flat_map(|c| {
                if codec == encoding_rs::UTF_16LE {
                    c.to_le_bytes()
                } else {
                    c.to_be_bytes()
                }
            })
            .collect());
    }
    let (bytes, _, errors) = codec.encode(text);
    if errors {
        return Err(invalid("ReplayGain edit cannot preserve CUE encoding"));
    }
    Ok(bytes.into_owned())
}

pub fn write_replaygain(
    path: &Path,
    album: Option<Gain>,
    tracks: &BTreeMap<u32, Gain>,
) -> io::Result<()> {
    write_replaygain_with_encoding(path, None, album, tracks)
}

pub fn write_replaygain_with_encoding(
    path: &Path,
    encoding: Option<&str>,
    album: Option<Gain>,
    tracks: &BTreeMap<u32, Gain>,
) -> io::Result<()> {
    use std::{
        fs,
        io::{Read, Write},
    };
    let path = fs::canonicalize(path)?;
    let mode = fs::metadata(&path)?;
    if !mode.is_file() || mode.permissions().readonly() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "CUE target is not a writable regular file",
        ));
    }
    let read = || -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        fs::File::open(&path)?
            .take(MAX_SHEET_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let original = read()?;
    let charset = encoding
        .map(CueCharset::named)
        .transpose()?
        .unwrap_or_default();
    let proposal = plan_replaygain(&original, charset, album, tracks)?;
    if proposal == original {
        return Ok(());
    }
    let mut temp = tempfile::NamedTempFile::new_in(
        path.parent()
            .ok_or_else(|| invalid("no CUE parent directory"))?,
    )?;
    temp.as_file()
        .set_permissions(fs::metadata(&path)?.permissions())?;
    temp.write_all(&proposal)?;
    temp.as_file().sync_all()?;
    if read()? != original {
        return Err(io::Error::other("CUE changed during update"));
    }
    temp.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const SHEET: &str = "PERFORMER \"Artist\"\nTITLE \"Album\"\nFILE a.flac WAVE\n TRACK 01 AUDIO\n TITLE \"One\"\n PREGAP 00:00:33\n INDEX 01 00:00:00\n TRACK 02 AUDIO\n INDEX 00 00:01:00\nFILE b.flac WAVE\n INDEX 01 00:00:00";
    #[test]
    fn separate_silence_and_cross_file_index() {
        let sheet = parse(SHEET.as_bytes(), None).unwrap();
        let sources = ["a.flac", "b.flac"]
            .into_iter()
            .map(|file| {
                (
                    file.to_owned(),
                    SourceInfo {
                        uri: file.to_owned(),
                        sample_rate: 44100,
                        total_frames: 88200,
                    },
                )
            })
            .collect();
        let tracks = sheet.resolve("album.cue", &sources).unwrap();
        assert_eq!(tracks[0].pregap_frames, 19404);
        assert_eq!(tracks[0].track.key.range.end, Some(44100));
        assert_eq!(
            tracks[1].index00.as_ref().unwrap().range,
            TrackRange {
                start: 44100,
                end: Some(88200)
            }
        );
        assert_eq!(tracks[1].track.key.range.start, 0);
        assert_eq!(tracks[0].segments(false).len(), 1);
        assert!(matches!(
            tracks[0].segments(true)[0],
            Segment::Silence(19404)
        ));
    }
    #[test]
    fn checked_rounding_and_encoding() {
        assert_eq!(sample_offset(1, 44100).unwrap(), 588);
        assert_eq!(sample_offset(1, 32000).unwrap(), 427);
        assert!(sample_offset(u64::MAX, u32::MAX).is_err());
        let text = SHEET.replace("Artist", "Исполнитель");
        let (bytes, _, _) = encoding_rs::WINDOWS_1251.encode(&text);
        let sheet = parse(&bytes, Some("windows-1251")).unwrap();
        assert_eq!(sheet.album["artist"], ["Исполнитель"]);
    }
    #[test]
    fn replaygain_write_preserves_other_rem_lines_and_legacy_encoding() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("songs.cue");
        let original = SHEET
            .replace("Artist", "Ансамбль оригинальной музыки")
            .replace(
                " TRACK 02 AUDIO",
                " TRACK 02 AUDIO\n  REM REPLAYGAIN_TRACK_NOTE preserve",
            )
            .replace('\n', "\r\n");
        let (bytes, _, _) = encoding_rs::WINDOWS_1251.encode(&original);
        std::fs::write(&path, bytes).unwrap();
        let gains = BTreeMap::from([(
            2,
            Gain {
                db: -2.15,
                peak: 0.5,
            },
        )]);
        write_replaygain_with_encoding(&path, Some("windows-1251"), None, &gains).unwrap();
        let saved = std::fs::read(&path).unwrap();
        let document = parse(&saved, Some("windows-1251")).unwrap();
        assert_eq!(document.album["artist"], ["Ансамбль оригинальной музыки"]);
        assert_eq!(
            document.entries[1].tags["replaygain_track_note"],
            ["preserve"]
        );
        assert_eq!(
            document.entries[1].tags["replaygain_track_gain"],
            ["-2.15 dB"]
        );
        assert!(saved.windows(2).any(|b| b == b"\r\n"));
    }

    #[test]
    fn explicit_latin1_cue_preserves_its_original_bytes() -> io::Result<()> {
        let cue = b"FILE \"aud\xedo.flac\" WAVE\nTRACK 01 AUDIO\n REM END original \x80\n INDEX 01 00:00:00\n";
        let charset = CueCharset::named("Latin1")?;
        assert_eq!(charset.label(), Some("iso-8859-1"));
        let changes = BTreeMap::from([(
            1,
            Gain {
                db: -1.0,
                peak: 0.9,
            },
        )]);
        let updated = plan_replaygain(cue, charset, None, &changes)?;
        assert!(updated.windows(10).any(|line| line == b"original \x80"));
        assert!(updated.windows(10).any(|line| line == b"aud\xedo.flac"));
        Ok(())
    }

    #[test]
    fn pure_replaygain_plan_keeps_encoding_bom_and_rem_formatting() -> io::Result<()> {
        let gain = Gain {
            db: -2.5,
            peak: 0.75,
        };
        let selected = BTreeMap::from([(2, gain)]);
        for (codec, bom, literal) in [
            (encoding_rs::WINDOWS_1251, &[][..], "Тихо"),
            (encoding_rs::GBK, &[][..], "中文"),
            (encoding_rs::UTF_16BE, &[0xfe, 0xff][..], "夜光"),
        ] {
            let text = format!(
                concat!(
                    "REM REPLAYGAIN_ALBUM_GAIN +2.0 dB\r\n",
                    "FILE album.flac WAVE\r\n",
                    "TRACK 01 AUDIO\r\n",
                    "  REM REPLAYGAIN_TRACK_GAIN +3.5 dB\r\n",
                    "  INDEX 01 00:00:00\r\n",
                    "TRACK 02 AUDIO\r\n",
                    "  REM CUSTOM_ORIGINAL \"{}\"\r\n",
                    "  rEm\tReplayGain_Track_Gain   \"-7.0 dB\" \t\r\n",
                    "  REM REPLAYGAIN_TRACK_PEAK  0.625    \r\n",
                    "  INDEX 01 00:01:00"
                ),
                literal
            );
            let mut original = bom.to_vec();
            original.extend(encode_text(&text, codec)?);
            let charset = CueCharset::named(codec.name())?;
            let result = plan_replaygain(&original, charset, None, &selected)?;
            let expected = text
                .replace("\"-7.0 dB\"", "\"-2.50 dB\"")
                .replace("0.625", "0.75000000");
            let mut expected_bytes = bom.to_vec();
            expected_bytes.extend(encode_text(&expected, codec)?);
            assert_eq!(result, expected_bytes);
            assert_eq!(plan_replaygain(&result, charset, None, &selected)?, result);
            assert_eq!(
                plan_replaygain(&original, charset, None, &BTreeMap::new())?,
                original
            );
        }
        let data_track = b"FILE album.flac WAVE\nTRACK 01 AUDIO\n INDEX 01 00:00:00\nTRACK 02 MODE1/2352\n INDEX 01 00:02:00";
        assert!(plan_replaygain(data_track, CueCharset::AUTO, None, &selected).is_err());
        Ok(())
    }

    #[test]
    fn replace_only_selected_gain_scope() {
        let sheet = update_embedded_text(
            SHEET,
            Some(Gain {
                db: -1.1,
                peak: 1.0,
            }),
            &BTreeMap::from([(
                2,
                Gain {
                    db: -2.2,
                    peak: 0.9,
                },
            )]),
        )
        .unwrap();
        assert!(sheet.contains("REPLAYGAIN_ALBUM_GAIN -1.10 dB"));
        let sheet = parse(sheet.as_bytes(), None).unwrap();
        assert!(!sheet.entries[0].tags.contains_key("replaygain_track_gain"));
        assert_eq!(sheet.entries[1].tags["replaygain_track_gain"], ["-2.20 dB"]);
    }
}
