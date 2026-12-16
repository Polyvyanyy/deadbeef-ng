//! Retain an exact output ancestry observed in a read-only preview.
use ddb_vfs::GuardedLocalDirectory;
use std::{
    collections::{btree_map::Entry, BTreeMap, BTreeSet},
    ffi::OsStr,
    fs, io,
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

const MAX_DEPTH: usize = 32;
type Identity = (u64, u64);
type Directory = Arc<GuardedLocalDirectory>;

pub(super) struct Output {
    pub directory: PathBuf,
    pub name: String,
}

impl Output {
    pub fn relative_path(&self) -> PathBuf {
        self.directory.join(&self.name)
    }
}

pub(super) fn source_relatives(sources: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    let parents = sources
        .iter()
        .map(|path| {
            path.parent()
                .filter(|parent| parent.is_absolute())
                .ok_or_else(|| io::Error::other("Folder preservation requires local file paths"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let first = parents
        .first()
        .ok_or_else(|| io::Error::other("No source folders selected"))?;
    let common = first
        .ancestors()
        .find(|root| parents.iter().all(|parent| parent.starts_with(root)))
        .filter(|root| root.parent().is_some())
        .ok_or_else(|| io::Error::other("Select files within a common source folder below /"))?;
    parents
        .iter()
        .map(|parent| {
            let relative = parent
                .strip_prefix(common)
                .map_err(|_| io::Error::other("A source has no common folder"))?;
            for (depth, component) in relative.components().enumerate() {
                if depth >= MAX_DEPTH {
                    return Err(io::Error::other("Preserved folder structure is too deep"));
                }
                let Component::Normal(name) = component else {
                    return Err(io::Error::other("Invalid relative source folder"));
                };
                if name
                    .to_str()
                    .is_none_or(|text| text.chars().any(char::is_control))
                {
                    return Err(io::Error::other(
                        "A source folder cannot be displayed as a safe output path",
                    ));
                }
            }
            Ok(relative.to_owned())
        })
        .collect()
}

pub(super) struct FolderPlan {
    // None denotes a node which did not exist at preview time.
    nodes: BTreeMap<PathBuf, Option<Identity>>,
}

pub(super) struct OpenFolders {
    directories: BTreeMap<PathBuf, Directory>,
    created: BTreeMap<PathBuf, Identity>,
}

impl OpenFolders {
    pub fn directory(&self, path: &Path) -> io::Result<&GuardedLocalDirectory> {
        self.directories
            .get(path)
            .map(Arc::as_ref)
            .ok_or_else(|| io::Error::other("The output directory was not pinned"))
    }
}

fn location(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("Output subfolder {}: {error}", path.display()),
    )
}

fn changed(path: &Path) -> io::Error {
    location(
        path,
        io::Error::other("folder changed after preview; preview again"),
    )
}

fn read_child(parent: &GuardedLocalDirectory, name: &OsStr) -> io::Result<Option<Directory>> {
    match parent.open_child(name) {
        Ok(directory) => Ok(Some(Arc::new(directory))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn identity(directory: Option<&GuardedLocalDirectory>) -> io::Result<Option<Identity>> {
    directory.map(GuardedLocalDirectory::identity).transpose()
}

fn checked_device(
    directory: Option<&GuardedLocalDirectory>,
    device: u64,
) -> io::Result<Option<Identity>> {
    let node = identity(directory)?;
    if node.is_some_and(|(actual, _)| actual != device) {
        return Err(io::Error::other(
            "an output subfolder crosses a filesystem boundary",
        ));
    }
    Ok(node)
}

fn walk(
    root: &Directory,
    relative: &Path,
    mut next: impl FnMut(Option<&GuardedLocalDirectory>, &Path, &OsStr) -> io::Result<Option<Directory>>,
) -> io::Result<Option<Directory>> {
    let mut current = Some(root.clone());
    let mut prefix = PathBuf::new();
    for part in relative.components() {
        let Component::Normal(name) = part else {
            return Err(io::Error::other("Invalid relative output folder"));
        };
        prefix.push(name);
        current =
            next(current.as_deref(), &prefix, name).map_err(|error| location(&prefix, error))?;
    }
    Ok(current)
}

impl FolderPlan {
    pub fn capture(root: &Directory, outputs: &[Output]) -> io::Result<Self> {
        let device = root.identity()?.0;
        let mut nodes = BTreeMap::new();
        let mut seen = BTreeSet::new();
        let mut folded = BTreeSet::new();
        for output in outputs {
            if !seen.insert(&output.directory) {
                continue;
            }
            walk(root, &output.directory, |parent, prefix, name| {
                let child = parent
                    .map(|parent| read_child(parent, name))
                    .transpose()?
                    .flatten();
                let found = checked_device(child.as_deref(), device)?;
                match nodes.entry(prefix.to_owned()) {
                    Entry::Vacant(entry) => {
                        let key = prefix
                            .to_str()
                            .ok_or_else(|| io::Error::other("Output subfolder is not UTF-8"))?
                            .to_lowercase();
                        if !folded.insert(key) {
                            return Err(io::Error::other(
                                "ambiguous case-equivalent output folders",
                            ));
                        }
                        entry.insert(found);
                    }
                    Entry::Occupied(entry) if *entry.get() != found => {
                        return Err(io::Error::other("folder changed during preview"));
                    }
                    Entry::Occupied(_) => {}
                }
                Ok(child)
            })?;
        }
        for output in outputs {
            let path = output.relative_path();
            if path
                .to_str()
                .is_some_and(|path| folded.contains(&path.to_lowercase()))
            {
                return Err(io::Error::other(format!(
                    "Output file also names a preserved folder: {}",
                    path.display()
                )));
            }
        }
        Ok(Self { nodes })
    }

    fn expected(&self, prefix: &Path) -> io::Result<Option<Identity>> {
        self.nodes
            .get(prefix)
            .copied()
            .ok_or_else(|| io::Error::other("output folder not included in the preview"))
    }

    fn check_path(
        &self,
        root: &Directory,
        relative: &Path,
        created: &BTreeMap<PathBuf, Identity>,
    ) -> io::Result<Option<Directory>> {
        walk(root, relative, |parent, prefix, name| {
            let child = parent
                .map(|parent| read_child(parent, name))
                .transpose()?
                .flatten();
            let expected = created.get(prefix).copied().or(self.expected(prefix)?);
            if identity(child.as_deref())? != expected {
                return Err(io::Error::other(
                    "folder changed after preview; preview again",
                ));
            }
            Ok(child)
        })
    }

    /// Validate all observed folders and refuse occupied output names without
    /// resolving a path into any not-yet-created folder.
    pub fn check_destinations(&self, root: &Directory, outputs: &[Output]) -> io::Result<()> {
        let mut dirs = BTreeMap::new();
        for output in outputs {
            let directory = match dirs.entry(&output.directory) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    entry.insert(self.check_path(root, &output.directory, &BTreeMap::new())?)
                }
            };
            let Some(directory) = directory else {
                continue;
            };
            let path = directory.child_path(OsStr::new(&output.name))?;
            match fs::symlink_metadata(path) {
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!(
                            "Output already exists: {}",
                            output.relative_path().display()
                        ),
                    ))
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(location(&output.relative_path(), error)),
            }
        }
        Ok(())
    }

    /// At run time, materialize only the missing components from the preview,
    /// never following a symlink and never accepting a newly appearing name.
    /// Newly created empty folders can remain after a cancellation or I/O error.
    pub fn materialize(
        &self,
        root: &Directory,
        outputs: &[Output],
        cancel: &AtomicBool,
    ) -> io::Result<OpenFolders> {
        let device = root.identity()?.0;
        let mut directories = BTreeMap::new();
        let mut created = BTreeMap::new();
        for output in outputs {
            let Entry::Vacant(entry) = directories.entry(output.directory.clone()) else {
                continue;
            };
            let directory = walk(root, &output.directory, |parent, prefix, name| {
                if cancel.load(Ordering::Acquire) {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "conversion cancelled",
                    ));
                }
                let parent = parent.ok_or_else(|| io::Error::other("output parent not opened"))?;
                let expected = created.get(prefix).copied().or(self.expected(prefix)?);
                let child = if let Some(expected) = expected {
                    let child = read_child(parent, name)?
                        .ok_or_else(|| io::Error::other("output subfolder disappeared"))?;
                    if child.identity()? != expected {
                        return Err(io::Error::other(
                            "folder changed after preview; preview again",
                        ));
                    }
                    child
                } else {
                    let child = Arc::new(parent.create_child(name)?);
                    let node = child.identity()?;
                    if node.0 != device {
                        return Err(io::Error::other(
                            "an output subfolder crosses a filesystem boundary",
                        ));
                    }
                    created.insert(prefix.to_owned(), node);
                    child
                };
                Ok(Some(child))
            })?
            .ok_or_else(|| changed(&output.directory))?;
            entry.insert(directory);
        }
        Ok(OpenFolders {
            directories,
            created,
        })
    }

    pub fn recheck_leaf(
        &self,
        root: &Directory,
        dirs: &OpenFolders,
        output: &Output,
    ) -> io::Result<()> {
        let path = &output.directory;
        let directory = self
            .check_path(root, path, &dirs.created)?
            .ok_or_else(|| changed(path))?;
        if directory.identity()? != dirs.directory(path)?.identity()? {
            return Err(changed(path));
        }
        Ok(())
    }
}
