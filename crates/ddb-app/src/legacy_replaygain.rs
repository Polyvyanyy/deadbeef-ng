//! Read-only review and one-use whole-FLAC authorization for two legacy actions.
use crate::track_gain_batch::{path_for, value};
use ddb_core::{
    replaygain_write::{
        AnalyzedFlacReplayGain, FlacReplayGainFileResult, FlacReplayGainScopedPreview,
        FlacReplayGainSelection, FlacSourceStamp, ReplayGainValue,
    },
    Control, PlaybackStatus, Player, MAX_EXPLICIT_PLAYLIST_MARKS,
};
use ddb_gtk4::files::{
    LegacyReplayGainReview, LegacyReplayGainRow, LegacyReplayGainScope, LegacyReplayGainSkips,
    TrackGainBatchOutcome, TrackGainBatchRow,
};
use ddb_plugin_api::{EntryId, PlaylistId, TagMap, Track, TrackKey};
use ddb_rg::{preflight_scan, run_scan, ScanInput, ScanMode, ScanOutcome, ScanState};
use ddb_tags::flac_replaygain::{self, FlacReplayGainPresence};
use std::{
    collections::{HashMap, HashSet},
    io,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

const KEYS: [&str; 4] = [
    "REPLAYGAIN_TRACK_GAIN",
    "REPLAYGAIN_TRACK_PEAK",
    "REPLAYGAIN_ALBUM_GAIN",
    "REPLAYGAIN_ALBUM_PEAK",
];

enum CacheAction {
    SetTrack(ReplayGainValue),
    Remove,
}

struct CacheEdit {
    track: Arc<Track>,
    action: CacheAction,
}

impl CacheEdit {
    fn tags(&self) -> TagMap {
        let mut tags = self.track.tags.clone();
        match self.action {
            CacheAction::SetTrack(gain) => {
                tags.retain(|key, _| !matches_key(key, &KEYS[..2]));
                tags.insert(
                    KEYS[0].to_ascii_lowercase(),
                    vec![format!("{:+.2} dB", gain.gain_db)],
                );
                tags.insert(
                    KEYS[1].to_ascii_lowercase(),
                    vec![format!("{:.8}", gain.peak)],
                );
            }
            CacheAction::Remove => tags.retain(|key, _| !matches_key(key, &KEYS)),
        }
        tags
    }
}

fn matches_key(key: &str, values: &[&str]) -> bool {
    values.iter().any(|value| key.eq_ignore_ascii_case(value))
}

struct Pending {
    preview: FlacReplayGainScopedPreview,
    cache: HashMap<EntryId, CacheEdit>,
    tab: PlaylistId,
    revision: u64,
}

#[derive(Default)]
struct State {
    serial: u64,
    pending: Option<(u64, Pending)>,
}

#[derive(Default)]
pub(crate) struct Editor(Mutex<State>);

struct Candidate {
    id: EntryId,
    track: Arc<Track>,
    path: PathBuf,
    stamp: FlacSourceStamp,
    fields: FlacReplayGainPresence,
}

impl Candidate {
    fn scan_input(&self) -> ScanInput {
        ScanInput {
            entry: self.id,
            key: self.track.key.clone(),
            album: None,
        }
    }

    fn scan_row(&self, gain: ReplayGainValue) -> TrackGainBatchRow {
        let title = self
            .track
            .tags
            .get("title")
            .and_then(|values| values.first());
        let title = title.map_or_else(
            || self.path.display().to_string(),
            |title| format!("{title} ({})", self.path.display()),
        );
        TrackGainBatchRow {
            title,
            track_db: gain.gain_db,
            track_peak: gain.peak,
            album_db: None,
            album_peak: None,
        }
    }
}

fn expired() -> io::Error {
    io::Error::other("This ReplayGain review expired; reopen it for the current playlist")
}

fn unavailable() -> io::Error {
    io::Error::other("ReplayGain review is unavailable")
}

fn check_cancel(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Acquire) {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "ReplayGain review cancelled",
        ))
    } else {
        Ok(())
    }
}

fn present_fields(fields: &FlacReplayGainPresence) -> Vec<String> {
    KEYS.into_iter()
        .zip([
            fields.track_gain,
            fields.track_peak,
            fields.album_gain,
            fields.album_peak,
        ])
        .filter(|(_, present)| *present)
        .map(|(key, _)| key.to_string())
        .collect()
}

fn as_unsupported(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::Unsupported
}

fn scan_inputs(candidates: &[Candidate], cancel: &AtomicBool) -> io::Result<Vec<ReplayGainValue>> {
    let inputs: Vec<_> = candidates.iter().map(Candidate::scan_input).collect();
    let by_key: HashMap<_, _> = candidates.iter().map(|row| (&row.track.key, row)).collect();
    let open = |key: &TrackKey| {
        let row = by_key.get(key).ok_or_else(expired)?;
        check_cancel(cancel)?;
        // Use the descriptor's stamp captured by the guarded FLAC inspector.
        // Every decode open (preflight and measurement) must agree.
        let (mut media, metadata) = ddb_vfs::open_local_with_metadata(&row.track.key.uri)?;
        if FlacSourceStamp::from_open_metadata(&metadata)? != row.stamp
            || ddb_decoders::inspect_native_flac_source(media.as_mut())?.is_none()
        {
            return Err(expired());
        }
        ddb_decoders::PcmFactory
            .open_with_source_codec(media, None)
            .map(|opened| opened.decoder)
    };
    let scan = preflight_scan(&inputs, ScanMode::Track, &open, cancel)?;
    let report = run_scan(&scan, Some(2), open, cancel, |_| {})?;
    check_cancel(cancel)?;
    if report.cancelled || report.state != ScanState::Complete || report.rows.len() != inputs.len()
    {
        return Err(io::Error::other(
            "Not all eligible FLAC files could be measured; no writes were staged",
        ));
    }
    report
        .rows
        .into_iter()
        .zip(inputs)
        .map(|(row, input)| {
            if row.planned.input.entry != input.entry || row.planned.input.key != input.key {
                return Err(expired());
            }
            match row.outcome {
                ScanOutcome::Measured(measured) if measured.album.is_none() => {
                    value(measured.track)
                }
                ScanOutcome::Failed(error) => Err(error),
                _ => Err(expired()),
            }
        })
        .collect()
}

impl Editor {
    pub(crate) fn preview(
        &self,
        player: &Player,
        intent: LegacyReplayGainScope,
        cancel: &AtomicBool,
    ) -> io::Result<LegacyReplayGainReview> {
        check_cancel(cancel)?;
        self.0.lock().map_err(|_| unavailable())?.pending = None;
        let (tab, revision, scan, selection) = match intent {
            LegacyReplayGainScope::UnscannedPlaylist { tab, revision } => {
                (tab, revision, true, None)
            }
            LegacyReplayGainScope::RemoveMarked(target) => (
                target.tab,
                target.revision,
                false,
                Some(
                    target
                        .tracks
                        .into_iter()
                        .map(|row| (row.entry, row.key))
                        .collect::<Vec<_>>(),
                ),
            ),
        };
        let scope = player.capture_flac_replaygain_scope(
            tab,
            revision,
            selection.as_deref().map_or(
                FlacReplayGainSelection::WholeTab,
                FlacReplayGainSelection::Selected,
            ),
        )?;
        let mut review = LegacyReplayGainReview {
            ticket: None,
            scanned: scope.rows().len() + scope.skipped(),
            rows: Vec::new(),
            skips: LegacyReplayGainSkips {
                already_scanned: 0,
                unsupported: scope.skipped(),
                duplicate: 0,
                unchanged: 0,
                unavailable: 0,
            },
        };
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        for row in scope.rows() {
            check_cancel(cancel)?;
            let path = path_for(&row.track)?;
            let inspection = match flac_replaygain::inspect(&path) {
                Ok(inspection) => inspection,
                Err(error) => {
                    if as_unsupported(&error) {
                        review.skips.unsupported += 1;
                    } else {
                        review.skips.unavailable += 1;
                    }
                    continue;
                }
            };
            if !seen.insert(inspection.source) {
                review.skips.duplicate += 1;
                continue;
            }
            if scan && inspection.fields.track_gain {
                review.skips.already_scanned += 1;
                continue;
            }
            if !scan && present_fields(&inspection.fields).is_empty() {
                review.skips.unchanged += 1;
                continue;
            }
            candidates.push(Candidate {
                id: row.id,
                track: row.track.clone(),
                path,
                stamp: inspection.source,
                fields: inspection.fields,
            });
        }
        check_cancel(cancel)?;
        player.validate_flac_replaygain_scope(&scope)?;
        if candidates.is_empty() {
            return Ok(review);
        }
        // The same atomic exact-row cache refresh must cover every successful
        // file without incrementing the playlist revision partway through.
        if candidates.len() > MAX_EXPLICIT_PLAYLIST_MARKS {
            return Err(io::Error::other(format!(
                "At most {MAX_EXPLICIT_PLAYLIST_MARKS} eligible FLAC files can be reviewed together; use a smaller playlist"
            )));
        }
        let selected: Vec<_> = candidates.iter().map(|row| row.id).collect();
        let scope = scope.subset(&selected)?;
        let mut cache = HashMap::with_capacity(candidates.len());
        let preview = if scan {
            let gains = scan_inputs(&candidates, cancel)?;
            let mut analyzed = Vec::with_capacity(gains.len());
            for (row, gain) in candidates.into_iter().zip(gains) {
                review
                    .rows
                    .push(LegacyReplayGainRow::Write(row.scan_row(gain)));
                analyzed.push(AnalyzedFlacReplayGain {
                    entry: row.id,
                    key: row.track.key.clone(),
                    source: row.stamp,
                    track_gain: gain,
                    album_gain: None,
                });
                cache.insert(
                    row.id,
                    CacheEdit {
                        track: row.track,
                        action: CacheAction::SetTrack(gain),
                    },
                );
            }
            player.preview_flac_replaygain_if_unscanned(scope, &analyzed)?
        } else {
            let mut inspected = Vec::with_capacity(candidates.len());
            for row in candidates {
                review.rows.push(LegacyReplayGainRow::Remove {
                    file_name: row.path.display().to_string(),
                    fields: present_fields(&row.fields),
                });
                inspected.push((row.id, row.track.key.clone(), row.stamp));
                cache.insert(
                    row.id,
                    CacheEdit {
                        track: row.track,
                        action: CacheAction::Remove,
                    },
                );
            }
            player.preview_flac_replaygain_remove(scope, &inspected)?
        };
        if preview.files().len() != selected.len()
            || preview
                .files()
                .iter()
                .zip(selected)
                .any(|(file, id)| file.entry() != id || !file.would_write())
        {
            return Err(expired());
        }
        let mut state = self.0.lock().map_err(|_| unavailable())?;
        check_cancel(cancel)?;
        let ticket = state
            .serial
            .checked_add(1)
            .ok_or_else(|| io::Error::other("ReplayGain review tickets exhausted"))?;
        state.serial = ticket;
        state.pending = Some((
            ticket,
            Pending {
                preview,
                cache,
                tab,
                revision,
            },
        ));
        review.ticket = Some(ticket);
        Ok(review)
    }

    pub(crate) fn apply(
        &self,
        player: &Player,
        ticket: u64,
    ) -> io::Result<Vec<TrackGainBatchOutcome>> {
        if player.snapshot().playhead.status != PlaybackStatus::Stopped {
            return Err(io::Error::other(
                "Stop playback before modifying ReplayGain tags",
            ));
        }
        let (
            _,
            Pending {
                preview,
                mut cache,
                tab,
                revision,
            },
        ) = self
            .0
            .lock()
            .map_err(|_| unavailable())?
            .pending
            .take_if(|(issued, _)| *issued == ticket)
            .ok_or_else(expired)?;
        let outcome = player.commit_scoped_flac_replaygain(preview)?;
        let mut updates = Vec::new();
        let mut result = Vec::with_capacity(outcome.len());
        for item in outcome {
            let text = match item.result {
                FlacReplayGainFileResult::Written => {
                    if let Some(edit) = cache.remove(&item.entry) {
                        let tags = edit.tags();
                        updates.push((item.entry, edit.track, tags));
                    }
                    "Written".into()
                }
                FlacReplayGainFileResult::Unchanged => "Unchanged".into(),
                FlacReplayGainFileResult::Failed(error) => format!("Failed: {error}"),
                FlacReplayGainFileResult::NotAttempted => "Not attempted".into(),
            };
            result.push(TrackGainBatchOutcome {
                file_name: item.path.display().to_string(),
                result: text,
            });
        }
        // Only publish cache changes for file commits we actually completed.
        // Under an intervening UI edit the write remains acknowledged, but the
        // stale playlist is left alone and may be manually reloaded.
        if !updates.is_empty()
            && player
                .refresh_tags_for_entries_checked(tab, revision, &updates)
                .is_err()
        {
            for row in &mut result {
                if row.result == "Written" {
                    "Written; playlist changed. Use Reload Metadata to refresh the row."
                        .clone_into(&mut row.result);
                }
            }
        }
        Ok(result)
    }

    pub(crate) fn discard(&self, ticket: u64) -> io::Result<()> {
        self.0
            .lock()
            .map_err(|_| unavailable())?
            .pending
            .take_if(|(issued, _)| *issued == ticket);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_cache_only_updates_the_committed_track_pair_or_removal_keys() {
        let mut track = ddb_playlist::uri_track("/tmp/synthetic.flac");
        track.tags.insert("title".into(), vec!["Keep".into()]);
        track
            .tags
            .insert("REPLAYGAIN_ALBUM_GAIN".into(), vec!["-0.75 dB".into()]);
        track
            .tags
            .insert("ReplayGain_Track_Peak".into(), vec!["old".into()]);
        track
            .tags
            .insert("replaygain_reference_loudness".into(), vec!["89 dB".into()]);
        let track = Arc::new(track);
        let updated = CacheEdit {
            track: track.clone(),
            action: CacheAction::SetTrack(ReplayGainValue {
                gain_db: -3.25,
                peak: 0.5,
            }),
        }
        .tags();
        assert_eq!(updated["title"], &["Keep"]);
        assert_eq!(updated["REPLAYGAIN_ALBUM_GAIN"], &["-0.75 dB"]);
        assert!(!updated.contains_key("ReplayGain_Track_Peak"));
        assert_eq!(updated["replaygain_track_gain"], &["-3.25 dB"]);
        assert_eq!(updated["replaygain_track_peak"], &["0.50000000"]);
        let removed = CacheEdit {
            track,
            action: CacheAction::Remove,
        }
        .tags();
        assert_eq!(
            removed.keys().map(String::as_str).collect::<Vec<_>>(),
            ["replaygain_reference_loudness", "title"]
        );
    }
}
