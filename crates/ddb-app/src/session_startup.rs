use ddb_core::Player;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Notice {
    Unreadable,
    LocationUnavailable,
}

pub(crate) struct SessionStartup {
    pub(crate) player: Player,
    pub(crate) save_path: Option<PathBuf>,
    pub(crate) notice: Option<Notice>,
}

impl SessionStartup {
    pub(crate) fn load(path: Option<PathBuf>) -> Self {
        let Some(path) = path else {
            eprintln!("deadbeef-rs: session location unavailable; session autosave is disabled");
            return Self::temporary(Notice::LocationUnavailable);
        };
        match load_existing_session(&path) {
            Ok(player) => Self {
                player: player.unwrap_or_default(),
                save_path: Some(path),
                notice: None,
            },
            Err(err) => {
                eprintln!(
                    "deadbeef-rs: session wasn't loaded: {err}; session autosave is disabled"
                );
                Self::temporary(Notice::Unreadable)
            }
        }
    }

    fn temporary(notice: Notice) -> Self {
        Self {
            player: Player::new(),
            save_path: None,
            notice: Some(notice),
        }
    }
}

fn load_existing_session(path: &Path) -> io::Result<Option<Player>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            let regular = if meta.is_symlink() {
                fs::metadata(path)?.is_file()
            } else {
                meta.is_file()
            };
            if !regular {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "session path is not a regular file",
                ));
            }
            Player::load_session(path).map(Some)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            // Accept fresh profiles, including those with a not-yet-created
            // state directory. Do not treat a dangling ancestor as first run.
            for parent in path.ancestors().skip(1) {
                match fs::symlink_metadata(parent) {
                    Ok(meta) => {
                        let directory = if meta.is_symlink() {
                            fs::metadata(parent)?.is_dir()
                        } else {
                            meta.is_dir()
                        };
                        if directory {
                            return Ok(None);
                        }
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "session parent is not a directory",
                        ));
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                    Err(err) => return Err(err),
                }
            }
            Err(err)
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_run_keeps_the_normal_save_target_even_with_missing_directories() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("state/deadbeef-rs/session.json");
        let startup = SessionStartup::load(Some(path.clone()));
        assert_eq!(startup.notice, None);
        assert_eq!(startup.save_path.as_deref(), Some(path.as_path()));
        assert!(!path.exists(), "startup must not create a session");
        startup.player.save_session(&path)?;

        let restored = SessionStartup::load(Some(path.clone()));
        assert_eq!(restored.notice, None);
        assert_eq!(restored.save_path.as_deref(), Some(path.as_path()));
        Ok(())
    }

    #[test]
    fn corrupt_session_has_no_autosave_target_and_preserves_the_source() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("session.json");
        let source = b"{\"version\":1,\"tabs\":[";
        fs::write(&path, source)?;
        #[cfg(unix)]
        let original_id = {
            use std::os::unix::fs::MetadataExt;
            let meta = fs::metadata(&path)?;
            (meta.dev(), meta.ino())
        };

        let startup = SessionStartup::load(Some(path.clone()));
        assert_eq!(startup.notice, Some(Notice::Unreadable));
        assert_eq!(startup.save_path, None);
        assert_eq!(fs::read(&path)?.as_slice(), source.as_slice());
        assert_eq!(fs::read_dir(dir.path())?.count(), 1, "no backup or reset");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = fs::metadata(&path)?;
            assert_eq!((meta.dev(), meta.ino()), original_id);
        }
        Ok(())
    }

    #[test]
    fn non_regular_session_does_not_enable_autosave() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("session.json");
        fs::create_dir(&path)?;
        let startup = SessionStartup::load(Some(path.clone()));
        assert_eq!(startup.notice, Some(Notice::Unreadable));
        assert_eq!(startup.save_path, None);
        assert!(path.is_dir());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn dangling_session_paths_are_not_mistaken_for_first_run() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let missing = dir.path().join("missing");
        let leaf = dir.path().join("session.json");
        std::os::unix::fs::symlink(&missing, &leaf)?;
        let parent = dir.path().join("state");
        std::os::unix::fs::symlink(&missing, &parent)?;
        for path in [leaf.clone(), parent.join("nested/session.json")] {
            let startup = SessionStartup::load(Some(path));
            assert_eq!(startup.notice, Some(Notice::Unreadable));
            assert_eq!(startup.save_path, None);
        }
        assert_eq!(fs::read_link(leaf)?, missing);
        assert_eq!(fs::read_link(parent)?, missing);
        assert!(!missing.exists());
        Ok(())
    }

    #[test]
    fn unavailable_state_location_has_its_own_notice() {
        let startup = SessionStartup::load(None);
        assert_eq!(startup.notice, Some(Notice::LocationUnavailable));
        assert_eq!(startup.save_path, None);
    }
}
