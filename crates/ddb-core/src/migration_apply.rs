//! Install selected migration playlists without binding them to legacy files.
use super::*;
use crate::migration::{ImportedPlaylist, ImportedTab, PlaylistCommit, PLAYLIST_LIMIT};

const MAX_TRACKS: usize = 100_000;
const MAX_STAGED_BYTES: usize = 64 * 1024 * 1024;

fn validate_playlists(playlists: &[ImportedPlaylist]) -> io::Result<()> {
    if playlists.len() > PLAYLIST_LIMIT
        || playlists
            .iter()
            .map(|tab| tab.tracks.len())
            .fold(0usize, usize::saturating_add)
            > MAX_TRACKS
    {
        return Err(bad("legacy playlist selection exceeds its size limit"));
    }

    let mut sources = BTreeSet::new();
    let mut budget = MAX_STAGED_BYTES;
    let mut charge = |bytes| -> io::Result<()> {
        budget = budget
            .checked_sub(bytes)
            .ok_or_else(|| bad("legacy playlist metadata exceeds its size limit"))?;
        Ok(())
    };
    let source = |uri: &str| -> io::Result<()> {
        if uri.trim().is_empty()
            || uri.chars().any(char::is_control)
            || ddb_playlist::resolve_uri("", uri) != uri
        {
            return Err(bad(
                "legacy source cannot be retained exactly in the new session",
            ));
        }
        Ok(())
    };
    for tab in playlists {
        if tab.source_index >= PLAYLIST_LIMIT || !sources.insert(tab.source_index) {
            return Err(bad("invalid or repeated legacy playlist source index"));
        }
        if tab.name.trim().is_empty()
            || tab.name.len() > 255
            || tab.name.chars().any(char::is_control)
        {
            return Err(bad("invalid legacy playlist name"));
        }
        for track in &tab.tracks {
            // Charge both text and per-row/container overhead before cloning the batch.
            charge(track.key.uri.len().saturating_add(256))?;
            source(&track.key.uri)?;
            if track.sample_rate == Some(0)
                || track
                    .key
                    .range
                    .end
                    .is_some_and(|end| end < track.key.range.start)
            {
                return Err(bad("invalid legacy track range or sample rate"));
            }
            if let Some(cue) = &track.cue {
                charge(cue.sheet_uri.len().saturating_add(32))?;
                source(&cue.sheet_uri)?;
            }
            for (key, values) in &track.tags {
                charge(key.len().saturating_add(64))?;
                for value in values {
                    charge(value.len().saturating_add(32))?;
                }
            }
        }
    }
    Ok(())
}

impl Player {
    /// Compare the playback modes reviewed by the user and publish both new
    /// modes under one short lock, without changing the current track.
    pub fn apply_reviewed_migration_modes(
        &self,
        expected: (ShuffleMode, LoopMode),
        shuffle: Option<ShuffleMode>,
        repeat: Option<LoopMode>,
    ) -> io::Result<()> {
        let mut state = self.lock();
        Self::ensure_open(&state)?;
        if (state.shuffle, state.loop_mode) != expected {
            return Err(bad("playback modes changed after the legacy review"));
        }
        let next = (shuffle.unwrap_or(expected.0), repeat.unwrap_or(expected.1));
        if next != expected {
            state.shuffle = next.0;
            state.loop_mode = next.1;
            state.order.clear();
            state.remember_playlist_modes();
            state.invalidate_boundary();
            state.changed();
        }
        Ok(())
    }

    /// Install the playlists from an explicitly accepted migration plan in one
    /// in-memory transaction. Does not apply preferences or open any files.
    ///
    /// Recheck exact duplicates against live tabs; these are skipped without
    /// replacing tabs. The remaining tabs get fresh IDs, no save origin, and
    /// empty selection. Keep active tab, playback and queue unchanged; the
    /// entire import becomes one Undo edit. Limit: 64 tabs and 100,000 tracks.
    /// Session persistence is a separate explicit operation.
    pub fn apply_migration_playlists(
        &self,
        playlists: &[ImportedPlaylist],
    ) -> io::Result<PlaylistCommit> {
        validate_playlists(playlists)?;
        let prepared: Vec<Vec<_>> = playlists
            .iter()
            .map(|tab| tab.tracks.iter().cloned().map(Arc::new).collect())
            .collect();
        let mut state = self.lock();
        Self::ensure_open(&state)?;
        let mut tab_data = BTreeMap::<PlaylistId, Tab>::new();
        let mut next_id = state.next_id;
        let mut allocate = || -> io::Result<u64> {
            let id = next_id;
            next_id = next_id
                .checked_add(1)
                .ok_or_else(|| io::Error::other("identifier space exhausted"))?;
            Ok(id)
        };
        let mut result = PlaylistCommit::default();

        for (input, tracks) in playlists.iter().zip(prepared) {
            if state
                .tabs
                .values()
                .chain(tab_data.values())
                .any(|tab| input.matches_tab(&tab.data))
            {
                result.already_present.push(input.source_index);
                continue;
            }
            if state.tabs.len().saturating_add(tab_data.len()) >= session::MAX_SESSION_TABS {
                return Err(bad("imported playlists exceed the session tab limit"));
            }
            let tab = PlaylistId(allocate()?);
            let mut new = Tab::new(tab, input.name.clone());
            let mut entries = Vec::with_capacity(tracks.len());
            for track in tracks {
                entries.push(Entry {
                    id: EntryId(allocate()?),
                    track,
                });
            }
            new.manual = entries.iter().map(|entry| entry.id).collect();
            new.replace(entries);
            tab_data.insert(tab, new);
            result.added.push(ImportedTab {
                source_index: input.source_index,
                tab,
            });
        }

        if !tab_data.is_empty() {
            state.next_id = next_id;
            state.tabs.extend(tab_data);
            state.remember_created_tabs(result.added.iter().map(|row| row.tab));
            state.changed();
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_plugin_api::{CueRef, TrackRange};

    #[test]
    fn migration_playlist_batch_is_exact_isolated_and_restorable() -> io::Result<()> {
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let mut chapter = ddb_playlist::uri_track("/synthetic/long.mka");
        chapter.key.stream = Some(2);
        chapter.key.range = TrackRange::new(882, Some(4_410))?;
        chapter.sample_rate = Some(44_100);
        chapter
            .tags
            .insert("title".to_owned(), vec!["Synthetic chapter".to_owned()]);
        let mut cue = ddb_playlist::uri_track("/synthetic/image.flac");
        cue.key.range = TrackRange::new(441, Some(2_205))?;
        cue.cue = Some(CueRef {
            sheet_uri: "/synthetic/image.cue".to_owned(),
            number: 2,
            embedded: false,
        });
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![chapter.clone(), cue.clone()],
        })?;
        let snap = player.snapshot();
        let first = snap.tabs[0].entries[0].id;
        let queued = snap.tabs[0].entries[1].id;
        player.apply(Command::Select {
            tab,
            entries: vec![first],
        })?;
        player.apply(Command::PlayEntry(first))?;
        let epoch = player.snapshot().playhead.epoch;
        assert!(player.report_ready(epoch, 44_100, Some(3_528), true));
        assert!(player.report_position(epoch, 77));
        player.enqueue(&[queued])?;

        let planned = [
            ImportedPlaylist {
                source_index: 4,
                name: "First import".to_owned(),
                tracks: vec![chapter.clone(), chapter.clone()],
            },
            ImportedPlaylist {
                source_index: 7,
                name: "Second import".to_owned(),
                tracks: vec![cue.clone()],
            },
        ];
        let before = player.snapshot();
        let events = player.subscribe(2);
        let result = player.apply_migration_playlists(&planned)?;
        let after = player.snapshot();
        assert_eq!(
            result
                .added
                .iter()
                .map(|row| row.source_index)
                .collect::<Vec<_>>(),
            [4, 7]
        );
        assert!(result.already_present.is_empty());
        assert_eq!(after.active, before.active);
        assert_eq!(after.playhead, before.playhead);
        assert_eq!(after.playing, before.playing);
        assert_eq!(after.queue, before.queue);
        assert_eq!(after.tabs[0], before.tabs[0]);
        assert_eq!(
            events.try_recv(),
            Ok(Event::Changed {
                version: after.version
            })
        );
        let mut ids = BTreeSet::from([first, queued]);
        for (added, expected) in result.added.iter().zip(&planned) {
            let tab = after.tabs.iter().find(|tab| tab.id == added.tab).unwrap();
            assert_eq!(tab.title, expected.name);
            assert!(tab.selected.is_empty());
            assert!(expected.matches_tab(tab));
            assert_eq!(player.playlist_path(tab.id), None);
            assert!(player.playlist_dirty(tab.id)?);
            for entry in tab.entries.iter() {
                assert!(ids.insert(entry.id));
            }
        }

        let retried = player.apply_migration_playlists(&planned)?;
        assert!(retried.added.is_empty());
        assert_eq!(retried.already_present, [4, 7]);
        assert_eq!(player.snapshot(), after);
        assert!(events.try_recv().is_err());

        let disk = tempfile::tempdir()?;
        let session = disk.path().join("new-rust/session.json");
        player.save_session(&session)?;
        let restored = Player::load_session(&session)?;
        let snap = restored.snapshot();
        assert_eq!(snap.playhead.status, PlaybackStatus::Stopped);
        assert_eq!(snap.playhead.entry, None);
        assert_eq!(snap.tabs, after.tabs);
        assert_eq!(snap.active, after.active);
        assert_eq!(snap.queue, after.queue);
        assert!(restored.resume_saved(true)?);
        let head = restored.snapshot().playhead;
        assert_eq!(head.entry, Some(first));
        assert_eq!(head.position_frames, 77);
        assert_eq!(head.rate_hz, 44_100);
        Ok(())
    }

    #[test]
    fn invalid_migration_rolls_back_the_batch_and_consumes_no_ids() -> io::Result<()> {
        let player = Player::new();
        let valid = ImportedPlaylist {
            source_index: 1,
            name: "Valid".to_owned(),
            tracks: vec![ddb_playlist::uri_track("/synthetic/list.wav")],
        };
        let mut invalid = valid.clone();
        invalid.source_index = 2;
        invalid.tracks[0].key.range = TrackRange {
            start: 10,
            end: Some(9),
        };
        let before = player.snapshot();
        let initial_id = player.lock().next_id;
        let events = player.subscribe(2);
        assert_eq!(
            player
                .apply_migration_playlists(&[valid.clone(), invalid])
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(player
            .apply_migration_playlists(&[valid.clone(), valid.clone()])
            .is_err());
        assert_eq!(player.snapshot(), before);
        assert_eq!(player.lock().next_id, initial_id);
        assert!(events.try_recv().is_err());

        // There is room for a tab and its track, but not the second tab.
        let near_limit = u64::MAX - 2;
        player.lock().next_id = near_limit;
        let mut other = valid.clone();
        other.source_index = 3;
        other.name = "Another".to_owned();
        assert!(player
            .apply_migration_playlists(&[valid.clone(), other])
            .is_err());
        assert_eq!(player.lock().next_id, near_limit);
        assert_eq!(player.snapshot(), before);
        assert!(events.try_recv().is_err());
        player.lock().next_id = initial_id;

        let imported = player.apply_migration_playlists(&[valid])?;
        assert_eq!(imported.added[0].tab, PlaylistId(initial_id));
        Ok(())
    }
}
