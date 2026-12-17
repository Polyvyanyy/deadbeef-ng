//! Common projection for container-specific ID3 readers.
use super::{invalid, item_key, name, Artwork, Metadata, Options, TagMap, MAX_COVER_BYTES};
use id3::{
    frame::{Content, ExtendedText, Picture, PictureType},
    Tag, TagLike, Version,
};
use lofty::tag::{ItemKey, TagType};
use std::io;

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
