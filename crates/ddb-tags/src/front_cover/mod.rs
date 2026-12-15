//! Preview and apply a single embedded front-cover edit to a whole local FLAC.
mod image;
mod local;

pub use image::{CoverFormat, CoverImage, MAX_COVER_INPUT_BYTES};
use local::LocalAudio;

use ddb_plugin_api::{Track, TrackRange};
use std::{
    io::{self, Read},
    path::Path,
};

const STREAMINFO: u8 = 0;
const VORBIS_COMMENT: u8 = 4;
const PICTURE: u8 = 6;
const FRONT: u32 = 3;
const MAX_METADATA_BYTES: usize = 64 * 1024 * 1024;
const MAX_BLOCKS: usize = 4096;
const MAX_BLOCK_BYTES: usize = 0x00ff_ffff;

#[derive(Debug)]
pub enum FrontCoverEdit {
    Add(CoverImage),
    Replace(CoverImage),
    Remove,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrontCoverChange {
    Add,
    Replace,
    Remove,
    Unchanged,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrontCoverCommit {
    Written,
    Unchanged,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrontCoverInfo {
    /// Older embedded images may use a MIME type other than PNG or JPEG.
    pub format: Option<CoverFormat>,
    pub width: u32,
    pub height: u32,
    pub byte_len: usize,
}

pub struct FrontCoverPreview {
    source: LocalAudio,
    metadata: Metadata,
}

/// An owned, single-use write receipt for a specific previewed local file.
pub struct FrontCoverPlan {
    source: LocalAudio,
    original: Vec<u8>,
    replacement: Option<Vec<u8>>,
    change: FrontCoverChange,
}

impl FrontCoverPlan {
    pub fn change(&self) -> FrontCoverChange {
        self.change
    }

    /// Only call after explicit confirmation of this plan. Verify even for a
    /// no-op; publish a changed file by syncing and replacing in the same held
    /// directory. The final check and rename are not a filesystem CAS. Mode
    /// and ownership are preserved; ACLs and other xattrs are not copied.
    pub fn commit(mut self) -> io::Result<FrontCoverCommit> {
        if let Some(bytes) = self.replacement {
            self.source.replace_metadata(&self.original, &bytes)?;
            Ok(FrontCoverCommit::Written)
        } else {
            self.source.verify_metadata(&self.original)?;
            Ok(FrontCoverCommit::Unchanged)
        }
    }
}

/// Inspect a single whole local FLAC; does not write or open CUE, streams,
/// archive media, symlinks or other file formats on behalf of a track.
pub fn preview(track: &Track) -> io::Result<FrontCoverPreview> {
    let path = Path::new(&track.key.uri);
    if track.cue.is_some()
        || track.key.stream.is_some()
        || track.key.range != TrackRange::default()
        || !path.is_absolute()
        || !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("flac"))
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "embedded front-cover editing supports one whole local FLAC",
        ));
    }
    let mut source = LocalAudio::open(path)?;
    let len = source.len();
    let metadata = Metadata::read(&mut source.file, len)?;
    source.verify_metadata(&metadata.bytes)?;
    Ok(FrontCoverPreview { source, metadata })
}

impl FrontCoverPreview {
    pub fn existing(&self) -> Option<FrontCoverInfo> {
        self.metadata.front_info
    }

    /// Choose an explicit action against this preview: Add requires absence;
    /// Replace requires an existing front; Remove when absent is a no-op.
    /// A byte-identical replacement is a no-op and preserves the original block.
    pub fn plan(self, edit: FrontCoverEdit) -> io::Result<FrontCoverPlan> {
        let Self { source, metadata } = self;
        let (change, replacement) = match (metadata.front, edit) {
            (None, FrontCoverEdit::Add(image)) => (
                FrontCoverChange::Add,
                Some(metadata.add(picture_bytes(image, &[], false)?)?),
            ),
            (Some(_), FrontCoverEdit::Add(_)) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "FLAC already has a front cover",
                ));
            }
            (None, FrontCoverEdit::Replace(_)) => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "FLAC has no front cover to replace",
                ));
            }
            (Some(index), FrontCoverEdit::Replace(image)) => {
                let block = metadata.blocks[index];
                let old = decode_front(&metadata.bytes[block.start + 4..block.end])?;
                if old.data == image.bytes {
                    (FrontCoverChange::Unchanged, None)
                } else {
                    let replacement = picture_bytes(image, old.description, block.last)?;
                    (
                        FrontCoverChange::Replace,
                        Some(metadata.splice(block, &replacement)?),
                    )
                }
            }
            (Some(index), FrontCoverEdit::Remove) => {
                (FrontCoverChange::Remove, Some(metadata.remove(index)?))
            }
            (None, FrontCoverEdit::Remove) => (FrontCoverChange::Unchanged, None),
        };
        Ok(FrontCoverPlan {
            source,
            original: metadata.bytes,
            replacement,
            change,
        })
    }
}

#[derive(Clone, Copy)]
struct Block {
    start: usize,
    end: usize,
    last: bool,
}

struct Metadata {
    bytes: Vec<u8>,
    blocks: Vec<Block>,
    front: Option<usize>,
    front_info: Option<FrontCoverInfo>,
}

impl Metadata {
    fn read(reader: &mut impl Read, physical_len: u64) -> io::Result<Self> {
        let mut signature = [0; 4];
        reader.read_exact(&mut signature)?;
        if &signature != b"fLaC" {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "not a native FLAC stream",
            ));
        }
        let mut result = Self {
            bytes: signature.to_vec(),
            blocks: Vec::new(),
            front: None,
            front_info: None,
        };
        for index in 0..MAX_BLOCKS {
            let mut header = [0; 4];
            reader.read_exact(&mut header)?;
            let kind = header[0] & 0x7f;
            let last = header[0] & 0x80 != 0;
            let len = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
            let start = result.bytes.len();
            let end = start + 4 + len;
            if end > MAX_METADATA_BYTES || end as u64 > physical_len {
                return Err(invalid(
                    "FLAC metadata block exceeds its file or size bound",
                ));
            }
            if (index == 0 && (kind != STREAMINFO || len != 34))
                || (index != 0 && kind == STREAMINFO)
                || kind == 127
            {
                return Err(invalid("invalid FLAC metadata block"));
            }
            result.bytes.extend(header);
            result.bytes.resize(end, 0);
            reader.read_exact(&mut result.bytes[start + 4..end])?;
            let block = Block { start, end, last };
            result.blocks.push(block);
            let body = &result.bytes[start + 4..end];
            if kind == VORBIS_COMMENT {
                validate_comments(body)?;
            }
            if kind == PICTURE && be_word(&mut &body[..])? == FRONT {
                if result.front.is_some() {
                    return Err(invalid(
                        "multiple FLAC front covers need explicit resolution",
                    ));
                }
                let front = decode_front(body)?;
                result.front = Some(index);
                result.front_info = Some(front.info);
            }
            if last {
                return Ok(result);
            }
        }
        Err(invalid("too many FLAC metadata blocks"))
    }

    fn splice(&self, block: Block, bytes: &[u8]) -> io::Result<Vec<u8>> {
        let len = self.bytes.len() - (block.end - block.start) + bytes.len();
        if len > MAX_METADATA_BYTES {
            return Err(invalid("edited FLAC metadata exceeds 64 MiB"));
        }
        let mut edited = Vec::with_capacity(len);
        edited.extend_from_slice(&self.bytes[..block.start]);
        edited.extend_from_slice(bytes);
        edited.extend_from_slice(&self.bytes[block.end..]);
        Ok(edited)
    }

    fn add(&self, mut bytes: Vec<u8>) -> io::Result<Vec<u8>> {
        let &last = self.blocks.last().expect("validated STREAMINFO");
        if self.blocks.len() >= MAX_BLOCKS {
            return Err(invalid("too many FLAC metadata blocks after cover edit"));
        }
        if self.blocks.len() > 1 {
            // Insert before the final block so no unrelated block header changes.
            self.splice(
                Block {
                    end: last.start,
                    ..last
                },
                &bytes,
            )
        } else {
            bytes[0] |= 0x80;
            let mut updated = self.splice(
                Block {
                    start: last.end,
                    ..last
                },
                &bytes,
            )?;
            updated[last.start] &= 0x7f;
            Ok(updated)
        }
    }

    fn remove(&self, index: usize) -> io::Result<Vec<u8>> {
        let block = self.blocks[index];
        let mut edited = self.splice(block, &[])?;
        if block.last {
            edited[self.blocks[index - 1].start] |= 0x80;
        }
        Ok(edited)
    }
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn word(input: &mut &[u8]) -> io::Result<[u8; 4]> {
    let (word, rest) = input
        .split_first_chunk::<4>()
        .ok_or_else(|| invalid("truncated FLAC metadata field"))?;
    *input = rest;
    Ok(*word)
}

fn be_word(input: &mut &[u8]) -> io::Result<u32> {
    word(input).map(u32::from_be_bytes)
}

fn field<'a>(input: &mut &'a [u8], len: u32) -> io::Result<&'a [u8]> {
    let (field, rest) = input
        .split_at_checked(len as usize)
        .ok_or_else(|| invalid("FLAC metadata field exceeds its block"))?;
    *input = rest;
    Ok(field)
}

fn validate_comments(mut body: &[u8]) -> io::Result<()> {
    let vendor_len = u32::from_le_bytes(word(&mut body)?);
    field(&mut body, vendor_len)?;
    let count = u32::from_le_bytes(word(&mut body)?);
    if count as usize > body.len() / 4 {
        return Err(invalid("invalid FLAC comment count"));
    }
    for _ in 0..count {
        let len = u32::from_le_bytes(word(&mut body)?);
        let comment = field(&mut body, len)?;
        if let Some(at) = comment.iter().position(|&b| b == b'=') {
            let key = &comment[..at];
            if [
                b"METADATA_BLOCK_PICTURE".as_slice(),
                b"COVERART",
                b"COVERARTMIME",
            ]
            .iter()
            .any(|kind| key.eq_ignore_ascii_case(kind))
            {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "legacy FLAC comment artwork must be resolved separately",
                ));
            }
        }
    }
    if !body.is_empty() {
        return Err(invalid("unexpected data after FLAC comments"));
    }
    Ok(())
}

struct Front<'a> {
    data: &'a [u8],
    description: &'a [u8],
    info: FrontCoverInfo,
}

fn decode_front(mut input: &[u8]) -> io::Result<Front<'_>> {
    if be_word(&mut input)? != FRONT {
        return Err(invalid("not a FLAC front-cover block"));
    }
    let mime_len = be_word(&mut input)?;
    let mime = field(&mut input, mime_len)?;
    let desc_len = be_word(&mut input)?;
    let description = field(&mut input, desc_len)?;
    let width = be_word(&mut input)?;
    let height = be_word(&mut input)?;
    be_word(&mut input)?; // Color depth.
    be_word(&mut input)?; // Palette size.
    let size = be_word(&mut input)?;
    let data = field(&mut input, size)?;
    if !input.is_empty() {
        return Err(invalid("unexpected data after FLAC front cover"));
    }
    let format = match mime {
        b"image/png" => Some(CoverFormat::Png),
        b"image/jpeg" => Some(CoverFormat::Jpeg),
        _ => None,
    };
    Ok(Front {
        data,
        description,
        info: FrontCoverInfo {
            format,
            width,
            height,
            byte_len: data.len(),
        },
    })
}

fn picture_bytes(image: CoverImage, description: &[u8], last: bool) -> io::Result<Vec<u8>> {
    let mime = image.format.mime().as_bytes();
    let length = 32 + mime.len() + description.len() + image.bytes.len();
    if length > MAX_BLOCK_BYTES {
        return Err(invalid(
            "front cover exceeds the FLAC picture block size limit",
        ));
    }
    let mut bytes = Vec::with_capacity(length + 4);
    bytes.push(PICTURE | if last { 0x80 } else { 0 });
    bytes.extend_from_slice(&(length as u32).to_be_bytes()[1..]);
    bytes.extend_from_slice(&FRONT.to_be_bytes());
    for field in [mime, description] {
        bytes.extend_from_slice(&(field.len() as u32).to_be_bytes());
        bytes.extend_from_slice(field);
    }
    for number in [
        image.dimensions.width,
        image.dimensions.height,
        image.dimensions.depth,
        image.dimensions.colors,
        image.bytes.len() as u32,
    ] {
        bytes.extend_from_slice(&number.to_be_bytes());
    }
    bytes.extend(image.bytes);
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_plugin_api::{CueRef, TagMap, TrackKey};
    use std::{
        fs,
        os::unix::fs::{symlink, MetadataExt, PermissionsExt},
        path::Path,
    };

    const AUDIO: &[u8] = b"synthetic frame payload after all metadata";
    const DESCRIPTION: &[u8] = b"Original front description";

    fn block(kind: u8, content: &[u8]) -> Vec<u8> {
        let mut bytes = vec![kind];
        bytes.extend_from_slice(&(content.len() as u32).to_be_bytes()[1..]);
        bytes.extend_from_slice(content);
        bytes
    }

    fn comments(values: &[&[u8]]) -> Vec<u8> {
        let vendor = b"Test vendor";
        let mut content = (vendor.len() as u32).to_le_bytes().to_vec();
        content.extend_from_slice(vendor);
        content.extend_from_slice(&(values.len() as u32).to_le_bytes());
        for value in values {
            content.extend_from_slice(&(value.len() as u32).to_le_bytes());
            content.extend_from_slice(value);
        }
        block(VORBIS_COMMENT, &content)
    }

    fn streaminfo() -> Vec<u8> {
        let mut content = [0; 34];
        content[..4].copy_from_slice(&[0, 16, 0, 16]);
        content[10..18].copy_from_slice(&((44_100u64 << 44) | (15 << 36)).to_be_bytes());
        block(STREAMINFO, &content)
    }

    fn cover(red: u8) -> CoverImage {
        CoverImage::from_bytes(image::png_fixture(red)).unwrap()
    }

    fn picture(kind: u8, red: u8, desc: &[u8]) -> Vec<u8> {
        let mut result = picture_bytes(cover(red), desc, false).unwrap();
        result[7] = kind;
        result
    }

    fn flac(mut chunks: Vec<Vec<u8>>) -> Vec<u8> {
        chunks.last_mut().unwrap()[0] |= 0x80;
        let mut bytes = b"fLaC".to_vec();
        bytes.extend(chunks.into_iter().flatten());
        bytes.extend_from_slice(AUDIO);
        bytes
    }

    fn track(path: &Path) -> Track {
        Track {
            key: TrackKey {
                uri: path.to_str().unwrap().to_owned(),
                stream: None,
                range: TrackRange::default(),
            },
            tags: TagMap::new(),
            sample_rate: None,
            cue: None,
        }
    }

    #[test]
    fn add_replace_remove_and_noop_preserve_exact_unrelated_blocks() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("whole.flac");
        let track = track(&path);
        let mut baseline = vec![
            streaminfo(),
            comments(&[b"TITLE=Keep exact", b"ENCODER=Physical", b"WHAT=Unrelated"]),
            picture(4, 0, b"Back picture"),
            picture(5, 90, b"Booklet"),
            block(1, &[0; 35]),
        ];
        let original = flac(baseline.clone());
        fs::write(&path, &original)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640))?;
        let initial = fs::metadata(&path)?;
        assert!(preview(&track)?.existing().is_none());
        assert!(preview(&track)?
            .plan(FrontCoverEdit::Replace(cover(10)))
            .is_err());
        let noop = preview(&track)?.plan(FrontCoverEdit::Remove)?;
        assert_eq!(noop.change(), FrontCoverChange::Unchanged);
        assert_eq!(noop.commit()?, FrontCoverCommit::Unchanged);
        assert_eq!(fs::metadata(&path)?.ino(), initial.ino());

        let add = preview(&track)?.plan(FrontCoverEdit::Add(cover(5)))?;
        assert_eq!(add.change(), FrontCoverChange::Add);
        assert_eq!(fs::read(&path)?, original);
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        assert_eq!(add.commit()?, FrontCoverCommit::Written);
        baseline.insert(4, picture(3, 5, b""));
        assert_eq!(fs::read(&path)?, flac(baseline.clone()));
        let front = preview(&track)?.existing().unwrap();
        assert_eq!(
            (front.width, front.height, front.format),
            (1, 1, Some(CoverFormat::Png))
        );
        assert!(preview(&track)?
            .plan(FrontCoverEdit::Add(cover(33)))
            .is_err());
        let unchanged = preview(&track)?.plan(FrontCoverEdit::Replace(cover(5)))?;
        let added = fs::metadata(&path)?;
        assert_eq!(unchanged.change(), FrontCoverChange::Unchanged);
        assert_eq!(unchanged.commit()?, FrontCoverCommit::Unchanged);
        assert_eq!(fs::metadata(&path)?.ino(), added.ino());

        baseline[4] = picture(3, 5, DESCRIPTION);
        fs::write(&path, flac(baseline.clone()))?;
        let change = preview(&track)?.plan(FrontCoverEdit::Replace(cover(99)))?;
        assert_eq!(change.change(), FrontCoverChange::Replace);
        assert_eq!(change.commit()?, FrontCoverCommit::Written);
        baseline[4] = picture(3, 99, DESCRIPTION);
        assert_eq!(fs::read(&path)?, flac(baseline));
        let remove = preview(&track)?.plan(FrontCoverEdit::Remove)?;
        assert_eq!(remove.change(), FrontCoverChange::Remove);
        assert_eq!(remove.commit()?, FrontCoverCommit::Written);
        assert_eq!(fs::read(&path)?, original);
        let actual = fs::metadata(&path)?;
        assert_eq!(
            (actual.uid(), actual.gid(), actual.mode()),
            (initial.uid(), initial.gid(), initial.mode())
        );
        Ok(())
    }

    #[test]
    fn streaminfo_only_and_terminal_front_flags_remain_valid() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("last.flac");
        let base = flac(vec![streaminfo()]);
        fs::write(&path, &base)?;
        let track = track(&path);
        let plan = preview(&track)?.plan(FrontCoverEdit::Add(cover(10)))?;
        assert_eq!(plan.commit()?, FrontCoverCommit::Written);
        assert_eq!(
            fs::read(&path)?,
            flac(vec![streaminfo(), picture(3, 10, b"")])
        );
        preview(&track)?.plan(FrontCoverEdit::Remove)?.commit()?;
        assert_eq!(fs::read(&path)?, base);
        Ok(())
    }

    #[test]
    fn duplicate_legacy_virtual_and_redirected_sources_refuse_without_writes() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("safe.flac");
        let media = track(&path);
        let duplicate = flac(vec![streaminfo(), picture(3, 10, b""), picture(3, 93, b"")]);
        fs::write(&path, &duplicate)?;
        assert!(preview(&media).is_err());
        assert_eq!(fs::read(&path)?, duplicate);
        let legacy = flac(vec![
            streaminfo(),
            comments(&[b"METADATA_BLOCK_PICTURE=legacy"]),
        ]);
        fs::write(&path, &legacy)?;
        assert!(preview(&media).is_err());
        assert_eq!(fs::read(&path)?, legacy);

        let original = flac(vec![streaminfo()]);
        fs::write(&path, &original)?;
        let mut virtual_track = media.clone();
        virtual_track.key.range = TrackRange::new(0, Some(16))?;
        assert!(preview(&virtual_track).is_err());
        virtual_track = media.clone();
        virtual_track.cue = Some(CueRef {
            sheet_uri: "/synthetic/album.cue".into(),
            number: 1,
            embedded: false,
        });
        assert!(preview(&virtual_track).is_err());
        virtual_track = media.clone();
        virtual_track.key.stream = Some(0);
        assert!(preview(&virtual_track).is_err());
        virtual_track.key.uri = "https://example.invalid/synthetic.flac".into();
        assert!(preview(&virtual_track).is_err());

        let alias = dir.path().join("alias.flac");
        symlink(&path, &alias)?;
        assert!(preview(&track(&alias)).is_err());
        let parent_alias = dir.path().join("alias");
        symlink(dir.path(), &parent_alias)?;
        assert!(preview(&track(&parent_alias.join("safe.flac"))).is_err());

        let planned = preview(&media)?.plan(FrontCoverEdit::Add(cover(12)))?;
        let substitute = dir.path().join("substitute.flac");
        fs::write(&substitute, &original)?;
        fs::rename(&substitute, &path)?;
        assert!(planned.commit().is_err());
        assert_eq!(fs::read(&path)?, original);

        let noop = preview(&media)?.plan(FrontCoverEdit::Remove)?;
        let mut edited = original.clone();
        *edited.last_mut().unwrap() = b'!';
        fs::write(&path, &edited)?;
        assert!(noop.commit().is_err());
        assert_eq!(fs::read(&path)?, edited);

        let hardlink = dir.path().join("hard.flac");
        fs::hard_link(&path, &hardlink)?;
        let plan = preview(&media)?.plan(FrontCoverEdit::Add(cover(45)))?;
        assert!(plan.commit().is_err());
        assert_eq!(fs::read(&hardlink)?, edited);
        Ok(())
    }
}
