//! Core state for read-only views of indexed Smart Playlist results.
use super::*;
use crate::smart_playlist::Definition;
use std::collections::{HashMap, HashSet};

pub(super) const MAX_SMART_TABS: usize = 64;
pub(super) const MAX_SMART_ROWS: usize = 10_000;

/// Identifies one validated definition on one live player. Compare or clone it
/// for async dispatch; a newly loaded session issues fresh tokens.
#[derive(Clone, Debug)]
pub struct SmartTabToken {
    tab: PlaylistId,
    generation: Arc<()>,
}

impl SmartTabToken {
    pub fn tab(&self) -> PlaylistId {
        self.tab
    }
}

impl PartialEq for SmartTabToken {
    fn eq(&self, other: &Self) -> bool {
        self.tab == other.tab && Arc::ptr_eq(&self.generation, &other.generation)
    }
}

impl Eq for SmartTabToken {}

/// An immutable copy of the definition to evaluate off the core lock.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SmartTabSnapshot {
    pub token: SmartTabToken,
    pub definition: Definition,
}

#[derive(Clone)]
pub(super) struct SmartTab {
    pub(super) definition: Definition,
    generation: Arc<()>,
    index_revision: Option<u64>,
    needs_refresh: bool,
    held: Option<EntryId>,
}

impl SmartTab {
    pub(super) fn new(definition: Definition) -> Self {
        Self {
            definition,
            generation: Arc::new(()),
            index_revision: None,
            needs_refresh: true,
            held: None,
        }
    }

    fn token(&self, tab: PlaylistId) -> SmartTabToken {
        SmartTabToken {
            tab,
            generation: self.generation.clone(),
        }
    }

    fn snapshot(&self, tab: PlaylistId) -> SmartTabSnapshot {
        SmartTabSnapshot {
            token: self.token(tab),
            definition: self.definition.clone(),
        }
    }

    fn accepts(&self, token: &SmartTabToken) -> bool {
        Arc::ptr_eq(&self.generation, &token.generation)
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

    /// Enumerate live definitions and their matching tokens without I/O.
    pub fn smart_tabs(&self) -> Vec<SmartTabSnapshot> {
        self.lock()
            .tabs
            .iter()
            .filter_map(|(&id, tab)| Some(tab.smart.as_ref()?.snapshot(id)))
            .collect()
    }

    pub fn smart_tab(&self, id: PlaylistId) -> Option<SmartTabSnapshot> {
        Some(self.lock().tabs.get(&id)?.smart.as_ref()?.snapshot(id))
    }

    pub fn smart_definition(&self, id: PlaylistId) -> Option<Definition> {
        self.smart_tab(id).map(|tab| tab.definition)
    }

    /// Change a definition in place without replacing the tab or rows. The
    /// previous projection stays visible until results for the new token arrive.
    /// An outdated editor cannot overwrite a newer definition.
    pub fn edit_smart_tab(
        &self,
        expected: &SmartTabToken,
        definition: Definition,
    ) -> io::Result<SmartTabToken> {
        let mut state = self.lock();
        state.check_smart_edit()?;
        let tab = state
            .tabs
            .get_mut(&expected.tab)
            .ok_or_else(|| bad("unknown playlist"))?;
        let smart = tab
            .smart
            .as_mut()
            .ok_or_else(|| bad("not a smart playlist"))?;
        if !smart.accepts(expected) {
            return Err(bad("smart playlist definition changed while editing"));
        }
        if smart.definition == definition {
            return Ok(expected.clone());
        }
        tab.data.title = definition.name().to_owned();
        tab.data.revision = tab.data.revision.wrapping_add(1);
        smart.definition = definition;
        smart.generation = Arc::new(());
        smart.needs_refresh = true;
        let updated = smart.token(expected.tab);
        state.changed();
        Ok(updated)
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

    /// Apply rows evaluated against the exact definition carried with the token.
    /// Tokens from older definitions, removed tabs or other players are ignored.
    /// Within one index lifetime, older revisions are ignored. The same revision
    /// can populate an edited definition or, once applied, release a held row
    /// after playback moves. A held row augments the 10,000-result limit. This
    /// never stops, seeks, or deletes media. Call outside the audio callback.
    pub fn refresh_smart_tab(
        &self,
        token: &SmartTabToken,
        index_revision: u64,
        matches: &[Arc<Track>],
    ) -> io::Result<bool> {
        let mut state = self.lock();
        state.check_smart_edit()?;
        let changed = state.refresh_smart(token, index_revision, matches, false)?;
        if changed {
            state.changed();
        }
        Ok(changed)
    }

    /// Statistics-based definitions must accept a re-ranked result even
    /// when the immutable library index itself has not changed.
    pub fn refresh_autoplaylist_tab(
        &self,
        token: &SmartTabToken,
        index_revision: u64,
        matches: &[Arc<Track>],
    ) -> io::Result<bool> {
        let mut state = self.lock();
        state.check_smart_edit()?;
        let autoplaylist = state
            .tabs
            .get(&token.tab)
            .and_then(|tab| tab.smart.as_ref())
            .is_some_and(|smart| {
                smart.accepts(token) && smart.definition.query().autoplaylist().is_some()
            });
        if !autoplaylist {
            return Ok(false);
        }
        let changed = state.refresh_smart(token, index_revision, matches, true)?;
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
        token: &SmartTabToken,
        index_revision: u64,
        matches: &[Arc<Track>],
        rerank: bool,
    ) -> io::Result<bool> {
        let id = token.tab;
        let Some(tab) = self.tabs.get(&id) else {
            return Ok(false);
        };
        let Some(smart) = tab.smart.as_ref().filter(|smart| smart.accepts(token)) else {
            return Ok(false);
        };
        if matches.len() > MAX_SMART_ROWS {
            return Err(bad("too many smart playlist results"));
        }
        let current = self
            .playhead
            .entry
            .or_else(|| self.resume.map(|saved| saved.entry));
        if let Some(previous) = smart.index_revision {
            if previous > index_revision {
                return Ok(false);
            }
            if previous == index_revision && !smart.needs_refresh && !rerank {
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
        smart.needs_refresh = false;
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
        self.order_dirty = true;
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
        let query = player.smart_tab(smart).unwrap();
        let token = query.token;
        assert!([&a, &b, &c]
            .iter()
            .all(|track| query.definition.query().matches(track, None)));
        assert!(player.refresh_smart_tab(&token, 10, &[a.clone(), b.clone(), c.clone()])?);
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
        assert!(player.refresh_smart_tab(&token, 11, &[d.clone(), renamed.clone(), a.clone()])?);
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
        assert_eq!(projected.selected.as_ref(), &[b_id, a_id]);
        assert_eq!(player.snapshot().queue.as_ref(), &[b_id, a_id]);
        assert_eq!(player.snapshot().playhead, playing.playhead);
        assert_eq!(player.snapshot().playing, playing.playing);
        assert!(!player.refresh_smart_tab(&token, 10, &[a.clone(), b, c])?);
        assert!(!player.refresh_smart_tab(&token, 11, &[])?);
        let same = player.snapshot();
        let broken = jazz("");
        assert!(player.refresh_smart_tab(&token, 12, &[broken]).is_err());
        assert_eq!(player.snapshot(), same);

        player.apply(Command::Stop)?;
        // A same-revision call can release only the hold, not replace the view.
        assert!(player.refresh_smart_tab(&token, 11, &[])?);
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
    fn original_positions_start_at_explicit_conversion_not_dynamic_query() -> io::Result<()> {
        let player = Player::new();
        let tab = player.create_smart_tab(def("Jazz"))?;
        let token = player.smart_tab(tab).unwrap().token;
        let matches = [jazz("first.flac"), jazz("second.flac")];
        assert!(player.refresh_smart_tab(&token, 1, &matches)?);
        let dynamic = rows(&player, tab);
        assert!(player.original_order(&dynamic).is_none());
        player.convert_smart_tab(tab)?;
        assert!(player.original_order(&dynamic).is_none());
        let ordinary = rows(&player, tab);
        let baseline = player.original_order(&ordinary).unwrap();
        assert!(baseline.matches(&ordinary));
        assert_eq!(baseline.position(ordinary.entries[0].id), Some(1));
        assert_eq!(baseline.position(ordinary.entries[1].id), Some(2));
        Ok(())
    }

    #[test]
    fn dynamic_tabs_require_conversion_before_manual_edits_or_file_binding() -> io::Result<()> {
        let player = Player::new();
        let normal = player.snapshot().active.unwrap();
        let smart = player.create_smart_tab(def("Jazz"))?;
        let token = player.smart_tab(smart).unwrap().token;
        let track = jazz("local.flac");
        assert!(player.refresh_smart_tab(&token, 1, std::slice::from_ref(&track))?);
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
            Command::ClearPlaylist {
                tab: smart,
                revision: rows(&player, smart).revision,
            },
            Command::EditPlaylistSelection {
                tab: smart,
                revision: rows(&player, smart).revision,
                marked: vec![entry],
                disposition: PlaylistSelectionDisposition::RemoveMarked,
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
        assert!(!player.refresh_smart_tab(&token, 2, &[])?);
        player.rename_tab(smart, "Static copy".into())?;
        assert_eq!(rows(&player, smart).entries[0].id, entry);
        assert_eq!(player.snapshot().playhead, live);
        assert!(player.playlist_dirty(smart)?);
        Ok(())
    }

    #[test]
    fn edits_reject_stale_generations_and_reconcile_at_the_same_index_revision() -> io::Result<()> {
        let player = Player::new();
        let first = def("Mix");
        let tab = player.create_smart_tab(first.clone())?;
        let other = player.create_smart_tab(first.clone())?;
        let definitions = player.smart_tabs();
        assert_eq!(definitions.len(), 2);
        assert_eq!(
            definitions
                .iter()
                .map(|value| value.token.tab())
                .collect::<Vec<_>>(),
            [tab, other]
        );
        let old = &definitions[0];
        assert_eq!(old.definition, definitions[1].definition);
        assert_ne!(old.token, definitions[1].token);

        let genres = |name, values: &[&str]| {
            let mut track = ddb_playlist::uri_track(name);
            track.tags.insert(
                "genre".to_owned(),
                values.iter().map(|s| s.to_string()).collect(),
            );
            Arc::new(track)
        };
        let shared = genres("shared.flac", &["Jazz", "Blues"]);
        let live = genres("live.flac", &["Jazz"]);
        let newcomer = genres("different.flac", &["Blues"]);
        let indexed = [shared.clone(), live.clone(), newcomer.clone()];
        let matches = |definition: &Definition| {
            indexed
                .iter()
                .filter(|track| definition.query().matches(track, None))
                .cloned()
                .collect::<Vec<_>>()
        };
        assert!(player.refresh_smart_tab(&old.token, 40, &matches(&old.definition))?);
        let old_rows = rows(&player, tab);
        let shared_id = old_rows.entries[0].id;
        let live_id = old_rows.entries[1].id;
        player.apply(Command::PlayEntry(live_id))?;
        player.apply(Command::Select {
            tab,
            entries: vec![shared_id, live_id],
        })?;
        player.enqueue(&[live_id, shared_id])?;
        let playing = player.snapshot();
        assert_eq!(player.edit_smart_tab(&old.token, first.clone())?, old.token);
        assert_eq!(player.snapshot(), playing);

        let blues = Definition::new("Blue Mix", "genre HAS \"Blues\"")?;
        let current_token = player.edit_smart_tab(&old.token, blues.clone())?;
        let changed = player.snapshot();
        assert_eq!(current_token.tab(), tab);
        assert_ne!(current_token, old.token);
        assert_eq!(player.smart_tab(tab).unwrap().definition, blues);
        assert_eq!(rows(&player, tab).title, "Blue Mix");
        assert_eq!(rows(&player, tab).entries, old_rows.entries);
        assert_eq!(changed.playhead, playing.playhead);
        assert_eq!(changed.playing, playing.playing);
        assert_eq!(changed.active, playing.active);
        assert_eq!(changed.queue, playing.queue);

        // Old work cannot install membership or advance the index floor, even
        // when its index revision equals or is higher than the accepted one.
        assert!(player.edit_smart_tab(&old.token, first.clone()).is_err());
        assert!(!player.refresh_smart_tab(&old.token, 40, &matches(&first))?);
        assert!(!player.refresh_smart_tab(&old.token, 400, &matches(&first))?);
        assert!(!player.refresh_smart_tab(&current_token, 39, &matches(&blues))?);
        assert_eq!(player.snapshot(), changed);

        assert!(player.refresh_smart_tab(&current_token, 40, &matches(&blues))?);
        let projected = rows(&player, tab);
        assert_eq!(
            projected
                .entries
                .iter()
                .map(|row| row.track.key.uri.as_str())
                .collect::<Vec<_>>(),
            ["shared.flac", "live.flac", "different.flac"]
        );
        assert_eq!(projected.entries[0].id, shared_id);
        assert_eq!(projected.entries[1].id, live_id);
        assert_eq!(projected.selected.as_ref(), &[shared_id, live_id]);
        assert_eq!(player.snapshot().playhead, playing.playhead);
        assert_eq!(player.snapshot().queue, playing.queue);
        assert!(!player.refresh_smart_tab(&current_token, 40, &[])?);

        player.apply(Command::Stop)?;
        assert!(!player.refresh_smart_tab(&old.token, 40, &[])?);
        assert!(player.refresh_smart_tab(&current_token, 40, &matches(&blues))?);
        let after_stop = rows(&player, tab);
        assert_eq!(after_stop.entries[0].id, shared_id);
        assert_eq!(after_stop.selected.as_ref(), &[shared_id]);
        assert_eq!(player.snapshot().queue.as_ref(), &[shared_id]);

        let same_again = player.edit_smart_tab(&current_token, first.clone())?;
        assert_ne!(same_again, old.token);
        assert!(!player.refresh_smart_tab(&old.token, 40, &matches(&first))?);
        assert!(player.refresh_smart_tab(&same_again, 40, &matches(&first))?);
        assert_eq!(rows(&player, tab).entries[0].id, shared_id);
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
        let token = player.smart_tab(jazz_id).unwrap().token;
        assert!(player.refresh_smart_tab(&token, 900, std::slice::from_ref(&a))?);
        let entry = rows(&player, jazz_id).entries[0].id;
        player.apply(Command::Select {
            tab: jazz_id,
            entries: vec![entry],
        })?;
        player.enqueue(&[entry])?;
        let renamed = Definition::new("Renamed jazz", "GENRE HAS \"jazz\"")?;
        let committed = player.edit_smart_tab(&token, renamed.clone())?;
        player.save_session(&path)?;
        let reopened = Player::load_session(&path)?;
        assert!(reopened.snapshot().playhead.entry.is_none());
        let restored = reopened.smart_tab(jazz_id).unwrap();
        assert_eq!(restored.definition, renamed);
        assert_eq!(restored.token.tab(), jazz_id);
        assert_ne!(restored.token, committed);
        assert_eq!(reopened.smart_definition(rated_id), Some(rated));
        assert!(!reopened.refresh_smart_tab(&committed, 999, &[])?);
        assert_eq!(rows(&reopened, jazz_id).selected.as_ref(), &[entry]);
        assert_eq!(reopened.snapshot().queue.as_ref(), &[entry]);

        // A new index lifetime can start at a lower revision after restart.
        let next = jazz("next.flac");
        assert!(reopened.refresh_smart_tab(&restored.token, 1, &[next, a])?);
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
