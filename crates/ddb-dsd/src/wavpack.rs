//! Native WavPack DSD storage, fast and high compression blocks.
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format, Media};
use std::{
    borrow::Cow,
    io::{self, ErrorKind, SeekFrom},
};

const MAX_BLOCK_BYTES: usize = 32 * 1024 * 1024;

pub(crate) const DSD_FLAG: u32 = 0x8000_0000;
pub(crate) fn probe(bytes: &[u8]) -> bool {
    bytes.starts_with(b"wvpk")
        && bytes
            .get(24..28)
            .and_then(|b| b.try_into().ok())
            .is_some_and(|b| u32::from_le_bytes(b) & DSD_FLAG != 0)
}
fn invalid(message: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}
fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

struct Block {
    bytes: Vec<u8>,
    total: Option<u64>,
    index: u64,
    count: usize,
    rate: u32,
    channels: usize,
    initial: bool,
    final_block: bool,
    next: u64,
}

fn read_block(source: &mut dyn Media, at: u64) -> io::Result<Block> {
    source.seek(SeekFrom::Start(at))?;
    let mut header = [0; 32];
    source.read_exact(&mut header)?;
    if !probe(&header) {
        return Err(invalid("not a WavPack DSD block"));
    }
    let version = u16::from_le_bytes([header[8], header[9]]);
    if !(0x402..=0x410).contains(&version) {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "unsupported WavPack block version",
        ));
    }
    let len = le32(&header, 4)
        .checked_sub(24)
        .filter(|n| (*n as usize) <= MAX_BLOCK_BYTES)
        .ok_or_else(|| invalid("WavPack DSD block size"))? as usize;
    let next = at
        .checked_add(32 + len as u64)
        .filter(|&end| source.byte_len().is_none_or(|n| end <= n))
        .ok_or_else(|| invalid("WavPack DSD block outside container"))?;
    let total = le32(&header, 12);
    let high = u64::from(header[11]);
    let total = (total != u32::MAX).then_some(u64::from(total) + (high << 32) - high);
    let index = u64::from(le32(&header, 16)) | (u64::from(header[10]) << 32);
    let count = le32(&header, 20) as usize;
    let flags = le32(&header, 24);
    let nominal_rate = [
        6000, 8000, 9600, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000, 64000, 88200,
        96000, 192000, 0u32,
    ][((flags >> 23) & 15) as usize];
    let mono = flags & 4 != 0;
    let duplicate = flags & 0x4000_0000 != 0 && !mono;
    let internal = if mono || duplicate { 1 } else { 2 };
    let channels = if mono { 1 } else { 2 };
    let mut metadata = vec![0; len];
    source.read_exact(&mut metadata)?;
    let mut off = 0;
    let mut native = None;
    let mut rate_override = None;
    while off < metadata.len() {
        let id = *metadata
            .get(off)
            .ok_or_else(|| invalid("WavPack metadata ID"))?;
        let size = *metadata
            .get(off + 1)
            .ok_or_else(|| invalid("WavPack metadata size"))?;
        off += 2;
        let mut words = usize::from(size);
        if id & 128 != 0 {
            let hi = metadata
                .get(off..off + 2)
                .ok_or_else(|| invalid("WavPack long metadata size"))?;
            words |= usize::from(hi[0]) << 8 | usize::from(hi[1]) << 16;
            off += 2;
        }
        let bytes = words * 2;
        let actual = bytes
            .checked_sub(usize::from(id & 64 != 0))
            .ok_or_else(|| invalid("WavPack metadata odd length"))?;
        let data = metadata
            .get(off..off + actual)
            .ok_or_else(|| invalid("WavPack metadata exceeds block"))?;
        off = off
            .checked_add(bytes)
            .filter(|&n| n <= metadata.len())
            .ok_or_else(|| invalid("WavPack metadata padding"))?;
        match id & 63 {
            14 => {
                let prefix = data
                    .get(..2)
                    .ok_or_else(|| invalid("WavPack DSD metadata header"))?;
                let factor = 1u32
                    .checked_shl(u32::from(prefix[0]))
                    .ok_or_else(|| invalid("WavPack DSD multiplier"))?;
                if native.replace((&data[2..], factor, prefix[1])).is_some() {
                    return Err(invalid("duplicate WavPack DSD payload"));
                }
            }
            0x27 if data.len() == 3 => {
                rate_override = Some(u32::from_le_bytes([data[0], data[1], data[2], 0]))
            }
            _ => {}
        }
    }
    let (data, factor, mode) = native.ok_or_else(|| invalid("missing WavPack DSD payload"))?;
    let decoded_len = count
        .checked_mul(internal)
        .filter(|&n| n != 0 && n <= MAX_BLOCK_BYTES)
        .ok_or_else(|| invalid("WavPack DSD decoded block size"))?;
    let data = match mode {
        0 if decoded_len == data.len() => Cow::Borrowed(data),
        0 => return Err(invalid("WavPack DSD byte count mismatch")),
        1 => Cow::Owned(crate::wavpack_fast::decode(
            data,
            decoded_len,
            internal == 2,
        )?),
        3 => Cow::Owned(crate::wavpack_high::decode(
            data,
            decoded_len,
            internal == 2,
        )?),
        _ => {
            return Err(io::Error::new(
                ErrorKind::Unsupported,
                "unknown WavPack DSD mode",
            ))
        }
    };
    let rate = rate_override
        .unwrap_or(nominal_rate)
        .checked_mul(factor)
        .and_then(|x| x.checked_mul(8))
        .filter(|&n| n != 0)
        .ok_or_else(|| invalid("WavPack DSD sample rate"))?;
    let crc = data.iter().fold(u32::MAX, |crc, &byte| {
        crc.wrapping_mul(3).wrapping_add(u32::from(byte))
    });
    if crc != le32(&header, 28) {
        return Err(invalid("WavPack DSD checksum"));
    }
    let bytes = if duplicate {
        data.iter().flat_map(|&b| [b, b]).collect()
    } else {
        data.into_owned()
    };
    Ok(Block {
        bytes,
        total,
        index,
        count,
        rate,
        channels,
        initial: flags & 0x800 != 0,
        final_block: flags & 0x1000 != 0,
        next,
    })
}

struct Group {
    start: u64,
    end: u64,
    next: u64,
    rate: u32,
    channels: u16,
    bytes: Vec<u8>,
    total: Option<u64>,
}
fn group(source: &mut dyn Media, at: u64) -> io::Result<Group> {
    let lead = read_block(source, at)?;
    if !lead.initial {
        return Err(invalid("WavPack DSD group must start on an initial block"));
    }
    let mut blocks = vec![lead];
    while !blocks.last().is_some_and(|b| b.final_block) {
        if blocks.len() >= 6 {
            return Err(invalid("WavPack DSD channel group too large"));
        }
        let b = read_block(
            source,
            blocks
                .last()
                .ok_or_else(|| invalid("empty WavPack DSD group"))?
                .next,
        )?;
        if b.initial
            || b.index != blocks[0].index
            || b.count != blocks[0].count
            || b.rate != blocks[0].rate
        {
            return Err(invalid("WavPack DSD group mismatch"));
        }
        blocks.push(b);
    }
    let start = blocks[0].index * 8;
    let end = start + blocks[0].count as u64 * 8;
    let total = blocks[0].total.map(|n| n * 8);
    let rate = blocks[0].rate;
    let next = blocks
        .last()
        .ok_or_else(|| invalid("empty WavPack DSD group"))?
        .next;
    let channels = blocks.iter().map(|b| b.channels).sum::<usize>();
    if channels == 0 || channels > 6 {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "unsupported WavPack DSD channel count",
        ));
    }
    let count = blocks[0].count;
    let mut bytes = Vec::with_capacity(count * channels);
    for i in 0..count {
        for block in &blocks {
            bytes.extend_from_slice(&block.bytes[i * block.channels..(i + 1) * block.channels]);
        }
    }
    Ok(Group {
        start,
        end,
        next,
        rate,
        channels: channels as u16,
        bytes,
        total,
    })
}

pub(crate) fn open(mut source: Box<dyn Media>) -> io::Result<Box<dyn Decoder>> {
    let group = group(source.as_mut(), 0)?;
    if group.start != 0 || group.total.is_some_and(|n| n < group.end) {
        return Err(invalid("invalid WavPack DSD initial position"));
    }
    let format = Format {
        rate: group.rate,
        channels: group.channels,
        channel_mask: match group.channels {
            1 => 4,
            2 => 3,
            _ => 0,
        },
        encoding: Encoding::DsdMsb,
    };
    Ok(Box::new(WavPackDsd {
        source,
        format,
        total: group.total,
        group,
        pos: 0,
        anchors: vec![(0, 0)],
    }))
}

// Scan group headers and jump over compressed payload. A cold long seek
// must decode only its destination group, not the preceding DSD audio.
fn group_extent(source: &mut dyn Media, mut at: u64, start: u64) -> io::Result<(u64, u64)> {
    let mut samples = None;
    for i in 0..6 {
        let mut header = [0; 32];
        source.seek(SeekFrom::Start(at))?;
        source.read_exact(&mut header)?;
        let flags = le32(&header, 24);
        let index = u64::from(le32(&header, 16)) | (u64::from(header[10]) << 32);
        let count = u64::from(le32(&header, 20));
        if !probe(&header) || (flags & 0x800 != 0) != (i == 0) || index * 8 != start
            || count == 0 || samples.is_some_and(|old| old != count)
        {
            return Err(invalid("inconsistent WavPack DSD seek group headers"));
        }
        samples = Some(count);
        let payload = le32(&header, 4).checked_sub(24).filter(|&size| size as usize <= MAX_BLOCK_BYTES)
            .ok_or_else(|| invalid("invalid WavPack DSD group extent"))?;
        at = at.checked_add(32 + u64::from(payload)).filter(|&end| source.byte_len().is_none_or(|n| end <= n))
            .ok_or_else(|| invalid("WavPack DSD seek group outside file"))?;
        if flags & 0x1000 != 0 { return Ok((start + count * 8, at)); }
    }
    Err(invalid("WavPack DSD seek group exceeds channel limit"))
}

struct WavPackDsd {
    source: Box<dyn Media>,
    format: Format,
    total: Option<u64>,
    group: Group,
    pos: u64,
    anchors: Vec<(u64, u64)>,
}
impl WavPackDsd {
    fn seek_group(&mut self, pos: u64) -> io::Result<()> {
        if (self.group.start..self.group.end).contains(&pos) { return Ok(()); }
        let anchor = self.anchors.partition_point(|&(sample, _)| sample <= pos) - 1;
        let (mut sample, mut offset) = self.anchors[anchor];
        for _ in 0..1_000_000 {
            let (end, next) = group_extent(self.source.as_mut(), offset, sample)?;
            if end > pos {
                let next = group(self.source.as_mut(), offset)?;
                if next.start != sample || next.end != end
                    || next.rate != self.format.rate || next.channels != self.format.channels {
                    return Err(invalid("WavPack DSD seek landed in an incompatible group"));
                }
                self.group = next;
                return Ok(());
            }
            if self.total.is_some_and(|n| end >= n) {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "WavPack DSD seek past source"));
            }
            if self.anchors.last().is_none_or(|&(seen, _)| seen < end) {
                self.anchors.push((end, next));
            }
            sample = end;
            offset = next;
        }
        Err(io::Error::new(io::ErrorKind::Unsupported, "WavPack DSD seek index exceeds block budget"))
    }

    fn find(&mut self, pos: u64) -> io::Result<()> {
        if pos < self.group.start {
            let anchor = self.anchors.partition_point(|&(sample, _)| sample <= pos) - 1;
            self.group = group(self.source.as_mut(), self.anchors[anchor].1)?;
        }
        while pos >= self.group.end {
            let next = self.group.end;
            let at = self.group.next;
            let next_group = group(self.source.as_mut(), at)?;
            if next_group.start != next
                || next_group.rate != self.format.rate
                || next_group.channels != self.format.channels
                || self.total.is_some_and(|n| n < next_group.end)
            {
                return Err(invalid("inconsistent WavPack DSD stream"));
            }
            if self
                .anchors
                .last()
                .is_some_and(|&(sample, _)| sample < next)
            {
                self.anchors.push((next, at));
            }
            self.group = next_group;
        }
        Ok(())
    }
}
impl Decoder for WavPackDsd {
    fn source_codec(&self) -> Option<ddb_plugin_api::SourceCodec> { Some(ddb_plugin_api::SourceCodec::Dsd) }
    fn format(&self) -> Format {
        self.format
    }
    fn total_frames(&self) -> Option<u64> {
        self.total
    }
    fn position(&self) -> u64 {
        self.pos
    }
    fn seek(&mut self, pos: u64) -> io::Result<()> {
        if self.total.is_some_and(|n| pos > n) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "WavPack DSD seek past source",
            ));
        }
        if self.total != Some(pos) {
            self.seek_group(pos)?;
        }
        self.pos = pos;
        Ok(())
    }
    fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
        let AudioMut::Dsd(out) = dst else {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "WavPack DSD output buffer required",
            ));
        };
        if self.total == Some(self.pos) {
            return Ok(0);
        }
        let ch = usize::from(self.format.channels);
        if out.len() < ch {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "no WavPack DSD channel group fits",
            ));
        }
        let max = (out.len() / ch).min(16_384) as u64 * 8;
        let n = self.total.map_or(max, |total| max.min(total - self.pos)) as usize;
        let mut done = 0;
        while done < n.div_ceil(8) {
            let p = self.pos + done as u64 * 8;
            self.find(p)?;
            let shift = (p % 8) as usize;
            let off = ((p - self.group.start) / 8) as usize * ch;
            let mut bytes = [0; 6];
            bytes[..ch].copy_from_slice(&self.group.bytes[off..off + ch]);
            if shift != 0
                && p + 8 <= self.total.unwrap_or(u64::MAX)
                && off + ch == self.group.bytes.len()
            {
                self.find(self.group.end)?;
            }
            for c in 0..ch {
                let b = if self.group.start > p {
                    self.group.bytes[c]
                } else {
                    self.group.bytes.get(off + ch + c).copied().unwrap_or(0)
                };
                let v = if shift != 0 {
                    (bytes[c] << shift) | (b >> (8 - shift))
                } else {
                    bytes[c]
                };
                let rem = n - done * 8;
                let mask = 0xff << (8 - rem.min(8));
                out[done * ch + c] = (v & mask) | (0x69 & !mask);
            }
            done += 1;
        }
        self.pos += n as u64;
        Ok(n)
    }
}
