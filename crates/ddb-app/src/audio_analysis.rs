//! Read-only analysis of an exact, local playlist occurrence.
use crate::replaygain_write::Analysis;
use ddb_core::{
    preview_cue_reload,
    replaygain_write::{AnalyzedFlacReplayGain, FlacSourceStamp, ReplayGainValue},
    Control, CueCharset, CueReloadPreview, CueReplayGainValue, CueSourceStamp,
    MeasuredCueReplayGain, Player,
};
use ddb_gtk4::files::{TrackActionTarget, TrackAnalysis};
use ddb_plugin_api::{Decoder, Track, TrackKey};
use ddb_rg::{preflight_scan, run_scan, ScanInput, ScanMode, ScanOutcome};
use std::{
    fs, io,
    path::{Path, PathBuf},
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
    pub write_candidate: Option<Analysis>,
}

struct AnalysisSource {
    decoder: Box<dyn Decoder>,
    metadata: fs::Metadata,
    converted_dsf: bool,
}

fn open_analysis_source(track: &Track) -> io::Result<AnalysisSource> {
    #[cfg(feature = "dsd")]
    if track.cue.is_none()
        && track.key.stream.is_none()
        && track.key.range == ddb_plugin_api::TrackRange::default()
        && Path::new(&track.key.uri)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("dsf"))
    {
        use ddb_plugin_api::DecoderFactory;

        // Inspect the native container and decode from the same pinned file.
        // A mislabeled PCM file still takes the existing generic path below.
        let (mut media, metadata) = ddb_vfs::open_local_with_metadata(&track.key.uri)?;
        if let Some(dsf) = ddb_dsd::inspect_dsf_source(media.as_mut())? {
            let raw = ddb_dsd::DsdFactory.open(media, None)?;
            if raw.format() != dsf.format || raw.total_frames() != Some(dsf.total_bits_per_channel)
            {
                return Err(io::Error::other(
                    "DSF decoder disagrees with the source header",
                ));
            }
            // Stable offline meter input: f64 FIR to F32 at the built-in
            // PCM rate, without applying live output, EQ, gain or preferences.
            // Whole-file only: no native bit range is passed as PCM frames.
            let decoder = ddb_dsd::PcmDecoder::for_playback(raw)?;
            return Ok(AnalysisSource {
                decoder: Box::new(decoder),
                metadata,
                converted_dsf: true,
            });
        }
    }
    let (decoder, seekable, metadata) = crate::playback::open_with_metadata(track, true)?;
    let metadata = metadata
        .filter(|_| seekable)
        .ok_or_else(|| io::Error::other("Analysis requires a seekable local track"))?;
    Ok(AnalysisSource {
        decoder,
        metadata,
        converted_dsf: false,
    })
}

fn capture_cue(
    player: &Player,
    id: ddb_plugin_api::EntryId,
    track: &Arc<Track>,
    charset_for: impl FnOnce(&Path) -> io::Result<CueCharset>,
) -> io::Result<CueReloadPreview> {
    let path = crate::cue_reload::local_sidecar(track)
        .ok_or_else(|| io::Error::other("This track has no external CUE sheet"))?;
    let charset = charset_for(&path)?;
    let snapshot = player.snapshot();
    let row = snapshot
        .tabs
        .iter()
        .flat_map(|tab| tab.entries.iter())
        .find(|row| row.id == id && Arc::ptr_eq(track, &row.track))
        .ok_or_else(|| io::Error::other("The selected CUE track changed"))?;
    preview_cue_reload(std::slice::from_ref(row), charset, &crate::playback::probe)
}

pub fn analyze(
    player: &Player,
    target: TrackActionTarget,
    cancel: &AtomicBool,
) -> io::Result<MeasuredTrack> {
    analyze_with_charset(player, target, cancel, |path| {
        crate::files::cue_options()?
            .encodings
            .get(path)
            .map_or(Ok(CueCharset::AUTO), |label| CueCharset::named(label))
    })
}

fn analyze_with_charset(
    player: &Player,
    target: TrackActionTarget,
    cancel: &AtomicBool,
    charset_for: impl FnOnce(&Path) -> io::Result<CueCharset>,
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
    let cue = cfg!(target_os = "linux")
        .then(|| capture_cue(player, target.entry, &original, charset_for).ok())
        .flatten();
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
        let opened = open_analysis_source(&local)?;
        let actual = FlacSourceStamp::from_open_metadata(&opened.metadata)?;
        if actual != stamp {
            return Err(changed());
        }
        let used = used_source.get_or_init(|| {
            (
                actual,
                CueSourceStamp::from_open_metadata(&opened.metadata).ok(),
                opened.converted_dsf,
            )
        });
        if used.2 != opened.converted_dsf {
            return Err(changed());
        }
        Ok(opened.decoder)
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
        .zip(measurement.track.db)
        .filter(|((_, _, converted_dsf), gain)| {
            cfg!(target_os = "linux")
                && !*converted_dsf
                && gain.is_finite()
                && measurement.track.peak.is_finite()
        })
        .and_then(|((flac_stamp, cue_stamp, _), gain_db)| {
            if let (Some(preview), Some(source)) = (cue, cue_stamp) {
                let gain = CueReplayGainValue {
                    db: gain_db as f32,
                    peak: measurement.track.peak as f32,
                };
                if !gain.db.is_finite() || !gain.peak.is_finite() {
                    return None;
                }
                let measured = MeasuredCueReplayGain {
                    entry: target.entry,
                    key: target.key,
                    end: row.planned.end,
                    format: row.planned.format,
                    source: source.clone(),
                    gain,
                    album: None,
                };
                return Some(Analysis::Cue {
                    preview: Box::new(preview),
                    measured,
                });
            }
            if canonical
                .extension()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.eq_ignore_ascii_case("flac"))
                && crate::track_properties::flac_capability(std::slice::from_ref(&original))
            {
                let analyzed = AnalyzedFlacReplayGain {
                    entry: target.entry,
                    key: target.key,
                    source: *flac_stamp,
                    track_gain: ReplayGainValue {
                        gain_db,
                        peak: measurement.track.peak,
                    },
                    album_gain: None,
                };
                return Some(Analysis::Flac {
                    source: original,
                    analyzed,
                });
            }
            None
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

    const RATE: u32 = 48_000;
    const LENGTH: u32 = 72_000;

    fn wave_fixture() -> Vec<u8> {
        let rate = RATE;
        let length = LENGTH;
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
        bytes
    }

    #[test]
    fn analyzes_the_exact_range_and_does_not_touch_audio_or_playlist() -> io::Result<()> {
        let folder = tempfile::tempdir()?;
        let audio = folder.path().join("selected.wav");
        let bytes = wave_fixture();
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
            (9600, 57_600, RATE)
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

    #[cfg(feature = "dsd")]
    fn dsf_tone(bits: u64) -> Vec<u8> {
        const BIT_RATE: u32 = 2_822_400;
        const BLOCK: u32 = 4096;
        let byte_count = bits.div_ceil(8) as usize;
        let data_len = byte_count.div_ceil(BLOCK as usize) * BLOCK as usize;
        let mut audio = vec![0x96; data_len];
        audio[..byte_count].fill(0);
        let mut error = 0.0;
        for bit in 0..bits {
            let phase = bit as f64 * (1_000.0 * std::f64::consts::TAU / f64::from(BIT_RATE));
            error += 0.32 * phase.sin();
            if error >= 0.0 {
                audio[(bit / 8) as usize] |= 1 << (bit % 8);
                error -= 1.0;
            } else {
                error += 1.0;
            }
        }
        let mut bytes = b"DSD ".to_vec();
        for number in [28, 92 + data_len as u64, 0] {
            bytes.extend_from_slice(&number.to_le_bytes());
        }
        bytes.extend_from_slice(b"fmt ");
        bytes.extend_from_slice(&52u64.to_le_bytes());
        for number in [1, 0, 1, 1, BIT_RATE, 1] {
            bytes.extend_from_slice(&number.to_le_bytes());
        }
        bytes.extend_from_slice(&bits.to_le_bytes());
        bytes.extend_from_slice(&BLOCK.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&(12 + data_len as u64).to_le_bytes());
        bytes.extend_from_slice(&audio);
        bytes
    }

    #[cfg(feature = "dsd")]
    #[test]
    fn analyzes_whole_native_dsf_in_pcm_without_a_write_receipt() -> io::Result<()> {
        use ddb_plugin_api::{AudioMut, Encoding};

        const DSF_BITS: u64 = 2_822_400 + 13;
        const PCM_RATE: u32 = 88_200;
        const PCM_FRAMES: u64 = 88_201;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("audible.dsf");
        let original = dsf_tone(DSF_BITS);
        fs::write(&path, &original)?;
        let stamp = FlacSourceStamp::from_open_metadata(&fs::metadata(&path)?)?;
        let track = ddb_playlist::uri_track(path.to_str().unwrap());
        let mut opened = open_analysis_source(&track)?;
        assert!(opened.converted_dsf);
        assert_eq!(
            FlacSourceStamp::from_open_metadata(&opened.metadata)?,
            stamp
        );
        assert_eq!(opened.decoder.format().encoding, Encoding::F32);
        assert_eq!(opened.decoder.format().rate, PCM_RATE);
        assert_eq!(opened.decoder.total_frames(), Some(PCM_FRAMES));
        opened.decoder.seek(PCM_FRAMES - 7)?;
        let mut tail = [0.0; 7];
        let mut seen = 0;
        while seen < tail.len() {
            let read = opened.decoder.read(AudioMut::F32(&mut tail[seen..]))?;
            assert!(read > 0);
            seen += read;
        }
        assert!(tail.iter().all(|value| value.is_finite()));
        assert_eq!(opened.decoder.read(AudioMut::F32(&mut tail))?, 0);
        assert_eq!(opened.decoder.position(), PCM_FRAMES);

        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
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
        let value = measured.values;
        assert_eq!(
            (value.start, value.end, value.rate_hz),
            (0, PCM_FRAMES, PCM_RATE)
        );
        assert!(value.integrated_lufs.unwrap().is_finite());
        assert!(value.track_gain_db.unwrap().is_finite());
        assert!(value.true_peak_dbtp.unwrap().is_finite());
        assert!((0.1..0.65).contains(&value.sample_peak));
        let aborted = analyze(&player, target, &AtomicBool::new(true))
            .err()
            .unwrap();
        assert_eq!(aborted.kind(), io::ErrorKind::Interrupted);
        assert_eq!(player.snapshot().version, before.version);
        assert_eq!(fs::read(&path)?, original);
        assert_eq!(
            FlacSourceStamp::from_open_metadata(&fs::metadata(path)?)?,
            stamp
        );
        Ok(())
    }

    #[cfg(feature = "dsd")]
    #[test]
    fn does_not_convert_dsf_ranges_or_select_native_dsf_by_suffix_alone() -> io::Result<()> {
        use ddb_plugin_api::Encoding;

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("range.dsf");
        fs::write(&path, dsf_tone(32_768))?;
        let mut track = ddb_playlist::uri_track(path.to_str().unwrap());
        track.key.range = TrackRange::new(10, Some(100))?;
        let raw_range = open_analysis_source(&track)?;
        assert!(!raw_range.converted_dsf);
        assert_eq!(raw_range.decoder.format().encoding, Encoding::DsdMsb);
        fs::write(&path, wave_fixture())?;
        track.key.range = TrackRange::default();
        let mismatched = open_analysis_source(&track)?;
        assert!(!mismatched.converted_dsf);
        assert_eq!(mismatched.decoder.format().rate, RATE);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn external_cue_gain_requires_the_exact_measured_row_and_explicit_apply() -> io::Result<()> {
        use crate::replaygain_write::GainEditor;
        use ddb_gtk4::files::ReplayGainDestination;

        let dir = tempfile::tempdir()?;
        let media = dir.path().join("selected.wav");
        let wave = wave_fixture();
        fs::write(&media, &wave)?;
        let sheet = dir.path().join("image.cue");
        let original = concat!(
            "REM REPLAYGAIN_ALBUM_GAIN +2.75 dB\r\n",
            "FILE \"selected.wav\" WAVE\r\n",
            "  TRACK 01 AUDIO\r\n",
            "    TITLE \"First\"\r\n",
            "    REM REPLAYGAIN_TRACK_GAIN +1.25 dB\r\n",
            "    INDEX 01 00:00:00\r\n",
            "  TRACK 02 AUDIO\r\n",
            "    TITLE \"Second\"\r\n",
            "    INDEX 01 00:00:15\r\n",
            "  TRACK 03 AUDIO\r\n",
            "    TITLE \"Third\"\r\n",
            "    INDEX 01 00:01:15\r\n",
        );
        fs::write(&sheet, original)?;
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let imported = ddb_core::import_media_paths(
            std::slice::from_ref(&sheet),
            &ddb_core::ImportOptions::default(),
            &crate::playback::probe,
        )?;
        assert_eq!(imported.tracks.len(), 3);
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: imported.tracks,
        })?;
        let before = player.snapshot();
        let track = &before.tabs[0].entries[1];
        let target = TrackActionTarget {
            entry: track.id,
            key: track.track.key.clone(),
        };
        let scan = || {
            analyze_with_charset(&player, target.clone(), &AtomicBool::new(false), |path| {
                assert_eq!(path, sheet);
                Ok(CueCharset::AUTO)
            })
        };
        let editor = GainEditor::default();
        let result = scan()?;
        assert_eq!((result.values.start, result.values.end), (9600, 57_600));
        let ticket = editor.keep(result.write_candidate)?.unwrap();
        let preview = editor.preview(&player, ticket)?;
        assert!(matches!(
            preview.destination,
            ReplayGainDestination::CueSheet
        ));
        assert!((preview.peak - 0.25).abs() < 0.001);
        assert_eq!(preview.file_name, "image.cue");
        assert!(preview.will_write);
        assert_eq!(fs::read_to_string(&sheet)?, original);
        let summary = editor.apply(&player, ticket)?;
        assert!(matches!(
            summary,
            (ReplayGainDestination::CueSheet, true, false)
        ));
        assert!(editor.apply(&player, ticket).is_err());
        let written = fs::read_to_string(sheet)?;
        let without_new_gains = written
            .split_inclusive("\r\n")
            .filter(|line| {
                !line.contains(&format!("{:+.2} dB", preview.gain_db))
                    && !line.contains(&format!("{:.8}", preview.peak))
            })
            .collect::<String>();
        assert_eq!(without_new_gains, original);
        assert_eq!(fs::read(media)?, wave);
        assert_eq!(player.snapshot().version, before.version);
        Ok(())
    }
}
