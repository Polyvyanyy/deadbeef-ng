//! Signed little-endian PCM in Matroska. The packet length, not a decoder
//! buffer guess or a millisecond timestamp, determines its frame count.

use super::{audio_error, err, probe};
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format};
use std::io::{self, ErrorKind, Seek, SeekFrom};
use symphonia::core::{
    codecs::{
        CodecParameters, CODEC_TYPE_PCM_F32LE, CODEC_TYPE_PCM_F64LE, CODEC_TYPE_PCM_S16BE,
        CODEC_TYPE_PCM_S16LE, CODEC_TYPE_PCM_S24BE, CODEC_TYPE_PCM_S24LE, CODEC_TYPE_PCM_S32BE,
        CODEC_TYPE_PCM_S32LE,
    },
    errors::Error,
    formats::{FormatReader, Packet},
};

const MAX_PACKET_BYTES: usize = 1024 * 1024;
const MAX_PACKET_FRAMES: usize = 65_536;
const MAX_SEEK_PACKETS: usize = 4096;
const MAX_SEEK_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;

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
    positioned: bool,
}

impl MatroskaPcm {
    pub(super) fn open(
        reader: Box<dyn FormatReader>,
        track: u32,
        format: Format,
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
            positioned: true,
        };
        if !stream.load(None)? {
            return Err(err(
                ErrorKind::UnexpectedEof,
                "no Matroska PCM audio packets",
            ));
        }
        Ok(stream)
    }

    fn load(&mut self, mut work: Option<&mut SeekWork>) -> io::Result<bool> {
        self.packet = None;
        loop {
            let reader = self.reader.as_mut().ok_or_else(|| {
                err(
                    ErrorKind::InvalidData,
                    "Matroska PCM reader could not be reopened",
                )
            })?;
            let packet = match reader.next_packet() {
                Ok(packet) => packet,
                Err(Error::IoError(e)) if e.kind() == ErrorKind::UnexpectedEof => {
                    if self.total.is_some_and(|n| n != self.next) {
                        return Err(err(ErrorKind::UnexpectedEof, "Matroska PCM length changed"));
                    }
                    self.total = Some(self.next);
                    self.first = self.next;
                    return Ok(false);
                }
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
            let frames = packet_frames(packet.buf().len(), self.bytes_per_frame)?;
            let end = self
                .next
                .checked_add(frames as u64)
                .filter(|&end| self.total.is_none_or(|total| end <= total))
                .ok_or_else(|| err(ErrorKind::InvalidData, "invalid Matroska PCM packet extent"))?;
            self.first = self.next;
            self.next = end;
            self.packet = Some(packet);
            return Ok(true);
        }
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
        // Matroska Duration is in container ticks and can round away valid
        // samples. Report a total only after counting the whole stream.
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
        let from_origin = !self.positioned || target < self.pos;
        let anchor = if from_origin { 0 } else { self.pos };
        let max_frames = (u64::from(self.format.rate) * 2).min(384_000);
        if target - anchor > max_frames {
            return Err(err(
                ErrorKind::Unsupported,
                "no exact Matroska PCM seek within frame budget",
            ));
        }
        let mut work = SeekWork {
            packets: MAX_SEEK_PACKETS,
            bytes: MAX_SEEK_PAYLOAD_BYTES,
        };
        self.positioned = false;
        let result = (|| {
            if from_origin {
                self.rewind()?;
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
