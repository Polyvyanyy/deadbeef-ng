//! Optimistic authority for an already loaded local session. The final name
//! check and atomic rename are not a compare-and-swap with an external writer.
use super::{read_session_bytes, SESSION_LIMIT};
use ddb_vfs::GuardedLocalDirectory;
use rustix::fs::{self as linux_fs, Mode, OFlags};
use std::{
    ffi::OsString,
    fs::{self, File, Metadata},
    io,
    os::unix::fs::{fchown, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

/// The existing file and its resolved directory that authorized a session load.
/// Keep this paired with the loaded player. A successful replacement consumes
/// its observed baseline; it cannot authorize a second save.
pub struct ExistingSessionSlot {
    lexical: PathBuf,
    canonical: PathBuf,
    parent: GuardedLocalDirectory,
    parent_identity: (u64, u64),
    name: OsString,
    source: File,
    observed: FileStamp,
}

/// Authority to initialize a demonstrably empty slot, never to replace a
/// file. Keeps the nearest existing directory pinned across the session.
pub struct FreshSessionSlot {
    lexical: PathBuf,
    anchor: PathBuf,
    canonical_anchor: PathBuf,
    directory: GuardedLocalDirectory,
    tail: Vec<OsString>,
}

impl FreshSessionSlot {
    pub fn capture(path: &Path) -> io::Result<Self> {
        let lexical = std::path::absolute(path)?;
        let mut anchor = lexical.as_path();
        let mut tail = Vec::new();
        loop {
            match fs::symlink_metadata(anchor) {
                Ok(_) if tail.is_empty() => return Err(already_exists()),
                Ok(_) => break,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    let part = anchor.file_name().ok_or_else(changed)?;
                    tail.push(part.to_owned());
                    anchor = anchor.parent().ok_or_else(changed)?;
                }
                Err(err) => return Err(err),
            }
        }
        // A dangling/non-directory ancestor cannot grant a fresh slot.
        let anchor = anchor.to_owned();
        let canonical_anchor = fs::canonicalize(&anchor)?;
        let directory = GuardedLocalDirectory::open_absolute(&canonical_anchor)?;
        let slot = Self {
            lexical,
            anchor,
            canonical_anchor,
            directory,
            tail,
        };
        Self::verify_directory(&slot.anchor, &slot.canonical_anchor, &slot.directory)?;
        // Prove that the first missing component is still absent through the
        // pinned parent. Seeing it appear during capture is ambiguous.
        match fs::symlink_metadata(
            slot.directory
                .child_path(slot.tail.last().expect("missing component"))?,
        ) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(slot),
            Err(err) => Err(err),
            Ok(_) => Err(already_exists()),
        }
    }

    fn verify_directory(
        lexical: &Path,
        canonical: &Path,
        directory: &GuardedLocalDirectory,
    ) -> io::Result<()> {
        if fs::canonicalize(lexical).map_err(|_| changed())? != canonical
            || GuardedLocalDirectory::open_absolute(canonical)
                .and_then(|named| named.identity())
                .map_err(|_| changed())?
                != directory.identity()?
        {
            return Err(changed());
        }
        Ok(())
    }

    pub(super) fn create(&self, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
        self.create_checked(write, || Ok(()))
    }

    pub(super) fn create_checked<T>(
        &self,
        write: impl FnOnce(&mut File) -> io::Result<()>,
        check: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<()> {
        Self::verify_directory(&self.anchor, &self.canonical_anchor, &self.directory)?;
        let mut opened: Option<GuardedLocalDirectory> = None;
        let mut canonical = self.canonical_anchor.clone();
        let (name, ancestors) = self.tail.split_first().expect("missing filename");
        for part in ancestors.iter().rev() {
            let parent = opened.as_ref().unwrap_or(&self.directory);
            // Other state (e.g. an explicit manual bookmark) may have created
            // ordinary directories in this profile during this same run.
            // Never accept a symlink or follow a changed canonical anchor.
            let next = match parent.open_child(part) {
                Ok(next) => next,
                Err(err) if err.kind() == io::ErrorKind::NotFound => parent.create_child(part)?,
                Err(err) => return Err(err),
            };
            canonical.push(part);
            opened = Some(next);
        }
        let parent = opened.as_ref().unwrap_or(&self.directory);
        let lexical_parent = self.lexical.parent().ok_or_else(changed)?;
        Self::verify_directory(lexical_parent, &canonical, parent)?;
        let destination = parent.child_path(name)?;
        let mut stage = tempfile::NamedTempFile::new_in(destination.parent().ok_or_else(changed)?)?;
        write(stage.as_file_mut())?;
        stage.as_file().sync_all()?;
        Self::verify_directory(lexical_parent, &canonical, parent)?;
        // The kernel refuses even a broken symlink here. Only this path is
        // allowed to publish a first-run checkpoint; it never clobbers.
        let guard = check()?;
        let installed = stage.persist_noclobber(destination);
        drop(guard);
        installed?;
        Ok(())
    }
}

fn already_exists() -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        "a session path appeared after it was observed missing",
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileStamp {
    dev: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    mode: u32,
    uid: u32,
    gid: u32,
    links: u64,
}

impl From<&Metadata> for FileStamp {
    fn from(info: &Metadata) -> Self {
        Self {
            dev: info.dev(),
            inode: info.ino(),
            size: info.len(),
            modified: (info.mtime(), info.mtime_nsec()),
            changed: (info.ctime(), info.ctime_nsec()),
            mode: info.mode(),
            uid: info.uid(),
            gid: info.gid(),
            links: info.nlink(),
        }
    }
}

fn changed() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "session file or its directory changed after the session was loaded",
    )
}

impl ExistingSessionSlot {
    pub(super) fn open_read(path: &Path) -> io::Result<(Self, Vec<u8>)> {
        let lexical = std::path::absolute(path)?;
        // An existing symlink profile is allowed, but only this resolution
        // is authorized; writes subsequently use the pinned real parent.
        let canonical = fs::canonicalize(&lexical)?;
        let parent_path = canonical
            .parent()
            .ok_or_else(|| io::Error::other("missing session directory"))?;
        let name: OsString = canonical
            .file_name()
            .ok_or_else(|| io::Error::other("missing session filename"))?
            .into();
        let parent = GuardedLocalDirectory::open_absolute(parent_path)?;
        let parent_identity = parent.identity()?;
        let source = parent.open_regular(&name)?;
        let observed = FileStamp::from(&source.metadata()?);
        if observed.size > SESSION_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "session exceeds size limit",
            ));
        }
        let slot = Self {
            lexical,
            canonical,
            parent,
            parent_identity,
            name,
            source,
            observed,
        };
        let bytes = read_session_bytes(&slot.source)?;
        if bytes.len() as u64 != slot.observed.size {
            return Err(changed());
        }
        slot.verify()?;
        Ok((slot, bytes))
    }

    pub(super) fn verify(&self) -> io::Result<()> {
        if fs::canonicalize(&self.lexical).map_err(|_| changed())? != self.canonical {
            return Err(changed());
        }
        let canonical_parent = self
            .canonical
            .parent()
            .expect("a guarded slot has a parent");
        let named_parent =
            GuardedLocalDirectory::open_absolute(canonical_parent).map_err(|_| changed())?;
        if named_parent.identity()? != self.parent_identity
            || FileStamp::from(&self.source.metadata()?) != self.observed
        {
            return Err(changed());
        }
        let current = self
            .parent
            .open_regular(&self.name)
            .map_err(|_| changed())?;
        if FileStamp::from(&current.metadata()?) != self.observed {
            return Err(changed());
        }
        Ok(())
    }

    pub(super) fn replace(
        &self,
        write: impl FnOnce(&mut File) -> io::Result<()>,
    ) -> io::Result<()> {
        self.replace_checked(write, || Ok(()))
    }

    pub(super) fn replace_checked<T>(
        &self,
        write: impl FnOnce(&mut File) -> io::Result<()>,
        check: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<()> {
        self.verify()?;
        if self.observed.links != 1 || self.observed.mode & 0o222 == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "session replacement requires a writable file with no other hard links",
            ));
        }
        let label = self.authorize_replacement()?;
        let destination = self.parent.child_path(&self.name)?;
        let directory = destination
            .parent()
            .expect("a guarded slot has a directory");
        let mut stage = tempfile::NamedTempFile::new_in(directory)?;
        write(stage.as_file_mut())?;
        let initial = stage.as_file().metadata()?;
        if (initial.uid(), initial.gid()) != (self.observed.uid, self.observed.gid) {
            fchown(
                stage.as_file(),
                Some(self.observed.uid),
                Some(self.observed.gid),
            )?;
        }
        let mode = self.observed.mode & 0o7777;
        stage
            .as_file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
        let staged = stage.as_file().metadata()?;
        if (staged.uid(), staged.gid(), staged.mode() & 0o7777)
            != (self.observed.uid, self.observed.gid, mode)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "cannot preserve session owner, group and permissions",
            ));
        }
        stage.as_file().sync_all()?;
        self.verify()?;
        if replacement_label(stage.as_file())? != label || self.authorize_replacement()? != label {
            return Err(unsupported_attributes());
        }
        // The check may take the Core state lock. All traversal, extended
        // metadata checks, serialization and sync have already completed.
        let guard = check()?;
        let installed = stage.persist(destination);
        drop(guard);
        installed?;
        Ok(())
    }

    fn authorize_replacement(&self) -> io::Result<Option<Vec<u8>>> {
        let child = self.parent.child_path(&self.name)?;
        let named = fs::symlink_metadata(&child)?;
        if !named.is_file() || FileStamp::from(&named) != self.observed {
            return Err(changed());
        }
        // Rename permission on the parent does not authorize access to the
        // file (its owner/group mode, a named ACL or an LSM may deny it).
        // Do not truncate or write the original descriptor.
        let writable = File::from(linux_fs::open(
            &child,
            OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let info = writable.metadata()?;
        if !info.is_file() || FileStamp::from(&info) != self.observed {
            return Err(changed());
        }
        let label = replacement_label(&writable)?;
        if FileStamp::from(&writable.metadata()?) != self.observed {
            return Err(changed());
        }
        Ok(label)
    }
}

fn unsupported_attributes() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "cannot safely preserve session ACLs or extended attributes",
    )
}

/// Refuse visible ACLs or other metadata we do not preserve. The standard
/// SELinux label is supported only when the filesystem already assigns the
/// exact same label to the staged file; never apply an old label ourselves.
fn replacement_label(file: &File) -> io::Result<Option<Vec<u8>>> {
    match linux_fs::fgetxattr_query(file, "system.posix_acl_access") {
        Ok(_) => return Err(unsupported_attributes()),
        Err(err) if err == rustix::io::Errno::NODATA || err == rustix::io::Errno::OPNOTSUPP => {}
        Err(err) => return Err(err.into()),
    }
    let mut names = [0; 4096];
    let used = match linux_fs::flistxattr(file, &mut names[..]) {
        Ok(used) => used,
        Err(err) if err == rustix::io::Errno::OPNOTSUPP => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let mut label = None;
    for name in names[..used]
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        if name != b"security.selinux" || label.is_some() {
            return Err(unsupported_attributes());
        }
        let mut content = [0; 4096];
        let len = linux_fs::fgetxattr(file, "security.selinux", &mut content[..])?;
        label = Some(content[..len].to_vec());
    }
    Ok(label)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Command, Control, Player};
    use std::{io::Write, os::unix::fs::symlink};

    fn insert_track(player: &Player) -> io::Result<()> {
        let tab = player.snapshot().active.expect("ordinary playlist");
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![ddb_playlist::uri_track("/synthetic/session-only.flac")],
        })
    }

    fn install_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
        let mut alternate = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
        alternate.write_all(bytes)?;
        alternate.persist(path)?;
        Ok(())
    }

    #[test]
    fn replacement_cannot_use_directory_rename_to_bypass_file_access() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let path = scratch.path().join("session.json");
        Player::new().save_session(&path)?;
        let before = fs::metadata(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o460))?;
        let (player, slot) = Player::load_existing_session_guarded(&path)?;
        if matches!(
            fs::OpenOptions::new().write(true).open(&path),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied
        ) {
            assert_eq!(
                player
                    .save_existing_session_guarded(&slot)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::PermissionDenied
            );
            assert_eq!(fs::metadata(&path)?.ino(), before.ino());
            assert_eq!(fs::read_dir(scratch.path())?.count(), 1);
        }
        Ok(())
    }

    #[test]
    fn unsupported_extended_metadata_is_not_silently_lost() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let path = scratch.path().join("session.json");
        Player::new().save_session(&path)?;
        let before = fs::metadata(&path)?;
        let fd = fs::File::open(&path)?;
        match linux_fs::fsetxattr(
            &fd,
            "user.ddb_session_fixture",
            b"keep intact",
            linux_fs::XattrFlags::CREATE,
        ) {
            Err(err) if err == rustix::io::Errno::OPNOTSUPP => return Ok(()),
            result => result?,
        }
        let (player, slot) = Player::load_existing_session_guarded(&path)?;
        assert_eq!(
            player
                .save_existing_session_guarded(&slot)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(fs::metadata(&path)?.ino(), before.ino());
        let mut persisted = [0; 32];
        let len = linux_fs::fgetxattr(&fd, "user.ddb_session_fixture", &mut persisted[..])?;
        assert_eq!(&persisted[..len], b"keep intact");
        assert_eq!(fs::read_dir(scratch.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn an_unchanged_symlink_profile_preserves_links_mode_and_native_json() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let canonical_parent = scratch.path().join("actual");
        let real_profile = scratch.path().join("profile");
        let profile_link = scratch.path().join("profile-alias");
        fs::create_dir(&canonical_parent)?;
        fs::create_dir(&real_profile)?;
        symlink(&real_profile, &profile_link)?;
        let slot_path = canonical_parent.join("player.json");
        Player::new().save_session(&slot_path)?;
        fs::set_permissions(&slot_path, fs::Permissions::from_mode(0o640))?;
        let leaf_link = real_profile.join("session.json");
        symlink(&slot_path, &leaf_link)?;
        let lexical_path = profile_link.join("session.json");
        let original = fs::metadata(&slot_path)?;

        let (player, slot) = Player::load_existing_session_guarded(&lexical_path)?;
        insert_track(&player)?;
        player.save_existing_session_guarded(&slot)?;
        let source = fs::read(&slot_path)?;
        let equivalent = scratch.path().join("legacy-writer.json");
        player.save_session(&equivalent)?;
        assert_eq!(source, fs::read(equivalent)?);
        assert_eq!(fs::read_link(&profile_link)?, real_profile);
        assert_eq!(fs::read_link(&leaf_link)?, slot_path);
        let installed = fs::metadata(&slot_path)?;
        assert_eq!(installed.mode() & 0o7777, 0o640);
        assert_eq!(
            (installed.uid(), installed.gid()),
            (original.uid(), original.gid())
        );
        assert_ne!(installed.ino(), original.ino());
        assert_eq!(
            player
                .save_existing_session_guarded(&slot)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(fs::read(&slot_path)?, source);
        Ok(())
    }

    #[test]
    fn a_changed_or_substituted_valid_session_is_never_silently_rebased() -> io::Result<()> {
        for replace_inode in [false, true] {
            let scratch = tempfile::tempdir()?;
            let path = scratch.path().join("session.json");
            Player::new().save_session(&path)?;
            let (player, slot) = Player::load_existing_session_guarded(&path)?;
            let old_identity = fs::metadata(&path)?.ino();
            let preserved = if replace_inode {
                // Even an identical document in another inode is not the
                // existing slot that was authorized at startup.
                let bytes = fs::read(&path)?;
                install_bytes(&path, &bytes)?;
                assert_ne!(fs::metadata(&path)?.ino(), old_identity);
                bytes
            } else {
                let bytes = b"externally changed after startup".to_vec();
                fs::write(&path, &bytes)?;
                assert_eq!(fs::metadata(&path)?.ino(), old_identity);
                bytes
            };
            insert_track(&player)?;
            assert_eq!(
                player
                    .save_existing_session_guarded(&slot)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::WouldBlock
            );
            assert_eq!(
                player
                    .save_existing_session_guarded(&slot)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::WouldBlock
            );
            assert_eq!(fs::read(&path)?, preserved);
            assert_eq!(fs::read_dir(scratch.path())?.count(), 1);
        }
        Ok(())
    }

    #[test]
    fn a_relinked_profile_or_late_canonical_leaf_is_not_followed_for_save() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let original_root = scratch.path().join("one");
        let other_root = scratch.path().join("two");
        fs::create_dir(&original_root)?;
        fs::create_dir(&other_root)?;
        let original = original_root.join("session.json");
        let alternate = other_root.join("session.json");
        Player::new().save_session(&original)?;
        Player::new().save_session(&alternate)?;
        let link = scratch.path().join("profile");
        symlink(&original_root, &link)?;
        let (player, slot) = Player::load_existing_session_guarded(&link.join("session.json"))?;
        insert_track(&player)?;
        let original_bytes = fs::read(&original)?;
        let alternate_bytes = fs::read(&alternate)?;

        // Retarget an otherwise valid saved profile to another valid file.
        fs::remove_file(&link)?;
        symlink(&other_root, &link)?;
        assert_eq!(
            player
                .save_existing_session_guarded(&slot)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(fs::read(&original)?, original_bytes);
        assert_eq!(fs::read(&alternate)?, alternate_bytes);

        // Replacing the regular basename with a symlink must also fail even
        // when the load itself had previously followed a legitimate alias.
        let (player, slot) = Player::load_existing_session_guarded(&original)?;
        let retained = original_root.join("retained.json");
        fs::rename(&original, &retained)?;
        symlink(&alternate, &original)?;
        assert_eq!(
            player
                .save_existing_session_guarded(&slot)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(fs::read_link(&original)?, alternate);
        assert_eq!(fs::read(&retained)?, original_bytes);
        assert_eq!(fs::read(&alternate)?, alternate_bytes);
        Ok(())
    }

    #[test]
    fn a_replaced_real_parent_is_not_authorized_by_the_same_path_spelling() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let parent = scratch.path().join("state");
        fs::create_dir(&parent)?;
        let path = parent.join("session.json");
        Player::new().save_session(&path)?;
        let (player, slot) = Player::load_existing_session_guarded(&path)?;
        let original_bytes = fs::read(&path)?;
        let displaced = scratch.path().join("old-state");
        fs::rename(&parent, &displaced)?;
        fs::create_dir(&parent)?;
        fs::write(&path, b"separate directory and session")?;
        assert_eq!(fs::canonicalize(&path)?, slot.canonical);
        assert_eq!(
            player
                .save_existing_session_guarded(&slot)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            fs::read(&path)?.as_slice(),
            b"separate directory and session"
        );
        assert_eq!(fs::read(displaced.join("session.json"))?, original_bytes);
        Ok(())
    }

    #[test]
    fn a_change_during_staging_is_caught_before_publication() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let path = scratch.path().join("session.json");
        Player::new().save_session(&path)?;
        let (_, slot) = Player::load_existing_session_guarded(&path)?;
        let error = slot
            .replace(|temp| {
                temp.write_all(b"unpublished staging bytes")?;
                install_bytes(&path, b"outside writer won during staging")
            })
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(
            fs::read(&path)?.as_slice(),
            b"outside writer won during staging"
        );
        assert_eq!(fs::read_dir(scratch.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn a_shared_or_read_only_session_is_not_replaced() -> io::Result<()> {
        for shared in [false, true] {
            let scratch = tempfile::tempdir()?;
            let path = scratch.path().join("session.json");
            Player::new().save_session(&path)?;
            if shared {
                fs::hard_link(&path, scratch.path().join("alias.json"))?;
            } else {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o440))?;
            }
            let before = fs::metadata(&path)?;
            let bytes = fs::read(&path)?;
            let (player, slot) = Player::load_existing_session_guarded(&path)?;
            insert_track(&player)?;
            assert_eq!(
                player
                    .save_existing_session_guarded(&slot)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::PermissionDenied
            );
            assert_eq!(fs::metadata(&path)?.ino(), before.ino());
            assert_eq!(fs::read(&path)?, bytes);
        }
        Ok(())
    }

    #[test]
    fn missing_and_invalid_sources_supply_no_replacement_authority() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let missing = scratch.path().join("missing.json");
        assert!(
            matches!(Player::load_existing_session_guarded(&missing), Err(error)
            if error.kind() == io::ErrorKind::NotFound)
        );
        assert!(!missing.exists());
        let bad = scratch.path().join("bad.json");
        let original = b"{\"version\":1,\"tabs\":[";
        fs::write(&bad, original)?;
        assert!(Player::load_existing_session_guarded(&bad).is_err());
        assert_eq!(fs::read(&bad)?.as_slice(), original.as_slice());
        Ok(())
    }
}
