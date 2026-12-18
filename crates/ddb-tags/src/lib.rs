#![forbid(unsafe_code)]

mod artwork_read;
pub use artwork_read::read_artwork_path;
mod dff;
mod dsf;
#[cfg(target_os = "linux")]
mod flac_blocks;
mod flac_comments;
#[cfg(target_os = "linux")]
pub mod flac_replaygain;
#[cfg(target_os = "linux")]
pub mod front_cover;
#[cfg(target_os = "linux")]
mod guarded_audio;
mod id3_metadata;
#[cfg(target_os = "linux")]
pub mod local_move;
mod native_header;
#[cfg(target_os = "linux")]
pub mod reviewed_tags;
mod rf64;
mod selection;
mod wave_info;

pub use native_header::{inspect_native_audio_header, NativeAudioHeader};
pub use selection::{
    common_values, write_local_track, write_local_track_with_alias_scope, FieldValues,
};

use ddb_plugin_api::{Media, MetadataProvider, TagMap, TrackKey};
use lofty::{
    config::{ParseOptions, WriteOptions},
    file::{AudioFile, TaggedFile, TaggedFileExt},
    mp4::{Atom, AtomData, AtomIdent, Ilst, Mp4File},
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

const MP4_COVER_MEAN: &str = "org.deadbeef-ng";
const MP4_COVER_NAME: &str = "cover-types";
const MP4_COVER_FIELD: &str = "----:org.deadbeef-ng:cover-types";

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
        ItemKey::TrackTitleSortOrder => "titlesort".into(),
        ItemKey::TrackArtistSortOrder => "artistsort".into(),
        ItemKey::AlbumTitleSortOrder => "albumsort".into(),
        ItemKey::AlbumArtistSortOrder => "albumartistsort".into(),
        ItemKey::EncodedBy | ItemKey::EncoderSoftware => "encoder".into(),
        ItemKey::Popularimeter => "rating".into(),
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
        "titlesort" | "sort_title" => ItemKey::TrackTitleSortOrder,
        "artistsort" | "sort_artist" => ItemKey::TrackArtistSortOrder,
        "albumsort" | "sort_album" => ItemKey::AlbumTitleSortOrder,
        "albumartistsort" | "sort_album_artist" => ItemKey::AlbumArtistSortOrder,
        "encoder" | "tenc" => match tag_type {
            TagType::VorbisComments | TagType::Mp4Ilst | TagType::RiffInfo => {
                ItemKey::EncoderSoftware
            }
            _ => ItemKey::EncodedBy,
        },
        "rating" | "rate" | "popm" => ItemKey::Popularimeter,
        _ => {
            let mut result = ItemKey::from_key(TagType::VorbisComments, &key.to_uppercase());
            if matches!(result, ItemKey::Unknown(_)) {
                result = ItemKey::from_key(tag_type, key);
            }
            result
        }
    }
}

fn parse<R: Read + Seek>(mut source: R, options: &Options) -> io::Result<TaggedFile> {
    // The generic probe can mistake RF64's 32-bit size sentinel for MPEG
    // sync and scan the entire audio payload. The decoder handles RF64 but
    // that does not imply support for reading or writing its metadata.
    let mut header = [0; 12];
    match source.read_exact(&mut header) {
        Ok(()) if &header[..4] == b"RF64" && &header[8..] == b"WAVE" => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "RF64 metadata is not supported",
            ));
        }
        Ok(()) if &header[..4] == b"FRM8" => {
            let mut form = [0; 4];
            source.read_exact(&mut form)?;
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                if &form == b"DSD " {
                    "DSDIFF metadata writing is not supported"
                } else {
                    "unsupported FRM8 form"
                },
            ));
        }
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => (),
        Err(error) => return Err(error),
    }
    source.rewind()?;
    let opts = ParseOptions::new().read_cover_art(options.include_artwork);
    Probe::new(source)
        .options(opts)
        .guess_file_type()?
        .read()
        .map_err(error)
}

fn id3v23_values<'a>(key: &str, value: &'a str) -> Vec<&'a str> {
    if !matches!(
        key,
        "artist" | "artists" | "album artist" | "composer" | "genre" | "lyricist"
    ) {
        return vec![value];
    }
    let mut at = 0;
    let mut values = Vec::new();
    for (offset, separator) in value.match_indices(" / ") {
        let after = offset + separator.len();
        if value[at..offset].trim().is_empty() || value[after..].trim().is_empty() {
            continue;
        }
        values.push(&value[at..offset]);
        at = after;
    }
    values.push(&value[at..]);
    values
}

fn metadata(
    parsed: &TaggedFile,
    options: &Options,
    id3v23: bool,
    mpeg_samples: Option<u32>,
) -> Metadata {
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
    for tag in sources
        .into_iter()
        .take(if valid_priority && options.first_tag_only {
            1
        } else {
            usize::MAX
        })
    {
        let mut fields = TagMap::new();
        for item in tag.items() {
            if tag.tag_type() == TagType::Id3v2
                && matches!(item.key(), ItemKey::Unknown(key) if key.eq_ignore_ascii_case("SYLT"))
            {
                if let Some(raw) = item
                    .value()
                    .binary()
                    .filter(|data| data.len() <= 1024 * 1024)
                {
                    use lofty::id3::v2::{FrameFlags, SynchronizedTextFrame, TimestampFormat};
                    if let Ok(frame) = SynchronizedTextFrame::parse(raw, FrameFlags::default()) {
                        let lines = match frame.timestamp_format {
                            TimestampFormat::MS => Some(id3_metadata::lrc(
                                frame
                                    .content
                                    .into_iter()
                                    .map(|(time, text)| (u64::from(time), text)),
                            )),
                            TimestampFormat::MPEG => mpeg_samples
                                .zip(parsed.properties().sample_rate())
                                .and_then(|(samples, rate)| {
                                    (rate > 0).then(|| {
                                        id3_metadata::lrc(frame.content.into_iter().map(
                                            |(time, text)| {
                                                (
                                                    u64::from(time) * u64::from(samples) * 1000
                                                        / u64::from(rate),
                                                    text,
                                                )
                                            },
                                        ))
                                    })
                                }),
                        };
                        if let Some(lines) = lines.filter(|lines| !lines.is_empty()) {
                            fields
                                .entry("synchronized lyrics".into())
                                .or_insert_with(|| vec![lines]);
                        }
                    }
                }
                continue;
            }
            if item.key() == &ItemKey::Popularimeter {
                let stars = if tag.tag_type() == TagType::Id3v2 {
                    item.value().binary().and_then(|raw| {
                        raw.iter()
                            .position(|byte| *byte == 0)
                            .and_then(|index| raw.get(index + 1).copied())
                            .map(popm_to_stars)
                    })
                } else {
                    item.value().text().and_then(|number| {
                        let rating = number.trim().parse::<f64>().ok()?;
                        if !rating.is_finite() || !(0.0..=100.0).contains(&rating) {
                            return None;
                        }
                        Some(if rating <= 5.0 {
                            rating.round()
                        } else {
                            (rating / 20.0).round()
                        } as u8)
                    })
                };
                if let Some(stars) = stars {
                    fields
                        .entry("rating".into())
                        .or_insert_with(|| vec![stars.to_string()]);
                }
                continue;
            }
            if let Some(value) = item.value().text().or_else(|| item.value().locator()) {
                let mut key = name(item.key());
                if key == MP4_COVER_FIELD {
                    continue;
                }
                if tag.tag_type() == TagType::Id3v2
                    && !options.tpe2_is_album_artist
                    && item.key() == &ItemKey::AlbumArtist
                {
                    key = "band".into();
                }
                let canonical = key.clone();
                let values = fields.entry(key).or_default();
                for value in value.split_terminator('\0') {
                    let parts = if id3v23 && tag.tag_type() == TagType::Id3v2 {
                        id3v23_values(&canonical, value)
                    } else {
                        vec![value]
                    };
                    for part in parts {
                        if !values.iter().any(|old| old == part) {
                            values.push(part.to_owned());
                        }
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
            if !artwork.iter().any(|previous: &Artwork| {
                previous.picture_type == picture.pic_type().as_u8()
                    && previous.bytes == picture.data()
            }) {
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

pub fn read<R: Read + Seek>(mut source: R, options: &Options) -> io::Result<Metadata> {
    if let Some(tagged) = dsf::read(&mut source, options)? {
        return Ok(tagged);
    }
    let mut prefix = [0; 4];
    let id3v23 = match source.read_exact(&mut prefix) {
        Ok(()) if &prefix == b"FRM8" => return dff::read(&mut source, options),
        Ok(()) => &prefix == b"ID3\x03",
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => false,
        Err(error) => return Err(error),
    };
    source.rewind()?;
    if let Some(tagged) = rf64::read(&mut source, options)? {
        return Ok(tagged);
    }
    source.rewind()?;
    let parsed = parse(&mut source, options)?;
    let has_mpeg_timestamps = parsed.tag(TagType::Id3v2).is_some_and(|tag| {
        tag.items().any(|item| {
            matches!(item.key(), ItemKey::Unknown(key) if key.eq_ignore_ascii_case("SYLT"))
                && item.value().binary().and_then(|bytes| bytes.get(4)) == Some(&1)
        })
    });
    let mpeg_samples = if parsed.file_type() == lofty::file::FileType::Mpeg && has_mpeg_timestamps {
        id3_metadata::mpeg_frame_samples(&mut source).ok().flatten()
    } else {
        None
    };
    let mut result = metadata(&parsed, options, id3v23, mpeg_samples);
    if parsed.file_type() == lofty::file::FileType::Mp4 {
        source.rewind()?;
        let file = Mp4File::read_from(
            &mut source,
            ParseOptions::new()
                .read_properties(false)
                .read_cover_art(options.include_artwork),
        )
        .map_err(error)?;
        if let Some(native) = file.ilst() {
            let rate = AtomIdent::Fourcc(*b"rate");
            if let Some(stars) = native
                .get(&rate)
                .and_then(|atom| atom.data().next())
                .and_then(|value| match value {
                    AtomData::SignedInteger(rate) => normalize_rating(f64::from(*rate)),
                    _ => None,
                })
            {
                result.tags.insert("rating".into(), vec![stars.to_string()]);
            }
            if options.include_artwork {
                let kinds = native
                    .get(&mp4_cover_key())
                    .and_then(|atom| atom.data().next())
                    .and_then(|data| match data {
                        AtomData::UTF8(text) | AtomData::UTF16(text) => Some(text),
                        _ => None,
                    })
                    .map(|text| {
                        text.split(',')
                            .filter_map(|number| number.parse::<u8>().ok())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                result.artwork = native
                    .pictures()
                    .into_iter()
                    .flatten()
                    .enumerate()
                    .filter(|(_, picture)| picture.data().len() <= MAX_COVER_BYTES)
                    .map(|(index, picture)| Artwork {
                        bytes: picture.data().to_vec(),
                        mime: picture.mime_type().map(|mime| mime.as_str().to_owned()),
                        description: None,
                        picture_type: kinds.get(index).copied().unwrap_or(if index == 0 {
                            3
                        } else {
                            0
                        }),
                    })
                    .collect();
            }
        }
    }
    Ok(result)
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

fn apply_tags(tag: &mut Tag, edits: &TagMap) -> io::Result<()> {
    let format = tag.tag_type();
    for (canonical, values) in edits {
        let canonical = canonical.to_lowercase();
        let mut key = item_key(format, &canonical);
        if let ItemKey::Unknown(raw) = &mut key {
            if format == TagType::VorbisComments {
                *raw = raw.to_uppercase();
            }
        }
        if key.map_key(format, true).is_none() {
            return Err(invalid("field is not writable in selected tag format"));
        }
        let normalized = name(&key);
        // Vorbis and APE keys are case-insensitive, including keys unknown to
        // the portable table. Replace aliases rather than storing a second field.
        tag.retain(|item| {
            item.key() != &key && !name(item.key()).eq_ignore_ascii_case(&normalized)
        });
        for value in values {
            if value.contains('\0') {
                return Err(invalid("tag values must not contain NUL"));
            }
            let value = if key == ItemKey::Popularimeter {
                let stars = value
                    .parse::<u8>()
                    .ok()
                    .filter(|stars| *stars <= 5)
                    .ok_or_else(|| invalid("rating must be an integer from zero to five"))?;
                if format == TagType::Id3v2 {
                    let mut data = b"deadbeef-ng\0".to_vec();
                    data.push(stars_to_popm(stars).unwrap_or_default());
                    data.extend_from_slice(&0u32.to_be_bytes());
                    ItemValue::Binary(data)
                } else {
                    ItemValue::Text(stars.to_string())
                }
            } else {
                ItemValue::Text(value.to_owned())
            };
            let item = TagItem::new(key.clone(), value);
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
    Ok(())
}
pub fn write_path(path: &Path, edit: &Edit) -> io::Result<()> {
    write_path_with_alias_scope(path, edit, false)
}

fn write_path_with_alias_scope(input: &Path, edit: &Edit, includes_alias: bool) -> io::Result<()> {
    let path = fs::canonicalize(input)?;
    if !fs::metadata(&path)?.is_file() {
        return Err(invalid("not a regular media file"));
    }
    let mut file = fs::File::open(&path)?;
    let original = file.metadata()?;
    if !original.is_file() {
        return Err(invalid("not a regular media file"));
    }
    // Classify by the descriptor, not the path suffix. Preserve the raw
    // path for the DSF writer; canonicalization is only for the read probe.
    if dsf::has_magic(&mut file)? {
        if includes_alias {
            return Err(invalid(
                "DSF tag editing requires a direct local path, not an alias",
            ));
        }
        return dsf::write(input, &original, edit);
    }
    if original.permissions().readonly() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "not a writable regular media file",
        ));
    }
    let Some(patch) = plan_tag_patch(&mut file, original.len(), edit)? else {
        return Ok(());
    };
    let mut temp = tag_temp(&path)?;
    patch.write(&mut file, temp.as_file_mut())?;
    publish_tag(&path, &original, temp)
}

enum TagPatch {
    Wave(wave_info::Patch),
    Rf64(rf64::Patch),
    Generic(Tag, bool),
    Mp4(Ilst),
}

impl TagPatch {
    fn write(self, file: &mut fs::File, staged: &mut fs::File) -> io::Result<()> {
        match self {
            Self::Wave(patch) => patch.write(file, staged),
            Self::Rf64(patch) => patch.write(file, staged),
            Self::Mp4(tag) => {
                file.rewind()?;
                io::copy(file, staged)?;
                staged.rewind()?;
                tag.save_to(staged, WriteOptions::default()).map_err(error)
            }
            Self::Generic(tag, id3v23) => {
                file.rewind()?;
                io::copy(file, staged)?;
                staged.rewind()?;
                tag.save_to(staged, WriteOptions::default().use_id3v23(id3v23))
                    .map_err(error)
            }
        }
    }
}

fn plan_tag_patch(
    file: &mut fs::File,
    physical_len: u64,
    edit: &Edit,
) -> io::Result<Option<TagPatch>> {
    if let Some(patch) = rf64::prepare(file, edit)? {
        return Ok(Some(TagPatch::Rf64(patch)));
    }
    match wave_info::plan(file, physical_len, edit)? {
        wave_info::Plan::Other => (),
        wave_info::Plan::Unchanged => return Ok(None),
        wave_info::Plan::Replace(patch) => return Ok(Some(TagPatch::Wave(patch))),
    }
    file.rewind()?;
    let mut prefix = [0; 4];
    let id3v23 = file.read_exact(&mut prefix).is_ok() && &prefix == b"ID3\x03";
    file.rewind()?;
    let mut parsed = parse(
        &mut *file,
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
    if format == TagType::Mp4Ilst {
        file.rewind()?;
        let mut native = Mp4File::read_from(file, ParseOptions::new().read_properties(false))
            .map_err(error)?
            .remove_ilst()
            .unwrap_or_default();
        let originals = native
            .pictures()
            .into_iter()
            .flatten()
            .cloned()
            .collect::<Vec<_>>();
        native.remove_pictures();
        let mut tag: Tag = native.into();
        apply_tags(&mut tag, &edit.tags)?;
        let mut native: Ilst = tag.into();
        if let Some(artwork) = &edit.artwork {
            let kinds = artwork
                .iter()
                .map(|picture| picture.picture_type.to_string())
                .collect::<Vec<_>>()
                .join(",");
            let _ = native.remove(&mp4_cover_key());
            if !artwork.is_empty() {
                native.insert(Atom::new(mp4_cover_key(), AtomData::UTF8(kinds)));
            }
            for source in artwork {
                native.insert_picture(decode_picture(source)?);
            }
        } else {
            for picture in originals {
                native.insert_picture(picture);
            }
        }
        if let Some((_, values)) = edit
            .tags
            .iter()
            .find(|(key, _)| matches!(key.as_str(), "rating" | "rate" | "popm"))
        {
            let rating = AtomIdent::Fourcc(*b"rate");
            let _ = native.remove(&rating);
            if let Some(value) = values.first() {
                let stars = value
                    .parse::<i32>()
                    .map_err(|_| invalid("invalid rating"))?;
                native.insert(Atom::new(rating, AtomData::SignedInteger(stars)));
            }
        }
        return Ok(Some(TagPatch::Mp4(native)));
    }
    if parsed.tag(format).is_none() {
        parsed.insert_tag(Tag::new(format));
    }
    let flac_vorbis =
        parsed.file_type() == lofty::file::FileType::Flac && format == TagType::VorbisComments;
    let tag = parsed
        .tag_mut(format)
        .ok_or_else(|| invalid("cannot create tag"))?;
    if flac_vorbis {
        flac_comments::remove_projected_vendor(file, tag)?;
    }
    apply_tags(tag, &edit.tags)?;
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
            tag.push_picture(decode_picture(source)?);
        }
    }
    let tag = parsed
        .remove(format)
        .ok_or_else(|| invalid("cannot take edited tag"))?;
    Ok(Some(TagPatch::Generic(tag, id3v23)))
}

fn normalize_rating(rating: f64) -> Option<u8> {
    if !rating.is_finite() || !(0.0..=100.0).contains(&rating) {
        return None;
    }
    Some(if rating <= 5.0 {
        rating.round()
    } else {
        (rating / 20.0).round()
    } as u8)
}

fn mp4_cover_key() -> AtomIdent<'static> {
    AtomIdent::Freeform {
        mean: std::borrow::Cow::Borrowed(MP4_COVER_MEAN),
        name: std::borrow::Cow::Borrowed(MP4_COVER_NAME),
    }
}

fn decode_picture(source: &Artwork) -> io::Result<Picture> {
    if source.bytes.len() > MAX_COVER_BYTES {
        return Err(invalid("cover image exceeds size limit"));
    }
    let mut picture = Picture::from_reader(&mut io::Cursor::new(&source.bytes)).map_err(error)?;
    picture.set_pic_type(PictureType::from_u8(source.picture_type));
    picture.set_description(source.description.clone());
    Ok(picture)
}

fn tag_temp(path: &Path) -> io::Result<tempfile::NamedTempFile> {
    tempfile::NamedTempFile::new_in(
        path.parent()
            .ok_or_else(|| invalid("missing media directory"))?,
    )
}

fn publish_tag(
    path: &Path,
    original: &fs::Metadata,
    mut temp: tempfile::NamedTempFile,
) -> io::Result<()> {
    temp.flush()?;
    temp.as_file().set_permissions(original.permissions())?;
    temp.as_file().sync_all()?;
    let current = fs::symlink_metadata(path)?;
    if !current.is_file()
        || current.len() != original.len()
        || current.modified()? != original.modified()?
    {
        return Err(io::Error::other("media file changed during tag update"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (
            current.dev(),
            current.ino(),
            current.ctime(),
            current.ctime_nsec(),
        ) != (
            original.dev(),
            original.ino(),
            original.ctime(),
            original.ctime_nsec(),
        ) {
            return Err(io::Error::other("media file changed during tag update"));
        }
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
    if template.len() > 1024 || template.chars().any(char::is_control) {
        return Err(invalid(
            "filename tag pattern must be a single line of at most 1024 bytes",
        ));
    }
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
        let mut field = field.trim().to_lowercase();
        if field == "tracknumber" {
            field = "track".to_owned();
        }
        if field.is_empty() || field.contains('/') || fields.values().any(|seen| seen == &field) {
            return Err(invalid("empty, repeated or invalid filename tag field"));
        }
        if literal.is_empty() && fragments.clone().next().is_some() {
            return Err(invalid("adjacent filename fields need a literal separator"));
        }
        let n = fields.len();
        fields.insert(n, field);
        matcher.push_str("([^/]+?)");
        matcher.push_str(&regex::escape(literal));
    }
    if fields.is_empty() {
        return Err(invalid("filename template contains no tag fields"));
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
    fn sparse_rf64_tag_probe_stops_at_the_container_header() -> io::Result<()> {
        use std::io::SeekFrom;

        struct Bounded<'a> {
            file: fs::File,
            bytes: &'a mut usize,
        }
        impl Read for Bounded<'_> {
            fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
                let limit = data.len().min(96 - *self.bytes);
                if limit == 0 {
                    return Err(io::Error::other("RF64 header read budget exhausted"));
                }
                let n = self.file.read(&mut data[..limit])?;
                *self.bytes += n;
                Ok(n)
            }
        }
        impl Seek for Bounded<'_> {
            fn seek(&mut self, offset: SeekFrom) -> io::Result<u64> {
                self.file.seek(offset)
            }
        }

        let frames = 600_000_000_u64;
        let data_bytes = frames * 8;
        let file_bytes = data_bytes + 80;
        let mut file = tempfile::tempfile()?;
        file.write_all(b"RF64\xff\xff\xff\xffWAVEds64")?;
        file.write_all(&28_u32.to_le_bytes())?;
        for value in [file_bytes - 8, data_bytes, frames] {
            file.write_all(&value.to_le_bytes())?;
        }
        file.write_all(&0_u32.to_le_bytes())?;
        file.write_all(b"fmt \x10\0\0\0\x01\0\x02\0")?;
        file.write_all(&192_000_u32.to_le_bytes())?;
        file.write_all(&(192_000_u32 * 8).to_le_bytes())?;
        file.write_all(b"\x08\0\x20\0data\xff\xff\xff\xff")?;
        assert_eq!(file.stream_position()?, 80);
        file.set_len(file_bytes)?;

        let mut bytes = 0;
        let error = read(
            Bounded {
                file,
                bytes: &mut bytes,
            },
            &Options::default(),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(error.to_string().contains("RF64"));
        assert!(bytes <= 80);
        Ok(())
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
    fn selection_summary_keeps_order_and_distinguishes_missing_fields() {
        let artists = vec!["A".into(), "B".into(), "A".into()];
        let a = TagMap::from([
            ("artist".into(), artists.clone()),
            ("credits".into(), vec!["A".into(), "B".into()]),
            ("album".into(), vec!["Collection".into()]),
            ("comment".into(), vec![]),
            ("title".into(), vec!["".into()]),
        ]);
        let b = TagMap::from([
            ("artist".into(), artists.clone()),
            ("credits".into(), vec!["B".into(), "A".into()]),
            ("genre".into(), vec!["Jazz".into()]),
            ("comment".into(), vec![]),
            ("title".into(), vec!["".into()]),
        ]);
        let fields = common_values([&a, &b]);
        assert_eq!(fields["artist"], FieldValues::Common(artists));
        assert_eq!(fields["credits"], FieldValues::Mixed);
        assert_eq!(fields["album"], FieldValues::Mixed);
        assert_eq!(fields["genre"], FieldValues::Mixed);
        assert_eq!(fields["title"], FieldValues::Common(vec!["".into()]));
        assert_eq!(
            fields.get("comment").cloned().unwrap_or_default(),
            FieldValues::Absent
        );
        assert!(common_values([]).is_empty());
    }

    fn wav_data(bytes: &[u8]) -> &[u8] {
        let mut chunks = &bytes[12..];
        while !chunks.is_empty() {
            let length = u32::from_le_bytes(chunks[4..8].try_into().unwrap()) as usize;
            if &chunks[..4] == b"data" {
                return &chunks[8..8 + length];
            }
            chunks = &chunks[8 + length + length % 2..];
        }
        panic!("WAV data chunk missing");
    }

    fn local_track(path: &Path) -> ddb_plugin_api::Track {
        ddb_plugin_api::Track {
            key: TrackKey {
                uri: path.to_str().unwrap().into(),
                stream: None,
                range: Default::default(),
            },
            sample_rate: None,
            tags: TagMap::new(),
            cue: None,
        }
    }

    #[test]
    fn local_tag_edits_keep_unedited_mixed_values_and_pcm_bytes() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let first = directory.path().join("first.wav");
        let second = directory.path().join("second.wav");
        for (path, artist) in [(&first, "Artist A"), (&second, "Artist B")] {
            fs::write(path, wav())?;
            write_path(
                path,
                &Edit {
                    tags: TagMap::from([("artist".into(), vec![artist.into()])]),
                    target: Some(TagSource::Riff),
                    ..Default::default()
                },
            )?;
        }
        let a = read_path(&first, &Options::default())?;
        let b = read_path(&second, &Options::default())?;
        let fields = common_values([&a.tags, &b.tags]);
        assert_eq!(fields["artist"], FieldValues::Mixed);

        let original = fs::read(&first)?;
        let other = fs::read(&second)?;
        let first_track = local_track(&first);
        write_local_track(&first_track, &Edit::default())?;
        assert_eq!(fs::read(&first)?, original);
        write_local_track(
            &first_track,
            &Edit {
                tags: TagMap::from([("title".into(), vec!["Edited title".into()])]),
                target: Some(TagSource::Riff),
                ..Default::default()
            },
        )?;
        let changed = read_path(&first, &Options::default())?;
        assert_eq!(changed.tags["artist"], ["Artist A"]);
        assert_eq!(changed.tags["title"], ["Edited title"]);
        assert_eq!(fs::read(&second)?, other);
        assert_eq!(wav_data(&fs::read(&first)?), wav_data(&original));
        Ok(())
    }

    #[test]
    fn tag_edit_does_not_open_a_cue_image_or_other_virtual_source() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("image.wav");
        let original = wav();
        fs::write(&path, &original)?;
        let whole = local_track(&path);
        let mut cue = whole.clone();
        cue.cue = Some(ddb_plugin_api::CueRef {
            sheet_uri: directory.path().join("image.cue").to_str().unwrap().into(),
            number: 1,
            embedded: false,
        });
        let mut bounded = whole.clone();
        bounded.key.range.end = Some(2);
        let mut stream = whole.clone();
        stream.key.stream = Some(0);
        let mut remote = whole.clone();
        remote.key.uri = "https://example.invalid/image.wav".into();
        let mut archive = whole;
        archive.key.uri = "zip://local/".into();
        let edit = Edit {
            tags: TagMap::from([("title".into(), vec!["Not applied".into()])]),
            target: Some(TagSource::Riff),
            ..Default::default()
        };
        for virtual_track in [cue, bounded, stream, remote, archive] {
            let error = write_local_track(&virtual_track, &edit).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        }
        assert_eq!(fs::read(path)?, original);
        Ok(())
    }

    #[test]
    fn replacing_unmapped_vorbis_field_uses_case_insensitive_identity() {
        let mut tag = Tag::new(TagType::VorbisComments);
        tag.push_unchecked(TagItem::new(
            ItemKey::Unknown("CUESHEET".into()),
            ItemValue::Text("old".into()),
        ));
        apply_tags(
            &mut tag,
            &TagMap::from([("cuesheet".into(), vec!["new".into()])]),
        )
        .unwrap();
        assert_eq!(tag.items().count(), 1);
        assert_eq!(tag.items().next().unwrap().value().text(), Some("new"));
    }

    #[test]
    fn legacy_id3_artist_values_split_spaced_slashes_only() {
        assert_eq!(
            id3v23_values("artist", "AC/DC / Другой"),
            ["AC/DC", "Другой"]
        );
        assert_eq!(id3v23_values("artist", " / Single"), [" / Single"]);
        assert_eq!(id3v23_values("title", "Up / Down"), ["Up / Down"]);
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
