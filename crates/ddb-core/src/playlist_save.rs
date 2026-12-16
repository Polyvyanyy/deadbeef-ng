//! Checked publication of the exact reviewed playlist, including its last
//! observed on-disk version. Disk conflict is not a playlist edit.
use super::*;
use std::fmt;

/// Authorizes a separate, new native JSON copy of the exact conflicted view.
/// It does not authorize overwriting any file.
#[derive(Clone, Debug)]
pub struct PlaylistSaveCopyReview {
    tab: PlaylistId,
    revision: u64,
    rows: Weak<[Entry]>,
    path: PathBuf,
    binding: Arc<()>,
}

#[derive(Clone, Debug)]
pub struct PlaylistSaveConflict {
    review: PlaylistSaveCopyReview,
    reason: &'static str,
}

impl PlaylistSaveConflict {
    pub fn path(&self) -> &Path {
        &self.review.path
    }

    pub fn reason(&self) -> &str {
        self.reason
    }

    pub fn review(&self) -> &PlaylistSaveCopyReview {
        &self.review
    }
}

impl fmt::Display for PlaylistSaveConflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {}. The original was not overwritten.",
            self.path().display(),
            self.reason
        )
    }
}

impl std::error::Error for PlaylistSaveConflict {}

#[cfg(target_os = "linux")]
struct BoundSaveOrigin {
    path: PathBuf,
    binding: Arc<()>,
    version: Option<ddb_playlist::PlaylistFileVersion>,
}

#[cfg(target_os = "linux")]
struct SaveScope {
    tab: PlaylistId,
    revision: u64,
    rows: Arc<[Entry]>,
    bound: Option<BoundSaveOrigin>,
}

#[cfg(target_os = "linux")]
impl SaveScope {
    fn capture(
        state: &State,
        id: PlaylistId,
        revision: u64,
        expected_origin: Option<&Path>,
    ) -> io::Result<Self> {
        Player::ensure_open(state)?;
        let tab = state
            .tabs
            .get(&id)
            .ok_or_else(|| bad("playlist was closed"))?;
        if tab.smart.is_some() {
            return Err(bad("convert the smart playlist before saving it as a file"));
        }
        if tab.data.revision != revision
            || tab.origin.as_ref().map(|origin| origin.path.as_path()) != expected_origin
        {
            return Err(bad(
                "playlist or its save destination changed; review and save again",
            ));
        }
        Ok(Self {
            tab: id,
            revision,
            rows: tab.data.entries.clone(),
            bound: tab.origin.as_ref().map(|origin| BoundSaveOrigin {
                path: origin.path.clone(),
                binding: origin.binding.clone(),
                version: origin.file_version.clone(),
            }),
        })
    }

    fn check(&self, state: &State, candidate: &Path, parent: Option<(u64, u64)>) -> io::Result<()> {
        Player::ensure_open(state)?;
        let tab = state
            .tabs
            .get(&self.tab)
            .ok_or_else(|| bad("playlist was closed"))?;
        let same_binding = match (&self.bound, &tab.origin) {
            (Some(bound), Some(origin)) => {
                bound.path == origin.path && Arc::ptr_eq(&bound.binding, &origin.binding)
            }
            (None, None) => true,
            _ => false,
        };
        if tab.smart.is_some()
            || !same_binding
            || tab.data.revision != self.revision
            || !Arc::ptr_eq(&self.rows, &tab.data.entries)
        {
            return Err(bad(
                "playlist or its save destination changed; review and save again",
            ));
        }
        if state.tabs.iter().any(|(id, other)| {
            *id != self.tab
                && other.origin.as_ref().is_some_and(|origin| {
                    origin.path == candidate
                        || parent.is_some_and(|parent| {
                            same_known_slot(
                                &origin.path,
                                origin.file_version.as_ref(),
                                candidate,
                                parent,
                            )
                        })
                })
        }) {
            return Err(bad("file is already bound to another playlist"));
        }
        Ok(())
    }

    fn is_bound_alias(&self, candidate: &Path, parent: (u64, u64)) -> bool {
        let Some(bound) = &self.bound else {
            return false;
        };
        if bound.path == candidate || bound.path.file_name() != candidate.file_name() {
            return false;
        }
        if bound.version.is_some() {
            return same_known_slot(&bound.path, bound.version.as_ref(), candidate, parent);
        }
        // The older session has no fingerprint. Never use the alternate name
        // as authority to rebaseline the same directory slot.
        let pinned = bound
            .path
            .parent()
            .and_then(|path| ddb_vfs::GuardedLocalDirectory::open_absolute(path).ok())
            .and_then(|dir| dir.identity().ok());
        pinned.is_none_or(|identity| identity == parent)
    }

    fn conflict(&self, reason: &'static str) -> io::Error {
        let bound = self.bound.as_ref().expect("only a bound save conflicts");
        io::Error::other(PlaylistSaveConflict {
            review: PlaylistSaveCopyReview {
                tab: self.tab,
                revision: self.revision,
                rows: Arc::downgrade(&self.rows),
                path: bound.path.clone(),
                binding: bound.binding.clone(),
            },
            reason,
        })
    }
}

impl Player {
    pub fn save_playlist(
        &self,
        id: PlaylistId,
        path: Option<&Path>,
        relative: bool,
        allow_lossy: bool,
    ) -> io::Result<()> {
        let (revision, origin) = {
            let state = self.lock();
            let tab = state
                .tabs
                .get(&id)
                .ok_or_else(|| bad("playlist was closed"))?;
            (
                tab.data.revision,
                tab.origin.as_ref().map(|origin| origin.path.clone()),
            )
        };
        self.save_playlist_checked(id, revision, origin.as_deref(), path, relative, allow_lossy)
    }

    pub fn save_playlist_checked(
        &self,
        id: PlaylistId,
        revision: u64,
        expected_origin: Option<&Path>,
        destination: Option<&Path>,
        relative: bool,
        allow_lossy: bool,
    ) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            let scope = SaveScope::capture(&self.lock(), id, revision, expected_origin)?;
            let candidate = checked_path(
                destination
                    .or(expected_origin)
                    .ok_or_else(|| bad("save as is required"))?,
            )?;
            self.publish_reviewed_save(scope, candidate, relative, allow_lossy, false)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (
                id,
                revision,
                expected_origin,
                destination,
                relative,
                allow_lossy,
            );
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "guarded playlist save requires Linux",
            ))
        }
    }

    pub fn save_conflicted_playlist_copy(
        &self,
        review: &PlaylistSaveCopyReview,
        destination: &Path,
    ) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            let candidate = checked_path(destination)?;
            if candidate == review.path
                || candidate
                    .extension()
                    .and_then(|s| s.to_str())
                    .is_none_or(|ext| !ext.eq_ignore_ascii_case("json"))
            {
                return Err(bad(
                    "choose a new, different JSON filename for the playlist copy",
                ));
            }
            let scope = SaveScope::capture(
                &self.lock(),
                review.tab,
                review.revision,
                Some(&review.path),
            )?;
            if !review.rows.ptr_eq(&Arc::downgrade(&scope.rows))
                || scope
                    .bound
                    .as_ref()
                    .is_none_or(|bound| !Arc::ptr_eq(&bound.binding, &review.binding))
            {
                return Err(bad(
                    "playlist changed since the save conflict; review and save again",
                ));
            }
            self.publish_reviewed_save(scope, candidate, false, false, true)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (review, destination);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "guarded playlist save requires Linux",
            ))
        }
    }

    #[cfg(target_os = "linux")]
    fn publish_reviewed_save(
        &self,
        scope: SaveScope,
        candidate: PathBuf,
        relative: bool,
        allow_lossy: bool,
        require_new: bool,
    ) -> io::Result<()> {
        scope.check(&self.lock(), &candidate, None)?;
        let bound = scope.bound.as_ref().filter(|bound| bound.path == candidate);
        if bound.is_some_and(|bound| bound.version.is_none()) {
            return Err(scope.conflict("The previously saved file version is unavailable"));
        }
        let current = ddb_playlist::GuardedPlaylistDestination::capture(&candidate, require_new)
            .map_err(|error| {
                if bound.is_some() {
                    scope.conflict("The playlist file is missing or can no longer be verified")
                } else {
                    error
                }
            })?;
        let parent = current.parent_identity();
        if scope.is_bound_alias(&candidate, parent) {
            return Err(
                scope.conflict("The alternate playlist path refers to the original save location")
            );
        }
        if bound.is_some_and(|bound| bound.version.as_ref() != current.observed()) {
            return Err(scope.conflict("The playlist file changed outside the player"));
        }
        let filename = candidate
            .to_str()
            .ok_or_else(|| bad("playlist filename is not UTF-8"))?;
        let format = PlaylistFormat::from_name(filename)?;
        let tracks = scope
            .rows
            .iter()
            .map(|entry| (*entry.track).clone())
            .collect::<Vec<_>>();
        let bytes = ddb_playlist::encode_save(format, filename, &tracks, relative, allow_lossy)?;
        let signature = scope
            .rows
            .iter()
            .filter(|entry| ddb_playlist::can_represent(format, &entry.track))
            .map(|entry| entry.track.key.clone())
            .collect();
        let staged = current.stage(&bytes).map_err(|err| {
            if bound.is_some() && err.kind() == io::ErrorKind::PermissionDenied {
                scope.conflict("The playlist file or its directory cannot be safely replaced")
            } else if bound.is_some()
                && matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::NotFound
                )
            {
                scope.conflict("The playlist file changed outside the player")
            } else {
                err
            }
        })?;
        let mut state = self.lock();
        scope.check(&state, &candidate, Some(parent))?;
        let file_version = staged.publish().map_err(|err| {
            if bound.is_some() && err.kind() == io::ErrorKind::WouldBlock {
                scope.conflict("The playlist file changed outside the player")
            } else { err }
        })?.ok_or_else(|| io::Error::other("The playlist was written, but its installed file could not be verified; the save binding was not changed"))?;
        let tab = state
            .tabs
            .get_mut(&scope.tab)
            .ok_or_else(|| bad("playlist was closed"))?;
        tab.origin = Some(Origin {
            path: candidate,
            signature,
            tags_dirty: false,
            file_version: Some(file_version),
            binding: Arc::new(()),
        });
        state.changed();
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn same_known_slot(
    origin: &Path,
    version: Option<&ddb_playlist::PlaylistFileVersion>,
    candidate: &Path,
    parent: (u64, u64),
) -> bool {
    origin.file_name() == candidate.file_name()
        && version.is_some_and(|version| version.parent_identity() == parent)
}

#[cfg(target_os = "linux")]
fn checked_path(path: &Path) -> io::Result<PathBuf> {
    // Syntactic only: do not redirect a reviewed destination through a
    // subsequent symlink or file replacement. GuardedLocalDirectory checks
    // all components and refuses parent traversal.
    std::path::absolute(path)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs as unix_fs};

    fn insert(player: &Player, tab: PlaylistId, name: &str) -> io::Result<()> {
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![ddb_playlist::uri_track(name)],
        })
    }

    fn seed(path: &Path, name: &str) -> io::Result<()> {
        ddb_playlist::save(path, &[ddb_playlist::uri_track(name)], false, false)
    }

    fn conflict(error: &io::Error) -> &PlaylistSaveConflict {
        error
            .get_ref()
            .and_then(|e| e.downcast_ref())
            .expect("typed playlist conflict")
    }

    #[test]
    fn ordinary_save_refuses_external_bytes_and_stays_bound_across_restart() -> io::Result<()> {
        for ext in ["json", "m3u8"] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join(format!("bound.{ext}"));
            let session = dir.path().join("session.json");
            seed(&path, "/synthetic/a.flac")?;
            let player = Player::new();
            let tab = player.open_playlist(&path)?;
            insert(&player, tab, "/synthetic/b.flac")?;
            assert!(player.playlist_dirty(tab)?);
            player.save_session(&session)?;

            // Independent atomic save publishes a distinct existing file.
            seed(&path, "/synthetic/c.flac")?;
            let external = fs::read(&path)?;
            let (_, current_version) = ddb_playlist::load_guarded(&path)?;
            for current in [player, Player::load_session(&session)?] {
                let before = current.snapshot();
                for destination in [None, Some(path.as_path())] {
                    let error = current
                        .save_playlist_checked(
                            tab,
                            before.tabs[0].revision,
                            Some(&path),
                            destination,
                            false,
                            false,
                        )
                        .unwrap_err();
                    assert_eq!(conflict(&error).path(), path);
                    assert_eq!(current.snapshot(), before);
                    assert!(current.playlist_dirty(tab)?);
                    assert_eq!(fs::read(&path)?, external);
                    assert_eq!(ddb_playlist::load_guarded(&path)?.1, current_version);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn same_bytes_new_inode_refused_and_conflict_copy_is_scoped_and_no_clobber() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bound.json");
        seed(&path, "/synthetic/a.flac")?;
        let original = fs::read(&path)?;
        let player = Player::new();
        let tab = player.open_playlist(&path)?;
        insert(&player, tab, "/synthetic/b.flac")?;
        let other_name = dir.path().join("independent.json");
        fs::write(&other_name, &original)?;
        fs::rename(other_name, &path)?;
        let error = player.save_playlist(tab, None, false, false).unwrap_err();
        let review = conflict(&error).review().clone();
        assert_eq!(fs::read(&path)?, original);

        let already_exists = dir.path().join("already.json");
        fs::write(&already_exists, b"keep")?;
        assert!(player
            .save_conflicted_playlist_copy(&review, &already_exists)
            .is_err());
        assert_eq!(fs::read(already_exists)?, b"keep");
        let invalid_format = dir.path().join("wrong.m3u8");
        assert!(player
            .save_conflicted_playlist_copy(&review, &invalid_format)
            .is_err());
        assert!(!invalid_format.exists());

        let fresh = dir.path().join("copy.json");
        player.save_conflicted_playlist_copy(&review, &fresh)?;
        assert_eq!(player.playlist_path(tab), Some(fresh.clone()));
        assert!(!player.playlist_dirty(tab)?);
        assert_eq!(ddb_playlist::load(&fresh)?.len(), 2);
        assert_eq!(fs::read(&path)?, original);
        let again = dir.path().join("stale-copy.json");
        assert!(player
            .save_conflicted_playlist_copy(&review, &again)
            .is_err());
        assert!(!again.exists());

        player.apply(Command::Undo)?;
        assert!(player.playlist_dirty(tab)?);
        assert_eq!(player.playlist_path(tab), Some(fresh.clone()));
        player.apply(Command::Redo)?;
        assert!(!player.playlist_dirty(tab)?);
        let session = dir.path().join("session.json");
        player.save_session(&session)?;
        let player = Player::load_session(&session)?;
        insert(&player, tab, "/synthetic/c.flac")?;
        player.save_playlist(tab, None, false, false)?;
        assert!(!player.playlist_dirty(tab)?);
        assert_eq!(ddb_playlist::load(&fresh)?.len(), 3);
        assert_eq!(fs::read(&path)?, original);
        Ok(())
    }

    #[test]
    fn equivalent_directory_and_basename_are_not_a_new_destination() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bound.json");
        seed(&path, "/synthetic/a.flac")?;
        let player = Player::new();
        let tab = player.open_playlist(&path)?;
        let snapshot = player.snapshot();
        let scope =
            SaveScope::capture(&player.lock(), tab, snapshot.tabs[0].revision, Some(&path))?;
        let parent = ddb_playlist::load_guarded(&path)?.1.parent_identity();

        // Model a second mount name with the same observed directory identity,
        // without requiring a real bind mount or elevated permissions.
        assert!(scope.is_bound_alias(Path::new("/synthetic/mount/bound.json"), parent));
        assert!(!scope.is_bound_alias(Path::new("/synthetic/mount/copy.json"), parent));
        assert!(!scope.is_bound_alias(&path, parent));

        let other = player.create_tab("Export")?;
        let control = player.snapshot();
        let fresh = SaveScope::capture(&player.lock(), other, control.tabs[1].revision, None)?;
        assert!(fresh
            .check(
                &player.lock(),
                Path::new("/synthetic/mount/bound.json"),
                Some(parent)
            )
            .is_err());
        Ok(())
    }

    #[test]
    fn no_legacy_rebaseline_or_symlink_redirect() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bound.json");
        seed(&path, "/synthetic/a.flac")?;
        let player = Player::new();
        let tab = player.open_playlist(&path)?;
        let legacy_path = dir.path().join("old-session.json");
        player.save_session(&legacy_path)?;
        let mut legacy: serde_json::Value = serde_json::from_slice(&fs::read(&legacy_path)?)?;
        legacy["tabs"][0]["origin"]
            .as_object_mut()
            .unwrap()
            .remove("file_version");
        fs::write(&legacy_path, serde_json::to_vec(&legacy)?)?;
        let legacy = Player::load_session(&legacy_path)?;
        let error = legacy.save_playlist(tab, None, false, false).unwrap_err();
        assert!(conflict(&error).reason().contains("unavailable"));

        let unrelated = dir.path().join("unrelated.json");
        seed(&unrelated, "/synthetic/do-not-overwrite.flac")?;
        let original = fs::read(&unrelated)?;
        fs::remove_file(&path)?;
        unix_fs::symlink(&unrelated, &path)?;
        let error = player
            .save_playlist(tab, Some(&path), false, false)
            .unwrap_err();
        assert_eq!(conflict(&error).path(), path);
        let alias = dir.path().join("alias.json");
        unix_fs::symlink(&unrelated, &alias)?;
        assert!(player
            .save_playlist(tab, Some(&alias), false, false)
            .is_err());
        assert_eq!(fs::read(unrelated)?, original);
        assert!(fs::symlink_metadata(path)?.file_type().is_symlink());
        Ok(())
    }
}
