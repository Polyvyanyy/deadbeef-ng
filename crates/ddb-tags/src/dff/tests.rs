use crate::{read, Metadata, Options};
use id3::{Tag, TagLike, Version};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    ops::Range,
};

struct Bounded {
    file: File,
    audio: Range<u64>,
    position: u64,
    read_bytes: usize,
}

impl Read for Bounded {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.audio.contains(&self.position) {
            return Err(io::Error::other("metadata parser accessed audio payload"));
        }
        let before_audio = if self.position < self.audio.start {
            (self.audio.start - self.position).min(usize::MAX as u64) as usize
        } else {
            usize::MAX
        };
        let limit = buffer.len().min(256 - self.read_bytes).min(before_audio);
        if limit == 0 {
            return Err(io::Error::other("metadata read budget exhausted"));
        }
        let n = self.file.read(&mut buffer[..limit])?;
        self.position += n as u64;
        self.read_bytes += n;
        Ok(n)
    }
}

impl Seek for Bounded {
    fn seek(&mut self, offset: SeekFrom) -> io::Result<u64> {
        self.position = self.file.seek(offset)?;
        Ok(self.position)
    }
}

fn header(kind: &[u8; 4], size: u64) -> Vec<u8> {
    let mut result = kind.to_vec();
    result.extend_from_slice(&size.to_be_bytes());
    result
}

fn chunk(kind: &[u8; 4], contents: &[u8]) -> Vec<u8> {
    let mut bytes = header(kind, contents.len() as u64);
    bytes.extend_from_slice(contents);
    if contents.len() % 2 != 0 {
        bytes.push(0);
    }
    bytes
}

fn tag(title: &str, version: Version) -> Vec<u8> {
    let mut tag = Tag::new();
    tag.set_title(title);
    tag.set_artist("Two sources");
    let mut output = Vec::new();
    tag.write_to(&mut output, version).unwrap();
    output
}

fn sparse(property: &[u8], root: &[u8]) -> io::Result<Bounded> {
    let mut props = b"SND ".to_vec();
    props.extend(chunk(b"RATE", &[1, 9, 2])); // Odd chunk before any property metadata.
    props.extend_from_slice(property);
    let mut pre = b"DSD ".to_vec();
    pre.extend(chunk(b"PROP", &props));
    let len = (1_u64 << 32) + 128;
    pre.extend(header(b"DST ", len));
    let mut file = tempfile::tempfile()?;
    file.write_all(&header(b"FRM8", pre.len() as u64 + len + root.len() as u64))?;
    file.write_all(&pre)?;
    let start = file.stream_position()?;
    file.seek(SeekFrom::Start(start + len - 64))?;
    file.write_all(&chunk(b"ID3 ", &tag("Not a tag", Version::Id3v23)))?;
    file.seek(SeekFrom::Start(start + len))?;
    file.write_all(root)?;
    let physical_end = file.stream_position()?;
    file.set_len(physical_end)?;
    Ok(Bounded {
        file,
        audio: start..start + len,
        position: start + len + root.len() as u64,
        read_bytes: 0,
    })
}

#[test]
fn sparse_dff_metadata_never_reads_audio_and_accepts_one_declared_id3() -> io::Result<()> {
    let in_property = chunk(b"ID3 ", &tag("Property", Version::Id3v23));
    let at_root = chunk(b"ID3 ", &tag("Trailer", Version::Id3v24));
    for (property, root, title) in [
        (in_property.as_slice(), [].as_slice(), "Property"),
        ([].as_slice(), at_root.as_slice(), "Trailer"),
    ] {
        let mut fixture = sparse(property, root)?;
        let user_tags = read(&mut fixture, &Options::default())?;
        assert_eq!(user_tags.tags["title"], [title]);
        assert_eq!(user_tags.tags["artist"], ["Two sources"]);
        assert!(fixture.read_bytes < 256);
        assert!(user_tags.sample_rate.is_none());
    }

    let mut no_embedded_tag = sparse(&[], &[])?;
    assert_eq!(
        read(&mut no_embedded_tag, &Options::default())?,
        Metadata::default()
    );
    assert!(no_embedded_tag.read_bytes < 256);
    Ok(())
}

#[test]
fn malformed_or_ambiguous_dff_metadata_never_falls_back_to_an_audio_scan() -> io::Result<()> {
    let clean = tag("Plain metadata", Version::Id3v23);
    let exact = chunk(b"ID3 ", &clean);
    let truncated = chunk(b"ID3 ", &clean[..clean.len() - 1]);
    let oversized = header(b"ID3 ", u64::MAX);
    let mut missing_pad = header(b"JUNK", 1);
    missing_pad.push(1);
    for (property, root, message) in [
        (
            exact.as_slice(),
            exact.as_slice(),
            "multiple DSDIFF ID3 chunks",
        ),
        (
            [].as_slice(),
            truncated.as_slice(),
            "ID3 length does not match",
        ),
        ([].as_slice(), oversized.as_slice(), "chunk size overflow"),
        (
            [].as_slice(),
            missing_pad.as_slice(),
            "pad exceeds its parent",
        ),
    ] {
        let mut source = sparse(property, root)?;
        let error = read(&mut source, &Options::default()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains(message), "{error}");
        assert!(source.read_bytes < 256);
    }

    let mut flagged = clean.clone();
    flagged[5] = 0x40; // Extended tag header; outside the plain ID3 subset.
    let mut flagged_frame = clean;
    flagged_frame[19] = 0x80; // Encoded frame; do not give it to the ID3 reader.
    for data in [flagged, flagged_frame] {
        let mut source = sparse(&[], &chunk(b"ID3 ", &data))?;
        assert_eq!(
            read(&mut source, &Options::default()).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        assert!(source.read_bytes < 256);
    }
    Ok(())
}

#[test]
fn limits_empty_chunks_and_keeps_dff_tag_writes_disabled() -> io::Result<()> {
    let mut form = b"DSD ".to_vec();
    for _ in 0..=super::MAX_CHUNKS {
        form.extend(header(b"JUNK", 0));
    }
    let mut bytes = header(b"FRM8", form.len() as u64);
    bytes.extend(form);
    assert_eq!(
        read(io::Cursor::new(bytes), &Options::default())
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("read-only-metadata.dff");
    let mut original = header(b"FRM8", 4);
    original.extend_from_slice(b"DSD ");
    std::fs::write(&path, &original)?;
    let error = crate::write_path(
        &path,
        &crate::Edit {
            tags: crate::TagMap::from([("title".into(), vec!["Do not write".into()])]),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    assert!(error.to_string().contains("DSDIFF"));
    assert_eq!(std::fs::read(&path)?, original);
    Ok(())
}
