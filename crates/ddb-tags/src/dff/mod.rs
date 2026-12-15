//! Bounded DSDIFF tag extraction. Audio and unknown chunks are always skipped.
use crate::{id3_metadata, Metadata, Options};
use id3::Tag;
use std::io::{self, Cursor, Read, Seek, SeekFrom};

const MAX_CHUNKS: usize = 512;
const MAX_TAG_BYTES: u64 = 8 * 1024 * 1024;
const MAX_FRAMES: usize = 1024;
const CHUNK_HEADER: u64 = 12;

#[derive(Clone, Copy)]
struct TagLocation {
    start: u64,
    size: u64,
}

fn invalid(detail: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, detail)
}

fn unsupported(detail: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, detail)
}

fn read_array<const N: usize>(source: &mut impl Read) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    source.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn read_chunks(
    source: &mut (impl Read + Seek),
    mut pos: u64,
    end: u64,
    root: bool,
    budget: &mut usize,
    found: &mut Option<TagLocation>,
) -> io::Result<()> {
    while pos < end {
        *budget = budget
            .checked_sub(1)
            .ok_or_else(|| unsupported("too many DSDIFF metadata chunks"))?;
        let start = pos
            .checked_add(CHUNK_HEADER)
            .filter(|&start| start <= end)
            .ok_or_else(|| invalid("truncated DSDIFF chunk header"))?;
        source.seek(SeekFrom::Start(pos))?;
        let kind = read_array::<4>(source)?;
        let size = u64::from_be_bytes(read_array(source)?);
        let body_end = start
            .checked_add(size)
            .ok_or_else(|| invalid("DSDIFF chunk size overflow"))?;
        let next = body_end
            .checked_add(size & 1)
            .filter(|&next| next <= end)
            .ok_or_else(|| invalid("DSDIFF chunk or pad exceeds its parent"))?;

        if &kind == b"ID3 " {
            if found.replace(TagLocation { start, size }).is_some() {
                return Err(invalid("multiple DSDIFF ID3 chunks"));
            }
        } else if root && &kind == b"PROP" {
            if size < 4 {
                return Err(invalid("truncated DSDIFF property type"));
            }
            if &read_array::<4>(source)? == b"SND " {
                read_chunks(source, start + 4, body_end, false, budget, found)?;
            }
        }
        pos = next;
    }
    Ok(())
}

fn syncsafe(bytes: [u8; 4]) -> io::Result<u32> {
    if bytes.iter().any(|byte| byte & 0x80 != 0) {
        return Err(invalid("invalid synchsafe DSDIFF ID3 size"));
    }
    Ok(bytes
        .into_iter()
        .fold(0_u32, |n, byte| (n << 7) | u32::from(byte)))
}

fn read_id3(
    source: &mut (impl Read + Seek),
    location: TagLocation,
    options: &Options,
) -> io::Result<Metadata> {
    if location.size > MAX_TAG_BYTES {
        return Err(unsupported("DSDIFF ID3 tag exceeds 8 MiB"));
    }
    if location.size < 10 {
        return Err(invalid("truncated DSDIFF ID3 header"));
    }
    source.seek(SeekFrom::Start(location.start))?;
    let header = read_array::<10>(source)?;
    if &header[..3] != b"ID3" {
        return Err(invalid("DSDIFF ID3 chunk does not contain an ID3v2 tag"));
    }
    if !matches!(header[3], 3 | 4) || header[4..6] != [0, 0] {
        return Err(unsupported("DSDIFF requires plain ID3v2.3 or ID3v2.4"));
    }
    let len = syncsafe(header[6..10].try_into().unwrap())?;
    if u64::from(len) + 10 != location.size {
        return Err(invalid("DSDIFF ID3 length does not match its chunk"));
    }
    let mut bytes = vec![0; len as usize];
    source.read_exact(&mut bytes)?;

    // Supply only the bounded, plain top-level frames we project. Do not pass
    // nested chapter/frame collections or compressed frames to the ID3 reader.
    let mut selected = header.to_vec();
    let mut frames = bytes.as_slice();
    let mut count = 0;
    while let Some(&first) = frames.first() {
        if first == 0 && frames.iter().all(|&b| b == 0) {
            break;
        }
        count += 1;
        if count > MAX_FRAMES {
            return Err(unsupported("too many DSDIFF ID3 frames"));
        }
        let head = frames
            .get(..10)
            .ok_or_else(|| invalid("truncated DSDIFF ID3 frame header"))?;
        let kind = &head[..4];
        if !kind
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        {
            return Err(invalid("invalid DSDIFF ID3 frame identifier"));
        }
        if head[9] != 0 {
            return Err(unsupported(
                "DSDIFF ID3 frame encoding flags are unsupported",
            ));
        }
        let length = head[4..8].try_into().unwrap();
        let size = if header[3] == 3 {
            u32::from_be_bytes(length)
        } else {
            syncsafe(length)?
        } as usize;
        let (frame, rest) = size
            .checked_add(10)
            .and_then(|end| frames.split_at_checked(end))
            .ok_or_else(|| invalid("DSDIFF ID3 frame exceeds the tag"))?;
        if kind[0] == b'T'
            || matches!(kind, b"COMM" | b"USLT" | b"POPM")
            || (kind == b"APIC" && options.include_artwork)
        {
            selected.extend_from_slice(frame);
        }
        frames = rest;
    }
    let selected_len = selected.len() - 10;
    for (at, bits) in [21, 14, 7, 0].into_iter().enumerate() {
        selected[6 + at] = ((selected_len >> bits) & 0x7f) as u8;
    }
    let tag = Tag::read_from2(Cursor::new(selected))
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(id3_metadata::project(&tag, options))
}

/// The caller consumed the FRM8 marker. Only inspect its declared DSD form;
/// technical stream properties such as rate and duration belong to the decoder.
pub(crate) fn read(source: &mut (impl Read + Seek), options: &Options) -> io::Result<Metadata> {
    let size = u64::from_be_bytes(read_array(source)?);
    if &read_array::<4>(source)? != b"DSD " {
        return Err(unsupported("unsupported FRM8 form"));
    }
    let file_end = source.seek(SeekFrom::End(0))?;
    let end = CHUNK_HEADER
        .checked_add(size)
        .filter(|&end| (16..=file_end).contains(&end))
        .ok_or_else(|| invalid("DSDIFF form exceeds the file"))?;
    let mut tag = None;
    let mut budget = MAX_CHUNKS;
    read_chunks(source, 16, end, true, &mut budget, &mut tag)?;
    tag.map_or_else(
        || Ok(Metadata::default()),
        |at| read_id3(source, at, options),
    )
}

#[cfg(test)]
mod tests;
