//! Bounded, lazy indexing of framed DST in a DSDIFF sound-data chunk.

use crate::{
    dst::{self, BYTES_PER_CHANNEL},
    raw::{chunk, get},
};
use ddb_plugin_api::{Format, Media};
use std::io::{self, ErrorKind, SeekFrom};

const MAX_FRAME_BYTES: u64 = 131_072;
// More than 3.5 hours at 75 fps, without allocating from FRTE on open.
const MAX_FRAMES: u32 = 1_000_000;
const FRAME_RATE: u16 = 75;

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, reason)
}

/// DSDIFF 1.5, section 3.4.3: MSB-first polynomial remainder on the
/// decoded bytes, zero start and no final complement.
fn crc32(decoded: &[u8]) -> u32 {
    decoded.iter().fold(0, |mut remainder, &byte| {
        remainder ^= u32::from(byte) << 24;
        for _ in 0..8 {
            remainder = (remainder << 1) ^ if remainder >> 31 != 0 { 0x8000_0011 } else { 0 };
        }
        remainder
    })
}

#[derive(Clone, Copy)]
struct Frame {
    offset: u64,
    length: usize,
    checksum: Option<u32>,
}

pub(super) struct DffDst {
    channels: usize,
    bytes_per_channel: usize,
    total: u32,
    limit: u64,
    cursor: u64,
    // Trust ranges checked within the sound-data chunk rather than
    // taking unvalidated offsets from the optional DSTI chunk.
    frames: Vec<Frame>,
    crc_present: Option<bool>,
    cached: Option<usize>,
    encoded: Vec<u8>,
    decoded: Vec<u8>,
}

impl DffDst {
    pub(super) fn open(
        r: &mut dyn Media,
        format: Format,
        first: u64,
        length: u64,
    ) -> io::Result<Self> {
        let bytes_per_channel = match format.rate {
            2_822_400 => BYTES_PER_CHANNEL,
            5_644_800 => BYTES_PER_CHANNEL * 2,
            11_289_600 => BYTES_PER_CHANNEL * 4,
            _ => {
                return Err(io::Error::new(
                    ErrorKind::Unsupported,
                    "unsupported DSDIFF DST sample rate",
                ))
            }
        };
        let limit = first
            .checked_add(length)
            .ok_or_else(|| invalid("DSDIFF DST chunk length"))?;
        let (id, _, len, cursor) = chunk(r, first, limit)?;
        if &id != b"FRTE" || len != 6 {
            return Err(invalid("missing DSDIFF DST frame information"));
        }
        let total = u32::from_be_bytes(get(r)?);
        if u16::from_be_bytes(get(r)?) != FRAME_RATE
            || total == 0
            || total > MAX_FRAMES
            || u64::from(total) > (limit - cursor) / 14
        {
            return Err(invalid("invalid DSDIFF DST frame geometry"));
        }
        let channels = usize::from(format.channels);
        let mut track = Self {
            channels,
            bytes_per_channel,
            total,
            limit,
            cursor,
            frames: Vec::new(),
            crc_present: None,
            cached: None,
            encoded: Vec::new(),
            decoded: vec![0; bytes_per_channel * channels],
        };
        // Reject unsupported coding at open rather than exposing a
        // decoder that cannot produce its first frame.
        track.load(r, 0)?;
        Ok(track)
    }

    pub(super) fn bits(&self) -> u64 {
        u64::from(self.total) * (self.bytes_per_channel as u64 * 8)
    }

    fn index(&mut self, r: &mut dyn Media, number: usize) -> io::Result<Frame> {
        while self.frames.len() <= number {
            let (id, offset, length, mut next) = chunk(r, self.cursor, self.limit)?;
            if &id != b"DSTF" || !(2..=MAX_FRAME_BYTES).contains(&length) {
                return Err(invalid("invalid DSDIFF DST frame chunk"));
            }
            let mut checksum = None;
            if next < self.limit {
                let (id, _, len, end) = chunk(r, next, self.limit)?;
                if &id == b"DSTC" {
                    if len != 4 {
                        return Err(invalid("invalid DSDIFF DST frame checksum size"));
                    }
                    checksum = Some(u32::from_be_bytes(get(r)?));
                    next = end;
                } else if &id != b"DSTF" {
                    return Err(invalid("unexpected DSDIFF DST subchunk"));
                }
            }
            let last = self.frames.len() + 1 == self.total as usize;
            if last != (next == self.limit) {
                return Err(invalid("DSDIFF DST frame count mismatch"));
            }
            let crc_present = checksum.is_some();
            if self
                .crc_present
                .is_some_and(|previous| previous != crc_present)
            {
                return Err(invalid("inconsistent DSDIFF DST checksums"));
            }
            self.crc_present = Some(crc_present);
            self.frames.push(Frame {
                offset,
                length: length as usize,
                checksum,
            });
            self.cursor = next;
        }
        Ok(self.frames[number])
    }

    fn load(&mut self, r: &mut dyn Media, number: usize) -> io::Result<()> {
        if self.cached == Some(number) {
            return Ok(());
        }
        let frame = self.index(r, number)?;
        self.cached = None;
        self.encoded.resize(frame.length, 0);
        r.seek(SeekFrom::Start(frame.offset))?;
        r.read_exact(&mut self.encoded)?;
        dst::decode(&self.encoded, self.channels, &mut self.decoded)?;
        if frame
            .checksum
            .is_some_and(|crc| crc != crc32(&self.decoded))
        {
            return Err(invalid("DSDIFF DST frame checksum mismatch"));
        }
        self.cached = Some(number);
        Ok(())
    }

    pub(super) fn fetch(
        &mut self,
        r: &mut dyn Media,
        first_group: u64,
        out: &mut [u8],
    ) -> io::Result<()> {
        if out.len() % self.channels != 0 {
            return Err(invalid("partial DSDIFF DST channel group"));
        }
        let mut group = first_group;
        let mut output = out;
        let groups_per_frame = self.bytes_per_channel as u64;
        while !output.is_empty() {
            let number = group / groups_per_frame;
            if number >= u64::from(self.total) {
                return Err(invalid("DSDIFF DST request past declared frames"));
            }
            self.load(r, number as usize)?;
            let first = (group % groups_per_frame) as usize * self.channels;
            let size = output.len().min(self.decoded.len() - first);
            output[..size].copy_from_slice(&self.decoded[first..first + size]);
            output = &mut output[size..];
            group += (size / self.channels) as u64;
        }
        Ok(())
    }
}
