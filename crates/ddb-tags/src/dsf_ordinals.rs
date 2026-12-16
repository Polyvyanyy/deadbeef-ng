//! DSF's standard ID3v2.3/v2.4 TRCK/TPOS number/total fields.
use super::invalid_dsf;
use crate::{Metadata, Options};
use id3::{Tag, TagLike};
use std::io;

#[cfg(target_os = "linux")]
use {
    crate::{invalid, item_key, name},
    lofty::tag::{ItemKey, TagType},
};

const KEYS: [(&str, &str, &str); 2] =
    [("TRCK", "track", "numtracks"), ("TPOS", "disc", "numdiscs")];
#[cfg(target_os = "linux")]
const NEW_ID3: &[u8] = b"ID3\x04\0\0\0\0\0\0";
const AMBIGUOUS: &str = "unsupported or ambiguous DSF ID3 track/disc numbering";

#[cfg(target_os = "linux")]
fn field(key: &ItemKey) -> Option<(usize, bool)> {
    match key {
        ItemKey::TrackNumber => Some((0, false)),
        ItemKey::TrackTotal => Some((0, true)),
        ItemKey::DiscNumber => Some((1, false)),
        ItemKey::DiscTotal => Some((1, true)),
        _ => None,
    }
}

fn decimal(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 10
        && text.bytes().all(|b| b.is_ascii_digit())
        && text.parse::<u32>().is_ok_and(|number| number > 0)
}

fn pair(raw: Option<&str>) -> io::Result<(Option<&str>, Option<&str>)> {
    let Some(raw) = raw else {
        return Ok((None, None));
    };
    match raw.split_once('/') {
        Some((n, total)) if decimal(n) && decimal(total) => Ok((Some(n), Some(total))),
        None if decimal(raw) => Ok((Some(raw), None)),
        _ => Err(invalid_dsf(AMBIGUOUS)),
    }
}

fn text<'a>(tag: &'a Tag, id: &str) -> io::Result<Option<&'a str>> {
    tag.get(id)
        .map(|frame| frame.content().text().ok_or_else(|| invalid_dsf(AMBIGUOUS)))
        .transpose()
}

#[cfg(target_os = "linux")]
fn colliding_alias(tag: &Tag, index: usize) -> bool {
    tag.extended_texts().any(|text| {
        let key = name(&ItemKey::from_key(TagType::Id3v2, &text.description));
        field(&item_key(TagType::Id3v2, &key)).is_some_and(|(pair, _)| pair == index)
    })
}

fn syncsafe(bytes: &[u8]) -> Option<usize> {
    if bytes.iter().any(|b| b & 0x80 != 0) {
        return None;
    }
    Some(
        bytes
            .iter()
            .fold(0, |size, byte| (size << 7) | usize::from(*byte)),
    )
}

#[cfg(target_os = "linux")]
fn syncsafe_word(size: usize) -> [u8; 4] {
    [
        ((size >> 21) & 0x7f) as u8,
        ((size >> 14) & 0x7f) as u8,
        ((size >> 7) & 0x7f) as u8,
        (size & 0x7f) as u8,
    ]
}

struct Frames {
    #[cfg(target_os = "linux")]
    major: u8,
    ordinals: [Option<(usize, usize)>; 2],
    #[cfg(target_os = "linux")]
    padding: usize,
    #[cfg(target_os = "linux")]
    frame_count: usize,
    #[cfg(target_os = "linux")]
    flagged: bool,
}

impl Frames {
    // id3::Tag::read_from2 collapses repeated simple frames. Inspect the exact
    // bounded DSF tag before relying on any of its projected ordinals.
    fn plain(bytes: &[u8]) -> io::Result<Self> {
        if bytes
            .get(..6)
            .is_none_or(|h| &h[..3] != b"ID3" || !matches!(h[3], 3 | 4) || h[4..6] != [0, 0])
        {
            return Err(invalid_dsf(AMBIGUOUS));
        }
        let size = bytes
            .get(6..10)
            .and_then(syncsafe)
            .filter(|&size| bytes.len().checked_sub(10) == Some(size))
            .ok_or_else(|| invalid_dsf(AMBIGUOUS))?;
        let major = bytes[3];
        let mut ordinals = [None, None];
        let mut pos = 10;
        #[cfg(target_os = "linux")]
        let (mut frame_count, mut flagged) = (0, false);
        while pos < 10 + size {
            if bytes[pos] == 0 {
                if !bytes[pos..].iter().all(|&b| b == 0) {
                    return Err(invalid_dsf(AMBIGUOUS));
                }
                break;
            }
            let header = bytes
                .get(pos..pos + 10)
                .ok_or_else(|| invalid_dsf(AMBIGUOUS))?;
            if !header[..4]
                .iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            {
                return Err(invalid_dsf(AMBIGUOUS));
            }
            let len = if major == 3 {
                Some(u32::from_be_bytes(header[4..8].try_into().unwrap()) as usize)
            } else {
                syncsafe(&header[4..8])
            };
            let end = len
                .filter(|&length| length > 0 && length <= bytes.len() - pos - 10)
                .map(|length| pos + 10 + length)
                .ok_or_else(|| invalid_dsf(AMBIGUOUS))?;
            let flags = header[8..10] != [0, 0];
            if let Some(i) = KEYS
                .iter()
                .position(|(id, _, _)| id.as_bytes() == &header[..4])
            {
                if flags || ordinals[i].replace((pos, end)).is_some() {
                    return Err(invalid_dsf(AMBIGUOUS));
                }
            }
            #[cfg(target_os = "linux")]
            {
                flagged |= flags;
                frame_count += 1;
            }
            pos = end;
        }
        Ok(Self {
            #[cfg(target_os = "linux")]
            major,
            ordinals,
            #[cfg(target_os = "linux")]
            padding: pos,
            #[cfg(target_os = "linux")]
            frame_count,
            #[cfg(target_os = "linux")]
            flagged,
        })
    }
}

pub(super) fn project(bytes: &[u8], mut tag: Tag, options: &Options) -> Metadata {
    let Ok(frames) = Frames::plain(bytes) else {
        // Keep the pre-existing read-only view for unusual frames/tags. They
        // never qualify for an automatic ordinal change.
        return crate::id3_metadata::project(&tag, options);
    };
    let parts = std::array::from_fn::<_, 2, _>(|index| {
        frames.ordinals[index]?;
        let (id, _, _) = KEYS[index];
        let (number, total) = pair(text(&tag, id).ok()?).ok()?;
        let values = (number?.to_owned(), total.map(str::to_owned));
        tag.remove(id);
        Some(values)
    });
    let mut metadata = crate::id3_metadata::project(&tag, options);
    for ((_, number_key, total_key), value) in KEYS.into_iter().zip(parts) {
        if let Some((number, total)) = value {
            metadata.tags.insert(number_key.into(), vec![number]);
            if let Some(total) = total {
                metadata.tags.insert(total_key.into(), vec![total]);
            }
        }
    }
    metadata
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct EditPair<'a> {
    number: Option<Option<&'a str>>,
    total: Option<Option<&'a str>>,
}

#[cfg(target_os = "linux")]
#[derive(Default)]
pub(super) struct Changes<'a> {
    edits: [EditPair<'a>; 2],
    pub(super) len: usize,
}

#[cfg(target_os = "linux")]
impl<'a> Changes<'a> {
    pub(super) fn add(&mut self, key: &str, values: &'a [String]) -> io::Result<bool> {
        let Some((index, total)) = field(&item_key(TagType::Id3v2, key)) else {
            return Ok(false);
        };
        if KEYS.iter().any(|(id, _, _)| key.eq_ignore_ascii_case(id)) {
            return Err(invalid("edit DSF track/disc number and total separately"));
        }
        let value = match values {
            [] => None,
            [value] if decimal(value) => Some(value.as_str()),
            _ => {
                return Err(invalid(
                    "use one positive decimal number for DSF track/disc fields",
                ))
            }
        };
        let slot = if total {
            &mut self.edits[index].total
        } else {
            &mut self.edits[index].number
        };
        if slot.replace(value).is_some() {
            return Err(invalid("duplicate DSF track/disc edit aliases"));
        }
        self.len += 1;
        Ok(true)
    }

    pub(super) fn plan(self, bytes: &[u8], tag: &Tag) -> io::Result<Plan> {
        let frames = Frames::plain(bytes)?;
        let mut replacements = [None, None];
        for (index, edit) in self.edits.into_iter().enumerate() {
            if edit.number.is_none() && edit.total.is_none() {
                continue;
            }
            if colliding_alias(tag, index) {
                return Err(invalid_dsf(AMBIGUOUS));
            }
            let old = text(tag, KEYS[index].0)?;
            let (number, total) = pair(old)?;
            let result = match (edit.number.unwrap_or(number), edit.total.unwrap_or(total)) {
                (Some(n), Some(t)) => Some(format!("{n}/{t}")),
                (Some(n), None) => Some(n.to_owned()),
                (None, Some(_)) => {
                    return Err(invalid(
                        "a DSF total requires its track or disc number; edit both fields",
                    ))
                }
                (None, None) => None,
            };
            if result.as_deref() != old {
                replacements[index] = Some(result);
            }
        }
        Ok(Plan {
            frames,
            replacements,
        })
    }
}

#[cfg(target_os = "linux")]
pub(super) struct Plan {
    frames: Frames,
    // None: untouched; Some(None): clear; Some(Some(text)): replace/insert.
    replacements: [Option<Option<String>>; 2],
}

#[cfg(target_os = "linux")]
impl Plan {
    pub(super) fn changed(&self) -> bool {
        self.replacements.iter().any(Option::is_some)
    }

    pub(super) fn apply(self, tag: &mut Tag) -> io::Result<()> {
        // A mixed edit uses the existing general writer. Do not permit it to
        // discard physically duplicated or flagged frames on our new path.
        if self.frames.flagged || self.frames.frame_count != tag.frames().count() {
            return Err(invalid_dsf(AMBIGUOUS));
        }
        for ((id, _, _), replacement) in KEYS.into_iter().zip(self.replacements) {
            if let Some(replacement) = replacement {
                tag.remove(id);
                if let Some(value) = replacement {
                    tag.set_text(id, value);
                }
            }
        }
        Ok(())
    }

    pub(super) fn patch(self, bytes: &[u8]) -> Vec<u8> {
        let mut result = bytes[..10].to_vec();
        let mut order = [0, 1];
        order.sort_by_key(|&index| self.frames.ordinals[index].map(|(start, _)| start));
        let mut cursor = 10;
        for index in order {
            let Some((start, end)) = self.frames.ordinals[index] else {
                continue;
            };
            if let Some(replacement) = &self.replacements[index] {
                result.extend_from_slice(&bytes[cursor..start]);
                if let Some(value) = replacement {
                    self.frame(&mut result, index, value);
                }
                cursor = end;
            }
        }
        result.extend_from_slice(&bytes[cursor..self.frames.padding]);
        for index in 0..KEYS.len() {
            if self.frames.ordinals[index].is_none() {
                if let Some(Some(value)) = &self.replacements[index] {
                    self.frame(&mut result, index, value);
                }
            }
        }
        result.extend_from_slice(&bytes[self.frames.padding..]);
        let tag_size = result.len() - 10;
        result[6..10].copy_from_slice(&syncsafe_word(tag_size));
        result
    }

    fn frame(&self, out: &mut Vec<u8>, index: usize, value: &str) {
        out.extend_from_slice(KEYS[index].0.as_bytes());
        let size = 1 + value.len(); // Leading encoding byte (Latin-1/ASCII).
        out.extend_from_slice(&if self.frames.major == 3 {
            (size as u32).to_be_bytes()
        } else {
            syncsafe_word(size)
        });
        out.extend_from_slice(&[0, 0, 0]); // Frame flags and encoding.
        out.extend_from_slice(value.as_bytes());
    }
}

#[cfg(target_os = "linux")]
pub(super) fn empty_bytes() -> &'static [u8] {
    NEW_ID3
}
