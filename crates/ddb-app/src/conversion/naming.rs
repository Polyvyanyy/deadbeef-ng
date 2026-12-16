//! Exact, independent settings for filenames after a successful conversion.
use super::filename_program;
use ddb_gtk4::files::{ConversionNaming, CONVERSION_FILENAME_PATTERN_MAX_BYTES};
use ddb_vfs::{GuardedLocalDirectory, GuardedLocalFile};
use std::{
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::MetadataExt,
    path::Path,
};

const HEADER: &str = "DDB-WAVE-NAMING-1\n";
const MAX_BYTES: u64 =
    (HEADER.len() + "preserve\n".len() + CONVERSION_FILENAME_PATTERN_MAX_BYTES) as u64;

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid saved converter filename choices",
    )
}

fn decode(bytes: &[u8]) -> io::Result<ConversionNaming> {
    if bytes.len() as u64 > MAX_BYTES {
        return Err(invalid());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| invalid())?;
    let payload = text.strip_prefix(HEADER).ok_or_else(invalid)?;
    let (mode, pattern) = payload.split_once('\n').ok_or_else(invalid)?;
    let preserve_structure = match mode {
        "flat" => false,
        "preserve" => true,
        _ => return Err(invalid()),
    };
    if pattern.len() > CONVERSION_FILENAME_PATTERN_MAX_BYTES
        || pattern.chars().any(char::is_control)
    {
        return Err(invalid());
    }
    Ok(ConversionNaming {
        preserve_structure,
        filename_pattern: (!pattern.is_empty()).then(|| pattern.to_owned()),
    })
}

fn read(path: &Path) -> io::Result<Option<GuardedLocalFile>> {
    match GuardedLocalFile::read(path, MAX_BYTES) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Retain a syntactically invalid saved pattern as editable text, with its
/// error. Never silently substitute the automatic filename for that pattern.
pub(crate) fn load(path: &Path) -> io::Result<(ConversionNaming, Option<String>)> {
    let naming = match read(path)? {
        Some(file) => decode(file.bytes())?,
        None => return Ok((ConversionNaming::default(), None)),
    };
    let problem = filename_program(naming.filename_pattern.as_deref())
        .err()
        .map(|error| error.to_string());
    Ok((naming, problem))
}

pub(crate) fn save(path: &Path, naming: &ConversionNaming) -> io::Result<()> {
    filename_program(naming.filename_pattern.as_deref())?;
    let mode = if naming.preserve_structure {
        "preserve"
    } else {
        "flat"
    };
    let pattern = naming.filename_pattern.as_deref().unwrap_or_default();
    let bytes = format!("{HEADER}{mode}\n{pattern}");
    if let Some(file) = read(path)? {
        let previous = decode(file.bytes())?;
        filename_program(previous.filename_pattern.as_deref())?;
        file.replace_if_unchanged(bytes.as_bytes())?;
    } else if *naming != ConversionNaming::default() {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("Converter settings directory unavailable"))?;
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::other("Converter settings filename unavailable"))?;
        fs::create_dir_all(parent)?;
        let directory = GuardedLocalDirectory::retain(&File::open(parent)?)?;
        let identity = directory.identity()?;
        let target = directory.child_path(name)?;
        let mut temp = tempfile::NamedTempFile::new_in(
            target
                .parent()
                .ok_or_else(|| io::Error::other("Missing converter settings parent"))?,
        )?;
        temp.write_all(bytes.as_bytes())?;
        temp.as_file().sync_all()?;
        let seen = fs::symlink_metadata(parent)?;
        if !seen.is_dir() || (seen.dev(), seen.ino()) != identity {
            return Err(io::Error::other(
                "Converter settings folder changed before saving",
            ));
        }
        temp.persist_noclobber(target)
            .map_err(|error| error.error)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_store_round_trips_choices_and_keeps_invalid_file_unchanged() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("app/wave-naming");
        assert_eq!(load(&path)?, (ConversionNaming::default(), None));
        save(&path, &ConversionNaming::default())?;
        assert!(!path.exists());
        let named = ConversionNaming {
            filename_pattern: Some("[%artist% - ]%title%".into()),
            preserve_structure: true,
        };
        save(&path, &named)?;
        assert_eq!(load(&path)?, (named.clone(), None));
        save(&path, &ConversionNaming::default())?;
        assert_eq!(load(&path)?, (ConversionNaming::default(), None));

        let invalid_record = format!("{HEADER}flat\n%unterminated");
        fs::write(&path, &invalid_record)?;
        let (shown, problem) = load(&path)?;
        assert_eq!(shown.filename_pattern.as_deref(), Some("%unterminated"));
        assert!(problem.is_some());
        assert!(save(&path, &named).is_err());
        assert_eq!(fs::read_to_string(&path)?, invalid_record);
        Ok(())
    }
}
