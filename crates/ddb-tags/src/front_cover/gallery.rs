use super::{
    be_word, decode_picture, whole_flac_path, CoverImage, FlacBlocks, LocalAudio, PICTURE,
};
use ddb_plugin_api::Track;
use std::io;

const MAX_PICTURES: usize = 16;
const MAX_PREVIEW_BYTES: usize = 4 * 1024 * 1024;
const MAX_GALLERY_BYTES: usize = 8 * 1024 * 1024;
const MAX_GALLERY_PROBE_BYTES: usize = 16 * 1024 * 1024;
const MAX_PREVIEW_DIMENSION: u32 = 4096;
const MAX_GALLERY_PIXELS: u32 = 16 * 1024 * 1024;

/// Read-only native FLAC PICTURE blocks in physical order, not tag artwork aliases.
#[derive(Debug)]
pub struct EmbeddedFlacGallery {
    pub pictures: Vec<EmbeddedFlacArtwork>,
    /// More than 16 physical picture blocks, or a block without even a readable type.
    /// Missing previews for listed blocks do not set this flag.
    pub truncated: bool,
}

#[derive(Debug)]
pub struct EmbeddedFlacArtwork {
    /// One-based physical PICTURE ordinal, including unlisted malformed blocks.
    pub ordinal: u32,
    /// Raw FLAC picture type (front = 3, back = 4).
    pub picture_type: u32,
    /// Locally embedded, structurally checked PNG/JPEG. Unavailable for links,
    /// unsupported/malformed images, or if the gallery exceeds its preview budget.
    pub preview: Option<CoverImage>,
}

/// Read a stable metadata snapshot of a whole local native FLAC. This never
/// edits metadata, issues a write receipt, reads audio frames, or follows links,
/// comment artwork, ID3 images or external providers.
pub fn inspect_flac_artwork(track: &Track) -> io::Result<EmbeddedFlacGallery> {
    let path = whole_flac_path(track).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "embedded artwork inspection supports one whole local FLAC",
        )
    })?;
    let mut source = LocalAudio::open(path)?;
    let len = source.len();
    let layout = FlacBlocks::read(&mut source.file, len)?;
    let gallery = gallery_from_layout(&layout);
    source.verify_metadata(&layout.bytes)?;
    Ok(gallery)
}

fn gallery_from_layout(layout: &FlacBlocks) -> EmbeddedFlacGallery {
    let mut gallery = EmbeddedFlacGallery {
        pictures: Vec::new(),
        truncated: false,
    };
    let mut budget = PreviewBudget {
        probe_bytes: MAX_GALLERY_PROBE_BYTES,
        encoded_bytes: MAX_GALLERY_BYTES,
        pixels: MAX_GALLERY_PIXELS,
    };
    let blocks = layout
        .blocks
        .iter()
        .copied()
        .filter(|block| block.kind == PICTURE);
    for (index, block) in blocks.enumerate() {
        if index >= MAX_PICTURES {
            gallery.truncated = true;
            break;
        }
        let mut fields = layout.body(block);
        let Ok(picture_type) = be_word(&mut fields) else {
            gallery.truncated = true;
            continue;
        };
        gallery.pictures.push(EmbeddedFlacArtwork {
            ordinal: index as u32 + 1,
            picture_type,
            preview: budget.preview(fields),
        });
    }
    gallery
}

struct PreviewBudget {
    probe_bytes: usize,
    encoded_bytes: usize,
    pixels: u32,
}

impl PreviewBudget {
    fn preview(&mut self, fields: &[u8]) -> Option<CoverImage> {
        let picture = decode_picture(fields).ok()?;
        let format = picture.info.format?; // Includes neither an external URL nor an alias.
        let len = picture.data.len();
        if len > MAX_PREVIEW_BYTES || len > self.encoded_bytes || len > self.probe_bytes {
            return None;
        }
        self.probe_bytes -= len;
        let image = CoverImage::from_bytes(picture.data.to_vec()).ok()?;
        // The image's own checked dimensions are authoritative, not the size
        // advisory stored in the FLAC metadata block.
        let (width, height) = image.dimensions();
        let pixels = width.checked_mul(height)?;
        if image.format() != format
            || width > MAX_PREVIEW_DIMENSION
            || height > MAX_PREVIEW_DIMENSION
            || pixels > self.pixels
        {
            return None;
        }
        self.pixels -= pixels;
        self.encoded_bytes -= len;
        Some(image)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::front_cover::{image, picture_bytes};

    #[test]
    fn exhausting_preview_budgets_does_not_offer_additional_pixels() -> io::Result<()> {
        let png = image::png_fixture(23);
        let len = png.len();
        let block = picture_bytes(CoverImage::from_bytes(png)?, &[], false)?;
        let fields = &block[8..];
        for mut budget in [
            PreviewBudget {
                probe_bytes: len,
                encoded_bytes: len * 2,
                pixels: 2,
            },
            PreviewBudget {
                probe_bytes: len * 2,
                encoded_bytes: len,
                pixels: 2,
            },
            PreviewBudget {
                probe_bytes: len * 2,
                encoded_bytes: len * 2,
                pixels: 1,
            },
        ] {
            assert!(budget.preview(fields).is_some());
            assert!(budget.preview(fields).is_none());
        }
        Ok(())
    }
}
