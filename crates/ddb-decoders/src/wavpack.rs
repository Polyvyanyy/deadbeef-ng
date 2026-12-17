use crate::{err, PcmSourceCodec};
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format, Media};
use ddb_system_codecs::wavpack::{Input, WavPack};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};

// Retain the exact bytes examined when the VFS has no byte-seek support.
struct Prefix {
    source: Box<dyn Media>,
    bytes: Vec<u8>,
    next: usize,
}
impl Read for Prefix {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.next == self.bytes.len() { return self.source.read(out); }
        let n = out.len().min(self.bytes.len() - self.next);
        out[..n].copy_from_slice(&self.bytes[self.next..self.next+n]);
        self.next += n;
        Ok(n)
    }
}
impl Seek for Prefix {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        Err(err(ErrorKind::Unsupported, "media source is not byte-seekable"))
    }
}
impl Media for Prefix {
    fn is_seekable(&self) -> bool { false }
    fn byte_len(&self) -> Option<u64> { self.source.byte_len() }
}

pub(super) fn sniff(mut source: Box<dyn Media>) -> io::Result<(Box<dyn Media>, Option<bool>)> {
    let seekable = source.is_seekable();
    let mut bytes = [0; 28];
    let mut count = 0;
    while count < 4 || (count >= 4 && count < bytes.len() && bytes.starts_with(b"wvpk")) {
        let end = if count < 4 { 4 } else { bytes.len() };
        match source.read(&mut bytes[count..end]) {
            Ok(0) => break,
            Ok(got) => count += got,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    let mut hybrid = None;
    if bytes.starts_with(b"wvpk") && count == bytes.len() {
        let flags = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
        if flags & 0x8000_0000 != 0 {
            return Err(err(ErrorKind::Unsupported, "WavPack DSD needs the native DSD decoder"));
        }
        hybrid = Some(flags & 8 != 0);
    }
    if seekable { source.seek(SeekFrom::Start(0))?; }
    else { source = Box::new(Prefix { source, bytes: bytes[..count].to_vec(), next: 0 }); }
    Ok((source, hybrid))
}

fn input(media: Box<dyn Media>) -> Box<Input> {
    let seekable = media.is_seekable();
    let len = media.byte_len();
    Box::new(Input::new(Box::new(media), seekable, len))
}

pub(crate) struct WavPackPcm {
    decoder: WavPack,
    format: Format,
    codec: PcmSourceCodec,
    pos: u64,
    scratch: Vec<i32>,
}
impl WavPackPcm {
    pub fn open(source: Box<dyn Media>, hybrid: bool) -> io::Result<Self> {
        let correction = if hybrid { source.wavpack_correction().ok().flatten() } else { None };
        let decoder = WavPack::open(input(source), correction.map(input))?;
        let info = decoder.info;
        let codec = match (info.hybrid, info.lossless) {
            (true, true) => PcmSourceCodec::WavPackHybridLossless,
            (true, false) => PcmSourceCodec::WavPackHybridLossy,
            (false, _) => PcmSourceCodec::WavPackLossless,
        };
        Ok(Self {
            decoder,
            codec,
            pos: 0,
            format: Format {
                rate: info.rate,
                channels: info.channels,
                channel_mask: info.mask,
                encoding: if info.float {
                    Encoding::F32
                } else {
                    Encoding::S32 {
                        valid_bits: info.bits,
                    }
                },
            },
            scratch: vec![0; 4096 * usize::from(info.channels)],
        })
    }
}
impl Decoder for WavPackPcm {
    fn format(&self) -> Format {
        self.format
    }
    fn source_codec(&self) -> Option<PcmSourceCodec> {
        Some(self.codec)
    }
    fn position(&self) -> u64 {
        self.pos
    }
    fn total_frames(&self) -> Option<u64> {
        self.decoder.info.frames
    }
    fn seek(&mut self, absolute: u64) -> io::Result<()> {
        if absolute == self.pos { return Ok(()); }
        if !self.decoder.is_seekable() {
            return Err(err(ErrorKind::Unsupported, "WavPack input does not support seeking"));
        }
        if self.total_frames() != Some(absolute) {
            self.decoder.seek(absolute)?;
        }
        self.pos = absolute;
        Ok(())
    }
    fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
        if self.total_frames() == Some(self.pos) {
            return Ok(0);
        }
        let ch = usize::from(self.format.channels);
        let frames = match dst {
            AudioMut::S32(out) if !self.decoder.info.float && out.len() >= ch => {
                let n = self.decoder.read(out)?;
                for sample in &mut out[..n * ch] {
                    *sample <<= 32 - self.decoder.info.bits;
                }
                n
            }
            AudioMut::F32(out) if self.decoder.info.float && out.len() >= ch => {
                let samples = (out.len() / ch).min(4096) * ch;
                let n = self.decoder.read(&mut self.scratch[..samples])?;
                for (dst, src) in out.iter_mut().zip(&self.scratch[..n * ch]) {
                    *dst = f32::from_bits(*src as u32);
                }
                n
            }
            _ => return Err(err(ErrorKind::InvalidInput, "wrong WavPack PCM buffer")),
        };
        self.pos += frames as u64;
        Ok(frames)
    }
}
