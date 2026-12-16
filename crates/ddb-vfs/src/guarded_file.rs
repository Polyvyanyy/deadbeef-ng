//! Guarded replacement of small regular local files on Linux.
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{fchown, DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Component, Path, PathBuf},
};

/// An open directory on Linux, with single-component operations relative
/// to its descriptor. A child directory is never followed through a symlink.
pub struct GuardedLocalDirectory(File);

impl GuardedLocalDirectory {
    /// Open an absolute local directory without following any component
    /// symlink or ascending through a parent component.
    pub fn open_absolute(path: &Path) -> io::Result<Self> {
        open_directory(path).map(Self)
    }

    /// Retain a separate descriptor for a previously authorized directory.
    pub fn retain(directory: &File) -> io::Result<Self> {
        if !directory.metadata()?.is_dir() {
            return Err(invalid("guarded directory requires an open directory"));
        }
        Ok(Self(directory.try_clone()?))
    }

    pub fn identity(&self) -> io::Result<(u64, u64)> {
        directory_identity(&self.0)
    }

    /// A path through the held descriptor for an immediate child only.
    /// Keep this directory alive for as long as the returned path is used.
    pub fn child_path(&self, name: &OsStr) -> io::Result<PathBuf> {
        let mut components = Path::new(name).components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(component)), None) if component == name => {
                Ok(descriptor_path(&self.0).join(component))
            }
            _ => Err(invalid("guarded directory requires one normal child name")),
        }
    }

    pub fn open_child(&self, name: &OsStr) -> io::Result<Self> {
        open_directory_path(&self.child_path(name)?).map(Self)
    }

    /// Open one existing regular child read-only without following symlinks.
    /// No contents are read or copied. Callers can compare descriptor metadata
    /// with a fresh guarded open before applying a result based on the file.
    pub fn open_regular(&self, name: &OsStr) -> io::Result<File> {
        open_regular_child(&self.child_path(name)?).map(|(file, _)| file)
    }

    /// Create exactly one missing directory; an existing name is an error.
    /// Open it without following a symlink, before using it as a parent.
    pub fn create_child(&self, name: &OsStr) -> io::Result<Self> {
        let path = self.child_path(name)?;
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        open_directory_path(&path).map(Self)
    }
}

/// An exact byte snapshot, with the original file and directory held open.
/// This is an optimistic guard, not a filesystem compare-and-swap.
pub struct GuardedLocalFile {
    directory: File,
    parent: PathBuf,
    name: OsString,
    source: File,
    stamp: Stamp,
    bytes: Vec<u8>,
    limit: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Stamp {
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

impl From<&Metadata> for Stamp {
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

impl GuardedLocalFile {
    /// Open an absolute regular file without following file or parent
    /// symlinks. Keep its exact bytes and observed identity.
    pub fn read(path: &Path, limit: u64) -> io::Result<Self> {
        let parent = path
            .parent()
            .filter(|parent| parent.is_absolute())
            .ok_or_else(|| invalid("guarded file requires an absolute local path"))?
            .to_owned();
        let name = path
            .file_name()
            .ok_or_else(|| invalid("guarded file requires a filename"))?
            .to_owned();
        let directory = open_directory(&parent)?;
        let (source, stamp) = open_regular_child(&descriptor_path(&directory).join(&name))?;
        let bytes = read_bounded(&source, stamp, limit)?;
        let result = Self {
            directory,
            parent,
            name,
            source,
            stamp,
            bytes,
            limit,
        };
        result.verify_name()?;
        Ok(result)
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Observe metadata on the original held descriptor, not a fresh name lookup.
    pub fn open_metadata(&self) -> io::Result<Metadata> {
        self.source.metadata()
    }

    /// Revalidate the original identity and exact bytes even on a no-op.
    /// Stage in the held directory, sync the staged file and rename over
    /// the observed basename after one final validation. A change in the
    /// interval between validation and rename cannot be ruled out.
    ///
    /// Preserve mode bits and owner/group, but not extended attributes or
    /// ACLs. The operation does not guarantee directory crash durability.
    pub fn replace_if_unchanged(&self, replacement: &[u8]) -> io::Result<bool> {
        self.replace_if_unchanged_checked(replacement, || Ok(()))
    }

    /// As above, with a caller check after staging and before replacing the
    /// name. The returned guard is held through the final identity check and
    /// rename. The check must not modify the guarded file. It runs even on a
    /// no-op; an error drops any temporary file and leaves the target alone.
    pub fn replace_if_unchanged_checked<T>(
        &self,
        replacement: &[u8],
        authorize: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<bool> {
        let temp = self.stage(replacement)?;
        self.verify_contents()?;
        let guard = authorize()?;
        let result = self.verify_name().and_then(|()| {
            if let Some(temp) = temp {
                temp.persist(self.name_in_directory())?;
                Ok(true)
            } else {
                Ok(false)
            }
        });
        drop(guard);
        result
    }

    fn name_in_directory(&self) -> PathBuf {
        descriptor_path(&self.directory).join(&self.name)
    }

    fn verify_name(&self) -> io::Result<()> {
        let named_parent = open_directory(&self.parent)?;
        if directory_identity(&named_parent)? != directory_identity(&self.directory)? {
            return Err(stale());
        }
        if Stamp::from(&self.source.metadata()?) != self.stamp
            || Stamp::from(&fs::symlink_metadata(self.name_in_directory())?) != self.stamp
        {
            return Err(stale());
        }
        Ok(())
    }

    fn verify_contents(&self) -> io::Result<()> {
        self.verify_name()?;
        let (named, stamp) = open_regular_child(&self.name_in_directory())?;
        if stamp != self.stamp || read_bounded(&named, stamp, self.limit)? != self.bytes {
            return Err(stale());
        }
        self.verify_name()
    }

    fn stage(&self, replacement: &[u8]) -> io::Result<Option<tempfile::NamedTempFile>> {
        if replacement.len() as u64 > self.limit {
            return Err(invalid("replacement exceeds the guarded file size limit"));
        }
        self.verify_contents()?;
        if replacement == self.bytes {
            return Ok(None);
        }
        let mode = self.stamp.mode & 0o7777;
        if mode & 0o222 == 0 || self.stamp.links != 1 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "guarded replacement requires a writable file with no other hard links",
            ));
        }
        let mut temp = tempfile::NamedTempFile::new_in(descriptor_path(&self.directory))?;
        temp.write_all(replacement)?;
        let metadata = temp.as_file().metadata()?;
        if (metadata.uid(), metadata.gid()) != (self.stamp.uid, self.stamp.gid) {
            fchown(temp.as_file(), Some(self.stamp.uid), Some(self.stamp.gid))?;
        }
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
        let staged = temp.as_file().metadata()?;
        if (staged.uid(), staged.gid(), staged.mode() & 0o7777)
            != (self.stamp.uid, self.stamp.gid, mode)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "cannot preserve the guarded file owner, group and mode",
            ));
        }
        temp.as_file().sync_all()?;
        Ok(Some(temp))
    }
}

fn descriptor_path(file: &File) -> PathBuf {
    Path::new("/proc/self/fd").join(file.as_raw_fd().to_string())
}

fn directory_identity(file: &File) -> io::Result<(u64, u64)> {
    let info = file.metadata()?;
    Ok((info.dev(), info.ino()))
}

fn open_directory_path(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

fn open_directory(path: &Path) -> io::Result<File> {
    let mut components = path.components();
    if components.next() != Some(Component::RootDir) {
        return Err(invalid("guarded directory requires an absolute path"));
    }
    let mut directory = open_directory_path(Path::new("/"))?;
    for component in components {
        let Component::Normal(name) = component else {
            return Err(invalid("guarded directory does not allow parent traversal"));
        };
        directory = open_directory_path(&descriptor_path(&directory).join(name))?;
    }
    Ok(directory)
}

fn open_regular_child(path: &Path) -> io::Result<(File, Stamp)> {
    let before = fs::symlink_metadata(path)?;
    if !before.is_file() {
        return Err(invalid(
            "guarded target must be a regular file, not a symlink",
        ));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let after = file.metadata()?;
    let stamp = Stamp::from(&before);
    if !after.is_file() || Stamp::from(&after) != stamp {
        return Err(stale());
    }
    Ok((file, stamp))
}

fn read_bounded(file: &File, stamp: Stamp, limit: u64) -> io::Result<Vec<u8>> {
    let bound = limit
        .checked_add(1)
        .ok_or_else(|| invalid("invalid file size limit"))?;
    if stamp.size > limit {
        return Err(invalid("guarded file exceeds its size limit"));
    }
    let mut bytes = Vec::new();
    file.take(bound).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(invalid("guarded file exceeds its size limit"));
    }
    if bytes.len() as u64 != stamp.size || Stamp::from(&file.metadata()?) != stamp {
        return Err(stale());
    }
    Ok(bytes)
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

fn stale() -> io::Error {
    io::Error::other("local file changed after preflight")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_authority_refusal_discards_stage_and_checks_noop() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("fixture.cue");
        fs::write(&path, b"original")?;
        assert!(GuardedLocalFile::read(&path, 7).is_err());
        let guarded = GuardedLocalFile::read(&path, 100)?;
        for (replacement, staged) in [(b"proposed", 2), (b"original", 1)] {
            let result = guarded.replace_if_unchanged_checked(replacement, || {
                assert_eq!(fs::read_dir(directory.path())?.count(), staged);
                assert_eq!(fs::read(&path)?, b"original");
                Err::<(), _>(io::Error::new(io::ErrorKind::WouldBlock, "caller refused"))
            });
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WouldBlock);
            assert_eq!(fs::read(&path)?, b"original");
            assert_eq!(fs::read_dir(directory.path())?.count(), 1);
        }
        let result = guarded
            .replace_if_unchanged_checked(b"proposed", || fs::write(&path, b"late external edit"));
        assert!(result.is_err());
        assert_eq!(fs::read(&path)?, b"late external edit");
        assert_eq!(fs::read_dir(directory.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn all_components_refuse_symlinks_and_a_different_directory_at_the_same_path() -> io::Result<()>
    {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir()?;
        let album = root.path().join("album");
        let separate = root.path().join("separate");
        fs::create_dir(&album)?;
        fs::create_dir(&separate)?;
        let actual = album.join("fixture.cue");
        let unrelated = separate.join("fixture.cue");
        fs::write(&actual, b"same bytes")?;
        fs::write(&unrelated, b"same bytes")?;
        let alias = root.path().join("alias");
        symlink(&album, &alias)?;
        assert!(GuardedLocalFile::read(&alias.join("fixture.cue"), 100).is_err());
        symlink(&unrelated, album.join("alias.cue"))?;
        assert!(GuardedLocalFile::read(&album.join("alias.cue"), 100).is_err());

        let guarded = GuardedLocalFile::read(&actual, 100)?;
        let preserved = root.path().join("preserved");
        fs::rename(&album, &preserved)?;
        fs::rename(&separate, &album)?;
        assert!(guarded.replace_if_unchanged(b"proposed").is_err());
        assert_eq!(fs::read(&actual)?, b"same bytes");
        assert_eq!(fs::read(preserved.join("fixture.cue"))?, b"same bytes");
        Ok(())
    }
}
