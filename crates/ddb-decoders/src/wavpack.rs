use crate::{err, PcmSourceCodec};
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format};
use ddb_system_codecs::wavpack::WavPack;
use std::{
    io::{self, ErrorKind},
    path::Path,
};

pub(crate) struct WavPackPcm {
    decoder: WavPack,
    format: Format,
    codec: PcmSourceCodec,
    pos: u64,
    scratch: Vec<i32>,
}
impl WavPackPcm {
    pub fn open(path: &Path) -> io::Result<Self> {
        let decoder = WavPack::open(path)?;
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
