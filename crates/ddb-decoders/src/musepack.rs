//! Incremental Musepack SV8 container input.
use crate::err;
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format, Media};
use oxideav_musepack::{
    cns::CnsPrng,
    frame_reconstruct::zero_subband_matrix,
    huffman::Sv7BitReader,
    ms_stereo::{undo_ms_stereo_pinned, StereoSubbandMatrix},
    sh_header::StreamHeaderFields,
    sv8_crc::sv8_crc32,
    sv8_stereo_frame::{decode_sv8_stereo_frame, reconstruct_sv8_stereo_frame, Sv8FrameState},
    synthesis::{MultiChannelSynthesis, SYNTHESIS_PRIME_SAMPLES},
    SAMPLES_PER_FRAME_PER_CHANNEL,
};
use std::io::{self, ErrorKind, SeekFrom};

const MAX_PACKET: u64 = 8 * 1024 * 1024;
const FRAME: u64 = SAMPLES_PER_FRAME_PER_CHANNEL as u64;
const PRIME: u64 = SYNTHESIS_PRIME_SAMPLES as u64;

fn invalid(message: &str) -> io::Error {
    err(ErrorKind::InvalidData, message)
}
fn codec_error(error: oxideav_musepack::Error) -> io::Error {
    invalid(&error.to_string())
}

struct Packet {
    key: [u8; 2],
    payload: u64,
    next: u64,
}

fn packet(source: &mut dyn Media, pos: u64) -> io::Result<Packet> {
    source.seek(SeekFrom::Start(pos))?;
    let mut key = [0; 2];
    source.read_exact(&mut key)?;
    let mut size = 0u64;
    for n in 1..=10 {
        let mut b = [0; 1];
        source.read_exact(&mut b)?;
        size = size
            .checked_mul(128)
            .and_then(|s| s.checked_add(u64::from(b[0] & 127)))
            .ok_or_else(|| invalid("Musepack packet size overflow"))?;
        if b[0] & 128 == 0 {
            let header = 2 + n;
            let next = pos
                .checked_add(size)
                .filter(|&end| {
                    end >= pos
                        && size >= header
                        && source.byte_len().is_none_or(|total| end <= total)
                })
                .ok_or_else(|| invalid("Musepack packet outside stream"))?;
            return Ok(Packet {
                key,
                payload: pos + header,
                next,
            });
        }
    }
    Err(invalid("Musepack packet size header is too long"))
}

struct Synthesis {
    header: StreamHeaderFields,
    scalefactors: Sv8FrameState,
    noise: CnsPrng,
    filter: MultiChannelSynthesis,
}

impl Synthesis {
    fn new(header: StreamHeaderFields) -> io::Result<Self> {
        Ok(Self {
            header,
            scalefactors: Sv8FrameState::new(),
            noise: CnsPrng::new(),
            filter: MultiChannelSynthesis::new(2).map_err(codec_error)?,
        })
    }

    fn render(&mut self, subbands: &StereoSubbandMatrix, out: &mut Vec<f32>) -> io::Result<()> {
        let left = self
            .filter
            .synthesize_channel_frame(0, &subbands[0])
            .map_err(codec_error)?;
        out.clear();
        if self.header.channels == 1 {
            out.extend(left.iter().map(|&sample| (sample / 32_768.0) as f32));
        } else {
            let right = self
                .filter
                .synthesize_channel_frame(1, &subbands[1])
                .map_err(codec_error)?;
            out.extend(
                left.iter()
                    .zip(&right)
                    .flat_map(|(&l, &r)| [(l / 32_768.0) as f32, (r / 32_768.0) as f32]),
            );
        }
        Ok(())
    }

    fn decode(
        &mut self,
        data: &[u8],
        bits: usize,
        cursor: &mut usize,
        keyframe: bool,
        out: &mut Vec<f32>,
    ) -> io::Result<()> {
        if keyframe {
            self.scalefactors.reset();
        }
        let mut reader = Sv7BitReader::new(&data[*cursor / 8..]);
        reader
            .consume_bits((*cursor % 8) as u8)
            .map_err(codec_error)?;
        let start = reader.bits_remaining();
        let frame = decode_sv8_stereo_frame(
            &mut reader,
            self.header.max_band,
            keyframe,
            self.header.mid_side,
            &mut self.scalefactors,
            &mut self.noise,
        )
        .map_err(codec_error)?;
        *cursor += (start - reader.bits_remaining()) as usize;
        if *cursor > bits {
            return Err(invalid("Musepack frame exceeds packet data"));
        }
        let mut subbands = reconstruct_sv8_stereo_frame(&frame).map_err(codec_error)?;
        undo_ms_stereo_pinned(&mut subbands, &frame.ms_flags).map_err(codec_error)?;
        self.render(&subbands, out)
    }

    fn drain(&mut self, out: &mut Vec<f32>) -> io::Result<()> {
        let zero = zero_subband_matrix();
        self.render(&[zero; 2], out)
    }
}

pub(crate) fn open(mut source: Box<dyn Media>, start: u64) -> io::Result<Box<dyn Decoder>> {
    source.seek(SeekFrom::Start(start))?;
    let mut magic = [0; 4];
    source.read_exact(&mut magic)?;
    if &magic != b"MPCK" {
        return Err(invalid("missing Musepack SV8 stream marker"));
    }
    let mut cursor = start + 4;
    let mut found = None;
    for _ in 0..65_536 {
        let read = packet(source.as_mut(), cursor)?;
        cursor = read.next;
        match &read.key {
            b"SH" => {
                let len = read.next - read.payload;
                if !(9..=64).contains(&len) {
                    return Err(invalid("invalid Musepack stream header length"));
                }
                let mut bytes = [0; 64];
                let bytes = &mut bytes[..len as usize];
                source.read_exact(bytes)?;
                let header = StreamHeaderFields::parse(bytes).map_err(codec_error)?;
                if header.crc != sv8_crc32(&bytes[4..]) {
                    return Err(invalid("invalid Musepack stream header checksum"));
                }
                found = Some(header);
                break;
            }
            b"AP" | b"SE" => break,
            _ => {}
        }
    }
    let header = found.ok_or_else(|| invalid("missing Musepack stream header"))?;
    let rate = header
        .sample_rate_hz()
        .ok_or_else(|| invalid("invalid Musepack sample rate"))?;
    let channels = u16::from(header.channels);
    let channel_mask = match channels {
        1 => 4,
        2 => 3,
        _ => {
            return Err(err(
                ErrorKind::Unsupported,
                "Musepack decoder supports mono and stereo",
            ))
        }
    };
    let Some(total) = header.sample_count.checked_sub(header.beginning_silence) else {
        return Err(invalid("Musepack leading silence exceeds sample count"));
    };
    header
        .sample_count
        .checked_add(PRIME + FRAME)
        .ok_or_else(|| invalid("Musepack sample count overflow"))?;
    let spec = Format {
        rate,
        channels,
        encoding: Encoding::F32,
        channel_mask,
    };
    let coded_frames = header.sample_count.div_ceil(FRAME);
    let synthesis = Synthesis::new(header)?;
    Ok(Box::new(Sv8 {
        source,
        spec,
        synthesis,
        audio_start: cursor,
        next_packet: cursor,
        total,
        skip: PRIME + header.beginning_silence,
        coded_frames,
        remaining: coded_frames,
        ap: Vec::new(),
        ap_cursor: 0,
        ap_bits: 0,
        ap_frames: 0,
        first_packet_frame: true,
        pos: 0,
        raw_end: 0,
        pcm: Vec::new(),
    }))
}

struct Sv8 {
    source: Box<dyn Media>,
    spec: Format,
    synthesis: Synthesis,
    audio_start: u64,
    next_packet: u64,
    total: u64,
    skip: u64,
    coded_frames: u64,
    remaining: u64,
    ap: Vec<u8>,
    ap_cursor: usize,
    ap_bits: usize,
    ap_frames: u64,
    first_packet_frame: bool,
    pos: u64,
    raw_end: u64,
    pcm: Vec<f32>,
}

impl Sv8 {
    fn next_audio_packet(&mut self) -> io::Result<()> {
        for _ in 0..65_536 {
            let p = packet(self.source.as_mut(), self.next_packet)?;
            self.next_packet = p.next;
            match &p.key {
                b"AP" => {
                    let size = p.next - p.payload;
                    if !(1..=MAX_PACKET).contains(&size) {
                        return Err(invalid("Musepack audio packet exceeds decoder limit"));
                    }
                    self.ap.resize(size as usize + 2, 0);
                    self.source.read_exact(&mut self.ap[..size as usize])?;
                    self.ap[size as usize..].fill(0);
                    self.ap_bits = size as usize * 8;
                    self.ap_cursor = 0;
                    self.ap_frames = self
                        .remaining
                        .min(self.synthesis.header.frames_per_audio_packet());
                    self.first_packet_frame = true;
                    return Ok(());
                }
                b"SE" => break,
                b"SH" => return Err(invalid("duplicate Musepack stream header")),
                _ => {}
            }
        }
        Err(err(
            ErrorKind::UnexpectedEof,
            "Musepack stream ended before its declared audio frames",
        ))
    }

    fn next_frame(&mut self) -> io::Result<()> {
        if self.ap_frames == 0 && self.remaining != 0 {
            self.next_audio_packet()?;
        }
        if self.ap_frames != 0 {
            self.synthesis.decode(
                &self.ap,
                self.ap_bits,
                &mut self.ap_cursor,
                self.first_packet_frame,
                &mut self.pcm,
            )?;
            self.first_packet_frame = false;
            self.ap_frames -= 1;
            self.remaining -= 1;
        } else if self.ap_bits.saturating_sub(self.ap_cursor) >= 8 {
            // A final AP may include one coded filterbank tail. The
            // presentation window can extend less than one frame beyond
            // the nominal coded audio, so at most one extra is needed.
            self.synthesis.decode(
                &self.ap,
                self.ap_bits,
                &mut self.ap_cursor,
                false,
                &mut self.pcm,
            )?;
            self.ap_cursor = self.ap_bits;
        } else {
            self.synthesis.drain(&mut self.pcm)?;
        }
        if self.pcm.len() != FRAME as usize * usize::from(self.spec.channels) {
            return Err(invalid("unexpected Musepack synthesis length"));
        }
        self.raw_end += FRAME;
        Ok(())
    }

    fn locate(&mut self, pos: u64) -> io::Result<usize> {
        let raw = self.skip + pos;
        if raw < self.raw_end.saturating_sub(FRAME) {
            // The subband filter and noise generator both retain history.
            // Replaying from the beginning gives exactly the same samples,
            // including PNS, without keeping decoded audio in memory.
            self.synthesis = Synthesis::new(self.synthesis.header)?;
            self.next_packet = self.audio_start;
            self.remaining = self.coded_frames;
            self.ap_frames = 0;
            self.ap_bits = 0;
            self.ap_cursor = 0;
            self.raw_end = 0;
        }
        while raw >= self.raw_end {
            self.next_frame()?;
        }
        Ok((raw - (self.raw_end - FRAME)) as usize)
    }
}
impl Decoder for Sv8 {
    fn format(&self) -> Format {
        self.spec
    }
    fn position(&self) -> u64 {
        self.pos
    }
    fn total_frames(&self) -> Option<u64> {
        Some(self.total)
    }

    fn seek(&mut self, position: u64) -> io::Result<()> {
        if position > self.total {
            return Err(err(ErrorKind::InvalidInput, "seek beyond Musepack audio"));
        }
        if position < self.total {
            self.locate(position)?;
        }
        self.pos = position;
        Ok(())
    }

    fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
        let AudioMut::F32(out) = dst else {
            return Err(err(
                ErrorKind::InvalidInput,
                "Musepack requires an F32 buffer",
            ));
        };
        if self.pos == self.total {
            return Ok(0);
        }
        let channels = usize::from(self.spec.channels);
        if out.len() < channels {
            return Err(err(
                ErrorKind::InvalidInput,
                "no complete Musepack sample fits",
            ));
        }
        let start = self.locate(self.pos)?;
        let available = (FRAME as usize - start).min(out.len() / channels);
        let n = ((self.total - self.pos).min(available as u64)) as usize;
        out[..n * channels].copy_from_slice(&self.pcm[start * channels..(start + n) * channels]);
        self.pos += n as u64;
        Ok(n)
    }
}
