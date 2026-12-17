//! Playlist organization shared by the command line and desktop.
use super::*;
use std::{cmp::Reverse, time::SystemTime};

pub(super) const MAX_RECENT_PLAYLISTS: usize = 24;

/// Missing values sort before real values in ascending order.
pub(super) fn date_order<T: Ord>(
    value: Option<T>,
    direction: SortDirection,
) -> (Option<T>, Option<Reverse<T>>) {
    match direction {
        SortDirection::Ascending => (value, None),
        SortDirection::Descending => (None, value.map(Reverse)),
    }
}

impl State {
    pub(super) fn select_playlist_modes(&mut self, tab: PlaylistId) {
        if !self.per_playlist_modes {
            return;
        }
        let Some(value) = self.tabs.get_mut(&tab) else {
            return;
        };
        let (shuffle, repeat) = *value
            .playback_modes
            .get_or_insert((self.shuffle, self.loop_mode));
        if self.shuffle != shuffle {
            self.shuffle = shuffle;
            self.order.clear();
        }
        self.loop_mode = repeat;
    }

    pub(super) fn remember_playlist_modes(&mut self) {
        if self.per_playlist_modes {
            let id = self
                .playhead
                .entry
                .and_then(|entry| self.entry(entry))
                .map_or(self.active, |(tab, _)| tab);
            if let Some(value) = self.tabs.get_mut(&id) {
                value.playback_modes = Some((self.shuffle, self.loop_mode));
            }
        }
    }

    pub(super) fn note_recent_playlist(&mut self, path: &Path) {
        self.recent_playlists.retain(|recent| recent != path);
        self.recent_playlists.push_front(path.to_owned());
        self.recent_playlists.truncate(MAX_RECENT_PLAYLISTS);
    }
}

impl Player {
    /// Activate an existing playlist without changing its marks or viewport.
    pub fn activate_playlist(&self, tab: PlaylistId) -> io::Result<()> {
        let mut state = self.lock();
        Self::ensure_open(&state)?;
        if !state.tabs.contains_key(&tab) {
            return Err(bad("unknown playlist"));
        }
        if state.active != tab {
            state.active = tab;
            state.changed();
        }
        Ok(())
    }

    pub fn recent_playlist_paths(&self) -> Vec<PathBuf> {
        self.lock().recent_playlists.iter().cloned().collect()
    }

    pub fn per_playlist_playback_modes(&self) -> bool {
        self.lock().per_playlist_modes
    }

    pub fn set_per_playlist_playback_modes(&self, enabled: bool) -> io::Result<()> {
        let mut state = self.lock();
        Self::ensure_open(&state)?;
        if state.per_playlist_modes != enabled {
            state.per_playlist_modes = enabled;
            state.remember_playlist_modes();
            state.changed();
        }
        Ok(())
    }

    /// Scan file modification times outside the Core lock. A changed tab,
    /// lock or row revision invalidates the prepared one-shot edit.
    pub fn sort_playlist_file_mtime(
        &self,
        tab: PlaylistId,
        revision: u64,
        direction: SortDirection,
    ) -> io::Result<bool> {
        let rows = {
            let state = self.lock();
            let value = state.editable(tab)?;
            if value.data.revision != revision || value.sort.is_some() {
                return Err(bad("playlist changed or autosort is active"));
            }
            value.data.entries.clone()
        };
        let mut scans = HashMap::<String, Option<SystemTime>>::new();
        let mut sorted = rows.to_vec();
        sorted.sort_by_cached_key(|row| {
            date_order(
                *scans.entry(row.track.key.uri.clone()).or_insert_with(|| {
                    ddb_vfs::local_path(&row.track.key.uri)
                        .ok()
                        .and_then(|path| {
                            ddb_vfs::local_metadata(&path)
                                .ok()
                                .and_then(|meta| meta.modified().ok())
                        })
                }),
                direction,
            )
        });
        let mut state = self.lock();
        let before = state.editable(tab)?.clone();
        if before.sort.is_some()
            || before.data.revision != revision
            || !Arc::ptr_eq(&before.data.entries, &rows)
        {
            return Err(bad("playlist changed while measuring file timestamps"));
        }
        if sorted
            .iter()
            .zip(rows.iter())
            .all(|(new, old)| new.id == old.id)
        {
            return Ok(false);
        }
        state
            .tabs
            .get_mut(&tab)
            .ok_or_else(|| bad("unknown playlist"))?
            .replace(sorted);
        state.remember([(tab, before)]);
        state.changed();
        Ok(true)
    }
}
