//! Background seekbar peaks for one exact, seekable local PCM occurrence.
use super::GtkFiles;
use ddb_core::{Control, CueSourceStamp, Player};
use ddb_dsp::{analyze_waveform, analyze_waveform_cached, WaveformCacheSource, WaveformOptions};
use ddb_gtk4::files::{FileJob, TrackActionTarget, WaveformSeekOverview, WaveformSeekPeak};
use ddb_plugin_api::{Encoding, Track, TrackRange};
use std::{
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc},
};

const MAX_COLUMNS: u16 = 2048;
const MAX_SAMPLES: u64 = 250_000_000;

fn cancelled(job: &FileJob) -> io::Result<()> {
    if job.cancel.load(Ordering::Acquire) {
        return Err(io::Error::new(
            ErrorKind::Interrupted,
            "Waveform scan cancelled.",
        ));
    }
    Ok(())
}

fn changed() -> io::Error {
    io::Error::other(
        "The selected track or its local file changed. Select it again to load its waveform.",
    )
}

fn occurrence(player: &Player, target: &TrackActionTarget) -> io::Result<Arc<Track>> {
    player
        .snapshot()
        .tabs
        .iter()
        .flat_map(|tab| tab.entries.iter())
        .find(|entry| entry.id == target.entry && entry.track.key == target.key)
        .map(|entry| entry.track.clone())
        .ok_or_else(changed)
}

fn verify(
    player: &Player,
    target: &TrackActionTarget,
    track: &Arc<Track>,
    original: &Path,
    canonical: &Path,
    stamp: &CueSourceStamp,
) -> io::Result<()> {
    if !Arc::ptr_eq(track, &occurrence(player, target)?)
        || original.canonicalize().map_err(|_| changed())? != canonical
        || CueSourceStamp::from_open_metadata(&fs::metadata(canonical).map_err(|_| changed())?)?
            != *stamp
    {
        return Err(changed());
    }
    Ok(())
}

fn private_cache_directory(portable: Option<&Path>) -> Option<PathBuf> {
    let root = if let Some(root) = portable {
        root.join("cache")
    } else {
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .map(|home| home.join(".cache"))
            })?
            .join("deadbeef-rs")
    };
    if !root.is_absolute() {
        return None;
    }
    let path = root.join("waveform-peaks");
    let mut create = fs::DirBuilder::new();
    create.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        create.mode(0o700);
    }
    create.create(&path).ok()?;
    let metadata = fs::symlink_metadata(&path).ok()?;
    if !metadata.is_dir() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return None;
        }
    }
    Some(path)
}

impl GtkFiles {
    pub(super) fn waveform_seek_overview(
        &self,
        target: &TrackActionTarget,
        columns: u16,
        job: &FileJob,
    ) -> io::Result<WaveformSeekOverview> {
        cancelled(job)?;
        if !(1..=MAX_COLUMNS).contains(&columns) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "Choose between 1 and 2048 waveform columns.",
            ));
        }
        // Use the analysis worker's existing concurrency limit. Do not block
        // a second job indefinitely or hold the playlist lock during decoding.
        let _scan = self.analysis_scan.try_lock().map_err(|_| {
            io::Error::new(ErrorKind::WouldBlock, "Another audio analysis is running.")
        })?;
        let track = occurrence(&self.player, target)?;
        let original = crate::audio_analysis::local_media(&track.key)?;
        let canonical = original.canonicalize()?;
        let stamp = CueSourceStamp::from_open_metadata(&fs::metadata(&canonical)?)?;
        let (mut decoder, seekable, metadata) = crate::playback::open_with_metadata(&track, true)?;
        let metadata = metadata.filter(|_| seekable).ok_or_else(|| {
            io::Error::new(
                ErrorKind::Unsupported,
                "Waveform preview requires a seekable local PCM file.",
            )
        })?;
        if CueSourceStamp::from_open_metadata(&metadata)? != stamp {
            return Err(changed());
        }
        verify(&self.player, target, &track, &original, &canonical, &stamp)?;
        let format = decoder.format();
        format.validate()?;
        if format.encoding == Encoding::DsdMsb || format.channels > 32 {
            return Err(io::Error::new(
                ErrorKind::Unsupported,
                "Waveform preview requires PCM with at most 32 channels.",
            ));
        }

        // CUE and other ranged entries use their own half-open interval,
        // never the containing file's whole duration or preceding pregap.
        let total = decoder.total_frames();
        let start = track.key.range.start;
        let end = track
            .key
            .range
            .end
            .or(total)
            .filter(|&end| end > start && total.is_none_or(|total| end <= total))
            .ok_or_else(|| {
                io::Error::new(
                    ErrorKind::InvalidInput,
                    "Waveform preview requires a nonempty, finite track range.",
                )
            })?;
        let range = TrackRange::new(start, Some(end))?;
        let length_frames = end - start;
        if length_frames > MAX_SAMPLES / u64::from(format.channels) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "This track exceeds the exact waveform scan budget.",
            ));
        }
        let options = WaveformOptions {
            max_columns: usize::from(columns),
            max_samples: MAX_SAMPLES,
        };
        let is_cancelled = || job.cancel.load(Ordering::Acquire);
        let waveform =
            if let Some(directory) = private_cache_directory(self.portable_root.as_deref()) {
                analyze_waveform_cached(
                    &directory,
                    WaveformCacheSource {
                        canonical_path: &canonical,
                        metadata: &metadata,
                        stream: track.key.stream,
                    },
                    decoder.as_mut(),
                    range,
                    options,
                    is_cancelled,
                )?
            } else {
                analyze_waveform(decoder.as_mut(), range, options, is_cancelled)?
            };
        cancelled(job)?;
        verify(&self.player, target, &track, &original, &canonical, &stamp)?;
        Ok(WaveformSeekOverview {
            rate_hz: waveform.format().rate,
            length_frames,
            peaks: waveform
                .columns()
                .iter()
                .map(|peak| WaveformSeekPeak {
                    min: peak.min,
                    max: peak.max,
                })
                .collect(),
        })
    }
}
