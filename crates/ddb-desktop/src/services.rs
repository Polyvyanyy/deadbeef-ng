//! Shared preference round-trip for desktop services. Credentials are not
//! preferences and are never included in this structure.
use crate::shell::{Selection, ShellAction};
use ddb_core::config::Preferences;
use ddb_plugin_api::{CoverSearchSource, ScrobbleProvider, TrayScrollAction};
use serde_json::{json, Value};
use std::{collections::HashSet, io, path::PathBuf};

#[derive(Clone, Debug)]
pub struct Settings {
    pub shell_actions: Vec<ShellAction>,
    pub last_fm: bool,
    pub listen_brainz: bool,
    pub close_to_tray: bool,
    pub tray_scroll: TrayScrollAction,
    pub pause_on_lock: bool,
    pub resume_on_unlock: bool,
    pub cover_priority: [CoverSearchSource; 3],
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            shell_actions: Vec::new(),
            last_fm: false,
            listen_brainz: false,
            close_to_tray: false,
            tray_scroll: TrayScrollAction::Volume,
            pause_on_lock: false,
            resume_on_unlock: false,
            cover_priority: [
                CoverSearchSource::Embedded,
                CoverSearchSource::Directory,
                CoverSearchSource::ParentDirectory,
            ],
        }
    }
}

impl Settings {
    pub fn enabled(&self, provider: ScrobbleProvider) -> bool {
        match provider {
            ScrobbleProvider::LastFm => self.last_fm,
            ScrobbleProvider::ListenBrainz => self.listen_brainz,
        }
    }

    pub fn load(prefs: &Preferences) -> io::Result<Self> {
        let mut settings = Self::default();
        let Some(values) = prefs.components.get("desktop") else {
            return Ok(settings);
        };
        let flag = |name: &'static str| -> io::Result<bool> {
            match values.get(name) {
                None => Ok(false),
                Some(value) => value.as_bool().ok_or_else(|| invalid(name)),
            }
        };
        settings.last_fm = flag("scrobble_lastfm")?;
        settings.listen_brainz = flag("scrobble_listenbrainz")?;
        settings.close_to_tray = flag("close_to_tray")?;
        settings.pause_on_lock = flag("pause_on_lock")?;
        settings.resume_on_unlock = flag("resume_on_unlock")?;
        if let Some(value) = values.get("tray_scroll") {
            settings.tray_scroll = match value.as_str() {
                Some("volume") => TrayScrollAction::Volume,
                Some("seek") => TrayScrollAction::Seek,
                Some("previous-next") => TrayScrollAction::PreviousNext,
                _ => return Err(invalid("tray_scroll")),
            };
        }
        if let Some(value) = values.get("cover_priority") {
            let sources = value.as_array().ok_or_else(|| invalid("cover_priority"))?;
            if sources.len() != 3 {
                return Err(invalid("cover_priority"));
            }
            for (slot, value) in settings.cover_priority.iter_mut().zip(sources) {
                *slot = match value.as_str() {
                    Some("embedded") => CoverSearchSource::Embedded,
                    Some("directory") => CoverSearchSource::Directory,
                    Some("parent") => CoverSearchSource::ParentDirectory,
                    _ => return Err(invalid("cover_priority")),
                };
            }
        }
        if let Some(value) = values.get("shell_actions") {
            let actions = value
                .as_array()
                .filter(|list| list.len() <= 64)
                .ok_or_else(|| invalid("shell_actions"))?;
            for action in actions {
                let text = |key| {
                    action
                        .get(key)
                        .and_then(Value::as_str)
                        .ok_or_else(|| invalid("shell_actions"))
                };
                let arguments = action["argv"]
                    .as_array()
                    .filter(|list| list.len() <= 64)
                    .ok_or_else(|| invalid("shell_actions"))?
                    .iter()
                    .map(|argument| {
                        argument
                            .as_str()
                            .map(str::to_owned)
                            .ok_or_else(|| invalid("shell_actions"))
                    })
                    .collect::<io::Result<_>>()?;
                settings.shell_actions.push(ShellAction {
                    id: text("id")?.to_owned(),
                    label: text("label")?.to_owned(),
                    executable: PathBuf::from(text("executable")?),
                    arguments,
                    selection: match text("selection")? {
                        "per-file" => Selection::PerFile,
                        "list" => Selection::List,
                        _ => return Err(invalid("shell_actions")),
                    },
                    reload_metadata: action["reload_metadata"].as_bool().unwrap_or(false),
                });
            }
        }
        settings.validate()?;
        Ok(settings)
    }

    pub fn save(&self, prefs: &mut Preferences) -> io::Result<()> {
        self.validate()?;
        let actions = self.shell_actions.iter().map(|action| json!({
            "id": action.id,
            "label": action.label,
            "executable": action.executable,
            "argv": action.arguments,
            "selection": match action.selection { Selection::PerFile => "per-file", Selection::List => "list" },
            "reload_metadata": action.reload_metadata,
        })).collect::<Vec<_>>();
        let desktop = prefs.components.entry("desktop".into()).or_default();
        desktop.insert("shell_actions".into(), json!(actions));
        desktop.insert("scrobble_lastfm".into(), self.last_fm.into());
        desktop.insert("scrobble_listenbrainz".into(), self.listen_brainz.into());
        desktop.insert("close_to_tray".into(), self.close_to_tray.into());
        desktop.insert("pause_on_lock".into(), self.pause_on_lock.into());
        desktop.insert("resume_on_unlock".into(), self.resume_on_unlock.into());
        desktop.insert(
            "tray_scroll".into(),
            match self.tray_scroll {
                TrayScrollAction::Volume => "volume",
                TrayScrollAction::Seek => "seek",
                TrayScrollAction::PreviousNext => "previous-next",
            }
            .into(),
        );
        desktop.insert(
            "cover_priority".into(),
            json!(self.cover_priority.map(|source| match source {
                CoverSearchSource::Embedded => "embedded",
                CoverSearchSource::Directory => "directory",
                CoverSearchSource::ParentDirectory => "parent",
            })),
        );
        Ok(())
    }

    fn validate(&self) -> io::Result<()> {
        if self.cover_priority[0] == self.cover_priority[1]
            || self.cover_priority[0] == self.cover_priority[2]
            || self.cover_priority[1] == self.cover_priority[2]
        {
            return Err(invalid("cover_priority"));
        }
        let mut ids = HashSet::new();
        if self.shell_actions.len() > 64 {
            return Err(invalid("shell_actions"));
        }
        for action in &self.shell_actions {
            if !ids.insert(&action.id) {
                return Err(invalid("duplicate shell action id"));
            }
            action.validate()?;
        }
        Ok(())
    }
}

fn invalid(key: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("Invalid desktop setting: {key}"),
    )
}
