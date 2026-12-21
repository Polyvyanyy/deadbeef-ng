use std::{
    fs, io,
    path::{Path, PathBuf},
};

const MAX_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Local,
    Embedded,
    Parent,
}

pub enum Artwork {
    LocalFile(PathBuf),
    Embedded(Vec<u8>),
}

// Existing library and notification callers retain their folder-first lookup.
// Track Properties resolves the separately configurable desktop order.
pub const DEFAULT_PRIORITY: &[Source] = &[Source::Local, Source::Embedded, Source::Parent];

impl From<ddb_plugin_api::CoverSearchSource> for Source {
    fn from(value: ddb_plugin_api::CoverSearchSource) -> Self {
        use ddb_plugin_api::CoverSearchSource::*;
        match value {
            Embedded => Self::Embedded,
            Directory => Self::Local,
            ParentDirectory => Self::Parent,
        }
    }
}

pub fn disc_directory(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let name = name.trim().to_ascii_lowercase();
    ["cd", "disc", "disk"].into_iter().any(|prefix| {
        name.strip_prefix(prefix).is_some_and(|tail| {
            let digits = tail
                .trim_start_matches([' ', '-', '_', '.'])
                .bytes()
                .take_while(u8::is_ascii_digit)
                .count();
            digits > 0
                && tail
                    .trim_start_matches([' ', '-', '_', '.'])
                    .as_bytes()
                    .get(digits)
                    .is_none_or(|next| matches!(*next, b' ' | b'-' | b'_' | b'.' | b'('))
        })
    })
}

pub fn album_root(track: &Path) -> Option<&Path> {
    let directory = track.parent()?;
    if disc_directory(directory) {
        directory.parent()
    } else {
        Some(directory)
    }
}

pub fn resolve(
    track: &Path,
    allowed_root: &Path,
    priority: &[Source],
    embedded: impl FnMut() -> io::Result<Option<Vec<u8>>>,
) -> Option<Artwork> {
    resolve_with_limit(track, allowed_root, priority, MAX_BYTES as u64, embedded)
}

/// Resolve album artwork allowing a larger local image cap (for example when
/// the caller generates a downscaled preview thumbnail instead of loading the
/// source image raw). `Parent` lookup remains strictly exact-name and capped
/// at `MAX_BYTES`.
pub fn resolve_with_limit(
    track: &Path,
    allowed_root: &Path,
    priority: &[Source],
    max_local_bytes: u64,
    mut embedded: impl FnMut() -> io::Result<Option<Vec<u8>>>,
) -> Option<Artwork> {
    let root = allowed_root.canonicalize().ok()?;
    let dir = track.parent()?.canonicalize().ok()?;
    if !dir.starts_with(&root) {
        return None;
    }
    let track_stem = track
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let mut local_checked = false;
    let mut fuzzy_local: Option<PathBuf> = None;
    for (idx, source) in priority.iter().enumerate() {
        let chosen = match source {
            Source::Local => {
                if !local_checked {
                    local_checked = true;
                    if let Some((tier, path)) =
                        find_best_in(&dir, &root, track_stem.as_deref(), max_local_bytes)
                    {
                        let embedded_later = priority[idx + 1..]
                            .iter()
                            .any(|next| matches!(next, Source::Embedded));
                        if tier == 0 || !embedded_later {
                            Some(Artwork::LocalFile(path))
                        } else {
                            fuzzy_local = Some(path);
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            Source::Embedded => embedded()
                .ok()
                .flatten()
                .filter(|image| !image.is_empty() && image.len() <= MAX_BYTES)
                .map(Artwork::Embedded)
                .or_else(|| fuzzy_local.take().map(Artwork::LocalFile)),
            Source::Parent => fuzzy_local.take().map(Artwork::LocalFile).or_else(|| {
                dir.parent()
                    .and_then(|p| find_in(p, &root))
                    .map(Artwork::LocalFile)
            }),
        };
        if chosen.is_some() {
            return chosen;
        }
    }
    fuzzy_local.map(Artwork::LocalFile)
}

fn is_stop_image(stem_lower: &str) -> bool {
    const STOP_WORDS: &[&str] = &[
        "back", "rear", "insert", "gatefold", "booklet", "inlay", "inside", "tray", "disc", "obi",
        "matrix", "label", "sticker",
    ];
    stem_lower.contains("jolly roger")
        || stem_lower
            .split(|c: char| !c.is_alphanumeric())
            .any(|token| STOP_WORDS.contains(&token))
}

fn has_hint_word(stem_lower: &str) -> bool {
    stem_lower
        .split(|c: char| !c.is_alphanumeric())
        .any(|token| matches!(token, "front" | "cover"))
}

fn matches_prefix(stem_lower: &str, prefix_lower: &str) -> bool {
    prefix_lower.len() >= 4
        && stem_lower
            .strip_prefix(prefix_lower)
            .is_some_and(|rest| rest.chars().next().is_none_or(|c| !c.is_alphanumeric()))
}

fn find_best_in(
    dir: &Path,
    root: &Path,
    track_stem: Option<&str>,
    max_bytes: u64,
) -> Option<(u8, PathBuf)> {
    if !dir.starts_with(root) {
        return None;
    }
    let dir_stem = dir
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let mut files: Vec<_> = fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let path = Path::new(&name);
            let ext = path.extension()?.to_str()?.to_ascii_lowercase();
            if !["jpeg", "jpg", "png", "webp"].contains(&ext.as_str()) {
                return None;
            }
            let stem = path.file_stem()?.to_str()?.to_ascii_lowercase();
            let rank = if let Some(exact) = ["cover", "folder", "front", "album", "artwork"]
                .iter()
                .position(|&value| value == stem)
            {
                (0u8, exact, stem.len())
            } else if is_stop_image(&stem) {
                return None;
            } else if has_hint_word(&stem) {
                (1u8, 0, stem.len())
            } else if track_stem.is_some_and(|p| matches_prefix(&stem, p))
                || dir_stem.as_deref().is_some_and(|p| matches_prefix(&stem, p))
            {
                (2u8, 0, stem.len())
            } else {
                return None;
            };

            let untrusted = entry.path();
            if !untrusted.symlink_metadata().ok()?.is_file() {
                return None;
            }
            let path = untrusted.canonicalize().ok()?;
            if !path.starts_with(root) {
                return None;
            }
            let info = path.metadata().ok()?;
            (info.is_file() && info.len() <= max_bytes).then_some((rank, path))
        })
        .collect();
    files.sort_unstable();
    files.into_iter().next().map(|((tier, _, _), path)| (tier, path))
}

fn find_in(dir: &Path, root: &Path) -> Option<PathBuf> {
    if !dir.starts_with(root) {
        return None;
    }
    let mut files: Vec<_> = fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let path = Path::new(&name);
            let ext = path.extension()?.to_str()?.to_ascii_lowercase();
            if !["jpeg", "jpg", "png", "webp"].contains(&ext.as_str()) {
                return None;
            }
            let stem = path.file_stem()?.to_str()?.to_ascii_lowercase();
            let rank = ["cover", "folder", "front", "album", "artwork"]
                .iter()
                .position(|&value| value == stem)?;

            let untrusted = entry.path();
            if !untrusted.symlink_metadata().ok()?.is_file() {
                return None;
            }
            let path = untrusted.canonicalize().ok()?;
            if !path.starts_with(root) {
                return None;
            }
            let info = path.metadata().ok()?;
            (info.is_file() && info.len() <= MAX_BYTES as u64).then_some((rank, path))
        })
        .collect();
    files.sort_unstable();
    files.into_iter().next().map(|(_, path)| path)
}

/// ASCII file URI suitable for D-Bus. Encode path bytes, not lossy display
/// text; neither query characters nor a filename's percent signs are special.
#[cfg(target_os = "linux")]
pub fn file_url(path: &Path) -> Option<String> {
    use std::{fmt::Write, os::unix::ffi::OsStrExt};
    if !path.is_absolute() {
        return None;
    }
    let mut url = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            url.push(char::from(byte));
        } else {
            write!(&mut url, "%{byte:02X}").ok()?;
        }
    }
    Some(url)
}
