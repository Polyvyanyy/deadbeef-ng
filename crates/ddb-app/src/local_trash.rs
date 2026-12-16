//! One-use authorization for moving explicitly reviewed local media to Trash.
use crate::trash_backend::{inspect_many, InspectedTrash, TrashResult};
use ddb_core::{local_trash::LocalTrashScope, Player};
use ddb_gtk4::files::{MoveToTrashOutcome, TrackGainBatchTarget};
use std::{io, path::Path, sync::Mutex};

struct Pending {
    scope: LocalTrashScope,
    files: InspectedTrash,
}

#[derive(Default)]
struct State {
    serial: u64,
    pending: Option<(u64, Pending)>,
}

#[derive(Default)]
pub(crate) struct Editor(Mutex<State>);

fn unavailable() -> io::Error {
    io::Error::other("The local Trash review is unavailable")
}

fn expired() -> io::Error {
    io::Error::other("This Trash review has expired; reopen it for the exact selection")
}

impl Editor {
    pub(crate) fn preview(
        &self,
        player: &Player,
        target: TrackGainBatchTarget,
    ) -> io::Result<(u64, Vec<String>)> {
        self.0.lock().map_err(|_| unavailable())?.pending = None;
        let requested: Vec<_> = target
            .tracks
            .into_iter()
            .map(|row| (row.entry, row.key))
            .collect();
        let scope = player.capture_local_trash(target.tab, target.revision, &requested)?;
        let paths: Vec<_> = scope
            .rows()
            .iter()
            .map(|row| row.path().to_owned())
            .collect();
        let files = inspect_many(&paths)?;
        player.validate_local_trash(&scope)?;
        let display = paths
            .iter()
            .map(|path| {
                path.to_str()
                    .map(str::to_owned)
                    .ok_or_else(|| io::Error::other("Trash review cannot display this file name"))
            })
            .collect::<io::Result<Vec<_>>>()?;
        let mut state = self.0.lock().map_err(|_| unavailable())?;
        let ticket = state
            .serial
            .checked_add(1)
            .ok_or_else(|| io::Error::other("Trash review tickets exhausted"))?;
        state.serial = ticket;
        state.pending = Some((ticket, Pending { scope, files }));
        Ok((ticket, display))
    }

    pub(crate) fn apply(
        &self,
        player: &Player,
        ticket: u64,
    ) -> io::Result<Vec<MoveToTrashOutcome>> {
        let (_, Pending { scope, files }) = self
            .0
            .lock()
            .map_err(|_| unavailable())?
            .pending
            .take_if(|(issued, _)| *issued == ticket)
            .ok_or_else(expired)?;
        // Check the entire batch before any move. The backend checks each
        // held identity again immediately before its normal system Trash call.
        files.verify()?;
        let results = player.with_confirmed_local_trash(scope, |_| files.publish())?;
        Ok(results.into_iter().map(|outcome| {
            let path: &Path = &outcome.path;
            let status = match outcome.result {
                TrashResult::Trashed => "Moved to Trash".to_string(),
                TrashResult::Failed(error) => format!("Not moved: {error}"),
                TrashResult::StartedUnverified(error) => format!(
                    "Trash result could not be confirmed: {error}. Check the source and Trash before retrying."
                ),
                TrashResult::NotAttempted => "Not attempted after the previous result".to_string(),
            };
            MoveToTrashOutcome { path: path.display().to_string(), status }
        }).collect())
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
