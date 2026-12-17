//! Checked destination and atomic publication for external media imports.
use super::*;

const MAX_INCOMING_TRACKS: usize = 1_000_000;
const MAX_INCOMING_NAME_BYTES: usize = 4096;

/// Destination of one incoming media request. Playlist-file opening and
/// explicit in-window Add use separate entrypoints.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IncomingPlaylistTarget {
    Active,
    Named(String),
    New,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IncomingPlaylistMode {
    /// Append to a playlist, not to the playback queue. Never start output.
    Append,
    /// Replace this reviewed destination, then start its first new row.
    ReplaceAndPlay,
    /// Replace the reviewed in-window destination without starting playback.
    Replace,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IncomingPlaylistApplied {
    pub tab: PlaylistId,
    pub created: bool,
    pub inserted: usize,
}

/// An observed playlist destination, tied to its originating player. Media
/// probing runs outside the player lock, between planning and publication.
pub struct IncomingPlaylist<'a> {
    player: &'a Player,
    destination: Destination,
    mode: IncomingPlaylistMode,
    derived_name: bool,
}

struct ObservedTab {
    id: PlaylistId,
    revision: u64,
    duplicate_filter: bool,
    rows: Weak<[Entry]>,
}

impl ObservedTab {
    fn new(tab: &Tab) -> Self {
        Self {
            id: tab.data.id,
            revision: tab.data.revision,
            duplicate_filter: tab.duplicate_filter,
            rows: Arc::downgrade(&tab.data.entries),
        }
    }

    fn check(&self, state: &State) -> io::Result<PlaylistId> {
        let current = state.editable(self.id)?;
        if current.data.revision != self.revision
            || current.duplicate_filter != self.duplicate_filter
            || !self.rows.ptr_eq(&Arc::downgrade(&current.data.entries))
        {
            return Err(bad("incoming playlist changed during import; try again"));
        }
        Ok(self.id)
    }
}

enum Destination {
    Active(ObservedTab),
    Named {
        name: String,
        observed: Option<ObservedTab>,
    },
    New,
}

enum CommitTarget {
    Existing(PlaylistId),
    Create(String),
}

impl Player {
    /// Capture the exact destination before scanning files. Planning does
    /// not activate, create, empty or change any playlist.
    pub fn plan_incoming_playlist(
        &self,
        target: IncomingPlaylistTarget,
        mode: IncomingPlaylistMode,
    ) -> io::Result<IncomingPlaylist<'_>> {
        let state = self.lock();
        Self::ensure_open(&state)?;
        let destination = match target {
            IncomingPlaylistTarget::Active => {
                Destination::Active(ObservedTab::new(state.editable(state.active)?))
            }
            IncomingPlaylistTarget::Named(name) => {
                if name.trim().is_empty()
                    || name.len() > MAX_INCOMING_NAME_BYTES
                    || name.chars().any(char::is_control)
                {
                    return Err(bad("invalid incoming playlist name"));
                }
                let observed = named_playlist(&state, &name)?
                    .map(|id| state.editable(id).map(ObservedTab::new))
                    .transpose()?;
                Destination::Named { name, observed }
            }
            IncomingPlaylistTarget::New => Destination::New,
        };
        Ok(IncomingPlaylist {
            player: self,
            destination,
            mode,
            derived_name: false,
        })
    }
}

impl Player {
    /// Convert a chooser's captured tab/revision into a publication plan.
    /// Both this check and commit are guarded; probing between them is read-only.
    pub fn plan_open_media(
        &self,
        tab: PlaylistId,
        revision: u64,
    ) -> io::Result<IncomingPlaylist<'_>> {
        let plan = self.plan_incoming_playlist(
            IncomingPlaylistTarget::Active,
            IncomingPlaylistMode::Replace,
        )?;
        if !matches!(
            &plan.destination,
            Destination::Active(observed) if observed.id == tab && observed.revision == revision
        ) {
            return Err(bad(
                "the playlist changed while choosing files; open them again",
            ));
        }
        Ok(plan)
    }
}

impl Player {
    /// Append to the reviewed destination without activating it. The
    /// returned rows have fresh IDs in their final visible order.
    pub fn append_reviewed_tracks(
        &self,
        tab: PlaylistId,
        revision: u64,
        mut tracks: Vec<Track>,
    ) -> io::Result<Vec<Entry>> {
        let mut state = self.lock();
        let value = state.editable(tab)?;
        if value.data.revision != revision {
            return Err(bad("playlist changed; review its destination again"));
        }
        if tracks.len() > MAX_INCOMING_TRACKS {
            return Err(bad("too many incoming tracks"));
        }
        if value.duplicate_filter {
            let mut seen: HashSet<_> = value
                .data
                .entries
                .iter()
                .map(|row| row.track.key.clone())
                .collect();
            tracks.retain(|track| seen.insert(track.key.clone()));
        }
        if tracks.is_empty() {
            return Ok(Vec::new());
        }
        let lower = state.next_id;
        lower
            .checked_add(tracks.len() as u64)
            .ok_or_else(|| io::Error::other("identifier space exhausted"))?;
        state.insert(tab, None, tracks, false)?;
        let rows = state.tabs[&tab]
            .data
            .entries
            .iter()
            .filter(|row| row.id.0 >= lower)
            .cloned()
            .collect();
        state.changed();
        Ok(rows)
    }
}

impl IncomingPlaylist<'_> {
    /// Name a newly created playlist from the common CUE sheet, album, or
    /// directory. Explicit Named and existing destinations are untouched.
    pub fn with_derived_name(mut self) -> Self {
        self.derived_name = true;
        self
    }

    /// Publish already validated playable rows. Never performs file I/O. An
    /// empty result, stale or ambiguous destination or failed preflight
    /// leaves the player untouched. Respect the destination's duplicate rule.
    pub fn commit(self, tracks: Vec<Track>) -> io::Result<IncomingPlaylistApplied> {
        self.commit_with_entries(tracks).map(|(applied, _)| applied)
    }

    /// Atomically publish media and identify precisely the inserted
    /// occurrences for any subsequent Play or Enqueue UI intent.
    pub fn commit_with_entries(
        self,
        mut tracks: Vec<Track>,
    ) -> io::Result<(IncomingPlaylistApplied, Vec<Entry>)> {
        if tracks.is_empty() {
            return Err(bad("no playable incoming tracks"));
        }
        if tracks.len() > MAX_INCOMING_TRACKS {
            return Err(bad("too many incoming tracks"));
        }
        let mut state = self.player.lock();
        Player::ensure_open(&state)?;
        let target = if self.derived_name && matches!(self.destination, Destination::New) {
            CommitTarget::Create(unique_playlist_title(
                &state,
                common_source_title(&tracks).as_deref(),
            ))
        } else {
            self.destination.resolve(&state)?
        };
        let replace = self.mode != IncomingPlaylistMode::Append;
        if let CommitTarget::Existing(id) = &target {
            let value = state.editable(*id)?;
            if value.duplicate_filter {
                let known: HashSet<_> = if replace {
                    HashSet::new()
                } else {
                    value
                        .data
                        .entries
                        .iter()
                        .map(|entry| &entry.track.key)
                        .collect()
                };
                let mut added = HashSet::new();
                tracks
                    .retain(|track| !known.contains(&track.key) && added.insert(track.key.clone()));
            }
            if tracks.is_empty() {
                // No new occurrences passed this tab's append filter.
                return Ok((
                    IncomingPlaylistApplied {
                        tab: *id,
                        created: false,
                        inserted: 0,
                    },
                    Vec::new(),
                ));
            }
        }

        let created = matches!(&target, CommitTarget::Create(_));
        if created && state.tabs.len() >= session::MAX_SESSION_TABS {
            return Err(bad("too many playlists"));
        }
        let inserted = tracks.len();
        // Reserve the full identifier range before changing anything. The
        // allocator cannot partially insert a batch at the end of its range.
        let ids = u64::try_from(inserted + usize::from(created))
            .map_err(|_| bad("incoming playlist exceeds identifier space"))?;
        state
            .next_id
            .checked_add(ids)
            .ok_or_else(|| io::Error::other("identifier space exhausted"))?;

        let lower = state.next_id + u64::from(created);
        let tab = match target {
            CommitTarget::Existing(id) => {
                // Match the in-window legacy clear+add queue scope, without
                // affecting unrelated entries. Playlist Undo does not undo
                // this independent playback-queue edit.
                let removed =
                    if self.mode == IncomingPlaylistMode::Replace && !state.queue.is_empty() {
                        state
                            .editable(id)?
                            .data
                            .entries
                            .iter()
                            .map(|entry| entry.id)
                            .collect::<HashSet<_>>()
                    } else {
                        HashSet::new()
                    };
                state.insert(id, None, tracks, replace)?;
                state.queue.retain(|entry| !removed.contains(entry));
                id
            }
            CommitTarget::Create(title) => {
                let id = PlaylistId(state.id()?);
                let entries = state.new_entries(tracks)?;
                let empty = Tab::new(id, title);
                let mut filled = empty.clone();
                filled.manual = entries.iter().map(|row| row.id).collect();
                filled.replace(entries);
                state.tabs.insert(id, filled);
                state.remember([(id, empty)]);
                id
            }
        };
        if self.mode == IncomingPlaylistMode::ReplaceAndPlay {
            // There was at least one accepted row. Start the first row in
            // the resulting order, without using or consuming the queue.
            if let Some(first) = state
                .tabs
                .get(&tab)
                .and_then(|tab| tab.data.entries.first())
                .cloned()
            {
                state.start_entry(tab, first);
            }
        } else {
            state.active = tab;
        }
        state.startup_focus = None;
        state.changed();
        let inserted_rows = state.tabs[&tab]
            .data
            .entries
            .iter()
            .filter(|row| row.id.0 >= lower)
            .cloned()
            .collect();
        Ok((
            IncomingPlaylistApplied {
                tab,
                created,
                inserted,
            },
            inserted_rows,
        ))
    }
}

impl Destination {
    fn resolve(self, state: &State) -> io::Result<CommitTarget> {
        match self {
            Self::Active(observed) => {
                if state.active != observed.id {
                    return Err(bad("the active playlist changed during import; try again"));
                }
                Ok(CommitTarget::Existing(observed.check(state)?))
            }
            Self::Named { name, observed } => match (named_playlist(state, &name)?, observed) {
                (Some(id), Some(observed)) if id == observed.id => {
                    Ok(CommitTarget::Existing(observed.check(state)?))
                }
                (None, None) => Ok(CommitTarget::Create(name)),
                _ => Err(bad(
                    "the named incoming playlist changed during import; try again",
                )),
            },
            Self::New => Ok(CommitTarget::Create(unique_playlist_title(state, None))),
        }
    }
}

fn named_playlist(state: &State, name: &str) -> io::Result<Option<PlaylistId>> {
    let mut found = state.tabs.values().filter(|tab| tab.data.title == name);
    let first = found.next().map(|tab| tab.data.id);
    if found.next().is_some() {
        return Err(bad("the incoming playlist name is ambiguous"));
    }
    Ok(first)
}

fn common_source_title(tracks: &[Track]) -> Option<String> {
    fn common<'a>(
        tracks: &'a [Track],
        value: impl Fn(&'a Track) -> Option<&'a str>,
    ) -> Option<&'a str> {
        let (head, rest) = tracks.split_first()?;
        let first = value(head)?.trim();
        if first.is_empty()
            || first.len() > MAX_INCOMING_NAME_BYTES
            || first.chars().any(char::is_control)
        {
            return None;
        }
        rest.iter()
            .all(|track| value(track).map(str::trim) == Some(first))
            .then_some(first)
    }
    let filepath_name = |uri: &str| {
        let path = ddb_vfs::local_path(uri).ok()?;
        path.file_stem()?.to_str().map(ToOwned::to_owned)
    };
    if let Some(sheet) = common(tracks, |track| {
        track
            .cue
            .as_ref()
            .filter(|cue| !cue.embedded)
            .map(|cue| cue.sheet_uri.as_str())
    }) {
        if let Some(title) = filepath_name(sheet) {
            return Some(title);
        }
    }
    if let Some(album) = common(tracks, |track| {
        track.tags.get("album")?.first().map(String::as_str)
    }) {
        return Some(album.to_owned());
    }
    let folder = |track: &Track| {
        let path = ddb_vfs::local_path(&track.key.uri).ok()?;
        let parent = path.parent()?;
        parent
            .file_name()?
            .to_str()
            .map(|name| (parent.to_owned(), name.to_owned()))
    };
    let (head, rest) = tracks.split_first()?;
    let (dir, name) = folder(head)?;
    rest.iter()
        .all(|track| folder(track).is_some_and(|(folder, _)| folder == dir))
        .then_some(name)
}

fn unique_playlist_title(state: &State, derived: Option<&str>) -> String {
    let base = derived
        .filter(|name| {
            !name.trim().is_empty()
                && name.len() <= MAX_INCOMING_NAME_BYTES
                && !name.chars().any(char::is_control)
        })
        .unwrap_or("New Playlist");
    let titles: HashSet<_> = state
        .tabs
        .values()
        .map(|tab| tab.data.title.to_ascii_lowercase())
        .collect();
    if !titles.contains(&base.to_ascii_lowercase()) {
        return base.into();
    }
    for number in 1..=titles.len() {
        let title = format!("{base} ({number})");
        if !titles.contains(&title.to_ascii_lowercase()) {
            return title;
        }
    }
    // The base and all numbered candidates cannot simultaneously be in a
    // set with only that many entries.
    unreachable!("one more candidate than existing titles")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracks(names: &[&str]) -> Vec<Track> {
        names
            .iter()
            .map(|&name| ddb_playlist::uri_track(name))
            .collect()
    }

    fn rows(player: &Player, id: PlaylistId) -> TabSnapshot {
        player
            .snapshot()
            .tabs
            .iter()
            .find(|tab| tab.id == id)
            .unwrap()
            .clone()
    }

    fn add(player: &Player, tab: PlaylistId, names: &[&str]) -> io::Result<()> {
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: tracks(names),
        })
    }

    fn named(title: &str) -> IncomingPlaylistTarget {
        IncomingPlaylistTarget::Named(title.into())
    }

    #[test]
    fn incoming_append_targets_a_named_playlist_without_starting_or_enqueuing() -> io::Result<()> {
        let player = Player::new();
        let first = player.snapshot().active.unwrap();
        add(&player, first, &["/test/now.flac", "/test/queued.flac"])?;
        let inbox = player.create_tab("Inbox")?;
        add(&player, inbox, &["/test/existing.flac"])?;
        let existing = rows(&player, inbox).entries[0].id;
        let originals = rows(&player, first);
        player.apply(Command::PlayEntry(originals.entries[0].id))?;
        player.enqueue(&[originals.entries[1].id, existing])?;
        let before = player.snapshot();
        let plan = player.plan_incoming_playlist(named("Inbox"), IncomingPlaylistMode::Append)?;
        assert_eq!(player.snapshot(), before);
        let applied = plan.commit(tracks(&["/test/incoming.flac"]))?;
        assert_eq!(
            applied,
            IncomingPlaylistApplied {
                tab: inbox,
                created: false,
                inserted: 1
            }
        );
        let appended = rows(&player, inbox);
        assert_eq!(appended.entries.len(), 2);
        assert_eq!(appended.entries[0].id, existing);
        assert_eq!(appended.entries[1].track.key.uri, "/test/incoming.flac");
        let after = player.snapshot();
        assert_eq!(after.active, Some(inbox));
        assert_eq!(after.playhead, before.playhead);
        assert_eq!(after.playing, before.playing);
        assert_eq!(after.queue, before.queue);
        assert_eq!(rows(&player, first), originals);

        // Respect the existing tab's duplicate setting without dirtying or
        // replaying a playlist when every input is already present.
        player.set_playlist_rules(inbox, false, true)?;
        let unchanged = player.snapshot();
        let result = player
            .plan_incoming_playlist(named("Inbox"), IncomingPlaylistMode::Append)?
            .commit(tracks(&["/test/incoming.flac"]))?;
        assert_eq!(result.inserted, 0);
        assert_eq!(player.snapshot(), unchanged);

        let replaced = player
            .plan_incoming_playlist(named("Inbox"), IncomingPlaylistMode::ReplaceAndPlay)?
            .commit(tracks(&["/test/new-first.flac", "/test/new-second.flac"]))?;
        assert_eq!(replaced.inserted, 2);
        let after = player.snapshot();
        let new_rows = rows(&player, inbox);
        assert_eq!(new_rows.entries[0].track.key.uri, "/test/new-first.flac");
        assert_eq!(after.playhead.entry, Some(new_rows.entries[0].id));
        assert_eq!(after.playhead.status, PlaybackStatus::Buffering);
        // A deleted Inbox row is absent from the live queue, not replaced by
        // the incoming row that just started. Undo restores its exact slot.
        assert_eq!(after.queue.as_ref(), &[originals.entries[1].id]);
        player.apply(Command::Undo)?;
        assert_eq!(rows(&player, inbox).entries, appended.entries);
        assert_eq!(player.snapshot().queue, before.queue);
        assert_eq!(rows(&player, first), originals);
        Ok(())
    }

    #[test]
    fn reviewed_open_replaces_only_its_tab_without_play_and_guards_empty_or_stale() -> io::Result<()>
    {
        let player = Player::new();
        let other = player.snapshot().active.unwrap();
        add(&player, other, &["/test/control.flac"])?;
        let control = rows(&player, other);
        let tab = player.create_tab("Open here")?;
        add(&player, tab, &["/test/old.flac", "/test/old.flac"])?;
        let old = rows(&player, tab);
        let queued = control.entries[0].id;
        player.enqueue(&[old.entries[1].id, queued, old.entries[0].id])?;

        let before = player.snapshot();
        assert!(player.plan_open_media(other, control.revision).is_err());
        assert!(player
            .plan_open_media(tab, old.revision)?
            .commit(Vec::new())
            .is_err());
        assert_eq!(player.snapshot(), before);

        let stale = player.plan_open_media(tab, old.revision)?;
        add(&player, tab, &["/test/during-probe.flac"])?;
        let edited = rows(&player, tab);
        let before = player.snapshot();
        assert!(stale.commit(tracks(&["/test/replacement.dsf"])).is_err());
        assert_eq!(player.snapshot(), before);

        let applied = player
            .plan_open_media(tab, edited.revision)?
            .commit(tracks(&["/test/replacement.dsf", "/test/new.flac"]))?;
        assert_eq!(applied.inserted, 2);
        let opened = rows(&player, tab);
        assert_eq!(opened.entries[0].track.key.uri, "/test/replacement.dsf");
        assert_eq!(opened.entries[1].track.key.uri, "/test/new.flac");
        let after = player.snapshot();
        assert_eq!(after.playhead, before.playhead);
        assert_eq!(after.playing, before.playing);
        assert_eq!(after.queue.as_ref(), &[queued]);
        assert_eq!(rows(&player, other), control);
        player.apply(Command::Undo)?;
        assert_eq!(rows(&player, tab).entries, edited.entries);
        player.apply(Command::Redo)?;
        assert_eq!(rows(&player, tab).entries, opened.entries);
        assert_eq!(player.snapshot().queue.as_ref(), &[queued]);
        Ok(())
    }

    #[test]
    fn incoming_empty_or_stale_import_never_retargets_or_clears() -> io::Result<()> {
        let player = Player::new();
        let first = player.snapshot().active.unwrap();
        add(&player, first, &["/test/preserved.flac"])?;
        let original = player.snapshot();
        for target in [
            IncomingPlaylistTarget::Active,
            named("Absent"),
            IncomingPlaylistTarget::New,
        ] {
            let plan =
                player.plan_incoming_playlist(target, IncomingPlaylistMode::ReplaceAndPlay)?;
            assert!(plan.commit(Vec::new()).is_err());
            assert_eq!(player.snapshot(), original);
        }

        let plan = player.plan_incoming_playlist(
            IncomingPlaylistTarget::Active,
            IncomingPlaylistMode::ReplaceAndPlay,
        )?;
        let second = player.create_tab("Other")?;
        add(&player, second, &["/test/other.flac"])?;
        let changed = player.snapshot();
        assert!(plan.commit(tracks(&["/test/incoming.flac"])).is_err());
        assert_eq!(player.snapshot(), changed);
        let plan = player.plan_incoming_playlist(
            IncomingPlaylistTarget::Active,
            IncomingPlaylistMode::ReplaceAndPlay,
        )?;
        add(&player, second, &["/test/arrived-during-probe.flac"])?;
        let changed = player.snapshot();
        assert!(plan.commit(tracks(&["/test/incoming.flac"])).is_err());
        assert_eq!(player.snapshot(), changed);

        let plan =
            player.plan_incoming_playlist(named("Absent"), IncomingPlaylistMode::ReplaceAndPlay)?;
        let appeared = player.create_tab("Absent")?;
        add(&player, appeared, &["/test/arrived.flac"])?;
        let changed = player.snapshot();
        assert!(plan.commit(tracks(&["/test/incoming.flac"])).is_err());
        assert_eq!(player.snapshot(), changed);
        let plan =
            player.plan_incoming_playlist(named("Absent"), IncomingPlaylistMode::ReplaceAndPlay)?;
        player.rename_tab(appeared, "Renamed".into())?;
        let changed = player.snapshot();
        assert!(plan.commit(tracks(&["/test/incoming.flac"])).is_err());
        assert_eq!(player.snapshot(), changed);
        Ok(())
    }

    #[test]
    fn incoming_rejects_locked_smart_or_ambiguous_names_and_creates_only_unique_new_tabs(
    ) -> io::Result<()> {
        let player = Player::new();
        let first = player.snapshot().active.unwrap();
        let locked = player.create_tab("Locked")?;
        add(&player, locked, &["/test/owned.flac"])?;
        let names = [IncomingPlaylistTarget::Active, named("Locked")];
        let planned =
            player.plan_incoming_playlist(named("Locked"), IncomingPlaylistMode::ReplaceAndPlay)?;
        player.set_playlist_rules(locked, true, false)?;
        let locked_snapshot = player.snapshot();
        assert!(planned.commit(tracks(&["/test/incoming.flac"])).is_err());
        for target in names {
            assert!(player
                .plan_incoming_playlist(target, IncomingPlaylistMode::Append)
                .is_err());
        }
        assert_eq!(player.snapshot(), locked_snapshot);
        player.create_smart_tab(crate::smart_playlist::Definition::new(
            "Smart",
            r#"genre HAS "Jazz""#,
        )?)?;
        for target in [IncomingPlaylistTarget::Active, named("Smart")] {
            assert!(player
                .plan_incoming_playlist(target, IncomingPlaylistMode::Append)
                .is_err());
        }
        player.create_tab("Ambiguous")?;
        player.create_tab("Ambiguous")?;
        let ambiguous = player.snapshot();
        assert!(player
            .plan_incoming_playlist(named("Ambiguous"), IncomingPlaylistMode::ReplaceAndPlay)
            .is_err());
        assert_eq!(player.snapshot(), ambiguous);

        player.rename_tab(first, "new playlist".into())?;
        let before = player.snapshot();
        let one = player
            .plan_incoming_playlist(IncomingPlaylistTarget::New, IncomingPlaylistMode::Append)?
            .commit(tracks(&["/test/incoming.flac"]))?;
        let two = player
            .plan_incoming_playlist(IncomingPlaylistTarget::New, IncomingPlaylistMode::Append)?
            .commit(tracks(&["/test/incoming.flac"]))?;
        assert!(one.created && two.created);
        assert_ne!(one.tab, two.tab);
        assert_eq!(rows(&player, one.tab).title, "New Playlist (1)");
        assert_eq!(rows(&player, two.tab).title, "New Playlist (2)");
        assert_eq!(player.snapshot().active, Some(two.tab));
        assert_eq!(player.snapshot().playhead, before.playhead);
        assert_eq!(player.snapshot().queue, before.queue);
        let case_sensitive = player
            .plan_incoming_playlist(named("inbox"), IncomingPlaylistMode::Append)?
            .commit(tracks(&["/test/incoming.flac"]))?;
        assert!(case_sensitive.created);
        assert_eq!(rows(&player, case_sensitive.tab).title, "inbox");
        let alias = player
            .plan_incoming_playlist(named("Inbox"), IncomingPlaylistMode::Append)?
            .commit(tracks(&["/test/incoming.flac"]))?;
        assert!(alias.created);
        assert_ne!(alias.tab, case_sensitive.tab);

        let plan = player
            .plan_incoming_playlist(IncomingPlaylistTarget::New, IncomingPlaylistMode::Append)?;
        player.lock().next_id = u64::MAX - 1;
        let before = player.snapshot();
        assert!(plan.commit(tracks(&["/test/incoming.flac"])).is_err());
        assert_eq!(player.snapshot(), before);
        assert_eq!(player.lock().next_id, u64::MAX - 1);
        Ok(())
    }
}
