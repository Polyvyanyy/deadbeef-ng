//! Inspect native FLAC artwork or explicitly edit its single embedded front cover.
mod gallery;
mod image;

use crate::guarded_audio::LocalAudio;
pub use gallery::{inspect_flac_artwork, EmbeddedFlacArtwork, EmbeddedFlacGallery};
pub use image::{CoverFormat, CoverImage, MAX_COVER_INPUT_BYTES};

use ddb_plugin_api::{Track, TrackRange};
use std::{
    io::{self, Read},
    path::Path,
};

use crate::flac_blocks::{FlacBlocks, CUESHEET, MAX_BLOCK_BYTES, PICTURE, VORBIS_COMMENT};

const FRONT: u32 = 3;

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
    pub fn commit(self) -> io::Result<FrontCoverCommit> {
        self.commit_checked(|| Ok(()))
    }

    /// Recheck the caller's live selection or other authorization immediately
    /// before replacement, after staging the file (also checks no-op edits).
    pub fn commit_checked(
        mut self,
        recheck: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<FrontCoverCommit> {
        if let Some(bytes) = self.replacement {
            self.source
                .replace_metadata_checked(&self.original, &bytes, recheck)?;
            Ok(FrontCoverCommit::Written)
        } else {
            recheck()?;
            self.source.verify_metadata(&self.original)?;
            Ok(FrontCoverCommit::Unchanged)
        }
    }
}

/// Inspect a single whole local FLAC; does not write or open CUE, streams,
/// archive media, symlinks or other file formats on behalf of a track.
pub fn preview(track: &Track) -> io::Result<FrontCoverPreview> {
    let path = whole_flac_path(track).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "embedded front-cover editing supports one whole local FLAC",
        )
    })?;
    let mut source = LocalAudio::open(path)?;
    let len = source.len();
    let metadata = Metadata::read(&mut source.file, len)?;
    source.verify_metadata(&metadata.layout.bytes)?;
    Ok(FrontCoverPreview { source, metadata })
}

fn whole_flac_path(track: &Track) -> Option<&Path> {
    let path = Path::new(&track.key.uri);
    (track.cue.is_none()
        && track.key.stream.is_none()
        && track.key.range == TrackRange::default()
        && path.is_absolute()
        && path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("flac")))
    .then_some(path)
}

impl FrontCoverPreview {
    pub fn existing(&self) -> Option<FrontCoverInfo> {
        self.metadata.front_info
    }

    /// A bounded, structurally checked PNG or JPEG for a preview decoder.
    /// Unsupported, mismatched or malformed embedded images are not exposed.
    pub fn existing_image(&self) -> Option<CoverImage> {
        let format = self.existing()?.format?;
        let block = self.metadata.layout.blocks[self.metadata.front?];
        let existing = decode_front(self.metadata.layout.body(block)).ok()?;
        if existing.data.len() > MAX_COVER_INPUT_BYTES {
            return None;
        }
        let image = CoverImage::from_bytes(existing.data.to_vec()).ok()?;
        (image.format() == format).then_some(image)
    }

    /// Choose an explicit action against this preview: Add requires absence;
    /// Replace requires an existing front; Remove when absent is a no-op.
    /// A byte-identical replacement is a no-op and preserves the original block.
    pub fn plan(self, edit: FrontCoverEdit) -> io::Result<FrontCoverPlan> {
        let Self { source, metadata } = self;
        let (change, replacement) = match (metadata.front, edit) {
            (None, FrontCoverEdit::Add(image)) => (
                FrontCoverChange::Add,
                Some(metadata.layout.add(picture_bytes(image, &[], false)?)?),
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
                let block = metadata.layout.blocks[index];
                let old = decode_front(&metadata.layout.bytes[block.start + 4..block.end])?;
                if old.data == image.bytes {
                    (FrontCoverChange::Unchanged, None)
                } else {
                    let replacement = picture_bytes(image, old.description, block.last)?;
                    (
                        FrontCoverChange::Replace,
                        Some(metadata.layout.splice(block, &replacement)?),
                    )
                }
            }
            (Some(index), FrontCoverEdit::Remove) => (
                FrontCoverChange::Remove,
                Some(metadata.layout.remove(index)?),
            ),
            (None, FrontCoverEdit::Remove) => (FrontCoverChange::Unchanged, None),
        };
        Ok(FrontCoverPlan {
            source,
            original: metadata.layout.bytes,
            replacement,
            change,
        })
    }
}

struct Metadata {
    layout: FlacBlocks,
    front: Option<usize>,
    front_info: Option<FrontCoverInfo>,
}

impl Metadata {
    fn read(reader: &mut impl Read, physical_len: u64) -> io::Result<Self> {
        let layout = FlacBlocks::read(reader, physical_len)?;
        let mut front = None;
        let mut front_info = None;
        for (index, &block) in layout.blocks.iter().enumerate() {
            let body = layout.body(block);
            if block.kind == CUESHEET {
                return Err(shared_cue());
            }
            if block.kind == VORBIS_COMMENT {
                validate_comments(body)?;
            }
            if block.kind == PICTURE && be_word(&mut &body[..])? == FRONT {
                if front.is_some() {
                    return Err(invalid(
                        "multiple FLAC front covers need explicit resolution",
                    ));
                }
                front = Some(index);
                front_info = Some(decode_front(body)?.info);
            }
        }
        Ok(Self {
            layout,
            front,
            front_info,
        })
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

fn shared_cue() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "front-cover editing does not change a shared embedded CUE image",
    )
}

fn validate_comments(body: &[u8]) -> io::Result<()> {
    crate::flac_blocks::visit_comments(body, |comment| {
        if let Some(at) = comment.iter().position(|&b| b == b'=') {
            let key = &comment[..at];
            if key.eq_ignore_ascii_case(b"CUESHEET") {
                return Err(shared_cue());
            }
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
        Ok(())
    })?;
    Ok(())
}

struct Picture<'a> {
    data: &'a [u8],
    description: &'a [u8],
    info: FrontCoverInfo,
}

fn decode_front(mut input: &[u8]) -> io::Result<Picture<'_>> {
    if be_word(&mut input)? != FRONT {
        return Err(invalid("not a FLAC front-cover block"));
    }
    decode_picture(input)
}

// The caller has already consumed the physical picture type. Keep this
// structural reader shared so gallery inspection and editing agree on framing.
fn decode_picture(mut input: &[u8]) -> io::Result<Picture<'_>> {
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
    Ok(Picture {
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
        block(crate::flac_blocks::STREAMINFO, &content)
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
    fn gallery_retains_native_order_and_distinct_ordinals_without_editing() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("gallery.flac");
        let media = track(&path);
        let original = flac(vec![
            streaminfo(),
            picture(4, 51, b"Back first"),
            comments(&[b"METADATA_BLOCK_PICTURE=not a native picture"]),
            picture(3, 51, b"Same exact image as the back"),
            picture(3, 82, b"Repeat front type"),
        ]);
        fs::write(&path, &original)?;
        let before = fs::metadata(&path)?;
        let gallery = inspect_flac_artwork(&media)?;
        assert!(!gallery.truncated);
        let kinds: Vec<_> = gallery
            .pictures
            .iter()
            .map(|art| (art.ordinal, art.picture_type))
            .collect();
        assert_eq!(kinds, [(1, 4), (2, 3), (3, 3)]);
        let images: Vec<_> = gallery
            .pictures
            .iter()
            .map(|art| art.preview.as_ref().unwrap().encoded_bytes())
            .collect();
        assert_eq!(images[0], images[1]);
        assert_eq!(images[0], image::png_fixture(51));
        assert_ne!(images[0], images[2]);
        assert!(preview(&media).is_err());
        let after = fs::metadata(&path)?;
        assert_eq!(
            (before.ino(), before.modified()?),
            (after.ino(), after.modified()?)
        );
        assert_eq!(fs::read(&path)?, original);
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn gallery_lists_unavailable_typed_pictures_and_keeps_physical_ordinals() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("partial.flac");
        let media = track(&path);
        let valid = picture(4, 51, b"");
        let mut url = 4u32.to_be_bytes().to_vec();
        url.extend_from_slice(&3u32.to_be_bytes());
        url.extend_from_slice(b"-->");
        url.extend_from_slice(&valid[12 + b"image/png".len()..]);
        let wrong_mime = {
            let mut item = picture(3, 51, b"");
            item[12..21].copy_from_slice(b"image/gif");
            item
        };
        let mut damaged = picture(4, 51, b"");
        *damaged.last_mut().unwrap() ^= 1;
        fs::write(
            &path,
            flac(vec![
                streaminfo(),
                block(PICTURE, &[0]),
                block(PICTURE, &3u32.to_be_bytes()),
                block(PICTURE, &url),
                wrong_mime,
                damaged,
                valid,
            ]),
        )?;
        let gallery = inspect_flac_artwork(&media)?;
        assert!(gallery.truncated);
        let observed: Vec<_> = gallery
            .pictures
            .iter()
            .map(|art| (art.ordinal, art.picture_type, art.preview.is_some()))
            .collect();
        assert_eq!(
            observed,
            [
                (2, 3, false),
                (3, 4, false),
                (4, 3, false),
                (5, 4, false),
                (6, 4, true)
            ]
        );
        Ok(())
    }

    #[test]
    fn gallery_caps_picture_rows_and_rejects_nonwhole_or_redirected_sources() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bounded.flac");
        let media = track(&path);
        let mut blocks = vec![streaminfo()];
        blocks.extend((0..16).map(|red| picture(4, red, b"")));
        fs::write(&path, flac(blocks.clone()))?;
        let gallery = inspect_flac_artwork(&media)?;
        assert_eq!(gallery.pictures.len(), 16);
        assert!(!gallery.truncated);
        assert!(gallery.pictures.iter().all(|art| art.preview.is_some()));
        blocks.push(picture(3, 80, b"Further block"));
        fs::write(&path, flac(blocks))?;
        let gallery = inspect_flac_artwork(&media)?;
        assert_eq!(gallery.pictures.len(), 16);
        assert_eq!(gallery.pictures.last().unwrap().ordinal, 16);
        assert!(gallery.truncated);

        let alias = dir.path().join("alias.flac");
        symlink(&path, &alias)?;
        assert!(inspect_flac_artwork(&track(&alias)).is_err());
        let alias = dir.path().join("alias-parent");
        symlink(dir.path(), &alias)?;
        assert!(inspect_flac_artwork(&track(&alias.join("bounded.flac"))).is_err());
        let mut range = media;
        range.key.range = TrackRange::new(0, Some(16))?;
        assert!(inspect_flac_artwork(&range).is_err());
        range.key.range = TrackRange::default();
        range.key.stream = Some(0);
        assert!(inspect_flac_artwork(&range).is_err());
        Ok(())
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
    fn existing_image_is_validated_and_commit_callback_can_refuse_staged_write() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("checked.flac");
        let media = track(&path);
        let expected = image::png_fixture(73);
        let original = flac(vec![streaminfo(), picture(FRONT as u8, 73, DESCRIPTION)]);
        fs::write(&path, &original)?;
        let inode = fs::metadata(&path)?.ino();
        let found = preview(&media)?.existing_image().unwrap();
        assert_eq!(found.format(), CoverFormat::Png);
        assert_eq!(found.dimensions(), (1, 1));
        assert_eq!(found.encoded_bytes(), expected);

        let plan = preview(&media)?.plan(FrontCoverEdit::Replace(cover(12)))?;
        let result = plan.commit_checked(|| {
            assert_eq!(fs::read_dir(dir.path())?.count(), 2);
            assert_eq!(fs::read(&path)?, original);
            Err(io::Error::new(io::ErrorKind::Interrupted, "row changed"))
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        assert_eq!(fs::read(&path)?, original);
        assert_eq!(fs::metadata(&path)?.ino(), inode);

        let noop = preview(&media)?.plan(FrontCoverEdit::Replace(cover(73)))?;
        assert_eq!(noop.change(), FrontCoverChange::Unchanged);
        assert!(noop.commit_checked(|| Err(invalid("stale item"))).is_err());

        let mut malformed = picture(FRONT as u8, 73, DESCRIPTION);
        *malformed.last_mut().unwrap() ^= 1;
        fs::write(&path, flac(vec![streaminfo(), malformed]))?;
        let found = preview(&media)?;
        assert!(found.existing().is_some());
        assert!(found.existing_image().is_none());
        Ok(())
    }

    #[test]
    fn embedded_cue_prevents_whole_file_cover_edit() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("shared.flac");
        for cue in [
            block(CUESHEET, &[0; 64]),
            comments(&[b"CuEsHeEt=read-only album metadata"]),
        ] {
            let original = flac(vec![streaminfo(), cue]);
            fs::write(&path, &original)?;
            assert_eq!(
                preview(&track(&path)).err().unwrap().kind(),
                io::ErrorKind::Unsupported
            );
            assert_eq!(fs::read(&path)?, original);
        }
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
