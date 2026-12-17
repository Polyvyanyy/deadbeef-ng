//! Common projection for container-specific ID3 readers.
use super::{invalid, item_key, name, Artwork, Metadata, Options, TagMap, MAX_COVER_BYTES};
use id3::{
    frame::{Content, ExtendedText, Picture, PictureType},
    Tag, TagLike, Version,
};
use lofty::tag::{ItemKey, TagType};
use std::io::{self, Read};

pub(crate) fn project(tag: &Tag, options: &Options) -> Metadata {
    let mut tags = TagMap::new();
    for frame in tag.frames() {
        let (key, value) = match frame.content() {
            Content::Text(value) => {
                let id = frame.id();
                let key = if id == "TPE2" && !options.tpe2_is_album_artist {
                    "band".into()
                } else {
                    name(&ItemKey::from_key(TagType::Id3v2, id))
                };
                (key, value.as_str())
            }
            Content::ExtendedText(text) => (
                name(&ItemKey::from_key(TagType::Id3v2, &text.description)),
                text.value.as_str(),
            ),
            Content::Comment(comment) => ("comment".into(), comment.text.as_str()),
            Content::Lyrics(lyrics) => ("lyrics".into(), lyrics.text.as_str()),
            Content::SynchronisedLyrics(lyrics) => {
                if lyrics.timestamp_format == id3::frame::TimestampFormat::Ms {
                    let lrc = lrc(lyrics
                        .content
                        .iter()
                        .map(|(time, text)| (u64::from(*time), text.clone())));
                    if !lrc.is_empty() {
                        tags.entry("synchronized lyrics".into())
                            .or_default()
                            .push(lrc);
                    }
                }
                continue;
            }
            Content::Popularimeter(rating) => {
                tags.entry("rating".into())
                    .or_default()
                    .push(super::popm_to_stars(rating.rating).to_string());
                continue;
            }
            _ => continue,
        };
        let values = value
            .split_terminator('\0')
            .flat_map(|value| {
                if tag.version() == Version::Id3v23 {
                    super::id3v23_values(&key, value)
                } else {
                    vec![value]
                }
            })
            .map(str::to_owned)
            .collect::<Vec<_>>();
        tags.entry(key).or_default().extend(values);
    }
    let artwork = if options.include_artwork {
        tag.pictures()
            .filter(|p| p.data.len() <= MAX_COVER_BYTES)
            .map(|p| Artwork {
                bytes: p.data.clone(),
                mime: Some(p.mime_type.clone()),
                description: Some(p.description.clone()),
                picture_type: u8::from(p.picture_type),
            })
            .collect()
    } else {
        Vec::new()
    };
    Metadata {
        tags,
        artwork,
        ..Metadata::default()
    }
}

pub(crate) fn rewrite_tag(
    tag: &mut Tag,
    fields: &[(&str, &[String])],
    artwork: Option<&[Artwork]>,
) -> io::Result<Vec<u8>> {
    for &(key, values) in fields {
        if key.eq_ignore_ascii_case("rating") {
            tag.remove("POPM");
            if let Some(value) = values.first() {
                if values.len() != 1 {
                    return Err(invalid("rating accepts one value"));
                }
                let rating = value
                    .parse::<u8>()
                    .ok()
                    .and_then(super::stars_to_popm)
                    .ok_or_else(|| invalid("rating must be an integer from zero to five"))?;
                tag.add_frame(id3::frame::Popularimeter {
                    user: "deadbeef-rs".into(),
                    rating,
                    counter: 0,
                });
            }
            continue;
        }
        let id = item_key(TagType::Id3v2, key);
        let mapped = id
            .map_key(TagType::Id3v2, false)
            .filter(|id| id.len() == 4 && id.starts_with('T'));
        let upper = key.to_uppercase();
        if let Some(id) = mapped {
            tag.remove(id);
            if !values.is_empty() {
                tag.set_text_values(id, values.iter().cloned());
            }
        } else {
            let matching: Vec<_> = tag
                .extended_texts()
                .filter(|text| text.description.eq_ignore_ascii_case(&upper))
                .map(|text| text.description.clone())
                .collect();
            for name in matching {
                tag.remove_extended_text(Some(&name), None);
            }
            if !values.is_empty() {
                tag.add_frame(ExtendedText {
                    description: upper,
                    value: values.join("\0"),
                });
            }
        }
    }
    if let Some(art) = artwork {
        tag.remove_all_pictures();
        for picture in art {
            if picture.bytes.len() > MAX_COVER_BYTES {
                return Err(invalid("cover image exceeds size limit"));
            }
            let checked =
                lofty::picture::Picture::from_reader(&mut io::Cursor::new(&picture.bytes))
                    .map_err(super::error)?;
            let mime = checked
                .mime_type()
                .map(|kind| kind.as_str().to_owned())
                .ok_or_else(|| invalid("missing artwork MIME type"))?;
            tag.add_frame(Picture {
                mime_type: mime,
                picture_type: PictureType::Undefined(picture.picture_type),
                description: picture.description.clone().unwrap_or_default(),
                data: checked.into_data(),
            });
        }
    }
    let mut bytes = Vec::new();
    tag.write_to(
        &mut bytes,
        if tag.version() == Version::Id3v23 {
            Version::Id3v23
        } else {
            Version::Id3v24
        },
    )
    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    Ok(bytes)
}

pub(crate) fn lrc(lines: impl Iterator<Item = (u64, String)>) -> String {
    use std::fmt::Write;
    let mut output = String::new();
    for (ms, text) in lines.take(8192) {
        if output.len() > 1024 * 1024 {
            break;
        }
        let time = format!(
            "[{:02}:{:02}.{:03}]",
            ms / 60_000,
            ms / 1000 % 60,
            ms % 1000
        );
        for part in text.lines().take(128) {
            let _ = writeln!(output, "{time}{part}");
            if output.len() > 1024 * 1024 {
                break;
            }
        }
    }
    output
}

pub(crate) fn mpeg_frame_samples(
    reader: &mut (impl io::Read + io::Seek),
) -> io::Result<Option<u32>> {
    reader.rewind()?;
    let mut header = [0; 10];
    reader.read_exact(&mut header)?;
    let offset = if &header[..3] == b"ID3" && header[6..10].iter().all(|part| *part < 128) {
        let size = header[6..10]
            .iter()
            .fold(0u64, |size, part| (size << 7) + u64::from(*part));
        size + if header[3] == 4 && header[5] & 0x10 != 0 {
            20
        } else {
            10
        }
    } else {
        0
    };
    reader.seek(io::SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    reader.take(8192).read_to_end(&mut bytes)?;
    for bytes in bytes.windows(4) {
        if bytes[0] != 0xff
            || bytes[1] & 0xe0 != 0xe0
            || matches!(bytes[2] >> 4, 0 | 15)
            || bytes[2] & 0x0c == 0x0c
        {
            continue;
        }
        let version = (bytes[1] >> 3) & 3;
        let layer = (bytes[1] >> 1) & 3;
        match (version, layer) {
            (1, _) | (_, 0) => continue,
            (_, 3) => return Ok(Some(384)),
            (_, 2) | (3, 1) => return Ok(Some(1152)),
            (_, 1) => return Ok(Some(576)),
            _ => (),
        }
    }
    Ok(None)
}
