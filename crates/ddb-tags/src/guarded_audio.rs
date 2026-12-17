//! Held-descriptor optimistic replacement for large local audio files.
use rustix::{
    fs::{self as linux_fs, Mode, OFlags},
    io::Errno,
};
use std::{
    ffi::OsString,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{fchown, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Component, Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Stamp {
    dev: u64,
    inode: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    mode: u32,
    uid: u32,
    gid: u32,
    links: u64,
}

impl Stamp {
    pub(crate) fn is_inode(self, dev: u64, inode: u64) -> bool {
        self.dev == dev && self.inode == inode
    }
}

impl From<&Metadata> for Stamp {
    fn from(value: &Metadata) -> Self {
        Self {
            dev: value.dev(),
            inode: value.ino(),
            len: value.len(),
            modified: (value.mtime(), value.mtime_nsec()),
            changed: (value.ctime(), value.ctime_nsec()),
            mode: value.mode(),
            uid: value.uid(),
            gid: value.gid(),
            links: value.nlink(),
        }
    }
}

pub(crate) struct LocalAudio {
    parent: PathBuf,
    directory: File,
    name: OsString,
    pub file: File,
    stamp: Stamp,
}

impl LocalAudio {
    pub fn open(path: &Path) -> io::Result<Self> {
        let parent = path
            .parent()
            .filter(|parent| parent.is_absolute())
            .ok_or_else(|| invalid("audio metadata requires an absolute local path"))?
            .to_owned();
        let name = path
            .file_name()
            .ok_or_else(|| invalid("audio metadata requires a local filename"))?
            .to_owned();
        let directory = open_directory(&parent)?;
        let named = fd_path(&directory).join(&name);
        let before = fs::symlink_metadata(&named)?;
        if !before.is_file() {
            return Err(invalid(
                "audio metadata target must be a regular file, not a symlink",
            ));
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&named)?;
        let stamp = Stamp::from(&before);
        let result = Self {
            parent,
            directory,
            name,
            file,
            stamp,
        };
        result.verify_name()?;
        Ok(result)
    }

    pub fn len(&self) -> u64 {
        self.stamp.len
    }

    pub fn stamp(&self) -> Stamp {
        self.stamp
    }

    pub fn directory_stamp(&self) -> io::Result<(u64, u64)> {
        directory_identity(&self.directory)
    }

    pub fn keep_checked(self, recheck: impl FnOnce() -> io::Result<()>) -> io::Result<File> {
        self.ensure_writable()?;
        recheck()?;
        self.ensure_writable()?;
        self.verify_name()?;
        Ok(self.file)
    }

    pub fn ensure_writable(&self) -> io::Result<()> {
        self.replacement_authority().map(|_| ())
    }

    fn replacement_authority(&self) -> io::Result<Option<Vec<u8>>> {
        if self.stamp.mode & 0o222 == 0 || self.stamp.links != 1 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "audio metadata update requires a writable file with no other hard links",
            ));
        }
        self.verify_name()?;
        // Directory rename permission is not effective permission to write
        // this file. Ask the kernel without truncating or changing the data.
        let writable = File::from(linux_fs::open(
            self.name_in_directory(),
            OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let current = writable.metadata()?;
        if !current.is_file() || Stamp::from(&current) != self.stamp {
            return Err(stale());
        }
        let label = replacement_label(&writable)?;
        if Stamp::from(&writable.metadata()?) != self.stamp {
            return Err(stale());
        }
        Ok(label)
    }

    fn verify_replacement_security(
        &self,
        staged: &File,
        original_label: Option<&[u8]>,
    ) -> io::Result<()> {
        if replacement_label(staged)?.as_deref() != original_label
            || self.replacement_authority()?.as_deref() != original_label
        {
            return Err(unsupported_attributes());
        }
        Ok(())
    }

    fn name_in_directory(&self) -> PathBuf {
        fd_path(&self.directory).join(&self.name)
    }

    pub(crate) fn verify_name(&self) -> io::Result<()> {
        let directory = directory_identity(&open_directory(&self.parent)?)?;
        if directory != directory_identity(&self.directory)?
            || !self.file.metadata()?.is_file()
            || Stamp::from(&self.file.metadata()?) != self.stamp
            || Stamp::from(&fs::symlink_metadata(self.name_in_directory())?) != self.stamp
        {
            return Err(stale());
        }
        Ok(())
    }

    pub fn verify_metadata(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.verify_name()?;
        self.file.rewind()?;
        let mut buffer = [0; 8192];
        for chunk in bytes.chunks(buffer.len()) {
            self.file.read_exact(&mut buffer[..chunk.len()])?;
            if buffer[..chunk.len()] != *chunk {
                return Err(stale());
            }
        }
        self.verify_name()
    }

    /// Stage a container rewrite via the held directory. The final stamp
    /// recheck is optimistic: ordinary rename is not a filesystem CAS.
    pub(crate) fn replace_streamed_checked(
        mut self,
        stage: impl FnOnce(&mut File, &mut File) -> io::Result<()>,
        recheck: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<File> {
        let label = self.replacement_authority()?;
        let mut temp = tempfile::NamedTempFile::new_in(fd_path(&self.directory))?;
        stage(&mut self.file, temp.as_file_mut())?;

        // Never publish a replacement with different ownership. Unlike
        // other writers this path does not attempt to change owner/group.
        let staged = temp.as_file().metadata()?;
        if (staged.uid(), staged.gid()) != (self.stamp.uid, self.stamp.gid) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "cannot preserve original media target ownership",
            ));
        }
        let mode = self.stamp.mode & 0o7777;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
        if temp.as_file().metadata()?.mode() & 0o7777 != mode {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "cannot preserve original media target mode",
            ));
        }
        temp.as_file().sync_all()?;
        self.verify_name()?;
        recheck()?;
        self.verify_replacement_security(temp.as_file(), label.as_deref())?;
        self.verify_name()?;
        Ok(temp.persist(self.name_in_directory())?)
    }

    pub fn replace_metadata_checked<G>(
        mut self,
        original: &[u8],
        replacement: &[u8],
        recheck: impl FnOnce() -> io::Result<G>,
    ) -> io::Result<()> {
        self.verify_metadata(original)?;
        let label = self.replacement_authority()?;
        let mut temp = tempfile::NamedTempFile::new_in(fd_path(&self.directory))?;
        temp.write_all(replacement)?;
        let offset = original.len() as u64;
        self.file.seek(SeekFrom::Start(offset))?;
        let length = self.stamp.len.checked_sub(offset).ok_or_else(stale)?;
        if io::copy(&mut (&mut self.file).take(length), &mut temp)? != length {
            return Err(stale());
        }
        let staged = temp.as_file().metadata()?;
        if (staged.uid(), staged.gid()) != (self.stamp.uid, self.stamp.gid) {
            fchown(temp.as_file(), Some(self.stamp.uid), Some(self.stamp.gid))?;
        }
        let mode = self.stamp.mode & 0o7777;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
        let staged = temp.as_file().metadata()?;
        if (staged.uid(), staged.gid(), staged.mode() & 0o7777)
            != (self.stamp.uid, self.stamp.gid, mode)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "cannot preserve original media target ownership and mode",
            ));
        }
        temp.as_file().sync_all()?;
        self.verify_metadata(original)?;
        self.verify_replacement_security(temp.as_file(), label.as_deref())?;
        // A caller may return a scope guard to keep its authorization valid
        // through the final name check and publication, not during the copy.
        let _authorization = recheck()?;
        self.verify_name()?;
        temp.persist(self.name_in_directory())?;
        Ok(())
    }
}

fn unsupported_attributes() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "cannot safely preserve media ACLs or extended attributes",
    )
}

/// Reject ACLs and observed attributes we do not preserve. The ordinary
/// SELinux label is allowed only when the filesystem gives the staged file
/// the same bytes. Never copy attributes or set a label.
fn replacement_label(file: &File) -> io::Result<Option<Vec<u8>>> {
    match linux_fs::fgetxattr_query(file, "system.posix_acl_access") {
        Ok(_) => return Err(unsupported_attributes()),
        Err(Errno::NODATA | Errno::OPNOTSUPP) => (),
        Err(error) => return Err(error.into()),
    }
    let mut names = [0; 4096];
    let read = match linux_fs::flistxattr(file, &mut names[..]) {
        Ok(read) => read,
        Err(Errno::OPNOTSUPP) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut label = None;
    for name in names[..read]
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        if name != b"security.selinux" || label.is_some() {
            return Err(unsupported_attributes());
        }
        let mut label_bytes = [0; 4096];
        let read = linux_fs::fgetxattr(file, "security.selinux", &mut label_bytes[..])?;
        label = Some(label_bytes[..read].to_vec());
    }
    Ok(label)
}

fn fd_path(file: &File) -> PathBuf {
    Path::new("/proc/self/fd").join(file.as_raw_fd().to_string())
}

pub(crate) fn directory_identity(file: &File) -> io::Result<(u64, u64)> {
    let info = file.metadata()?;
    Ok((info.dev(), info.ino()))
}

pub(crate) fn open_directory(path: &Path) -> io::Result<File> {
    let mut components = path.components();
    if components.next() != Some(Component::RootDir) {
        return Err(invalid(
            "audio metadata target requires an absolute directory",
        ));
    }
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW);
    let mut directory = options.open("/")?;
    for component in components {
        let Component::Normal(child) = component else {
            return Err(invalid(
                "audio metadata target does not permit parent traversal",
            ));
        };
        directory = options.open(fd_path(&directory).join(child))?;
    }
    Ok(directory)
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

fn stale() -> io::Error {
    io::Error::other("media target changed after preview")
}
