//! Read-only WAVE planning with exact frame and RIFF size checks.

use crate::{bad, wave_header, Existing, WavJob, WavPreset, WavTarget};
use ddb_plugin_api::{Decoder, Format, TrackKey};
use std::{
    collections::HashSet,
    env,
    fs::{self, Metadata},
    io::{self, ErrorKind},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

const MAX_OUTPUTS: usize = 4096;
const MAX_SOURCES: usize = 16_384;

/// The preview describes audio only, before optional tags/cover art.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WavOutputPlan {
    Ready {
        destination: PathBuf,
        target: WavTarget,
        frames: u64,
        pcm_bytes: u32,
    },
    Skipped {
        destination: PathBuf,
    },
}

/// Exact audio portion of a WAVE preview. Does not inspect destinations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WavAudioPlan {
    pub target: WavTarget,
    pub frames: u64,
    pub pcm_bytes: u32,
}

#[derive(Clone, Copy)]
pub(super) struct WavSize {
    pub header_bytes: u32,
    frame_bytes: u32,
}

impl WavSize {
    pub fn new(format: Format) -> io::Result<Self> {
        let (h, bits) = wave_header(format)?;
        Ok(Self {
            header_bytes: h.len() as u32,
            frame_bytes: u32::from(bits / 8) * u32::from(format.channels),
        })
    }

    pub fn pcm_bytes(self, frames: u64) -> io::Result<u32> {
        let data = frames
            .checked_mul(u64::from(self.frame_bytes))
            .ok_or_else(too_large)?;
        let limit = u64::from(u32::MAX - (self.header_bytes - 8));
        if data <= limit - data % 2 {
            Ok(data as u32)
        } else {
            Err(too_large())
        }
    }
}

fn too_large() -> io::Error {
    io::Error::new(
        ErrorKind::Unsupported,
        "output exceeds the RIFF/WAVE size limit; split the source ranges",
    )
}

pub(super) fn existing(path: &Path) -> io::Error {
    io::Error::new(
        ErrorKind::AlreadyExists,
        format!("output already exists: {}", path.display()),
    )
}

/// Preview a new, finite batch without writing files or creating directories.
/// Use `Existing::Error` for a new output, or `Existing::Skip` to leave a
/// pre-existing file untouched. This no-overwrite preview rejects
/// `Existing::Replace`. Supply resolved local source paths when
/// their URI is not an absolute path. The opener returns the full native
/// decoder; track ranges are interpreted in its absolute PCM frames.
/// Convert in a worker: opening and seeking a decoder may require I/O.
/// Run the conversion with the same jobs and policy. File and decoder state
/// can change between the two operations.
pub fn preflight_wav(
    jobs: &[WavJob],
    preset: WavPreset,
    open: &impl Fn(&TrackKey) -> io::Result<Box<dyn Decoder>>,
) -> io::Result<Vec<WavOutputPlan>> {
    if jobs.is_empty() {
        return Err(bad("no outputs selected for conversion"));
    }
    let exists = check_destinations(jobs)?;
    // Check every destination before opening the first input.
    for (job, exists) in jobs.iter().zip(&exists) {
        if job.existing == Existing::Replace {
            return Err(bad("WAVE preflight requires a no-overwrite output policy"));
        }
        if *exists && job.existing != Existing::Skip {
            return Err(existing(&job.destination));
        }
        if job.sources.is_empty() {
            return Err(bad("no source to convert"));
        }
    }
    let mut results = Vec::with_capacity(jobs.len());
    for (index, (job, exists)) in jobs.iter().zip(exists).enumerate() {
        let destination = job.destination.clone();
        if exists {
            results.push(WavOutputPlan::Skipped { destination });
            continue;
        }
        let audio = inspect_wav_audio(&job.sources, preset, open).map_err(|error| {
            io::Error::new(error.kind(), format!("output {}: {error}", index + 1))
        })?;
        results.push(WavOutputPlan::Ready {
            destination,
            target: audio.target,
            frames: audio.frames,
            pcm_bytes: audio.pcm_bytes,
        });
    }
    Ok(results)
}

/// Inspect finite input ranges and WAVE size without inspecting or creating a
/// destination. A caller using this for future directories must validate their
/// path separately, then use normal checked conversion to write.
pub fn inspect_wav_audio(
    sources: &[TrackKey],
    preset: WavPreset,
    open: &impl Fn(&TrackKey) -> io::Result<Box<dyn Decoder>>,
) -> io::Result<WavAudioPlan> {
    if sources.len() > MAX_SOURCES {
        return Err(bad("too many WAVE source ranges"));
    }
    let mut first_format = None;
    let mut frames = 0u64;
    for (input, key) in sources.iter().enumerate() {
        let context = |e: io::Error| io::Error::new(e.kind(), format!("source {}: {e}", input + 1));
        let mut decoder = open(key).map_err(context)?;
        let format = decoder.format();
        if let Some((first, _)) = first_format {
            if first != format {
                return Err(context(bad(
                    "concatenated source PCM formats differ; use separate outputs",
                )));
            }
        } else {
            first_format = Some((format, preset.inspect(format).map_err(context)?));
        }
        let start = key.range.start;
        let declared = decoder.total_frames();
        let end = key.range.end.or(declared).ok_or_else(|| {
            context(io::Error::new(
                ErrorKind::Unsupported,
                "source has no known end; select a finite frame range",
            ))
        })?;
        if end < start || declared.is_some_and(|total| end > total) {
            return Err(context(bad("source range is outside the decoded frames")));
        }
        if start != decoder.position() {
            decoder.seek(start).map_err(context)?;
        }
        frames = frames.checked_add(end - start).ok_or_else(too_large)?;
    }
    let (_, target) = first_format.ok_or_else(|| bad("no source to convert"))?;
    if frames == 0 {
        return Err(bad("no audio frames selected"));
    }
    let pcm_bytes = WavSize::new(target.format)?.pcm_bytes(frames)?;
    Ok(WavAudioPlan {
        target,
        frames,
        pcm_bytes,
    })
}

pub(super) fn check_destinations(jobs: &[WavJob]) -> io::Result<Vec<bool>> {
    if jobs.len() > MAX_OUTPUTS {
        return Err(bad("too many WAVE outputs in one batch"));
    }
    let mut source_count = 0usize;
    let mut source_nodes = HashSet::new();
    for job in jobs {
        for count in [job.sources.len(), job.source_paths.len()] {
            source_count = source_count
                .checked_add(count)
                .filter(|count| *count <= MAX_SOURCES)
                .ok_or_else(|| bad("too many WAVE source ranges or paths in one batch"))?;
        }
        for path in job.source_paths.iter().map(PathBuf::as_path).chain(
            job.sources
                .iter()
                .map(|key| Path::new(&key.uri))
                .filter(|path| path.is_absolute()),
        ) {
            let m = fs::metadata(path)?;
            if !m.is_file() {
                return Err(bad("local conversion source is not a regular file"));
            }
            source_nodes.insert(node(&m));
        }
    }

    let mut output_paths = HashSet::new();
    let mut output_nodes = HashSet::new();
    let mut exists = Vec::with_capacity(jobs.len());
    for job in jobs {
        let path = normalized_target(&job.destination)?;
        if !output_paths.insert(path.clone()) {
            return Err(bad("duplicate conversion destination"));
        }
        match fs::symlink_metadata(&path) {
            Ok(m) => {
                if !m.is_file() {
                    return Err(bad("conversion destination is not a regular file"));
                }
                let identity = node(&m);
                if source_nodes.contains(&identity) {
                    return Err(bad("conversion destination aliases a source in the batch"));
                }
                if !output_nodes.insert(identity) {
                    return Err(bad("conversion destinations reference the same file"));
                }
                exists.push(true);
            }
            Err(e) if e.kind() == ErrorKind::NotFound => exists.push(false),
            Err(e) => return Err(e),
        }
    }
    Ok(exists)
}

fn node(m: &Metadata) -> (u64, u64) {
    (m.dev(), m.ino())
}

// Resolve the longest existing directory prefix, including symlinks, before
// appending as-yet-uncreated directories. A path with ".." after a missing
// component is ambiguous and is refused rather than guessed.
fn normalized_target(path: &Path) -> io::Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| bad("output requires a filename"))?;
    let parent = path.parent().unwrap_or(Path::new("."));
    let mut parent = if parent.is_absolute() {
        parent.to_path_buf()
    } else {
        env::current_dir()?.join(parent)
    };
    let mut missing = Vec::new();
    loop {
        match fs::canonicalize(&parent) {
            Ok(mut real) => {
                if !fs::metadata(&real)?.is_dir() {
                    return Err(bad("output parent is not a directory"));
                }
                real.extend(missing.into_iter().rev());
                return Ok(real.join(name));
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if fs::symlink_metadata(&parent).is_ok() {
                    return Err(bad("output parent refers to a missing directory"));
                }
                let component = parent
                    .file_name()
                    .ok_or_else(|| bad("ambiguous path below a missing output directory"))?;
                missing.push(component.to_owned());
                parent.pop();
            }
            Err(e) => return Err(e),
        }
    }
}
