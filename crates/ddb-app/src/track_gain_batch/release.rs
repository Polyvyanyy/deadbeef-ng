use super::{album_groups, choose_tracks, expired, Editor};
use ddb_core::{Control, Player};
use ddb_gtk4::files::{
    FileJob, FileProgress, ReleaseReply, ReplayGainRequest, ReplayGainResult, ReplayGainScanMode,
    ReplayGainValues, TrackGainBatchMode, TrackGainBatchTarget,
};
use ddb_plugin_api::{TagMap, Track, TrackKey, TrackRange};
use ddb_rg::{preflight_scan, run_scan, ScanInput, ScanMode, ScanOutcome};
use ddb_tags::{
    reviewed_tags::{self, TagSourceStamp},
    Edit, Options,
};
use std::{
    collections::HashMap,
    fs, io,
    os::unix::fs::MetadataExt,
    path::PathBuf,
    sync::{atomic::Ordering, Arc},
};

const FIELDS: [&str; 4] = [
    "replaygain_track_gain",
    "replaygain_track_peak",
    "replaygain_album_gain",
    "replaygain_album_peak",
];

#[derive(Default)]
pub(super) struct State {
    serial: u64,
    pending: Option<Pending>,
}

struct Pending {
    target: TrackGainBatchTarget,
    sources: HashMap<TrackKey, Source>,
    values: Vec<ReplayGainResult>,
    rows: Vec<(ddb_plugin_api::EntryId, Arc<Track>)>,
}

struct Source {
    track: Arc<Track>,
    path: PathBuf,
    file_stamp: ddb_core::CueSourceStamp,
    writer: Writer,
}

enum Writer {
    File(TagSourceStamp),
    Cue {
        path: PathBuf,
        track: u32,
        stamp: TagSourceStamp,
    },
}

fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "ReplayGain scan cancelled")
}

fn checkpoint(job: &FileJob) -> io::Result<()> {
    if job.cancel.load(Ordering::Acquire) {
        Err(cancelled())
    } else {
        Ok(())
    }
}

fn value(tags: &TagMap, field: &str) -> Option<f64> {
    let key = tags.keys().find(|key| key.eq_ignore_ascii_case(field))?;
    tags.get(key)?
        .first()?
        .split_whitespace()
        .next()?
        .parse::<f64>()
        .ok()
        .filter(|number| number.is_finite())
}

fn values(tags: &TagMap) -> ReplayGainValues {
    ReplayGainValues {
        track_gain_db: value(tags, FIELDS[0]),
        track_peak: value(tags, FIELDS[1]),
        album_gain_db: value(tags, FIELDS[2]),
        album_peak: value(tags, FIELDS[3]),
    }
}

fn edit(proposed: ReplayGainValues) -> Edit {
    let fields = [
        proposed.track_gain_db,
        proposed.track_peak,
        proposed.album_gain_db,
        proposed.album_peak,
    ];
    Edit {
        tags: FIELDS
            .into_iter()
            .zip(fields)
            .enumerate()
            .map(|(index, (key, value))| {
                let values = value
                    .map(|value| {
                        vec![if index % 2 == 0 {
                            format!("{value:+.2} dB")
                        } else {
                            format!("{value:.8}")
                        }]
                    })
                    .unwrap_or_default();
                (key.to_owned(), values)
            })
            .collect(),
        ..Edit::default()
    }
}

fn direct(track: &Track) -> io::Result<PathBuf> {
    let path = ddb_vfs::local_path(&track.key.uri)?;
    let m = fs::symlink_metadata(&path)?;
    if !path.is_absolute() || !m.is_file() {
        return Err(io::Error::other(
            "ReplayGain requires a regular local source",
        ));
    }
    Ok(path)
}

impl Editor {
    pub(crate) fn release(
        &self,
        player: &Player,
        request: ReplayGainRequest,
    ) -> io::Result<ReleaseReply> {
        match request {
            ReplayGainRequest::Discard { ticket } => {
                let mut state = self.1.lock().map_err(|_| expired())?;
                if state.serial == ticket {
                    state.pending = None;
                }
                Ok(ReleaseReply::Done)
            }
            ReplayGainRequest::Apply { ticket, job } => {
                let plan = {
                    let mut state = self.1.lock().map_err(|_| expired())?;
                    if state.serial != ticket {
                        return Err(expired());
                    }
                    state.pending.take().ok_or_else(expired)?
                };
                plan.apply(player, &job)?;
                Ok(ReleaseReply::Done)
            }
            ReplayGainRequest::Preview { target, mode, job } => {
                let ticket = {
                    let mut state = self.1.lock().map_err(|_| expired())?;
                    state.pending = None;
                    state.serial = state.serial.checked_add(1).ok_or_else(expired)?;
                    state.serial
                };
                let rows = choose_tracks(player, &target)?;
                let groups = album_groups(
                    match mode {
                        ReplayGainScanMode::ByAlbumTags => TrackGainBatchMode::ByTags,
                        ReplayGainScanMode::SingleAlbum => TrackGainBatchMode::SingleAlbum,
                        _ => TrackGainBatchMode::PerTrack,
                    },
                    &rows,
                )?;
                let mut sources = HashMap::new();
                let mut selected_writers = std::collections::HashSet::new();
                let mut inputs = Vec::new();
                let mut index = HashMap::new();
                let mut output = Vec::new();
                for ((row, (_, track)), album) in target.tracks.iter().zip(&rows).zip(groups) {
                    checkpoint(&job)?;
                    let mut preview = ReplayGainResult {
                        target: row.clone(),
                        title: track
                            .tags
                            .get("title")
                            .and_then(|t| t.first())
                            .cloned()
                            .unwrap_or_else(|| track.key.uri.clone()),
                        previous: values(&track.tags),
                        proposed: values(&track.tags),
                        problem: None,
                    };
                    let build = (|| -> io::Result<()> {
                        let path = direct(track)?;
                        let metadata = fs::metadata(&path)?;
                        let file_stamp = ddb_core::CueSourceStamp::from_open_metadata(&metadata)?;
                        let (writer, unique) = if let Some(cue) = &track.cue {
                            let sheet =
                                crate::cue_reload::local_sidecar(track).ok_or_else(|| {
                                    io::Error::other(
                                        "Embedded CUE entries cannot be updated independently",
                                    )
                                })?;
                            let (stamp, existing) =
                                super::cue_updates::inspect(&sheet, cue.number)?;
                            preview.previous = values(&existing);
                            (
                                Writer::Cue {
                                    path: sheet.clone(),
                                    track: cue.number,
                                    stamp,
                                },
                                (sheet, cue.number),
                            )
                        } else {
                            if track.key.range != TrackRange::default()
                                || track.key.stream.is_some()
                            {
                                return Err(io::Error::other(
                                    "A subtrack cannot store independent ReplayGain fields",
                                ));
                            }
                            let (mtags, stamp) =
                                reviewed_tags::inspect(&path, &Options::default())?;
                            preview.previous = values(&mtags.tags);
                            let stamp = stamp.ok_or_else(|| {
                                io::Error::other("The source cannot be written safely")
                            })?;
                            (Writer::File(stamp), (path.clone(), 0))
                        };
                        preview.proposed = preview.previous;
                        if mode == ReplayGainScanMode::UnscannedOnly
                            && preview.previous.track_gain_db.is_some()
                            && preview.previous.track_peak.is_some()
                        {
                            return Ok(());
                        }
                        if !selected_writers.insert(unique) {
                            return Err(io::Error::other(
                                "The same physical track is selected more than once",
                            ));
                        }
                        sources.insert(
                            track.key.clone(),
                            Source {
                                track: track.clone(),
                                path,
                                file_stamp,
                                writer,
                            },
                        );
                        if mode == ReplayGainScanMode::Remove {
                            preview.proposed = ReplayGainValues::default();
                        } else {
                            index.insert(row.entry, output.len());
                            inputs.push(ScanInput {
                                entry: row.entry,
                                key: track.key.clone(),
                                album,
                            });
                        }
                        Ok(())
                    })();
                    if let Err(error) = build {
                        preview.problem = Some(error.to_string());
                    }
                    output.push(preview);
                }
                if !inputs.is_empty() {
                    let open = |key: &TrackKey| {
                        let source = sources.get(key).ok_or_else(expired)?;
                        let opened = crate::playback::open_bookmark_source(&source.track)?;
                        if ddb_core::CueSourceStamp::from_open_metadata(&opened.metadata)?
                            != source.file_stamp
                        {
                            return Err(expired());
                        }
                        Ok(opened.decoder)
                    };
                    let scan_mode = if matches!(
                        mode,
                        ReplayGainScanMode::SingleAlbum | ReplayGainScanMode::ByAlbumTags
                    ) {
                        ScanMode::Album
                    } else {
                        ScanMode::Track
                    };
                    let plan = preflight_scan(&inputs, scan_mode, &open, &job.cancel)?;
                    let report = run_scan(&plan, None, open, &job.cancel, |update| {
                        job.publish(FileProgress {
                            completed: update.finished_rows,
                            total: update.total_rows,
                            current: None,
                            item_permille: None,
                        });
                    })?;
                    checkpoint(&job)?;
                    for row in report.rows {
                        let out = &mut output[index[&row.planned.input.entry]];
                        match row.outcome {
                            ScanOutcome::Measured(measured) => {
                                out.proposed.track_gain_db = measured.track.db;
                                out.proposed.track_peak = Some(measured.track.peak);
                                if let Some(album) = measured.album {
                                    out.proposed.album_gain_db = album.db;
                                    out.proposed.album_peak = Some(album.peak);
                                }
                                if measured.track.db.is_none() {
                                    out.problem = Some("No loudness could be measured".into());
                                }
                            }
                            other => {
                                out.problem = Some(format!("Could not scan this track: {other:?}"))
                            }
                        }
                    }
                }
                let mut state = self.1.lock().map_err(|_| expired())?;
                if state.serial != ticket {
                    return Err(expired());
                }
                state.pending = Some(Pending {
                    target,
                    sources,
                    values: output.clone(),
                    rows,
                });
                Ok(ReleaseReply::ReplayGainPreview {
                    ticket,
                    rows: output,
                })
            }
        }
    }
}

impl Pending {
    fn apply(self, player: &Player, job: &FileJob) -> io::Result<()> {
        choose_tracks(player, &self.target)?;
        let rows = self.rows;
        player.confirm_tag_review(self.target.tab, self.target.revision, &rows)?;
        let mut writes = Vec::new();
        let mut cues =
            std::collections::BTreeMap::<_, (_, std::collections::BTreeMap<u32, TagMap>)>::new();
        for row in self.values {
            checkpoint(job)?;
            if row.problem.is_some() || row.previous == row.proposed {
                continue;
            }
            let source = self.sources.get(&row.target.key).ok_or_else(expired)?;
            let metadata = fs::symlink_metadata(&source.path)?;
            if !metadata.is_file()
                || metadata.nlink() != 1
                || ddb_core::CueSourceStamp::from_open_metadata(&metadata)? != source.file_stamp
            {
                return Err(expired());
            }
            let changes = edit(row.proposed);
            match &source.writer {
                Writer::File(stamp) => reviewed_tags::verify_edit(&source.path, *stamp, &changes)?,
                Writer::Cue { path, track, stamp } => {
                    let (stored, updates) = cues
                        .entry(path.clone())
                        .or_insert_with(|| (*stamp, Default::default()));
                    if stored != stamp {
                        return Err(expired());
                    }
                    updates.insert(*track, changes.tags.clone());
                }
            }
            writes.push((row.target.entry, source, changes));
        }
        let cue_plans = cues
            .into_iter()
            .map(|(path, (stamp, updates))| super::cue_updates::prepare(path, stamp, updates))
            .collect::<io::Result<Vec<_>>>()?;
        let mut refresh = Vec::new();
        let total = writes.len();
        let result = (|| -> io::Result<()> {
            for (index, (id, source, edit)) in writes.into_iter().enumerate() {
                checkpoint(job)?;
                job.publish(FileProgress {
                    completed: index,
                    total,
                    current: Some(source.path.display().to_string()),
                    item_permille: None,
                });
                if let Writer::File(stamp) = &source.writer {
                    let receipt = reviewed_tags::write(&source.path, *stamp, &edit, || {
                        checkpoint(job)?;
                        player.confirm_tag_review(self.target.tab, self.target.revision, &rows)
                    })?;
                    let mut tags = receipt.refreshed?.tags;
                    for field in ["duration", "duration_ms"] {
                        if let Some(value) = source.track.tags.get(field) {
                            tags.insert(field.to_string(), value.clone());
                        }
                    }
                    refresh.push((id, source.track.clone(), tags));
                }
            }
            for plan in cue_plans {
                checkpoint(job)?;
                player.confirm_tag_review(self.target.tab, self.target.revision, &rows)?;
                let (sheet, changes) = plan.apply()?;
                for (id, track) in &rows {
                    let Some(origin) = &track.cue else { continue };
                    if crate::cue_reload::local_sidecar(track).as_ref() != Some(&sheet) {
                        continue;
                    }
                    if let Some(edit) = changes.get(&origin.number) {
                        let mut tags = track.tags.clone();
                        tags.retain(|key, _| {
                            !FIELDS.iter().any(|field| key.eq_ignore_ascii_case(field))
                        });
                        ddb_tags::overlay(&mut tags, edit);
                        refresh.push((*id, track.clone(), tags));
                    }
                }
            }
            Ok(())
        })();
        if !refresh.is_empty() {
            player.refresh_tags_for_entries_checked(
                self.target.tab,
                self.target.revision,
                &refresh,
            )?;
        }
        result
    }
}
