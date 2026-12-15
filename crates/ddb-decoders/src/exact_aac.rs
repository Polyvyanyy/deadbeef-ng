//! Explicit finite AAC ranges with exact PCM from a fresh decoder.

use crate::{
    err,
    mp4_trim::{self, children, Atom, Trim},
    quicktime_chapters::{boxes, bytes, clock, find, require},
    PcmFactory,
};
use ddb_plugin_api::{AudioMut, Decoder, DecoderFactory, Encoding, Format, Media, TrackRange};
use std::{
    io::{self, ErrorKind},
    sync::atomic::{AtomicBool, Ordering},
};

pub(super) const MAX_SECONDS: u64 = 30;
const MAX_BYTES: u64 = 64 * 1024 * 1024;
pub(super) const PRIMING: u64 = 1024;

/// A decoded clip with an exact half-open range in the audible source.
/// The `Decoder` view uses clip-local PCM frames (zero through clip length).
pub struct ExactAacRange {
    format: Format,
    original: TrackRange,
    source_frames: u64,
    pcm: Vec<f32>,
    position: u64,
}

impl std::fmt::Debug for ExactAacRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExactAacRange")
            .field("format", &self.format)
            .field("source_range", &self.original)
            .field("source_frames", &self.source_frames)
            .field("position", &self.position)
            .finish()
    }
}

impl ExactAacRange {
    pub fn source_range(&self) -> TrackRange {
        self.original
    }

    pub fn source_total_frames(&self) -> u64 {
        self.source_frames
    }

    pub fn pcm(&self) -> &[f32] {
        &self.pcm
    }

    fn frames(&self) -> u64 {
        (self.pcm.len() / usize::from(self.format.channels)) as u64
    }
}

impl Decoder for ExactAacRange {
    fn format(&self) -> Format {
        self.format
    }

    fn total_frames(&self) -> Option<u64> {
        Some(self.frames())
    }

    fn position(&self) -> u64 {
        self.position
    }

    fn seek(&mut self, frame: u64) -> io::Result<()> {
        if frame > self.frames() {
            return Err(err(
                ErrorKind::InvalidInput,
                "seek outside the prepared AAC range",
            ));
        }
        self.position = frame;
        Ok(())
    }

    fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
        let AudioMut::F32(dst) = dst else {
            return Err(err(
                ErrorKind::InvalidInput,
                "prepared AAC requires an F32 buffer",
            ));
        };
        if self.position == self.frames() {
            return Ok(0);
        }
        let ch = usize::from(self.format.channels);
        let frames = (self.frames() - self.position).min((dst.len() / ch) as u64) as usize;
        if frames == 0 {
            return Err(err(
                ErrorKind::InvalidInput,
                "no complete AAC PCM frame fits",
            ));
        }
        let start = self.position as usize * ch;
        let n = frames * ch;
        dst[..n].copy_from_slice(&self.pcm[start..start + n]);
        self.position += frames as u64;
        Ok(frames)
    }
}

/// Prepare exactly the selected audible AAC frames using the native decoder.
/// Requires complete, self-contained AAC-LC MP4 with one audio track, a
/// verified single unit-speed edit removing a 1024-frame priming packet, and
/// an exact audible duration of at most 30 seconds. The input and decoded
/// audible PCM are each limited to 64 MiB. Unknown or rounded timelines are
/// refused. Cancellation is cooperative between metadata/decoder operations.
/// Only the selected frames are retained; ordinary AAC playback is unchanged.
pub fn prepare_exact_aac_range(
    mut source: Box<dyn Media>,
    stream: Option<u32>,
    range: TrackRange,
    cancel: &AtomicBool,
) -> io::Result<ExactAacRange> {
    checkpoint(cancel)?;
    let end = range.end.filter(|&end| range.start < end).ok_or_else(|| {
        err(
            ErrorKind::InvalidInput,
            "select a finite nonempty AAC range",
        )
    })?;
    let layout = inspect(source.as_mut(), stream)?;
    checkpoint(cancel)?;
    if end > layout.audible {
        return Err(err(
            ErrorKind::InvalidInput,
            "AAC range exceeds the verified audible duration",
        ));
    }
    source.rewind()?;
    // Opening the ordinary native decoder on this same source applies
    // the verified edit once. Decode forward only: a packet seek (even
    // one to frame zero on a reused codec) cannot restore AAC PNS state.
    let mut decoder = PcmFactory.open(source, Some(layout.track))?;
    let format = decoder.format();
    if format.encoding != Encoding::F32
        || format.rate != layout.rate
        || !(1..=2).contains(&format.channels)
        || decoder.total_frames() != Some(layout.audible)
        || decoder.position() != 0
    {
        return Err(unsupported(
            "native AAC output does not match the verified source timeline",
        ));
    }
    let ch = usize::from(format.channels);
    let length = (end - range.start) as usize * ch;
    let mut pcm = Vec::new();
    pcm.try_reserve_exact(length).map_err(io::Error::other)?;
    let mut scratch = [0.0_f32; 8192];
    let mut position = 0u64;
    while position < layout.audible {
        checkpoint(cancel)?;
        let limit = (layout.audible - position).min((scratch.len() / ch) as u64) as usize;
        let count = decoder.read(AudioMut::F32(&mut scratch[..limit * ch]))?;
        checkpoint(cancel)?;
        if count == 0 {
            return Err(err(
                ErrorKind::UnexpectedEof,
                "AAC ended before the verified presentation end",
            ));
        }
        if count > limit
            || scratch[..count * ch]
                .iter()
                .any(|sample| !sample.is_finite())
        {
            return Err(err(ErrorKind::InvalidData, "invalid decoded AAC PCM"));
        }
        let next = position + count as u64;
        let start_keep = position.max(range.start);
        let end_keep = next.min(end);
        if start_keep < end_keep {
            pcm.extend_from_slice(
                &scratch
                    [(start_keep - position) as usize * ch..(end_keep - position) as usize * ch],
            );
        }
        position = next;
    }
    if pcm.len() != length
        || decoder.position() != layout.audible
        || decoder.read(AudioMut::F32(&mut scratch[..ch]))? != 0
    {
        return Err(err(
            ErrorKind::InvalidData,
            "AAC PCM did not match the verified range",
        ));
    }
    checkpoint(cancel)?;
    Ok(ExactAacRange {
        format,
        original: range,
        source_frames: layout.audible,
        pcm,
        position: 0,
    })
}

pub(super) fn checkpoint(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Acquire) {
        Err(err(
            ErrorKind::Interrupted,
            "exact AAC preparation cancelled",
        ))
    } else {
        Ok(())
    }
}

fn unsupported(message: &'static str) -> io::Error {
    err(ErrorKind::Unsupported, message)
}

struct Layout {
    track: u32,
    rate: u32,
    audible: u64,
}

fn inspect(r: &mut dyn Media, stream: Option<u32>) -> io::Result<Layout> {
    let size = r
        .byte_len()
        .filter(|&size| (8..=MAX_BYTES).contains(&size) && r.is_seekable())
        .ok_or_else(|| unsupported("exact AAC requires finite seekable MP4 within 64 MiB"))?;
    let file = children(r, 0, size)?;
    if file.first().is_none_or(|a| a.id != *b"ftyp")
        || file.iter().any(|a| &a.id == b"moof")
        || find(&file, b"mdat")?.is_none()
    {
        return Err(unsupported(
            "exact AAC requires a self-contained non-fragmented MP4",
        ));
    }
    let moov = require(&file, b"moov")?;
    if moov.end - moov.begin > 8 * 1024 * 1024 {
        return Err(unsupported(
            "exact AAC movie metadata exceeds the verification budget",
        ));
    }
    let movie = boxes(r, moov)?;
    if find(&movie, b"mvex")?.is_some() {
        return Err(unsupported("fragmented AAC cannot prepare an exact range"));
    }
    let movie_rate = clock(r, require(&movie, b"mvhd")?)?.0;
    let mut audio = None;
    for (index, &track) in movie.iter().filter(|a| &a.id == b"trak").enumerate() {
        if index >= 32 {
            return Err(unsupported("too many tracks for exact AAC preparation"));
        }
        let track = boxes(r, track)?;
        let media = boxes(r, require(&track, b"mdia")?)?;
        if bytes::<4>(r, require(&media, b"hdlr")?, 8)? == *b"soun" {
            if audio.is_some() {
                return Err(unsupported("exact AAC requires one audio track"));
            }
            audio = Some((index as u32, track, media));
        }
    }
    let (track, trak, media) = audio.ok_or_else(|| unsupported("missing AAC audio track"))?;
    if stream.is_some_and(|s| s != track) {
        return Err(err(
            ErrorKind::InvalidInput,
            "selected track is not the verified AAC audio",
        ));
    }

    let (rate, duration) = clock(r, require(&media, b"mdhd")?)?;
    let (length, start) = edit(r, &trak)?;
    let scaled = u128::from(length) * u128::from(rate);
    if start != PRIMING
        || scaled % u128::from(movie_rate) != 0
        || duration.checked_sub(start).map(u128::from) != Some(scaled / u128::from(movie_rate))
    {
        return Err(unsupported(
            "AAC edit or media duration is not exact after priming",
        ));
    }
    let audible = duration - start;
    if audible == 0 || audible > MAX_SECONDS * u64::from(rate) || audible > MAX_BYTES / 8 {
        return Err(unsupported(
            "exact AAC presentation exceeds 30 seconds or 64 MiB",
        ));
    }

    let minf = boxes(r, require(&media, b"minf")?)?;
    let dref = require(&boxes(r, require(&minf, b"dinf")?)?, b"dref")?;
    let entry = bytes::<20>(r, dref, 0)?;
    if entry != *b"\0\0\0\0\0\0\0\x01\0\0\0\x0curl \0\0\0\x01" || dref.end - dref.begin != 20 {
        return Err(unsupported(
            "exact AAC requires an internal media data reference",
        ));
    }
    let sample_table = boxes(r, require(&minf, b"stbl")?)?;
    if find(&sample_table, b"ctts")?.is_some() {
        return Err(unsupported(
            "AAC composition offsets are not an exact-range timeline",
        ));
    }
    let stsd = require(&sample_table, b"stsd")?;
    if bytes::<8>(r, stsd, 0)? != [0, 0, 0, 0, 0, 0, 0, 1] {
        return Err(unsupported("unknown AAC sample description table"));
    }
    let descriptions = children(r, stsd.begin + 8, stsd.end)?;
    if descriptions.len() != 1
        || descriptions[0].id != *b"mp4a"
        || bytes::<4>(r, descriptions[0], 6)? != [0, 1, 0, 0]
    {
        return Err(unsupported("exact AAC requires native local mp4a samples"));
    }
    packet_clock(r, &sample_table, duration)?;
    if !matches!(
        mp4_trim::inspect(r)?.get(track as usize),
        Some(Some(Trim::Edit { start: actual_start, length: actual_length, movie_rate: actual_rate }))
            if (*actual_start, *actual_length, *actual_rate) == (start, length, movie_rate)
    ) {
        return Err(unsupported(
            "AAC has a competing or unsupported presentation trim",
        ));
    }
    Ok(Layout {
        track,
        rate,
        audible,
    })
}

fn edit(r: &mut dyn Media, track: &[Atom]) -> io::Result<(u64, u64)> {
    let list = require(&boxes(r, require(track, b"edts")?)?, b"elst")?;
    match (bytes::<8>(r, list, 0)?, list.end - list.begin) {
        ([0, 0, 0, 0, 0, 0, 0, 1], 20) if bytes::<4>(r, list, 16)? == [0, 1, 0, 0] => Ok((
            u64::from(u32::from_be_bytes(bytes(r, list, 8)?)),
            u64::from(u32::from_be_bytes(bytes(r, list, 12)?)),
        )),
        ([1, 0, 0, 0, 0, 0, 0, 1], 28) if bytes::<4>(r, list, 24)? == [0, 1, 0, 0] => Ok((
            u64::from_be_bytes(bytes(r, list, 8)?),
            u64::from_be_bytes(bytes(r, list, 16)?),
        )),
        _ => Err(unsupported(
            "exact AAC requires one unit-speed presentation edit",
        )),
    }
}

fn packet_clock(r: &mut dyn Media, table: &[Atom], duration: u64) -> io::Result<()> {
    let time = require(table, b"stts")?;
    let header = bytes::<8>(r, time, 0)?;
    let records = u64::from(u32::from_be_bytes(header[4..].try_into().unwrap()));
    if header[..4] != [0; 4]
        || !(1..=2).contains(&records)
        || time.end - time.begin != 8 + records * 8
    {
        return Err(unsupported(
            "AAC packet timeline has unsupported duration runs",
        ));
    }
    let (mut packets, mut frames) = (0u64, 0u64);
    for i in 0..records {
        let row = bytes::<8>(r, time, 8 + 8 * i)?;
        let count = u64::from(u32::from_be_bytes(row[..4].try_into().unwrap()));
        let delta = u64::from(u32::from_be_bytes(row[4..].try_into().unwrap()));
        if count == 0
            || (delta != PRIMING
                && !(i + 1 == records && count == 1 && (1..PRIMING).contains(&delta)))
        {
            return Err(unsupported(
                "AAC timeline does not use 1024-frame packets and one optional final trim",
            ));
        }
        packets += count;
        frames += count * delta;
    }
    let sizes = require(table, b"stsz")?;
    let head = bytes::<12>(r, sizes, 0)?;
    let n = u64::from(u32::from_be_bytes(head[8..].try_into().unwrap()));
    let bytes_per_packet = u32::from_be_bytes(head[4..8].try_into().unwrap());
    let entries = if bytes_per_packet == 0 { n * 4 } else { 0 };
    if head[..4] != [0; 4]
        || n != packets
        || frames != duration
        || sizes.end - sizes.begin != 12 + entries
    {
        return Err(unsupported(
            "AAC packet clock does not match the finite media duration",
        ));
    }
    Ok(())
}
