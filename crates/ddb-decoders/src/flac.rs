//! Native FLAC frames with sample-accurate seeking and integer output.
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format, Media};
use md5::{Digest, Md5};
use std::io::{self, BufReader, ErrorKind, Read, Seek, SeekFrom};

fn bad() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "invalid FLAC frame or metadata")
}
fn get<const N: usize>(r: &mut (impl Read + ?Sized)) -> io::Result<[u8; N]> {
    let mut b = [0; N];
    r.read_exact(&mut b)?;
    Ok(b)
}

/// Outcome of a FLAC STREAMINFO audio checksum check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlacMd5 {
    /// The stream does not supply a digest. Audio frames are not
    /// scanned in this case.
    NotAvailable,
    /// The complete decoded stream matches the stored digest.
    Match { digest: [u8; 16], frames: u64 },
    /// All frames decoded, but their combined digest did not match.
    Mismatch {
        expected: [u8; 16],
        actual: [u8; 16],
        frames: u64,
    },
}

fn check_cancel(cancelled: &mut dyn FnMut() -> bool) -> io::Result<()> {
    if cancelled() {
        return Err(io::Error::new(
            ErrorKind::Interrupted,
            "FLAC checksum verification cancelled",
        ));
    }
    Ok(())
}

/// Compare a native FLAC file's full original PCM with its STREAMINFO
/// MD5. The source is rewound; playlist cuts, ReplayGain and any later
/// PCM conversion do not affect the digest. Memory is bounded by
/// frame-sized decode buffers and a small hashing buffer. No seek index is cached.
///
/// Cancellation is cooperative, including inside frame reads. It
/// returns `Interrupted` and cannot preempt a blocking media read.
/// Malformed metadata, invalid frame CRCs and truncation are I/O errors,
/// not digest mismatches. A zero STREAMINFO digest is `NotAvailable`.
pub fn verify_flac_md5(
    mut source: Box<dyn Media>,
    mut cancelled: impl FnMut() -> bool,
) -> io::Result<FlacMd5> {
    check_cancel(&mut cancelled)?;
    if !source.is_seekable() {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "FLAC verification requires a seekable source",
        ));
    }
    source.seek(SeekFrom::Start(0))?;
    let mut decoder = Flac::open_with(source, false, &mut cancelled)?;
    let expected = decoder.stream_md5;
    if expected == [0; 16] {
        return Ok(FlacMd5::NotAvailable);
    }
    let Encoding::S32 { valid_bits } = decoder.format.encoding else {
        return Err(bad());
    };
    let width = usize::from(valid_bits).div_ceil(8);
    let shift = 32 - valid_bits;
    let mut frames = 0;
    let mut hash = Md5::new();
    let mut packed = [0; 4096];
    while decoder.decode_block_with(false, &mut cancelled)? {
        if decoder.block_start != frames {
            return Err(bad());
        }
        // STREAMINFO hashes the original signed interleaved samples
        // in little-endian order. Removing the output alignment with
        // an arithmetic shift preserves sign padding above 20 bits.
        for samples in decoder.block.chunks(packed.len() / width) {
            check_cancel(&mut cancelled)?;
            let bytes = &mut packed[..samples.len() * width];
            for (sample, bytes) in samples.iter().zip(bytes.chunks_exact_mut(width)) {
                bytes.copy_from_slice(&(*sample >> shift).to_le_bytes()[..width]);
            }
            hash.update(bytes);
        }
        frames = decoder.block_end;
    }
    if decoder.total.is_some_and(|known| known != frames) {
        return Err(io::Error::new(
            ErrorKind::UnexpectedEof,
            "FLAC ended before its declared sample count",
        ));
    }
    check_cancel(&mut cancelled)?;
    let actual = hash.finalize().into();
    Ok(if actual == expected {
        FlacMd5::Match {
            digest: actual,
            frames,
        }
    } else {
        FlacMd5::Mismatch {
            expected,
            actual,
            frames,
        }
    })
}

pub fn native_flac(source: &mut dyn Media) -> io::Result<bool> {
    if !source.is_seekable() {
        return Ok(false);
    }
    let mut header = [0; 26];
    let read = source.read_exact(&mut header);
    source.seek(SeekFrom::Start(0))?;
    if let Err(e) = read {
        return if e.kind() == ErrorKind::UnexpectedEof {
            Ok(false)
        } else {
            Err(e)
        };
    }
    Ok(header.starts_with(b"fLaC") && header[4] & 0x7f == 0 && header[5..8] == [0, 0, 34])
}

/// Source properties declared by native FLAC STREAMINFO. The PCM encoding
/// carries the original valid sample precision, not output-device precision.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FlacSourceInfo {
    pub format: Format,
    pub total_frames: Option<u64>,
}

/// Read only native FLAC's mandatory first metadata block, restoring the
/// original cursor even on refusal. A successful inspection does not verify
/// FLAC metadata beyond STREAMINFO, frame integrity, or playback.
pub fn inspect_native_flac_source(source: &mut dyn Media) -> io::Result<Option<FlacSourceInfo>> {
    if !source.is_seekable() {
        return Ok(None);
    }
    let at = source.stream_position()?;
    let result = (|| {
        source.rewind()?;
        match get::<4>(source) {
            Ok(magic) if &magic == b"fLaC" => {}
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        }
        let [kind, a, b, c] = get(source)?;
        if kind & 0x7f != 0 || [a, b, c] != [0, 0, 34] {
            return Err(bad());
        }
        Ok(Some(stream_info(get(source)?)?.source))
    })();
    source.seek(SeekFrom::Start(at))?;
    result
}

struct StreamInfo {
    source: FlacSourceInfo,
    max_block: usize,
    md5: [u8; 16],
}

fn stream_info(b: [u8; 34]) -> io::Result<StreamInfo> {
    let min_block = usize::from(u16::from_be_bytes([b[0], b[1]]));
    let max_block = usize::from(u16::from_be_bytes([b[2], b[3]]));
    if min_block < 16 || max_block < min_block {
        return Err(bad());
    }
    let fields = u64::from_be_bytes(b[10..18].try_into().map_err(|_| bad())?);
    let rate = (fields >> 44) as u32;
    let channels = ((fields >> 41) & 7) as u16 + 1;
    let valid_bits = ((fields >> 36) & 31) as u8 + 1;
    if valid_bits < 4 {
        return Err(bad());
    }
    let samples = fields & ((1u64 << 36) - 1);
    let channel_masks = [4, 3, 7, 0x33, 0x37, 0x3f, 0x70f, 0x63f];
    let format = Format {
        rate,
        channels,
        channel_mask: channel_masks[usize::from(channels) - 1],
        encoding: Encoding::S32 { valid_bits },
    };
    format.validate()?;
    Ok(StreamInfo {
        source: FlacSourceInfo {
            format,
            total_frames: (samples != 0).then_some(samples),
        },
        max_block,
        md5: b[18..].try_into().map_err(|_| bad())?,
    })
}

pub struct Flac {
    r: BufReader<Box<dyn Media>>,
    format: Format,
    first: u64,
    byte_pos: u64,
    file_size: Option<u64>,
    total: Option<u64>,
    stream_md5: [u8; 16],
    fixed_block: usize,
    index: Vec<(u64, u64)>,
    block: Vec<i32>,
    block_start: u64,
    block_end: u64,
    pos: u64,
}

impl Flac {
    pub fn open(source: Box<dyn Media>) -> io::Result<Self> {
        Self::open_with(source, true, &mut || false)
    }

    fn open_with(
        source: Box<dyn Media>,
        seek_index: bool,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> io::Result<Self> {
        let file_size = source.byte_len();
        let limit = file_size.unwrap_or(u64::MAX);
        let mut r = BufReader::new(source);
        if get::<4>(&mut r)? != *b"fLaC" {
            return Err(bad());
        }
        let mut pos = 4u64;
        let mut format = None;
        let (mut fixed_block, mut total) = (0, None);
        let mut index = Vec::new();
        let mut stream_md5 = [0; 16];
        loop {
            check_cancel(cancelled)?;
            let [tag, a, b, c] = get(&mut r)?;
            let n = usize::from(a) * 65536 + usize::from(b) * 256 + usize::from(c);
            let next = pos
                .checked_add(4 + n as u64)
                .filter(|p| *p <= limit)
                .ok_or_else(bad)?;
            match tag & 127 {
                0 if pos == 4 && n == 34 => {
                    let info = stream_info(get(&mut r)?)?;
                    stream_md5 = info.md5;
                    fixed_block = info.max_block;
                    total = info.source.total_frames;
                    format = Some(info.source.format);
                }
                0 => return Err(bad()),
                3 if seek_index && n % 18 == 0 && index.is_empty() => {
                    if n / 18 > 1_000_000 {
                        return Err(bad());
                    }
                    for _ in 0..n / 18 {
                        let sample = u64::from_be_bytes(get(&mut r)?);
                        let offset = u64::from_be_bytes(get(&mut r)?);
                        let _ = get::<2>(&mut r)?;
                        if sample != u64::MAX
                            && index.last().is_none_or(|&(s, o)| sample > s && offset > o)
                        {
                            index.push((sample, offset));
                        }
                    }
                }
                127 => return Err(bad()),
                _ => {
                    r.seek(SeekFrom::Start(next))?;
                }
            }
            pos = next;
            if tag & 128 != 0 {
                break;
            }
        }
        index.retain(|&(sample, offset)| {
            total.is_none_or(|n| sample < n) && offset < limit.saturating_sub(pos)
        });
        Ok(Self {
            r,
            format: format.ok_or_else(bad)?,
            first: pos,
            byte_pos: pos,
            file_size,
            total,
            stream_md5,
            fixed_block,
            index,
            block: Vec::new(),
            block_start: 0,
            block_end: 0,
            pos: 0,
        })
    }

    fn next_block(&mut self) -> io::Result<bool> {
        self.decode_block(true)
    }

    fn candidate(&mut self, start: u64, limit: u64) -> io::Result<Option<(u64, u64)>> {
        let count = (limit - start).min(32 * 1024) as usize;
        let mut bytes = vec![0; count];
        self.r.seek(SeekFrom::Start(start))?;
        self.r.read_exact(&mut bytes)?;
        for (i, _) in bytes
            .windows(2)
            .enumerate()
            .filter(|(_, x)| x[0] == 0xff && matches!(x[1], 0xf8 | 0xf9))
            .take(32)
        {
            let offset = start + i as u64;
            self.r.seek(SeekFrom::Start(offset))?;
            self.byte_pos = offset;
            // Only a complete frame whose header and body checksums match
            // may be used as a starting point.
            if self.decode_block(false).is_ok_and(|got| got) {
                return Ok(Some((self.block_start, offset - self.first)));
            }
        }
        Ok(None)
    }

    fn accelerate_seek(&mut self, target: u64, mut best: (u64, u64), upper: u64) -> (u64, u64) {
        let mut low = self.first + best.1;
        let mut high = upper;
        for _ in 0..18 {
            if high.saturating_sub(low) <= 128 * 1024 {
                break;
            }
            let mid = low + (high - low) / 2;
            match self.candidate(mid, high).ok().flatten() {
                Some((sample, offset)) if sample <= target && sample > best.0 => {
                    best = (sample, offset);
                    if target < self.block_end {
                        break;
                    }
                    low = self.first + offset + 1;
                }
                _ => high = mid,
            }
        }
        best
    }

    fn decode_block(&mut self, cache_index: bool) -> io::Result<bool> {
        self.decode_block_with(cache_index, &mut || false)
    }

    fn decode_block_with(
        &mut self,
        cache_index: bool,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> io::Result<bool> {
        check_cancel(cancelled)?;
        let offset = self.byte_pos;
        if self.file_size == Some(offset) {
            return Ok(false);
        }
        let mut start = [0];
        if self.r.read(&mut start)? == 0 {
            return Ok(false);
        }
        let mut br = Bits::new(&mut self.r, cancelled);
        br.crc(start[0]);
        let FrameHeader {
            start: frame_start,
            count,
            assign,
        } = read_frame_header(&mut br, start[0], self.format, self.fixed_block)?;
        let Encoding::S32 { valid_bits } = self.format.encoding else {
            return Err(bad());
        };
        let ch = usize::from(self.format.channels);
        let frame_end = frame_start
            .checked_add(count as u64)
            .filter(|&end| self.total.is_none_or(|n| end <= n))
            .ok_or_else(bad)?;
        let mut planar = Vec::with_capacity(ch);
        for c in 0..ch {
            let width = if assign == 9 && c == 0 || matches!(assign, 8 | 10) && c == 1 {
                valid_bits + 1
            } else {
                valid_bits
            };
            planar.push(subframe(&mut br, width, count)?);
        }
        if br.remaining != 0 && br.unsigned(br.remaining)? != 0 {
            return Err(bad());
        }
        let actual = br.crc;
        let consumed = br.bytes + 3;
        let expected = u16::from_be_bytes(get(&mut self.r)?);
        if actual != expected {
            return Err(bad());
        }
        self.byte_pos = offset.checked_add(consumed).ok_or_else(bad)?;
        self.block.clear();
        self.block.reserve(ch * count);
        let align = |sample: i64| -> io::Result<i32> {
            let shift = 32 - valid_bits;
            let n = i32::try_from(sample).map_err(|_| bad())?;
            if ((n << shift) >> shift) != n {
                return Err(bad());
            }
            Ok(n << shift)
        };
        for i in 0..count {
            if assign >= 8 {
                let (a, b) = (planar[0][i], planar[1][i]);
                let (l, r) = match assign {
                    8 => (a, a - b),
                    9 => (a + b, b),
                    _ => {
                        let mid = (a << 1) | (b & 1);
                        ((mid + b) >> 1, (mid - b) >> 1)
                    }
                };
                self.block.push(align(l)?);
                self.block.push(align(r)?);
            } else {
                for channel in &planar {
                    self.block.push(align(channel[i])?);
                }
            }
        }
        self.block_start = frame_start;
        self.block_end = frame_end;
        if cache_index && frame_start != 0 && frame_start % 16 == 0 {
            let at = self.index.partition_point(|&(s, _)| s < frame_start);
            if self.index.get(at).is_none_or(|&(s, _)| s != frame_start) {
                self.index.insert(at, (frame_start, offset - self.first));
            }
        }
        Ok(true)
    }
}

impl Decoder for Flac {
    fn format(&self) -> Format {
        self.format
    }
    fn total_frames(&self) -> Option<u64> {
        self.total
    }
    fn position(&self) -> u64 {
        self.pos
    }
    fn seek(&mut self, target: u64) -> io::Result<()> {
        if self.total.is_some_and(|n| target > n) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "FLAC seek past EOF",
            ));
        }
        if self.total == Some(target) || (self.block_start..self.block_end).contains(&target) {
            self.pos = target;
            return Ok(());
        }
        let at = self.index.partition_point(|&(s, _)| s <= target);
        let hint = at.checked_sub(1).map_or((0, 0), |i| self.index[i]);
        let upper = self
            .index
            .get(at)
            .map(|&(_, offset)| self.first + offset)
            .or(self.file_size);
        let (anchor, offset) = upper.map_or(hint, |end| self.accelerate_seek(target, hint, end));
        self.r.seek(SeekFrom::Start(self.first + offset))?;
        self.byte_pos = self.first + offset;
        let mut next = anchor;
        // A damaged optional seek point must not cause a seemingly successful
        // seek into unrelated samples. On failure, scan from the first frame.
        let mut retry = anchor != 0 || offset != 0;
        loop {
            match self.next_block() {
                Ok(true) if self.block_start == next => {
                    if target < self.block_end {
                        self.pos = target;
                        return Ok(());
                    }
                    next = self.block_end;
                }
                _ if retry => {
                    self.r.seek(SeekFrom::Start(self.first))?;
                    self.byte_pos = self.first;
                    retry = false;
                    next = 0;
                }
                Ok(false) if next == target => {
                    self.pos = target;
                    return Ok(());
                }
                Ok(false) => {
                    return Err(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "FLAC seek past EOF",
                    ))
                }
                Ok(true) => return Err(bad()),
                Err(e) => return Err(e),
            }
        }
    }
    fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
        let AudioMut::S32(dst) = dst else {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "integer PCM buffer required",
            ));
        };
        if self.total == Some(self.pos) {
            return Ok(0);
        }
        let ch = usize::from(self.format.channels);
        if dst.len() < ch {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "no full PCM frame fits",
            ));
        }
        if !(self.block_start..self.block_end).contains(&self.pos) {
            if !self.next_block()? {
                return if self.total.is_some_and(|n| self.pos < n) {
                    Err(io::Error::new(ErrorKind::UnexpectedEof, "truncated FLAC"))
                } else {
                    Ok(0)
                };
            }
            if self.block_start != self.pos {
                return Err(bad());
            }
        }
        let n = (dst.len() / ch).min((self.block_end - self.pos) as usize);
        let first = (self.pos - self.block_start) as usize * ch;
        dst[..n * ch].copy_from_slice(&self.block[first..first + n * ch]);
        self.pos += n as u64;
        Ok(n)
    }
}

struct FrameHeader {
    start: u64,
    count: usize,
    assign: u8,
}

fn read_frame_header<R: Read>(
    br: &mut Bits<'_, R>,
    first_byte: u8,
    format: Format,
    block: usize,
) -> io::Result<FrameHeader> {
    let mut crc8 = Crc8(0);
    let mut h = |byte: u8| {
        crc8.add(byte);
        byte
    };
    let a = h(first_byte);
    let flags = h(br.byte()?);
    if a != 0xff || !matches!(flags, 0xf8 | 0xf9) {
        return Err(bad());
    }
    let bs_rate = h(br.byte()?);
    let channels = h(br.byte()?);
    let Encoding::S32 { valid_bits } = format.encoding else {
        return Err(bad());
    };
    let frame_width = match (channels >> 1) & 7 {
        0 => valid_bits,
        1 => 8,
        2 => 12,
        4 => 16,
        5 => 20,
        6 => 24,
        7 => 32,
        _ => return Err(bad()),
    };
    if channels & 1 != 0 || frame_width != valid_bits {
        return Err(bad());
    }
    let assign = channels >> 4;
    let ch = usize::from(format.channels);
    if !(assign <= 7 && assign as usize + 1 == ch || (8..=10).contains(&assign) && ch == 2) {
        return Err(bad());
    }
    let head = h(br.byte()?);
    let len = if head < 128 {
        1
    } else {
        head.leading_ones() as usize
    };
    if len == 8 || len == 0 || len == 1 && head >= 128 {
        return Err(bad());
    }
    let mut number = if len == 1 {
        u64::from(head)
    } else {
        u64::from(head & (0x7f >> len))
    };
    for _ in 1..len {
        let b = h(br.byte()?);
        if b & 0xc0 != 0x80 {
            return Err(bad());
        }
        number = (number << 6) | u64::from(b & 0x3f);
    }
    let minimum = [0, 0, 1 << 7, 1 << 11, 1 << 16, 1 << 21, 1 << 26, 1 << 31];
    if number < minimum[len] || (flags == 0xf8 && number >= 1 << 31) {
        return Err(bad());
    }
    let count = match bs_rate >> 4 {
        0 => return Err(bad()),
        1 => 192,
        2..=5 => 576usize << ((bs_rate >> 4) - 2),
        6 => usize::from(h(br.byte()?)) + 1,
        7 => {
            let hi = h(br.byte()?);
            let lo = h(br.byte()?);
            usize::from(u16::from_be_bytes([hi, lo])) + 1
        }
        code => 256usize << (code - 8),
    };
    if count > block {
        return Err(bad());
    }
    let rate = match bs_rate & 15 {
        0 => format.rate,
        1 => 88_200,
        2 => 176_400,
        3 => 192_000,
        4 => 8_000,
        5 => 16_000,
        6 => 22_050,
        7 => 24_000,
        8 => 32_000,
        9 => 44_100,
        10 => 48_000,
        11 => 96_000,
        12 => u32::from(h(br.byte()?)) * 1000,
        13 | 14 => {
            let hi = h(br.byte()?);
            let lo = h(br.byte()?);
            u32::from(u16::from_be_bytes([hi, lo])) * if bs_rate & 15 == 14 { 10 } else { 1 }
        }
        _ => return Err(bad()),
    };
    if rate != format.rate || br.byte()? != crc8.0 {
        return Err(bad());
    }
    let frame_start = if flags == 0xf9 {
        number
    } else {
        number.checked_mul(block as u64).ok_or_else(bad)?
    };
    Ok(FrameHeader {
        start: frame_start,
        count,
        assign,
    })
}

/// Geometry from a bare STREAMINFO block carried in Matroska CodecPrivate.
/// Packet timestamps are only hints; the checked frame header carries the
/// exact sample number or fixed-block index.
pub(super) struct PacketGeometry {
    format: Format,
    block: usize,
}

impl PacketGeometry {
    pub(super) fn from_streaminfo(data: &[u8]) -> io::Result<Self> {
        let b: &[u8; 34] = data.try_into().map_err(|_| bad())?;
        let min = usize::from(u16::from_be_bytes([b[0], b[1]]));
        let block = usize::from(u16::from_be_bytes([b[2], b[3]]));
        let coded = u64::from_be_bytes(b[10..18].try_into().unwrap());
        let bits = ((coded >> 36) & 31) as u8 + 1;
        if min < 16 || block < min || bits < 4 {
            return Err(bad());
        }
        let format = Format {
            rate: (coded >> 44) as u32,
            channels: ((coded >> 41) & 7) as u16 + 1,
            channel_mask: 0,
            encoding: Encoding::S32 { valid_bits: bits },
        };
        format.validate()?;
        Ok(Self { format, block })
    }

    pub(super) fn largest_block(&self) -> u64 {
        self.block as u64
    }

    pub(super) fn frame(&self, packet: &[u8]) -> io::Result<(u64, usize)> {
        let (&first, mut tail) = packet.split_first().ok_or_else(bad)?;
        let mut not_cancelled = || false;
        let header = read_frame_header(
            &mut Bits::new(&mut tail, &mut not_cancelled),
            first,
            self.format,
            self.block,
        )?;
        Ok((header.start, header.count))
    }
}

struct Crc8(u8);
impl Crc8 {
    fn add(&mut self, b: u8) {
        self.0 ^= b;
        for _ in 0..8 {
            self.0 = (self.0 << 1) ^ if self.0 & 0x80 != 0 { 0x07 } else { 0 };
        }
    }
}

struct Bits<'a, R> {
    r: &'a mut R,
    cancelled: &'a mut dyn FnMut() -> bool,
    pending: u8,
    remaining: u8,
    crc: u16,
    bytes: u64,
}
impl<'a, R: Read> Bits<'a, R> {
    fn new(r: &'a mut R, cancelled: &'a mut dyn FnMut() -> bool) -> Self {
        Self {
            r,
            cancelled,
            pending: 0,
            remaining: 0,
            crc: 0,
            bytes: 0,
        }
    }
    fn crc(&mut self, b: u8) {
        self.crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            self.crc = (self.crc << 1) ^ if self.crc & 0x8000 != 0 { 0x8005 } else { 0 };
        }
    }
    fn byte(&mut self) -> io::Result<u8> {
        if self.bytes & 4095 == 0 {
            check_cancel(self.cancelled)?;
        }
        let [b] = get(self.r)?;
        self.crc(b);
        self.bytes += 1;
        Ok(b)
    }
    fn unsigned(&mut self, mut n: u8) -> io::Result<u64> {
        let mut v = 0;
        while n > 0 {
            if self.remaining == 0 {
                self.pending = self.byte()?;
                self.remaining = 8;
            }
            let k = n.min(self.remaining);
            self.remaining -= k;
            n -= k;
            v = (v << k) | (u64::from(self.pending >> self.remaining) & ((1 << k) - 1));
        }
        Ok(v)
    }
    fn signed(&mut self, n: u8) -> io::Result<i64> {
        if n == 0 {
            return Ok(0);
        }
        let v = self.unsigned(n)?;
        Ok(((v << (64 - n)) as i64) >> (64 - n))
    }
    fn unary(&mut self, max: u64) -> io::Result<u64> {
        let mut n = 0;
        while self.unsigned(1)? == 0 {
            n += 1;
            if n > max {
                return Err(bad());
            }
        }
        Ok(n)
    }
}

fn subframe(b: &mut Bits<'_, impl Read>, width: u8, n: usize) -> io::Result<Vec<i64>> {
    let header = b.unsigned(8)? as u8;
    if header & 128 != 0 {
        return Err(bad());
    }
    let wasted = if header & 1 != 0 {
        (b.unary(u64::from(width - 2))? + 1) as u8
    } else {
        0
    };
    let width = width - wasted;
    let mut values = Vec::with_capacity(n);
    let kind = (header >> 1) & 63;
    if kind == 0 {
        values.resize(n, b.signed(width)?);
    } else if kind == 1 {
        for _ in 0..n {
            values.push(b.signed(width)?);
        }
    } else {
        let order = match kind {
            8..=12 => usize::from(kind - 8),
            32..=63 => usize::from(kind - 31),
            _ => return Err(bad()),
        };
        if order > n {
            return Err(bad());
        }
        for _ in 0..order {
            values.push(b.signed(width)?);
        }
        let fixed: &[&[i64]] = &[&[], &[1], &[2, -1], &[3, -3, 1], &[4, -6, 4, -1]];
        let mut lpc = [0i64; 32];
        let (coefficients, shift) = if kind >= 32 {
            let precision = b.unsigned(4)? as u8 + 1;
            if precision == 16 {
                return Err(bad());
            }
            let shift = b.signed(5)?;
            if shift < 0 {
                return Err(bad());
            }
            for c in &mut lpc[..order] {
                *c = b.signed(precision)?;
            }
            (&lpc[..order], shift as u8)
        } else {
            (fixed[order], 0)
        };
        let rice_bits = match b.unsigned(2)? {
            0 => 4,
            1 => 5,
            _ => return Err(bad()),
        };
        let partitions = 1usize << b.unsigned(4)?;
        if n % partitions != 0 || n / partitions < order {
            return Err(bad());
        }
        let step = n / partitions;
        let min = -(1i64 << (width - 1));
        let max = (1i64 << (width - 1)) - 1;
        for part in 0..partitions {
            let rice = b.unsigned(rice_bits)? as u8;
            let escape = (1 << rice_bits) - 1;
            let raw = if rice == escape {
                b.unsigned(5)? as u8
            } else {
                0
            };
            for _ in if part == 0 { order } else { 0 }..step {
                let residual = if rice == escape {
                    b.signed(raw)?
                } else {
                    let hi = b.unary((u64::from(u32::MAX) >> rice).min(1 << 25))?;
                    let u = (hi << rice) | b.unsigned(rice)?;
                    ((u >> 1) as i64) ^ -((u & 1) as i64)
                };
                let pred = values
                    .iter()
                    .rev()
                    .zip(coefficients)
                    .map(|(v, c)| *v * *c)
                    .sum::<i64>()
                    >> shift;
                let value = pred + residual;
                if !(min..=max).contains(&value) {
                    return Err(bad());
                }
                values.push(value);
            }
        }
    }
    for v in &mut values {
        *v <<= wasted;
    }
    Ok(values)
}
