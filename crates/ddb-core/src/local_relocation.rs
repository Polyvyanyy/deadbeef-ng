//! Read-only validation and one atomic playlist edit for a moved media folder.
use super::*;
use ddb_plugin_api::TrackRange;
use std::{fs, io::Read, path::Component};

const PATH_LIMIT: usize = 4096;
const PLAN_TEXT_LIMIT: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalRelocationScope {
    Active { tab: PlaylistId, revision: u64 },
    All { active: PlaylistId, revision: u64 },
}

impl LocalRelocationScope {
    fn active(self) -> (PlaylistId, u64) {
        match self {
            Self::Active { tab, revision } => (tab, revision),
            Self::All { active, revision } => (active, revision),
        }
    }

    fn includes(self, id: PlaylistId) -> bool {
        match self {
            Self::Active { tab, .. } => id == tab,
            Self::All { .. } => true,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LocalRelocationRow {
    pub tab: PlaylistId,
    pub entry: EntryId,
    pub before: Arc<Track>,
    pub destination: PathBuf,
}

#[derive(Debug)]
pub struct LocalRelocationPlan {
    scope: LocalRelocationScope,
    observed: Vec<ObservedTab>,
    rows: Vec<LocalRelocationRow>,
    files: BTreeMap<PathBuf, CueSourceStamp>,
}

impl LocalRelocationPlan {
    pub fn rows(&self) -> &[LocalRelocationRow] {
        &self.rows
    }
}

#[derive(Debug)]
struct ObservedTab {
    id: PlaylistId,
    revision: u64,
    rows: Arc<[Entry]>,
    locked: bool,
    smart: bool,
}

impl ObservedTab {
    fn new(tab: &Tab) -> Self {
        Self {
            id: tab.data.id,
            revision: tab.data.revision,
            rows: tab.data.entries.clone(),
            locked: tab.locked,
            smart: tab.smart.is_some(),
        }
    }

    fn matches(&self, current: &Tab) -> bool {
        self.id == current.data.id
            && self.revision == current.data.revision
            && self.locked == current.locked
            && self.smart == current.smart.is_some()
            && Arc::ptr_eq(&self.rows, &current.data.entries)
    }
}

fn path_text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .filter(|text| text.len() <= PATH_LIMIT && !text.chars().any(char::is_control))
        .ok_or_else(|| bad("relocation requires a bounded local UTF-8 path"))
}

fn absolute(path: &Path) -> io::Result<PathBuf> {
    path_text(path)?;
    if !path.is_absolute()
        || path
            .components()
            .any(|part| !matches!(part, Component::RootDir | Component::Normal(_)))
    {
        return Err(bad(
            "relocation needs an absolute local path without parent components",
        ));
    }
    Ok(path.components().collect())
}

fn active_scope(state: &State, scope: LocalRelocationScope) -> io::Result<()> {
    Player::ensure_open(state)?;
    let (active, revision) = scope.active();
    if state.active != active || state.editable(active)?.data.revision != revision {
        return Err(bad("the active playlist changed; preview relocation again"));
    }
    if state.playhead.status != PlaybackStatus::Stopped || state.playing.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "stop playback before relocating playlist paths",
        ));
    }
    Ok(())
}

fn check_scope(state: &State, plan: &LocalRelocationPlan) -> io::Result<()> {
    active_scope(state, plan.scope)?;
    let current = state
        .tabs
        .iter()
        .filter(|(id, _)| plan.scope.includes(**id));
    if current.clone().count() != plan.observed.len()
        || current
            .zip(&plan.observed)
            .any(|((_, tab), expected)| !expected.matches(tab))
    {
        return Err(bad("a playlist changed; preview relocation again"));
    }
    if state
        .resume
        .is_some_and(|resume| plan.rows.iter().any(|row| row.entry == resume.entry))
    {
        return Err(bad(
            "clear the saved playback position before relocating that track",
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn open_destination(path: &Path) -> io::Result<(fs::File, CueSourceStamp)> {
    let parent = path
        .parent()
        .ok_or_else(|| bad("missing relocation destination directory"))?;
    let name = path
        .file_name()
        .ok_or_else(|| bad("missing relocation destination filename"))?;
    let directory = ddb_vfs::GuardedLocalDirectory::open_absolute(parent)?;
    let source = directory.open_regular(name)?;
    let stamp = CueSourceStamp::from_open_metadata(&source.metadata()?)?;
    Ok((source, stamp))
}

#[cfg(not(target_os = "linux"))]
fn open_destination(_path: &Path) -> io::Result<(fs::File, CueSourceStamp)> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "guarded local relocation requires Linux",
    ))
}

fn inspect_destination(path: &Path) -> io::Result<(CueSourceStamp, u32)> {
    let (mut media, stamp) = open_destination(path)?;
    let mut magic = [0; 4];
    media.read_exact(&mut magic)?;
    let supported = path
        .extension()
        .and_then(|suffix| suffix.to_str())
        .is_some_and(|suffix| {
            (suffix.eq_ignore_ascii_case("flac") && &magic == b"fLaC")
                || (suffix.eq_ignore_ascii_case("dsf") && &magic == b"DSD ")
        });
    if !supported {
        return Err(bad(
            "relocation needs a whole local FLAC or DSF destination of the same type",
        ));
    }
    let metadata = ddb_tags::read(media, &ddb_tags::Options::default())?;
    let rate = metadata
        .sample_rate
        .filter(|rate| *rate != 0)
        .ok_or_else(|| bad("relocation destination has no readable sample rate"))?;
    if open_destination(path)?.1 != stamp {
        return Err(bad("relocation destination changed while reading it"));
    }
    Ok((stamp, rate))
}

impl Player {
    /// Preview the folder move against exact playlist revisions, then inspect
    /// the matching destination files without holding the player lock. A
    /// missing original file is normal; the destination must be readable.
    pub fn preview_local_relocation(
        &self,
        scope: LocalRelocationScope,
        from: &Path,
        to: &Path,
    ) -> io::Result<LocalRelocationPlan> {
        let from = absolute(from)?;
        let to = absolute(to)?;
        let observed: Vec<_> = {
            let state = self.lock();
            active_scope(&state, scope)?;
            state
                .tabs
                .iter()
                .filter(|(id, _)| scope.includes(**id))
                .map(|(_, tab)| ObservedTab::new(tab))
                .collect()
        };
        let mut plan = LocalRelocationPlan {
            scope,
            observed,
            rows: Vec::new(),
            files: BTreeMap::new(),
        };
        let mut text_bytes = 0;
        for tab in &plan.observed {
            for row in tab.rows.iter() {
                let Ok(path) = ddb_vfs::local_path(&row.track.key.uri) else {
                    // A physical folder cannot contain URLs or archive members.
                    continue;
                };
                let Ok(tail) = path.strip_prefix(&from) else {
                    continue;
                };
                let path = absolute(&path)?;
                let destination = absolute(&to.join(tail))?;
                if destination == path {
                    continue;
                }
                if tab.locked || tab.smart {
                    return Err(bad("a matching track is in a locked or smart playlist"));
                }
                if row.track.cue.is_some()
                    || row.track.key.stream.is_some()
                    || row.track.key.range != TrackRange::default()
                {
                    return Err(bad(
                        "relocation cannot change a CUE, chapter or ranged track",
                    ));
                }
                if tail.as_os_str().is_empty() {
                    return Err(bad(
                        "choose source and destination folders, not a media file",
                    ));
                }
                text_bytes += path_text(&destination)?.len();
                if text_bytes > PLAN_TEXT_LIMIT || plan.rows.len() == MAX_PLAYLIST_SELECTION_MARKS {
                    return Err(bad("relocation exceeds the reviewed playlist size limit"));
                }
                plan.rows.push(LocalRelocationRow {
                    tab: tab.id,
                    entry: row.id,
                    before: row.track.clone(),
                    destination,
                });
            }
        }
        {
            let state = self.lock();
            check_scope(&state, &plan)?;
        }
        let mut rates = BTreeMap::new();
        for row in &plan.rows {
            use std::collections::btree_map::Entry as FileEntry;
            let rate = match rates.entry(row.destination.as_path()) {
                FileEntry::Occupied(seen) => *seen.get(),
                FileEntry::Vacant(new) => {
                    let (stamp, rate) = inspect_destination(&row.destination)?;
                    plan.files.insert(row.destination.clone(), stamp);
                    *new.insert(rate)
                }
            };
            if row
                .before
                .sample_rate
                .is_some_and(|expected| expected != rate)
            {
                return Err(bad(
                    "relocated file does not match the recorded sample rate",
                ));
            }
        }
        Ok(plan)
    }

    /// Relink all reviewed rows without moving, modifying or creating source
    /// files. Recheck destinations before locking; this detects observed
    /// changes but does not lock another process out of the media filesystem.
    pub fn apply_local_relocation(&self, plan: &LocalRelocationPlan) -> io::Result<usize> {
        check_scope(&self.lock(), plan)?;
        for (path, expected) in &plan.files {
            if &open_destination(path)?.1 != expected {
                return Err(bad("relocation destination changed; preview it again"));
            }
        }
        let mut state = self.lock();
        check_scope(&state, plan)?;
        if plan.rows.is_empty() {
            return Ok(0);
        }
        let mut replacements: BTreeMap<PlaylistId, BTreeMap<EntryId, Arc<Track>>> = BTreeMap::new();
        for row in &plan.rows {
            let mut track = (*row.before).clone();
            // Absolute local paths are the canonical internal playback form.
            track.key.uri = path_text(&row.destination)?.to_owned();
            replacements
                .entry(row.tab)
                .or_default()
                .insert(row.entry, Arc::new(track));
        }
        let before = replacements
            .keys()
            .map(|&id| state.editable(id).map(|tab| (id, tab.clone())))
            .collect::<io::Result<Vec<_>>>()?;
        for (id, tracks) in replacements {
            if let Some(tab) = state.tabs.get_mut(&id) {
                if tab.refresh_tracks(&tracks) {
                    tab.data.revision = tab.data.revision.wrapping_add(1);
                }
            }
        }
        // The origin signature includes TrackKey, so Save/Undo/Redo see the
        // changed path without marking a clean restored origin dirty.
        state.remember_edit(before, true);
        state.changed();
        Ok(plan.rows.len())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    const FLAC: &[u8] = include_bytes!("../../../tests/fixtures/fixed.flac");

    fn dsf() -> Vec<u8> {
        let mut out = vec![0; 96];
        out[..4].copy_from_slice(b"DSD ");
        out[4..12].copy_from_slice(&28u64.to_le_bytes());
        out[12..20].copy_from_slice(&96u64.to_le_bytes());
        out[28..32].copy_from_slice(b"fmt ");
        out[32..40].copy_from_slice(&52u64.to_le_bytes());
        out[40..44].copy_from_slice(&1u32.to_le_bytes());
        out[48..52].copy_from_slice(&2u32.to_le_bytes());
        out[52..56].copy_from_slice(&2u32.to_le_bytes());
        out[56..60].copy_from_slice(&2_822_400u32.to_le_bytes());
        out[60..64].copy_from_slice(&1u32.to_le_bytes());
        out[64..72].copy_from_slice(&16u64.to_le_bytes());
        out[72..76].copy_from_slice(&2u32.to_le_bytes());
        out[80..84].copy_from_slice(b"data");
        out[84..92].copy_from_slice(&16u64.to_le_bytes());
        out[92..].copy_from_slice(&[0x69, 0x69, 0x96, 0x96]);
        out
    }

    fn insert(player: &Player, tab: PlaylistId, paths: &[PathBuf]) -> io::Result<()> {
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: paths
                .iter()
                .map(|path| ddb_playlist::uri_track(path.to_str().unwrap()))
                .collect(),
        })
    }

    fn all(player: &Player) -> LocalRelocationScope {
        let snapshot = player.snapshot();
        let active = snapshot.active.unwrap();
        let revision = snapshot
            .tabs
            .iter()
            .find(|tab| tab.id == active)
            .unwrap()
            .revision;
        LocalRelocationScope::All { active, revision }
    }

    #[test]
    fn relocates_exact_local_flac_and_dsf_rows_in_one_edit_without_touching_files() -> io::Result<()>
    {
        let tmp = tempfile::tempdir()?;
        let root = fs::canonicalize(tmp.path())?;
        let from = root.join("old");
        let other_root = root.join("old-backup");
        let to = root.join("new");
        fs::create_dir_all(to.join("sub"))?;
        fs::write(to.join("sub/a.flac"), FLAC)?;
        fs::write(to.join("b.dsf"), dsf())?;
        let player = Player::new();
        let left = player.snapshot().active.unwrap();
        let right = player.create_tab("Second")?;
        insert(
            &player,
            left,
            &[
                from.join("sub/a.flac"),
                other_root.join("a.flac"),
                from.join("sub/a.flac"),
            ],
        )?;
        insert(&player, right, &[from.join("b.dsf")])?;
        let a = player.snapshot().tabs[0].entries[0].id;
        let a2 = player.snapshot().tabs[0].entries[2].id;
        let b = player.snapshot().tabs[1].entries[0].id;
        player.apply(Command::Select {
            tab: left,
            entries: vec![a2],
        })?;
        player.enqueue(&[b, a2, a])?;
        let origin = root.join("left.json");
        player.save_playlist(left, Some(&origin), false, false)?;
        let original_playlist = fs::read(&origin)?;
        let before = player.snapshot();
        if let LocalRelocationScope::All {
            active: tab,
            revision,
        } = all(&player)
        {
            let active_only = player.preview_local_relocation(
                LocalRelocationScope::Active { tab, revision },
                &from,
                &to,
            )?;
            assert_eq!(
                active_only
                    .rows()
                    .iter()
                    .map(|row| row.entry)
                    .collect::<Vec<_>>(),
                [a, a2]
            );
        }
        let plan = player.preview_local_relocation(all(&player), &from, &to)?;
        assert_eq!(
            plan.rows().iter().map(|row| row.entry).collect::<Vec<_>>(),
            [a, a2, b]
        );
        assert_eq!(plan.files.len(), 2);
        assert_eq!(player.apply_local_relocation(&plan)?, 3);
        let moved = player.snapshot();
        assert_eq!(moved.active, before.active);
        assert_eq!(moved.playhead, before.playhead);
        assert_eq!(moved.queue, [b, a2, a]);
        assert_eq!(moved.tabs[0].selected.as_ref(), &[a2]);
        assert_eq!(moved.tabs[0].entries[1], before.tabs[0].entries[1]);
        for row in plan.rows() {
            let tab = moved.tabs.iter().find(|tab| tab.id == row.tab).unwrap();
            let entry = tab
                .entries
                .iter()
                .find(|entry| entry.id == row.entry)
                .unwrap();
            assert_eq!(entry.track.key.uri, row.destination.to_str().unwrap());
            assert_eq!(entry.track.tags, row.before.tags);
        }
        assert!(player.playlist_dirty(left)?);
        assert!(player.apply_local_relocation(&plan).is_err());
        assert_eq!(player.snapshot(), moved);

        // Refreshing metadata at the destination must not transform Undo's
        // original URI or graft the new file's tags onto a different source.
        let fresh = TagMap::from([("title".into(), vec!["new source title".into()])]);
        assert_eq!(
            player.refresh_tags_for_entries_checked(
                left,
                moved.tabs[0].revision,
                &[(a, moved.tabs[0].entries[0].track.clone(), fresh.clone())],
            )?,
            1
        );
        player.apply(Command::PlayEntry(a))?;
        let buffering = player.snapshot();
        assert_eq!(
            player.apply(Command::Undo).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(player.snapshot(), buffering);
        player.apply(Command::Stop)?;
        player.apply(Command::Undo)?;
        let undone = player.snapshot();
        assert_eq!(undone.tabs[0].entries, before.tabs[0].entries);
        assert_eq!(undone.tabs[1].entries, before.tabs[1].entries);
        assert_eq!(undone.queue, before.queue);
        assert!(!player.playlist_dirty(left)?);
        player.apply(Command::Redo)?;
        let redone = player.snapshot();
        assert_eq!(redone.tabs[0].entries[0].track.tags, fresh);
        assert_eq!(redone.tabs[1].entries, moved.tabs[1].entries);
        assert!(player.playlist_dirty(left)?);
        assert_eq!(fs::read(&origin)?, original_playlist);
        assert_eq!(fs::read(to.join("sub/a.flac"))?, FLAC);
        assert_eq!(fs::read(to.join("b.dsf"))?, dsf());
        assert!(!from.exists());
        Ok(())
    }

    #[test]
    fn relocation_history_keeps_same_source_tags_and_the_latest_saved_binding() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = fs::canonicalize(tmp.path())?;
        let from = root.join("old");
        let to = root.join("new");
        fs::create_dir(&to)?;
        fs::write(to.join("a.flac"), FLAC)?;
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let stable = root.join("untouched/dsf.dsf");
        insert(&player, tab, &[from.join("a.flac"), stable])?;
        let saved = root.join("playlist.json");
        player.save_playlist(tab, Some(&saved), false, false)?;
        let plan = player.preview_local_relocation(all(&player), &from, &to)?;
        assert_eq!(player.apply_local_relocation(&plan)?, 1);

        let snapshot = player.snapshot();
        let row = &snapshot.tabs[0].entries[1];
        let tags = TagMap::from([("title".into(), vec!["same file's new tags".into()])]);
        assert_eq!(
            player.refresh_tags_for_entries_checked(
                tab,
                snapshot.tabs[0].revision,
                &[(row.id, row.track.clone(), tags.clone())],
            )?,
            1
        );
        player.apply(Command::Undo)?;
        let undone = player.snapshot();
        assert_eq!(
            undone.tabs[0].entries[0].track.key.uri,
            from.join("a.flac").to_str().unwrap()
        );
        assert_eq!(undone.tabs[0].entries[1].track.tags, tags);
        assert!(player.playlist_dirty(tab)?);

        // A Save at the same playlist pathname now records the new URI
        // baseline. Undo and Redo must not restore the older save binding.
        player.apply(Command::Redo)?;
        player.save_playlist(tab, None, false, false)?;
        let bytes = fs::read(&saved)?;
        assert!(!player.playlist_dirty(tab)?);
        player.apply(Command::Undo)?;
        assert!(player.playlist_dirty(tab)?);
        player.apply(Command::Redo)?;
        assert!(!player.playlist_dirty(tab)?);
        assert_eq!(player.snapshot().tabs[0].entries[1].track.tags, tags);
        assert_eq!(fs::read(&saved)?, bytes);
        Ok(())
    }

    #[test]
    fn refuses_missing_wrong_replaced_and_stale_destinations_without_partial_edits(
    ) -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = fs::canonicalize(tmp.path())?;
        let from = root.join("old");
        let to = root.join("new");
        fs::create_dir(&to)?;
        fs::write(to.join("a.flac"), FLAC)?;
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        insert(&player, tab, &[from.join("a.flac"), from.join("b.dsf")])?;
        let initial = player.snapshot();
        assert!(player
            .preview_local_relocation(all(&player), &from, &to)
            .is_err());
        fs::write(to.join("b.dsf"), FLAC)?;
        assert!(player
            .preview_local_relocation(all(&player), &from, &to)
            .is_err());
        assert_eq!(player.snapshot(), initial);
        fs::write(to.join("b.dsf"), dsf())?;

        let stale_file = player.preview_local_relocation(all(&player), &from, &to)?;
        let replacement = to.join("replacement.dsf");
        fs::write(&replacement, dsf())?;
        fs::rename(replacement, to.join("b.dsf"))?;
        assert!(player.apply_local_relocation(&stale_file).is_err());
        assert_eq!(player.snapshot(), initial);

        let stale_scope = player.preview_local_relocation(all(&player), &from, &to)?;
        player.create_tab("New tab")?;
        player.apply(Command::Select {
            tab,
            entries: Vec::new(),
        })?;
        let current = player.snapshot();
        assert!(player.apply_local_relocation(&stale_scope).is_err());
        assert_eq!(player.snapshot(), current);

        let no_match =
            player.preview_local_relocation(all(&player), &root.join("unrelated"), &to)?;
        assert!(no_match.rows().is_empty());
        assert_eq!(player.apply_local_relocation(&no_match)?, 0);
        assert_eq!(player.snapshot(), current);
        Ok(())
    }
}
