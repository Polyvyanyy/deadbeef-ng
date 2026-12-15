//! Observe existing ordinary local names when reopening a native CUE playlist.

use ddb_plugin_api::Track;
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};

/// Do not extend this to arbitrary playlist locations or embedded/remote CUEs.
/// Both aliases must pass; if a reference is missing or unsafe, preserve both
/// strings exactly rather than changing the meaning of a saved track.
pub(super) fn resolve_existing_pairs(rows: &mut [Track]) {
    let mut names = BTreeMap::new();
    let mut checked_name = |name: &str| {
        names
            .entry(name.to_owned())
            .or_insert_with(|| existing_regular_name(name))
            .clone()
    };
    for row in rows {
        let Some(cue) = row.cue.as_mut().filter(|cue| !cue.embedded) else {
            continue;
        };
        let uri = &row.key.uri;
        let sheet = &cue.sheet_uri;
        if row.key.stream.is_some()
            || !plain_absolute(uri)
            || !plain_absolute(sheet)
            || !Path::new(sheet)
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("cue"))
            || ![uri, sheet]
                .iter()
                .any(|name| name.split('/').any(|part| matches!(part, "." | "..")))
        {
            continue;
        }
        if let (Some(uri), Some(sheet)) = (checked_name(uri), checked_name(sheet)) {
            row.key.uri = uri;
            cue.sheet_uri = sheet;
        }
    }
}

fn plain_absolute(name: &str) -> bool {
    Path::new(name).is_absolute() && !name.starts_with("//")
}

/// Check the *original* traversal before collapsing parent components.
/// '/alias/../x' does not necessarily name the same file as '/x', and an
/// absent directory cannot be stepped through even if it would cancel out.
/// This is an observation during load, not a write-time path guarantee.
fn existing_regular_name(name: &str) -> Option<String> {
    let original = Path::new(name);
    let mut parts = original.components().peekable();
    if parts.next() != Some(Component::RootDir) {
        return None;
    }
    let mut checked = PathBuf::from("/");
    while let Some(part) = parts.next() {
        match part {
            Component::Normal(part) => {
                checked.push(part);
                let info = fs::symlink_metadata(&checked).ok()?;
                let expected_type = if parts.peek().is_some() {
                    info.is_dir()
                } else {
                    info.is_file()
                };
                if !expected_type {
                    return None;
                }
            }
            Component::ParentDir if checked.pop() => (),
            Component::CurDir => (),
            _ => return None,
        }
    }

    // Confirm the kernel resolves the original spelling to exactly this
    // name and both final observations identify the same regular file.
    if fs::canonicalize(original).ok()? != checked {
        return None;
    }
    let original_info = fs::symlink_metadata(original).ok()?;
    let checked_info = fs::symlink_metadata(&checked).ok()?;
    if !original_info.is_file()
        || !checked_info.is_file()
        || (original_info.dev(), original_info.ino()) != (checked_info.dev(), checked_info.ino())
    {
        return None;
    }
    checked.into_os_string().into_string().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{load, Format};
    use ddb_plugin_api::PlaylistFormat;
    use std::{io, os::unix::fs::symlink};

    #[test]
    fn native_file_load_checks_real_cue_pairs_and_preserves_unusable_aliases() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = fs::canonicalize(dir.path())?;
        let exports = root.join("exports");
        let fixtures = root.join("fixtures");
        let inner = root.join("directory");
        fs::create_dir(&exports)?;
        fs::create_dir(&fixtures)?;
        fs::create_dir(&inner)?;
        fs::write(
            fixtures.join("disc.wav"),
            b"synthetic audio for file checks",
        )?;
        fs::write(
            fixtures.join("disc.cue"),
            b"synthetic sheet for file checks",
        )?;
        // The alias and parent traversal happen to end at the same ordinary
        // file on this fixture. That does not permit folding the alias away.
        symlink(&inner, root.join("alias"))?;
        symlink(fixtures.join("disc.cue"), fixtures.join("linked.cue"))?;

        let row = |uri: &str, sheet_uri: &str, embedded: bool, stream: Option<u32>| {
            serde_json::json!({
                "uri": uri, "stream": stream, "start": 588, "end": 1176,
                "sample_rate": 44_100, "tags": { "title": ["Example"] },
                "cue": { "sheet_uri": sheet_uri, "number": 2, "embedded": embedded },
            })
        };
        let valid = "../fixtures/disc.wav";
        let sheet = "../fixtures/disc.cue";
        let data = serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "tracks": [
                row(valid, sheet, false, None),
                row("../alias/../fixtures/disc.wav", sheet, false, None),
                row(valid, "../alias/../fixtures/disc.cue", false, None),
                row("../absent/../fixtures/disc.wav", sheet, false, None),
                row(valid, "../fixtures/missing.cue", false, None),
                row(valid, "../fixtures/linked.cue", false, None),
                row(valid, sheet, true, None),
                row(valid, sheet, false, Some(3)),
                row("https://example.invalid/audio", sheet, false, None),
                row("zip:file:///tmp/archive.zip!/disc.wav", sheet, false, None),
                serde_json::json!({"uri": valid, "start": 0, "end": 588}),
            ],
        }))?;
        let path = exports.join("portable.json");
        fs::write(&path, &data)?;
        let memory = Format::Json.import(&data, path.to_str().unwrap())?;
        assert!(memory[0].key.uri.contains("/exports/../fixtures/"));
        let loaded = load(&path)?;
        let mut expected = memory[0].clone();
        expected.key.uri = fixtures.join("disc.wav").to_str().unwrap().into();
        expected.cue.as_mut().unwrap().sheet_uri =
            fixtures.join("disc.cue").to_str().unwrap().into();
        assert_eq!(loaded[0], expected);
        assert_eq!(loaded[1..], memory[1..]);
        assert_eq!(fs::read(path)?, data);
        Ok(())
    }
}
