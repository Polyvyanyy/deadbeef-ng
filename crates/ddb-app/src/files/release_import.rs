//! Stage reviewed media off GTK and publish it once under the exact Core target.
use super::GtkFiles;
use ddb_core::{ImportStep, IncomingPlaylistMode, IncomingPlaylistTarget};
use ddb_gtk4::files::{
    BatchThreeReply, BrowserImportDisposition, BrowserImportTarget, FileJob, FileProgress,
    MediaImportTarget,
};
use std::{
    io,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

fn cancelled(job: &FileJob) -> io::Result<()> {
    if job.cancel.load(Ordering::Acquire) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "Import cancelled."));
    }
    Ok(())
}

fn source_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .chars()
        .take(120)
        .collect()
}

impl GtkFiles {
    pub(super) fn import_media(
        &self,
        target: MediaImportTarget,
        paths: Vec<PathBuf>,
        disposition: BrowserImportDisposition,
        job: &FileJob,
    ) -> io::Result<BatchThreeReply> {
        cancelled(job)?;
        if paths.is_empty() || paths.len() > 4096 || paths.iter().any(|path| !path.is_absolute()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Select up to 4096 local files or folders.",
            ));
        }
        let _worker = self.media_import.try_lock().map_err(|_| {
            io::Error::new(io::ErrorKind::WouldBlock, "Another media import is running.")
        })?;
        let player = self.player.as_ref();
        let mut destination = None;
        let mut plan = match target {
            MediaImportTarget::Reviewed(BrowserImportTarget::Tab { tab, revision }) => {
                destination = Some((tab, revision));
                None
            }
            MediaImportTarget::Preferred | MediaImportTarget::Reviewed(BrowserImportTarget::New) => {
                let new = match target {
                    MediaImportTarget::Reviewed(BrowserImportTarget::New) => true,
                    _ => self.incoming_preferences()?.add_in_new_playlist,
                };
                let target = if new {
                    IncomingPlaylistTarget::New
                } else {
                    IncomingPlaylistTarget::Active
                };
                Some(
                    player
                        .plan_incoming_playlist(target, IncomingPlaylistMode::Append)?
                        .with_derived_name(),
                )
            }
        };
        job.publish(FileProgress {
            completed: 0,
            total: 0,
            current: Some("Finding media files…".into()),
            item_permille: None,
        });
        let mut last = Instant::now();
        let tracks = crate::files::read_media_tracks_checked(paths, |step| {
            cancelled(job)?;
            if last.elapsed() >= Duration::from_millis(64) {
                last = Instant::now();
                let (completed, total, current) = match step {
                    ImportStep::Discover(path) => (0, 0, format!("Finding files in {}", source_name(path))),
                    ImportStep::Inspect { completed, total, path } => {
                        (completed, total, source_name(path))
                    }
                    ImportStep::ExpandChapters => (0, 0, "Checking embedded chapters…".into()),
                };
                job.publish(FileProgress {
                    completed,
                    total,
                    current: Some(current),
                    item_permille: None,
                });
            }
            Ok(())
        })?;
        // There is no filesystem work after this fence. If the user cancels
        // after the exact Core transaction commits, report committed rows.
        cancelled(job)?;
        let (tab, rows) = if let Some((tab, revision)) = destination {
            (tab, player.append_reviewed_tracks(tab, revision, tracks)?)
        } else {
            let plan = plan
                .take()
                .ok_or_else(|| io::Error::other("The destination playlist is unavailable."))?;
            let (receipt, rows) = plan.commit_with_entries(tracks)?;
            (receipt.tab, rows)
        };
        let entries: Vec<_> = rows.iter().map(|row| row.id).collect();
        let post_action = match disposition {
            BrowserImportDisposition::Add => Ok(()),
            BrowserImportDisposition::Play => rows.first().map_or(Ok(()), |row| {
                player.play_entry_matching(row.id, &row.track.key).map(|_| ())
            }),
            BrowserImportDisposition::Enqueue if !entries.is_empty() => player.enqueue(&entries),
            BrowserImportDisposition::Enqueue => Ok(()),
        };
        Ok(BatchThreeReply::MediaImported {
            tab,
            entries,
            post_action_error: post_action.err().map(|error| error.to_string()),
        })
    }
}
