//! Bounded conversion batches and WAVE export.
#![forbid(unsafe_code)]
mod streaming_wave;
pub use streaming_wave::StreamingWave;
mod preflight;
mod presets;

pub use presets::{WavPresetBook, WavPresetEntry, WavPresetId};

pub use ddb_dsp::DitherMode;
use ddb_dsp::IntegerDither;
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format, TrackKey};
use preflight::{check_destinations, WavSize};
pub use preflight::{inspect_wav_audio, preflight_wav, WavAudioPlan, WavOutputPlan};
use std::{
    fs::{self, File, OpenOptions},
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, ErrorKind, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    thread,
};

fn bad(message: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message)
}
fn cancelled() -> io::Error {
    io::Error::new(ErrorKind::Interrupted, "conversion cancelled")
}

/// Sanitize a filename component without interpreting metadata as a path.
pub fn portable_component(s: &str) -> String {
    let mut b: String = s
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    b.truncate(
        b.char_indices()
            .find(|(i, _)| *i >= 180)
            .map_or(b.len(), |(i, _)| i),
    );
    b = b.trim_matches(|c: char| c == ' ' || c == '.').to_owned();
    if b.is_empty() {
        return "_".to_owned();
    }
    let stem = b
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$")
        || (stem.starts_with("COM") || stem.starts_with("LPT"))
            && matches!(
                stem.get(3..),
                Some("0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
            );
    if device {
        b.insert(0, '_');
    }
    b
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Existing {
    Replace,
    Skip,
    Error,
}

/// Explicit WAVE output precision. The default preserves integer valid bits
/// and float PCM bytes; it never quantizes or dithers. The integer choices
/// apply the selected dither only when converting from greater precision.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WavPreset {
    #[default]
    Preserve,
    Pcm16(DitherMode),
    Pcm24(DitherMode),
    Pcm32(DitherMode),
    Float32,
}

/// Effective result of selecting a preset for one source format.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WavTarget {
    pub format: Format,
    /// Integer quantization occurs even if dither is explicitly Off.
    pub quantizes_to_integer: bool,
    /// Off when precision is preserved or widened, or the destination is float.
    pub dither: DitherMode,
}

impl WavPreset {
    /// Resolve the exact WAVE format and whether integer dither can apply.
    /// Integer-to-float conversion can round beyond F32's precision; in that
    /// case it rounds once to the nearest representable float, without dither.
    pub fn inspect(self, source: Format) -> io::Result<WavTarget> {
        source.validate()?;
        let source_bits = match source.encoding {
            Encoding::S32 { valid_bits } => Some(valid_bits),
            Encoding::F32 => None,
            Encoding::DsdMsb => return Err(bad("convert DSD to PCM before WAVE export")),
        };
        let (encoding, quantizes_to_integer, mode) = match self {
            Self::Preserve => (source.encoding, false, DitherMode::Off),
            Self::Float32 => (Encoding::F32, false, DitherMode::Off),
            Self::Pcm16(mode) | Self::Pcm24(mode) | Self::Pcm32(mode) => {
                let valid_bits = match self {
                    Self::Pcm16(_) => 16,
                    Self::Pcm24(_) => 24,
                    _ => 32,
                };
                (
                    Encoding::S32 { valid_bits },
                    source_bits.is_none_or(|precision| precision > valid_bits),
                    mode,
                )
            }
        };
        let format = Format { encoding, ..source };
        WavSize::new(format)?;
        Ok(WavTarget {
            format,
            quantizes_to_integer,
            dither: if quantizes_to_integer {
                mode
            } else {
                DitherMode::Off
            },
        })
    }
}

impl WavTarget {
    fn quantizer(self, keys: &[TrackKey]) -> io::Result<Option<IntegerDither>> {
        let Encoding::S32 { valid_bits } = self.format.encoding else {
            return Ok(None);
        };
        if !self.quantizes_to_integer {
            return Ok(None);
        }
        // Seed per ordered selection, independent of decoder read size or scheduling.
        let mut seed = DefaultHasher::new();
        keys.hash(&mut seed);
        valid_bits.hash(&mut seed);
        IntegerDither::new(
            self.dither,
            valid_bits,
            usize::from(self.format.channels),
            seed.finish(),
        )
        .map(Some)
    }
}

pub struct WavJob {
    pub sources: Vec<TrackKey>,
    /// Resolved local source paths for rejecting input/output aliases.
    pub source_paths: Vec<PathBuf>,
    pub destination: PathBuf,
    pub existing: Existing,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Written { frames: u64 },
    Skipped,
}

struct Temp {
    path: PathBuf,
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}
static NONCE: AtomicUsize = AtomicUsize::new(0);

fn temporary(parent: &Path) -> io::Result<(Temp, File)> {
    for _ in 0..128 {
        let n = NONCE.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(".deadbeef-{}-{n}.tmp", std::process::id()));
        match OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
        {
            Ok(file) => return Ok((Temp { path }, file)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        ErrorKind::AlreadyExists,
        "no unused staging name",
    ))
}

fn wave_header(format: Format) -> io::Result<(Vec<u8>, u16)> {
    format.validate()?;
    let (bits, valid, code) = match format.encoding {
        Encoding::F32 => (32, 32, 3),
        Encoding::S32 { valid_bits } => (
            u16::from(valid_bits).div_ceil(8) * 8,
            u16::from(valid_bits),
            1,
        ),
        Encoding::DsdMsb => return Err(bad("convert DSD to PCM before WAVE export")),
    };
    let ext = bits > 16 || format.channels > 2 || valid != bits;
    let align = format
        .channels
        .checked_mul(bits / 8)
        .ok_or_else(|| bad("WAVE block alignment overflow"))?;
    let rate = format
        .rate
        .checked_mul(u32::from(align))
        .ok_or_else(|| bad("WAVE byte rate overflow"))?;
    let mut h = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
    h.extend((if ext { 40u32 } else { 16u32 }).to_le_bytes());
    h.extend((if ext { 0xfffeu16 } else { code }).to_le_bytes());
    h.extend(format.channels.to_le_bytes());
    h.extend(format.rate.to_le_bytes());
    h.extend(rate.to_le_bytes());
    h.extend(align.to_le_bytes());
    h.extend(bits.to_le_bytes());
    if ext {
        h.extend(22u16.to_le_bytes());
        h.extend(valid.to_le_bytes());
        let mask = if format.channel_mask.count_ones() == u32::from(format.channels) {
            format.channel_mask
        } else {
            0
        };
        h.extend(mask.to_le_bytes());
        h.extend(u32::from(code).to_le_bytes());
        h.extend([0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113]);
    }
    if code == 3 {
        h.extend(b"fact\x04\0\0\0\0\0\0\0");
    }
    h.extend(b"data\0\0\0\0");
    Ok((h, bits))
}

/// Convert or concatenate ranges without rounding sample boundaries. When
/// concatenating, all sources must have exactly the same PCM format.
pub fn wav(
    job: &WavJob,
    open: &(impl Fn(&TrackKey) -> io::Result<Box<dyn Decoder>> + Sync),
    cancel: &AtomicBool,
    progress: &(impl Fn(u64) + Sync),
) -> io::Result<Outcome> {
    wav_with_metadata(job, open, cancel, progress, &|_| Ok(()))
}

/// Export using an explicitly chosen precision and dither mode.
pub fn wav_with_preset(
    job: &WavJob,
    preset: WavPreset,
    open: &(impl Fn(&TrackKey) -> io::Result<Box<dyn Decoder>> + Sync),
    cancel: &AtomicBool,
    progress: &(impl Fn(u64) + Sync),
) -> io::Result<Outcome> {
    wav_with_preset_and_metadata(job, preset, open, cancel, progress, &|_| Ok(()))
}

/// Apply tags and artwork to the closed, unpublished WAVE file. A metadata
/// failure aborts the output and removes staging just like an encode failure.
pub fn wav_with_metadata(
    job: &WavJob,
    open: &(impl Fn(&TrackKey) -> io::Result<Box<dyn Decoder>> + Sync),
    cancel: &AtomicBool,
    progress: &(impl Fn(u64) + Sync),
    metadata: &(impl Fn(&Path) -> io::Result<()> + Sync),
) -> io::Result<Outcome> {
    wav_with_preset_and_metadata(job, WavPreset::Preserve, open, cancel, progress, metadata)
}

/// Export the selected PCM precision, then apply tags and artwork before
/// publishing. Cancellation or any decode/encode/metadata error leaves an
/// existing destination untouched.
pub fn wav_with_preset_and_metadata(
    job: &WavJob,
    preset: WavPreset,
    open: &(impl Fn(&TrackKey) -> io::Result<Box<dyn Decoder>> + Sync),
    cancel: &AtomicBool,
    progress: &(impl Fn(u64) + Sync),
    metadata: &(impl Fn(&Path) -> io::Result<()> + Sync),
) -> io::Result<Outcome> {
    if cancel.load(Ordering::Relaxed) {
        return Err(cancelled());
    }
    let exists = check_destinations(std::slice::from_ref(job))?[0];
    if exists {
        match job.existing {
            Existing::Skip => return Ok(Outcome::Skipped),
            Existing::Error => return Err(preflight::existing(&job.destination)),
            Existing::Replace => {}
        }
    }
    let mut keys = job.sources.iter();
    let key = keys.next().ok_or_else(|| bad("no source to convert"))?;
    let mut decoder = open(key)?;
    let format = decoder.format();
    let choice = preset.inspect(format)?;
    let target = choice.format;
    let mut quantizer = choice.quantizer(&job.sources)?;
    let (h, bits) = wave_header(target)?;
    let size = WavSize::new(target)?;
    let parent = job
        .destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let (temp, mut file) = temporary(parent)?;
    file.write_all(&h)?;
    let ch = usize::from(format.channels);
    let width = usize::from(bits) / 8;
    let cap = 4096.min(65_536 / ch).max(1);
    let mut buffer = Vec::with_capacity(cap * ch * width);
    let mut int = vec![0; cap * ch];
    let mut float = vec![0.0; cap * ch];
    let mut total = 0u64;
    let mut bytes = 0u32;
    for (i, key) in job.sources.iter().enumerate() {
        if i != 0 {
            decoder = open(key)?;
        }
        if decoder.format() != format {
            return Err(bad("input audio formats differ"));
        }
        let mut pos = key.range.start;
        let end = key.range.end.or_else(|| decoder.total_frames());
        if end.is_some_and(|end| end < pos) {
            return Err(bad("reversed source range"));
        }
        if pos != decoder.position() {
            decoder.seek(pos)?;
        }
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(cancelled());
            }
            let limit = end.map_or(cap, |n| (n - pos).min(cap as u64) as usize);
            if limit == 0 {
                break;
            }
            let frames = match format.encoding {
                Encoding::F32 => decoder.read(AudioMut::F32(&mut float[..limit * ch]))?,
                _ => decoder.read(AudioMut::S32(&mut int[..limit * ch]))?,
            };
            if frames > limit {
                return Err(bad("decoder returned more frames than requested"));
            }
            if frames == 0 {
                if end.is_some_and(|n| n > pos) {
                    return Err(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "source ended before range boundary",
                    ));
                }
                break;
            }
            buffer.clear();
            for i in 0..frames * ch {
                if target.encoding == Encoding::F32 {
                    let value = match format.encoding {
                        Encoding::F32 => float[i],
                        _ => (f64::from(int[i]) / 2_147_483_648.0) as f32,
                    };
                    buffer.extend(value.to_le_bytes());
                    continue;
                }
                let value = if let Some(quantizer) = &mut quantizer {
                    let sample = match format.encoding {
                        Encoding::F32 if float[i].is_finite() => f64::from(float[i]),
                        Encoding::F32 => {
                            return Err(io::Error::new(
                                ErrorKind::InvalidData,
                                "non-finite PCM in integer WAVE conversion",
                            ));
                        }
                        _ => f64::from(int[i]) / 2_147_483_648.0,
                    };
                    quantizer.quantize(sample, i % ch)
                } else {
                    int[i]
                };
                if width == 1 {
                    buffer.push(((value >> 24) + 128) as u8);
                } else {
                    buffer.extend_from_slice(&value.to_le_bytes()[4 - width..]);
                }
            }
            total = total
                .checked_add(frames as u64)
                .ok_or_else(|| bad("output frame count overflow"))?;
            bytes = size.pcm_bytes(total)?;
            file.write_all(&buffer)?;
            pos = pos
                .checked_add(frames as u64)
                .ok_or_else(|| bad("source length overflow"))?;
            progress(total);
        }
    }
    if bytes % 2 != 0 {
        file.write_all(&[0])?;
    }
    file.seek(SeekFrom::Start(4))?;
    file.write_all(&(size.header_bytes - 8 + (bytes % 2) + bytes).to_le_bytes())?;
    file.seek(SeekFrom::Start(h.len() as u64 - 4))?;
    file.write_all(&bytes.to_le_bytes())?;
    if target.encoding == Encoding::F32 {
        file.seek(SeekFrom::Start(h.len() as u64 - 12))?;
        file.write_all(&(total as u32).to_le_bytes())?;
    }
    file.sync_all()?;
    drop(file);
    if cancel.load(Ordering::Relaxed) {
        return Err(cancelled());
    }
    metadata(&temp.path)?;
    let staged = File::open(&temp.path)?;
    if staged.metadata()?.len() > u64::from(u32::MAX) + 8 {
        return Err(bad("output with metadata exceeds the RIFF/WAVE size limit"));
    }
    staged.sync_all()?;
    drop(staged);
    if cancel.load(Ordering::Relaxed) {
        return Err(cancelled());
    }
    check_destinations(std::slice::from_ref(job))?;
    if job.existing == Existing::Replace {
        fs::rename(&temp.path, &job.destination)?;
    } else {
        match fs::hard_link(&temp.path, &job.destination) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists && job.existing == Existing::Skip => {
                return Ok(Outcome::Skipped)
            }
            Err(e) => return Err(e),
        }
    }
    Ok(Outcome::Written { frames: total })
}

/// Convert independent outputs in parallel. Progress contains a job index
/// and its successfully written frame count; results retain input order.
pub fn batch_wav(
    jobs: &[WavJob],
    workers: Option<usize>,
    open: impl Fn(&TrackKey) -> io::Result<Box<dyn Decoder>> + Sync,
    cancel: &AtomicBool,
    progress: impl Fn(usize, u64) + Sync,
) -> io::Result<Vec<io::Result<Outcome>>> {
    batch_wav_with_metadata(jobs, workers, open, cancel, progress, |_, _| Ok(()))
}

/// Export independently staged files and attach their tags and artwork before
/// publication. The metadata callback runs in the owning conversion worker.
pub fn batch_wav_with_metadata(
    jobs: &[WavJob],
    workers: Option<usize>,
    open: impl Fn(&TrackKey) -> io::Result<Box<dyn Decoder>> + Sync,
    cancel: &AtomicBool,
    progress: impl Fn(usize, u64) + Sync,
    metadata: impl Fn(usize, &Path) -> io::Result<()> + Sync,
) -> io::Result<Vec<io::Result<Outcome>>> {
    batch_wav_with_preset_and_metadata(
        jobs,
        WavPreset::Preserve,
        workers,
        open,
        cancel,
        progress,
        metadata,
    )
}

/// Export a batch with one explicit precision selection. Quantizer state
/// belongs to each staged output, not to the pool, and survives short reads
/// and adjacent concatenated input ranges within that output.
pub fn batch_wav_with_preset_and_metadata(
    jobs: &[WavJob],
    preset: WavPreset,
    workers: Option<usize>,
    open: impl Fn(&TrackKey) -> io::Result<Box<dyn Decoder>> + Sync,
    cancel: &AtomicBool,
    progress: impl Fn(usize, u64) + Sync,
    metadata: impl Fn(usize, &Path) -> io::Result<()> + Sync,
) -> io::Result<Vec<io::Result<Outcome>>> {
    // Reject collisions with all input paths before launching any worker,
    // including a destination that aliases another job's source.
    check_destinations(jobs)?;
    let workers = workers
        .unwrap_or_else(|| thread::available_parallelism().map_or(1, usize::from))
        .clamp(1, 64)
        .min(jobs.len());
    let next = AtomicUsize::new(0);
    let mut result = thread::scope(|scope| {
        let mut active = Vec::new();
        for _ in 0..workers {
            active.push(thread::Builder::new().spawn_scoped(scope, || {
                let mut done = Vec::new();
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(job) = jobs.get(i) else {
                        break;
                    };
                    done.push((
                        i,
                        wav_with_preset_and_metadata(
                            job,
                            preset,
                            &open,
                            cancel,
                            &|frames| progress(i, frames),
                            &|path| metadata(i, path),
                        ),
                    ));
                }
                done
            })?);
        }
        let mut all = Vec::with_capacity(jobs.len());
        for thread in active {
            all.extend(
                thread
                    .join()
                    .map_err(|_| io::Error::other("conversion worker panicked"))?,
            );
        }
        Ok::<_, io::Error>(all)
    })?;
    result.sort_unstable_by_key(|(i, _)| *i);
    Ok(result.into_iter().map(|(_, r)| r).collect())
}
