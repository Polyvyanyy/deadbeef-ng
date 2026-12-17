//! Seek across RF64 audio, preserving its data chunk when editing trailing ID3.
use crate::{invalid, Edit, Metadata, Options, TagSource};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
};

const MAX_TAG: u64 = 64 * 1024 * 1024;

struct Layout {
    end: u64,
    id3: Option<(u64, u32)>,
}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "Unsupported RF64 metadata layout",
    )
}

fn layout(reader: &mut (impl Read + Seek)) -> io::Result<Option<Layout>> {
    reader.rewind()?;
    let mut header = [0; 12];
    match reader.read_exact(&mut header) {
        Ok(()) if &header[..4] == b"RF64" && &header[8..] == b"WAVE" => (),
        Ok(()) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let mut ds64 = [0; 36];
    reader.read_exact(&mut ds64)?;
    if &ds64[..4] != b"ds64" {
        return Err(unsupported());
    }
    let size = u32::from_le_bytes(ds64[4..8].try_into().unwrap());
    let end = u64::from_le_bytes(ds64[8..16].try_into().unwrap())
        .checked_add(8)
        .ok_or_else(unsupported)?;
    let data = u64::from_le_bytes(ds64[16..24].try_into().unwrap());
    if size < 28 || reader.seek(SeekFrom::End(0))? != end {
        return Err(unsupported());
    }
    let mut at = 20 + u64::from(size) + u64::from(size % 2);
    let mut id3 = None;
    let mut data_seen = false;
    for _ in 0..100_000 {
        if at == end {
            return if data_seen {
                Ok(Some(Layout { end, id3 }))
            } else {
                Err(unsupported())
            };
        }
        if at.checked_add(8).is_none_or(|next| next > end) {
            return Err(unsupported());
        }
        reader.seek(SeekFrom::Start(at))?;
        let mut chunk = [0; 8];
        reader.read_exact(&mut chunk)?;
        let length = u32::from_le_bytes(chunk[4..8].try_into().unwrap());
        let step = if &chunk[..4] == b"data" {
            if data_seen {
                return Err(unsupported());
            }
            data_seen = true;
            if length == u32::MAX {
                data
            } else {
                u64::from(length)
            }
        } else {
            if length == u32::MAX {
                return Err(unsupported());
            }
            if chunk[..4].eq_ignore_ascii_case(b"id3 ") {
                if id3.replace((at, length)).is_some() || u64::from(length) > MAX_TAG {
                    return Err(unsupported());
                }
            }
            u64::from(length)
        };
        at = at
            .checked_add(8)
            .and_then(|value| value.checked_add(step))
            .and_then(|value| value.checked_add(step % 2))
            .ok_or_else(unsupported)?;
    }
    Err(unsupported())
}

fn id3(reader: &mut (impl Read + Seek), layout: &Layout) -> io::Result<Option<id3::Tag>> {
    let Some((at, size)) = layout.id3 else {
        return Ok(None);
    };
    reader.seek(SeekFrom::Start(at + 8))?;
    id3::Tag::read_from2(reader.take(u64::from(size)))
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

pub(crate) fn read(
    reader: &mut (impl Read + Seek),
    options: &Options,
) -> io::Result<Option<Metadata>> {
    let Some(layout) = layout(reader)? else {
        return Ok(None);
    };
    let tag = id3(reader, &layout)?.ok_or_else(unsupported)?;
    Ok(Some(crate::id3_metadata::project(&tag, options)))
}

pub(crate) struct Patch {
    layout: Layout,
    bytes: Vec<u8>,
}

pub(crate) fn prepare(file: &mut File, edit: &Edit) -> io::Result<Option<Patch>> {
    let Some(layout) = layout(file)? else {
        return Ok(None);
    };
    if !matches!(edit.target, None | Some(TagSource::Id3v2)) {
        return Err(invalid("RF64 requires an ID3v2 tag"));
    }
    let mut tag = id3(file, &layout)?.unwrap_or_default();
    let fields = edit
        .tags
        .iter()
        .map(|(name, values)| (name.as_str(), values.as_slice()))
        .collect::<Vec<_>>();
    let bytes = crate::id3_metadata::rewrite_tag(&mut tag, &fields, edit.artwork.as_deref())?;
    if bytes.len() as u64 > MAX_TAG {
        return Err(invalid("RF64 ID3 exceeds the metadata limit"));
    }
    Ok(Some(Patch { layout, bytes }))
}

impl Patch {
    pub(crate) fn write(self, original: &mut File, staged: &mut File) -> io::Result<()> {
        original.rewind()?;
        let (at, old_end) = self
            .layout
            .id3
            .map_or((self.layout.end, self.layout.end), |(at, len)| {
                (at, at + 8 + u64::from(len) + u64::from(len % 2))
            });
        if io::copy(&mut original.take(at), staged)? != at {
            return Err(unsupported());
        }
        staged.write_all(b"ID3 ")?;
        staged.write_all(&(self.bytes.len() as u32).to_le_bytes())?;
        staged.write_all(&self.bytes)?;
        if self.bytes.len() % 2 != 0 {
            staged.write_all(&[0])?;
        }
        original.seek(SeekFrom::Start(old_end))?;
        if io::copy(original, staged)? != self.layout.end - old_end {
            return Err(unsupported());
        }
        let end = staged.stream_position()?;
        staged.seek(SeekFrom::Start(20))?;
        staged.write_all(&(end - 8).to_le_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rf64_tag_rewrite_keeps_data_and_the_ds64_size() -> io::Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("small.rf64.wav");
        let mut bytes = b"RF64\xff\xff\xff\xffWAVEds64\x1c\0\0\0".to_vec();
        for value in [76 - 8, 4, 2] {
            bytes.extend((value as u64).to_le_bytes());
        }
        bytes.extend(0u32.to_le_bytes());
        bytes.extend(
            b"fmt \x10\0\0\0\x01\0\x01\0\x44\xac\0\0\x88\x58\x01\0\x02\0\x10\0data\xff\xff\xff\xff",
        );
        bytes.extend([1, 2, 3, 4]);
        assert_eq!(bytes.len(), 84);
        let riff_size = (bytes.len() - 8) as u64;
        bytes[20..28].copy_from_slice(&riff_size.to_le_bytes());
        std::fs::write(&path, &bytes)?;
        crate::write_path(
            &path,
            &Edit {
                tags: [("title".into(), vec!["RF64 title".into()])].into(),
                ..Edit::default()
            },
        )?;
        let written = std::fs::read(&path)?;
        assert_eq!(&written[28..bytes.len()], &bytes[28..]);
        assert_eq!(
            u64::from_le_bytes(written[20..28].try_into().unwrap()),
            (written.len() - 8) as u64
        );
        assert_eq!(
            crate::read_path(&path, &Options::default())?.tags["title"],
            ["RF64 title"]
        );
        Ok(())
    }
}
