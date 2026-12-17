//! Scarlet Book logical sectors and area track lists.
use crate::dst::{self, BYTES_PER_CHANNEL};
use ddb_plugin_api::{AudioMut, Decoder, DecoderFactory, Encoding, Format, Media, SacdAreaPreference, SourceCodec};
use std::{
    collections::VecDeque,
    io::{self, ErrorKind, SeekFrom},
};

const SECTOR: usize = 2048;
const MASTER: u32 = 510;
const BITS_PER_FRAME: u64 = BYTES_PER_CHANNEL as u64 * 8; // DSD64 at 75 audio frames/s.
const MAX_DST_FRAME_SECTORS: u32 = 31;
const MAX_DST_BYTES: usize = 65_536;

fn invalid(message: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}
fn unsupported(message: &str) -> io::Error {
    io::Error::new(ErrorKind::Unsupported, message)
}
fn timecode(b: &[u8]) -> io::Result<u64> {
    if b[1] >= 60 || b[2] >= 75 {
        return Err(invalid("SACD timecode"));
    }
    Ok((u64::from(b[0]) * 60 + u64::from(b[1])) * 75 + u64::from(b[2]))
}
fn u16be(b: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes([b[offset], b[offset + 1]])
}
fn u32be(b: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([b[offset], b[offset + 1], b[offset + 2], b[offset + 3]])
}

#[derive(Clone, Copy)]
struct Layout {
    stride: u64,
    offset: u64,
}
const LAYOUTS: [Layout; 3] = [
    Layout {
        stride: 2048,
        offset: 0,
    },
    Layout {
        stride: 2064,
        offset: 12,
    },
    Layout {
        stride: 2054,
        offset: 6,
    },
];

impl Layout {
    fn data_offset(self, lsn: u32) -> u64 {
        u64::from(lsn) * self.stride + self.offset
    }

    fn sector(self, r: &mut dyn Media, lsn: u32) -> io::Result<[u8; SECTOR]> {
        let offset = self.data_offset(lsn);
        if r.byte_len().is_some_and(|n| offset + SECTOR as u64 > n) {
            return Err(invalid("SACD sector outside image"));
        }
        r.seek(SeekFrom::Start(offset))?;
        let mut b = [0; SECTOR];
        r.read_exact(&mut b)?;
        Ok(b)
    }
}

#[derive(Clone, Debug)]
pub struct SacdTrack {
    pub stream: u32,
    pub title: String,
    pub performer: String,
    pub album: String,
    pub album_artist: String,
    pub channels: u16,
    pub channel_mask: u32,
    pub frames: u64,
    first: u32,
    end: u32,
    shared_end_sector: bool,
    first_frame: u64,
    dst: bool,
}

impl SacdTrack {
    pub fn area(&self) -> SacdAreaPreference {
        if self.stream & (1 << 16) == 0 { SacdAreaPreference::Stereo }
        else { SacdAreaPreference::Multichannel }
    }

    /// Duration measured in the disc's exact 75 fps TOC clock.
    pub fn duration(&self) -> std::time::Duration {
        let ticks = self.frames / BITS_PER_FRAME;
        std::time::Duration::new(ticks / 75, (ticks % 75 * 1_000_000_000 / 75) as u32)
    }
}

pub fn read_toc_with_area(source: &mut dyn Media, preference: SacdAreaPreference) -> io::Result<Vec<SacdTrack>> {
    let mut tracks = read_toc(source)?;
    if preference != SacdAreaPreference::Automatic {
        tracks.retain(|track| track.area() == preference);
        if tracks.is_empty() {
            return Err(unsupported(match preference {
                SacdAreaPreference::Stereo => "this SACD image does not contain a stereo area",
                SacdAreaPreference::Multichannel => "this SACD image does not contain a multichannel area",
                _ => unreachable!(),
            }));
        }
    }
    Ok(tracks)
}

/// Enumerate both areas. The stable stream IDs are 1-based track numbers;
/// multichannel IDs additionally set bit 16.
pub fn read_toc(source: &mut dyn Media) -> io::Result<Vec<SacdTrack>> {
    toc(source).map(|(_, tracks)| tracks)
}

fn toc(source: &mut dyn Media) -> io::Result<(Layout, Vec<SacdTrack>)> {
    if !source.is_seekable() {
        return Err(unsupported("SACD images require a seekable source"));
    }
    let mut master = None;
    for layout in LAYOUTS {
        if let Ok(page) = layout.sector(source, MASTER) {
            if page.starts_with(b"SACDMTOC") {
                master = Some((layout, page));
                break;
            }
        }
    }
    let (layout, page) = master.ok_or_else(|| invalid("missing SACD master table"))?;
    if page[8] != 1 {
        return Err(unsupported("SACD table version"));
    }
    let (album, album_artist) = if page[128] != 0 {
        let text = layout.sector(source, MASTER + 1)?;
        if text.starts_with(b"SACDText") {
            (
                string(&text, u16be(&text, 16) as usize, page[138] & 7),
                string(&text, u16be(&text, 18) as usize, page[138] & 7),
            )
        } else {
            (String::new(), String::new())
        }
    } else {
        (String::new(), String::new())
    };
    let mut tracks = Vec::new();
    for slot in 0..2 {
        let first = u32be(&page, 64 + 8 * slot);
        let backup = u32be(&page, 68 + 8 * slot);
        let size = u32::from(u16be(&page, 84 + 2 * slot));
        if first == 0 && backup == 0 {
            continue;
        }
        if !(3..=96).contains(&size) {
            return Err(invalid("SACD area table size"));
        }
        let primary = read_area(source, layout, first, size, &album, &album_artist);
        let area = if primary.is_err() && backup != 0 {
            read_area(source, layout, backup, size, &album, &album_artist)?
        } else {
            primary?
        };
        tracks.extend(area);
    }
    if tracks.is_empty() {
        return Err(invalid("SACD image has no tracks"));
    }
    tracks.sort_by_key(|t| t.stream);
    Ok((layout, tracks))
}

fn string(b: &[u8], off: usize, charset: u8) -> String {
    if off == 0 {
        return String::new();
    }
    let Some(tail) = b.get(off..) else {
        return String::new();
    };
    let Some(n) = tail.iter().position(|&c| c == 0) else {
        return String::new();
    };
    let text = &tail[..n];
    match charset {
        2 | 7 => text.iter().map(|&b| char::from(b)).collect(),
        3 => encoding_rs::SHIFT_JIS.decode(text).0.into_owned(),
        4 => encoding_rs::EUC_KR.decode(text).0.into_owned(),
        5 => encoding_rs::GBK.decode(text).0.into_owned(),
        6 => encoding_rs::BIG5.decode(text).0.into_owned(),
        _ => String::from_utf8_lossy(text).into_owned(),
    }
}

fn read_area(
    r: &mut dyn Media,
    layout: Layout,
    first: u32,
    size: u32,
    album: &str,
    album_artist: &str,
) -> io::Result<Vec<SacdTrack>> {
    let area = layout.sector(r, first)?;
    let prefix = match &area[..8] {
        b"TWOCHTOC" => 0,
        b"MULCHTOC" => 1 << 16,
        _ => return Err(invalid("SACD area table magic")),
    };
    let used = u32::from(u16be(&area, 10));
    if area[8] != 1 || !(3..=size).contains(&used) || area[20] != 4 {
        return Err(invalid("SACD area header"));
    }
    let typ = area[21] & 15;
    if !matches!(typ, 0 | 2 | 3) {
        return Err(unsupported("unknown SACD frame format"));
    }
    let channels = u16::from(area[32]);
    let mask = match (channels, area[33] & 31) {
        (2, 0) => 3,
        (5, 0) => 0x37,
        (6, 0) => 0x3f,
        _ => 0,
    };
    let count = usize::from(area[69]);
    if !(1..=6).contains(&channels) || count == 0 || prefix == 0 && channels != 2 {
        return Err(invalid("SACD channel or track count"));
    }
    let first_audio = u32be(&area, 72);
    let end_audio = u32be(&area, 76)
        .checked_add(1)
        .ok_or_else(|| invalid("SACD area end"))?;
    let mut offsets = None;
    let mut times = None;
    let mut text = None;
    for n in 1..used {
        let lsn = first
            .checked_add(n)
            .ok_or_else(|| invalid("SACD area offset"))?;
        let page = layout.sector(r, lsn)?;
        match &page[..8] {
            b"SACDTRL1" => offsets = Some(page),
            b"SACDTRL2" => times = Some(page),
            b"SACDTTxt" if text.is_none() => text = Some(page),
            _ => {}
        }
    }
    let offsets = offsets.ok_or_else(|| invalid("missing SACD track offsets"))?;
    let times = times.ok_or_else(|| invalid("missing SACD track times"))?;
    let mut tracks = Vec::with_capacity(count);
    for i in 0..count {
        let first = u32be(&offsets, 8 + i * 4);
        let sectors = u32be(&offsets, 1028 + i * 4);
        let end = first
            .checked_add(sectors)
            .filter(|&t| t <= end_audio)
            .ok_or_else(|| invalid("SACD track outside area"))?;
        if first < first_audio || first >= end {
            return Err(invalid("SACD track sector count"));
        }
        let frames = timecode(&times[1028 + i * 4..])? * BITS_PER_FRAME;
        let first_frame = if typ == 0 {
            timecode(&times[8 + i * 4..])?
        } else {
            0
        };
        let shared_end_sector =
            end < end_audio && i + 1 < count && u32be(&offsets, 8 + (i + 1) * 4) == end;
        let (title, mut performer) = text.as_ref().map_or_else(
            || (String::new(), String::new()),
            |b| track_text(b, i, area[90] & 7),
        );
        if performer.is_empty() {
            performer = album_artist.to_owned();
        }
        tracks.push(SacdTrack {
            stream: prefix | (i as u32 + 1),
            title,
            performer,
            album: album.to_owned(),
            album_artist: album_artist.to_owned(),
            channels,
            channel_mask: mask,
            frames,
            first,
            end,
            shared_end_sector,
            first_frame,
            dst: typ == 0,
        });
    }
    Ok(tracks)
}

fn track_text(b: &[u8], i: usize, charset: u8) -> (String, String) {
    let off = u16be(b, 8 + 2 * i) as usize;
    let (mut title, mut performer) = (String::new(), String::new());
    if off == 0 || off + 4 > b.len() {
        return (title, performer);
    }
    let count = b[off];
    let mut at = off + 4;
    for _ in 0..count {
        if at + 2 > b.len() {
            break;
        }
        let Some(n) = b[at + 2..].iter().position(|&p| p == 0) else {
            break;
        };
        match b[at] {
            1 => title = string(b, at + 2, charset),
            2 => performer = string(b, at + 2, charset),
            _ => {}
        }
        at += n + 3;
        while at < b.len() && b[at] == 0 {
            at += 1;
        }
    }
    (title, performer)
}

pub struct SacdFactory;
impl DecoderFactory for SacdFactory {
    fn probe(&self, prefix: &[u8], hint: Option<&str>) -> u8 {
        if LAYOUTS.iter().any(|layout| {
            let offset = layout.data_offset(MASTER) as usize;
            prefix.get(offset..offset + 8) == Some(b"SACDMTOC")
        }) {
            100
        } else if hint.is_some_and(|s| s.eq_ignore_ascii_case("iso")) {
            10
        } else {
            0
        }
    }
    fn open(
        &self,
        mut source: Box<dyn Media>,
        stream: Option<u32>,
    ) -> io::Result<Box<dyn Decoder>> {
        let (layout, tracks) = toc(source.as_mut())?;
        let track = match stream {
            Some(id) if id != 0 => tracks.into_iter().find(|x| x.stream == id),
            _ => tracks.into_iter().next(),
        }
        .ok_or_else(|| invalid("unknown SACD stream"))?;
        if track.dst && !dst::supports_coded_channels(usize::from(track.channels)) {
            return Err(unsupported("DST-compressed multichannel SACD track"));
        }
        let next_sector = track.first;
        let mut decoder = Sacd {
            source,
            layout,
            track,
            next_sector,
            packets: VecDeque::new(),
            frame: Vec::new(),
            encoded: Vec::new(),
            frame_no: None,
            pos: 0,
        };
        if decoder.track.dst {
            if decoder.track.frames == 0 {
                return Err(invalid("empty SACD DST track"));
            }
            decoder.frame(0)?;
        }
        Ok(Box::new(decoder))
    }
}

#[derive(Clone, Copy)]
struct DstFrameInfo {
    timecode: [u8; 3],
    sectors: u32,
}

struct Packet {
    start: bool,
    lsn: u32,
    dst: Option<DstFrameInfo>,
    data: Vec<u8>,
}
struct Sacd {
    source: Box<dyn Media>,
    layout: Layout,
    track: SacdTrack,
    next_sector: u32,
    packets: VecDeque<Packet>,
    frame: Vec<u8>,
    encoded: Vec<u8>,
    frame_no: Option<u64>,
    pos: u64,
}

impl Sacd {
    fn fill(&mut self, limit: u32) -> io::Result<bool> {
        if self.next_sector >= limit {
            return Ok(false);
        }
        let lsn = self.next_sector;
        let sector = self.layout.sector(self.source.as_mut(), lsn)?;
        self.next_sector += 1;
        let dst = sector[0] & 1 != 0;
        if dst != self.track.dst {
            return Err(invalid("SACD sector coding differs from its area"));
        }
        let count = usize::from(sector[0] >> 5);
        let frames = usize::from((sector[0] >> 2) & 7);
        let records = 1 + count * 2;
        let mut data = records + frames * if dst { 4 } else { 3 };
        let mut starts = 0;
        for i in 0..count {
            let header = u16be(&sector, 1 + i * 2);
            let len = usize::from(header & 0x7ff);
            let end = data + len;
            if end > SECTOR {
                return Err(invalid("SACD packet outside sector"));
            }
            if (header >> 11) & 7 == 2 {
                let start = header & 0x8000 != 0;
                let info = if dst && start {
                    if starts == frames {
                        return Err(invalid("missing SACD DST frame information"));
                    }
                    let at = records + starts * 4;
                    starts += 1;
                    Some(DstFrameInfo {
                        timecode: [sector[at], sector[at + 1], sector[at + 2]],
                        sectors: u32::from((sector[at + 3] >> 2) & 0x1f),
                    })
                } else {
                    None
                };
                self.packets.push_back(Packet {
                    start,
                    lsn,
                    dst: info,
                    data: sector[data..end].to_vec(),
                });
            }
            data = end;
        }
        if dst && starts != frames {
            return Err(invalid("unmatched SACD DST frame information"));
        }
        Ok(true)
    }

    fn take_dst_frame(&mut self) -> io::Result<()> {
        let ordinal = self.frame_no.map_or(0, |n| n + 1);
        let start_limit = self
            .next_sector
            .saturating_add(MAX_DST_FRAME_SECTORS)
            .min(self.track.end);
        let first = loop {
            if self.packets.is_empty() && !self.fill(start_limit)? {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "missing SACD DST frame start",
                ));
            }
            let Some(packet) = self.packets.pop_front() else {
                continue;
            };
            if packet.start {
                break packet;
            }
            // The first sector of a track may start with the previous
            // track's continuation. No later orphan audio is allowed.
            if ordinal != 0 || packet.lsn != self.track.first {
                return Err(invalid("orphan SACD DST continuation"));
            }
        };
        let info = first
            .dst
            .ok_or_else(|| invalid("missing SACD DST frame information"))?;
        if timecode(&info.timecode)? != self.track.first_frame + ordinal {
            return Err(invalid("unexpected SACD DST frame timecode"));
        }
        // A track boundary can be inside a sector. Only the final
        // frame may take its own continuation before the next start
        // in that one shared sector.
        let limit = self.track.end
            + u32::from(
                self.track.shared_end_sector && ordinal + 1 == self.track.frames / BITS_PER_FRAME,
            );
        let after = first
            .lsn
            .checked_add(info.sectors)
            .filter(|&n| info.sectors != 0 && n <= limit)
            .ok_or_else(|| invalid("SACD DST frame crosses the track extent"))?;

        if first.data.is_empty() {
            return Err(invalid("empty SACD DST frame start"));
        }
        self.encoded.clear();
        self.encoded.extend_from_slice(&first.data);
        let mut last = first.lsn;
        loop {
            if self.packets.is_empty() && !self.fill(after)? {
                break;
            }
            let Some(p) = self.packets.front() else {
                continue;
            };
            if p.start || p.lsn >= after {
                break;
            }
            let p = self.packets.pop_front().unwrap();
            if p.lsn.checked_sub(last).is_some_and(|distance| distance > 1) || p.data.is_empty() {
                return Err(invalid("missing SACD DST continuation data"));
            }
            if self.encoded.len() + p.data.len() > MAX_DST_BYTES {
                return Err(invalid("oversized SACD DST frame"));
            }
            self.encoded.extend_from_slice(&p.data);
            last = p.lsn;
        }
        if last + 1 != after {
            return Err(invalid("short SACD DST frame extent"));
        }
        let bytes = BYTES_PER_CHANNEL * usize::from(self.track.channels);
        if self.encoded.first().is_some_and(|b| b & 0x80 == 0) && self.encoded.len() != bytes + 1 {
            return Err(invalid("wrong length for plain SACD DST frame"));
        }
        self.frame.resize(bytes, 0);
        dst::decode(
            &self.encoded,
            usize::from(self.track.channels),
            &mut self.frame,
        )?;
        self.frame_no = Some(ordinal);
        Ok(())
    }

    fn take_frame(&mut self) -> io::Result<()> {
        let n = BITS_PER_FRAME as usize / 8 * usize::from(self.track.channels);
        let mut started = false;
        self.frame.clear();
        while self.frame.len() < n {
            if self.packets.is_empty() && !self.fill(self.track.end)? {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "missing SACD frame data",
                ));
            }
            let Some(p) = self.packets.pop_front() else {
                continue;
            };
            if p.start {
                if started {
                    return Err(invalid("short SACD audio frame"));
                }
                started = true;
            }
            if started {
                if self.frame.len() + p.data.len() > n {
                    return Err(invalid("long SACD audio frame"));
                }
                self.frame.extend_from_slice(&p.data);
            }
        }
        self.frame_no = Some(self.frame_no.map_or(0, |x| x + 1));
        Ok(())
    }
    fn rewind(&mut self) {
        self.next_sector = self.track.first;
        self.packets.clear();
        self.frame_no = None;
    }

    fn frame(&mut self, n: u64) -> io::Result<()> {
        if self.frame_no.is_some_and(|x| x > n) {
            self.rewind();
        }
        while self.frame_no.is_none_or(|x| x < n) {
            let result = if self.track.dst {
                self.take_dst_frame()
            } else {
                self.take_frame()
            };
            if let Err(error) = result {
                // A failed assembly must not leave a stale decoded frame
                // number referring to a partially overwritten buffer.
                self.rewind();
                return Err(error);
            }
        }
        Ok(())
    }
}
impl Decoder for Sacd {
    fn source_codec(&self) -> Option<SourceCodec> { Some(SourceCodec::Dsd) }
    fn format(&self) -> Format {
        Format {
            rate: 2_822_400,
            channels: self.track.channels,
            channel_mask: self.track.channel_mask,
            encoding: Encoding::DsdMsb,
        }
    }
    fn total_frames(&self) -> Option<u64> {
        Some(self.track.frames)
    }
    fn position(&self) -> u64 {
        self.pos
    }
    fn seek(&mut self, p: u64) -> io::Result<()> {
        if p > self.track.frames {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "SACD seek past track",
            ));
        }
        if p < self.track.frames {
            self.frame(p / BITS_PER_FRAME)?;
        }
        self.pos = p;
        Ok(())
    }
    fn read(&mut self, out: AudioMut<'_>) -> io::Result<usize> {
        let AudioMut::Dsd(out) = out else {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "expected SACD DSD buffer",
            ));
        };
        let ch = usize::from(self.track.channels);
        if self.pos == self.track.frames {
            return Ok(0);
        }
        if out.len() < ch {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "no full channel group fits",
            ));
        }
        let n = (self.track.frames - self.pos).min((out.len() / ch) as u64 * 8) as usize;
        for i in 0..n.div_ceil(8) {
            let pos = self.pos + i as u64 * 8;
            let ordinal = pos / BITS_PER_FRAME;
            let bit = (pos % BITS_PER_FRAME) as usize;
            let offset = bit / 8 * ch;
            let shift = bit % 8;
            self.frame(ordinal)?;
            let mut first = [0; 6];
            first[..ch].copy_from_slice(&self.frame[offset..offset + ch]);
            if shift != 0 && offset + ch == self.frame.len() && pos + 8 <= self.track.frames {
                self.frame(ordinal + 1)?;
            }
            for c in 0..ch {
                let mut v = first[c];
                if shift != 0 {
                    let b = if self.frame_no == Some(ordinal) {
                        self.frame.get(offset + ch + c).copied().unwrap_or(0)
                    } else {
                        self.frame[c]
                    };
                    v = (v << shift) | (b >> (8 - shift));
                }
                let remaining = n - i * 8;
                if remaining < 8 {
                    let mask = 0xff << (8 - remaining);
                    v = (v & mask) | (0x69 & !mask);
                }
                out[i * ch + c] = v;
            }
        }
        self.pos += n as u64;
        Ok(n)
    }
}
