#[cfg(target_os = "linux")]
use ddb_core::{ExistingSessionSlot, FreshSessionSlot};
use ddb_core::{Player, SessionCheckpointStale};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Notice {
    Unreadable,
    LocationUnavailable,
}

pub(crate) enum SessionSaveTarget {
    #[cfg(target_os = "linux")]
    Existing(ExistingSessionSlot),
    #[cfg(target_os = "linux")]
    Fresh(FreshSessionSlot),
    #[cfg(not(target_os = "linux"))]
    Legacy(PathBuf),
}

/// Kept structured for the future pre-close coordinator. Failed guard
/// checks must not retry with a refreshed target or the legacy writer.
#[derive(Debug)]
pub(crate) enum SessionSaveError {
    Stale,
    #[cfg(target_os = "linux")]
    TargetChanged(io::Error),
    Write(io::Error),
}

impl std::fmt::Display for SessionSaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stale => f.write_str("playback session changed; retry the save or stay open"),
            #[cfg(target_os = "linux")]
            Self::TargetChanged(err) => write!(
                f,
                "playback session was not saved; the session path changed and was not replaced: {err}"
            ),
            Self::Write(err) => write!(f, "could not save playback session: {err}"),
        }
    }
}

impl std::error::Error for SessionSaveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Stale => None,
            #[cfg(target_os = "linux")]
            Self::TargetChanged(err) => Some(err),
            Self::Write(err) => Some(err),
        }
    }
}

impl SessionSaveTarget {
    pub(crate) fn save(&self, player: &Player) -> Result<(), SessionSaveError> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Existing(slot) => player.save_existing_session_guarded(slot),
            #[cfg(target_os = "linux")]
            Self::Fresh(slot) => player.save_fresh_session(slot),
            #[cfg(not(target_os = "linux"))]
            Self::Legacy(path) => player.save_session(path),
        }
        .map_err(Self::classify_error)
    }

    pub(crate) fn save_checked(&self, player: &Player) -> Result<(), SessionSaveError> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Existing(slot) => player.save_existing_session_checked(slot),
            #[cfg(target_os = "linux")]
            Self::Fresh(slot) => player.save_fresh_session_checked(slot),
            #[cfg(not(target_os = "linux"))]
            Self::Legacy(path) => player.save_session_checked(path),
        }
        .map_err(Self::classify_error)
    }

    fn classify_error(err: io::Error) -> SessionSaveError {
        if err
            .get_ref()
            .is_some_and(|source| source.is::<SessionCheckpointStale>())
        {
            return SessionSaveError::Stale;
        }
        match err.kind() {
            #[cfg(target_os = "linux")]
            io::ErrorKind::WouldBlock | io::ErrorKind::AlreadyExists => {
                SessionSaveError::TargetChanged(err)
            }
            _ => SessionSaveError::Write(err),
        }
    }
}

pub(crate) struct SessionStartup {
    pub(crate) player: Player,
    pub(crate) save_target: Option<SessionSaveTarget>,
    pub(crate) notice: Option<Notice>,
}

impl SessionStartup {
    pub(crate) fn load(path: Option<PathBuf>) -> Self {
        let Some(path) = path else {
            eprintln!("deadbeef-rs: session location unavailable; session autosave is disabled");
            return Self::temporary(Notice::LocationUnavailable);
        };
        match load_session(&path) {
            Ok((player, target)) => {
                #[cfg(target_os = "linux")]
                let player = match Player::load_session_recovery(&path) {
                    Ok(Some(recovered)) => {
                        eprintln!("deadbeef-rs: recovered the last background session checkpoint");
                        recovered
                    }
                    Ok(None) => player,
                    Err(error) => {
                        eprintln!("deadbeef-rs: ignored an unreadable recovery file: {error}");
                        player
                    }
                };
                Self {
                    player,
                    save_target: Some(target),
                    notice: None,
                }
            }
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
            save_target: None,
            notice: Some(notice),
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) struct SessionAutosave {
    stop: std::sync::mpsc::Sender<()>,
    worker: std::thread::JoinHandle<()>,
}

#[cfg(target_os = "linux")]
impl SessionAutosave {
    /// Only the profile owner should start this worker. The final guarded
    /// save stays independent, and making a checkpoint never blocks GTK.
    pub(crate) fn start(path: PathBuf, player: std::sync::Arc<Player>) -> io::Result<Self> {
        use ddb_core::{Control, RecoverySessionBase};
        use std::{sync::mpsc, time::Duration};
        let base = RecoverySessionBase::observe(&path)?;
        let (stop, receiver) = mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("session-autosave".into())
            .spawn(move || {
                let mut saved = player.snapshot().version;
                loop {
                    match receiver.recv_timeout(Duration::from_secs(30)) {
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        _ => break,
                    }
                    let version = player.snapshot().version;
                    if version == saved {
                        continue;
                    }
                    match player.save_session_recovery(&path, &base) {
                        Ok(()) => saved = version,
                        Err(error)
                            if error.kind() == io::ErrorKind::WouldBlock
                                && RecoverySessionBase::observe(&path).ok().as_ref()
                                    != Some(&base) =>
                        {
                            break
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                        Err(_) if player.session_mutations_closed() => break,
                        Err(error) => {
                            eprintln!("deadbeef-rs: recovery checkpoint unavailable: {error}")
                        }
                    }
                }
            })?;
        Ok(Self { stop, worker })
    }

    pub(crate) fn finish(self) {
        let _ = self.stop.send(());
        let _ = self.worker.join();
    }
}

#[cfg(target_os = "linux")]
fn load_session(path: &Path) -> io::Result<(Player, SessionSaveTarget)> {
    match fs::symlink_metadata(path) {
        Ok(_) => {
            // A failed open or parse here, including NotFound after a race,
            // is never fresh authority for a formerly observed entry.
            let (player, slot) = Player::load_existing_session_guarded(path)?;
            Ok((player, SessionSaveTarget::Existing(slot)))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok((
            Player::new(),
            SessionSaveTarget::Fresh(FreshSessionSlot::capture(path)?),
        )),
        Err(err) => Err(err),
    }
}

#[cfg(not(target_os = "linux"))]
fn load_session(path: &Path) -> io::Result<(Player, SessionSaveTarget)> {
    Ok((
        load_existing_session(path)?.unwrap_or_default(),
        SessionSaveTarget::Legacy(path.to_owned()),
    ))
}

#[cfg(not(target_os = "linux"))]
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
        assert!(startup.save_target.is_some());
        assert!(!path.exists(), "startup must not create a session");
        startup
            .save_target
            .unwrap()
            .save(&startup.player)
            .map_err(io::Error::other)?;

        let restored = SessionStartup::load(Some(path.clone()));
        assert_eq!(restored.notice, None);
        assert!(restored.save_target.is_some());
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
        assert!(startup.save_target.is_none());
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
        assert!(startup.save_target.is_none());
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
            assert!(startup.save_target.is_none());
        }
        assert_eq!(fs::read_link(leaf)?, missing);
        assert_eq!(fs::read_link(parent)?, missing);
        assert!(!missing.exists());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn existing_session_uses_only_its_loaded_authority() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("session.json");
        Player::new().save_session(&path)?;
        let startup = SessionStartup::load(Some(path.clone()));
        let Some(target @ SessionSaveTarget::Existing(_)) = startup.save_target else {
            panic!("the valid loaded session must authorize only guarded replacement");
        };
        let external = dir.path().join("external");
        let bytes = fs::read(&path)?;
        fs::write(&external, &bytes)?;
        fs::rename(external, &path)?;
        assert!(matches!(
            target.save(&startup.player),
            Err(SessionSaveError::TargetChanged(_))
        ));
        assert_eq!(fs::read(path)?, bytes);
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_fresh_slot_does_not_clobber_a_session_created_during_the_run() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let state = dir.path().join("state");
        let path = state.join("session.json");
        let startup = SessionStartup::load(Some(path.clone()));
        let Some(target @ SessionSaveTarget::Fresh(_)) = startup.save_target else {
            panic!("a verified empty startup should have first-run authority");
        };
        fs::create_dir(&state)?;
        let external = b"external session";
        fs::write(&path, external)?;
        assert!(matches!(
            target.save(&startup.player),
            Err(SessionSaveError::TargetChanged(_))
        ));
        assert_eq!(fs::read(path)?.as_slice(), external);
        assert_eq!(fs::read_dir(state)?.count(), 1);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_fresh_slot_never_follows_a_profile_relinked_after_startup() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let original = dir.path().join("original");
        let alternate = dir.path().join("alternate");
        fs::create_dir(&original)?;
        fs::create_dir(&alternate)?;
        let state = dir.path().join("state-alias");
        std::os::unix::fs::symlink(&original, &state)?;
        let startup = SessionStartup::load(Some(state.join("session.json")));
        let Some(target @ SessionSaveTarget::Fresh(_)) = startup.save_target else {
            panic!("the original linked profile must be allowed when unchanged");
        };
        fs::remove_file(&state)?;
        std::os::unix::fs::symlink(&alternate, &state)?;
        assert!(matches!(
            target.save(&startup.player),
            Err(SessionSaveError::TargetChanged(_))
        ));
        assert_eq!(fs::read_dir(original)?.count(), 0);
        assert_eq!(fs::read_dir(alternate)?.count(), 0);
        Ok(())
    }

    #[test]
    fn unavailable_state_location_has_its_own_notice() {
        let startup = SessionStartup::load(None);
        assert_eq!(startup.notice, Some(Notice::LocationUnavailable));
        assert!(startup.save_target.is_none());
    }
}
