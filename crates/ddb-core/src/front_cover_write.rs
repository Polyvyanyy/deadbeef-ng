//! Explicit write receipts for one whole local FLAC playlist occurrence.
use super::*;
use ddb_plugin_api::TrackRange;
use ddb_tags::front_cover as tags;
pub use ddb_tags::front_cover::{
    CoverFormat, CoverImage, FrontCoverChange, FrontCoverCommit, FrontCoverEdit, FrontCoverInfo,
    MAX_COVER_INPUT_BYTES,
};

struct Target {
    entry: Entry,
    path: PathBuf,
}

pub struct FrontCoverPreview {
    target: Target,
    source: tags::FrontCoverPreview,
}

pub struct FrontCoverWritePlan {
    target: Target,
    plan: tags::FrontCoverPlan,
}

impl FrontCoverPreview {
    pub fn entry(&self) -> EntryId {
        self.target.entry.id
    }

    pub fn key(&self) -> &TrackKey {
        &self.target.entry.track.key
    }

    pub fn path(&self) -> &Path {
        &self.target.path
    }

    pub fn existing(&self) -> Option<FrontCoverInfo> {
        self.source.existing()
    }

    pub fn existing_image(&self) -> Option<CoverImage> {
        self.source.existing_image()
    }

    /// Stage an explicit add, replace or remove without writing the source.
    pub fn plan(self, edit: FrontCoverEdit) -> io::Result<FrontCoverWritePlan> {
        Ok(FrontCoverWritePlan {
            target: self.target,
            plan: self.source.plan(edit)?,
        })
    }
}

impl FrontCoverWritePlan {
    pub fn change(&self) -> FrontCoverChange {
        self.plan.change()
    }
}

impl Player {
    /// Inspect the exact occurrence selected by the caller. A later selection
    /// change never retargets this receipt. Call off UI and audio threads.
    pub fn preview_flac_front_cover(
        &self,
        entry: EntryId,
        key: &TrackKey,
    ) -> io::Result<FrontCoverPreview> {
        let path = local_target(key)?;
        let entry = {
            let state = self.lock();
            Self::ensure_open(&state)?;
            state
                .entry_matching(entry, key)
                .map(|(_, entry)| entry)
                .ok_or_else(|| bad("front-cover selection no longer matches its source"))?
        };
        let target = Target { entry, path };
        self.check_front_cover(&target)?;
        let mut track = (*target.entry.track).clone();
        track.key.uri = target
            .path
            .to_str()
            .ok_or_else(|| bad("front-cover source is not a UTF-8 path"))?
            .to_owned();
        let source = tags::preview(&track)?;
        self.check_front_cover(&target)?;
        Ok(FrontCoverPreview { target, source })
    }

    /// Commit one explicitly confirmed edit. No media I/O occurs while the
    /// player lock is held. Staging and replacement are guarded, not CAS.
    pub fn commit_flac_front_cover(
        &self,
        write: FrontCoverWritePlan,
    ) -> io::Result<FrontCoverCommit> {
        self.check_front_cover(&write.target)?;
        write
            .plan
            .commit_checked(|| self.check_front_cover(&write.target))
    }

    fn check_front_cover(&self, target: &Target) -> io::Result<()> {
        let (epoch, playing) = {
            let state = self.lock();
            Self::ensure_open(&state)?;
            (
                state.playhead.epoch,
                state.playing.as_ref().map(|row| row.track.clone()),
            )
        };
        // A currently playing occurrence can have reached the same regular
        // file through a different path. Never resolve a remote or archive URI.
        if playing
            .as_ref()
            .and_then(|track| ddb_vfs::local_path(&track.key.uri).ok())
            .is_some_and(|path| {
                path == target.path
                    || std::fs::canonicalize(path).is_ok_and(|path| path == target.path)
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "stop playback of this source before editing its front cover",
            ));
        }

        let state = self.lock();
        Self::ensure_open(&state)?;
        if state.playhead.epoch != epoch {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "playback changed during front-cover verification; preview again",
            ));
        }
        let key = &target.entry.track.key;
        let (_, entry) = state
            .entry_matching(target.entry.id, key)
            .filter(|(_, row)| Arc::ptr_eq(&row.track, &target.entry.track))
            .ok_or_else(|| bad("front-cover entry changed after preview"))?;
        if entry.track.cue.is_some()
            || key.stream.is_some()
            || key.range != TrackRange::default()
            || state.tabs.values().any(|tab| {
                tab.data.entries.iter().any(|row| {
                    row.id != entry.id && same_source(&row.track.key.uri, &key.uri, &target.path)
                })
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "front-cover editing requires an unshared whole local FLAC",
            ));
        }
        Ok(())
    }
}

fn local_target(key: &TrackKey) -> io::Result<PathBuf> {
    let uri = &key.uri;
    let file_url_has_suffix = uri
        .get(..5)
        .is_some_and(|part| part.eq_ignore_ascii_case("file:"))
        && uri.contains(['?', '#']);
    if uri.is_empty()
        || uri.len() > 8192
        || uri.chars().any(char::is_control)
        || file_url_has_suffix
    {
        return Err(bad("invalid local front-cover source location"));
    }
    let path = ddb_vfs::local_path(uri)?;
    if !path.is_absolute()
        || !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("flac"))
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "front-cover editing requires a whole local FLAC",
        ));
    }
    Ok(path)
}

/// All local media imports resolve their paths. Check these known occurrences,
/// including file URI spelling, without opening a potentially large catalog.
fn same_source(uri: &str, exact: &str, local: &Path) -> bool {
    uri == exact
        || if uri.starts_with('/') {
            Path::new(uri) == local
        } else {
            uri.get(..5)
                .is_some_and(|part| part.eq_ignore_ascii_case("file:"))
                && ddb_vfs::local_path(uri).is_ok_and(|path| path == local)
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    const AUDIO: &[u8] = b"synthetic audio after all metadata";

    fn fixture(path: &Path) -> io::Result<Vec<u8>> {
        let mut front = 3u32.to_be_bytes().to_vec();
        front.extend_from_slice(&9u32.to_be_bytes());
        front.extend_from_slice(b"image/gif");
        for value in [0u32, 1, 1, 8, 0, 3] {
            front.extend_from_slice(&value.to_be_bytes());
        }
        front.extend_from_slice(b"gif");
        let mut bytes = b"fLaC\x00\x00\x00\x22".to_vec();
        bytes.extend([0; 34]);
        bytes.push(0x86);
        bytes.extend_from_slice(&(front.len() as u32).to_be_bytes()[1..]);
        bytes.extend(front);
        bytes.extend_from_slice(AUDIO);
        fs::write(path, &bytes)?;
        Ok(bytes)
    }

    fn insert(player: &Player, tab: PlaylistId, track: Track) -> io::Result<Entry> {
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![track],
        })?;
        Ok(player
            .snapshot()
            .tabs
            .iter()
            .find(|row| row.id == tab)
            .unwrap()
            .entries
            .last()
            .unwrap()
            .clone())
    }

    #[test]
    fn front_cover_refuses_stale_occurrence_metadata_and_file_without_writing() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("one.flac");
        let original = fixture(&path)?;
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let track = ddb_playlist::uri_track(path.to_str().unwrap());
        let entry = insert(&player, tab, track.clone())?;

        let mut wrong = track.key.clone();
        wrong.range.end = Some(11);
        assert!(player.preview_flac_front_cover(entry.id, &wrong).is_err());
        let prepare = |entry: EntryId| player.preview_flac_front_cover(entry, &track.key);
        let preview = prepare(entry.id)?;
        assert_eq!(preview.entry(), entry.id);
        assert_eq!(preview.key(), &track.key);
        assert_eq!(preview.path(), &path);
        assert_eq!(preview.existing().unwrap().byte_len, 3);
        assert!(preview.existing_image().is_none());
        let edit = preview.plan(FrontCoverEdit::Remove)?;
        assert_eq!(edit.change(), FrontCoverChange::Remove);
        assert_eq!(fs::read(&path)?, original);
        player.refresh_tags_for_entries(&[(
            entry.id,
            TagMap::from([("title".to_owned(), vec!["Edited row".to_owned()])]),
        )]);
        assert!(player.commit_flac_front_cover(edit).is_err());

        let edit = prepare(entry.id)?.plan(FrontCoverEdit::Remove)?;
        player.remove_entries(tab, &[entry.id])?;
        let lookalike = insert(&player, tab, track.clone())?;
        assert_ne!(entry.id, lookalike.id);
        assert!(player.commit_flac_front_cover(edit).is_err());
        assert_eq!(fs::read(&path)?, original);

        let edit = prepare(lookalike.id)?.plan(FrontCoverEdit::Remove)?;
        let same_bytes = dir.path().join("new.flac");
        fs::write(&same_bytes, &original)?;
        fs::rename(same_bytes, &path)?;
        assert!(player.commit_flac_front_cover(edit).is_err());
        assert_eq!(fs::read(&path)?, original);

        let edit = prepare(lookalike.id)?.plan(FrontCoverEdit::Remove)?;
        let snapshot = player.snapshot();
        assert_eq!(
            player.commit_flac_front_cover(edit)?,
            FrontCoverCommit::Written
        );
        assert_eq!(player.snapshot(), snapshot);
        let mut expected = b"fLaC\x80\x00\x00\x22".to_vec();
        expected.extend([0; 34]);
        expected.extend_from_slice(AUDIO);
        assert_eq!(fs::read(&path)?, expected);
        Ok(())
    }

    #[test]
    fn front_cover_rechecks_shared_and_playing_sources() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("one.flac");
        let original = fixture(&path)?;
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let track = ddb_playlist::uri_track(path.to_str().unwrap());
        let one = insert(&player, tab, track.clone())?;
        let prepare = || player.preview_flac_front_cover(one.id, &track.key);
        let edit = prepare()?.plan(FrontCoverEdit::Remove)?;

        let other = player.create_tab("Shared")?;
        let mut cue = track.clone();
        cue.key.uri = format!("file://{}", path.display());
        cue.key.range = TrackRange::new(1, Some(100))?;
        let virtual_row = insert(&player, other, cue)?;
        assert_eq!(
            player
                .preview_flac_front_cover(virtual_row.id, &virtual_row.track.key)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(
            player.commit_flac_front_cover(edit).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        player.remove_entries(other, &[virtual_row.id])?;

        let edit = prepare()?.plan(FrontCoverEdit::Remove)?;
        let alias = dir.path().join("active.flac");
        symlink(&path, &alias)?;
        let playing = insert(
            &player,
            other,
            ddb_playlist::uri_track(alias.to_str().unwrap()),
        )?;
        player.apply(Command::PlayEntry(playing.id))?;
        assert_eq!(
            player.commit_flac_front_cover(edit).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(player.snapshot().playhead.entry, Some(playing.id));
        assert_eq!(fs::read(&path)?, original);
        Ok(())
    }
}
