use std::{fmt, io};

pub const MAX_COVER_INPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_DIMENSION: u32 = 8192;
const MAX_PIXELS: u32 = 16 * 1024 * 1024;
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CoverFormat {
    Png,
    Jpeg,
}

impl CoverFormat {
    pub fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Dimensions {
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub colors: u32,
}

/// Bounded PNG or JPEG bytes checked for structural validity. This checks
/// framing and dimensions, not the contents of the compressed pixel stream.
pub struct CoverImage {
    pub(super) bytes: Vec<u8>,
    pub(super) format: CoverFormat,
    pub(super) dimensions: Dimensions,
}

impl fmt::Debug for CoverImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoverImage")
            .field("byte_len", &self.bytes.len())
            .field("format", &self.format)
            .field("dimensions", &self.dimensions)
            .finish()
    }
}

impl CoverImage {
    pub fn from_bytes(bytes: Vec<u8>) -> io::Result<Self> {
        if bytes.len() > MAX_COVER_INPUT_BYTES {
            return Err(invalid("cover image exceeds 8 MiB"));
        }
        let (format, dimensions) = if bytes.starts_with(PNG) {
            (CoverFormat::Png, png(&bytes[PNG.len()..])?)
        } else if bytes.starts_with(&[0xff, 0xd8]) {
            (CoverFormat::Jpeg, jpeg(&bytes[2..])?)
        } else {
            return Err(invalid("front cover input must be PNG or JPEG"));
        };
        if dimensions.width == 0
            || dimensions.height == 0
            || dimensions.width > MAX_DIMENSION
            || dimensions.height > MAX_DIMENSION
            || dimensions.width.saturating_mul(dimensions.height) > MAX_PIXELS
        {
            return Err(invalid("cover image dimensions exceed the supported limit"));
        }
        Ok(Self {
            bytes,
            format,
            dimensions,
        })
    }

    /// Encoded PNG/JPEG bytes, not decoded pixels.
    pub fn encoded_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn into_encoded_bytes(self) -> Vec<u8> {
        self.bytes
    }

    pub fn format(&self) -> CoverFormat {
        self.format
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.dimensions.width, self.dimensions.height)
    }
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn be32(bytes: [u8; 4]) -> u32 {
    u32::from_be_bytes(bytes)
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

fn png(mut bytes: &[u8]) -> io::Result<Dimensions> {
    let invalid_png = || invalid("invalid or unsupported PNG cover structure");
    let mut image = None::<Dimensions>;
    let mut palette_needed = false;
    let mut idat = false;
    let mut idat_done = false;
    let mut compressed = 0usize;
    for index in 0..8192 {
        let (size, rest) = bytes.split_first_chunk::<4>().ok_or_else(invalid_png)?;
        let len = be32(*size) as usize;
        let Some((body_and_kind, rest)) =
            rest.split_at_checked(len.checked_add(4).ok_or_else(invalid_png)?)
        else {
            return Err(invalid_png());
        };
        let (crc, next) = rest.split_first_chunk::<4>().ok_or_else(invalid_png)?;
        let (kind, body) = body_and_kind
            .split_first_chunk::<4>()
            .ok_or_else(invalid_png)?;
        if !kind.iter().all(u8::is_ascii_alphabetic)
            || kind[2].is_ascii_lowercase()
            || crc32(body_and_kind) != be32(*crc)
        {
            return Err(invalid_png());
        }
        bytes = next;
        if idat && kind != b"IDAT" {
            idat_done = true;
        }
        match kind {
            b"IHDR" if index == 0 && len == 13 => {
                let depth = u32::from(body[8]);
                let channels = match (body[9], depth) {
                    (0 | 3, 1 | 2 | 4 | 8) | (0, 16) => 1,
                    (2, 8 | 16) => 3,
                    (4, 8 | 16) => 2,
                    (6, 8 | 16) => 4,
                    _ => return Err(invalid_png()),
                };
                if body[10] != 0 || body[11] != 0 || body[12] > 1 {
                    return Err(invalid_png());
                }
                palette_needed = body[9] == 3;
                image = Some(Dimensions {
                    width: be32(body[0..4].try_into().unwrap()),
                    height: be32(body[4..8].try_into().unwrap()),
                    depth: depth * channels,
                    colors: 0,
                });
            }
            b"PLTE" if !idat && len != 0 && len <= 768 && len % 3 == 0 => {
                let info = image.as_mut().ok_or_else(invalid_png)?;
                if info.colors != 0 || (palette_needed && len / 3 > (1 << info.depth)) {
                    return Err(invalid_png());
                }
                info.colors = (len / 3) as u32;
            }
            b"IDAT"
                if !idat_done && image.is_some_and(|info| !palette_needed || info.colors != 0) =>
            {
                idat = true;
                compressed += len;
            }
            b"IEND" if len == 0 && compressed >= 6 && bytes.is_empty() => {
                return image.ok_or_else(invalid_png);
            }
            b"acTL" | b"fcTL" | b"fdAT" => {
                return Err(invalid("animated PNG covers are unsupported"))
            }
            _ if image.is_some() && kind[0].is_ascii_lowercase() => {}
            _ => return Err(invalid_png()),
        }
    }
    Err(invalid_png())
}

fn jpeg(mut bytes: &[u8]) -> io::Result<Dimensions> {
    let invalid_jpeg = || invalid("invalid or unsupported JPEG cover structure");
    let mut image = None::<Dimensions>;
    let mut quantization = false;
    let mut huffman = false;
    let mut scans = 0;
    let mut entropy = false;
    for _ in 0..8192 {
        if entropy {
            let mut content = false;
            loop {
                let at = bytes
                    .iter()
                    .position(|&b| b == 0xff)
                    .ok_or_else(invalid_jpeg)?;
                content |= at != 0;
                bytes = &bytes[at..];
                let marker = bytes
                    .iter()
                    .position(|&b| b != 0xff)
                    .ok_or_else(invalid_jpeg)?;
                match bytes[marker] {
                    0x00 => content = true,
                    0xd0..=0xd7 => (),
                    _ => {
                        if !content {
                            return Err(invalid_jpeg());
                        }
                        break;
                    }
                }
                bytes = &bytes[marker + 1..];
            }
            entropy = false;
        }
        let code_at = bytes
            .iter()
            .position(|&b| b != 0xff)
            .ok_or_else(invalid_jpeg)?;
        if code_at == 0 {
            return Err(invalid_jpeg());
        }
        let code = bytes[code_at];
        bytes = &bytes[code_at + 1..];
        if code == 0xd9 && bytes.is_empty() && scans != 0 {
            return image.ok_or_else(invalid_jpeg);
        }
        let (len, _) = bytes.split_first_chunk::<2>().ok_or_else(invalid_jpeg)?;
        let len = usize::from(u16::from_be_bytes(*len));
        let Some((segment, rest)) = bytes.split_at_checked(len).filter(|_| len >= 2) else {
            return Err(invalid_jpeg());
        };
        bytes = rest;
        let body = &segment[2..];
        match code {
            0xc0 | 0xc2 if image.is_none() && body.len() >= 6 => {
                let channels = usize::from(body[5]);
                if body[0] != 8 || !matches!(channels, 1 | 3 | 4) || body.len() != 6 + 3 * channels
                {
                    return Err(invalid_jpeg());
                }
                image = Some(Dimensions {
                    height: u32::from(u16::from_be_bytes([body[1], body[2]])),
                    width: u32::from(u16::from_be_bytes([body[3], body[4]])),
                    depth: 8 * channels as u32,
                    colors: 0,
                });
            }
            0xdb if body.len() >= 65 => quantization = true,
            0xc4 if body.len() >= 17 => huffman = true,
            0xda if image.is_some() && quantization && huffman && body.len() >= 6 => {
                let channels = usize::from(body[0]);
                if !(1..=4).contains(&channels) || body.len() != 4 + 2 * channels {
                    return Err(invalid_jpeg());
                }
                scans += 1;
                entropy = true;
            }
            0xdd if body.len() == 2 => (),
            0xe0..=0xef | 0xfe => (),
            _ => return Err(invalid_jpeg()),
        }
    }
    Err(invalid_jpeg())
}

#[cfg(test)]
pub(super) fn png_fixture(red: u8) -> Vec<u8> {
    fn chunk(data: &mut Vec<u8>, id: &[u8; 4], payload: &[u8]) {
        data.extend((payload.len() as u32).to_be_bytes());
        let at = data.len();
        data.extend(id);
        data.extend(payload);
        data.extend(crc32(&data[at..]).to_be_bytes());
    }
    let mut image = PNG.to_vec();
    chunk(
        &mut image,
        b"IHDR",
        &[0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0],
    );
    let row = [0, red, 0, 0, 255];
    let mut stream = vec![0x78, 0x01, 1, 5, 0, 250, 255];
    stream.extend(row);
    let (a, b) = row.into_iter().fold((1u32, 0u32), |(a, b), value| {
        let a = (a + u32::from(value)) % 65_521;
        (a, (b + a) % 65_521)
    });
    stream.extend(((b << 16) | a).to_be_bytes());
    chunk(&mut image, b"IDAT", &stream);
    chunk(&mut image, b"IEND", &[]);
    image
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_format_crc_bounds_and_complete_image_structure() -> io::Result<()> {
        let mut png = png_fixture(73);
        let image = CoverImage::from_bytes(png.clone())?;
        assert_eq!(image.format(), CoverFormat::Png);
        assert_eq!(image.dimensions(), (1, 1));
        assert!(CoverImage::from_bytes(png[..png.len() - 1].to_vec()).is_err());
        png[17] ^= 1;
        assert!(CoverImage::from_bytes(png).is_err());
        assert!(CoverImage::from_bytes(b"\xff\xd8\xff\xd9".to_vec()).is_err());
        assert!(CoverImage::from_bytes(b"GIF89a mismatched format".to_vec()).is_err());
        assert!(CoverImage::from_bytes(vec![0; MAX_COVER_INPUT_BYTES + 1]).is_err());
        Ok(())
    }
}
