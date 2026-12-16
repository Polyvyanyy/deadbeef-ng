//! Guarded, opt-in native Linux desktop Trash. No copy, unlink, or fallback.
//!
//! GIO acts on the original absolute pathname. Even the immediately preceding
//! descriptor and name checks are optimistic, not a filesystem CAS against an
//! external concurrent rename. Verify the original descriptor at the reported
//! destination afterwards; uncertain results stop the batch and are not retried.

use ddb_tags::{inspect_native_audio_header, NativeAudioHeader};
use ddb_vfs::GuardedLocalDirectory;
use gio::prelude::{FileExt, VfsExt};
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs::{self, File, Metadata},
    io::{self, Read},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Component, Path, PathBuf},
};

const MAX_FILES: usize = 32;
const MAX_PATH_BYTES: usize = 4_095;
const MAX_COMPONENTS: usize = 128;
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const MAX_INFO_BYTES: u64 = (MAX_PATH_BYTES as u64) * 3 + 512;

pub(crate) struct InspectedTrash {
    home: HomeTrash,
    sources: Vec<Source>,
}

pub(crate) struct TrashOutcome {
    pub(crate) path: PathBuf,
    pub(crate) result: TrashResult,
}

pub(crate) enum TrashResult {
    Trashed,
    Failed(io::Error),
    /// The OS call may have acted, but the effects were not verified.
    StartedUnverified(io::Error),
    NotAttempted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
    uid: u32,
    gid: u32,
    mode: u32,
    links: u64,
}

impl Stamp {
    fn new(meta: &Metadata) -> io::Result<Self> {
        if !meta.is_file() || meta.nlink() != 1 || meta.len() > MAX_FILE_BYTES {
            return Err(unsupported("Trash requires one regular local media file with exactly one hard link and a supported size"));
        }
        Ok(Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
            ctime: (meta.ctime(), meta.ctime_nsec()),
            uid: meta.uid(),
            gid: meta.gid(),
            mode: meta.mode(),
            links: meta.nlink(),
        })
    }

    fn same_after_move(mut self, observed: Self) -> bool {
        // An otherwise identical moved inode is allowed to acquire a new ctime.
        self.ctime = observed.ctime;
        self == observed
    }
}

struct Source {
    path: PathBuf,
    directory: GuardedLocalDirectory,
    identity: (u64, u64),
    file: File,
    stamp: Stamp,
}

fn unsupported(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message)
}

fn stale() -> io::Error {
    io::Error::other("The file or its directory changed after review; reopen Move File to Trash")
}

fn display_path(path: &Path) -> io::Result<&str> {
    let name = path
        .to_str()
        .filter(|name| {
            !name.ends_with('/')
                && name.len() <= MAX_PATH_BYTES
                && !name.chars().any(|ch| {
                    ch.is_control()
                        || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                })
        })
        .ok_or_else(|| unsupported("This path cannot be displayed unambiguously for Trash"))?;
    let mut parts = path.components();
    if parts.next() != Some(Component::RootDir)
        || parts.clone().count() > MAX_COMPONENTS
        || parts.any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(unsupported("Trash requires a bounded absolute local path"));
    }
    Ok(name)
}

impl Source {
    fn inspect(path: &Path) -> io::Result<Self> {
        display_path(path)?;
        let parent = path.parent().ok_or_else(stale)?;
        let name = path.file_name().ok_or_else(stale)?;
        let directory = GuardedLocalDirectory::open_absolute(parent)?;
        let identity = directory.identity()?;
        let mut file = directory.open_regular(name)?;
        let stamp = Stamp::new(&file.metadata()?)?;
        let ext = path.extension().and_then(OsStr::to_str).unwrap_or_default();
        match inspect_native_audio_header(&mut file)? {
            Some(NativeAudioHeader::Flac { .. }) if ext.eq_ignore_ascii_case("flac") => (),
            Some(NativeAudioHeader::Dsf { .. }) if ext.eq_ignore_ascii_case("dsf") => (),
            _ => {
                return Err(unsupported(
                    "Trash supports whole local native FLAC and DSF only",
                ))
            }
        }
        if stamp.dev != identity.0 {
            return Err(unsupported(
                "A separately mounted file cannot be moved to Trash here",
            ));
        }
        let source = Self {
            path: path.to_path_buf(),
            directory,
            identity,
            file,
            stamp,
        };
        source.verify()?;
        Ok(source)
    }

    fn verify(&self) -> io::Result<()> {
        let parent = self.path.parent().ok_or_else(stale)?;
        let name = self.path.file_name().ok_or_else(stale)?;
        if self.directory.identity()? != self.identity
            || GuardedLocalDirectory::open_absolute(parent)
                .and_then(|directory| directory.identity())?
                != self.identity
            || Stamp::new(&self.file.metadata()?)? != self.stamp
            || Stamp::new(&self.directory.open_regular(name)?.metadata()?)? != self.stamp
        {
            return Err(stale());
        }
        Ok(())
    }
}

struct HomeTrash {
    path: PathBuf,
    desktop_home: PathBuf,
    desktop_home_dir: GuardedLocalDirectory,
    desktop_home_id: (u64, u64),
    directory: GuardedLocalDirectory,
    identity: (u64, u64),
}

fn child_directory(
    parent: &GuardedLocalDirectory,
    name: &OsStr,
) -> io::Result<Option<GuardedLocalDirectory>> {
    match parent.open_child(name) {
        Ok(child) => Ok(Some(child)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

impl HomeTrash {
    fn inspect(path: PathBuf, desktop_home: PathBuf) -> io::Result<Self> {
        display_path(&path)?;
        display_path(&desktop_home)?;
        let directory = GuardedLocalDirectory::open_absolute(&path)?;
        let desktop_home_dir = GuardedLocalDirectory::open_absolute(&desktop_home)?;
        let home = Self {
            identity: directory.identity()?,
            desktop_home_id: desktop_home_dir.identity()?,
            path,
            directory,
            desktop_home,
            desktop_home_dir,
        };
        home.verify()?;
        Ok(home)
    }

    fn files_path(&self) -> PathBuf {
        self.path.join("Trash").join("files")
    }

    fn verify(&self) -> io::Result<()> {
        if self.identity != self.directory.identity()?
            || self.identity != GuardedLocalDirectory::open_absolute(&self.path)?.identity()?
            || self.desktop_home_id != self.desktop_home_dir.identity()?
            || self.desktop_home_id
                != GuardedLocalDirectory::open_absolute(&self.desktop_home)?.identity()?
        {
            return Err(stale());
        }
        // Native GIO selects the home Trash by comparing the source parent
        // device to GLib's desktop home, not just the XDG data directory.
        if self.desktop_home_id.0 != self.identity.0 {
            return Err(unsupported(
                "The desktop home and its Trash are on different filesystems",
            ));
        }
        // GIO creates missing dirs only after an explicit confirmed publish.
        // Reject pre-existing symlinks, mount crossings and non-directories.
        if let Some(trash) = child_directory(&self.directory, OsStr::new("Trash"))? {
            if trash.identity()?.0 != self.identity.0 {
                return Err(unsupported("The desktop Trash is on another filesystem"));
            }
            for name in ["files", "info"] {
                if let Some(dir) = child_directory(&trash, OsStr::new(name))? {
                    if dir.identity()?.0 != self.identity.0 {
                        return Err(unsupported("The desktop Trash is on another filesystem"));
                    }
                }
            }
        }
        Ok(())
    }

    fn verify_moved(&self, source: &Source) -> io::Result<()> {
        self.verify()?;
        // Read only the kernel's spelling of our still-held descriptor.
        // This path is never passed to GIO or used as a source operation.
        let route = fs::read_link(format!("/proc/self/fd/{}", source.file.as_raw_fd()))?;
        if route.parent() != Some(self.files_path().as_path()) {
            return Err(io::Error::other(
                "The desktop did not verify the expected Trash destination",
            ));
        }
        let trash = self.directory.open_child(OsStr::new("Trash"))?;
        let dir = trash.open_child(OsStr::new("files"))?;
        let name = route.file_name().ok_or_else(stale)?;
        let destination = dir.open_regular(name)?;
        let current = Stamp::new(&source.file.metadata()?)?;
        if !source.stamp.same_after_move(current)
            || Stamp::new(&destination.metadata()?)? != current
        {
            return Err(io::Error::other(
                "The original file could not be verified in the desktop Trash",
            ));
        }
        let mut sidecar_name = name.to_os_string();
        sidecar_name.push(".trashinfo");
        let info = trash
            .open_child(OsStr::new("info"))?
            .open_regular(&sidecar_name)?;
        let mut record = String::new();
        info.take(MAX_INFO_BYTES + 1).read_to_string(&mut record)?;
        let decoded = record
            .lines()
            .find_map(|line| line.strip_prefix("Path="))
            .and_then(|escaped| gio::glib::uri_unescape_string(escaped, None::<&str>));
        if record.len() as u64 > MAX_INFO_BYTES
            || record.lines().next() != Some("[Trash Info]")
            || !decoded
                .as_deref()
                .is_some_and(|path| Path::new(path) == source.path)
        {
            return Err(io::Error::other(
                "The desktop Trash restore record could not be verified",
            ));
        }
        Ok(())
    }
}

fn gio_error(error: gio::glib::Error) -> io::Error {
    if error.matches(gio::IOErrorEnum::NotSupported) {
        io::Error::new(io::ErrorKind::Unsupported, error)
    } else {
        io::Error::other(error)
    }
}

fn no_portals() -> io::Result<()> {
    // The supported contract is the packaged/native Linux app, not a redirected
    // portal/remote implementation. Do not change process or user settings.
    if Path::new("/.flatpak-info").exists()
        || std::env::var_os("FLATPAK_ID").is_some()
        || std::env::var_os("SNAP").is_some()
        || ["GTK_USE_PORTAL", "GIO_USE_PORTALS"]
            .into_iter()
            .any(|name| {
                std::env::var_os(name).is_some_and(|value| !value.is_empty() && value != "0")
            })
    {
        return Err(unsupported(
            "Move File to Trash requires the native Linux desktop handler",
        ));
    }
    Ok(())
}

fn native_gio(path: &Path) -> io::Result<gio::File> {
    let file = gio::Vfs::local().file_for_path(display_path(path)?);
    if !file.is_native() || file.path().as_deref() != Some(path) {
        return Err(unsupported(
            "The original absolute path is not a native desktop file",
        ));
    }
    Ok(file)
}

fn known_filesystem(path: &Path) -> io::Result<()> {
    let info = native_gio(path)?
        .query_filesystem_info(
            "filesystem::type,filesystem::remote,filesystem::readonly",
            gio::Cancellable::NONE,
        )
        .map_err(gio_error)?;
    let kind = info.attribute_string("filesystem::type");
    if !matches!(
        kind.as_deref(),
        Some(
            "ext2"
                | "ext3"
                | "ext4"
                | "ext2/ext3"
                | "ext2/ext3/ext4"
                | "btrfs"
                | "xfs"
                | "f2fs"
                | "tmpfs"
        )
    ) || info.boolean("filesystem::remote")
        || info.boolean("filesystem::readonly")
    {
        return Err(unsupported(
            "Move File to Trash is unavailable on this filesystem",
        ));
    }
    Ok(())
}

pub(crate) fn inspect_many(paths: &[PathBuf]) -> io::Result<InspectedTrash> {
    no_portals()?;
    let home = gio::glib::user_data_dir();
    inspect_in(paths, home, gio::glib::home_dir(), known_filesystem)
}

fn inspect_in(
    paths: &[PathBuf],
    home: PathBuf,
    desktop_home: PathBuf,
    mut check_filesystem: impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<InspectedTrash> {
    if paths.is_empty() || paths.len() > MAX_FILES {
        return Err(unsupported(
            "Move File to Trash accepts 1–32 distinct native media files",
        ));
    }
    let home = HomeTrash::inspect(home, desktop_home)?;
    check_filesystem(&home.path)?;
    check_filesystem(&home.desktop_home)?;
    let mut seen = HashSet::with_capacity(paths.len());
    let mut sources = Vec::with_capacity(paths.len());
    for path in paths {
        let source = Source::inspect(path).map_err(|err| with_path(path, err))?;
        if source.stamp.dev != home.identity.0 || path.starts_with(home.path.join("Trash")) {
            return Err(unsupported(
                "This file is not on the desktop Trash filesystem or is already in Trash",
            ));
        }
        if !seen.insert((source.stamp.dev, source.stamp.ino)) {
            return Err(unsupported(
                "The selection includes the same physical file more than once",
            ));
        }
        check_filesystem(path).map_err(|err| with_path(path, err))?;
        sources.push(source);
    }
    Ok(InspectedTrash { home, sources })
}

fn with_path(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

fn uncertain(error: io::Error) -> TrashResult {
    TrashResult::StartedUnverified(io::Error::other(format!(
        "{error}. Check the desktop Trash and the original location before retrying"
    )))
}

impl InspectedTrash {
    /// Whole-batch preflight. Safe on a background worker before taking the
    /// final Core authority; publish repeats it before any move.
    pub(crate) fn verify(&self) -> io::Result<()> {
        self.home.verify()?;
        for source in &self.sources {
            source
                .verify()
                .map_err(|err| with_path(&source.path, err))?;
        }
        Ok(())
    }

    /// Only call after explicit user confirmation, under fresh Core authority
    /// and off UI/audio threads. Initial stale input acts on nothing. After a
    /// per-file failure or uncertain result every later file is NotAttempted.
    pub(crate) fn publish(self) -> io::Result<Vec<TrashOutcome>> {
        no_portals()?;
        self.publish_with(|home, source| {
            let file = match native_gio(&source.path) {
                Ok(file) => file,
                Err(error) => return TrashResult::Failed(error),
            };
            // Allow only the reviewed native home Trash and final exact source.
            let checked = home.verify().and_then(|()| source.verify());
            if let Err(error) = checked {
                return TrashResult::Failed(error);
            }
            match file.trash(gio::Cancellable::NONE) {
                Ok(()) => match home.verify_moved(source) {
                    Ok(()) => TrashResult::Trashed,
                    Err(error) => uncertain(error),
                },
                Err(error) if source.verify().is_err() => uncertain(gio_error(error)),
                Err(error) => TrashResult::Failed(gio_error(error)),
            }
        })
    }

    fn publish_with(
        self,
        mut action: impl FnMut(&HomeTrash, &Source) -> TrashResult,
    ) -> io::Result<Vec<TrashOutcome>> {
        self.verify()?;
        let mut stopped = false;
        Ok(self
            .sources
            .into_iter()
            .map(|source| {
                let result = if stopped {
                    TrashResult::NotAttempted
                } else {
                    let result = action(&self.home, &source);
                    stopped = !matches!(result, TrashResult::Trashed);
                    result
                };
                TrashOutcome {
                    path: source.path,
                    result,
                }
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, os::unix::fs::symlink};

    const FLAC: &[u8] = include_bytes!("../../../tests/fixtures/fixed.flac");

    fn setup(names: &[&str]) -> io::Result<(tempfile::TempDir, PathBuf, Vec<PathBuf>)> {
        let root = tempfile::tempdir()?;
        let home = root.path().join("data");
        fs::create_dir(&home)?;
        let files = names
            .iter()
            .map(|name| root.path().join(name))
            .collect::<Vec<_>>();
        for path in &files {
            fs::write(path, FLAC)?;
        }
        Ok((root, home, files))
    }

    #[test]
    fn preview_rejects_aliases_and_detects_same_name_replacement_before_any_call() -> io::Result<()>
    {
        let (root, home, files) = setup(&["one.flac", "two.flac"])?;
        let alias = root.path().join("alias.flac");
        symlink(&files[0], &alias)?;
        assert!(inspect_in(&[alias], home.clone(), home.clone(), |_| Ok(())).is_err());
        let folder_alias = root.path().join("parent-alias");
        symlink(root.path(), &folder_alias)?;
        assert!(inspect_in(
            &[folder_alias.join("one.flac")],
            home.clone(),
            home.clone(),
            |_| Ok(())
        )
        .is_err());
        assert!(inspect_in(
            &[files[0].clone(), files[0].clone()],
            home.clone(),
            home.clone(),
            |_| Ok(())
        )
        .is_err());
        let linked = root.path().join("hard-link.flac");
        fs::hard_link(&files[0], &linked)?;
        assert!(inspect_in(&files, home.clone(), home.clone(), |_| Ok(())).is_err());
        fs::remove_file(linked)?;
        let fake = root.path().join("not-media.dsf");
        fs::write(&fake, FLAC)?;
        assert!(inspect_in(&[fake], home.clone(), home.clone(), |_| Ok(())).is_err());

        let plan = inspect_in(&files, home.clone(), home.clone(), |_| Ok(()))?;
        fs::rename(&files[1], root.path().join("original.flac"))?;
        fs::write(&files[1], FLAC)?;
        let calls = Cell::new(0);
        assert!(plan
            .publish_with(|_, _| {
                calls.set(calls.get() + 1);
                TrashResult::Trashed
            })
            .is_err());
        assert_eq!(calls.get(), 0);
        assert!(!home.join("Trash").exists());
        Ok(())
    }

    #[test]
    fn only_confirmed_prefix_is_reported_as_trashed_and_ambiguous_result_stops() -> io::Result<()> {
        let (_root, home, files) = setup(&["one.flac", "two.flac", "three.flac"])?;
        let plan = inspect_in(&files, home.clone(), home.clone(), |_| Ok(()))?;
        let calls = Cell::new(0);
        let outcomes = plan.publish_with(|_, _| {
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                TrashResult::Trashed
            } else {
                TrashResult::StartedUnverified(io::Error::other("injected uncertainty"))
            }
        })?;
        assert_eq!(calls.get(), 2);
        assert_eq!(
            outcomes.iter().map(|row| &row.path).collect::<Vec<_>>(),
            files.iter().collect::<Vec<_>>()
        );
        assert!(matches!(outcomes[0].result, TrashResult::Trashed));
        assert!(matches!(
            outcomes[1].result,
            TrashResult::StartedUnverified(_)
        ));
        assert!(matches!(outcomes[2].result, TrashResult::NotAttempted));
        assert!(!home.join("Trash").exists());
        Ok(())
    }
}
