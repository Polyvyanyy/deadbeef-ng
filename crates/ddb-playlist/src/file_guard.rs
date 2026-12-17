//! Optimistic pathname checks for local playlists; the final rename is not
//! a filesystem compare-and-swap against an independent external writer.
use super::{
    decode_file_with_drive_roots, invalid, PlaylistFileIdentity, PlaylistFileVersion, Track,
    MAX_BYTES,
};
use ddb_vfs::GuardedLocalDirectory;
use ring::digest::{digest, SHA256};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::{self, File, Metadata},
    io::{self, Read, Write},
    os::unix::fs::{fchown, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

impl From<&Metadata> for PlaylistFileIdentity {
    fn from(metadata: &Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            inode: metadata.ino(),
            bytes: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            mode: metadata.mode(),
            uid: metadata.uid(),
            gid: metadata.gid(),
            links: metadata.nlink(),
        }
    }
}

fn checksum(bytes: &[u8]) -> [u8; 32] {
    let mut output = [0; 32];
    output.copy_from_slice(digest(&SHA256, bytes).as_ref());
    output
}

fn changed() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "playlist file changed during save",
    )
}

struct Slot {
    parent_path: PathBuf,
    parent: GuardedLocalDirectory,
    parent_identity: (u64, u64),
    name: OsString,
}

impl Slot {
    fn open(path: &Path) -> io::Result<Self> {
        let parent_path = path
            .parent()
            .ok_or_else(|| invalid("missing playlist directory"))?;
        let parent = GuardedLocalDirectory::open_absolute(parent_path)?;
        let parent_identity = parent.identity()?;
        let name = path
            .file_name()
            .ok_or_else(|| invalid("missing playlist filename"))?
            .into();
        Ok(Self {
            parent_path: parent_path.to_owned(),
            parent,
            parent_identity,
            name,
        })
    }

    fn child(&self) -> io::Result<PathBuf> {
        self.parent.child_path(&self.name)
    }

    fn verify_parent(&self) -> io::Result<()> {
        if GuardedLocalDirectory::open_absolute(&self.parent_path)?.identity()?
            != self.parent_identity
        {
            return Err(changed());
        }
        Ok(())
    }

    fn file(&self) -> io::Result<Option<File>> {
        match self.parent.open_regular(&self.name) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn verify_identity(&self, expected: Option<&PlaylistFileIdentity>) -> io::Result<()> {
        self.verify_parent()?;
        let observed = self
            .file()?
            .map(|file| file.metadata().map(|m| PlaylistFileIdentity::from(&m)))
            .transpose()?;
        if observed.as_ref() != expected {
            return Err(changed());
        }
        Ok(())
    }

    fn read(&self, source: File) -> io::Result<(PlaylistFileVersion, Vec<u8>)> {
        let before = PlaylistFileIdentity::from(&source.metadata()?);
        if before.bytes > MAX_BYTES {
            return Err(invalid("playlist file exceeds size limit"));
        }
        let mut bytes = Vec::new();
        (&source).take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != before.bytes
            || PlaylistFileIdentity::from(&source.metadata()?) != before
        {
            return Err(changed());
        }
        self.verify_identity(Some(&before))?;
        let sha256 = checksum(&bytes);
        Ok((
            PlaylistFileVersion {
                parent: self.parent_identity,
                file: before,
                sha256,
            },
            bytes,
        ))
    }
}

/// Parse exactly the bytes whose origin version will be recorded by Core.
pub fn load_guarded(canonical_path: &Path) -> io::Result<(Vec<Track>, PlaylistFileVersion)> {
    load_guarded_with_drive_roots(canonical_path, &BTreeMap::new())
}

pub fn load_guarded_with_drive_roots(
    canonical_path: &Path,
    drive_roots: &BTreeMap<char, PathBuf>,
) -> io::Result<(Vec<Track>, PlaylistFileVersion)> {
    let slot = Slot::open(canonical_path)?;
    let source = slot
        .file()?
        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    let (version, bytes) = slot.read(source)?;
    let tracks = decode_file_with_drive_roots(canonical_path, &bytes, drive_roots)?;
    Ok((tracks, version))
}

/// Captured name and local-file version. Existing names are read without
/// following symlinks; new names are published only with no-clobber.
pub struct GuardedPlaylistDestination {
    slot: Slot,
    source: Option<PlaylistFileVersion>,
}

impl GuardedPlaylistDestination {
    pub fn capture(path: &Path, require_new: bool) -> io::Result<Self> {
        let slot = Slot::open(path)?;
        let source = match slot.file()? {
            Some(_) if require_new => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "choose a new playlist filename",
                ))
            }
            Some(file) => Some(slot.read(file)?.0),
            None => None,
        };
        Ok(Self { slot, source })
    }

    pub fn observed(&self) -> Option<&PlaylistFileVersion> {
        self.source.as_ref()
    }

    pub fn parent_identity(&self) -> (u64, u64) {
        self.slot.parent_identity
    }

    /// Encode before calling, then sync staged bytes outside the Core lock.
    /// Pre-publish hashing is bounded and independent of player state.
    pub fn stage(self, bytes: &[u8]) -> io::Result<StagedPlaylist> {
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid("playlist output exceeds size limit"));
        }
        let sha256 = checksum(bytes);
        if let Some(old) = &self.source {
            if old.file.links != 1 || old.file.mode & 0o222 == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "playlist must be writable and have no other hard links",
                ));
            }
        }
        let child = self.slot.child()?;
        let mut temporary =
            tempfile::NamedTempFile::new_in(child.parent().expect("guarded child has parent"))?;
        temporary.write_all(bytes)?;
        if let Some(old) = &self.source {
            let current = temporary.as_file().metadata()?;
            if (current.uid(), current.gid()) != (old.file.uid, old.file.gid) {
                fchown(temporary.as_file(), Some(old.file.uid), Some(old.file.gid))?;
            }
            temporary
                .as_file()
                .set_permissions(fs::Permissions::from_mode(old.file.mode & 0o777))?;
        }
        temporary.as_file().sync_all()?;

        // Recheck the exact bytes immediately before preparing the final
        // metadata-only check. A further independent rename is still possible.
        let now = match (&self.source, self.slot.file().map_err(|_| changed())?) {
            (None, None) => None,
            (Some(_), Some(file)) => Some(self.slot.read(file).map_err(|_| changed())?.0),
            _ => return Err(changed()),
        };
        if now != self.source {
            return Err(changed());
        }
        let staged_identity = PlaylistFileIdentity::from(&temporary.as_file().metadata()?);
        Ok(StagedPlaylist {
            temporary,
            destination: self,
            sha256,
            staged_identity,
        })
    }
}

pub struct StagedPlaylist {
    // The temporary pathname is relative to the held parent descriptor.
    // Struct fields drop in declaration order, so remove the file first.
    temporary: tempfile::NamedTempFile,
    destination: GuardedPlaylistDestination,
    sha256: [u8; 32],
    staged_identity: PlaylistFileIdentity,
}

impl StagedPlaylist {
    /// Call only with Core publication authority. An Ok(None) means the
    /// write occurred but the installed descriptor/name cannot be proven
    /// afterwards. Do not rebind to a fresh file from the path in that case.
    pub fn publish(self) -> io::Result<Option<PlaylistFileVersion>> {
        // Locals drop in reverse declaration order. Keep the owning
        // descriptor alive until temporary cleanup on every error path.
        let destination = self.destination;
        let temporary = self.temporary;
        let GuardedPlaylistDestination { slot, source } = &destination;
        slot.verify_identity(source.as_ref().map(|v| &v.file))
            .map_err(|_| changed())?;
        let name = slot.child()?;
        let installed = if source.is_some() {
            temporary.persist(name)?
        } else {
            temporary.persist_noclobber(name)?
        };
        let Ok(metadata) = installed.metadata() else {
            return Ok(None);
        };
        let file = PlaylistFileIdentity::from(&metadata);
        // A rename updates ctime. The staged inode, mtime, size, ownership,
        // permissions and link count must otherwise be as written.
        let mut expected = self.staged_identity;
        expected.changed = file.changed;
        if file != expected || slot.verify_identity(Some(&file)).is_err() {
            return Ok(None);
        }
        Ok(Some(PlaylistFileVersion {
            parent: slot.parent_identity,
            file,
            sha256: self.sha256,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_rechecks_named_file_and_new_names_never_clobber() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("a.m3u8");
        fs::write(&target, b"/tmp/a.flac\n")?;
        let staged =
            GuardedPlaylistDestination::capture(&target, false)?.stage(b"/tmp/b.flac\n")?;
        let incoming = dir.path().join("incoming");
        fs::write(&incoming, b"/tmp/a.flac\n")?;
        fs::rename(&incoming, &target)?;
        assert!(staged.publish().is_err());
        assert_eq!(fs::read(&target)?, b"/tmp/a.flac\n");

        let fresh = dir.path().join("fresh.json");
        let staged = GuardedPlaylistDestination::capture(&fresh, true)?.stage(b"future JSON")?;
        fs::write(&fresh, b"appeared after staging")?;
        assert!(staged.publish().is_err());
        assert_eq!(fs::read(&fresh)?, b"appeared after staging");

        // Cancellation before acquiring final publication authority must
        // also remove the descriptor-relative temporary file.
        let abandoned = dir.path().join("abandoned.json");
        drop(GuardedPlaylistDestination::capture(&abandoned, true)?.stage(b"unused JSON")?);
        let mut names = fs::read_dir(dir.path())?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        assert_eq!(
            names,
            [OsString::from("a.m3u8"), OsString::from("fresh.json")]
        );
        Ok(())
    }
}
