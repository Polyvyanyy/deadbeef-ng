//! Read-only analysis of an exact, local playlist occurrence.
use ddb_core::{
    replaygain_write::{AnalyzedFlacReplayGain, FlacSourceStamp, ReplayGainValue},
    Player,
};
use ddb_gtk4::files::{TrackActionTarget, TrackAnalysis};
use ddb_plugin_api::{Track, TrackKey};
use ddb_rg::{preflight_scan, run_scan, ScanInput, ScanMode, ScanOutcome};
use std::{
    fs, io,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock,
    },
};

pub fn local_media(key: &TrackKey) -> io::Result<PathBuf> {
    let path = ddb_vfs::local_path(&key.uri)
        .map_err(|_| io::Error::other("Analysis requires a seekable local track"))?;
    if !path.is_absolute() || !path.is_file() {
        return Err(io::Error::other(
            "Analysis requires a regular local media file",
        ));
    }
    Ok(path)
}

pub struct MeasuredTrack {
    pub values: TrackAnalysis,
    pub write_candidate: Option<(Arc<Track>, AnalyzedFlacReplayGain)>,
}

pub fn analyze(
    player: &Player,
    target: TrackActionTarget,
    cancel: &AtomicBool,
) -> io::Result<MeasuredTrack> {
    let stopped = || io::Error::new(io::ErrorKind::Interrupted, "Track analysis cancelled");
    if cancel.load(Ordering::Acquire) {
        return Err(stopped());
    }
    let selected = || -> io::Result<_> {
        let track = crate::track_properties::selected(player, &[target.entry])?.remove(0);
        if track.key != target.key {
            return Err(io::Error::other(
                "The playlist track changed; reopen Track Properties",
            ));
        }
        Ok(track)
    };
    let original = selected()?;
    let path = local_media(&target.key)?;
    let canonical = path.canonicalize()?;
    let stamp = FlacSourceStamp::from_open_metadata(&fs::metadata(&canonical)?)?;
    let changed = || io::Error::other("The audio file changed during analysis; analyze it again");
    let mut local = original.as_ref().clone();
    local.key.uri = canonical
        .to_str()
        .ok_or_else(|| io::Error::other("Media path is not valid UTF-8"))?
        .into();

    // Compare the metadata of the file actually handed to each decoder,
    // not just that of a path checked prior to opening it.
    let used_source = OnceLock::new();
    let open = |key: &TrackKey| {
        if key != &target.key {
            return Err(changed());
        }
        let (decoder, seekable, metadata) = crate::playback::open_with_metadata(&local, true)?;
        let metadata = metadata
            .filter(|_| seekable)
            .ok_or_else(|| io::Error::other("Analysis requires a seekable local track"))?;
        let actual = FlacSourceStamp::from_open_metadata(&metadata)?;
        if actual != stamp {
            return Err(changed());
        }
        used_source.get_or_init(|| actual);
        Ok(decoder)
    };
    let plan = preflight_scan(
        &[ScanInput {
            entry: target.entry,
            key: target.key.clone(),
            album: None,
        }],
        ScanMode::Track,
        &open,
        cancel,
    )?;
    let report = run_scan(&plan, Some(1), open, cancel, |_| {})?;
    if report.cancelled || cancel.load(Ordering::Acquire) {
        return Err(stopped());
    }
    if path.canonicalize()? != canonical
        || FlacSourceStamp::from_open_metadata(&fs::metadata(&canonical)?)? != stamp
    {
        return Err(changed());
    }
    if !Arc::ptr_eq(&original, &selected()?) {
        return Err(io::Error::other(
            "The playlist track changed; reopen Track Properties",
        ));
    }
    let row = report
        .rows
        .into_iter()
        .next()
        .ok_or_else(|| io::Error::other("Analysis returned no track result"))?;
    let measurement = match row.outcome {
        ScanOutcome::Measured(value) => value,
        ScanOutcome::Failed(error) => return Err(error),
        ScanOutcome::Cancelled => return Err(stopped()),
    };
    let values = TrackAnalysis {
        start: row.planned.input.key.range.start,
        end: row.planned.end,
        rate_hz: row.planned.format.rate,
        integrated_lufs: measurement.track_metrics.integrated_lufs,
        true_peak_dbtp: measurement.track_metrics.true_peak_dbtp,
        dynamic_range_db: measurement.track_metrics.dynamic_range_db,
        sample_peak: measurement.track.peak,
        track_gain_db: measurement.track.db,
    };
    let write_candidate = used_source
        .get()
        .copied()
        .zip(measurement.track.db)
        .filter(|(_, gain)| {
            cfg!(target_os = "linux")
                && gain.is_finite()
                && measurement.track.peak.is_finite()
                && canonical
                    .extension()
                    .and_then(|value| value.to_str())
                    .is_some_and(|value| value.eq_ignore_ascii_case("flac"))
                && crate::track_properties::flac_capability(std::slice::from_ref(&original))
        })
        .map(|(source, gain_db)| {
            let analyzed = AnalyzedFlacReplayGain {
                entry: target.entry,
                key: target.key,
                source,
                track_gain: ReplayGainValue {
                    gain_db,
                    peak: measurement.track.peak,
                },
                album_gain: None,
            };
            (original, analyzed)
        });
    Ok(MeasuredTrack {
        values,
        write_candidate,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_core::{Command, Control};
    use ddb_plugin_api::TrackRange;

    #[test]
    fn analyzes_the_exact_range_and_does_not_touch_audio_or_playlist() -> io::Result<()> {
        let folder = tempfile::tempdir()?;
        let audio = folder.path().join("selected.wav");
        let rate = 48_000u32;
        let length = 72_000u32;
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&(36 + length * 2).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
        bytes.extend_from_slice(&rate.to_le_bytes());
        bytes.extend_from_slice(&(rate * 2).to_le_bytes());
        bytes.extend_from_slice(b"\x02\0\x10\0data");
        bytes.extend_from_slice(&(length * 2).to_le_bytes());
        for i in 0..length {
            let gain = if (9_600..57_600).contains(&i) {
                0.25
            } else {
                0.9
            };
            let phase = f64::from(i % 48) * std::f64::consts::TAU / 48.0;
            let pcm = (gain * phase.sin() * f64::from(i16::MAX)).round() as i16;
            bytes.extend_from_slice(&pcm.to_le_bytes());
        }
        fs::write(&audio, &bytes)?;
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let mut track = ddb_playlist::uri_track(audio.to_str().unwrap());
        track.key.range = TrackRange::new(9600, Some(57_600))?;
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![track],
        })?;
        let before = player.snapshot();
        let row = &before.tabs[0].entries[0];
        let target = TrackActionTarget {
            entry: row.id,
            key: row.track.key.clone(),
        };
        let measured = analyze(&player, target.clone(), &AtomicBool::new(false))?;
        assert!(measured.write_candidate.is_none());
        let result = measured.values;
        assert_eq!(
            (result.start, result.end, result.rate_hz),
            (9600, 57_600, rate)
        );
        assert!((result.sample_peak - 0.25).abs() < 0.001);
        assert!((result.true_peak_dbtp.unwrap() + 12.04).abs() < 0.15);
        assert!(result.integrated_lufs.unwrap().is_finite());
        assert!(result.dynamic_range_db.unwrap().is_finite());
        assert_eq!(fs::read(audio)?, bytes);
        assert_eq!(player.snapshot().version, before.version);
        assert_eq!(
            analyze(&player, target.clone(), &AtomicBool::new(true))
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::Interrupted
        );
        let mut stale = target;
        stale.key.range = TrackRange::default();
        assert!(analyze(&player, stale, &AtomicBool::new(false)).is_err());
        Ok(())
    }
}
