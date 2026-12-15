//! Common projection for container-specific ID3 readers.
use super::{name, Artwork, Metadata, Options, TagMap, MAX_COVER_BYTES};
use id3::{frame::Content, Tag, Version};
use lofty::tag::{ItemKey, TagType};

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
