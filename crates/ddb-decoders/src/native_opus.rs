//! Packet-based Opus at its 48 kHz presentation clock. A cold seek replays
//! packet state so the result is the same as uninterrupted playback.
use crate::{audio_error, err, probe, PcmSourceCodec};
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format};
use ddb_system_codecs::opus::{Opus, MAX_FRAMES};
use std::io::{self, ErrorKind, Seek, SeekFrom};
use symphonia::core::{codecs::CodecParameters, errors::Error, formats::FormatReader};

pub(super) struct OpusPcm {
    reader: Option<Box<dyn FormatReader>>,
    track: u32,
    mapping: Vec<u8>,
    streams: u8,
    coupled: u8,
    initial_skip: usize,
    skip: usize,
    matroska: bool,
    matroska_padding: Vec<(u64, i32)>,
    codec: Opus,
    format: Format,
    gain: f32,
    total: Option<u64>,
    end: bool,
    seekable: bool,
    pos: u64,
    pcm: Vec<f32>,
    at: usize,
    end_at: usize,
}
impl OpusPcm {
    pub fn open(
        reader: Box<dyn FormatReader>,
        track: u32,
        params: CodecParameters,
        matroska: bool,
        matroska_padding: Vec<(u64, i32)>,
        seekable: bool,
        verified_total: Option<u64>,
    ) -> io::Result<Self> {
        let invalid = || err(ErrorKind::InvalidData, "invalid Opus identification packet");
        let header = params
            .extra_data
            .as_deref()
            .filter(|h| h.len() >= 19 && h.starts_with(b"OpusHead"))
            .ok_or_else(invalid)?;
        if header[8] > 15 {
            return Err(invalid());
        }
        let ch = usize::from(header[9]);
        let (streams, coupled, mut mapping) = match header[18] {
            0 if (1..=2).contains(&ch) => (1, (ch == 2) as u8, (0..ch as u8).collect()),
            1 if (1..=8).contains(&ch) && header.len() >= 21 + ch => {
                (header[19], header[20], header[21..21 + ch].to_vec())
            }
            255 if (1..=32).contains(&ch) && header.len() >= 21 + ch => {
                (header[19], header[20], header[21..21 + ch].to_vec())
            }
            _ => {
                return Err(err(
                    ErrorKind::Unsupported,
                    "unsupported Opus channel mapping",
                ))
            }
        };
        let channel_mask = if header[18] == 255 {
            0
        } else {
            // The stage consumes WAVE channel order. Mapping family one stores
            // Vorbis channel order, so reorder the individual stream mappings.
            let (order, mask): (&[usize], u32) = match ch {
                1 => (&[0], 0x4),
                2 => (&[0, 1], 0x3),
                3 => (&[0, 2, 1], 0x7),
                4 => (&[0, 1, 2, 3], 0x33),
                5 => (&[0, 2, 1, 3, 4], 0x37),
                6 => (&[0, 2, 1, 5, 3, 4], 0x3f),
                7 => (&[0, 2, 1, 6, 5, 3, 4], 0x70f),
                8 => (&[0, 2, 1, 7, 5, 6, 3, 4], 0x63f),
                _ => unreachable!(),
            };
            mapping = order.iter().map(|&i| mapping[i]).collect();
            mask
        };
        let gain_db_x256 = i16::from_le_bytes([header[16], header[17]]);
        let initial_skip = usize::from(u16::from_le_bytes([header[10], header[11]]));
        let codec = Opus::new(&mapping, streams, coupled)?;
        Ok(Self {
            reader: Some(reader),
            track,
            mapping,
            streams,
            coupled,
            initial_skip,
            skip: initial_skip,
            matroska,
            matroska_padding,
            codec,
            format: Format {
                rate: 48_000,
                channels: ch as u16,
                channel_mask,
                encoding: Encoding::F32,
            },
            gain: 10.0f32.powf(f32::from(gain_db_x256) / 5120.0),
            total: verified_total.or_else(|| {
                if matroska {
                    None
                } else {
                    params
                        .n_frames
                        .map(|count| count.saturating_sub(initial_skip as u64))
                }
            }),
            seekable,
            end: false,
            pos: 0,
            pcm: vec![0.0; MAX_FRAMES * ch],
            at: 0,
            end_at: 0,
        })
    }
    fn fill(&mut self) -> io::Result<bool> {
        while self.at == self.end_at {
            if self.end || self.total == Some(self.pos) {
                return Ok(false);
            }
            let reader = self
                .reader
                .as_mut()
                .ok_or_else(|| io::Error::other("Opus demuxer failed to restart"))?;
            let packet = match reader.next_packet() {
                Ok(packet) => packet,
                Err(Error::IoError(error)) if error.kind() == ErrorKind::UnexpectedEof => {
                    self.end = true;
                    self.total = Some(self.pos);
                    return Ok(false);
                }
                Err(error) => return Err(audio_error(error)),
            };
            if packet.track_id() != self.track {
                continue;
            }
            let frames = self.codec.decode(packet.buf(), &mut self.pcm)?;
            let mut start = self.skip.min(frames);
            self.skip -= start;
            let trim = if self.matroska {
                let pad = self
                    .matroska_padding
                    .binary_search_by_key(&packet.ts(), |p| p.0)
                    .ok()
                    .map_or(0, |idx| self.matroska_padding[idx].1);
                if pad < 0 {
                    start = start.max(pad.unsigned_abs() as usize).min(frames);
                }
                pad.max(0) as usize
            } else {
                packet.trim_end() as usize
            };
            let ch = usize::from(self.format.channels);
            self.at = start * ch;
            let audible = frames.saturating_sub(trim).saturating_sub(start);
            let audible = self.total.map_or(audible, |n| {
                audible.min(n.saturating_sub(self.pos) as usize)
            });
            self.end_at = (start + audible) * ch;
            if self.gain != 1.0 {
                for s in &mut self.pcm[self.at..self.end_at] {
                    *s *= self.gain;
                }
            }
        }
        Ok(true)
    }
}
impl Decoder for OpusPcm {
    fn format(&self) -> Format {
        self.format
    }
    fn source_codec(&self) -> Option<PcmSourceCodec> {
        Some(PcmSourceCodec::Opus)
    }
    fn total_frames(&self) -> Option<u64> {
        self.total
    }
    fn position(&self) -> u64 {
        self.pos
    }
    fn seek(&mut self, absolute: u64) -> io::Result<()> {
        if self.total.is_some_and(|n| absolute > n) {
            return Err(err(ErrorKind::UnexpectedEof, "Opus seek past source"));
        }
        if absolute < self.pos {
            if !self.seekable {
                return Err(err(ErrorKind::Unsupported, "Opus source is not seekable"));
            }
            let reader = self
                .reader
                .take()
                .ok_or_else(|| io::Error::other("Opus demuxer is unavailable"))?;
            let mut media = reader.into_inner();
            media.seek(SeekFrom::Start(0))?;
            self.reader = Some(probe(media)?);
            self.codec = Opus::new(&self.mapping, self.streams, self.coupled)?;
            self.pos = 0;
            self.end = false;
            self.skip = self.initial_skip;
            self.at = 0;
            self.end_at = 0;
        }
        let ch = usize::from(self.format.channels);
        while self.pos < absolute {
            if !self.fill()? {
                return Err(err(ErrorKind::UnexpectedEof, "Opus seek past source"));
            }
            let count = (absolute - self.pos).min(((self.end_at - self.at) / ch) as u64);
            self.pos += count;
            self.at += count as usize * ch;
        }
        Ok(())
    }
    fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
        let AudioMut::F32(out) = dst else {
            return Err(err(
                ErrorKind::InvalidInput,
                "Opus requires a float PCM buffer",
            ));
        };
        let ch = usize::from(self.format.channels);
        if out.len() < ch {
            return Err(err(
                ErrorKind::InvalidInput,
                "Opus buffer cannot hold one PCM frame",
            ));
        }
        if !self.fill()? {
            return Ok(0);
        }
        let n = (out.len() / ch * ch).min(self.end_at - self.at);
        out[..n].copy_from_slice(&self.pcm[self.at..self.at + n]);
        self.at += n;
        self.pos += (n / ch) as u64;
        Ok(n / ch)
    }
}
