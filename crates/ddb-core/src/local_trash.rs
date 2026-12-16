//! Authorize moving exact marked local files to trash without playlist edits.
use super::*;
use ddb_plugin_api::TrackRange;
use std::path::Component;

/// Keep the final publication small while player state is held.
pub const MAX_LOCAL_TRASH_FILES: usize = 32;
const MAX_LOCAL_PATH: usize = 4096;
const MAX_DEPENDENCY_ROWS: usize = 100_000;
const MAX_DEPENDENCY_URI_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug)]
pub struct LocalTrashRow {
    entry: Entry,
    path: PathBuf,
}

impl LocalTrashRow {
    pub fn entry(&self) -> EntryId {
        self.entry.id
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Read-only preview authority. Consume it once after explicit confirmation.
#[derive(Debug)]
pub struct LocalTrashScope {
    tab: PlaylistId,
    revision: u64,
    view_intent: u64,
    stopped_epoch: u64,
    marks: Arc<[EntryId]>,
    rows: Vec<LocalTrashRow>,
}

impl LocalTrashScope {
    pub fn rows(&self) -> &[LocalTrashRow] {
        &self.rows
    }
}

impl Player {
    /// Capture the exact visible marked rows supplied by the action view.
    /// A hidden mark not represented by the view prevents authorization.
    /// Does not access the filesystem or modify playback or the playlist.
    pub fn capture_local_trash(
        &self,
        tab: PlaylistId,
        revision: u64,
        visible: &[(EntryId, TrackKey)],
    ) -> io::Result<LocalTrashScope> {
        if visible.is_empty() || visible.len() > MAX_LOCAL_TRASH_FILES {
            return Err(bad("mark between one and 32 local files to move to trash"));
        }
        let wanted: HashMap<_, _> = visible.iter().map(|(entry, key)| (*entry, key)).collect();
        if wanted.len() != visible.len() {
            return Err(bad("the same playlist occurrence was selected twice"));
        }
        let state = self.lock();
        let current = checked_tab(&state, tab, revision)?;
        if current.data.selected.len() != wanted.len()
            || !current
                .data
                .selected
                .iter()
                .all(|id| wanted.contains_key(id))
        {
            return Err(bad(
                "show the complete selection before moving files to trash",
            ));
        }
        let mut paths = HashSet::with_capacity(visible.len());
        let rows = current
            .data
            .entries
            .iter()
            .filter_map(|row| wanted.get(&row.id).map(|key| (row, *key)))
            .map(|(row, key)| {
                if key != &row.track.key {
                    return Err(stale());
                }
                if virtual_track(&row.track) {
                    return Err(unsupported_source());
                }
                let path = local_path_identity(&row.track.key.uri, false)
                    .filter(|path| {
                        path.extension()
                            .and_then(|part| part.to_str())
                            .is_some_and(|part| {
                                part.eq_ignore_ascii_case("flac")
                                    || part.eq_ignore_ascii_case("dsf")
                            })
                    })
                    .ok_or_else(unsupported_source)?;
                if !paths.insert(path.clone()) {
                    return Err(bad("mark each local file only once for the trash action"));
                }
                Ok(LocalTrashRow {
                    entry: row.clone(),
                    path,
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        if rows.len() != wanted.len() {
            return Err(stale());
        }
        check_shared_dependencies(&state, &rows)?;
        Ok(LocalTrashScope {
            tab,
            revision,
            view_intent: state.view_authority,
            stopped_epoch: state.playhead.epoch,
            marks: current.data.selected.clone(),
            rows,
        })
    }

    /// Recheck a still-unconfirmed preview without consuming it. A later
    /// confirmation must use the consuming final guard as well.
    pub fn validate_local_trash(&self, scope: &LocalTrashScope) -> io::Result<()> {
        check_scope(&self.lock(), scope)
    }

    /// Recheck and consume one explicitly confirmed scope, then run only
    /// the narrow final filesystem publication under the player lock. The
    /// caller must prepare and validate the filesystem operation beforehand
    /// and recheck filesystem identity during publication. Do not reenter the
    /// player or perform dialogs, IPC, network I/O or file copies in publish.
    /// This never removes playlist rows, marks, or queued occurrences.
    pub fn with_confirmed_local_trash<T>(
        &self,
        scope: LocalTrashScope,
        publish: impl FnOnce(&[LocalTrashRow]) -> io::Result<T>,
    ) -> io::Result<T> {
        let state = self.lock();
        check_scope(&state, &scope)?;
        let result = publish(&scope.rows);
        drop(state);
        result
    }
}

fn checked_tab(state: &State, id: PlaylistId, revision: u64) -> io::Result<&Tab> {
    Player::ensure_open(state)?;
    if state.active != id {
        return Err(stale());
    }
    let current = state.editable(id)?;
    if current.data.revision != revision {
        return Err(stale());
    }
    if state.playhead.status != PlaybackStatus::Stopped || state.playing.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "stop playback before moving a file to trash",
        ));
    }
    Ok(current)
}

fn check_scope(state: &State, scope: &LocalTrashScope) -> io::Result<()> {
    let current = checked_tab(state, scope.tab, scope.revision)?;
    if state.view_authority != scope.view_intent
        || state.playhead.epoch != scope.stopped_epoch
        || !Arc::ptr_eq(&current.data.selected, &scope.marks)
    {
        return Err(stale());
    }
    let mut wanted: HashMap<_, _> = scope
        .rows
        .iter()
        .map(|row| (row.entry.id, &row.entry.track))
        .collect();
    for row in current.data.entries.iter() {
        if wanted
            .remove(&row.id)
            .is_some_and(|track| track.key != row.track.key || !Arc::ptr_eq(track, &row.track))
        {
            return Err(stale());
        }
        if wanted.is_empty() {
            break;
        }
    }
    if !wanted.is_empty() {
        return Err(stale());
    }
    check_shared_dependencies(state, &scope.rows)
}

fn stale() -> io::Error {
    bad("the playlist, marks or playback changed; review Move File to Trash again")
}

fn unsupported_source() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "Move File to Trash requires a whole local FLAC or DSF, not CUE or streamed tracks",
    )
}

fn virtual_track(track: &Track) -> bool {
    track.cue.is_some() || track.key.stream.is_some() || track.key.range != TrackRange::default()
}

// Dependency references follow the path the VFS opens. A selected target
// must be authored unambiguously: no URI suffix or parent component.
fn local_path_identity(uri: &str, dependency: bool) -> Option<PathBuf> {
    let file_url_has_suffix = uri
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"))
        && uri.contains(['?', '#']);
    if uri.is_empty()
        || uri.len() > 2 * MAX_LOCAL_PATH
        || (!dependency && (file_url_has_suffix || uri.chars().any(char::is_control)))
    {
        return None;
    }
    let decoded = ddb_vfs::local_path(uri).ok()?;
    let text = decoded.to_str()?;
    if !decoded.is_absolute()
        || text.len() > MAX_LOCAL_PATH
        || text.chars().any(char::is_control)
        || text.ends_with('/')
        || text.ends_with("/.")
    {
        return None;
    }
    let mut path = PathBuf::from("/");
    for part in decoded.components() {
        match part {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => path.push(name),
            Component::ParentDir if dependency => {
                path.pop();
            }
            _ => return None,
        }
    }
    path.file_name()?;
    Some(path)
}

fn check_shared_dependencies(state: &State, rows: &[LocalTrashRow]) -> io::Result<()> {
    let paths: HashSet<_> = rows.iter().map(|row| row.path.as_path()).collect();
    let owned: HashSet<_> = rows.iter().map(LocalTrashRow::entry).collect();
    let mut uri_bytes = 0usize;
    let mut matches = |uri: &str| -> io::Result<bool> {
        uri_bytes = uri_bytes.saturating_add(uri.len());
        if uri_bytes > MAX_DEPENDENCY_URI_BYTES {
            return Err(too_many_dependencies());
        }
        Ok(local_path_identity(uri, true).is_some_and(|path| paths.contains(path.as_path())))
    };
    for (index, row) in state
        .tabs
        .values()
        .flat_map(|tab| tab.data.entries.iter())
        .enumerate()
    {
        if index >= MAX_DEPENDENCY_ROWS {
            return Err(too_many_dependencies());
        }
        if owned.contains(&row.id) {
            continue;
        }
        if matches(&row.track.key.uri)?
            || match &row.track.cue {
                Some(cue) => matches(&cue.sheet_uri)?,
                None => false,
            }
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "another playlist occurrence uses the same local file; no files were moved",
            ));
        }
    }
    Ok(())
}

fn too_many_dependencies() -> io::Error {
    bad("there are too many playlist references to check a trash action safely")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(player: &Player, tab: PlaylistId, tracks: Vec<Track>) -> io::Result<Vec<Entry>> {
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks,
        })?;
        Ok(player
            .snapshot()
            .tabs
            .iter()
            .find(|current| current.id == tab)
            .unwrap()
            .entries
            .to_vec())
    }

    fn revision(player: &Player, tab: PlaylistId) -> u64 {
        player
            .snapshot()
            .tabs
            .iter()
            .find(|view| view.id == tab)
            .unwrap()
            .revision
    }

    fn request(row: &Entry) -> (EntryId, TrackKey) {
        (row.id, row.track.key.clone())
    }

    #[test]
    fn confirmed_local_trash_holds_authority_without_editing_any_player_state() -> io::Result<()> {
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let tracks =
            ["/fixture/first.flac", "file:///fixture/second.DSF"].map(ddb_playlist::uri_track);
        let entries = add(&player, tab, tracks.to_vec())?;
        let revision = revision(&player, tab);
        let [first, second] = [entries[0].id, entries[1].id];
        player.replace_playlist_marks(tab, revision, &[], &[first, second])?;
        player.enqueue(&[first])?;
        let before = player.snapshot();
        let undo = player.lock().undo.len();
        let exact = [request(&entries[1]), request(&entries[0])];
        assert!(player
            .capture_local_trash(tab, revision, &exact[..1])
            .is_err());
        assert!(player
            .capture_local_trash(
                tab,
                revision,
                &vec![exact[0].clone(); MAX_LOCAL_TRASH_FILES + 1]
            )
            .is_err());
        let scope = player.capture_local_trash(tab, revision, &exact)?;
        player.validate_local_trash(&scope)?;
        player.with_confirmed_local_trash(scope, |rows| {
            assert!(matches!(
                player.state.try_lock(),
                Err(TryLockError::WouldBlock)
            ));
            assert_eq!(
                rows.iter().map(LocalTrashRow::entry).collect::<Vec<_>>(),
                [first, second]
            );
            assert_eq!(rows[1].path(), Path::new("/fixture/second.DSF"));
            Ok(())
        })?;
        assert_eq!(player.snapshot(), before);
        assert_eq!(player.lock().undo.len(), undo);
        Ok(())
    }

    #[test]
    fn confirmed_local_trash_refuses_restored_marks_playback_and_same_key_replacement(
    ) -> io::Result<()> {
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let rows = add(
            &player,
            tab,
            vec![ddb_playlist::uri_track("/fixture/song.flac")],
        )?;
        let id = rows[0].id;
        let revision = revision(&player, tab);
        let visible = [request(&rows[0])];
        player.replace_playlist_marks(tab, revision, &[], &[id])?;
        let capture = || player.capture_local_trash(tab, revision, &visible);

        let changed_marks = capture()?;
        player.replace_playlist_marks(tab, revision, &[id], &[])?;
        player.replace_playlist_marks(tab, revision, &[], &[id])?;
        assert!(player
            .with_confirmed_local_trash(changed_marks, |_| -> io::Result<()> {
                panic!("stale mark")
            })
            .is_err());

        let playback = capture()?;
        player.apply(Command::PlayEntry(id))?;
        assert!(capture().is_err());
        player.apply(Command::Stop)?;
        assert!(player
            .with_confirmed_local_trash(playback, |_| -> io::Result<()> { panic!("stale epoch") })
            .is_err());

        let replaced = capture()?;
        {
            let mut state = player.lock();
            let entries = &mut state.tabs.get_mut(&tab).unwrap().data.entries;
            let row = &mut Arc::make_mut(entries)[0];
            row.track = Arc::new((*row.track).clone());
        }
        assert!(player.validate_local_trash(&replaced).is_err());
        Ok(())
    }

    #[test]
    fn trash_rejects_shared_tracks_and_ranges_across_tabs_without_opening_paths() -> io::Result<()>
    {
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let entries = add(
            &player,
            tab,
            vec![ddb_playlist::uri_track("/fixture/test.flac")],
        )?;
        let row = &entries[0];
        let revision = revision(&player, tab);
        player.replace_playlist_marks(tab, revision, &[], &[row.id])?;
        let selected = [request(row)];
        let before = player.capture_local_trash(tab, revision, &selected)?;
        let other = player.create_tab("other")?;
        let duplicate = ddb_playlist::uri_track("file:///fixture/test.flac");
        add(&player, other, vec![duplicate])?;
        player.apply(Command::Select {
            tab,
            entries: vec![row.id],
        })?;
        assert!(player.validate_local_trash(&before).is_err());
        assert_eq!(
            player
                .capture_local_trash(tab, revision, &selected)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
        // These references still open the selected FLAC via the local VFS.
        for uri in [
            "file:///fixture/test.flac?view=other",
            "file://localhost/fixture/test.flac#bookmark",
        ] {
            player.apply(Command::Replace {
                tab: other,
                tracks: vec![ddb_playlist::uri_track(uri)],
            })?;
            assert_eq!(
                player
                    .capture_local_trash(tab, revision, &selected)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::Unsupported
            );
        }

        player.apply(Command::Replace {
            tab: other,
            tracks: vec![],
        })?;
        let prior = player.capture_local_trash(tab, revision, &selected)?;
        let mut relative = ddb_playlist::uri_track("/fixture/elsewhere/../test.flac");
        relative.key.range = TrackRange::new(1, Some(2))?;
        {
            // Exercise the final dependency check independently of the global
            // view-intent invalidation that normal playlist edits also cause.
            let mut state = player.lock();
            state.tabs.get_mut(&other).unwrap().data.entries = Arc::from([Entry {
                id: EntryId(u64::MAX),
                track: Arc::new(relative),
            }]);
        }
        assert_eq!(
            player.validate_local_trash(&prior).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );

        for uri in [
            "https://example.invalid/remote.flac",
            "/fixture/../unsafe.flac",
            "file:///fixture/test.flac?download",
            "file:///fixture/test.flac#bookmark",
            "/fixture/album.cue",
            "/fixture/archive.zip",
            "/fixture/other.wav",
        ] {
            let player = Player::new();
            let tab = player.snapshot().active.unwrap();
            let entries = add(&player, tab, vec![ddb_playlist::uri_track(uri)])?;
            let revision = self::revision(&player, tab);
            player.replace_playlist_marks(tab, revision, &[], &[entries[0].id])?;
            assert_eq!(
                player
                    .capture_local_trash(tab, revision, &[request(&entries[0])])
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::Unsupported
            );
        }
        Ok(())
    }
}
