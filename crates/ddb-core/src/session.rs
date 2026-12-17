use super::*;
use crate::smart_playlist::Definition;
use ddb_plugin_api::{PlaylistFormat, TrackRange};
use serde::{Deserialize, Serialize};
use smart_tab::{MAX_SMART_ROWS, MAX_SMART_TABS};
use std::collections::HashSet;
use std::{
    fs,
    io::{Read, Write},
    time::{Duration, SystemTime},
};

#[path = "session/close_checkpoint.rs"]
mod close_checkpoint;
use close_checkpoint::SessionCapture;
pub use close_checkpoint::{SessionCheckpointStale, SessionExitReview};

#[cfg(target_os = "linux")]
#[path = "session/guarded_slot.rs"]
mod guarded_slot;
#[cfg(target_os = "linux")]
pub use guarded_slot::{ExistingSessionSlot, FreshSessionSlot};

pub(super) const MAX_SESSION_TABS: usize = 10_000;
const SESSION_LIMIT: u64 = 256 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Key {
    uri: String,
    stream: Option<u32>,
    start: u64,
    end: Option<u64>,
}

impl From<&TrackKey> for Key {
    fn from(key: &TrackKey) -> Self {
        Self {
            uri: key.uri.clone(),
            stream: key.stream,
            start: key.range.start,
            end: key.range.end,
        }
    }
}
impl TryFrom<Key> for TrackKey {
    type Error = io::Error;
    fn try_from(key: Key) -> io::Result<Self> {
        Ok(Self {
            uri: key.uri,
            stream: key.stream,
            range: TrackRange::new(key.start, key.end)?,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct SaveOrigin {
    path: PathBuf,
    entries: Vec<Key>,
    #[serde(default)]
    tags_dirty: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_version: Option<ddb_playlist::PlaylistFileVersion>,
}
#[derive(Serialize, Deserialize)]
struct SaveViewport {
    anchor: u64,
    row_offset_per_mille: u16,
}
#[derive(Serialize, Deserialize)]
struct SaveTab {
    id: u64,
    name: String,
    ids: Vec<u64>,
    tracks: serde_json::Value,
    selected: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    viewport: Option<SaveViewport>,
    manual: Vec<u64>,
    origin: Option<SaveOrigin>,
    locked: bool,
    duplicate_filter: bool,
    sort: Option<(String, bool)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    playback_modes: Option<(u8, u8)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    smart: Option<Definition>,
}
#[derive(Serialize, Deserialize)]
struct PlaybackHint {
    rate_hz: u32,
    length_frames: Option<u64>,
    paused: bool,
}

#[derive(Serialize, Deserialize)]
struct Session {
    version: u32,
    tabs: Vec<SaveTab>,
    active: u64,
    queue: Vec<u64>,
    current: Option<(u64, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current_playback: Option<PlaybackHint>,
    gain: f64,
    shuffle: u8,
    repeat: u8,
    all_tabs: bool,
    #[serde(default)]
    per_playlist_modes: bool,
    #[serde(default)]
    recent_playlists: Vec<PathBuf>,
    history: Vec<(u64, u64, serde_json::Value)>,
}

fn decode_shuffle(value: u8) -> ShuffleMode {
    match value {
        1 => ShuffleMode::Tracks,
        2 => ShuffleMode::Albums,
        3 => ShuffleMode::Folders,
        4 => ShuffleMode::RandomTracks,
        5 => ShuffleMode::AllPlaylists,
        _ => ShuffleMode::None,
    }
}

fn decode_repeat(value: u8) -> LoopMode {
    match value {
        1 => LoopMode::Track,
        2 => LoopMode::Album,
        3 => LoopMode::Playlist,
        _ => LoopMode::None,
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RecoverySessionBase {
    identity: Option<(u64, u64, u64, i64, i64, i64, i64)>,
}

#[cfg(target_os = "linux")]
impl RecoverySessionBase {
    pub fn observe(original: &Path) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let identity = match fs::symlink_metadata(original) {
            Ok(meta) if meta.is_file() => Some((
                meta.dev(),
                meta.ino(),
                meta.size(),
                meta.mtime(),
                meta.mtime_nsec(),
                meta.ctime(),
                meta.ctime_nsec(),
            )),
            Ok(_) => {
                return Err(bad(
                    "a recovery checkpoint requires an ordinary session file",
                ))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        Ok(Self { identity })
    }
}

#[cfg(target_os = "linux")]
#[derive(Serialize, Deserialize)]
struct RecoveryEnvelope {
    base: RecoverySessionBase,
    session: Session,
}

#[cfg(target_os = "linux")]
fn recovery_path(original: &Path) -> PathBuf {
    original.with_file_name("session.recovery.json")
}

fn pack_tracks(tracks: &[Track]) -> io::Result<serde_json::Value> {
    serde_json::from_slice(&ddb_playlist::Format::Json.export(tracks, "", false)?)
        .map_err(io::Error::other)
}

fn unpack_tracks(value: &serde_json::Value) -> io::Result<Vec<Track>> {
    ddb_playlist::Format::Json.import(&serde_json::to_vec(value).map_err(io::Error::other)?, "")
}

impl Player {
    /// Save a rolling recovery point off-thread without consuming the exact
    /// authoritative session slot reserved for final Save/Quit.
    #[cfg(target_os = "linux")]
    pub fn save_session_recovery(
        &self,
        original: &Path,
        base: &RecoverySessionBase,
    ) -> io::Result<()> {
        let check_base = || {
            if RecoverySessionBase::observe(original)? != *base {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "the original session changed",
                ));
            }
            Ok(())
        };
        check_base()?;
        let envelope = RecoveryEnvelope {
            base: base.clone(),
            session: self.session_checkpoint()?,
        };
        write_atomic_checked(
            &recovery_path(original),
            |file| stream_session_json(file, &envelope, SESSION_LIMIT),
            || {
                check_base()?;
                self.try_admit_session_write()
            },
            drop,
        )
    }

    /// Recover only if the authoritative file still has the exact original
    /// identity captured before the checkpoint. Any clean save wins.
    #[cfg(target_os = "linux")]
    pub fn load_session_recovery(original: &Path) -> io::Result<Option<Self>> {
        let base = RecoverySessionBase::observe(original)?;
        let path = recovery_path(original);
        let input = match ddb_vfs::GuardedLocalFile::read(&path, SESSION_LIMIT) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let saved: RecoveryEnvelope = serde_json::from_slice(input.bytes())?;
        if saved.base != base || RecoverySessionBase::observe(original)? != base {
            return Ok(None);
        }
        Self::restore_session(saved.session).map(Some)
    }

    pub fn save_session(&self, path: &Path) -> io::Result<()> {
        let session = self.session_checkpoint()?;
        write_atomic_checked(
            path,
            |file| stream_session_json(file, &session, SESSION_LIMIT),
            || self.try_admit_session_write(),
            drop,
        )
    }

    /// Save the existing file authorized at load, not a freshly resolved
    /// destination. Refuses changed, missing or relinked paths without
    /// establishing new authority. This is one final checkpoint, not a
    /// reusable binding or a filesystem compare-and-swap.
    #[cfg(target_os = "linux")]
    pub fn save_existing_session_guarded(&self, slot: &ExistingSessionSlot) -> io::Result<()> {
        slot.verify()?;
        let session = self.session_checkpoint()?;
        slot.replace_checked(
            |file| stream_session_json(file, &session, SESSION_LIMIT),
            || self.try_admit_session_write(),
            drop,
        )
    }

    /// Publish an initial Linux checkpoint without overwriting a file that
    /// appeared after startup. A captured fresh slot authorizes creation only.
    #[cfg(target_os = "linux")]
    pub fn save_fresh_session(&self, slot: &FreshSessionSlot) -> io::Result<()> {
        let session = self.session_checkpoint()?;
        slot.create_checked(
            |file| stream_session_json(file, &session, SESSION_LIMIT),
            || self.try_admit_session_write(),
            drop,
        )
    }

    fn session_checkpoint(&self) -> io::Result<Session> {
        self.capture_open_session()?.encode()
    }

    fn capture_open_session(&self) -> io::Result<SessionCapture> {
        let state = self.lock();
        Self::ensure_open(&state)?;
        Ok(SessionCapture::capture(&state))
    }

    fn try_admit_session_write(&self) -> io::Result<MutexGuard<'_, State>> {
        let state = match self.state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::WouldBlock) => return Err(io::Error::other(SessionCheckpointStale)),
            Err(TryLockError::Poisoned(err)) => err.into_inner(),
        };
        Self::ensure_open(&state)?;
        Ok(state)
    }

    /// Restore session and per-tab save targets, never start output on load.
    pub fn load_session(path: &Path) -> io::Result<Self> {
        Self::restore_session(read_json(path)?)
    }

    /// Load an existing session and capture write authority from the very
    /// same bounded descriptor. A load failure never yields authority to
    /// save, and a missing file is not a first-run authorization here.
    #[cfg(target_os = "linux")]
    pub fn load_existing_session_guarded(path: &Path) -> io::Result<(Self, ExistingSessionSlot)> {
        let (slot, data) = ExistingSessionSlot::open_read(path)?;
        let session = serde_json::from_slice(&data).map_err(io::Error::other)?;
        drop(data);
        let player = Self::restore_session(session)?;
        slot.verify()?;
        Ok((player, slot))
    }

    fn restore_session(session: Session) -> io::Result<Self> {
        if session.version != 1 || session.tabs.is_empty() || session.tabs.len() > MAX_SESSION_TABS
        {
            return Err(bad("unsupported session data"));
        }
        let mut state = State::new();
        state.tabs.clear();
        let mut ids = BTreeSet::new();
        let mut claimed_paths = BTreeSet::new();
        let mut highest = 1;
        let mut smart_tabs = 0;
        for row in session.tabs {
            let id = PlaylistId(row.id);
            let mut tab = Tab::new(id, row.name);
            let tracks = unpack_tracks(&row.tracks)?;
            if id.0 == 0 || state.tabs.contains_key(&id) || row.ids.len() != tracks.len() {
                return Err(bad("invalid session playlist"));
            }
            if let Some(definition) = row.smart {
                smart_tabs += 1;
                let mut keys = HashSet::new();
                if smart_tabs > MAX_SMART_TABS
                    || definition.name() != tab.data.title
                    || row.origin.is_some()
                    || row.sort.is_some()
                    || row.locked
                    || row.duplicate_filter
                    || tracks.len() > MAX_SMART_ROWS + 1
                    || tracks.iter().any(|track| !keys.insert(&track.key))
                {
                    return Err(bad("invalid smart playlist session data"));
                }
                tab.smart = Some(SmartTab::new(definition));
            }
            highest = highest.max(id.0);
            let mut entries = Vec::with_capacity(tracks.len());
            let mut tab_ids = BTreeSet::new();
            for (id, track) in row.ids.into_iter().zip(tracks) {
                if id == 0 || !ids.insert(id) {
                    return Err(bad("duplicate session entry"));
                }
                highest = highest.max(id);
                let id = EntryId(id);
                tab_ids.insert(id);
                entries.push(Entry {
                    id,
                    track: Arc::new(track),
                });
            }
            tab.manual = row
                .manual
                .into_iter()
                .map(EntryId)
                .filter(|id| tab_ids.contains(id))
                .collect();
            if tab.manual.len() != tab_ids.len()
                || tab.manual.iter().copied().collect::<BTreeSet<_>>() != tab_ids
            {
                tab.manual = entries.iter().map(|e| e.id).collect();
            }
            tab.replace(entries);
            tab.select(row.selected.into_iter().map(EntryId));
            tab.viewport = row
                .viewport
                .map(|viewport| PlaylistViewport {
                    anchor: EntryId(viewport.anchor),
                    row_offset_per_mille: viewport.row_offset_per_mille,
                })
                .filter(|viewport| viewport.valid_offset() && tab_ids.contains(&viewport.anchor));
            tab.origin = row
                .origin
                .map(|origin| -> io::Result<_> {
                    if !origin.path.is_absolute() || !claimed_paths.insert(origin.path.clone()) {
                        return Err(bad("invalid or duplicate playlist save path"));
                    }
                    Ok(Origin {
                        path: origin.path,
                        tags_dirty: origin.tags_dirty,
                        file_version: origin.file_version,
                        binding: Arc::new(()),
                        signature: origin
                            .entries
                            .into_iter()
                            .map(TrackKey::try_from)
                            .collect::<io::Result<_>>()?,
                    })
                })
                .transpose()?;
            tab.locked = row.locked;
            tab.duplicate_filter = row.duplicate_filter;
            tab.playback_modes = row
                .playback_modes
                .map(|(shuffle, repeat)| (decode_shuffle(shuffle), decode_repeat(repeat)));
            tab.sort = row
                .sort
                .map(|(raw, ascending)| -> io::Result<_> {
                    Ok(Sort {
                        expression: crate::tf::Program::compile(&raw)?,
                        raw,
                        ascending,
                    })
                })
                .transpose()?;
            state.tabs.insert(id, tab);
        }
        state.active = PlaylistId(session.active);
        if !state.tabs.contains_key(&state.active) {
            state.active = *state
                .tabs
                .keys()
                .next()
                .ok_or_else(|| bad("session has no playlists"))?;
        }
        state.queue = session
            .queue
            .into_iter()
            .filter(|id| ids.contains(id))
            .map(EntryId)
            .collect();
        state.shuffle = decode_shuffle(session.shuffle);
        state.loop_mode = decode_repeat(session.repeat);
        state.all_tabs = session.all_tabs;
        state.per_playlist_modes = session.per_playlist_modes;
        let mut recent_set = BTreeSet::new();
        state.recent_playlists = session
            .recent_playlists
            .into_iter()
            .filter(|path| path.is_absolute() && recent_set.insert(path.clone()))
            .take(super::playlist_organization::MAX_RECENT_PLAYLISTS)
            .collect();
        state.playhead.linear_gain = session.gain.clamp(0.0, 4.0);
        if let Some((id, offset)) = session.current.filter(|(id, _)| ids.contains(id)) {
            let hint = session.current_playback;
            state.resume = Some(ResumePosition {
                entry: EntryId(id),
                position_frames: offset,
                length_frames: hint.as_ref().and_then(|hint| hint.length_frames),
                rate_hz: hint.as_ref().map_or(0, |hint| hint.rate_hz),
                paused: hint.is_none_or(|hint| hint.paused),
            });
        }
        for (id, at, record) in session.history.into_iter().rev().take(LOG_LIMIT).rev() {
            if id == 0 || id == u64::MAX {
                continue;
            }
            if let Some(track) = unpack_tracks(&record)?.into_iter().next() {
                // Archived occurrences may no longer be in any tab. Their
                // IDs must not be recycled for newly inserted lookalikes.
                highest = highest.max(id);
                let timestamp = SystemTime::UNIX_EPOCH
                    .checked_add(Duration::from_secs(at))
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                state.recent.push_back(HistoryEntry {
                    entry: Entry {
                        id: EntryId(id),
                        track: Arc::new(track),
                    },
                    timestamp,
                });
            }
        }
        // The saved transport row wins when present. Otherwise a stopped
        // session can reveal its last genuinely played occurrence from
        // history. Never fall back to a lookalike or an earlier history row.
        let focus = match session.current {
            Some((id, _)) => state.entry(EntryId(id)),
            None => state
                .recent
                .back()
                .and_then(|recent| state.entry_matching(recent.entry.id, &recent.entry.track.key)),
        };
        // The user may have switched tabs or explicitly marked other tracks.
        // Restore that saved view as-is. Only fill an empty active selection,
        // or reveal the occurrence when it was already among the saved marks.
        if let Some((id, entry)) = focus.filter(|(id, _)| *id == state.active) {
            if let Some(tab) = state.tabs.get_mut(&id) {
                if tab.data.selected.is_empty() {
                    tab.select([entry.id]);
                }
                if tab.data.selected.contains(&entry.id) {
                    state.startup_focus = Some(SessionFocus {
                        tab: id,
                        entry: entry.id,
                    });
                }
            }
        }
        state.next_id = highest
            .checked_add(1)
            .ok_or_else(|| bad("invalid session entry identifiers"))?;
        Ok(Self {
            state: Mutex::new(state),
        })
    }
}

struct SessionWriter<'a> {
    file: &'a mut fs::File,
    remaining: u64,
}

impl Write for SessionWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(bad("session exceeds size limit"));
        }
        let written = self.file.write(bytes)?;
        self.remaining -= written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[cfg(test)]
fn write_limited_session_json(path: &Path, value: &impl Serialize, limit: u64) -> io::Result<()> {
    // Never replace a usable session with one the loader will reject, even
    // if ordinary marks now occupy a larger share of the existing budget.
    write_atomic(path, |file| stream_session_json(file, value, limit))
}

fn stream_session_json(file: &mut fs::File, value: &impl Serialize, limit: u64) -> io::Result<()> {
    let mut writer = SessionWriter {
        file,
        remaining: limit,
    };
    serde_json::to_writer(&mut writer, value).map_err(io::Error::other)?;
    writer.write_all(b"\n")
}

pub(crate) fn write_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    write_atomic(path, |file| {
        serde_json::to_writer(&mut *file, value).map_err(io::Error::other)?;
        file.write_all(b"\n")
    })
}

pub(crate) fn write_atomic(
    path: &Path,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> io::Result<()> {
    write_atomic_checked(path, write, || Ok(()), |()| ())
}

fn write_atomic_checked<T>(
    path: &Path,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
    check: impl FnOnce() -> io::Result<T>,
    committed: impl FnOnce(T),
) -> io::Result<()> {
    let path = if path.exists() {
        fs::canonicalize(path)?
    } else {
        std::path::absolute(path)?
    };
    let parent = path
        .parent()
        .ok_or_else(|| bad("missing session directory"))?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    if let Ok(existing) = fs::metadata(&path) {
        temp.as_file().set_permissions(existing.permissions())?;
    }
    write(temp.as_file_mut())?;
    temp.as_file().sync_all()?;
    let guard = check()?;
    finish_session_publish(temp.persist(path), guard, committed)
}

fn finish_session_publish<T>(
    published: Result<fs::File, tempfile::PersistError>,
    guard: T,
    committed: impl FnOnce(T),
) -> io::Result<()> {
    match published {
        Ok(installed) => {
            committed(guard);
            drop(installed);
            Ok(())
        }
        Err(err) => {
            drop(guard);
            Err(err.into())
        }
    }
}

fn read_session_bytes(reader: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(SESSION_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > SESSION_LIMIT {
        return Err(bad("session exceeds size limit"));
    }
    Ok(bytes)
}

pub(crate) fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    serde_json::from_slice(&read_session_bytes(fs::File::open(path)?)?).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn viewport_test_tab(snapshot: &Snapshot, id: PlaylistId) -> &TabSnapshot {
        snapshot.tabs.iter().find(|tab| tab.id == id).unwrap()
    }

    #[test]
    fn oversized_session_write_never_replaces_its_readable_predecessor() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("session.json");
        let initial = serde_json::json!({"version": 1, "selected": [5, 7]});
        let size = serde_json::to_vec(&initial)
            .map_err(io::Error::other)?
            .len() as u64;
        write_limited_session_json(&path, &initial, size + 1)?;
        let before = fs::read(&path)?;
        assert_eq!(before.len() as u64, size + 1);
        assert_eq!(read_json::<serde_json::Value>(&path)?, initial);

        // Also check the trailing newline budget: no JSON that only just
        // fits is permitted to put an extra byte past the reader's cap.
        assert!(write_limited_session_json(&path, &initial, size).is_err());
        let larger = serde_json::json!({"version": 1, "selected": [5, 7, 9]});
        assert!(write_limited_session_json(&path, &larger, size + 1).is_err());
        assert_eq!(fs::read(&path)?, before);
        Ok(())
    }

    #[test]
    fn playlist_viewports_round_trip_without_overriding_last_played_focus() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.json");
        let player = Player::new();
        let first_tab = player.snapshot().active.unwrap();
        let second_tab = player.create_tab("Second viewport")?;
        let third_tab = player.create_tab("Old session shape")?;
        for tab in [first_tab, second_tab] {
            player.apply(Command::Insert {
                tab,
                at: None,
                tracks: vec![
                    ddb_playlist::uri_track("/test/same.flac"),
                    ddb_playlist::uri_track("/test/same.flac"),
                ],
            })?;
        }
        let before = player.snapshot();
        let first = viewport_test_tab(&before, first_tab);
        let second = viewport_test_tab(&before, second_tab);
        let played = first.entries[1].id;
        let first_view = PlaylistViewport {
            anchor: first.entries[0].id,
            row_offset_per_mille: 315,
        };
        let second_view = PlaylistViewport {
            anchor: second.entries[1].id,
            row_offset_per_mille: 805,
        };
        let events = player.subscribe(2);
        assert!(player
            .set_playlist_viewport(first_tab, first.revision, Some(second_view))
            .is_err());
        assert!(player
            .set_playlist_viewport(
                second_tab,
                second.revision,
                Some(PlaylistViewport {
                    row_offset_per_mille: 1000,
                    ..second_view
                }),
            )
            .is_err());
        player.set_playlist_viewport(first_tab, first.revision, Some(first_view))?;
        player.set_playlist_viewport(second_tab, second.revision, Some(second_view))?;
        assert_eq!(player.snapshot(), before);
        assert!(events.try_recv().is_err());

        player.apply(Command::Select {
            tab: first_tab,
            entries: vec![first_view.anchor],
        })?;
        player.apply(Command::PlayEntry(played))?;
        let epoch = player.snapshot().playhead.epoch;
        assert!(player.report_ready(epoch, 48_000, Some(96_000), true));
        assert!(player.report_position(epoch, 12_345));
        player.apply(Command::Stop)?;
        player.apply(Command::Select {
            tab: second_tab,
            entries: vec![second.entries[0].id],
        })?;
        player.save_session(&file)?;

        let restored = Player::load_session(&file)?;
        let saved = restored.snapshot();
        let first = viewport_test_tab(&saved, first_tab);
        let second = viewport_test_tab(&saved, second_tab);
        let third = viewport_test_tab(&saved, third_tab);
        assert_eq!(saved.active, Some(second_tab));
        assert_eq!(saved.playhead.status, PlaybackStatus::Stopped);
        assert_eq!(restored.startup_focus(), None);
        assert_eq!(first.selected.as_ref(), &[first_view.anchor]);
        assert_eq!(second.selected.as_ref(), &[second.entries[0].id]);
        assert_eq!(
            restored.playlist_viewport(first_tab, first.revision),
            Some(first_view)
        );
        assert_eq!(
            restored.playlist_viewport(second_tab, second.revision),
            Some(second_view)
        );
        assert_eq!(restored.playlist_viewport(third_tab, third.revision), None);

        // With no deliberate marks in the played tab, its exact track can
        // take precedence over even a different valid viewport in that tab.
        player.apply(Command::Select {
            tab: first_tab,
            entries: Vec::new(),
        })?;
        player.save_session(&file)?;
        assert_eq!(
            Player::load_session(&file)?.startup_focus(),
            Some(SessionFocus {
                tab: first_tab,
                entry: played,
            })
        );
        // Ignore a stale/cross-tab anchor and an invalid offset without
        // disturbing the rest of the restored session.
        let mut wire: serde_json::Value = read_json(&file)?;
        wire["tabs"][0]["viewport"]["anchor"] = serde_json::json!(second_view.anchor.0);
        wire["tabs"][1]["viewport"]["row_offset_per_mille"] = serde_json::json!(1000);
        assert!(wire["tabs"][2].get("viewport").is_none());
        write_json(&file, &wire)?;
        let restored = Player::load_session(&file)?;
        let saved = restored.snapshot();
        for tab in saved.tabs.iter() {
            assert_eq!(restored.playlist_viewport(tab.id, tab.revision), None);
        }
        assert_eq!(
            restored.startup_focus(),
            Some(SessionFocus {
                tab: first_tab,
                entry: played
            })
        );
        Ok(())
    }

    #[test]
    fn playlist_viewport_survives_edits_without_retargeting_duplicates() -> io::Result<()> {
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![ddb_playlist::uri_track("/test/same.flac"); 2],
        })?;
        let first = player.snapshot();
        let first = viewport_test_tab(&first, tab);
        let view = PlaylistViewport {
            anchor: first.entries[1].id,
            row_offset_per_mille: 520,
        };
        player.set_playlist_viewport(tab, first.revision, Some(view))?;
        player.apply(Command::Insert {
            tab,
            at: Some(first.entries[0].id),
            tracks: vec![ddb_playlist::uri_track("/test/another.flac")],
        })?;
        let revised = player.snapshot();
        let revised = viewport_test_tab(&revised, tab);
        assert_eq!(revised.entries[2].id, view.anchor);
        assert_eq!(player.playlist_viewport(tab, first.revision), None);
        assert!(player
            .set_playlist_viewport(tab, first.revision, None)
            .is_err());
        assert_eq!(player.playlist_viewport(tab, revised.revision), Some(view));

        player.remove_entries(tab, &[view.anchor])?;
        let removed = player.snapshot();
        let removed = viewport_test_tab(&removed, tab);
        assert_eq!(removed.entries[1].id, first.entries[0].id);
        assert_eq!(player.playlist_viewport(tab, removed.revision), None);
        player.apply(Command::Undo)?;
        let restored = player.snapshot();
        let restored = viewport_test_tab(&restored, tab);
        assert_eq!(player.playlist_viewport(tab, restored.revision), Some(view));

        let updated = PlaylistViewport {
            anchor: first.entries[0].id,
            row_offset_per_mille: 33,
        };
        player.set_playlist_viewport(tab, restored.revision, Some(updated))?;
        player.apply(Command::Redo)?;
        let redo = player.snapshot();
        let redo = viewport_test_tab(&redo, tab);
        assert_eq!(player.playlist_viewport(tab, redo.revision), Some(updated));
        Ok(())
    }

    #[test]
    fn startup_focus_restores_the_exact_last_occurrence_without_playback() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.json");
        for before_quit in [
            PlaybackStatus::Playing,
            PlaybackStatus::Paused,
            PlaybackStatus::Stopped,
        ] {
            let source = Player::new();
            let played_tab = source.snapshot().active.unwrap();
            let other_tab = source.create_tab("Last viewed")?;
            let copy = || ddb_playlist::uri_track("/synthetic/duplicate.flac");
            source.apply(Command::Insert {
                tab: played_tab,
                at: None,
                tracks: vec![copy(), copy()],
            })?;
            source.apply(Command::Insert {
                tab: other_tab,
                at: None,
                tracks: vec![copy()],
            })?;
            let before = source.snapshot();
            let [first, exact] = [before.tabs[0].entries[0].id, before.tabs[0].entries[1].id];
            let lookalike = before.tabs[1].entries[0].id;
            source.apply(Command::Select {
                tab: other_tab,
                entries: vec![lookalike],
            })?;
            source.apply(Command::Select {
                tab: played_tab,
                entries: Vec::new(),
            })?;
            source.apply(Command::PlayEntry(exact))?;
            let epoch = source.snapshot().playhead.epoch;
            assert!(source.report_ready(epoch, 48_000, Some(96_000), true));
            assert!(source.report_position(epoch, 12_345));
            source.enqueue(&[lookalike, exact, first])?;
            match before_quit {
                PlaybackStatus::Paused => source.apply(Command::Pause)?,
                PlaybackStatus::Stopped => source.apply(Command::Stop)?,
                _ => (),
            }
            let quitting = source.snapshot();
            assert_eq!(quitting.active, Some(played_tab));
            assert!(quitting.tabs[0].selected.is_empty());
            assert_eq!(quitting.playhead.status, before_quit);
            source.save_session(&file)?;

            let player = Player::load_session(&file)?;
            let saved = player.snapshot();
            let (control, focus) = (
                &player as &dyn Control,
                SessionFocus {
                    tab: played_tab,
                    entry: exact,
                },
            );
            assert_eq!(control.startup_focus(), Some(focus));
            assert_eq!(saved.active, Some(played_tab));
            assert_eq!(saved.tabs[0].selected.as_ref(), &[exact]);
            assert_eq!(saved.tabs[1].selected.as_ref(), &[lookalike]);
            assert_eq!(saved.queue, quitting.queue);
            assert_eq!(saved.playhead.status, PlaybackStatus::Stopped);
            assert!(saved.playhead.entry.is_none() && saved.playing.is_none());
            assert_eq!(
                player.recent_history(1)[0]
                    .available
                    .as_ref()
                    .unwrap()
                    .entry_id,
                exact
            );

            // A second clean restart without playback keeps the same row.
            player.save_session(&file)?;
            let player = Player::load_session(&file)?;
            assert_eq!(player.startup_focus(), Some(focus));
            if before_quit == PlaybackStatus::Stopped {
                assert!(!player.resume_saved(false)?);
            } else {
                assert!(player.resume_saved(true)?);
                let paused = player.snapshot();
                assert_eq!(paused.playhead.entry, Some(exact));
                assert_eq!(paused.playhead.position_frames, 12_345);
                assert_eq!(paused.playhead.status, PlaybackStatus::Paused);
                assert_eq!(paused.queue, quitting.queue);
            }
            player.apply(Command::Select {
                tab: other_tab,
                entries: vec![lookalike],
            })?;
            assert!(player.startup_focus().is_none());
        }
        Ok(())
    }

    #[test]
    fn explicit_marks_and_tab_precede_last_song_reveal() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.json");
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let other = player.create_tab("Independent")?;
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: (0..3)
                .map(|_| ddb_playlist::uri_track("/synthetic/repeated.flac"))
                .collect(),
        })?;
        let view = player.snapshot();
        let [chosen, exact, second] = [
            view.tabs[0].entries[0].id,
            view.tabs[0].entries[1].id,
            view.tabs[0].entries[2].id,
        ];
        player.apply(Command::Select {
            tab,
            entries: vec![chosen, second],
        })?;
        player.apply(Command::PlayEntry(exact))?;
        let epoch = player.snapshot().playhead.epoch;
        assert!(player.report_ready(epoch, 48_000, Some(96_000), true));
        assert!(player.report_position(epoch, 48_000));
        player.apply(Command::Stop)?;
        player.save_session(&file)?;
        let reopened = Player::load_session(&file)?;
        assert_eq!(reopened.startup_focus(), None);
        assert_eq!(
            reopened.snapshot().tabs[0].selected.as_ref(),
            &[chosen, second]
        );

        player.apply(Command::Select {
            tab: other,
            entries: Vec::new(),
        })?;
        player.save_session(&file)?;
        let reopened = Player::load_session(&file)?;
        assert_eq!(reopened.startup_focus(), None);
        assert_eq!(reopened.snapshot().active, Some(other));
        assert_eq!(
            reopened.snapshot().tabs[0].selected.as_ref(),
            &[chosen, second]
        );
        assert!(reopened.snapshot().tabs[1].selected.is_empty());
        Ok(())
    }

    #[test]
    fn missing_startup_focus_does_not_choose_another_occurrence_or_history_row() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.json");
        let source = Player::new();
        let tab = source.snapshot().active.unwrap();
        let other_tab = source.create_tab("Last viewed")?;
        let copy = || ddb_playlist::uri_track("/synthetic/duplicate.flac");
        source.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![copy(), copy()],
        })?;
        source.apply(Command::Insert {
            tab: other_tab,
            at: None,
            tracks: vec![copy()],
        })?;
        let initial = source.snapshot();
        let [first, exact] = [initial.tabs[0].entries[0].id, initial.tabs[0].entries[1].id];
        let lookalike = initial.tabs[1].entries[0].id;
        for target in [first, exact] {
            source.apply(Command::PlayEntry(target))?;
            let epoch = source.snapshot().playhead.epoch;
            assert!(source.report_ready(epoch, 48_000, Some(96_000), true));
            assert!(source.report_position(epoch, 500));
        }
        source.apply(Command::Select {
            tab: other_tab,
            entries: vec![lookalike],
        })?;
        source.apply(Command::Select {
            tab,
            entries: Vec::new(),
        })?;
        source.save_session(&file)?;
        let mut invalid: serde_json::Value = read_json(&file)?;
        invalid["current"][0] = serde_json::json!(99);
        write_json(&file, &invalid)?;
        let player = Player::load_session(&file)?;
        assert!(player.startup_focus().is_none()); // even with an earlier live history row
        assert_eq!(player.snapshot().active, Some(tab));
        assert!(!player.resume_saved(false)?);

        source.apply(Command::Stop)?;
        source.remove_entries(tab, &[exact])?;
        source.save_session(&file)?;
        let player = Player::load_session(&file)?;
        assert_eq!(player.recent_history(2).len(), 2);
        assert!(player.recent_history(1)[0].available.is_none());
        assert!(player.startup_focus().is_none());
        assert_eq!(player.snapshot().active, Some(tab));
        assert_eq!(player.snapshot().tabs[1].selected.as_ref(), &[lookalike]);
        assert_eq!(player.snapshot().playhead.status, PlaybackStatus::Stopped);
        Ok(())
    }

    #[test]
    fn resume_paused_is_opt_in_and_retains_relative_position() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        let player = Player::new();
        assert!(!player.resume_paused().unwrap());
        player
            .apply(Command::Insert {
                tab: PlaylistId(1),
                at: None,
                tracks: ["intro.wav", "sine.wav"]
                    .into_iter()
                    .map(ddb_playlist::uri_track)
                    .collect(),
            })
            .unwrap();
        let current = player.snapshot().tabs[0].entries[1].id;
        player.apply(Command::PlayEntry(current)).unwrap();
        let epoch = player.snapshot().playhead.epoch;
        assert!(player.report_ready(epoch, 48000, Some(96000), true));
        assert!(player.report_position(epoch, 26400));
        player.save_session(&path).unwrap();
        let restored = Player::load_session(&path).unwrap();
        restored.save_session(&path).unwrap();
        let restored = Player::load_session(&path).unwrap();
        assert_eq!(restored.snapshot().playhead.status, PlaybackStatus::Stopped);
        assert!(restored.resume_paused().unwrap());
        let head = restored.snapshot().playhead;
        assert_eq!(head.status, PlaybackStatus::Paused);
        assert_eq!(head.entry, Some(current));
        assert_eq!(head.position_frames, 26400);
        let restored = Player::load_session(&path).unwrap();
        restored.apply(Command::Play).unwrap();
        let head = restored.snapshot().playhead;
        assert_eq!(head.status, PlaybackStatus::Buffering);
        assert_eq!(head.entry, Some(current));
        assert_eq!(head.position_frames, 26400);
    }

    #[test]
    fn saved_mode_and_transport_clock_are_restored_only_on_request() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("session.json");
        let source = Player::new();
        let mut track = ddb_playlist::uri_track("image.flac");
        track.sample_rate = Some(44_100);
        track.key.range = TrackRange::new(44_100, Some(88_200))?;
        source.apply(Command::Insert {
            tab: PlaylistId(1),
            at: None,
            tracks: vec![ddb_playlist::uri_track("other.flac"), track],
        })?;
        let id = source.snapshot().tabs[0].entries[1].id;
        source.apply(Command::PlayEntry(id))?;
        let epoch = source.snapshot().playhead.epoch;
        assert!(source.report_source_format(
            epoch,
            Format {
                rate: 44_100,
                channels: 2,
                channel_mask: 0,
                encoding: ddb_plugin_api::Encoding::S32 { valid_bits: 24 },
            },
        ));
        assert!(source.report_wire_format(
            epoch,
            Some(WireFormat {
                rate: 48_000,
                channels: 2,
                channel_mask: 0,
                encoding: ddb_plugin_api::WireEncoding::S24PackedLe,
            }),
        ));
        assert!(source.report_signal_path(SignalPath {
            epoch,
            requested_sink: Some("not persisted".into()),
            ..Default::default()
        }));
        assert!(source.report_ready(epoch, 48_000, Some(48_000), true));
        assert!(source.report_position(epoch, 46_080));

        for saved_paused in [false, true] {
            if saved_paused {
                source.apply(Command::Pause)?;
            }
            source.save_session(&path)?;
            // Loading and saving a stopped session must not rewrite its saved mode.
            Player::load_session(&path)?.save_session(&path)?;
            for force_paused in [false, true] {
                let player = Player::load_session(&path)?;
                assert_eq!(player.snapshot().playhead.entry, None);
                assert_eq!(player.snapshot().playhead.status, PlaybackStatus::Stopped);
                assert!(player.resume_saved(force_paused)?);
                assert!(!player.resume_saved(force_paused)?);
                let head = player.snapshot().playhead;
                assert_eq!(head.entry, Some(id));
                assert_eq!(head.position_frames, 46_080);
                assert_eq!(head.rate_hz, 48_000);
                assert_eq!(head.source_format, None);
                assert_eq!(head.wire_format, None);
                assert!(player.snapshot().signal_path.is_none());
                assert!(player.snapshot().signal_path_failure.is_none());
                assert_eq!(head.length_frames, Some(48_000));
                let paused = saved_paused || force_paused;
                assert_eq!(
                    head.status,
                    if paused {
                        PlaybackStatus::Paused
                    } else {
                        PlaybackStatus::Buffering
                    }
                );
                assert!(player.report_ready(head.epoch, 48_000, Some(48_000), true));
                assert_eq!(
                    player.snapshot().playhead.status,
                    if paused {
                        PlaybackStatus::Paused
                    } else {
                        PlaybackStatus::Playing
                    }
                );
                assert_eq!(player.snapshot().playhead.position_frames, 46_080);
            }
        }
        Ok(())
    }

    #[test]
    fn legacy_or_unavailable_saved_entries_do_not_start_another_track() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("session.json");
        let source = Player::new();
        assert!(!source.resume_saved(false)?);
        source.apply(Command::Insert {
            tab: PlaylistId(1),
            at: None,
            tracks: vec![
                ddb_playlist::uri_track("missing.flac"),
                ddb_playlist::uri_track("other.flac"),
            ],
        })?;
        source.apply(Command::Play)?;
        source.save_session(&path)?;
        let player = Player::load_session(&path)?;
        assert!(player.resume_saved(false)?);
        let epoch = player.snapshot().playhead.epoch;
        assert!(player.report_error(epoch, "saved media unavailable"));
        assert_eq!(player.snapshot().playhead.entry, None);
        assert_eq!(player.snapshot().playhead.status, PlaybackStatus::Stopped);
        assert!(!player.resume_saved(false)?);

        let player = Player::load_session(&path)?;
        player.apply(Command::Replace {
            tab: PlaylistId(1),
            tracks: vec![ddb_playlist::uri_track("new.flac")],
        })?;
        assert!(!player.resume_saved(false)?);
        assert_eq!(player.snapshot().playhead.entry, None);

        let mut legacy: serde_json::Value = read_json(&path)?;
        legacy.as_object_mut().unwrap().remove("current_playback");
        write_json(&path, &legacy)?;
        let player = Player::load_session(&path)?;
        assert!(player.resume_saved(false)?);
        assert_eq!(player.snapshot().playhead.status, PlaybackStatus::Paused);

        legacy["current"][0] = serde_json::json!(99);
        write_json(&path, &legacy)?;
        let player = Player::load_session(&path)?;
        assert!(!player.resume_saved(false)?);
        assert_eq!(player.snapshot().playhead.entry, None);
        Ok(())
    }

    #[test]
    fn paused_session_and_seek_offsets_do_not_count_as_playback() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("session.json");
        let source = Player::new();
        source.apply(Command::Insert {
            tab: PlaylistId(1),
            at: None,
            tracks: vec![ddb_playlist::uri_track("track.wav")],
        })?;
        source.apply(Command::Play)?;
        let before = source.snapshot().playhead;
        assert!(source.report_ready(before.epoch, 48_000, Some(48_000), true));
        assert!(source.report_position(before.epoch, 100));
        assert_eq!(source.history().len(), 1);
        source.save_session(&path)?;

        for paused in [true, false] {
            let restored = Player::load_session(&path)?;
            assert!(restored.resume_saved(paused)?);
            let epoch = restored.snapshot().playhead.epoch;
            assert!(restored.report_ready(epoch, 96_000, Some(96_000), true));
            assert!(restored.report_position(epoch, 200));
            assert_eq!(restored.history().len(), 1);
            if paused {
                assert!(restored.report_position(epoch, 201));
                assert_eq!(restored.history().len(), 1);
                restored.apply(Command::Play)?;
            }
            restored.apply(Command::Seek {
                epoch,
                target: SeekTarget::AbsoluteFrames(400),
            })?;
            assert!(restored.report_position(epoch, 400));
            assert_eq!(restored.history().len(), 1);
            assert!(restored.report_position(epoch, 401));
            assert_eq!(restored.history().len(), 2);
            assert!(restored.report_position(epoch, 402));
            assert_eq!(restored.history().len(), 2);
        }
        Ok(())
    }

    #[test]
    fn save_as_target_persists_per_tab() {
        let dir = tempfile::tempdir().unwrap();
        let player = Player::new();
        let a = PlaylistId(1);
        let b = player.create_tab("Another").unwrap();
        for (id, song, name) in [(a, "one.flac", "a.json"), (b, "two.flac", "b.json")] {
            player
                .apply(Command::Insert {
                    tab: id,
                    at: None,
                    tracks: vec![ddb_playlist::uri_track(song)],
                })
                .unwrap();
            player
                .save_playlist(id, Some(&dir.path().join(name)), false, false)
                .unwrap();
        }
        let path = dir.path().join("session.json");
        player.save_session(&path).unwrap();
        let restored = Player::load_session(&path).unwrap();
        assert_eq!(restored.snapshot().tabs.len(), 2);
        assert_eq!(restored.playlist_path(a), player.playlist_path(a));
        assert_eq!(restored.playlist_path(b), player.playlist_path(b));
        assert!(!restored.playlist_dirty(b).unwrap());
        assert_eq!(restored.snapshot().playhead.linear_gain, 1.0);
    }
}
