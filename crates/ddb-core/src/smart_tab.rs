//! Core state for read-only views of indexed Smart Playlist results.
use super::*;
use crate::smart_playlist::Definition;
use std::collections::{HashMap, HashSet};

pub(super) const MAX_SMART_TABS: usize = 64;
pub(super) const MAX_SMART_ROWS: usize = 10_000;

#[derive(Clone)]
pub(super) struct SmartTab {
    pub(super) definition: Definition,
    index_revision: Option<u64>,
    held: Option<EntryId>,
}

impl SmartTab {
    pub(super) fn new(definition: Definition) -> Self {
        Self {
            definition,
            index_revision: None,
            held: None,
        }
    }
}

impl Player {
    /// Make a named read-only playlist. Its regular playlist ID remains stable
    /// across session saves; identical titles do not identify the same tab.
    pub fn create_smart_tab(&self, definition: Definition) -> io::Result<PlaylistId> {
        let mut state = self.lock();
        state.check_smart_edit()?;
        if state
            .tabs
            .values()
            .filter(|tab| tab.smart.is_some())
            .count()
            == MAX_SMART_TABS
        {
            return Err(bad("too many smart playlists"));
        }
        let id = PlaylistId(state.id()?);
        let mut tab = Tab::new(id, definition.name().to_owned());
        tab.smart = Some(SmartTab::new(definition));
        state.tabs.insert(id, tab);
        state.active = id;
        if state.playing.is_none() {
            state.order.clear();
        }
        state.changed();
        Ok(id)
    }

    pub fn smart_definition(&self, id: PlaylistId) -> Option<Definition> {
        self.lock()
            .tabs
            .get(&id)?
            .smart
            .as_ref()
            .map(|smart| smart.definition.clone())
    }

    /// Convert the current result snapshot into an ordinary editable tab.
    /// This is explicit and not part of playlist Undo; it keeps row IDs.
    pub fn convert_smart_tab(&self, id: PlaylistId) -> io::Result<()> {
        let mut state = self.lock();
        state.check_smart_edit()?;
        let tab = state
            .tabs
            .get_mut(&id)
            .ok_or_else(|| bad("unknown playlist"))?;
        if tab.smart.take().is_some() {
            tab.data.revision = tab.data.revision.wrapping_add(1);
            state.changed();
        }
        Ok(())
    }

    /// Apply ordered, already-filtered rows from one index lifetime. The caller
    /// evaluates the tab's immutable definition on the index, not on guessed
    /// metadata. Older revisions are ignored; the same revision can be reapplied
    /// to release the temporary hold after playback has moved. A held row only
    /// augments the 10,000-row result limit; this method never stops, seeks, or
    /// deletes media. Call on a control thread, not the audio callback.
    pub fn refresh_smart_tab(
        &self,
        id: PlaylistId,
        index_revision: u64,
        matches: &[Arc<Track>],
    ) -> io::Result<bool> {
        if matches.len() > MAX_SMART_ROWS {
            return Err(bad("too many smart playlist results"));
        }
        let mut state = self.lock();
        state.check_smart_edit()?;
        let changed = state.refresh_smart(id, index_revision, matches)?;
        if changed {
            state.changed();
        }
        Ok(changed)
    }
}

impl State {
    fn check_smart_edit(&self) -> io::Result<()> {
        if self.closed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "player has shut down",
            ));
        }
        Ok(())
    }

    fn refresh_smart(
        &mut self,
        id: PlaylistId,
        index_revision: u64,
        matches: &[Arc<Track>],
    ) -> io::Result<bool> {
        let tab = self.tabs.get(&id).ok_or_else(|| bad("unknown playlist"))?;
        let smart = tab
            .smart
            .as_ref()
            .ok_or_else(|| bad("not a smart playlist"))?;
        let current = self
            .playhead
            .entry
            .or_else(|| self.resume.map(|saved| saved.entry));
        if let Some(previous) = smart.index_revision {
            if previous > index_revision {
                return Ok(false);
            }
            if previous == index_revision {
                let Some(held) = smart.held.filter(|held| Some(*held) != current) else {
                    return Ok(false);
                };
                let rows = tab
                    .data
                    .entries
                    .iter()
                    .filter(|row| row.id != held)
                    .cloned()
                    .collect();
                return self.commit_smart_rows(id, index_revision, None, rows, self.next_id);
            }
        }
        if matches.iter().any(|row| {
            row.key.uri.is_empty()
                || row
                    .key
                    .range
                    .end
                    .is_some_and(|end| end < row.key.range.start)
        }) {
            return Err(bad("invalid smart playlist track"));
        }

        let old = tab.data.entries.clone();
        let old_by_key: HashMap<_, _> = old.iter().map(|row| (&row.track.key, row.id)).collect();
        let mut seen = HashSet::new();
        let mut next_id = self.next_id;
        let mut rows = Vec::with_capacity(matches.len() + 1);
        for track in matches {
            if !seen.insert(&track.key) {
                continue;
            }
            let entry = match old_by_key.get(&track.key) {
                Some(id) => *id,
                None => {
                    let id = next_id;
                    next_id = next_id
                        .checked_add(1)
                        .ok_or_else(|| io::Error::other("identifier space exhausted"))?;
                    EntryId(id)
                }
            };
            rows.push(Entry {
                id: entry,
                track: track.clone(),
            });
        }

        // Keep the exact active occurrence if it falls out of the query. Use
        // the old position as a continuity hint without sorting new results.
        let held = old.iter().enumerate().find_map(|(index, row)| {
            (Some(row.id) == current && !seen.contains(&row.track.key)).then_some((index, row))
        });
        if let Some((index, row)) = held {
            rows.insert(index.min(rows.len()), row.clone());
        }

        self.commit_smart_rows(
            id,
            index_revision,
            held.map(|(_, row)| row.id),
            rows,
            next_id,
        )
    }

    fn commit_smart_rows(
        &mut self,
        id: PlaylistId,
        index_revision: u64,
        held: Option<EntryId>,
        rows: Vec<Entry>,
        next_id: u64,
    ) -> io::Result<bool> {
        let tab = self
            .tabs
            .get_mut(&id)
            .ok_or_else(|| bad("unknown playlist"))?;
        let smart = tab
            .smart
            .as_mut()
            .ok_or_else(|| bad("not a smart playlist"))?;
        smart.index_revision = Some(index_revision);
        smart.held = held;
        let old = tab.data.entries.as_ref();
        if old == rows.as_slice() {
            return Ok(false);
        }
        self.next_id = next_id;
        let surviving: HashSet<_> = rows.iter().map(|row| row.id).collect();
        let removed: HashSet<_> = old
            .iter()
            .map(|row| row.id)
            .filter(|id| !surviving.contains(id))
            .collect();
        // Manual order only becomes editable after an explicit conversion.
        tab.manual = rows.iter().map(|entry| entry.id).collect();
        tab.replace(rows);
        if !removed.is_empty() {
            self.queue.retain(|id| !removed.contains(id));
            self.queue_return = self.queue_return.filter(|id| !removed.contains(id));
        }
        self.order.clear();
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jazz(name: &str) -> Arc<Track> {
        let mut track = ddb_playlist::uri_track(name);
        track.tags.insert("genre".into(), vec!["Jazz".into()]);
        Arc::new(track)
    }

    fn def(name: &str) -> Definition {
        Definition::new(name, "genre HAS \"jazz\"").unwrap()
    }

    fn rows(player: &Player, tab: PlaylistId) -> TabSnapshot {
        player
            .snapshot()
            .tabs
            .iter()
            .find(|row| row.id == tab)
            .unwrap()
            .clone()
    }

    #[test]
    fn updates_track_keys_without_losing_the_live_row_or_surviving_queue() -> io::Result<()> {
        let player = Player::new();
        let smart = player.create_smart_tab(def("Jazz"))?;
        let a = jazz("a.flac");
        let b = jazz("b.flac");
        let c = jazz("c.flac");
        let d = jazz("d.flac");
        let query = player.smart_definition(smart).unwrap();
        assert!([&a, &b, &c]
            .iter()
            .all(|track| query.query().matches(track, None)));
        assert!(player.refresh_smart_tab(smart, 10, &[a.clone(), b.clone(), c.clone()])?);
        let first = rows(&player, smart);
        let [a_id, b_id, c_id]: [EntryId; 3] = first
            .entries
            .iter()
            .map(|row| row.id)
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        player.apply(Command::PlayEntry(b_id))?;
        player.apply(Command::Select {
            tab: smart,
            entries: vec![a_id, b_id, c_id],
        })?;
        player.enqueue(&[c_id, b_id, a_id])?;
        let epoch = player.snapshot().playhead.epoch;
        assert!(player.report_ready(epoch, 44_100, Some(1_000_000), true));
        assert!(player.report_position(epoch, 44_123));
        let playing = player.snapshot();

        let mut renamed = a.as_ref().clone();
        renamed.tags.insert("title".into(), vec!["Updated".into()]);
        let renamed = Arc::new(renamed);
        assert!(player.refresh_smart_tab(smart, 11, &[d.clone(), renamed.clone(), a.clone()])?);
        let projected = rows(&player, smart);
        let d_id = projected.entries[0].id;
        assert_eq!(
            projected
                .entries
                .iter()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            [d_id, b_id, a_id]
        );
        assert_eq!(projected.entries[2].track, renamed);
        assert_eq!(projected.selected.as_ref(), &[a_id, b_id]);
        assert_eq!(player.snapshot().queue.as_ref(), &[b_id, a_id]);
        assert_eq!(player.snapshot().playhead, playing.playhead);
        assert_eq!(player.snapshot().playing, playing.playing);
        assert!(!player.refresh_smart_tab(smart, 10, &[a.clone(), b, c])?);
        assert!(!player.refresh_smart_tab(smart, 11, &[])?);
        let same = player.snapshot();
        let broken = jazz("");
        assert!(player.refresh_smart_tab(smart, 12, &[broken]).is_err());
        assert_eq!(player.snapshot(), same);

        player.apply(Command::Stop)?;
        // A same-revision call can release only the hold, not replace the view.
        assert!(player.refresh_smart_tab(smart, 11, &[])?);
        let next = rows(&player, smart);
        assert_eq!(
            next.entries.iter().map(|row| row.id).collect::<Vec<_>>(),
            [d_id, a_id]
        );
        assert_eq!(next.selected.as_ref(), &[a_id]);
        assert_eq!(player.snapshot().queue.as_ref(), &[a_id]);
        assert!(player.snapshot().playhead.entry.is_none());
        Ok(())
    }

    #[test]
    fn dynamic_tabs_require_conversion_before_manual_edits_or_file_binding() -> io::Result<()> {
        let player = Player::new();
        let normal = player.snapshot().active.unwrap();
        let smart = player.create_smart_tab(def("Jazz"))?;
        let track = jazz("local.flac");
        assert!(player.refresh_smart_tab(smart, 1, std::slice::from_ref(&track))?);
        let entry = rows(&player, smart).entries[0].id;
        let old = player.snapshot();
        for command in [
            Command::Insert {
                tab: smart,
                at: None,
                tracks: vec![track.as_ref().clone()],
            },
            Command::Replace {
                tab: smart,
                tracks: Vec::new(),
            },
            Command::Move {
                src: smart,
                dst: normal,
                entries: vec![entry],
                before: None,
            },
            Command::SortPlaylist {
                tab: smart,
                sort: PlaylistSort::OriginalOrder,
            },
        ] {
            assert!(player.apply(command).is_err());
            assert_eq!(player.snapshot(), old);
        }
        assert!(player.remove_entries(smart, &[entry]).is_err());
        assert!(player.rename_tab(smart, "Other".into()).is_err());
        assert!(player.set_playlist_rules(smart, false, true).is_err());
        assert!(!player.playlist_dirty(smart)?);
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("no-write.json");
        assert!(player
            .save_playlist(smart, Some(&path), false, false)
            .is_err());
        assert!(!path.exists());
        player.copy_entries(smart, normal, &[entry], None)?;
        assert_ne!(rows(&player, normal).entries[0].id, entry);

        player.apply(Command::PlayEntry(entry))?;
        assert!(player.close_tab(smart, true).is_err());
        let live = player.snapshot().playhead;
        player.convert_smart_tab(smart)?;
        assert!(player.smart_definition(smart).is_none());
        assert!(player.refresh_smart_tab(smart, 2, &[]).is_err());
        player.rename_tab(smart, "Static copy".into())?;
        assert_eq!(rows(&player, smart).entries[0].id, entry);
        assert_eq!(player.snapshot().playhead, live);
        assert!(player.playlist_dirty(smart)?);
        Ok(())
    }

    #[test]
    fn names_queries_ids_and_cached_membership_survive_session_reload() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("session.json");
        let player = Player::new();
        let jazz_set = def("Same title");
        let rated = Definition::new("Same title", "rating >= 4")?;
        let jazz_id = player.create_smart_tab(jazz_set.clone())?;
        let rated_id = player.create_smart_tab(rated.clone())?;
        assert_ne!(jazz_id, rated_id);
        let a = jazz("keep.flac");
        assert!(player.refresh_smart_tab(jazz_id, 900, std::slice::from_ref(&a))?);
        let entry = rows(&player, jazz_id).entries[0].id;
        player.apply(Command::Select {
            tab: jazz_id,
            entries: vec![entry],
        })?;
        player.enqueue(&[entry])?;
        player.save_session(&path)?;
        let reopened = Player::load_session(&path)?;
        assert!(reopened.snapshot().playhead.entry.is_none());
        assert_eq!(reopened.smart_definition(jazz_id), Some(jazz_set));
        assert_eq!(reopened.smart_definition(rated_id), Some(rated));
        assert_eq!(rows(&reopened, jazz_id).selected.as_ref(), &[entry]);
        assert_eq!(reopened.snapshot().queue.as_ref(), &[entry]);

        // A new index lifetime can start at a lower revision after restart.
        let next = jazz("next.flac");
        assert!(reopened.refresh_smart_tab(jazz_id, 1, &[next, a])?);
        assert_eq!(rows(&reopened, jazz_id).entries[1].id, entry);

        let bytes = std::fs::read(&path)?;
        let mut document: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        let tabs = document["tabs"].as_array_mut().unwrap();
        assert!(tabs[0].get("smart").is_none());
        tabs.iter_mut()
            .find(|tab| tab["id"].as_u64() == Some(jazz_id.0))
            .unwrap()["smart"]["expression"] = serde_json::json!("invalid unsupported query");
        let changed = serde_json::to_vec(&document).map_err(io::Error::other)?;
        std::fs::write(&path, &changed)?;
        assert!(Player::load_session(&path).is_err());
        assert_eq!(std::fs::read(&path)?, changed);
        Ok(())
    }
}
