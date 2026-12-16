#![forbid(unsafe_code)]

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
mod native_header;
#[cfg(target_os = "linux")]
pub mod reviewed_tags;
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

fn metadata(parsed: &TaggedFile, options: &Options, id3v23: bool) -> Metadata {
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
    let parsed = parse(source, options)?;
    Ok(metadata(&parsed, options, id3v23))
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
    Generic(Tag),
}

impl TagPatch {
    fn write(self, file: &mut fs::File, staged: &mut fs::File) -> io::Result<()> {
        match self {
            Self::Wave(patch) => patch.write(file, staged),
            Self::Generic(tag) => {
                file.rewind()?;
                io::copy(file, staged)?;
                staged.rewind()?;
                tag.save_to(staged, WriteOptions::default()).map_err(error)
            }
        }
    }
}

fn plan_tag_patch(
    file: &mut fs::File,
    physical_len: u64,
    edit: &Edit,
) -> io::Result<Option<TagPatch>> {
    match wave_info::plan(file, physical_len, edit)? {
        wave_info::Plan::Other => (),
        wave_info::Plan::Unchanged => return Ok(None),
        wave_info::Plan::Replace(patch) => return Ok(Some(TagPatch::Wave(patch))),
    }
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
    let tag = parsed
        .remove(format)
        .ok_or_else(|| invalid("cannot take edited tag"))?;
    Ok(Some(TagPatch::Generic(tag)))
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
    fn sparse_rf64_tag_probe_stops_at_the_container_header() -> io::Result<()> {
        use std::io::SeekFrom;

        struct Bounded<'a> {
            file: fs::File,
            bytes: &'a mut usize,
        }
        impl Read for Bounded<'_> {
            fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
                let limit = data.len().min(64 - *self.bytes);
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
        assert!(bytes <= 20);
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
