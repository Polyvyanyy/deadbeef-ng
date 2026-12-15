//! Signed little-endian PCM in Matroska. The packet length, not a decoder
//! buffer guess or a millisecond timestamp, determines its frame count.

use super::{
    audio_error, err, matroska_chapters::MAX_PCM_CHAPTER_TICK_NS, matroska_flac::SeekReadLimit,
    probe,
};
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format};
use std::{
    io::{self, ErrorKind, Seek, SeekFrom},
    sync::{atomic::AtomicUsize, Arc},
};
use symphonia::core::{
    codecs::{
        CodecParameters, CODEC_TYPE_PCM_F32LE, CODEC_TYPE_PCM_F64LE, CODEC_TYPE_PCM_S16BE,
        CODEC_TYPE_PCM_S16LE, CODEC_TYPE_PCM_S24BE, CODEC_TYPE_PCM_S24LE, CODEC_TYPE_PCM_S32BE,
        CODEC_TYPE_PCM_S32LE,
    },
    errors::Error,
    formats::{FormatReader, Packet, SeekMode, SeekTo},
    units::TimeBase,
};

const MAX_PACKET_BYTES: usize = 1024 * 1024;
const MAX_PACKET_FRAMES: usize = 65_536;
const MAX_SEEK_PACKETS: usize = 4096;
const MAX_SEEK_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;
// Allow room in the shared hard I/O budget for reads of metadata and cues.
pub(super) const MAX_CENSUS_FILE_BYTES: u64 = 6 * 1024 * 1024;

pub(super) fn format(params: &CodecParameters) -> io::Result<Option<Format>> {
    let bits = match params.codec {
        CODEC_TYPE_PCM_S16LE => 16,
        CODEC_TYPE_PCM_S24LE => 24,
        CODEC_TYPE_PCM_S32LE => 32,
        CODEC_TYPE_PCM_S16BE | CODEC_TYPE_PCM_S24BE | CODEC_TYPE_PCM_S32BE
        | CODEC_TYPE_PCM_F32LE | CODEC_TYPE_PCM_F64LE => {
            return Err(err(
                ErrorKind::Unsupported,
                "Matroska PCM requires signed little-endian integers",
            ))
        }
        _ => return Ok(None),
    };
    let channels = params
        .channels
        .or_else(|| params.channel_layout.map(|layout| layout.into_channels()))
        .filter(|ch| (1..=32).contains(&ch.count()))
        .ok_or_else(|| {
            err(
                ErrorKind::Unsupported,
                "unsupported Matroska PCM channel layout",
            )
        })?;
    let rate = params
        .sample_rate
        .filter(|n| (1..=768_000).contains(n))
        .ok_or_else(|| {
            err(
                ErrorKind::InvalidData,
                "missing or invalid Matroska PCM sample rate",
            )
        })?;
    if params.bits_per_sample != Some(u32::from(bits))
        || params
            .bits_per_coded_sample
            .is_some_and(|n| n != u32::from(bits))
    {
        return Err(err(
            ErrorKind::InvalidData,
            "inconsistent Matroska PCM bit depth",
        ));
    }
    let format = Format {
        rate,
        channels: channels.count() as u16,
        channel_mask: channels.bits(),
        encoding: Encoding::S32 { valid_bits: bits },
    };
    format.validate()?;
    Ok(Some(format))
}

fn packet_frames(bytes: usize, bytes_per_frame: usize) -> io::Result<usize> {
    if bytes == 0 || bytes % bytes_per_frame != 0 {
        return Err(err(
            ErrorKind::InvalidData,
            "partial or empty Matroska PCM packet",
        ));
    }
    let frames = bytes / bytes_per_frame;
    if bytes > MAX_PACKET_BYTES || frames > MAX_PACKET_FRAMES {
        return Err(err(
            ErrorKind::Unsupported,
            "Matroska PCM packet exceeds decoding limits",
        ));
    }
    Ok(frames)
}

struct SeekWork {
    packets: usize,
    bytes: usize,
}
impl SeekWork {
    fn new() -> Self {
        Self {
            packets: MAX_SEEK_PACKETS,
            bytes: MAX_SEEK_PAYLOAD_BYTES,
        }
    }

    fn use_packet(&mut self, bytes: usize) -> io::Result<()> {
        self.packets = self
            .packets
            .checked_sub(1)
            .ok_or_else(|| err(ErrorKind::Unsupported, "Matroska PCM seek packet budget"))?;
        self.bytes = self
            .bytes
            .checked_sub(bytes)
            .ok_or_else(|| err(ErrorKind::Unsupported, "Matroska PCM seek payload budget"))?;
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Anchor {
    timestamp: u64,
    first: u64,
    frames: u64,
}

struct Census {
    total: u64,
    index: Option<Vec<Anchor>>,
}

pub(super) struct MatroskaPcm {
    reader: Option<Box<dyn FormatReader>>,
    track: u32,
    format: Format,
    width: usize,
    bytes_per_frame: usize,
    packet: Option<Packet>,
    first: u64,
    next: u64,
    pos: u64,
    total: Option<u64>,
    index: Option<Vec<Anchor>>,
    seek_bytes: Arc<AtomicUsize>,
    positioned: bool,
}

impl MatroskaPcm {
    pub(super) fn open(
        reader: Box<dyn FormatReader>,
        track: u32,
        format: Format,
        source_bytes: Option<u64>,
        seek_bytes: Arc<AtomicUsize>,
    ) -> io::Result<Self> {
        let width = match format.encoding {
            Encoding::S32 {
                valid_bits: bits @ (16 | 24 | 32),
            } => usize::from(bits) / 8,
            _ => {
                return Err(err(
                    ErrorKind::Unsupported,
                    "unsupported Matroska PCM encoding",
                ))
            }
        };
        let bytes_per_frame = width
            .checked_mul(usize::from(format.channels))
            .filter(|&n| n != 0)
            .ok_or_else(|| err(ErrorKind::InvalidData, "invalid Matroska PCM frame size"))?;
        let mut stream = Self {
            reader: Some(reader),
            track,
            format,
            width,
            bytes_per_frame,
            packet: None,
            first: 0,
            next: 0,
            pos: 0,
            total: None,
            index: None,
            seek_bytes,
            positioned: true,
        };
        // For small seekable inputs, count actual packet frames before
        // publishing the decoder's length. For anything that cannot be
        // fully verified within the bounds, keep the streaming path.
        if source_bytes.is_some_and(|n| n <= MAX_CENSUS_FILE_BYTES) {
            let observed = stream.census();
            stream.rewind()?;
            if let Ok(census) = observed {
                stream.total = Some(census.total);
                stream.index = census.index;
            }
        }
        if !stream.load(None)? {
            return Err(err(
                ErrorKind::UnexpectedEof,
                "no Matroska PCM audio packets",
            ));
        }
        Ok(stream)
    }

    /// Chapter marks use segment time; the seek index itself uses sample
    /// counts. Admit only streams whose observed clocks agree from zero up
    /// to the muxer's packet-timestamp quantization (at most one tick).
    pub(super) fn verify_chapter_clock(&self, time_base: Option<TimeBase>) -> io::Result<()> {
        let invalid_clock = || {
            err(
                ErrorKind::Unsupported,
                "Matroska PCM chapter timing does not match a continuous indexed sample clock",
            )
        };
        let span = self.total.filter(|&n| n != 0).ok_or_else(invalid_clock)?;
        let index = self.index.as_ref().ok_or_else(invalid_clock)?;
        let time_base = time_base
            .filter(|tb| {
                tb.denom == 1_000_000_000 && (1..=MAX_PCM_CHAPTER_TICK_NS).contains(&tb.numer)
            })
            .ok_or_else(invalid_clock)?;
        if index.first().is_none_or(|a| a.timestamp != 0)
            || index
                .last()
                .is_none_or(|a| a.first.checked_add(a.frames) != Some(span))
        {
            return Err(invalid_clock());
        }
        let tick = u128::from(time_base.numer) * u128::from(self.format.rate);
        if index.iter().any(|a| {
            let pts = u128::from(a.timestamp) * tick;
            let sample = u128::from(a.first) * u128::from(time_base.denom);
            pts.abs_diff(sample) * 2 > tick
        }) {
            return Err(invalid_clock());
        }
        Ok(())
    }

    fn next_packet(
        &mut self,
        mut work: Option<&mut SeekWork>,
    ) -> io::Result<Option<(Packet, u64)>> {
        loop {
            let reader = self.reader.as_mut().ok_or_else(|| {
                err(
                    ErrorKind::InvalidData,
                    "Matroska PCM reader could not be reopened",
                )
            })?;
            let packet = match reader.next_packet() {
                Ok(packet) => packet,
                Err(Error::IoError(e)) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
                Err(e) => return Err(audio_error(e)),
            };
            if let Some(work) = work.as_deref_mut() {
                work.use_packet(packet.buf().len())?;
            }
            if packet.track_id() != self.track {
                continue;
            }
            if packet.trim_start() != 0 || packet.trim_end() != 0 {
                return Err(err(
                    ErrorKind::Unsupported,
                    "trimmed Matroska PCM packets are not supported",
                ));
            }
            let frames = packet_frames(packet.buf().len(), self.bytes_per_frame)? as u64;
            return Ok(Some((packet, frames)));
        }
    }

    fn census(&mut self) -> io::Result<Census> {
        let _read_limit = SeekReadLimit::new(self.seek_bytes.clone());
        let mut work = SeekWork::new();
        let mut total = 0u64;
        let mut index = Some(Vec::<Anchor>::new());
        while let Some((packet, frames)) = self.next_packet(Some(&mut work))? {
            let timestamp = packet.ts();
            if let Some(anchors) = &mut index {
                if anchors
                    .last()
                    .is_some_and(|prev| prev.timestamp >= timestamp)
                {
                    // Non-unique timestamps cannot identify individual
                    // anchors but don't prevent counting the PCM length.
                    index = None;
                } else {
                    anchors.push(Anchor {
                        timestamp,
                        first: total,
                        frames,
                    });
                }
            }
            total = total
                .checked_add(frames)
                .ok_or_else(|| err(ErrorKind::InvalidData, "Matroska PCM length overflow"))?;
        }
        Ok(Census { total, index })
    }

    fn anchor(&self, packet: &Packet) -> Option<Anchor> {
        let index = self.index.as_ref()?;
        index
            .binary_search_by_key(&packet.ts(), |item| item.timestamp)
            .ok()
            .map(|i| index[i])
    }

    fn assign(&mut self, packet: Packet, first: u64, frames: u64) -> io::Result<()> {
        let end = first
            .checked_add(frames)
            .filter(|&end| self.total.is_none_or(|total| end <= total))
            .ok_or_else(|| err(ErrorKind::InvalidData, "invalid Matroska PCM packet extent"))?;
        self.first = first;
        self.next = end;
        self.packet = Some(packet);
        Ok(())
    }

    fn load(&mut self, work: Option<&mut SeekWork>) -> io::Result<bool> {
        self.packet = None;
        let Some((packet, frames)) = self.next_packet(work)? else {
            if self.total.is_some_and(|n| n != self.next) {
                return Err(err(ErrorKind::UnexpectedEof, "Matroska PCM length changed"));
            }
            self.total = Some(self.next);
            self.first = self.next;
            return Ok(false);
        };
        if self.index.is_some()
            && self
                .anchor(&packet)
                .is_none_or(|item| item.first != self.next || item.frames != frames)
        {
            return Err(err(
                ErrorKind::InvalidData,
                "Matroska PCM packet differs from its index",
            ));
        }
        self.assign(packet, self.next, frames)?;
        Ok(true)
    }

    fn indexed_anchor(
        &mut self,
        target: u64,
        max_frames: u64,
        work: &mut SeekWork,
    ) -> io::Result<bool> {
        let Some(index) = &self.index else {
            return Ok(false);
        };
        let point = index.partition_point(|a| a.first <= target);
        let Some(hint) = index.get(point.saturating_sub(2)) else {
            return Ok(false);
        };
        let (ts, track_id) = (hint.timestamp, self.track);
        // The demuxer's timestamp result is not a sample coordinate. Use a
        // fresh demuxer so queued packets can't leak across a seek, and
        // independently look up the actual packet that it returns.
        self.rewind()?;
        let reader = self.reader.as_mut().unwrap();
        match reader.seek(SeekMode::Accurate, SeekTo::TimeStamp { ts, track_id }) {
            Ok(_) => {}
            Err(Error::SeekError(_)) => return Ok(false),
            Err(e) => return Err(audio_error(e)),
        }
        let Some((packet, frames)) = self.next_packet(Some(work))? else {
            return Ok(false);
        };
        let Some(anchor) = self.anchor(&packet) else {
            return Ok(false);
        };
        if anchor.frames != frames
            || target
                .checked_sub(anchor.first)
                .is_none_or(|d| d > max_frames)
        {
            return Ok(false);
        }
        self.assign(packet, anchor.first, frames)?;
        Ok(true)
    }

    fn rewind(&mut self) -> io::Result<()> {
        let reader = self
            .reader
            .take()
            .ok_or_else(|| err(ErrorKind::InvalidData, "missing Matroska PCM reader"))?;
        let mut stream = reader.into_inner();
        stream.seek(SeekFrom::Start(0))?;
        let reader = probe(stream)?;
        let track = reader
            .tracks()
            .iter()
            .find(|track| track.id == self.track)
            .ok_or_else(|| err(ErrorKind::InvalidData, "Matroska PCM track changed"))?;
        if format(&track.codec_params)? != Some(self.format) {
            return Err(err(ErrorKind::InvalidData, "Matroska PCM format changed"));
        }
        self.reader = Some(reader);
        self.packet = None;
        self.first = 0;
        self.next = 0;
        Ok(())
    }
}

impl Decoder for MatroskaPcm {
    fn format(&self) -> Format {
        self.format
    }

    fn total_frames(&self) -> Option<u64> {
        // Duration in Matroska ticks is only a hint; this value is known
        // from a complete packet census or after bounded-memory playback.
        self.total
    }

    fn position(&self) -> u64 {
        self.pos
    }

    fn seek(&mut self, target: u64) -> io::Result<()> {
        if self.positioned
            && (target == self.pos
                || self.packet.is_some() && (self.first..=self.next).contains(&target))
        {
            self.pos = target;
            return Ok(());
        }
        if self.total.is_some_and(|n| target > n) {
            return Err(err(ErrorKind::InvalidInput, "seek beyond Matroska PCM end"));
        }
        if self.total == Some(target) {
            self.pos = target;
            self.positioned = true;
            return Ok(());
        }
        let from_origin = !self.positioned || target < self.pos;
        let anchor = if from_origin { 0 } else { self.pos };
        let max_frames = (u64::from(self.format.rate) * 2).min(384_000);
        let local = target - anchor <= max_frames;
        if !local && self.index.is_none() {
            return Err(err(
                ErrorKind::Unsupported,
                "no exact Matroska PCM seek within frame budget",
            ));
        }
        let _read_limit = SeekReadLimit::new(self.seek_bytes.clone());
        let mut work = SeekWork::new();
        self.positioned = false;
        let result = (|| {
            if local {
                if from_origin {
                    self.rewind()?;
                }
            } else if !self.indexed_anchor(target, max_frames, &mut work)? {
                return Err(err(
                    ErrorKind::Unsupported,
                    "no exact Matroska PCM indexed anchor within budget",
                ));
            }
            while self.next < target || self.packet.is_none() && self.next == target && target == 0
            {
                if !self.load(Some(&mut work))? {
                    return Err(err(
                        ErrorKind::UnexpectedEof,
                        "seek beyond Matroska PCM end",
                    ));
                }
            }
            Ok(())
        })();
        if result.is_ok() {
            self.pos = target;
            self.positioned = true;
        }
        result
    }

    fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
        if !self.positioned {
            return Err(err(
                ErrorKind::InvalidInput,
                "Matroska PCM must be repositioned before reading",
            ));
        }
        let AudioMut::S32(out) = dst else {
            return Err(err(
                ErrorKind::InvalidInput,
                "expected signed Matroska PCM buffer",
            ));
        };
        let channels = usize::from(self.format.channels);
        if out.len() < channels {
            return Err(err(
                ErrorKind::InvalidInput,
                "no complete Matroska PCM frame fits",
            ));
        }
        if self.total == Some(self.pos) {
            return Ok(0);
        }
        if self.pos == self.next {
            match self.load(None) {
                Ok(true) => {}
                Ok(false) => return Ok(0),
                Err(error) => {
                    self.positioned = false;
                    return Err(error);
                }
            }
        }
        let packet = self
            .packet
            .as_ref()
            .ok_or_else(|| err(ErrorKind::InvalidData, "missing Matroska PCM packet"))?;
        let frames = (self.next - self.pos).min((out.len() / channels) as u64) as usize;
        let first = (self.pos - self.first) as usize * self.bytes_per_frame;
        let end = first + frames * self.bytes_per_frame;
        for (dst, src) in out[..frames * channels]
            .iter_mut()
            .zip(packet.buf()[first..end].chunks_exact(self.width))
        {
            // Copy the encoded bytes into the high bits. This preserves
            // sign, native bit depth, and channel order without float DSP.
            let mut left_aligned = [0; 4];
            left_aligned[4 - self.width..].copy_from_slice(src);
            *dst = i32::from_le_bytes(left_aligned);
        }
        self.pos += frames as u64;
        Ok(frames)
    }
}
