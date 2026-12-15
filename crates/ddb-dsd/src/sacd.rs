//! Scarlet Book logical sectors and area track lists.
use ddb_plugin_api::{AudioMut, Decoder, DecoderFactory, Encoding, Format, Media};
use std::{
    collections::VecDeque,
    io::{self, ErrorKind, SeekFrom},
};

const SECTOR: usize = 2048;
const MASTER: u32 = 510;
const BITS_PER_FRAME: u64 = 37_632; // DSD64 and 75 audio frames/second.

fn invalid(message: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}
fn unsupported(message: &str) -> io::Error {
    io::Error::new(ErrorKind::Unsupported, message)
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
    pub channels: u16,
    pub channel_mask: u32,
    pub frames: u64,
    first: u32,
    end: u32,
    dst: bool,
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
        let at = 1028 + i * 4;
        let seconds = u64::from(times[at]) * 60 + u64::from(times[at + 1]);
        if times[at + 1] >= 60 || times[at + 2] >= 75 {
            return Err(invalid("SACD timecode"));
        }
        let frames = (seconds * 75 + u64::from(times[at + 2])) * BITS_PER_FRAME;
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
            channels,
            channel_mask: mask,
            frames,
            first,
            end,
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
        if track.dst {
            return Err(unsupported("DST-compressed SACD track"));
        }
        let next_sector = track.first;
        Ok(Box::new(Sacd {
            source,
            layout,
            track,
            next_sector,
            packets: VecDeque::new(),
            frame: Vec::new(),
            frame_no: None,
            pos: 0,
        }))
    }
}

struct Packet {
    start: bool,
    data: Vec<u8>,
}
struct Sacd {
    source: Box<dyn Media>,
    layout: Layout,
    track: SacdTrack,
    next_sector: u32,
    packets: VecDeque<Packet>,
    frame: Vec<u8>,
    frame_no: Option<u64>,
    pos: u64,
}

impl Sacd {
    fn fill(&mut self) -> io::Result<bool> {
        if self.next_sector >= self.track.end {
            return Ok(false);
        }
        let sector = self.layout.sector(self.source.as_mut(), self.next_sector)?;
        self.next_sector += 1;
        if sector[0] & 1 != 0 {
            return Err(unsupported("DST SACD packet"));
        }
        let count = usize::from(sector[0] >> 5);
        let frames = usize::from((sector[0] >> 2) & 7);
        let mut data = 1 + count * 2 + frames * 3;
        for i in 0..count {
            let header = u16be(&sector, 1 + i * 2);
            let len = usize::from(header & 0x7ff);
            let end = data + len;
            if end > SECTOR {
                return Err(invalid("SACD packet outside sector"));
            }
            if (header >> 11) & 7 == 2 {
                self.packets.push_back(Packet {
                    start: header & 0x8000 != 0,
                    data: sector[data..end].to_vec(),
                });
            }
            data = end;
        }
        Ok(true)
    }
    fn take_frame(&mut self) -> io::Result<()> {
        let n = BITS_PER_FRAME as usize / 8 * usize::from(self.track.channels);
        let mut started = false;
        self.frame.clear();
        while self.frame.len() < n {
            if self.packets.is_empty() && !self.fill()? {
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
    fn frame(&mut self, n: u64) -> io::Result<()> {
        if self.frame_no.is_some_and(|x| x > n) {
            self.next_sector = self.track.first;
            self.packets.clear();
            self.frame_no = None;
        }
        while self.frame_no.is_none_or(|x| x < n) {
            self.take_frame()?;
        }
        Ok(())
    }
}
impl Decoder for Sacd {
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
