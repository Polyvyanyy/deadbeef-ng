use ddb_plugin_api::TagMap;
use ddb_tags::reviewed_tags::{self, TagSourceStamp};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
};

pub(super) struct Plan {
    path: PathBuf,
    stamp: TagSourceStamp,
    bytes: Vec<u8>,
    updates: BTreeMap<u32, TagMap>,
}

fn track(line: &[u8]) -> Option<u32> {
    let mut parts = line
        .trim_ascii()
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|part| !part.is_empty());
    parts.next()?.eq_ignore_ascii_case(b"TRACK").then_some(())?;
    std::str::from_utf8(parts.next()?).ok()?.parse().ok()
}

fn rating(line: &[u8]) -> Option<(&str, &str)> {
    let text = std::str::from_utf8(line).ok()?.trim();
    let (first, rest) = text.split_once(char::is_whitespace)?;
    if !first.eq_ignore_ascii_case("REM") {
        return None;
    }
    let (key, value) = rest.trim_start().split_once(char::is_whitespace)?;
    if ![
        "REPLAYGAIN_TRACK_GAIN",
        "REPLAYGAIN_TRACK_PEAK",
        "REPLAYGAIN_ALBUM_GAIN",
        "REPLAYGAIN_ALBUM_PEAK",
    ]
    .iter()
    .any(|field| key.eq_ignore_ascii_case(field))
    {
        return None;
    }
    Some((key, value.trim().trim_matches('"')))
}

pub(super) fn inspect(path: &Path, expected: u32) -> io::Result<(TagSourceStamp, TagMap)> {
    let (bytes, stamp) = reviewed_tags::read_sidecar(path)?;
    let mut current = None;
    let mut found = false;
    let mut tags = TagMap::new();
    for line in lines(&bytes) {
        if let Some(number) = track(line) {
            if number == expected && found {
                return Err(invalid());
            }
            found |= number == expected;
            current = Some(number);
        } else if current == Some(expected) {
            if let Some((key, value)) = rating(line) {
                tags.insert(key.to_ascii_lowercase(), vec![value.to_owned()]);
            }
        }
    }
    if !found {
        return Err(invalid());
    }
    Ok((stamp, tags))
}

fn lines(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes.split_inclusive(|byte| *byte == b'\n')
}

fn invalid() -> io::Error {
    io::Error::other("The CUE track was missing or duplicated")
}

pub(super) fn prepare(
    path: PathBuf,
    stamp: TagSourceStamp,
    updates: BTreeMap<u32, TagMap>,
) -> io::Result<Plan> {
    let (old, current_stamp) = reviewed_tags::read_sidecar(&path)?;
    if stamp != current_stamp {
        return Err(io::Error::other("The CUE sheet changed after review"));
    }
    let newline: &[u8] = if old.windows(2).any(|two| two == b"\r\n") {
        b"\r\n"
    } else {
        b"\n"
    };
    let mut bytes = Vec::with_capacity(old.len() + updates.len() * 128);
    let mut seen = BTreeSet::new();
    let mut current = None;
    for line in lines(&old) {
        if let Some(number) = track(line) {
            current = updates.get(&number);
            bytes.extend_from_slice(line);
            if let Some(edits) = current {
                if !seen.insert(number) {
                    return Err(invalid());
                }
                if !line.ends_with(b"\n") {
                    bytes.extend_from_slice(newline);
                }
                for (field, values) in edits {
                    if let Some(value) = values.first() {
                        bytes.extend_from_slice(
                            format!("    REM {} {}", field.to_ascii_uppercase(), value).as_bytes(),
                        );
                        bytes.extend_from_slice(newline);
                    }
                }
            }
        } else if current.is_none() || rating(line).is_none() {
            bytes.extend_from_slice(line);
        }
    }
    if seen.len() != updates.len() {
        return Err(invalid());
    }
    Ok(Plan {
        path,
        stamp,
        bytes,
        updates,
    })
}

impl Plan {
    pub(super) fn apply(self) -> io::Result<(PathBuf, BTreeMap<u32, TagMap>)> {
        reviewed_tags::write_sidecar(&self.path, self.stamp, &self.bytes)?;
        Ok((self.path, self.updates))
    }
}
