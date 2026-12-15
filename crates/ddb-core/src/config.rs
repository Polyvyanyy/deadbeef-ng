use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    env, io,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Paths {
    pub preferences: PathBuf,
    pub session: PathBuf,
}

impl Paths {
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
            preferences: root("XDG_CONFIG_HOME", ".config")?.join("deadbeef-rs/preferences.json"),
            session: root("XDG_STATE_HOME", ".local/state")?.join("deadbeef-rs/session.json"),
        })
    }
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
