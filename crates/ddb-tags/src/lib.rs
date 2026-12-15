#![forbid(unsafe_code)]

use ddb_plugin_api::{Media, MetadataProvider, TagMap, TrackKey};
use lofty::{
    config::{ParseOptions, WriteOptions},
    file::{AudioFile, TaggedFile, TaggedFileExt},
    picture::{Picture, PictureType},
    probe::Probe,
    tag::{ItemKey, ItemValue, Tag, TagExt, TagItem, TagType},
};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read, Seek, Write},
    path::Path,
};

const MAX_COVER_BYTES: usize = 64 * 1024 * 1024;
fn error(e: lofty::error::LoftyError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e)
}
fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Artwork {
    pub bytes: Vec<u8>,
    pub mime: Option<String>,
    pub description: Option<String>,
    pub picture_type: u8,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Metadata {
    pub tags: TagMap,
    pub artwork: Vec<Artwork>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u8>,
    pub duration_millis: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TagSource {
    Id3v2,
    Id3v1,
    Ape,
    Vorbis,
    Mp4,
    Riff,
    Aiff,
}

impl From<TagSource> for TagType {
    fn from(source: TagSource) -> Self {
        match source {
            TagSource::Id3v2 => Self::Id3v2,
            TagSource::Id3v1 => Self::Id3v1,
            TagSource::Ape => Self::Ape,
            TagSource::Vorbis => Self::VorbisComments,
            TagSource::Mp4 => Self::Mp4Ilst,
            TagSource::Riff => Self::RiffInfo,
            TagSource::Aiff => Self::AiffText,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Options {
    pub priority: Vec<TagSource>,
    pub first_tag_only: bool,
    pub include_artwork: bool,
    pub tpe2_is_album_artist: bool,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            priority: vec![TagSource::Id3v2, TagSource::Ape, TagSource::Id3v1],
            first_tag_only: false,
            include_artwork: false,
            tpe2_is_album_artist: true,
        }
    }
}

fn name(key: &ItemKey) -> String {
    match key {
        ItemKey::TrackNumber => "track".into(),
        ItemKey::TrackTotal => "numtracks".into(),
        ItemKey::DiscNumber => "disc".into(),
        ItemKey::DiscTotal => "numdiscs".into(),
        ItemKey::AlbumArtist => "album artist".into(),
        ItemKey::AlbumTitle => "album".into(),
        ItemKey::TrackTitle => "title".into(),
        ItemKey::TrackArtist => "artist".into(),
        ItemKey::Unknown(key) => key.to_lowercase(),
        key => key
            .map_key(TagType::VorbisComments, false)
            .map_or_else(|| format!("{key:?}").to_lowercase(), str::to_lowercase),
    }
}

fn item_key(tag_type: TagType, key: &str) -> ItemKey {
    match key {
        "track" | "track number" => ItemKey::TrackNumber,
        "numtracks" | "totaltracks" => ItemKey::TrackTotal,
        "disc" | "disc number" => ItemKey::DiscNumber,
        "numdiscs" | "totaldiscs" => ItemKey::DiscTotal,
        "album artist" | "albumartist" => ItemKey::AlbumArtist,
        _ => {
            let mut result = ItemKey::from_key(TagType::VorbisComments, &key.to_uppercase());
            if matches!(result, ItemKey::Unknown(_)) {
                result = ItemKey::from_key(tag_type, key);
            }
            result
        }
    }
}

fn parse<R: Read + Seek>(source: R, options: &Options) -> io::Result<TaggedFile> {
    let opts = ParseOptions::new().read_cover_art(options.include_artwork);
    Probe::new(source)
        .options(opts)
        .guess_file_type()?
        .read()
        .map_err(error)
}

fn metadata(parsed: &TaggedFile, options: &Options) -> Metadata {
    let mut tags = TagMap::new();
    let mut artwork = Vec::new();
    let mut sources: Vec<_> = parsed.tags().iter().collect();
    let valid_priority = matches!(parsed.file_type(), lofty::file::FileType::Mpeg);
    sources.sort_by_key(|tag| {
        if valid_priority {
            options
                .priority
                .iter()
                .position(|kind| TagType::from(*kind) == tag.tag_type())
                .unwrap_or(options.priority.len())
        } else {
            usize::from(tag.tag_type() != parsed.primary_tag_type())
        }
    });
    for tag in sources.into_iter().take(if options.first_tag_only {
        1
    } else {
        usize::MAX
    }) {
        let mut fields = TagMap::new();
        for item in tag.items() {
            if let Some(value) = item.value().text().or_else(|| item.value().locator()) {
                let mut key = name(item.key());
                if tag.tag_type() == TagType::Id3v2
                    && !options.tpe2_is_album_artist
                    && item.key() == &ItemKey::AlbumArtist
                {
                    key = "band".into();
                }
                let values = fields.entry(key).or_default();
                for value in value.split_terminator('\0') {
                    if !values.iter().any(|old| old == value) {
                        values.push(value.to_owned());
                    }
                }
            }
        }
        for (key, value) in fields {
            tags.entry(key).or_insert(value);
        }
        for picture in tag
            .pictures()
            .iter()
            .filter(|p| options.include_artwork && p.data().len() <= MAX_COVER_BYTES)
        {
            if !artwork
                .iter()
                .any(|previous: &Artwork| previous.bytes == picture.data())
            {
                artwork.push(Artwork {
                    bytes: picture.data().to_vec(),
                    mime: picture.mime_type().map(|m| m.as_str().to_owned()),
                    description: picture.description().map(str::to_owned),
                    picture_type: picture.pic_type().as_u8(),
                });
            }
        }
    }
    let p = parsed.properties();
    Metadata {
        tags,
        artwork,
        sample_rate: p.sample_rate(),
        channels: p.channels(),
        duration_millis: p.duration().as_millis().min(u128::from(u64::MAX)) as u64,
    }
}

pub fn read<R: Read + Seek>(source: R, options: &Options) -> io::Result<Metadata> {
    let parsed = parse(source, options)?;
    Ok(metadata(&parsed, options))
}

pub fn read_path(path: &Path, options: &Options) -> io::Result<Metadata> {
    read(fs::File::open(path)?, options)
}

#[derive(Default)]
pub struct Provider {
    pub options: Options,
}
impl MetadataProvider for Provider {
    fn read_tags(&self, _key: &TrackKey, source: Box<dyn Media>) -> io::Result<TagMap> {
        if !source.is_seekable() {
            return Ok(TagMap::new());
        }
        read(source, &self.options).map(|m| m.tags)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Edit {
    /// Empty lists remove the field; fields absent from the map remain unmodified.
    pub tags: TagMap,
    pub artwork: Option<Vec<Artwork>>,
    pub target: Option<TagSource>,
}

pub fn write_path(path: &Path, edit: &Edit) -> io::Result<()> {
    let path = fs::canonicalize(path)?;
    let file = fs::File::open(&path)?;
    let original = file.metadata()?;
    if !original.is_file() || original.permissions().readonly() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "not a writable regular media file",
        ));
    }
    let mut parsed = parse(
        file,
        &Options {
            include_artwork: true,
            ..Default::default()
        },
    )?;
    let format = edit
        .target
        .map_or_else(|| parsed.primary_tag_type(), TagType::from);
    if !parsed.supports_tag_type(format) {
        return Err(invalid("tag format is not supported by this file"));
    }
    if parsed.tag(format).is_none() {
        parsed.insert_tag(Tag::new(format));
    }
    let tag = parsed
        .tag_mut(format)
        .ok_or_else(|| invalid("cannot create tag"))?;
    for (canonical, values) in &edit.tags {
        let key = item_key(format, canonical);
        if key.map_key(format, true).is_none() {
            return Err(invalid("field is not writable in selected tag format"));
        }
        tag.remove_key(&key);
        for value in values {
            if value.contains('\0') {
                return Err(invalid("tag values must not contain NUL"));
            }
            let item = TagItem::new(key.clone(), ItemValue::Text(value.to_owned()));
            if matches!(key, ItemKey::Unknown(_)) {
                if matches!(
                    format,
                    TagType::Id3v1 | TagType::RiffInfo | TagType::AiffText
                ) {
                    return Err(invalid("arbitrary tag keys unsupported by selected format"));
                }
                tag.push_unchecked(item);
            } else if !tag.push(item) {
                return Err(invalid("field is not writable in selected tag format"));
            }
        }
    }
    if let Some(artwork) = &edit.artwork {
        if !matches!(
            format,
            TagType::Ape | TagType::Id3v2 | TagType::Mp4Ilst | TagType::VorbisComments
        ) {
            return Err(invalid("selected tag format cannot contain artwork"));
        }
        while !tag.pictures().is_empty() {
            tag.remove_picture(0);
        }
        for source in artwork {
            if source.bytes.len() > MAX_COVER_BYTES {
                return Err(invalid("cover image exceeds size limit"));
            }
            let mut picture =
                Picture::from_reader(&mut io::Cursor::new(&source.bytes)).map_err(error)?;
            picture.set_pic_type(PictureType::from_u8(source.picture_type));
            picture.set_description(source.description.clone());
            tag.push_picture(picture);
        }
    }
    let mut temp = tempfile::NamedTempFile::new_in(
        path.parent()
            .ok_or_else(|| invalid("missing media directory"))?,
    )?;
    io::copy(&mut fs::File::open(&path)?, &mut temp)?;
    temp.as_file_mut().rewind()?;
    tag.save_to(temp.as_file_mut(), WriteOptions::default())
        .map_err(error)?;
    temp.flush()?;
    temp.as_file().set_permissions(original.permissions())?;
    temp.as_file().sync_all()?;
    let current = fs::metadata(&path)?;
    if current.len() != original.len() || current.modified()? != original.modified()? {
        return Err(io::Error::other("media file changed during tag update"));
    }
    temp.persist(path)?;
    Ok(())
}

pub fn overlay(tags: &mut TagMap, patch: &TagMap) {
    for (field, value) in patch {
        if value.is_empty() {
            tags.remove(field);
        } else {
            tags.insert(field.clone(), value.clone());
        }
    }
}

pub fn guess_tags(path: &Path, template: &str) -> io::Result<TagMap> {
    let path = path.with_extension("");
    let path = path
        .to_str()
        .ok_or_else(|| invalid("tag guessing requires a UTF-8 path"))?;
    let mut fields = BTreeMap::new();
    let mut matcher = String::from("(?:^|/)");
    let mut fragments = template.split('%');
    if let Some(literal) = fragments.next() {
        matcher.push_str(&regex::escape(literal));
    }
    while let Some(field) = fragments.next() {
        let literal = fragments
            .next()
            .ok_or_else(|| invalid("unclosed filename tag field"))?;
        if field.is_empty() {
            return Err(invalid("empty filename tag field"));
        }
        let n = fields.len();
        fields.insert(n, field.to_lowercase());
        matcher.push_str("([^/]+?)");
        matcher.push_str(&regex::escape(literal));
    }
    matcher.push('$');
    let pattern = regex::Regex::new(&matcher).map_err(io::Error::other)?;
    let captures = pattern
        .captures(path)
        .ok_or_else(|| invalid("file path does not match the tag pattern"))?;
    Ok(fields
        .into_iter()
        .filter_map(|(n, field)| {
            captures
                .get(n + 1)
                .map(|value| (field, vec![value.as_str().to_owned()]))
        })
        .collect())
}

pub fn popm_to_stars(rating: u8) -> u8 {
    match rating {
        0 => 0,
        1..=63 => 1,
        64..=127 => 2,
        128..=195 => 3,
        196..=254 => 4,
        255 => 5,
    }
}
pub fn stars_to_popm(stars: u8) -> Option<u8> {
    [0, 63, 127, 195, 254, 255].get(usize::from(stars)).copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn wav() -> Vec<u8> {
        let mut wav = b"RIFF\x28\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x44\xac\0\0\x88\x58\x01\0\x02\0\x10\0data\x04\0\0\0".to_vec();
        wav.extend([0, 0, 1, 0]);
        wav
    }
    #[test]
    fn riff_round_trip_and_unrelated_patch_survives() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("music.wav");
        fs::write(&path, wav()).unwrap();
        write_path(
            &path,
            &Edit {
                target: Some(TagSource::Riff),
                tags: TagMap::from([("artist".into(), vec!["Artist".into()])]),
                artwork: None,
            },
        )
        .unwrap();
        write_path(
            &path,
            &Edit {
                target: Some(TagSource::Riff),
                tags: TagMap::from([("title".into(), vec!["Title".into()])]),
                artwork: None,
            },
        )
        .unwrap();
        let found = read_path(&path, &Options::default()).unwrap();
        assert_eq!(found.tags["artist"], ["Artist"]);
        assert_eq!(found.tags["title"], ["Title"]);
        assert_eq!(found.sample_rate, Some(44100));
    }
    #[test]
    fn guess_tags_and_popm_roundtrip() {
        let tags = guess_tags(
            Path::new("/music/Release/Artist - Song.flac"),
            "%album%/%artist% - %title%",
        )
        .unwrap();
        assert_eq!(tags["album"], ["Release"]);
        assert_eq!(tags["title"], ["Song"]);
        for star in 0..=5 {
            assert_eq!(popm_to_stars(stars_to_popm(star).unwrap()), star);
        }
    }
}
