#![forbid(unsafe_code)]
use ddb_plugin_api::{CueRef, PlaylistFormat, TagMap, Track, TrackKey, TrackRange};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use url::Url;

mod clipboard;
#[cfg(unix)]
mod local_cue;
pub use clipboard::{import_native_clipboard, CLIPBOARD_MAX_BYTES, CLIPBOARD_MAX_TRACKS};

const MAX_BYTES: u64 = 128 * 1024 * 1024;
const MAX_TRACKS: usize = 1_000_000;
fn invalid(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.into())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    Json,
    M3u,
    M3u8,
    Pls,
    Xspf,
    Dbpl,
}

impl Format {
    pub const ALL: [Self; 6] = [
        Self::Json,
        Self::M3u,
        Self::M3u8,
        Self::Pls,
        Self::Xspf,
        Self::Dbpl,
    ];
    pub const WRITABLE: [Self; 5] = [Self::Json, Self::M3u, Self::M3u8, Self::Pls, Self::Xspf];
    pub fn from_name(name: &str) -> io::Result<Self> {
        let path = Url::parse(name).ok();
        let path = Path::new(path.as_ref().map_or(name, Url::path));
        let ext = path.extension().and_then(|ext| ext.to_str());
        Self::ALL
            .into_iter()
            .find(|fmt| {
                ext.is_some_and(|ext| fmt.extensions().iter().any(|x| x.eq_ignore_ascii_case(ext)))
            })
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::Unsupported, "unsupported playlist format")
            })
    }
}

#[derive(Serialize, Deserialize)]
struct CueRecord {
    sheet_uri: String,
    number: u32,
    embedded: bool,
}
#[derive(Serialize, Deserialize)]
struct TrackRecord {
    uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stream: Option<u32>,
    #[serde(default)]
    start: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    end: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sample_rate: Option<u32>,
    #[serde(default)]
    tags: TagMap,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cue: Option<CueRecord>,
}

impl TrackRecord {
    fn into_track(self, mut location: impl FnMut(String) -> String) -> io::Result<Track> {
        Ok(Track {
            key: TrackKey {
                uri: location(self.uri),
                stream: self.stream,
                range: TrackRange::new(self.start, self.end)?,
            },
            sample_rate: self.sample_rate,
            tags: self.tags,
            cue: self.cue.map(|cue| CueRef {
                sheet_uri: location(cue.sheet_uri),
                number: cue.number,
                embedded: cue.embedded,
            }),
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Document<T = Vec<TrackRecord>> {
    version: u32,
    tracks: T,
}

fn file_path(uri: &str) -> Option<std::path::PathBuf> {
    match Url::parse(uri) {
        Ok(url) if url.scheme() == "file" => url.to_file_path().ok(),
        Ok(_) => None,
        Err(_) => Some(uri.into()),
    }
}

pub fn resolve_uri(origin: &str, uri: &str) -> String {
    let windows = uri.as_bytes().get(1).copied() == Some(b':')
        && uri.as_bytes().first().is_some_and(u8::is_ascii_alphabetic);
    if windows || uri.starts_with("\\\\") {
        return uri.replace('\\', "/");
    }
    if Url::parse(uri).is_ok() {
        return uri.to_owned();
    }
    if let Ok(base) = Url::parse(origin) {
        if let Ok(url) = base.join(uri) {
            return url.into();
        }
    }
    let normalized = uri.replace('\\', "/");
    if Path::new(&normalized).is_absolute() || origin.is_empty() {
        return normalized;
    }
    Path::new(origin)
        .parent()
        .unwrap_or(Path::new(""))
        .join(normalized)
        .to_string_lossy()
        .into_owned()
}

fn export_uri(uri: &str, destination: &str, relative: bool) -> String {
    if relative {
        if let (Some(source), Some(dest)) = (file_path(uri), file_path(destination)) {
            if source.is_absolute() && dest.is_absolute() {
                if let Some(rel) = dest
                    .parent()
                    .and_then(|parent| pathdiff::diff_paths(source, parent))
                {
                    return rel.to_string_lossy().into_owned();
                }
            }
        }
    }
    uri.to_owned()
}

/// Version 2 explicitly opts in to literal Unix relative paths marked with
/// "./". Version 1 keeps its old relative/URL interpretation, even when a
/// legacy list already starts a Windows-style relative path with "./".
const NATIVE_UNIX_PATH_VERSION: u32 = 2;

fn native_json_base(origin: &str) -> Option<std::path::PathBuf> {
    let base = file_path(origin)?;
    (cfg!(unix) && base.is_absolute()).then_some(base)
}

fn resolve_json_uri(origin: &str, uri: &str, version: u32) -> String {
    if cfg!(unix) {
        // Session JSON has no path base. For local files, an absolute Unix
        // pathname is not shorthand for a Windows path or a URL authority.
        let raw_local_base = origin.is_empty() || Path::new(origin).is_absolute();
        if uri.starts_with('/')
            && (raw_local_base
                || version == NATIVE_UNIX_PATH_VERSION && native_json_base(origin).is_some())
        {
            return uri.to_owned();
        }
        if version == NATIVE_UNIX_PATH_VERSION {
            if let Some(path) = uri.strip_prefix("./").filter(|path| path.contains('\\')) {
                if !Path::new(path).is_absolute() {
                    if let Some(parent) = native_json_base(origin)
                        .and_then(|base| base.parent().map(Path::to_path_buf))
                    {
                        return parent.join(path).to_string_lossy().into_owned();
                    }
                }
                return uri.to_owned();
            }
        }
    }
    resolve_uri(origin, uri)
}

pub fn uri_track(uri: impl Into<String>) -> Track {
    Track {
        key: TrackKey {
            uri: uri.into(),
            stream: None,
            range: TrackRange::default(),
        },
        sample_rate: None,
        tags: TagMap::new(),
        cue: None,
    }
}

fn get_tag<'a>(track: &'a Track, key: &str) -> Option<&'a str> {
    track
        .tags
        .get(key)
        .and_then(|values| values.first())
        .map(String::as_str)
}

fn seconds(track: &Track) -> Option<u64> {
    if let Some((length, rate)) = track
        .key
        .range
        .len()
        .zip(track.sample_rate)
        .filter(|(_, r)| *r > 0)
    {
        Some(length / u64::from(rate))
    } else {
        get_tag(track, "duration").and_then(|value| value.parse().ok())
    }
}

fn add_tag(track: &mut Track, key: &str, value: impl Into<String>) {
    track.tags.insert(key.to_owned(), vec![value.into()]);
}

fn text(data: &[u8], strict: bool) -> io::Result<String> {
    let (enc, skip) = encoding_rs::Encoding::for_bom(data).unwrap_or((encoding_rs::UTF_8, 0));
    let (decoded, errors) = enc.decode_without_bom_handling(&data[skip..]);
    if errors {
        if strict {
            return Err(invalid("invalid playlist text encoding"));
        }
        return Ok(encoding_rs::WINDOWS_1252.decode(data).0.into_owned());
    }
    Ok(decoded.into_owned())
}

fn m3u(
    data: &[u8],
    origin: &str,
    strict: bool,
    drive_roots: &BTreeMap<char, PathBuf>,
) -> io::Result<Vec<Track>> {
    let text = text(data, strict)?;
    let mut items = Vec::new();
    let mut metadata = None;
    for line in text.lines().map(str::trim).filter(|x| !x.is_empty()) {
        if let Some(info) = line.strip_prefix("#EXTINF:") {
            metadata = info.split_once(',');
        } else if !line.starts_with('#') {
            #[cfg(target_os = "linux")]
            let translated = if line.starts_with("\\\\") {
                Some(line.to_owned())
            } else {
                ddb_vfs::normalize_windows_playlist_path(line, drive_roots)
                    .and_then(|path| path.to_str().map(|path| resolve_uri(origin, path)))
            };
            #[cfg(not(target_os = "linux"))]
            let translated: Option<String> = {
                let _ = drive_roots;
                None
            };
            let mut track = uri_track(translated.unwrap_or_else(|| resolve_uri(origin, line)));
            if let Some((duration, label)) = metadata.take() {
                if let Ok(n) = duration.trim().parse::<u64>() {
                    add_tag(&mut track, "duration", n.to_string());
                }
                if let Some((artist, title)) = label.trim().split_once(" - ") {
                    add_tag(&mut track, "artist", artist);
                    add_tag(&mut track, "title", title);
                } else if !label.is_empty() {
                    add_tag(&mut track, "title", label.trim());
                }
            }
            items.push(track);
        }
    }
    Ok(items)
}

fn pls(data: &[u8], origin: &str) -> io::Result<Vec<Track>> {
    let text = text(data, false)?;
    let mut entries: BTreeMap<usize, [Option<&str>; 3]> = BTreeMap::new();
    if !text
        .lines()
        .any(|s| s.trim().eq_ignore_ascii_case("[playlist]"))
    {
        return Err(invalid("missing PLS header"));
    }
    for (key, value) in text.lines().filter_map(|s| s.split_once('=')) {
        let key = key.trim().to_ascii_lowercase();
        for (i, prefix) in ["file", "title", "length"].into_iter().enumerate() {
            if let Some(n) = key
                .strip_prefix(prefix)
                .and_then(|n| n.parse::<usize>().ok())
                .filter(|n| *n > 0)
            {
                entries.entry(n).or_default()[i] = Some(value.trim());
                break;
            }
        }
    }
    Ok(entries
        .into_values()
        .filter_map(|[file, title, duration]| {
            let mut track = uri_track(resolve_uri(origin, file?));
            if let Some(title) = title {
                add_tag(&mut track, "title", title);
            }
            if let Some(n) = duration.and_then(|s| s.parse::<u64>().ok()) {
                add_tag(&mut track, "duration", n.to_string());
            }
            Some(track)
        })
        .collect())
}

fn xspf(data: &[u8], origin: &str) -> io::Result<Vec<Track>> {
    use quick_xml::{events::Event, Reader};
    let decoded = text(data, true)?;
    let mut reader = Reader::from_str(&decoded);
    reader.config_mut().trim_text(false);
    let mut stack: Vec<(Vec<u8>, String)> = Vec::new();
    let mut fields: BTreeMap<Vec<u8>, String> = BTreeMap::new();
    let mut items = Vec::new();
    let mut track_base = origin.to_owned();
    let mut root = false;
    loop {
        match reader.read_event().map_err(invalid_xml)? {
            Event::Start(node) => {
                let name = node.local_name().as_ref().to_vec();
                if stack.is_empty() {
                    if root || name != b"playlist" {
                        return Err(invalid("invalid XSPF root"));
                    }
                    root = true;
                }
                let base = stack.last().map_or(origin, |(_, base)| base.as_str());
                let explicit = node.try_get_attribute("xml:base").map_err(invalid_xml)?;
                let resolved = match explicit {
                    Some(a) => resolve_uri(base, &a.unescape_value().map_err(invalid_xml)?),
                    None => base.to_owned(),
                };
                if name == b"track" && stack.last().is_some_and(|(n, _)| n == b"trackList") {
                    fields.clear();
                    track_base = resolved.clone();
                }
                stack.push((name, resolved));
                if stack.len() > 32 {
                    return Err(invalid("XSPF nesting too deep"));
                }
            }
            Event::Text(value) if stack.len() == 4 && stack[2].0 == b"track" => {
                let (tag, base) = &stack[3];
                if tag == b"location" {
                    track_base.clone_from(base);
                }
                fields
                    .entry(tag.to_vec())
                    .or_default()
                    .push_str(&value.unescape().map_err(invalid_xml)?);
            }
            Event::CData(value) if stack.len() == 4 && stack[2].0 == b"track" => {
                let (tag, base) = &stack[3];
                if tag == b"location" {
                    track_base.clone_from(base);
                }
                fields
                    .entry(tag.to_vec())
                    .or_default()
                    .push_str(&value.decode().map_err(invalid_xml)?);
            }
            Event::End(_) => {
                if let Some((name, _)) = stack.pop() {
                    if name == b"track" && stack.len() == 2 && stack[1].0 == b"trackList" {
                        if let Some(location) = fields.remove(b"location".as_slice()) {
                            let mut track = uri_track(resolve_uri(&track_base, location.trim()));
                            for (from, to) in [
                                ("title", "title"),
                                ("creator", "artist"),
                                ("album", "album"),
                                ("trackNum", "track"),
                            ] {
                                if let Some(field) = fields.remove(from.as_bytes()) {
                                    add_tag(&mut track, to, field);
                                }
                            }
                            if let Some(ms) = fields
                                .get(b"duration".as_slice())
                                .and_then(|value| value.trim().parse::<u64>().ok())
                            {
                                add_tag(&mut track, "duration", (ms / 1000).to_string());
                            }
                            items.push(track);
                        }
                    }
                }
            }
            Event::DocType(_) => return Err(invalid("XSPF document types are unsupported")),
            Event::Eof => break,
            _ => {}
        }
    }
    if !root || !stack.is_empty() {
        return Err(invalid("incomplete XSPF"));
    }
    Ok(items)
}

fn invalid_xml(error: impl std::fmt::Display) -> io::Error {
    invalid(format!("could not read XSPF: {error}"))
}

struct Dbpl<'a>(&'a [u8]);
impl<'a> Dbpl<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let (head, tail) = self
            .0
            .split_at_checked(n)
            .ok_or_else(|| invalid("truncated DBPL"))?;
        self.0 = tail;
        Ok(head)
    }
    fn byte(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn word(&mut self) -> io::Result<usize> {
        let [a, b] = *self.block::<2>()?;
        Ok(usize::from(u16::from_le_bytes([a, b])))
    }
    fn block<const N: usize>(&mut self) -> io::Result<&'a [u8; N]> {
        self.take(N)?
            .try_into()
            .map_err(|_| invalid("truncated DBPL"))
    }
    fn text(&mut self, n: usize) -> io::Result<&'a str> {
        std::str::from_utf8(self.take(n)?).map_err(|_| invalid("invalid DBPL text"))
    }
}

// The fixed fields don't distinguish explicitly set neutral values from
// the defaults. The corresponding internal metadata keys do.
const DBPL_REPLAYGAIN: [(&str, &str, bool); 4] = [
    (":REPLAYGAIN_ALBUMGAIN", "replaygain_album_gain", false),
    (":REPLAYGAIN_ALBUMPEAK", "replaygain_album_peak", true),
    (":REPLAYGAIN_TRACKGAIN", "replaygain_track_gain", false),
    (":REPLAYGAIN_TRACKPEAK", "replaygain_track_peak", true),
];

fn valid_dbpl_replaygain(value: &str, peak: bool) -> bool {
    let mut parts = value.split_whitespace();
    let Some(number) = parts.next() else {
        return false;
    };
    if let Some(unit) = parts.next() {
        if peak || !unit.eq_ignore_ascii_case("dB") || parts.next().is_some() {
            return false;
        }
    }
    number
        .parse::<f32>()
        .is_ok_and(|value| value.is_finite() && (!peak || value >= 0.0))
}

fn dbpl(data: &[u8], origin: &str) -> io::Result<Vec<Track>> {
    let mut inp = Dbpl(data);
    if inp.take(4)? != b"DBPL" || inp.byte()? != 1 {
        return Err(invalid("unsupported DBPL header"));
    }
    let minor = inp.byte()?;
    if !matches!(minor, 1 | 2) {
        return Err(invalid("unsupported DBPL version"));
    }
    let size = u32::from_le_bytes(*inp.block::<4>()?) as usize;
    if size > MAX_TRACKS || size > inp.0.len() / 32 {
        return Err(invalid("invalid DBPL row count"));
    }
    let mut tracks = Vec::with_capacity(size.min(4096));
    for _ in 0..size {
        let n = inp.word()?;
        let mut uri = inp.text(n)?;
        let n = inp.byte()? as usize;
        inp.take(n)?; // Legacy decoder identifier: probe the source instead.
        let number = i16::from_le_bytes(*inp.block::<2>()?);
        let mut start = i64::from(i32::from_le_bytes(*inp.block::<4>()?));
        let mut end = i64::from(i32::from_le_bytes(*inp.block::<4>()?));
        let duration = f32::from_le_bytes(*inp.block::<4>()?);
        let n = inp.byte()? as usize;
        inp.take(n)?; // Legacy file type.
        let mut tags = TagMap::new();
        for (_, key, peak) in DBPL_REPLAYGAIN {
            let x = f32::from_le_bytes(*inp.block::<4>()?);
            let recorded = if peak { x > 0.0 && x != 1.0 } else { x != 0.0 };
            if x.is_finite() && recorded {
                tags.insert(key.to_owned(), vec![x.to_string()]);
            }
        }
        let mut explicit_replaygain = [None; DBPL_REPLAYGAIN.len()];
        let mut sample_rate = None;
        let flags = if minor == 2 {
            u32::from_le_bytes(*inp.block::<4>()?)
        } else {
            0
        };
        let fields = inp.word()?;
        for _ in 0..fields {
            let n = inp.word()?;
            let key = inp.text(n)?;
            let n = inp.word()?;
            if key.eq_ignore_ascii_case("METADATA_BLOCK_PICTURE") {
                inp.take(n)?;
                continue;
            }
            let value = inp.text(n)?;
            match key {
                ":URI" => uri = value,
                ":SAMPLERATE" => {
                    // A DBPL stores the decoder's reported rate here, not
                    // in the legacy fixed fields. Unknown rates stay unknown.
                    sample_rate = value.parse::<u32>().ok().filter(|rate| *rate != 0);
                }
                ":STARTSAMPLE" => {
                    start = value
                        .parse()
                        .map_err(|_| invalid("invalid DBPL startsample"))?
                }
                ":ENDSAMPLE" => {
                    end = value
                        .parse()
                        .map_err(|_| invalid("invalid DBPL endsample"))?
                }
                k if k.starts_with(':') => {
                    if let Some(index) = DBPL_REPLAYGAIN
                        .iter()
                        .position(|(internal, _, _)| internal.eq_ignore_ascii_case(k))
                    {
                        let value = value.trim();
                        if valid_dbpl_replaygain(value, DBPL_REPLAYGAIN[index].2) {
                            explicit_replaygain[index] = Some(value);
                        }
                    }
                }
                k => {
                    tags.insert(
                        k.to_lowercase(),
                        value.split_terminator('\0').map(str::to_owned).collect(),
                    );
                }
            }
        }
        // A valid explicit internal field overrides the fixed value, even
        // when it is neutral. Malformed text cannot supply that evidence.
        for ((_, key, _), value) in DBPL_REPLAYGAIN.into_iter().zip(explicit_replaygain) {
            if let Some(value) = value {
                tags.insert(key.to_owned(), vec![value.to_owned()]);
            }
        }
        if uri.is_empty() {
            return Err(invalid("missing DBPL track URI"));
        }
        let mut track = uri_track(resolve_uri(origin, uri));
        let subtrack = start > 0 || end > 0 || number > 0 || flags & 1 != 0;
        let start = u64::try_from(start).map_err(|_| invalid("invalid DBPL startsample"))?;
        let end = if end < 0 || (!subtrack && end == 0) {
            None
        } else {
            Some(end as u64 + 1)
        };
        track.key.range = TrackRange::new(start, end)?;
        track.sample_rate = sample_rate;
        track.key.stream = (number > 0 && start == 0 && end.is_none()).then_some(number as u32);
        track.tags = tags;
        if duration.is_finite() && duration >= 0.0 {
            add_tag(&mut track, "duration", (duration as u64).to_string());
        }
        tracks.push(track);
    }
    if !inp.0.is_empty() {
        for _ in 0..inp.word()? {
            let n = inp.word()?;
            inp.take(n)?;
            let n = inp.word()?;
            inp.take(n)?;
        }
    }
    if !inp.0.is_empty() {
        return Err(invalid("unexpected DBPL trailing bytes"));
    }
    Ok(tracks)
}

pub fn losses(format: Format, tracks: &[Track]) -> usize {
    tracks
        .iter()
        .filter(|track| !can_represent(format, track))
        .count()
}

pub fn can_represent(format: Format, track: &Track) -> bool {
    format == Format::Json
        || (track.cue.is_none()
            && track.key.stream.is_none()
            && track.key.range == TrackRange::default())
}

impl PlaylistFormat for Format {
    fn extensions(&self) -> &[&str] {
        match self {
            Self::Json => &["json", "ddbpl"],
            Self::M3u => &["m3u"],
            Self::M3u8 => &["m3u8"],
            Self::Pls => &["pls"],
            Self::Xspf => &["xspf"],
            Self::Dbpl => &["dbpl"],
        }
    }

    fn import(&self, data: &[u8], origin: &str) -> io::Result<Vec<Track>> {
        if data.len() as u64 > MAX_BYTES {
            return Err(invalid("playlist exceeds size limit"));
        }
        let tracks = match self {
            Self::Json => {
                let doc: Document = serde_json::from_slice(data).map_err(invalid_json)?;
                let version = match doc.version {
                    1 => 1,
                    NATIVE_UNIX_PATH_VERSION if native_json_base(origin).is_some() => {
                        NATIVE_UNIX_PATH_VERSION
                    }
                    NATIVE_UNIX_PATH_VERSION => {
                        return Err(invalid("this native Unix playlist needs a local file base"));
                    }
                    _ => return Err(invalid("unsupported JSON playlist version")),
                };
                doc.tracks
                    .into_iter()
                    .map(|mut record| {
                        record.sample_rate = record.sample_rate.filter(|rate| *rate > 0);
                        record.into_track(|uri| resolve_json_uri(origin, &uri, version))
                    })
                    .collect::<io::Result<_>>()?
            }
            Self::M3u | Self::M3u8 => m3u(data, origin, *self == Self::M3u8, &BTreeMap::new())?,
            Self::Pls => pls(data, origin)?,
            Self::Xspf => xspf(data, origin)?,
            Self::Dbpl => dbpl(data, origin)?,
        };
        if tracks.len() > MAX_TRACKS {
            return Err(invalid("playlist exceeds track limit"));
        }
        Ok(tracks)
    }

    fn export(&self, tracks: &[Track], dest: &str, relative: bool) -> io::Result<Vec<u8>> {
        use std::fmt::Write as _;
        if tracks.len() > MAX_TRACKS {
            return Err(invalid("playlist exceeds track limit"));
        }
        if *self == Self::Dbpl {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "DBPL is import only; save in JSON instead",
            ));
        }
        let uri = |src: &str| export_uri(src, dest, relative);
        if *self == Self::Json {
            let mut version = 1;
            let mut location = |src: &str| {
                let saved = uri(src);
                if cfg!(unix)
                    && saved != src
                    && saved.contains('\\')
                    && !Path::new(&saved).is_absolute()
                {
                    version = NATIVE_UNIX_PATH_VERSION;
                    format!("./{saved}")
                } else {
                    saved
                }
            };
            let tracks = tracks
                .iter()
                .map(|track| TrackRecord {
                    uri: location(&track.key.uri),
                    stream: track.key.stream,
                    start: track.key.range.start,
                    end: track.key.range.end,
                    sample_rate: track.sample_rate,
                    tags: track.tags.clone(),
                    cue: track.cue.as_ref().map(|cue| CueRecord {
                        sheet_uri: location(&cue.sheet_uri),
                        number: cue.number,
                        embedded: cue.embedded,
                    }),
                })
                .collect::<Vec<_>>();
            return serde_json::to_vec_pretty(&Document { version, tracks }).map_err(invalid_json);
        }
        let line = |s: &str| s.replace(['\r', '\n'], " ");
        let mut out = String::new();
        if *self == Self::Pls {
            out.push_str("[playlist]\n");
        } else if *self == Self::Xspf {
            out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<playlist version=\"1\" xmlns=\"http://xspf.org/ns/0/\"><trackList>\n");
        } else {
            out.push_str("#EXTM3U\n");
        }
        let mut count = 0;
        for track in tracks.iter().filter(|t| can_represent(*self, t)) {
            count += 1;
            let location = uri(&track.key.uri);
            if location.is_empty() || location.contains(['\r', '\n']) {
                return Err(invalid("playlist format cannot represent this location"));
            }
            let duration = seconds(track).map_or("-1".into(), |n| n.to_string());
            let title = get_tag(track, "title").unwrap_or("");
            let artist = get_tag(track, "artist");
            match self {
                Self::M3u | Self::M3u8 => {
                    let label = if let Some(artist) = artist {
                        format!("{} - {}", line(artist), line(title))
                    } else {
                        line(title)
                    };
                    writeln!(out, "#EXTINF:{duration},{label}").map_err(io::Error::other)?;
                    let prefix = if location.starts_with('#') { "./" } else { "" };
                    writeln!(out, "{prefix}{location}").map_err(io::Error::other)?;
                }
                Self::Pls => writeln!(
                    out,
                    "File{count}={location}\nTitle{count}={}\nLength{count}={duration}",
                    line(title)
                )
                .map_err(io::Error::other)?,
                Self::Xspf => {
                    let location = if Path::new(&location).is_absolute() {
                        Url::from_file_path(&location)
                            .map_err(|()| invalid("invalid XSPF path"))?
                            .into()
                    } else if Url::parse(&location).is_ok() {
                        location
                    } else {
                        // Encode path components as URI data without changing relative path semantics.
                        location
                            .split('/')
                            .map(|part| {
                                let mut result = String::new();
                                for b in part.bytes() {
                                    if b.is_ascii_alphanumeric()
                                        || matches!(b, b'-' | b'.' | b'_' | b'~')
                                    {
                                        result.push(char::from(b));
                                    } else {
                                        let _ = write!(result, "%{b:02X}");
                                    }
                                }
                                result
                            })
                            .collect::<Vec<_>>()
                            .join("/")
                    };
                    writeln!(
                        out,
                        "<track><location>{}</location>",
                        quick_xml::escape::escape(&location)
                    )
                    .map_err(io::Error::other)?;
                    for (element, value) in [
                        ("title", Some(title)),
                        ("creator", artist),
                        ("album", get_tag(track, "album")),
                        ("trackNum", get_tag(track, "track")),
                    ] {
                        if let Some(value) = value {
                            writeln!(
                                out,
                                "<{element}>{}</{element}>",
                                quick_xml::escape::escape(value)
                            )
                            .map_err(io::Error::other)?;
                        }
                    }
                    if let Some(ms) = seconds(track).and_then(|n| n.checked_mul(1000)) {
                        writeln!(out, "<duration>{ms}</duration>").map_err(io::Error::other)?;
                    }
                    out.push_str("</track>\n");
                }
                _ => unreachable!(),
            }
        }
        if *self == Self::Pls {
            writeln!(out, "NumberOfEntries={count}\nVersion=2").map_err(io::Error::other)?;
        } else if *self == Self::Xspf {
            out.push_str("</trackList></playlist>\n");
        }
        Ok(out.into_bytes())
    }
}

fn invalid_json(error: serde_json::Error) -> io::Error {
    invalid(format!("JSON playlist: {error}"))
}

// Persist only the fixed-size, local-file witness, not the playlist contents.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PlaylistFileVersion {
    parent: (u64, u64),
    file: PlaylistFileIdentity,
    sha256: [u8; 32],
}

impl PlaylistFileVersion {
    pub fn parent_identity(&self) -> (u64, u64) {
        self.parent
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
struct PlaylistFileIdentity {
    dev: u64,
    inode: u64,
    bytes: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    mode: u32,
    uid: u32,
    gid: u32,
    links: u64,
}

#[cfg(target_os = "linux")]
mod file_guard;
#[cfg(target_os = "linux")]
pub use file_guard::{load_guarded, load_guarded_with_drive_roots, GuardedPlaylistDestination};

pub fn load(path: &Path) -> io::Result<Vec<Track>> {
    let path = fs::canonicalize(path)?;
    let mut bytes = Vec::new();
    fs::File::open(&path)?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    decode_file(&path, &bytes)
}

fn decode_file(path: &Path, bytes: &[u8]) -> io::Result<Vec<Track>> {
    decode_file_with_drive_roots(path, bytes, &BTreeMap::new())
}

fn decode_file_with_drive_roots(
    path: &Path,
    bytes: &[u8],
    drive_roots: &BTreeMap<char, PathBuf>,
) -> io::Result<Vec<Track>> {
    if bytes.len() as u64 > MAX_BYTES {
        return Err(invalid("playlist exceeds size limit"));
    }
    let filename = path
        .to_str()
        .ok_or_else(|| invalid("playlist path is not UTF-8"))?;
    let format = Format::from_name(filename)?;
    let origin = if format == Format::Xspf {
        Url::from_file_path(path)
            .map_err(|()| invalid("invalid XSPF path"))?
            .into()
    } else {
        filename.to_owned()
    };
    let tracks = if matches!(format, Format::M3u | Format::M3u8) {
        let tracks = m3u(bytes, &origin, format == Format::M3u8, drive_roots)?;
        if tracks.len() > MAX_TRACKS {
            return Err(invalid("playlist exceeds track limit"));
        }
        tracks
    } else {
        format.import(bytes, &origin)?
    };
    #[cfg(unix)]
    let tracks = if format == Format::Json {
        let mut tracks = tracks;
        local_cue::resolve_existing_pairs(&mut tracks);
        tracks
    } else {
        tracks
    };
    Ok(tracks)
}

/// Encode a save using the same explicit format-loss policy as the ordinary writer.
pub fn encode_save(
    format: Format,
    filename: &str,
    tracks: &[Track],
    relative: bool,
    allow_lossy: bool,
) -> io::Result<Vec<u8>> {
    let loss = losses(format, tracks);
    if loss != 0 && !allow_lossy {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("playlist format cannot represent {loss} subtrack(s)"),
        ));
    }
    if loss != 0 && loss == tracks.len() && Format::WRITABLE.contains(&format) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "none of these tracks can be saved in this format; choose JSON",
        ));
    }
    format.export(tracks, filename, relative)
}

pub fn save(path: &Path, tracks: &[Track], relative: bool, allow_lossy: bool) -> io::Result<()> {
    let path = if path.exists() {
        fs::canonicalize(path)?
    } else {
        std::path::absolute(path)?
    };
    let filename = path
        .to_str()
        .ok_or_else(|| invalid("playlist path is not UTF-8"))?;
    let format = Format::from_name(filename)?;
    let bytes = encode_save(format, filename, tracks, relative, allow_lossy)?;
    let mut temp = tempfile::NamedTempFile::new_in(
        path.parent()
            .ok_or_else(|| invalid("playlist has no parent directory"))?,
    )?;
    if let Ok(metadata) = fs::metadata(&path) {
        temp.as_file().set_permissions(metadata.permissions())?;
    }
    temp.write_all(&bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn relative_m3u_with_bom_and_extended_labels() {
        let rows = Format::M3u8
            .import(
                b"\xef\xbb\xbf#EXTM3U\r\n#EXTINF:3,A - B\r\n../song.flac\r\n",
                "/demo/lists/demo.m3u8",
            )
            .unwrap();
        assert_eq!(rows[0].key.uri, "/demo/lists/../song.flac");
        assert_eq!(rows[0].tags["title"], ["B"]);
        assert_eq!(rows[0].tags["artist"], ["A"]);
    }
    #[test]
    fn json_preserves_cue_bounds_and_custom_multivalues() {
        let mut track = uri_track("/music/album.flac");
        track.cue = Some(CueRef {
            sheet_uri: "/music/album.cue".into(),
            number: 2,
            embedded: false,
        });
        track.sample_rate = Some(44100);
        track.key.range = TrackRange::new(1, Some(3)).unwrap();
        track
            .tags
            .insert("artist".into(), vec!["A".into(), "B".into()]);
        let path = "/music/demo.json";
        let bytes = Format::Json.export(&[track.clone()], path, true).unwrap();
        assert_eq!(Format::Json.import(&bytes, path).unwrap(), [track.clone()]);
        assert_eq!(losses(Format::M3u8, &[track]), 1);
    }
    #[cfg(unix)]
    #[test]
    fn json_preserves_literal_local_separators_for_tracks_cue_and_session() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join(r"disc\song.flac");
        let sheet = dir.path().join(r"disc\album.cue");
        let confusable = dir.path().join("disc/song.flac");
        fs::create_dir(dir.path().join("disc"))?;
        fs::write(&source, b"exact track")?;
        fs::write(&confusable, b"different track")?;
        let mut row = uri_track(source.to_str().unwrap());
        row.cue = Some(CueRef {
            sheet_uri: sheet.to_str().unwrap().into(),
            number: 2,
            embedded: false,
        });
        row.key.range = TrackRange::new(34, Some(45))?;
        row.key.stream = Some(3);
        let target = dir.path().join("set.ddbpl");
        let filename = target.to_str().unwrap();
        for relative in [false, true] {
            let encoded = Format::Json.export(std::slice::from_ref(&row), filename, relative)?;
            let parsed: Document = serde_json::from_slice(&encoded).map_err(invalid_json)?;
            assert_eq!(
                parsed.version,
                if relative {
                    NATIVE_UNIX_PATH_VERSION
                } else {
                    1
                }
            );
            assert_eq!(
                parsed.tracks[0].uri,
                if relative {
                    r"./disc\song.flac"
                } else {
                    source.to_str().unwrap()
                }
            );
            let reopened = Format::Json.import(&encoded, filename)?;
            assert_eq!(reopened.as_slice(), std::slice::from_ref(&row));
            assert_eq!(fs::read(&reopened[0].key.uri)?, b"exact track");
            if relative {
                let copied_list = "/other/place/set.ddbpl";
                let relocated = Format::Json.import(&encoded, copied_list)?;
                assert_eq!(relocated[0].key.uri, r"/other/place/disc\song.flac");
                assert_eq!(
                    relocated[0].cue.as_ref().unwrap().sheet_uri,
                    r"/other/place/disc\album.cue"
                );
            }
        }
        let session = Format::Json.export(std::slice::from_ref(&row), "", false)?;
        assert_eq!(Format::Json.import(&session, "")?, [row]);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn json_keeps_legacy_windows_and_remote_resolution() -> io::Result<()> {
        let legacy = br#"{"version":1,"tracks":[
            {"uri":"C:\\Music\\x.flac"},
            {"uri":"\\\\Host\\Share\\x.flac"},
            {"uri":"Music\\x.flac"},
            {"uri":"./Music\\x.flac"},
            {"uri":"file:///Music/x%5Cy.flac"}
        ]}"#;
        let imported = Format::Json.import(legacy, "/test/set.json")?;
        assert_eq!(
            imported
                .iter()
                .map(|row| row.key.uri.as_str())
                .collect::<Vec<_>>(),
            [
                "C:/Music/x.flac",
                "//Host/Share/x.flac",
                "/test/Music/x.flac",
                "/test/./Music/x.flac",
                "file:///Music/x%5Cy.flac",
            ]
        );
        let remote = br#"{"version":1,"tracks":[{"uri":"/stream/x.flac"}]}"#;
        let imported = Format::Json.import(remote, "https://example.invalid/playlists/x.json")?;
        assert_eq!(imported[0].key.uri, "https://example.invalid/stream/x.flac");
        assert!(Format::Json
            .import(
                br#"{"version":2,"tracks":[{"uri":"./Music\\x.flac"}]}"#,
                "https://example.invalid/playlists/x.json",
            )
            .is_err());
        assert!(Format::Json
            .import(br#"{"version":2,"tracks":[{"uri":"./Music\\x.flac"}]}"#, "",)
            .is_err());
        Ok(())
    }

    #[test]
    fn xspf_roundtrip_unicode_and_xml() {
        let mut track = uri_track("/music/а & b.flac");
        add_tag(&mut track, "title", "a < b & c");
        let bytes = Format::Xspf
            .export(&[track], "/music/list.xspf", true)
            .unwrap();
        let result = Format::Xspf
            .import(&bytes, "file:///music/list.xspf")
            .unwrap();
        assert_eq!(result[0].key.uri, "file:///music/%D0%B0%20%26%20b.flac");
        assert_eq!(result[0].tags["title"], ["a < b & c"]);
    }
    #[test]
    fn dbpl_retains_valid_sample_rates_for_independent_virtual_ranges() -> io::Result<()> {
        fn text(bytes: &mut Vec<u8>, value: &str) {
            bytes.extend_from_slice(&(value.len() as u16).to_le_bytes());
            bytes.extend_from_slice(value.as_bytes());
        }
        let rates = [
            Some("44100"),
            Some("48000"),
            Some("0"),
            Some("-1"),
            Some("4294967296"),
            Some("44.1 kHz"),
            None,
        ];
        let mut bytes = b"DBPL\x01\x02".to_vec();
        bytes.extend_from_slice(&(rates.len() as u32).to_le_bytes());
        for (i, rate) in rates.iter().enumerate() {
            text(&mut bytes, if i == 0 { "disc-a.wav" } else { "disc-b.wav" });
            bytes.push(0); // Decoder ID.
            bytes.extend_from_slice(&(i as i16 + 1).to_le_bytes());
            bytes.extend_from_slice(&0i32.to_le_bytes());
            bytes.extend_from_slice(&587i32.to_le_bytes()); // Legacy inclusive end.
            bytes.extend_from_slice(&1.0f32.to_le_bytes());
            bytes.push(0); // File type.
            for value in [0.0f32, 1.0, 0.0, 1.0] {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            bytes.extend_from_slice(&1u32.to_le_bytes()); // Subtrack.
            bytes.extend_from_slice(&(1 + u16::from(rate.is_some())).to_le_bytes());
            text(&mut bytes, "artist");
            text(&mut bytes, "First\0Second");
            if let Some(rate) = rate {
                text(&mut bytes, ":SAMPLERATE");
                text(&mut bytes, rate);
            }
        }
        bytes.extend_from_slice(&0u16.to_le_bytes()); // Playlist metadata count.

        let tracks = Format::Dbpl.import(&bytes, "/fixture/two-images.dbpl")?;
        assert_eq!(tracks[0].key.uri, "/fixture/disc-a.wav");
        assert_eq!(tracks[1].key.uri, "/fixture/disc-b.wav");
        assert_eq!(
            tracks
                .iter()
                .map(|track| track.sample_rate)
                .collect::<Vec<_>>(),
            [Some(44_100), Some(48_000), None, None, None, None, None]
        );
        for track in tracks {
            assert_eq!(track.key.range, TrackRange::new(0, Some(588))?);
            assert_eq!(track.tags["artist"], ["First", "Second"]);
            assert!(!track.tags.contains_key(":samplerate"));
            assert!(track.key.stream.is_none() && track.cue.is_none());
        }
        Ok(())
    }

    #[test]
    fn dbpl_distinguishes_explicit_replaygain_from_legacy_placeholders() -> io::Result<()> {
        fn text(bytes: &mut Vec<u8>, value: &str) {
            bytes.extend_from_slice(&(value.len() as u16).to_le_bytes());
            bytes.extend_from_slice(value.as_bytes());
        }
        let valid = [
            (":REPLAYGAIN_TRACKGAIN", "0.00 dB"),
            (":REPLAYGAIN_TRACKPEAK", "1.000000"),
        ];
        let conflict = [
            (":REPLAYGAIN_ALBUMGAIN", "+4.25 dB"),
            (":REPLAYGAIN_ALBUMPEAK", "1.125000"),
            valid[0],
            valid[1],
            ("replaygain_track_gain", "-8.20 dB"),
        ];
        let invalid = [
            (":REPLAYGAIN_ALBUMGAIN", "12 nonsense"),
            (":REPLAYGAIN_ALBUMGAIN", "12dB"),
            (":REPLAYGAIN_ALBUMPEAK", "-1.0"),
            (":REPLAYGAIN_TRACKGAIN", "NaN dB"),
            (":REPLAYGAIN_TRACKPEAK", "Inf"),
        ];
        let peak_only = [(":replaygain_trackpeak", "0.000000")];
        type GainFields<'a> = &'a [(&'a str, &'a str)];
        let rows: [([f32; 4], GainFields<'_>); 7] = [
            ([-4.75, 0.94, 0.0, 1.0], &valid),
            ([0.0, 1.0, 0.0, 1.0], &[]),
            ([0.0, 0.0, 0.0, 0.0], &[]),
            ([-2.0, 0.8, -3.25, 0.75], &conflict),
            ([-4.0, 0.9, -3.0, 0.8], &invalid),
            ([f32::NAN, f32::INFINITY, 0.0, 1.0], &invalid),
            ([0.0, 1.0, 0.0, 0.0], &peak_only),
        ];
        let mut bytes = b"DBPL\x01\x02".to_vec();
        bytes.extend_from_slice(&(rows.len() as u32).to_le_bytes());
        for (fixed, metadata) in rows {
            text(&mut bytes, "disc.wav");
            bytes.push(0); // Decoder ID.
            bytes.extend_from_slice(&1i16.to_le_bytes());
            bytes.extend_from_slice(&0i32.to_le_bytes());
            bytes.extend_from_slice(&587i32.to_le_bytes());
            bytes.extend_from_slice(&1.0f32.to_le_bytes());
            bytes.push(0); // File type.
            for value in fixed {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            bytes.extend_from_slice(&1u32.to_le_bytes());
            bytes.extend_from_slice(&(metadata.len() as u16).to_le_bytes());
            for (key, value) in metadata {
                text(&mut bytes, key);
                text(&mut bytes, value);
            }
        }
        bytes.extend_from_slice(&0u16.to_le_bytes());

        let tracks = Format::Dbpl.import(&bytes, "/fixture/replaygain.dbpl")?;
        let keys = [
            "replaygain_album_gain",
            "replaygain_album_peak",
            "replaygain_track_gain",
            "replaygain_track_peak",
        ];
        let expected = [
            [
                Some("-4.75"),
                Some("0.94"),
                Some("0.00 dB"),
                Some("1.000000"),
            ],
            [None, None, None, None],
            [None, None, None, None],
            [
                Some("+4.25 dB"),
                Some("1.125000"),
                Some("0.00 dB"),
                Some("1.000000"),
            ],
            [Some("-4"), Some("0.9"), Some("-3"), Some("0.8")],
            [None, None, None, None],
            [None, None, None, Some("0.000000")],
        ];
        assert_eq!(tracks.len(), expected.len());
        for (track, expected) in tracks.iter().zip(expected) {
            assert_eq!(
                keys.map(|key| track.tags.get(key).map(|values| values[0].as_str())),
                expected
            );
            assert_eq!(track.key.range, TrackRange::new(0, Some(588))?);
            assert!(track.cue.is_none());
        }
        Ok(())
    }

    #[test]
    fn truncated_dbpl_is_rejected() {
        assert!(Format::Dbpl
            .import(b"DBPL\x01\x02\x01\x00\x00\x00", "/tmp/a.dbpl")
            .is_err());
    }
}
