use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

const ACTIVE_LAYOUT_LIMIT: usize = 256 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Paths {
    pub preferences: PathBuf,
    pub session: PathBuf,
}

impl Paths {
    /// Per-track resume points are local state, separate from the active session.
    pub fn bookmarks(&self) -> PathBuf {
        self.session.with_file_name("bookmarks.json")
    }

    /// The last accepted layout is durable, independent of the playback session.
    pub fn active_layout(&self) -> PathBuf {
        self.preferences.with_file_name("active-layout.json")
    }

    /// A portable directory keeps durable preferences and volatile state separate.
    pub fn resolve(portable: Option<&Path>) -> io::Result<Self> {
        if let Some(dir) = portable {
            let dir = std::path::absolute(dir)?;
            return Ok(Self {
                preferences: dir.join("preferences.json"),
                session: dir.join("session.json"),
            });
        }
        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute());
        let root = |name, fallback: &str| {
            env::var_os(name)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .or_else(|| home.as_ref().map(|home| home.join(fallback)))
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "home directory unavailable")
                })
        };
        Ok(Self {
            preferences: root("XDG_CONFIG_HOME", ".config")?.join("deadbeef-ng/preferences.json"),
            session: root("XDG_STATE_HOME", ".local/state")?.join("deadbeef-ng/session.json"),
        })
    }
}

fn layout_file(path: &Path) -> io::Result<Option<PathBuf>> {
    match fs::symlink_metadata(path) {
        Ok(_) => {
            let file = fs::canonicalize(path)?;
            if !fs::metadata(&file)?.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "layout is not a regular file",
                ));
            }
            Ok(Some(file))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn validate_layout_json(data: &str, kind: io::ErrorKind) -> io::Result<()> {
    if data.len() > ACTIVE_LAYOUT_LIMIT {
        return Err(io::Error::new(kind, "active layout exceeds 256 KiB"));
    }
    serde_json::from_str::<serde_json::Value>(data)
        .map(|_| ())
        .map_err(|error| io::Error::new(kind, error))
}

/// Load the exact UTF-8 JSON document, or `None` if the layout has not been saved.
/// Syntax and size are checked here; the caller validates its layout schema.
pub fn load_active_layout(path: &Path) -> io::Result<Option<String>> {
    let Some(file) = layout_file(path)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    fs::File::open(file)?
        .take(ACTIVE_LAYOUT_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > ACTIVE_LAYOUT_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "active layout exceeds 256 KiB",
        ));
    }
    let data = String::from_utf8(bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    validate_layout_json(&data, io::ErrorKind::InvalidData)?;
    Ok(Some(data))
}

/// Atomically save the exact document after validating its JSON syntax and size.
pub fn save_active_layout(path: &Path, data: &str) -> io::Result<()> {
    validate_layout_json(data, io::ErrorKind::InvalidInput)?;
    let resolved = layout_file(path)?;
    crate::player::session::write_atomic(resolved.as_deref().unwrap_or(path), |file| {
        file.write_all(data.as_bytes())
    })
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Preferences {
    #[serde(default = "version")]
    pub version: u32,
    #[serde(default)]
    pub core: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub components: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
}

fn version() -> u32 {
    1
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            version: 1,
            core: BTreeMap::new(),
            components: BTreeMap::new(),
        }
    }
}

impl Preferences {
    pub fn load(path: &Path) -> io::Result<Self> {
        let prefs: Self = match crate::player::session::read_json(path) {
            Ok(prefs) => prefs,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        if prefs.version != version() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported preferences version",
            ));
        }
        Ok(prefs)
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        crate::player::session::write_json(path, self)
    }

    pub fn set(
        &mut self,
        component: Option<&str>,
        name: impl Into<String>,
        value: serde_json::Value,
    ) {
        let target = match component {
            Some(component) => self.components.entry(component.to_owned()).or_default(),
            None => &mut self.core,
        };
        target.insert(name.into(), value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn active_layout_round_trips_next_to_preferences_at_the_size_limit() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths {
            preferences: dir.path().join("config/preferences.json"),
            session: dir.path().join("state/session.json"),
        };
        let path = paths.active_layout();
        assert_eq!(path, dir.path().join("config/active-layout.json"));
        assert_eq!(load_active_layout(&path)?, None);
        let text = " {\n  \"layout\": \"Плейлист\"\n}\n";
        save_active_layout(&path, text)?;
        assert_eq!(load_active_layout(&path)?.as_deref(), Some(text));
        assert!(!paths.preferences.exists());
        assert!(!paths.session.exists());
        let at_limit = format!("\"{}\"", "a".repeat(ACTIVE_LAYOUT_LIMIT - 2));
        save_active_layout(&path, &at_limit)?;
        assert_eq!(fs::metadata(&path)?.len(), ACTIVE_LAYOUT_LIMIT as u64);
        assert_eq!(load_active_layout(&path)?, Some(at_limit));
        Ok(())
    }

    #[test]
    fn active_layout_reports_invalid_files_and_keeps_existing_on_rejected_save() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("active-layout.json");
        let original = "{\"layout\":[]}";
        save_active_layout(&path, original)?;
        let too_large = format!("\"{}\"", "a".repeat(ACTIVE_LAYOUT_LIMIT));
        for invalid in ["{", "{} {}", too_large.as_str()] {
            let error = save_active_layout(&path, invalid).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert_eq!(fs::read_to_string(&path)?, original);
        }
        let missing = dir.path().join("not-created/active-layout.json");
        assert!(save_active_layout(&missing, "{").is_err());
        assert!(!missing.parent().unwrap().exists());

        for invalid in [b"{".as_slice(), b"\xff", too_large.as_bytes()] {
            fs::write(&path, invalid)?;
            let error = load_active_layout(&path).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
        assert_eq!(
            load_active_layout(dir.path()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn active_layout_preserves_the_symlink_and_target_mode() -> io::Result<()> {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir()?;
        let filename = "active-layout.json";
        let target = dir.path().join(filename);
        let alias = dir.path().join("alias.json");
        save_active_layout(&target, "[]")?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640))?;
        symlink(filename, &alias)?;
        assert_eq!(load_active_layout(&alias)?.as_deref(), Some("[]"));
        save_active_layout(&alias, "{}")?;
        assert_eq!(fs::read_link(&alias)?, Path::new(filename));
        assert_eq!(fs::metadata(&target)?.permissions().mode() & 0o777, 0o640);
        assert_eq!(load_active_layout(&target)?.as_deref(), Some("{}"));

        let missing = dir.path().join("missing.json");
        symlink("absent.json", &missing)?;
        assert!(load_active_layout(&missing).is_err());
        assert!(save_active_layout(&missing, "{}").is_err());
        assert_eq!(fs::read_link(&missing)?, Path::new("absent.json"));
        Ok(())
    }

    #[test]
    fn preferences_are_independent_from_session_and_keep_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::resolve(Some(dir.path())).unwrap();
        let mut prefs = Preferences::load(&paths.preferences).unwrap();
        prefs.set(Some("output"), "device", "default".into());
        prefs.save(&paths.preferences).unwrap();
        crate::Player::new().save_session(&paths.session).unwrap();
        assert_eq!(Preferences::load(&paths.preferences).unwrap(), prefs);
        #[cfg(unix)]
        {
            let alias = dir.path().join("portable.json");
            std::os::unix::fs::symlink(&paths.preferences, &alias).unwrap();
            prefs.set(None, "history_limit", 100.into());
            prefs.save(&alias).unwrap();
            assert!(alias.symlink_metadata().unwrap().is_symlink());
            assert_eq!(Preferences::load(&paths.preferences).unwrap(), prefs);
        }
    }
}
