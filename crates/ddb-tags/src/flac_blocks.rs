//! Bounded native FLAC metadata layout and raw block replacement.
use std::io::{self, Read};

pub(crate) const STREAMINFO: u8 = 0;
pub(crate) const VORBIS_COMMENT: u8 = 4;
pub(crate) const CUESHEET: u8 = 5;
pub(crate) const PICTURE: u8 = 6;
const MAX_METADATA_BYTES: usize = 64 * 1024 * 1024;
const MAX_BLOCKS: usize = 4096;
pub(crate) const MAX_BLOCK_BYTES: usize = 0x00ff_ffff;

#[derive(Clone, Copy)]
pub(crate) struct Block {
    pub kind: u8,
    pub start: usize,
    pub end: usize,
    pub last: bool,
}

pub(crate) struct FlacBlocks {
    pub bytes: Vec<u8>,
    pub blocks: Vec<Block>,
}

impl FlacBlocks {
    pub fn read(reader: &mut impl Read, physical_len: u64) -> io::Result<Self> {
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
            result.blocks.push(Block {
                kind,
                start,
                end,
                last,
            });
            if last {
                return Ok(result);
            }
        }
        Err(invalid("too many FLAC metadata blocks"))
    }

    pub fn body(&self, block: Block) -> &[u8] {
        &self.bytes[block.start + 4..block.end]
    }

    pub fn splice(&self, block: Block, bytes: &[u8]) -> io::Result<Vec<u8>> {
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

    pub fn add(&self, mut bytes: Vec<u8>) -> io::Result<Vec<u8>> {
        let &last = self.blocks.last().expect("validated STREAMINFO");
        if self.blocks.len() >= MAX_BLOCKS {
            return Err(invalid("too many FLAC metadata blocks after metadata edit"));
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

    pub fn remove(&self, index: usize) -> io::Result<Vec<u8>> {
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

pub(crate) fn block_bytes(kind: u8, last: bool, body: Vec<u8>) -> io::Result<Vec<u8>> {
    if body.len() > MAX_BLOCK_BYTES {
        return Err(invalid("FLAC metadata block exceeds its size limit"));
    }
    let mut bytes = Vec::with_capacity(4 + body.len());
    bytes.push(kind | if last { 0x80 } else { 0 });
    bytes.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
    bytes.extend(body);
    Ok(bytes)
}

/// Inspect length-prefixed Vorbis comments while retaining their raw bytes.
pub(crate) fn visit_comments(
    mut body: &[u8],
    mut visit: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<&[u8]> {
    fn size(body: &mut &[u8]) -> io::Result<usize> {
        let (value, rest) = body
            .split_first_chunk::<4>()
            .ok_or_else(|| invalid("truncated FLAC comment length"))?;
        *body = rest;
        Ok(u32::from_le_bytes(*value) as usize)
    }
    fn take<'a>(body: &mut &'a [u8], length: usize) -> io::Result<&'a [u8]> {
        let (value, rest) = body
            .split_at_checked(length)
            .ok_or_else(|| invalid("FLAC comment exceeds its block"))?;
        *body = rest;
        Ok(value)
    }

    let vendor_size = size(&mut body)?;
    let vendor = take(&mut body, vendor_size)?;
    let count = size(&mut body)?;
    if count > body.len() / 4 {
        return Err(invalid("invalid FLAC comment count"));
    }
    for _ in 0..count {
        let length = size(&mut body)?;
        visit(take(&mut body, length)?)?;
    }
    if !body.is_empty() {
        return Err(invalid("unexpected data after FLAC comments"));
    }
    Ok(vendor)
}
