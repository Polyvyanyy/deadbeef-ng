//! Resolve declared local CUE FILE names without silently retargeting them.

use super::{invalid, IMPORT_LIMIT};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Component, Path, PathBuf},
};

#[derive(Clone)]
pub(super) struct LocalCueFiles {
    sheet: PathBuf,
    single_hint: Option<PathBuf>,
    per_file: bool,
    pub(super) paths: BTreeMap<String, PathBuf>,
}

impl LocalCueFiles {
    pub(super) fn read<'a>(
        sheet: &Path,
        names: impl IntoIterator<Item = &'a str>,
        single_hint: Option<&Path>,
        per_file: bool,
    ) -> io::Result<Self> {
        let names: BTreeSet<_> = names.into_iter().collect();
        let base = sheet
            .parent()
            .ok_or_else(|| invalid("CUE path has no directory"))?;
        let single = names.len() == 1;
        let sheet_stem = single.then(|| stem(sheet)).flatten();
        let mut paths = BTreeMap::new();
        let mut missing = Vec::new();
        let mut wanted = BTreeSet::new();
        for name in names {
            let relative = name.replace('\\', "/");
            let file = base.join(&relative);
            match fs::metadata(&file) {
                Ok(meta) if meta.is_file() => {
                    paths.insert(name.to_owned(), file);
                    continue;
                }
                Ok(_) => return Err(invalid("CUE FILE is not regular media")),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    if fs::symlink_metadata(&file).is_ok() {
                        return Err(invalid(
                            "unavailable CUE FILE link; not substituting a sibling",
                        ));
                    }
                }
                Err(error) => return Err(error),
            }
            let relative = Path::new(&relative);
            let file_stem = (per_file
                && relative.components().count() == 1
                && matches!(relative.components().next(), Some(Component::Normal(_))))
            .then(|| stem(relative))
            .flatten();
            let stems: BTreeSet<_> = file_stem.into_iter().chain(sheet_stem.clone()).collect();
            wanted.extend(stems.iter().cloned());
            missing.push((name, stems));
        }

        let mut siblings = BTreeMap::<String, BTreeSet<PathBuf>>::new();
        if !wanted.is_empty() {
            for (index, entry) in fs::read_dir(base)?.enumerate() {
                if index >= IMPORT_LIMIT {
                    return Err(invalid("CUE sibling lookup exceeds file limit"));
                }
                let entry = entry?;
                let path = entry.path();
                let Some(name) = stem(&path).filter(|name| wanted.contains(name)) else {
                    continue;
                };
                if entry.file_type()?.is_file() && image_extension(&path) {
                    let choices = siblings.entry(name).or_default();
                    if choices.len() < 2 {
                        choices.insert(path);
                    }
                }
            }
        }
        let mut guessed = BTreeSet::new();
        for (name, stems) in missing {
            let mut choices: BTreeSet<_> = stems
                .iter()
                .filter_map(|stem| siblings.get(stem))
                .flatten()
                .cloned()
                .collect();
            if let Some(hint) = single_hint.filter(|path| {
                single
                    && path.parent() == Some(base)
                    && stem(path).is_some_and(|stem| stems.contains(&stem))
                    && fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
            }) {
                choices.insert(hint.to_owned());
            }
            if choices.len() > 1 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("ambiguous local CUE FILE: {name}"),
                ));
            }
            let file = choices.pop_first().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("CUE references missing media: {name}"),
                )
            })?;
            if !fs::symlink_metadata(&file)?.is_file() || fs::canonicalize(&file)? != file {
                return Err(invalid("a recovered CUE FILE must be a regular sibling"));
            }
            guessed.insert(name.to_owned());
            paths.insert(name.to_owned(), file);
        }
        if !guessed.is_empty() {
            let mut used = BTreeMap::new();
            for (name, path) in &paths {
                let recovered = guessed.contains(name);
                let identity = file_identity(path)?;
                if used
                    .insert(identity, recovered)
                    .is_some_and(|earlier| earlier || recovered)
                {
                    return Err(invalid(
                        "multiple CUE FILE names resolve to the same recovered image",
                    ));
                }
            }
        }

        Ok(Self {
            sheet: sheet.to_owned(),
            single_hint: single_hint.map(Path::to_owned),
            per_file,
            paths,
        })
    }

    /// A newly available literal, sibling or ambiguity invalidates this
    /// mapping even when all previously opened file descriptors are intact.
    pub(super) fn verify(&self) -> io::Result<()> {
        let now = Self::read(
            &self.sheet,
            self.paths.keys().map(String::as_str),
            self.single_hint.as_deref(),
            self.per_file,
        )?;
        if now.paths != self.paths {
            return Err(invalid("CUE FILE mapping changed after review"));
        }
        Ok(())
    }
}

fn stem(path: &Path) -> Option<String> {
    path.file_stem()?.to_str().map(str::to_ascii_lowercase)
}

// Only inference is restricted. Explicit FILE names keep decoder probing.
fn image_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "flac"
                    | "wav"
                    | "wave"
                    | "ape"
                    | "wv"
                    | "aiff"
                    | "aif"
                    | "tta"
                    | "mp3"
                    | "ogg"
                    | "oga"
                    | "opus"
                    | "m4a"
                    | "m4b"
                    | "mp4"
                    | "mka"
                    | "mpc"
                    | "dsf"
                    | "dff"
            )
        })
}

#[cfg(unix)]
fn file_identity(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::metadata(path)?;
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn file_identity(path: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(path)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn recovery_rejects_duplicate_physical_images_and_never_guesses_symlinks() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let base = fs::canonicalize(dir.path())?;
        let sheet = base.join("album.cue");
        let a = base.join("a.flac");
        let b = base.join("b.flac");
        let names = ["a.wav", "b.wav"];
        fs::write(&a, b"synthetic media")?;
        fs::hard_link(&a, &b)?;
        let Err(duplicate) = LocalCueFiles::read(&sheet, names, None, true) else {
            panic!("a recovered image was claimed twice");
        };
        assert_eq!(duplicate.kind(), io::ErrorKind::InvalidData);
        let alias = base.join("alias.flac");
        symlink(&a, alias)?;
        let Err(missing) = LocalCueFiles::read(&sheet, ["alias.wav"], None, true) else {
            panic!("sibling discovery followed a symlink");
        };
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        Ok(())
    }
}
