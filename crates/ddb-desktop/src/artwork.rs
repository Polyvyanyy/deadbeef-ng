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

pub const DEFAULT_PRIORITY: &[Source] = &[Source::Local, Source::Embedded, Source::Parent];

pub fn resolve(
    track: &Path,
    allowed_root: &Path,
    priority: &[Source],
    mut embedded: impl FnMut() -> io::Result<Option<Vec<u8>>>,
) -> Option<Artwork> {
    let root = allowed_root.canonicalize().ok()?;
    let dir = track.parent()?.canonicalize().ok()?;
    if !dir.starts_with(&root) {
        return None;
    }
    for source in priority {
        let chosen = match source {
            Source::Local => find_in(&dir, &root).map(Artwork::LocalFile),
            Source::Embedded => embedded()
                .ok()
                .flatten()
                .filter(|image| !image.is_empty() && image.len() <= MAX_BYTES)
                .map(Artwork::Embedded),
            Source::Parent => dir
                .parent()
                .and_then(|p| find_in(p, &root))
                .map(Artwork::LocalFile),
        };
        if chosen.is_some() {
            return chosen;
        }
    }
    None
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
            let rank = ["cover", "folder", "front", "album"]
                .iter()
                .position(|&value| value == stem)
                .unwrap_or(4);
            let path = entry.path().canonicalize().ok()?;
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
