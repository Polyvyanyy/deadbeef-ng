//! Cross-platform playlist path import and Linux portable storage discovery.
use ddb_plugin_api::PortableSelection;
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

/// Translate a Windows drive or backslash path without touching the disk.
/// An unmapped drive becomes playlist-relative. A mapped drive root must be
/// absolute. UNC/device paths are not connected to a remote filesystem.
pub fn normalize_windows_playlist_path(
    value: &str,
    drive_roots: &BTreeMap<char, PathBuf>,
) -> Option<PathBuf> {
    if value.is_empty()
        || value.contains('\0')
        || value.contains("://")
        || value.starts_with("\\\\")
        || value.starts_with("//")
    {
        return None;
    }
    let drive = value
        .as_bytes()
        .first()
        .copied()
        .filter(|first| first.is_ascii_alphabetic() && value.as_bytes().get(1) == Some(&b':'))
        .map(|letter| char::from(letter.to_ascii_uppercase()));
    if drive.is_none() && !value.contains('\\') {
        return None;
    }
    let path = if drive.is_some() { &value[2..] } else { value };
    if path.contains(':') {
        return None;
    } // URI, ADS, or a device alias.
    let rooted = drive.is_some() && path.starts_with(['/', '\\']);
    let root = drive
        .and_then(|key| {
            drive_roots
                .get(&key)
                .or_else(|| drive_roots.get(&key.to_ascii_lowercase()))
        })
        .filter(|path| path.is_absolute());
    let mut relative = PathBuf::new();
    for part in path
        .split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != ".")
    {
        if part == ".." && (rooted || root.is_some()) {
            relative.pop(); // Do not climb above the configured drive root.
        } else {
            relative.push(part);
        }
    }
    match root {
        Some(root) => Some(root.join(relative)),
        None if relative.as_os_str().is_empty() => None,
        None => Some(relative),
    }
}

/// Resolve the portable storage root without creating it or writing a marker.
/// Only an ordinary adjacent marker opts the default launch into this mode;
/// explicit CLI directory selection applies even before that directory exists.
pub fn resolve_portable_directory(
    selection: &PortableSelection,
    executable: &Path,
) -> io::Result<Option<PathBuf>> {
    if let PortableSelection::Directory(path) = selection {
        if path.as_os_str().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "portable directory is empty",
            ));
        }
        return if path.is_absolute() {
            Ok(Some(path.clone()))
        } else {
            Ok(Some(std::env::current_dir()?.join(path)))
        };
    }
    let parent = executable
        .parent()
        .filter(|p| p.is_absolute())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "portable mode needs an absolute executable path",
            )
        })?
        .to_path_buf();
    if matches!(selection, PortableSelection::NextToExecutable) {
        return Ok(Some(parent));
    }
    let marker = parent.join("deadbeef-ng.portable");
    let found = crate::deadline::file(crate::LOCAL_TIMEOUT, move || {
        match fs::symlink_metadata(marker) {
            Ok(meta) => Ok(meta.is_file()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    })?;
    Ok(found.then_some(parent))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_drive_paths_stay_relative_or_in_the_explicit_mapping() {
        let empty = BTreeMap::new();
        assert_eq!(
            normalize_windows_playlist_path(r"C:\Music\song.flac", &empty),
            Some(PathBuf::from("Music/song.flac"))
        );
        assert_eq!(
            normalize_windows_playlist_path(r"..\song.flac", &empty),
            Some(PathBuf::from("../song.flac"))
        );
        let roots = BTreeMap::from([('C', PathBuf::from("/mnt/music"))]);
        assert_eq!(
            normalize_windows_playlist_path(r"c:\..\song.flac", &roots),
            Some(PathBuf::from("/mnt/music/song.flac"))
        );
        assert!(normalize_windows_playlist_path(r"\\server\share\song.flac", &roots).is_none());
        assert!(
            normalize_windows_playlist_path("https://example.invalid/song.flac", &roots).is_none()
        );
    }
}
