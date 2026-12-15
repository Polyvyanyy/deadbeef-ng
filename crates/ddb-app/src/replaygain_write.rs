//! One-use previews for measured whole-file FLAC and external CUE ReplayGain tags.
use ddb_core::{
    replaygain_write::{AnalyzedFlacReplayGain, FlacReplayGainCommit, FlacReplayGainPreview},
    CueReloadPreview, CueReplayGainCommit, MeasuredCueReplayGain, MeasuredCueReplayGainProposal,
    PlaybackStatus, Player,
};
use ddb_gtk4::files::{ReplayGainDestination, TrackReplayGainPreview};
use ddb_plugin_api::Track;
use std::{
    io,
    path::Path,
    sync::{Arc, Mutex},
};

pub enum Analysis {
    Flac {
        source: Arc<Track>,
        analyzed: AnalyzedFlacReplayGain,
    },
    Cue {
        preview: Box<CueReloadPreview>,
        measured: MeasuredCueReplayGain,
    },
}

enum Plan {
    Flac {
        source: Arc<Track>,
        preview: Box<FlacReplayGainPreview>,
    },
    Cue(Box<MeasuredCueReplayGainProposal>),
}

fn name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

#[derive(Default)]
struct State {
    issued: u64,
    analysis: Option<(u64, Analysis)>,
    pending: Option<(u64, Plan)>,
}

#[derive(Default)]
pub struct GainEditor(Mutex<State>);

fn unavailable() -> io::Error {
    io::Error::other("ReplayGain tag editing is unavailable")
}

fn expired() -> io::Error {
    io::Error::other("This ReplayGain result expired; analyze the exact track again")
}

impl GainEditor {
    pub fn cancel_current(&self) -> io::Result<()> {
        let mut state = self.0.lock().map_err(|_| unavailable())?;
        state.analysis = None;
        state.pending = None;
        Ok(())
    }

    pub fn keep(&self, analysis: Option<Analysis>) -> io::Result<Option<u64>> {
        let Some(analysis) = analysis else {
            return Ok(None);
        };
        let mut state = self.0.lock().map_err(|_| unavailable())?;
        let ticket = state
            .issued
            .checked_add(1)
            .ok_or_else(|| io::Error::other("ReplayGain preview tickets exhausted"))?;
        state.issued = ticket;
        state.analysis = Some((ticket, analysis));
        state.pending = None;
        Ok(Some(ticket))
    }

    pub fn preview(&self, player: &Player, ticket: u64) -> io::Result<TrackReplayGainPreview> {
        let mut state = self.0.lock().map_err(|_| unavailable())?;
        let (_, analysis) = state
            .analysis
            .take_if(|(issued, _)| *issued == ticket)
            .ok_or_else(expired)?;
        let (summary, plan) = match analysis {
            Analysis::Flac { source, analyzed } => {
                let current =
                    crate::track_properties::selected(player, &[analyzed.entry])?.remove(0);
                if !Arc::ptr_eq(&source, &current) {
                    return Err(expired());
                }
                let preview = player.preview_flac_replaygain(&analyzed)?;
                let summary = TrackReplayGainPreview {
                    ticket,
                    destination: ReplayGainDestination::Flac,
                    file_name: name(preview.path()),
                    gain_db: preview.track_gain().gain_db,
                    peak: preview.track_gain().peak,
                    will_write: preview.would_write(),
                };
                (
                    summary,
                    Plan::Flac {
                        source,
                        preview: Box::new(preview),
                    },
                )
            }
            Analysis::Cue { preview, measured } => {
                let gain = measured.gain;
                let plan = player.preview_measured_cue_replaygain(&preview, &[measured], false)?;
                let summary = TrackReplayGainPreview {
                    ticket,
                    destination: ReplayGainDestination::CueSheet,
                    file_name: name(Path::new(plan.sheet_uri())),
                    gain_db: f64::from(gain.db),
                    peak: f64::from(gain.peak),
                    will_write: plan.original_bytes() != plan.proposed_bytes(),
                };
                (summary, Plan::Cue(Box::new(plan)))
            }
        };
        if summary.will_write {
            state.pending = Some((ticket, plan));
        }
        Ok(summary)
    }

    pub fn apply(
        &self,
        player: &Player,
        ticket: u64,
    ) -> io::Result<(ReplayGainDestination, bool, bool)> {
        use ddb_core::Control;
        if player.snapshot().playhead.status != PlaybackStatus::Stopped {
            return Err(io::Error::other(
                "Stop playback before writing ReplayGain tags",
            ));
        }
        let (_, plan) = self
            .0
            .lock()
            .map_err(|_| unavailable())?
            .pending
            .take_if(|(issued, _)| *issued == ticket)
            .ok_or_else(expired)?;
        let (source, preview) = match plan {
            Plan::Flac { source, preview } => (source, preview),
            Plan::Cue(proposal) => {
                let written = player.commit_measured_cue_replaygain(*proposal)?
                    == CueReplayGainCommit::Written;
                return Ok((ReplayGainDestination::CueSheet, written, false));
            }
        };
        let path = preview.path().to_path_buf();
        let entry = preview.entry();
        let changed = player.commit_flac_replaygain(*preview)? == FlacReplayGainCommit::Written;

        // Refresh only the exact playlist occurrence if it still refers to the
        // analyzed track; the file write itself has already completed.
        let refreshed = (|| {
            let row = crate::track_properties::selected(player, &[entry])
                .ok()?
                .remove(0);
            if !Arc::ptr_eq(&source, &row) {
                return None;
            }
            let disk = ddb_tags::read_path(&path, &ddb_tags::Options::default()).ok()?;
            let pair = |name: &str| {
                name.eq_ignore_ascii_case("replaygain_track_gain")
                    || name.eq_ignore_ascii_case("replaygain_track_peak")
            };
            let mut tags = row.tags.clone();
            tags.retain(|name, _| !pair(name));
            let confirmed: Vec<_> = disk
                .tags
                .into_iter()
                .filter(|(name, _)| pair(name))
                .collect();
            if confirmed.len() != 2 {
                return None;
            }
            tags.extend(confirmed);
            Some(player.refresh_tags_for_entries(&[(entry, tags)]) == 1)
        })()
        .unwrap_or(false);
        Ok((ReplayGainDestination::Flac, changed, refreshed))
    }

    pub fn discard(&self, ticket: u64) -> io::Result<()> {
        let mut state = self.0.lock().map_err(|_| unavailable())?;
        state.analysis.take_if(|(issued, _)| *issued == ticket);
        state.pending.take_if(|(issued, _)| *issued == ticket);
        Ok(())
    }
}
