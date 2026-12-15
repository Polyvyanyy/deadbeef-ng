//! Stream legacy Musepack frames without a file-sized PCM buffer or index.

use crate::err;
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format, Media};
use oxideav_musepack::{
    huffman::Sv7BitReader,
    sv7_header::{Sv7HeaderFields, SV7_SAMPLES_PER_FRAME as FRAME},
    sv7_stream::{Sv7StreamDecoder, STEREO_FRAME_PCM_LEN},
    synthesis::SYNTHESIS_PRIME_SAMPLES,
};
use std::io::{self, BufReader, ErrorKind, Read, Seek, SeekFrom};

const PRIME: u64 = SYNTHESIS_PRIME_SAMPLES as u64;
const HEADER_SIZE: usize = 25;

fn invalid(message: &str) -> io::Error {
    err(ErrorKind::InvalidData, message)
}

fn codec_error(error: oxideav_musepack::Error) -> io::Error {
    invalid(&error.to_string())
}

fn tail_samples(value: u16) -> u64 {
    if value == 0 {
        FRAME
    } else {
        u64::from(value)
    }
}

/// SV7 packs its continuous bitstream into little-endian words. Retain
/// the unread part of the last word when a frame ends mid-word.
struct Words {
    source: BufReader<Box<dyn Media>>,
    bytes: Vec<u8>,
    cursor: usize,
    first_word: u64,
}

impl Words {
    fn ensure(&mut self, end: usize) -> io::Result<()> {
        let needed = end.div_ceil(32) * 4;
        while self.bytes.len() < needed {
            let mut word = [0; 4];
            self.source.read_exact(&mut word)?;
            word.reverse();
            self.bytes.extend_from_slice(&word);
        }
        Ok(())
    }

    fn reader(&self) -> io::Result<Sv7BitReader<'_>> {
        let mut reader = Sv7BitReader::new(&self.bytes[self.cursor / 8..]);
        reader
            .consume_bits((self.cursor % 8) as u8)
            .map_err(codec_error)?;
        Ok(reader)
    }

    fn advance(&mut self, bits: usize) {
        self.cursor += bits;
        let used = self.cursor / 32 * 4;
        self.bytes.drain(..used);
        self.cursor %= 32;
    }

    fn decode(&mut self, decoder: &mut Sv7StreamDecoder) -> io::Result<Vec<f64>> {
        self.ensure(self.cursor + 20)?;
        let body_bits = {
            let mut reader = self.reader()?;
            (usize::from(reader.read_bits(16).map_err(codec_error)?) << 4)
                | usize::from(reader.read_bits(4).map_err(codec_error)?)
        };
        if body_bits == 0 {
            return Err(invalid("empty Musepack SV7 frame"));
        }
        self.advance(20);
        // The 20-bit prefix bounds this allocation to one frame (128 KiB
        // plus word rounding). VLC lookup can peek past the body's end.
        self.ensure(self.cursor + body_bits)?;
        let len = self.bytes.len();
        self.bytes.extend_from_slice(&[0, 0]);
        let result = (|| {
            let mut reader = self.reader()?;
            let before = reader.bits_remaining();
            let pcm = decoder.decode_frame(&mut reader).map_err(codec_error)?;
            if before - reader.bits_remaining() != body_bits as u64 {
                return Err(invalid("Musepack SV7 frame bit count mismatch"));
            }
            Ok(pcm)
        })();
        self.bytes.truncate(len);
        if result.is_ok() {
            self.advance(body_bits);
        }
        result
    }

    fn trailer(&mut self) -> io::Result<u16> {
        self.ensure(self.cursor + 11)?;
        let value = self.reader()?.read_bits(11).map_err(codec_error)?;
        self.advance(11);
        Ok(value)
    }

    fn rewind(&mut self) -> io::Result<()> {
        self.source.seek(SeekFrom::Start(self.first_word))?;
        self.bytes.clear();
        self.cursor = HEADER_SIZE % 4 * 8;
        Ok(())
    }
}

pub(crate) fn is_signature(b: &[u8]) -> bool {
    b.starts_with(b"MP+") && b.get(3).is_some_and(|version| version & 15 == 7)
}

pub(crate) fn open(mut source: Box<dyn Media>, start: u64) -> io::Result<Box<dyn Decoder>> {
    let first_word = start
        .checked_add((HEADER_SIZE / 4 * 4) as u64)
        .ok_or_else(|| invalid("Musepack SV7 header offset overflow"))?;
    source.seek(SeekFrom::Start(start))?;
    let mut prefix = [0; HEADER_SIZE.next_multiple_of(4)];
    source.read_exact(&mut prefix)?;
    let header = Sv7HeaderFields::parse(&prefix).map_err(codec_error)?;
    if header.intensity_stereo {
        return Err(err(
            ErrorKind::Unsupported,
            "Musepack SV7 intensity stereo is unsupported",
        ));
    }
    let full = u64::from(header.frame_count) * FRAME;
    let total = if header.true_gapless && header.frame_count != 0 {
        let tail = tail_samples(header.last_frame_samples);
        if tail > FRAME {
            return Err(invalid(
                "Musepack SV7 final frame sample count exceeds 1152",
            ));
        }
        full - FRAME + tail
    } else {
        full.saturating_sub(PRIME)
    };
    let rate = header
        .sample_rate_hz()
        .ok_or_else(|| invalid("invalid Musepack SV7 sample rate"))?;
    let decoder = Sv7StreamDecoder::from_header(&header).map_err(codec_error)?;
    let mut words = Words {
        source: BufReader::with_capacity(4 * 1024, source),
        bytes: Vec::new(),
        cursor: 0,
        first_word,
    };
    words.rewind()?;
    Ok(Box::new(Sv7 {
        words,
        decoder,
        header,
        spec: Format {
            rate,
            channels: 2,
            encoding: Encoding::F32,
            channel_mask: 3,
        },
        total,
        pos: 0,
        raw_end: 0,
        pcm: Vec::with_capacity(STEREO_FRAME_PCM_LEN),
    }))
}

struct Sv7 {
    words: Words,
    decoder: Sv7StreamDecoder,
    header: Sv7HeaderFields,
    spec: Format,
    total: u64,
    pos: u64,
    raw_end: u64,
    pcm: Vec<f32>,
}

impl Sv7 {
    fn locate(&mut self, pos: u64) -> io::Result<usize> {
        let raw = pos + PRIME;
        if raw < self.raw_end.saturating_sub(FRAME) {
            // Preserve scalefactor, synthesis, and noise history on seek.
            self.words.rewind()?;
            self.decoder.reset();
            self.raw_end = 0;
        }
        while raw >= self.raw_end {
            let audio = self.words.decode(&mut self.decoder)?;
            if self.decoder.frames_decoded() == u64::from(self.header.frame_count) {
                let trailer = self.words.trailer()?;
                if self.header.true_gapless
                    && tail_samples(trailer) != tail_samples(self.header.last_frame_samples)
                {
                    return Err(invalid(
                        "Musepack SV7 gapless trailer disagrees with header",
                    ));
                }
                // If the presentation window overlaps the next frame,
                // the encoder wrote a coded synthesis tail after this trailer.
            }
            if audio.len() != STEREO_FRAME_PCM_LEN {
                return Err(invalid("unexpected Musepack SV7 synthesis length"));
            }
            self.pcm.clear();
            self.pcm
                .extend(audio.iter().map(|&sample| (sample / 32_768.0) as f32));
            self.raw_end += FRAME;
        }
        Ok((raw - (self.raw_end - FRAME)) as usize)
    }
}

impl Decoder for Sv7 {
    fn format(&self) -> Format {
        self.spec
    }

    fn total_frames(&self) -> Option<u64> {
        Some(self.total)
    }

    fn position(&self) -> u64 {
        self.pos
    }

    fn seek(&mut self, position: u64) -> io::Result<()> {
        if position > self.total {
            return Err(err(
                ErrorKind::InvalidInput,
                "seek beyond Musepack SV7 audio",
            ));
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
                "Musepack SV7 requires an F32 buffer",
            ));
        };
        if self.pos == self.total {
            return Ok(0);
        }
        if out.len() < 2 {
            return Err(err(
                ErrorKind::InvalidInput,
                "no complete Musepack SV7 sample fits",
            ));
        }
        let start = self.locate(self.pos)?;
        let count = (FRAME - start as u64)
            .min(self.total - self.pos)
            .min((out.len() / 2) as u64) as usize;
        out[..count * 2].copy_from_slice(&self.pcm[start * 2..(start + count) * 2]);
        self.pos += count as u64;
        Ok(count)
    }
}
