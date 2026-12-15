//! Replace an existing RIFF INFO title without reserializing the other chunks.
use super::{invalid, Edit, TagSource};
use std::io::{self, Read, Seek, SeekFrom, Write};

const MAX_CHUNKS: usize = 100_000;
const MAX_TITLE_BYTES: usize = 1024 * 1024;

fn malformed(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[derive(Clone, Copy)]
struct Chunk {
    id: [u8; 4],
    at: u64,
    len: u32,
}

impl Chunk {
    fn data(self) -> u64 {
        self.at + 8
    }
    fn end(self) -> u64 {
        self.data() + u64::from(self.len)
    }
    fn next(self) -> u64 {
        self.end() + u64::from(self.len % 2)
    }
}

fn chunk(
    reader: &mut (impl Read + Seek),
    at: u64,
    end: u64,
    chunks_left: &mut usize,
) -> io::Result<Chunk> {
    *chunks_left = chunks_left
        .checked_sub(1)
        .ok_or_else(|| malformed("too many WAV chunks"))?;
    if end - at < 8 {
        return Err(malformed("truncated WAV chunk header"));
    }
    let mut id = [0; 4];
    let mut len = [0; 4];
    reader.seek(SeekFrom::Start(at))?;
    reader.read_exact(&mut id)?;
    reader.read_exact(&mut len)?;
    let result = Chunk {
        id,
        at,
        len: u32::from_le_bytes(len),
    };
    if result.next() > end {
        return Err(malformed("WAV chunk or padding exceeds its container"));
    }
    Ok(result)
}

pub(crate) enum Plan {
    Other,
    Unchanged,
    Replace(Patch),
}

pub(crate) struct Patch {
    old_end: u64,
    list: Chunk,
    title: Chunk,
    riff_size: u32,
    list_size: u32,
    replacement: Vec<u8>,
}

/// Default title edits update the existing INFO INAM instead of creating ID3.
/// If the title exists but its ownership is ambiguous, don't write either tag.
pub(crate) fn plan(
    reader: &mut (impl Read + Seek),
    physical_end: u64,
    edit: &Edit,
) -> io::Result<Plan> {
    let mut title_edits = edit
        .tags
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case("title") || key.eq_ignore_ascii_case("inam"));
    let Some((_, values)) = title_edits.next() else {
        return Ok(Plan::Other);
    };
    if !matches!(edit.target, None | Some(TagSource::Riff)) || physical_end < 12 {
        return Ok(Plan::Other);
    }
    let mut header = [0; 12];
    reader.rewind()?;
    reader.read_exact(&mut header)?;
    if &header[..4] != b"RIFF" || &header[8..] != b"WAVE" {
        return Ok(Plan::Other);
    }
    let riff_size = u32::from_le_bytes(header[4..8].try_into().unwrap());
    if u64::from(riff_size) + 8 != physical_end {
        return Err(malformed("WAV RIFF size does not match the file"));
    }

    let mut current = 12;
    let mut remaining = MAX_CHUNKS;
    let mut found = None;
    let mut id3 = false;
    while current < physical_end {
        let outer = chunk(reader, current, physical_end, &mut remaining)?;
        current = outer.next();
        if outer.id.eq_ignore_ascii_case(b"id3 ") || outer.id.eq_ignore_ascii_case(b"id3\0") {
            id3 = true;
        }
        if &outer.id != b"LIST" {
            continue;
        }
        if outer.len < 4 {
            return Err(malformed("truncated WAV LIST type"));
        }
        let mut list_type = [0; 4];
        reader.read_exact(&mut list_type)?;
        if &list_type != b"INFO" {
            continue;
        }
        let mut inner_at = outer.data() + 4;
        while inner_at < outer.end() {
            let child = chunk(reader, inner_at, outer.end(), &mut remaining)?;
            inner_at = child.next();
            if child.id.eq_ignore_ascii_case(b"INAM") && found.replace((outer, child)).is_some() {
                return Err(malformed("WAV has more than one INFO title"));
            }
        }
    }
    let Some((list, title)) = found else {
        return Ok(Plan::Other);
    };
    if id3 {
        return Err(malformed(
            "WAV has both INFO and ID3; title ownership is ambiguous",
        ));
    }
    if title_edits.next().is_some() || edit.tags.len() != 1 || edit.artwork.is_some() {
        return Err(invalid(
            "edit the WAV INFO title separately from other fields",
        ));
    }
    if values.len() > 1
        || values
            .first()
            .is_some_and(|value| value.contains('\0') || value.len() >= MAX_TITLE_BYTES)
    {
        return Err(invalid(
            "WAV INFO accepts one title of less than 1 MiB without NUL",
        ));
    }
    if title.len as usize > MAX_TITLE_BYTES {
        return Err(malformed("existing WAV INFO title exceeds 1 MiB"));
    }

    let mut replacement = Vec::new();
    if let Some(value) = values.first() {
        reader.seek(SeekFrom::Start(title.data()))?;
        let mut original = vec![0; title.len as usize];
        reader.read_exact(&mut original)?;
        if original.ends_with(&[0])
            && original
                .strip_prefix(value.as_bytes())
                .is_some_and(|suffix| suffix.iter().all(|&byte| byte == 0))
        {
            return Ok(Plan::Unchanged);
        }
        let len = (value.len() + 1) as u32;
        replacement.extend(title.id);
        replacement.extend(len.to_le_bytes());
        replacement.extend(value.as_bytes());
        replacement.push(0);
        if len % 2 != 0 {
            let mut pad = [0];
            if title.len % 2 != 0 {
                reader.read_exact(&mut pad)?;
            }
            replacement.extend(pad);
        }
    }

    let changed_size = |size: u32| {
        u64::from(size)
            .checked_sub(title.next() - title.at)
            .and_then(|n| u32::try_from(n + replacement.len() as u64).ok())
            .ok_or_else(|| malformed("WAV title would exceed RIFF size limit"))
    };
    Ok(Plan::Replace(Patch {
        old_end: physical_end,
        list,
        title,
        riff_size: changed_size(riff_size)?,
        list_size: changed_size(list.len)?,
        replacement,
    }))
}

impl Patch {
    pub(crate) fn write(
        &self,
        reader: &mut (impl Read + Seek),
        writer: &mut impl Write,
    ) -> io::Result<()> {
        let mut copy = |start, end, writer: &mut _| -> io::Result<()> {
            reader.seek(SeekFrom::Start(start))?;
            let len = end - start;
            if io::copy(&mut reader.take(len), writer)? != len {
                return Err(malformed("WAV changed during tag update"));
            }
            Ok(())
        };
        copy(0, 4, writer)?;
        writer.write_all(&self.riff_size.to_le_bytes())?;
        copy(8, self.list.at + 4, writer)?;
        writer.write_all(&self.list_size.to_le_bytes())?;
        copy(self.list.data(), self.title.at, writer)?;
        writer.write_all(&self.replacement)?;
        copy(self.title.next(), self.old_end, writer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{read_path, write_path, Options, TagMap};
    use std::{fs, path::Path};

    fn make_chunk(id: &[u8; 4], payload: &[u8], pad: u8) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend((payload.len() as u32).to_le_bytes());
        out.extend(payload);
        if payload.len() % 2 != 0 {
            out.push(pad);
        }
        out
    }

    fn list(kind: &[u8; 4], chunks: &[Vec<u8>]) -> Vec<u8> {
        let mut body = kind.to_vec();
        for chunk in chunks {
            body.extend(chunk);
        }
        make_chunk(b"LIST", &body, 0xC5)
    }

    fn wave(chunks: &[Vec<u8>]) -> Vec<u8> {
        let mut body = b"WAVE".to_vec();
        body.extend(make_chunk(
            b"fmt ",
            &[1, 0, 1, 0, 0x44, 0xAC, 0, 0, 0x88, 0x58, 1, 0, 2, 0, 16, 0],
            0,
        ));
        for chunk in chunks {
            body.extend(chunk);
        }
        body.extend(make_chunk(b"data", &[0, 0, 1, 0, 2, 0, 3, 0], 0));
        make_chunk(b"RIFF", &body, 0)
    }

    fn edit_title(values: Vec<String>) -> Edit {
        Edit {
            tags: TagMap::from([("Title".to_owned(), values)]),
            ..Default::default()
        }
    }

    #[test]
    fn riff_title_replacement_and_removal_preserve_legacy_chunks_and_audio() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("recording.wav");
        let fixture = |title: Option<&[u8]>| {
            let mut fields = Vec::new();
            fields.push(make_chunk(b"IART", b"Art\xe9\0", 0xA5));
            if let Some(value) = title {
                fields.push(make_chunk(b"INAM", value, 0xD1));
            }
            fields.push(make_chunk(b"ICMT", &[0xff, 0, 0x33], 0xA7));
            wave(&[
                make_chunk(b"bext", b"other", 0xC1),
                list(b"INFO", &fields),
                list(b"adtl", &[make_chunk(b"labl", b"abc", 0xC3)]),
                make_chunk(b"cue ", &[0, 0, 0, 0], 0),
                list(b"INFO", &[make_chunk(b"ISFT", b"\x83\0", 0)]),
                make_chunk(b"JUNK", &[1, 2, 3], 0xC7),
            ])
        };
        fs::write(&path, fixture(Some(b"Old!\0")))?;
        // Different odd lengths exercise both size fields and retained padding.
        let revised = edit_title(vec!["Revised!".to_owned()]);
        write_path(&path, &revised)?;
        let updated = fixture(Some(b"Revised!\0"));
        assert_eq!(fs::read(&path)?, updated);
        assert_eq!(
            read_path(&path, &Options::default())?.tags["title"],
            ["Revised!"]
        );
        write_path(&path, &revised)?;
        assert_eq!(fs::read(&path)?, updated);

        write_path(&path, &edit_title(Vec::new()))?;
        assert_eq!(fs::read(&path)?, fixture(None));
        assert!(!read_path(&path, &Options::default())?
            .tags
            .contains_key("title"));
        Ok(())
    }

    #[test]
    fn ambiguous_or_malformed_wave_title_is_not_published() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("refuse.wav");
        let field = make_chunk(b"INAM", b"Old!\0", 0);
        let title = list(b"INFO", std::slice::from_ref(&field));
        let duplicate = wave(&[title.clone(), list(b"INFO", &[field])]);
        let hybrid = wave(&[
            title.clone(),
            make_chunk(b"id3 ", b"ID3\x04\0\0\0\0\0\0", 0),
        ]);
        // Odd child declares a pad byte that doesn't fit inside the LIST.
        let missing_inner_pad = wave(&[make_chunk(b"LIST", b"INFOINAM\x03\0\0\0old", 0)]);
        for bytes in [duplicate, hybrid, missing_inner_pad] {
            fs::write(&path, &bytes)?;
            assert_eq!(
                write_path(&path, &edit_title(vec!["New".to_owned()]))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(fs::read(&path)?, bytes);
        }
        let bytes = wave(&[title]);
        fs::write(&path, &bytes)?;
        let mut mixed = edit_title(vec!["New".to_owned()]);
        mixed
            .tags
            .insert("genre".to_owned(), vec!["Jazz".to_owned()]);
        assert_eq!(
            write_path(Path::new(&path), &mixed).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(fs::read(&path)?, bytes);
        Ok(())
    }
}
