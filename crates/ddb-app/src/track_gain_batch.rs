//! Analyze complete, distinct local FLAC files and issue a one-use write preview.
use ddb_core::{
    replaygain_write::{
        AnalyzedFlacReplayGain, FlacReplayGainBatchPreview, FlacReplayGainFileResult,
        FlacSourceStamp, ReplayGainValue, MAX_FLAC_REPLAYGAIN_BATCH_FILES,
    },
    tf::{Context, Program},
    Control, PlaybackStatus, Player,
};
use ddb_gtk4::files::{
    TrackGainBatchMode, TrackGainBatchOutcome, TrackGainBatchRow, TrackGainBatchTarget,
};
use ddb_plugin_api::{EntryId, Track, TrackKey, TrackRange};
use ddb_rg::{preflight_scan, run_scan, ScanInput, ScanMode, ScanOutcome, ScanState};
use std::{
    collections::{BTreeMap, HashMap},
    io,
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

#[derive(Default)]
struct State {
    serial: u64,
    preview: Option<(u64, FlacReplayGainBatchPreview)>,
}

#[derive(Default)]
pub(crate) struct Editor(Mutex<State>, Mutex<release::State>);

#[path = "track_gain_batch/release.rs"]
mod release;

#[path = "track_gain_batch/cue_updates.rs"]
mod cue_updates;

struct Input {
    track: Arc<Track>,
    stamp: FlacSourceStamp,
}

pub(crate) fn name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

fn expired() -> io::Error {
    io::Error::other("This ReplayGain preview expired; scan the selected FLAC files again")
}

fn choose_tracks(
    player: &Player,
    target: &TrackGainBatchTarget,
) -> io::Result<Vec<(EntryId, Arc<Track>)>> {
    if target.tracks.is_empty() || target.tracks.len() > MAX_FLAC_REPLAYGAIN_BATCH_FILES {
        return Err(io::Error::other(format!(
            "Mark 1–{MAX_FLAC_REPLAYGAIN_BATCH_FILES} complete FLAC files to scan"
        )));
    }
    let state = player.snapshot();
    let tab = state
        .tabs
        .iter()
        .find(|tab| tab.id == target.tab && tab.revision == target.revision)
        .ok_or_else(expired)?;
    let mut selected: BTreeMap<EntryId, _> = target
        .tracks
        .iter()
        .map(|target| (target.entry, &target.key))
        .collect();
    if selected.len() != target.tracks.len() {
        return Err(io::Error::other("The same playlist entry is marked twice"));
    }
    let actual: HashMap<_, _> = tab
        .entries
        .iter()
        .filter_map(|row| {
            let key = selected.remove(&row.id)?;
            (key == &row.track.key).then_some((row.id, row.track.clone()))
        })
        .collect();
    target
        .tracks
        .iter()
        .map(|target| {
            actual
                .get(&target.entry)
                .cloned()
                .map(|track| (target.entry, track))
                .ok_or_else(expired)
        })
        .collect()
}

pub(crate) fn path_for(track: &Track) -> io::Result<std::path::PathBuf> {
    if track.cue.is_some() || track.key.stream.is_some() || track.key.range != TrackRange::default()
    {
        return Err(io::Error::other(
            "Batch tag writing requires complete local FLAC files, not subtracks",
        ));
    }
    let path = ddb_vfs::local_path(&track.key.uri)?;
    if !path.is_absolute() {
        return Err(io::Error::other(
            "Batch tag writing requires absolute local FLAC paths",
        ));
    }
    Ok(path)
}

fn album_groups(
    mode: TrackGainBatchMode,
    tracks: &[(EntryId, Arc<Track>)],
) -> io::Result<Vec<Option<String>>> {
    let mut groups = Vec::with_capacity(tracks.len());
    let mut albums = BTreeMap::<(String, String), String>::new();
    let artist = Program::compile("%album artist%")?;
    let album = Program::compile("%album%")?;
    for (id, track) in tracks {
        let group = match mode {
            TrackGainBatchMode::PerTrack => None,
            TrackGainBatchMode::SingleAlbum => Some("all".into()),
            TrackGainBatchMode::ByTags => {
                let context = Context {
                    track: Some(track),
                    ..Context::default()
                };
                let artist = artist.render(&context)?.text;
                let album = album.render(&context)?.text;
                if artist.is_empty() && album.is_empty() {
                    // The old filename fallback is a label, not identity:
                    // distinct untagged files must not share this album.
                    Some(format!("untagged:{}", id.0))
                } else {
                    let next = albums.len() + 1;
                    Some(
                        albums
                            .entry((artist, album))
                            .or_insert_with(|| format!("album:{next}"))
                            .clone(),
                    )
                }
            }
        };
        groups.push(group);
    }
    Ok(groups)
}

pub(crate) fn value(gain: ddb_rg::Gain) -> io::Result<ReplayGainValue> {
    let gain_db = gain.db.filter(|db| db.is_finite()).ok_or_else(|| {
        io::Error::other("A marked track has no measurable gain; no tags were staged")
    })?;
    if !gain.peak.is_finite() || gain.peak < 0.0 {
        return Err(io::Error::other(
            "Invalid ReplayGain peak; no tags were staged",
        ));
    }
    Ok(ReplayGainValue {
        gain_db,
        peak: gain.peak,
    })
}

impl Editor {
    pub(crate) fn scan(
        &self,
        player: &Player,
        target: TrackGainBatchTarget,
        mode: TrackGainBatchMode,
        cancel: &AtomicBool,
    ) -> io::Result<(u64, Vec<TrackGainBatchRow>)> {
        let cancelled = || io::Error::new(io::ErrorKind::Interrupted, "ReplayGain scan cancelled");
        if cancel.load(Ordering::Acquire) {
            return Err(cancelled());
        }
        self.0
            .lock()
            .map_err(|_| io::Error::other("ReplayGain preview unavailable"))?
            .preview = None;
        let rows = choose_tracks(player, &target)?;
        let groups = album_groups(mode, &rows)?;
        let mut inputs = HashMap::with_capacity(rows.len());
        let mut devices = std::collections::HashSet::new();
        let mut plan_inputs = Vec::with_capacity(rows.len());
        for ((id, row), album) in rows.iter().zip(groups) {
            if cancel.load(Ordering::Acquire) {
                return Err(cancelled());
            }
            path_for(row)?;
            let (mut media, metadata) = ddb_vfs::open_local_with_metadata(&row.key.uri)?;
            if ddb_decoders::inspect_native_flac_source(media.as_mut())?.is_none() {
                return Err(io::Error::other(
                    "Only complete native FLAC files can be scanned for batch write",
                ));
            }
            if !devices.insert((metadata.dev(), metadata.ino())) {
                return Err(io::Error::other(
                    "Mark each physical file only once for album analysis",
                ));
            }
            let stamp = FlacSourceStamp::from_open_metadata(&metadata)?;
            plan_inputs.push(ScanInput {
                entry: *id,
                key: row.key.clone(),
                album,
            });
            inputs.insert(
                row.key.clone(),
                Input {
                    track: row.clone(),
                    stamp,
                },
            );
        }
        let open = |key: &TrackKey| {
            let expected = inputs.get(key).ok_or_else(expired)?;
            let (mut source, metadata) =
                ddb_vfs::open_local_with_metadata(&expected.track.key.uri)?;
            if expected.stamp != FlacSourceStamp::from_open_metadata(&metadata)?
                || ddb_decoders::inspect_native_flac_source(source.as_mut())?.is_none()
            {
                return Err(expired());
            }
            ddb_decoders::PcmFactory
                .open_with_source_codec(source, None)
                .map(|opened| opened.decoder)
        };
        let scan_mode = match mode {
            TrackGainBatchMode::PerTrack => ScanMode::Track,
            TrackGainBatchMode::SingleAlbum | TrackGainBatchMode::ByTags => ScanMode::Album,
        };
        let plan = preflight_scan(&plan_inputs, scan_mode, &open, cancel)?;
        let report = run_scan(&plan, None, open, cancel, |_| {})?;
        if report.cancelled || cancel.load(Ordering::Acquire) {
            return Err(cancelled());
        }
        if report.state != ScanState::Complete || report.rows.len() != rows.len() {
            return Err(io::Error::other(
                "The selection did not scan completely; no tags were staged",
            ));
        }
        let mut analyzed = Vec::with_capacity(rows.len());
        let mut visible = Vec::with_capacity(rows.len());
        for (row, expected) in report.rows.into_iter().zip(&plan_inputs) {
            if row.planned.input.entry != expected.entry
                || row.planned.input.key != expected.key
                || row.planned.input.album != expected.album
            {
                return Err(expired());
            }
            let ScanOutcome::Measured(measured) = row.outcome else {
                return Err(expired());
            };
            let track_gain = value(measured.track)?;
            let album_gain = measured.album.map(value).transpose()?;
            if expected.album.is_some() != album_gain.is_some() {
                return Err(expired());
            }
            let captured = inputs.get(&expected.key).ok_or_else(expired)?;
            analyzed.push(AnalyzedFlacReplayGain {
                entry: expected.entry,
                key: expected.key.clone(),
                source: captured.stamp,
                track_gain,
                album_gain,
            });
            let file = path_for(&captured.track)?;
            visible.push(TrackGainBatchRow {
                title: captured
                    .track
                    .tags
                    .get("title")
                    .and_then(|values| values.first())
                    .cloned()
                    .unwrap_or_else(|| name(&file)),
                track_db: track_gain.gain_db,
                track_peak: track_gain.peak,
                album_db: album_gain.map(|gain| gain.gain_db),
                album_peak: album_gain.map(|gain| gain.peak),
            });
        }
        let original: Vec<_> = target
            .tracks
            .into_iter()
            .map(|track| (track.entry, track.key))
            .collect();
        let preview = player.preview_flac_replaygain_batch(
            target.tab,
            target.revision,
            &original,
            &analyzed,
        )?;
        if cancel.load(Ordering::Acquire) {
            return Err(cancelled());
        }
        let mut state = self
            .0
            .lock()
            .map_err(|_| io::Error::other("ReplayGain preview unavailable"))?;
        let ticket = state
            .serial
            .checked_add(1)
            .ok_or_else(|| io::Error::other("ReplayGain ticket limit"))?;
        state.serial = ticket;
        state.preview = Some((ticket, preview));
        Ok((ticket, visible))
    }

    pub(crate) fn apply(
        &self,
        player: &Player,
        ticket: u64,
    ) -> io::Result<Vec<TrackGainBatchOutcome>> {
        if player.snapshot().playhead.status != PlaybackStatus::Stopped {
            return Err(io::Error::other(
                "Stop playback before writing ReplayGain tags",
            ));
        }
        let (_, preview) = self
            .0
            .lock()
            .map_err(|_| io::Error::other("ReplayGain preview unavailable"))?
            .preview
            .take_if(|(issued, _)| *issued == ticket)
            .ok_or_else(expired)?;
        let items = player.commit_flac_replaygain_batch(preview)?;
        Ok(items
            .into_iter()
            .map(|item| {
                let result = match item.result {
                    FlacReplayGainFileResult::Written => "Written".into(),
                    FlacReplayGainFileResult::Unchanged => "Unchanged".into(),
                    FlacReplayGainFileResult::Failed(error) => format!("Failed: {error}"),
                    FlacReplayGainFileResult::NotAttempted => "Not attempted".into(),
                };
                TrackGainBatchOutcome {
                    file_name: name(&item.path),
                    result,
                }
            })
            .collect())
    }

    pub(crate) fn discard(&self, ticket: u64) -> io::Result<()> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("ReplayGain preview unavailable"))?
            .preview
            .take_if(|(issued, _)| *issued == ticket);
        Ok(())
    }
}
