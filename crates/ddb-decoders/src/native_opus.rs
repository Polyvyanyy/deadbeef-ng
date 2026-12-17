//! Packet-based Opus at 48 kHz. Fast seeks use Ogg granule bisection or
//! Matroska Cues, then warm the decoder and discard on the sample clock.
use crate::{audio_error, err, probe, PcmSourceCodec};
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format};
use ddb_system_codecs::opus::{Opus, MAX_FRAMES};
use std::{
    collections::VecDeque,
    io::{self, ErrorKind, Seek, SeekFrom},
    sync::{atomic::AtomicUsize, Arc},
};
use symphonia::core::{
    codecs::CodecParameters, errors::Error, formats::{FormatReader, Packet, SeekMode, SeekTo}, units::TimeBase,
};

const RATE: u64 = 48_000;
// RFC 7845 requires 80 ms of Opus preroll. Four seconds also lets SILK/CELT
// convergence finish for ordinary music before delivering the requested sample.
const PREROLL: u64 = 4 * RATE;
const MAX_REPLAY: u64 = 8 * RATE;

fn matroska_frame(ticks: u64, clock: TimeBase) -> Option<u64> {
    let grid = u128::from(clock.denom) * 120;
    if grid == 0 { return None; }
    let samples = u128::from(ticks) * u128::from(clock.numer) * u128::from(RATE);
    u64::try_from((samples + grid / 2) / grid * 120).ok()
}

pub(super) struct OpenOptions {
    pub matroska: bool,
    pub matroska_padding: Vec<(u64, i32)>,
    pub seekable: bool,
    pub verified_total: Option<u64>,
    pub seek_bytes: Option<Arc<AtomicUsize>>,
}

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
    seek_bytes: Option<Arc<AtomicUsize>>,
    clock: Option<(TimeBase, u64)>,
    timestamp_bias: i64,
    pending: VecDeque<Packet>,
    pos: u64,
    pcm: Vec<f32>,
    at: usize,
    end_at: usize,
}
impl OpusPcm {
    pub fn open(
        mut reader: Box<dyn FormatReader>,
        track: u32,
        params: CodecParameters,
        options: OpenOptions,
    ) -> io::Result<Self> {
        let OpenOptions {
            matroska,
            matroska_padding,
            seekable,
            verified_total,
            seek_bytes,
        } = options;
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
        let mut clock = params.time_base.map(|clock| (clock, params.start_ts));
        let mut pending = VecDeque::new();
        let mut timestamp_bias = 0;
        if matroska {
            // The first packet can have its negative codec-delay timestamp
            // clamped to zero. Measure the grid phase of later packets
            // against their actual duration from the beginning of the link.
            let mut packet_start = 0u64;
            let mut phase = None;
            for _ in 0..128 {
                let packet = match reader.next_packet() {
                    Ok(packet) => packet,
                    Err(Error::IoError(error)) if error.kind() == ErrorKind::UnexpectedEof => break,
                    Err(error) => return Err(audio_error(error)),
                };
                if packet.track_id() != track { continue; }
                if !pending.is_empty() {
                    if let Some((time_base, origin)) = clock {
                        let measured = matroska_frame(packet.ts().saturating_sub(origin), time_base);
                        let bias = measured.and_then(|frame| i64::try_from(frame).ok())
                            .map(|frame| frame - packet_start as i64);
                        if let Some(bias) = bias.filter(|bias| bias.unsigned_abs() < RATE) {
                            if phase.is_some_and(|phase| phase != bias) { clock = None; }
                            phase = Some(bias);
                        } else { clock = None; }
                    }
                }
                packet_start += crate::opus_layout::packet_frames(packet.buf())?;
                pending.push_back(packet);
                if pending.len() == 3 { break; }
            }
            timestamp_bias = phase.unwrap_or(0);
        }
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
            seek_bytes,
            clock,
            timestamp_bias,
            pending,
            end: false,
            pos: 0,
            pcm: vec![0.0; MAX_FRAMES * ch],
            at: 0,
            end_at: 0,
        })
    }
    fn reset_decoder(&mut self, frame: u64, skip: usize) -> io::Result<()> {
        self.codec = Opus::new(&self.mapping, self.streams, self.coupled)?;
        self.pos = frame;
        self.end = false;
        self.skip = skip;
        self.at = 0;
        self.end_at = 0;
        Ok(())
    }

    fn reopen_from_start(&mut self) -> io::Result<()> {
        let reader = self.reader.take().ok_or_else(|| io::Error::other("Opus demuxer is unavailable"))?;
        let mut media = reader.into_inner();
        media.seek(SeekFrom::Start(0))?;
        self.reader = Some(probe(media)?);
        self.pending.clear();
        self.reset_decoder(0, self.initial_skip)
    }

    fn indexed_seek(&mut self, absolute: u64) -> io::Result<()> {
        let unavailable = || err(ErrorKind::Unsupported, "Opus stream has no bounded seek index and reliable sample clock");
        let (clock, origin) = self.clock.filter(|(c, _)| c.numer != 0 && c.denom != 0).ok_or_else(unavailable)?;
        if self.matroska && u64::from(clock.numer) * 1000 > u64::from(clock.denom) {
            // Coarser than 1 ms risks an ambiguous Opus 2.5 ms packet boundary.
            return Err(unavailable());
        }
        let requested_frame = absolute.saturating_sub(PREROLL).saturating_add(self.initial_skip as u64);
        let clock_num = u128::from(clock.numer) * u128::from(RATE);
        let clock_den = u128::from(clock.denom);
        let anchor = u64::try_from(u128::from(requested_frame) * clock_den / clock_num)
            .ok().and_then(|n| n.checked_add(origin)).ok_or_else(unavailable)?;
        let budget = self.seek_bytes.as_ref().cloned().ok_or_else(unavailable)?;
        let _budget = crate::matroska_flac::SeekReadLimit::new(budget);
        let to = self.reader.as_mut().ok_or_else(unavailable)?
            .seek(SeekMode::Accurate, SeekTo::TimeStamp { ts: anchor, track_id: self.track })
            .map_err(audio_error)?;
        let raw = to.actual_ts.saturating_sub(origin);
        let frame = if self.matroska {
            matroska_frame(raw, clock).and_then(|frame| frame.checked_add_signed(-self.timestamp_bias))
        } else {
            u64::try_from((u128::from(raw) * clock_num + clock_den / 2) / clock_den).ok()
        }.ok_or_else(unavailable)?;
        self.pending.clear();
        let start = frame.saturating_sub(self.initial_skip as u64);
        if start > absolute || absolute - start > MAX_REPLAY {
            return Err(unavailable());
        }
        let skip = (self.initial_skip as u64).saturating_sub(frame) as usize;
        self.reset_decoder(start, skip)?;
        self.discard_to(absolute)
    }

    fn discard_to(&mut self, absolute: u64) -> io::Result<()> {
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

    fn fill(&mut self) -> io::Result<bool> {
        while self.at == self.end_at {
            if self.end || self.total == Some(self.pos) {
                return Ok(false);
            }
            let reader = self
                .reader
                .as_mut()
                .ok_or_else(|| io::Error::other("Opus demuxer failed to restart"))?;
            let next = self.pending.pop_front().map_or_else(|| reader.next_packet(), Ok);
            let packet = match next {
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
        if absolute == self.pos { return Ok(()); }
        if !self.seekable {
            return Err(err(ErrorKind::Unsupported, "Opus source is not seekable"));
        }
        if absolute > self.pos && absolute - self.pos <= MAX_REPLAY {
            return self.discard_to(absolute);
        }
        if absolute <= MAX_REPLAY {
            self.reopen_from_start()?;
            return self.discard_to(absolute);
        }
        self.indexed_seek(absolute)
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
