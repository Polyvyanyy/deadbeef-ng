//! Identify standalone audio formats and stream APE and TTA.
use crate::{err, Source};
use ape_decoder::ApeDecoder;
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format, Media};
use oxideav_tta::{decode_frame, FrameDescriptor, StreamHeader};
use std::io::{self, BufReader, ErrorKind, Read, SeekFrom};

const MAX_PACKET: u32 = 32 * 1024 * 1024; // A little over one second of the largest supported PCM stream.
fn bad(message: &str) -> io::Error {
    err(ErrorKind::InvalidData, message)
}
fn library(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, e.to_string())
}

pub(crate) fn open(source: &mut Box<dyn Media>) -> io::Result<Option<Kind>> {
    if !source.is_seekable() {
        return Ok(None);
    }
    let mut header = [0; 10];
    let first = source.read_exact(&mut header);
    source.seek(SeekFrom::Start(0))?;
    match first {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let mut signature: [u8; 4] = header[..4]
        .try_into()
        .map_err(|_| bad("short audio header"))?;
    let mut off = 0;
    if header.starts_with(b"ID3") && header[6..].iter().all(|n| n & 0x80 == 0) {
        off = header[6..]
            .iter()
            .fold(0u64, |v, &b| (v << 7) | u64::from(b))
            + 10;
        if header[3] == 4 && header[5] & 16 != 0 {
            off += 10;
        }
        if source.byte_len().is_some_and(|n| off + 4 > n) {
            return Ok(None);
        }
        source.seek(SeekFrom::Start(off))?;
        let result = source.read_exact(&mut signature);
        source.seek(SeekFrom::Start(0))?;
        match result {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        }
    }
    Ok(match &signature {
        b"MAC " => Some(Kind::Ape),
        b"TTA1" => Some(Kind::Tta(off)),
        b"MPCK" => Some(Kind::MusepackSv8(off)),
        _ if crate::musepack_sv7::is_signature(&signature) => Some(Kind::MusepackSv7(off)),
        _ => None,
    })
}

// The optional metadata and frame widths of old Monkey Audio variants are
// not all handled by the upstream crate. Keep failures inside this adapter.
fn checked_ape<T>(f: impl FnOnce() -> ape_decoder::ApeResult<T>) -> io::Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .map_err(|_| bad("APE codec rejected the frame"))?
        .map_err(library)
}

pub enum Kind {
    Ape,
    Tta(u64),
    MusepackSv8(u64),
    MusepackSv7(u64),
}

pub fn decoder(kind: Kind, source: Box<dyn Media>) -> io::Result<Box<dyn Decoder>> {
    let (codec, format, block, total) = match kind {
        Kind::MusepackSv8(off) => return crate::musepack::open(source, off),
        Kind::MusepackSv7(off) => return crate::musepack_sv7::open(source, off),
        Kind::Ape => {
            let ape = checked_ape(|| ApeDecoder::new(BufReader::new(Source(source))))?;
            let i = ape.info();
            if i.total_frames == 0
                || i.blocks_per_frame == 0
                || i.blocks_per_frame > 2_000_000
                || i.channels > 2
                || i.is_big_endian
                || i.is_floating_point
                || !matches!(i.bits_per_sample, 8 | 16 | 24 | 32)
            {
                return Err(err(ErrorKind::Unsupported, "unsupported APE PCM layout"));
            }
            let f = spec(i.sample_rate, i.channels, i.bits_per_sample as u8);
            let block = u64::from(i.blocks_per_frame);
            let total = i.total_samples;
            let signed8 = i.is_signed_8bit;
            (
                Codec::Ape {
                    decoder: Box::new(ape),
                    signed8,
                },
                f,
                block,
                total,
            )
        }
        Kind::Tta(off) => {
            let mut r = source;
            r.seek(SeekFrom::Start(off))?;
            let mut b = [0; 22];
            r.read_exact(&mut b)?;
            if !b.starts_with(b"TTA1") || crc32fast::hash(&b[..18]) != le32(&b, 18) {
                return Err(bad("TTA header checksum"));
            }
            let header = StreamHeader {
                format: le16(&b, 4),
                channels: le16(&b, 6),
                bits_per_sample: le16(&b, 8),
                sample_rate: le32(&b, 10),
                total_samples: le32(&b, 14),
            };
            if header.format != 1
                || !(1..=6).contains(&header.channels)
                || !(16..=24).contains(&header.bits_per_sample)
                || !(1_000..=768_000).contains(&header.sample_rate)
            {
                return Err(err(ErrorKind::Unsupported, "unsupported TTA PCM layout"));
            }
            let block = u64::from(header.regular_frame_samples());
            let total = u64::from(header.total_samples);
            let count = total.div_ceil(block) as usize;
            let mut table = vec![0; count * 4];
            r.read_exact(&mut table)?;
            let mut crc = [0; 4];
            r.read_exact(&mut crc)?;
            if u32::from_le_bytes(crc) != crc32fast::hash(&table) {
                return Err(bad("TTA seek table checksum"));
            }
            let mut at = off + 26 + table.len() as u64;
            let mut frames = Vec::with_capacity(count);
            for i in 0..count {
                let disk_size = le32(&table, i * 4);
                let is_last = i + 1 == count;
                let sample_count = (total - (i as u64) * block).min(block) as u32;
                if !(4..=MAX_PACKET).contains(&disk_size) {
                    return Err(bad("TTA compressed frame length"));
                }
                frames.push(FrameDescriptor {
                    file_offset: at,
                    disk_size,
                    sample_count,
                    is_last,
                });
                at += u64::from(disk_size);
            }
            if r.byte_len().is_some_and(|n| n < at) {
                return Err(bad("TTA seek table places data outside source"));
            }
            let f = spec(
                header.sample_rate,
                header.channels,
                header.bits_per_sample as u8,
            );
            (
                Codec::Tta {
                    source: r,
                    header,
                    frames,
                    buffer: Vec::new(),
                },
                f,
                block,
                total,
            )
        }
    };
    format.validate()?;
    let mut lossless = Lossless {
        codec,
        format,
        block,
        total,
        pos: 0,
        cached: None,
        pcm: Vec::new(),
    };
    // Fail during probing when the codec cannot decode the first APE frame.
    if matches!(lossless.codec, Codec::Ape { .. }) && total != 0 {
        lossless.fetch(0)?;
    }
    Ok(Box::new(lossless))
}

fn le16(b: &[u8], n: usize) -> u16 {
    u16::from_le_bytes([b[n], b[n + 1]])
}
fn le32(b: &[u8], n: usize) -> u32 {
    u32::from_le_bytes([b[n], b[n + 1], b[n + 2], b[n + 3]])
}
fn spec(rate: u32, channels: u16, valid_bits: u8) -> Format {
    Format {
        rate,
        channels,
        channel_mask: match channels {
            1 => 4,
            2 => 3,
            _ => 0,
        },
        encoding: Encoding::S32 { valid_bits },
    }
}
enum Codec {
    Ape {
        decoder: Box<ApeDecoder<BufReader<Source>>>,
        signed8: bool,
    },
    Tta {
        source: Box<dyn Media>,
        header: StreamHeader,
        frames: Vec<FrameDescriptor>,
        buffer: Vec<u8>,
    },
}
struct Lossless {
    codec: Codec,
    format: Format,
    block: u64,
    total: u64,
    pos: u64,
    cached: Option<u32>,
    pcm: Vec<i32>,
}
impl Lossless {
    fn fetch(&mut self, frame: u32) -> io::Result<()> {
        let Encoding::S32 { valid_bits } = self.format.encoding else {
            return Err(bad("expected integer lossless format"));
        };
        let expected = (self.total - u64::from(frame) * self.block).min(self.block) as usize
            * usize::from(self.format.channels);
        match &mut self.codec {
            Codec::Ape { decoder, signed8 } => {
                let info = decoder.info();
                let bytes = usize::from(info.bytes_per_sample);
                let pcm = checked_ape(|| decoder.decode_frame(frame))?;
                if pcm.len() != expected * bytes || bytes != usize::from(valid_bits).div_ceil(8) {
                    return Err(bad("wrong APE frame size"));
                }
                self.pcm.clear();
                self.pcm.reserve(expected);
                for x in pcm.chunks_exact(bytes) {
                    let sample = match x {
                        [b] => {
                            (if *signed8 {
                                i32::from(*b as i8)
                            } else {
                                i32::from(*b) - 128
                            }) << 24
                        }
                        [a, b] => i32::from_le_bytes([0, 0, *a, *b]),
                        [a, b, c] => i32::from_le_bytes([0, *a, *b, *c]),
                        [a, b, c, d] => i32::from_le_bytes([*a, *b, *c, *d]),
                        _ => return Err(bad("invalid APE sample width")),
                    };
                    self.pcm.push(sample);
                }
            }
            Codec::Tta {
                source,
                header,
                frames,
                buffer,
            } => {
                let desc = frames
                    .get(frame as usize)
                    .ok_or_else(|| bad("TTA frame outside table"))?;
                source.seek(SeekFrom::Start(desc.file_offset))?;
                buffer.resize(desc.disk_size as usize, 0);
                source.read_exact(buffer)?;
                self.pcm = decode_frame(header, desc, buffer).map_err(library)?;
                if self.pcm.len() != expected {
                    return Err(bad("wrong TTA frame size"));
                }
                for s in &mut self.pcm {
                    let shift = 32 - valid_bits;
                    if (*s << shift) >> shift != *s {
                        return Err(bad("TTA decoded sample outside precision"));
                    }
                    *s <<= shift;
                }
            }
        }
        self.cached = Some(frame);
        Ok(())
    }
}
impl Decoder for Lossless {
    fn format(&self) -> Format {
        self.format
    }
    fn position(&self) -> u64 {
        self.pos
    }
    fn total_frames(&self) -> Option<u64> {
        Some(self.total)
    }
    fn seek(&mut self, position: u64) -> io::Result<()> {
        if position > self.total {
            return Err(err(
                ErrorKind::InvalidInput,
                "seek beyond lossless PCM length",
            ));
        }
        self.pos = position;
        Ok(())
    }
    fn read(&mut self, out: AudioMut<'_>) -> io::Result<usize> {
        let AudioMut::S32(out) = out else {
            return Err(err(ErrorKind::InvalidInput, "expected S32 output buffer"));
        };
        if self.pos == self.total {
            return Ok(0);
        }
        let ch = usize::from(self.format.channels);
        if out.len() < ch {
            return Err(err(ErrorKind::InvalidInput, "no full frame fits"));
        }
        let frame = u32::try_from(self.pos / self.block)
            .map_err(|_| bad("lossless frame index overflow"))?;
        if self.cached != Some(frame) {
            self.fetch(frame)?;
        }
        let offset = (self.pos % self.block) as usize * ch;
        let frames = ((self.pcm.len() - offset) / ch).min(out.len() / ch);
        out[..frames * ch].copy_from_slice(&self.pcm[offset..offset + frames * ch]);
        self.pos += frames as u64;
        Ok(frames)
    }
}
