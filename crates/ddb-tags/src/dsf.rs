use super::{
    invalid, item_key, name, Artwork, Edit, Metadata, Options, TagMap, TagSource, MAX_COVER_BYTES,
};
use id3::{
    frame::{Content, ExtendedText, Picture, PictureType},
    Tag, TagLike, Version,
};
use lofty::tag::{ItemKey, TagType};
use std::{
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
};

const TAG_MAX: u64 = 64 * 1024 * 1024;
fn invalid_dsf(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn id3_err(e: id3::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e)
}
fn number<const N: usize>(data: &[u8], offset: usize) -> io::Result<[u8; N]> {
    data.get(offset..offset + N)
        .ok_or_else(|| invalid_dsf("truncated DSF header"))?
        .try_into()
        .map_err(|_| invalid_dsf("truncated DSF number"))
}

struct Dsf {
    end: u64,
    payload_end: u64,
    metadata: u64,
    channels: u8,
    rate: u32,
    samples: u64,
}

fn header(reader: &mut (impl Read + Seek)) -> io::Result<Option<Dsf>> {
    reader.rewind()?;
    let mut magic = [0; 4];
    if let Err(error) = reader.read_exact(&mut magic) {
        return if error.kind() == io::ErrorKind::UnexpectedEof {
            reader.rewind()?;
            Ok(None)
        } else {
            Err(error)
        };
    }
    if &magic != b"DSD " {
        reader.rewind()?;
        return Ok(None);
    }
    let mut dsd = [0; 24];
    reader.read_exact(&mut dsd)?;
    let header_size = u64::from_le_bytes(number(&dsd, 0)?);
    let end = u64::from_le_bytes(number(&dsd, 8)?);
    let metadata = u64::from_le_bytes(number(&dsd, 16)?);
    let actual = reader.seek(SeekFrom::End(0))?;
    if end != actual || header_size != 28 || end < 92 || metadata > end {
        return Err(invalid_dsf("invalid DSF size or metadata position"));
    }
    reader.seek(SeekFrom::Start(header_size))?;
    let mut fmt = [0; 52];
    reader.read_exact(&mut fmt)?;
    if &fmt[..4] != b"fmt " || u64::from_le_bytes(number(&fmt, 4)?) != 52 {
        return Err(invalid_dsf("invalid DSF fmt chunk"));
    }
    let channels = u8::try_from(u32::from_le_bytes(number(&fmt, 24)?))
        .map_err(|_| invalid_dsf("invalid DSF channel count"))?;
    let rate = u32::from_le_bytes(number(&fmt, 28)?);
    let samples = u64::from_le_bytes(number(&fmt, 36)?);
    if channels == 0 || rate == 0 {
        return Err(invalid_dsf("invalid DSF stream parameters"));
    }
    let mut data = [0; 12];
    let data_pos = reader.stream_position()?;
    reader.read_exact(&mut data)?;
    let data_len = u64::from_le_bytes(number(&data, 4)?);
    let payload_end = data_pos
        .checked_add(data_len)
        .filter(|offset| *offset <= end)
        .ok_or_else(|| invalid_dsf("invalid DSF data size"))?;
    if &data[..4] != b"data" || data_len < 12 || (metadata != 0 && metadata < payload_end) {
        return Err(invalid_dsf("invalid DSF data or tag bounds"));
    }
    Ok(Some(Dsf {
        end,
        payload_end,
        metadata,
        channels,
        rate,
        samples,
    }))
}

fn read_tag(reader: &mut (impl Read + Seek), dsf: &Dsf) -> io::Result<Tag> {
    if dsf.metadata == 0 {
        return Ok(Tag::new());
    }
    if dsf.end - dsf.metadata > TAG_MAX {
        return Err(invalid_dsf("DSF ID3 metadata exceeds size limit"));
    }
    reader.seek(SeekFrom::Start(dsf.metadata))?;
    let mut tag_header = [0; 10];
    reader.read_exact(&mut tag_header)?;
    if &tag_header[..3] != b"ID3" || tag_header[6..].iter().any(|b| b & 0x80 != 0) {
        return Err(invalid_dsf("invalid DSF ID3 metadata"));
    }
    let length = tag_header[6..]
        .iter()
        .fold(0_u64, |size, next| (size << 7) | u64::from(*next));
    if dsf
        .end
        .checked_sub(dsf.metadata)
        .and_then(|len| len.checked_sub(10))
        .is_none_or(|len| len < length)
    {
        return Err(invalid_dsf("truncated DSF ID3 metadata"));
    }
    let mut bytes = Vec::with_capacity((length + 10) as usize);
    bytes.extend(tag_header);
    reader.take(length).read_to_end(&mut bytes)?;
    Tag::read_from2(io::Cursor::new(bytes)).map_err(id3_err)
}

pub(crate) fn read(
    reader: &mut (impl Read + Seek),
    options: &Options,
) -> io::Result<Option<Metadata>> {
    let Some(dsf) = header(reader)? else {
        return Ok(None);
    };
    let tag = read_tag(reader, &dsf)?;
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
    Ok(Some(Metadata {
        tags,
        artwork,
        sample_rate: Some(dsf.rate),
        channels: Some(dsf.channels),
        duration_millis: u64::try_from(u128::from(dsf.samples) * 1000 / u128::from(dsf.rate))
            .unwrap_or(u64::MAX),
    }))
}

pub(crate) fn write(path: &Path, edit: &Edit) -> io::Result<bool> {
    let mut reader = fs::File::open(path)?;
    let Some(dsf) = header(&mut reader)? else {
        return Ok(false);
    };
    let old = reader.metadata()?;
    if old.permissions().readonly() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "DSF is read-only",
        ));
    }
    let at = if dsf.metadata == 0 {
        dsf.end
    } else {
        dsf.metadata
    };
    if at != dsf.payload_end || !matches!(edit.target, None | Some(TagSource::Id3v2)) {
        return Err(invalid("DSF can only update a trailing ID3v2 tag"));
    }
    let mut tag = read_tag(&mut reader, &dsf)?;
    for (key, values) in &edit.tags {
        if key.is_empty() || key.contains('\0') || values.iter().any(|s| s.contains('\0')) {
            return Err(invalid("invalid ID3 text"));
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
    if let Some(art) = &edit.artwork {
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
    tag.write_to(&mut bytes, Version::Id3v24).map_err(id3_err)?;
    if bytes.len() as u64 > TAG_MAX {
        return Err(invalid("DSF ID3 metadata exceeds size limit"));
    }
    reader.rewind()?;
    let mut temp = tempfile::NamedTempFile::new_in(
        path.parent()
            .ok_or_else(|| invalid("missing media directory"))?,
    )?;
    if io::copy(&mut reader.take(at), &mut temp)? != at {
        return Err(invalid_dsf("DSF changed during tag update"));
    }
    temp.write_all(&bytes)?;
    temp.seek(SeekFrom::Start(12))?;
    temp.write_all(
        &at.checked_add(bytes.len() as u64)
            .ok_or_else(|| invalid_dsf("DSF file size overflow"))?
            .to_le_bytes(),
    )?;
    temp.write_all(&at.to_le_bytes())?;
    temp.as_file().set_permissions(old.permissions())?;
    temp.as_file().sync_all()?;
    let current = fs::metadata(path)?;
    if current.len() != old.len() || current.modified()? != old.modified()? {
        return Err(io::Error::other("DSF changed during tag update"));
    }
    temp.persist(path)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dsf_tag_update_preserves_payload_and_supports_multivalues() {
        let mut original = vec![0; 96];
        original[..4].copy_from_slice(b"DSD ");
        original[4..12].copy_from_slice(&28_u64.to_le_bytes());
        original[12..20].copy_from_slice(&96_u64.to_le_bytes());
        original[28..32].copy_from_slice(b"fmt ");
        original[32..40].copy_from_slice(&52_u64.to_le_bytes());
        original[52..56].copy_from_slice(&2_u32.to_le_bytes());
        original[56..60].copy_from_slice(&2_822_400_u32.to_le_bytes());
        original[64..72].copy_from_slice(&16_u64.to_le_bytes());
        original[80..84].copy_from_slice(b"data");
        original[84..92].copy_from_slice(&16_u64.to_le_bytes());
        original[92..96].copy_from_slice(&[0x69, 0x69, 0x96, 0x96]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("music.dsf");
        fs::write(&path, &original).unwrap();
        super::super::write_path(
            &path,
            &Edit {
                tags: TagMap::from([("artist".into(), vec!["Björk".into(), "Другой".into()])]),
                ..Edit::default()
            },
        )
        .unwrap();
        let changed = fs::read(&path).unwrap();
        assert_eq!(&original[28..96], &changed[28..96]);
        let tags = super::super::read_path(&path, &Options::default())
            .unwrap()
            .tags;
        assert_eq!(tags["artist"], ["Björk", "Другой"]);
    }
}
