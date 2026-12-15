//! Admit one exact cross-FILE CUE lead-in on an ordinary sequential boundary.
use ddb_audio::{OutgoingPcmTail, Playback};
use ddb_core::{
    preview_cue_reload, CrossFileCuePrelude, CueCharset, CueSourceStamp, Player, Snapshot,
};
use ddb_plugin_api::{EntryId, Track};
use std::{
    fs::Metadata,
    path::{Path, PathBuf},
    sync::Arc,
};

pub(crate) struct Transition {
    plan: CrossFileCuePrelude,
    incoming: Arc<Track>,
}

fn local_sheet(current: &Track, next: &Track) -> Option<PathBuf> {
    let left = current.cue.as_ref().filter(|origin| !origin.embedded)?;
    let right = next.cue.as_ref().filter(|origin| !origin.embedded)?;
    if left.sheet_uri != right.sheet_uri
        || current.key.uri == next.key.uri
        || current.key.stream.is_some()
        || next.key.stream.is_some()
    {
        return None;
    }
    let path = ddb_vfs::local_path(&left.sheet_uri).ok()?;
    path.is_absolute().then_some(path).filter(|path| {
        path.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("cue"))
    })
}

fn charset(path: &Path) -> std::io::Result<CueCharset> {
    crate::files::cue_options()?
        .encodings
        .get(path)
        .map_or(Ok(CueCharset::AUTO), |value| CueCharset::named(value))
}

pub(crate) fn prepare(
    player: &Player,
    snapshot: &Snapshot,
    entry: EntryId,
    playing: &Arc<Track>,
) -> Option<Transition> {
    let next = player.continuous_next(entry)?;
    let path = local_sheet(playing, &next.track)?;
    let current = snapshot
        .tabs
        .iter()
        .flat_map(|tab| tab.entries.iter())
        .find(|row| row.id == entry && Arc::ptr_eq(playing, &row.track))?;
    let rows = [current.clone(), next.clone()];
    let preview = preview_cue_reload(&rows, charset(&path).ok()?, &crate::playback::probe).ok()?;
    let plan = player
        .preflight_cross_file_cue_prelude(&preview, snapshot.playhead.epoch, entry, next.id)
        .ok()??;
    Some(Transition {
        plan,
        incoming: next.track,
    })
}

impl Transition {
    fn audio_plan(&self) -> OutgoingPcmTail {
        OutgoingPcmTail {
            range: self.plan.stored_tail.range,
            authored_silence_frames: self.plan.authored_pregap_tail_frames(),
        }
    }

    /// The selected path is not evidence of the opened file: compare the
    /// revision from the exact descriptor the decoder received.
    pub(crate) fn arm(
        &self,
        playback: &mut Playback,
        seekable: bool,
        metadata: Option<&Metadata>,
    ) -> bool {
        if !seekable
            || !metadata
                .and_then(|metadata| CueSourceStamp::from_open_metadata(metadata).ok())
                .is_some_and(|stamp| self.plan.matches_open_tail_source(&stamp))
        {
            return false;
        }
        let Some(output) = playback.pcm_processing() else {
            return false;
        };
        if output.wire.rate != self.plan.tail_rate_hz {
            return false;
        }
        playback
            .arm_outgoing_pcm_tail(output.epoch, self.audio_plan())
            .is_ok()
    }

    /// No filesystem or device I/O at the producer admission boundary.
    /// The latest accepted seek and ordinary successor are checked under the
    /// same Core lock; changing them cannot retract already submitted bytes.
    pub(crate) fn allows(&self, player: &Player, candidate: OutgoingPcmTail) -> bool {
        candidate == self.audio_plan() && player.allows_cross_file_cue(&self.plan)
    }

    pub(crate) fn complete(&self, player: &Player) -> ddb_core::CrossFileCueCompletion {
        player.complete_cross_file_cue(&self.plan)
    }

    pub(crate) fn consumed(self, epoch: u64) -> Consumed {
        Consumed {
            epoch,
            plan: self.plan,
            track: self.incoming,
        }
    }
}

pub(crate) struct Consumed {
    epoch: u64,
    plan: CrossFileCuePrelude,
    track: Arc<Track>,
}

impl Consumed {
    pub(crate) fn targets(&self, epoch: u64, entry: EntryId, track: &Arc<Track>) -> bool {
        self.epoch == epoch && self.plan.to == entry && Arc::ptr_eq(&self.track, track)
    }

    /// The receipt concerns the precise opened second file, not the path.
    pub(crate) fn program(
        &self,
        metadata: Option<&Metadata>,
    ) -> Option<ddb_plugin_api::TrackRange> {
        let stamp = CueSourceStamp::from_open_metadata(metadata?).ok()?;
        self.plan
            .matches_open_program_source(&stamp)
            .then_some(self.plan.program.range)
    }

    pub(crate) fn program_rate(&self) -> u32 {
        self.plan.program_rate_hz
    }
}
