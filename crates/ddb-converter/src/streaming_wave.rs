use crate::{bad, wave_header, DitherMode};
use ddb_dsp::IntegerDither;
use ddb_plugin_api::{Encoding, Format};
use std::{
    fs::File,
    io::{self, Seek, SeekFrom, Write},
    path::Path,
};

/// A seekable streaming PCM file. Reserves a RIFF JUNK block and promotes it
/// to RF64/ds64 when lengths don't fit classic RIFF. Memory is block-bounded.
pub struct StreamingWave {
    file: File,
    format: Format,
    width: usize,
    data_at: u64,
    frames: u64,
    quantizer: Option<IntegerDither>,
    bytes: Vec<u8>,
}

impl StreamingWave {
    pub fn create(path: &Path, format: Format, dither: DitherMode) -> io::Result<Self> {
        let (header, bits) = wave_header(format)?;
        let width = usize::from(bits) / 8;
        let mut file = File::options().write(true).create_new(true).open(path)?;
        file.write_all(&header[..12])?;
        file.write_all(b"JUNK\x1c\0\0\0")?;
        file.write_all(&[0; 28])?;
        file.write_all(&header[12..])?;
        let data_at = file.stream_position()?;
        let quantizer = match format.encoding {
            Encoding::S32 { valid_bits } => Some(IntegerDither::new(
                dither,
                valid_bits,
                format.channels.into(),
                0,
            )?),
            Encoding::F32 => None,
            Encoding::DsdMsb => return Err(bad("WAVE export requires PCM")),
        };
        Ok(Self {
            file,
            format,
            width,
            data_at,
            frames: 0,
            quantizer,
            bytes: Vec::new(),
        })
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    fn write_block(&mut self, count: usize) -> io::Result<()> {
        if count % usize::from(self.format.channels) != 0 {
            return Err(bad("partial frame in WAVE export"));
        }
        self.frames = self
            .frames
            .checked_add((count / usize::from(self.format.channels)) as u64)
            .ok_or_else(|| bad("WAVE frame count overflow"))?;
        self.file.write_all(&self.bytes)
    }

    fn encode_integer(width: usize, out: &mut Vec<u8>, sample: i32) {
        if width == 1 {
            out.push(((sample >> 24) + 128) as u8);
        } else {
            out.extend_from_slice(&sample.to_le_bytes()[4 - width..]);
        }
    }

    pub fn push_s32(&mut self, samples: &[i32], normalize: bool) -> io::Result<()> {
        self.bytes.clear();
        for (index, &input) in samples.iter().enumerate() {
            if self.format.encoding == Encoding::F32 {
                self.bytes.extend_from_slice(
                    &((f64::from(input) / 2_147_483_648.0) as f32).to_le_bytes(),
                );
            } else {
                let sample = if normalize {
                    self.quantizer
                        .as_mut()
                        .ok_or_else(|| bad("Missing integer quantizer"))?
                        .quantize(
                            f64::from(input) / 2_147_483_648.0,
                            index % usize::from(self.format.channels),
                        )
                } else {
                    input
                };
                Self::encode_integer(self.width, &mut self.bytes, sample);
            }
        }
        self.write_block(samples.len())
    }

    pub fn push_f32(&mut self, samples: &[f32]) -> io::Result<()> {
        self.bytes.clear();
        for (index, &sample) in samples.iter().enumerate() {
            if !sample.is_finite() {
                return Err(bad("Invalid non-finite PCM sample"));
            }
            if let Some(quantizer) = self.quantizer.as_mut() {
                let code = quantizer
                    .quantize(f64::from(sample), index % usize::from(self.format.channels));
                Self::encode_integer(self.width, &mut self.bytes, code);
            } else {
                self.bytes.extend_from_slice(&sample.to_le_bytes());
            }
        }
        self.write_block(samples.len())
    }

    pub fn finish(mut self) -> io::Result<()> {
        let pcm = self
            .file
            .stream_position()?
            .checked_sub(self.data_at)
            .ok_or_else(|| bad("Invalid WAVE data length"))?;
        if pcm % 2 == 1 {
            self.file.write_all(&[0])?;
        }
        let riff = self.file.stream_position()? - 8;
        let rf64 = riff >= u64::from(u32::MAX);
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(if rf64 { b"RF64" } else { b"RIFF" })?;
        self.file
            .write_all(&(if rf64 { u32::MAX } else { riff as u32 }).to_le_bytes())?;
        if rf64 {
            self.file.seek(SeekFrom::Start(12))?;
            self.file.write_all(b"ds64\x1c\0\0\0")?;
            self.file.write_all(&riff.to_le_bytes())?;
            self.file.write_all(&pcm.to_le_bytes())?;
            self.file.write_all(&self.frames.to_le_bytes())?;
            self.file.write_all(&0u32.to_le_bytes())?;
        }
        if self.format.encoding == Encoding::F32 {
            self.file.seek(SeekFrom::Start(self.data_at - 12))?;
            self.file
                .write_all(&(self.frames.min(u64::from(u32::MAX)) as u32).to_le_bytes())?;
        }
        self.file.seek(SeekFrom::Start(self.data_at - 4))?;
        self.file
            .write_all(&(if rf64 { u32::MAX } else { pcm as u32 }).to_le_bytes())?;
        self.file.sync_all()
    }
}
