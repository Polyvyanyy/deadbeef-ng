//! One-use local Relocate review. Only the checked Core URI transaction mutates
//! playlist state; neither review nor confirmation modifies media files.
use ddb_core::{Control, LocalRelocationPlan, LocalRelocationScope, Player};
use std::{collections::HashSet, io, path::Path, sync::Mutex};

#[derive(Default)]
pub(crate) struct Relocator(Mutex<State>);

#[derive(Default)]
struct State {
    next: u64,
    prepared: Option<(u64, LocalRelocationPlan)>,
}

fn stale() -> io::Error {
    io::Error::other("The relocation preview changed; review the current paths again.")
}

impl Relocator {
    pub(crate) fn preview(
        &self,
        player: &Player,
        source: &Path,
        destination: &Path,
        all_playlists: bool,
    ) -> io::Result<(u64, usize, usize)> {
        let mut state = self.0.lock().map_err(|_| stale())?;
        // Invalidating older tickets applies to a failed replacement too.
        state.prepared = None;
        let snapshot = player.snapshot();
        let active = snapshot
            .active
            .and_then(|id| snapshot.tabs.iter().find(|tab| tab.id == id))
            .ok_or_else(|| io::Error::other("There is no active playlist to relocate."))?;
        let scope = if all_playlists {
            LocalRelocationScope::All {
                active: active.id,
                revision: active.revision,
            }
        } else {
            LocalRelocationScope::Active {
                tab: active.id,
                revision: active.revision,
            }
        };
        let plan = player.preview_local_relocation(scope, source, destination)?;
        let occurrences = plan.rows().len();
        let playlists = plan
            .rows()
            .iter()
            .map(|row| row.tab)
            .collect::<HashSet<_>>()
            .len();
        state.next = state.next.checked_add(1).ok_or_else(stale)?;
        let ticket = state.next;
        if occurrences != 0 {
            state.prepared = Some((ticket, plan));
        }
        Ok((ticket, occurrences, playlists))
    }

    pub(crate) fn apply(&self, player: &Player, ticket: u64) -> io::Result<usize> {
        let plan = {
            let mut state = self.0.lock().map_err(|_| stale())?;
            if state.prepared.as_ref().map(|(id, _)| *id) != Some(ticket) {
                return Err(stale());
            }
            state.prepared.take().ok_or_else(stale)?.1
        };
        player.apply_local_relocation(&plan)
    }

    pub(crate) fn discard(&self, ticket: u64) -> io::Result<()> {
        let mut state = self.0.lock().map_err(|_| stale())?;
        if state.prepared.as_ref().map(|(id, _)| *id) == Some(ticket) {
            state.prepared = None;
        }
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use ddb_core::Command;
    use std::fs;

    #[test]
    fn one_use_relocation_preview_changes_only_the_playlist_reference() -> io::Result<()> {
        const FLAC: &[u8] = include_bytes!("../../../tests/fixtures/fixed.flac");
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let previous = root.join("old-media");
        let destination = root.join("new-media");
        fs::create_dir(&destination)?;
        let missing = previous.join("track.flac");
        let existing = destination.join("track.flac");
        fs::write(&existing, FLAC)?;
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![ddb_playlist::uri_track(missing.to_str().unwrap())],
        })?;
        let before = player.snapshot();
        let id = before.tabs[0].entries[0].id;
        let relocator = Relocator::default();
        let (discard, occurrences, playlists) =
            relocator.preview(&player, &previous, &destination, false)?;
        assert_eq!((occurrences, playlists), (1, 1));
        assert_eq!(player.snapshot(), before);
        relocator.discard(discard)?;
        assert!(relocator.apply(&player, discard).is_err());

        let (ticket, _, _) = relocator.preview(&player, &previous, &destination, false)?;
        assert!(relocator.apply(&player, discard).is_err());
        assert_eq!(relocator.apply(&player, ticket)?, 1);
        assert!(relocator.apply(&player, ticket).is_err());
        let after = player.snapshot();
        assert_eq!(after.tabs[0].entries[0].id, id);
        assert_eq!(
            after.tabs[0].entries[0].track.key.uri,
            existing.to_str().unwrap()
        );
        assert_eq!(after.playhead, before.playhead);
        assert_eq!(after.queue, before.queue);
        player.apply(Command::Undo)?;
        assert_eq!(player.snapshot().tabs[0].entries[0].id, id);
        assert_eq!(
            player.snapshot().tabs[0].entries[0].track.key.uri,
            missing.to_str().unwrap()
        );
        player.apply(Command::Redo)?;
        assert_eq!(
            player.snapshot().tabs[0].entries[0].track.key.uri,
            existing.to_str().unwrap()
        );
        assert_eq!(fs::read(existing)?, FLAC);
        assert!(!previous.exists());
        Ok(())
    }
}
