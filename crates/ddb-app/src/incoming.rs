//! Explicit policy for external incoming media, never in-window Add.
use ddb_core::{config::Preferences, IncomingPlaylistMode, IncomingPlaylistTarget};
use std::io;

const COMPONENT: &str = "incoming_files";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Settings {
    pub target: IncomingPlaylistTarget,
    pub enqueue_by_default: bool,
    pub add_in_new_playlist: bool,
    pub autoplay_playlist_on_open: Option<bool>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            target: IncomingPlaylistTarget::Active,
            enqueue_by_default: false,
            add_in_new_playlist: false,
            autoplay_playlist_on_open: None,
        }
    }
}

fn name_is_valid(name: &str) -> bool {
    !name.trim().is_empty() && name.len() <= 4096 && !name.chars().any(char::is_control)
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid incoming media policy. Correct it in Playback preferences",
    )
}

impl Settings {
    pub(crate) fn load(prefs: &Preferences) -> io::Result<Self> {
        let Some(saved) = prefs.components.get(COMPONENT) else {
            return Ok(Self::default());
        };
        let target = match saved.get("target").and_then(|value| value.as_str()) {
            Some("active") => IncomingPlaylistTarget::Active,
            Some("new") => IncomingPlaylistTarget::New,
            Some("named") => IncomingPlaylistTarget::Named(
                saved
                    .get("name")
                    .and_then(|value| value.as_str())
                    .filter(|name| name_is_valid(name))
                    .ok_or_else(invalid)?
                    .into(),
            ),
            _ => return Err(invalid()),
        };
        let enqueue_by_default = match saved.get("append_without_playing") {
            Some(value) => value.as_bool().ok_or_else(invalid)?,
            None => false,
        };
        let optional_bool = |key| {
            saved
                .get(key)
                .map(|value| value.as_bool().ok_or_else(invalid))
                .transpose()
        };
        Ok(Self {
            target,
            enqueue_by_default,
            add_in_new_playlist: optional_bool("add_in_new_playlist")?.unwrap_or(false),
            autoplay_playlist_on_open: optional_bool("autoplay_playlist_on_open")?,
        })
    }

    pub(crate) fn mode(&self, explicit_queue: bool) -> IncomingPlaylistMode {
        if explicit_queue || self.enqueue_by_default {
            IncomingPlaylistMode::Append
        } else {
            IncomingPlaylistMode::ReplaceAndPlay
        }
    }

    #[cfg(feature = "gtk4")]
    pub(crate) fn store(&self, prefs: &mut Preferences) -> io::Result<()> {
        if let IncomingPlaylistTarget::Named(name) = &self.target {
            if !name_is_valid(name) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Choose a non-empty incoming playlist name without control characters",
                ));
            }
        }
        prefs.components.remove(COMPONENT);
        if self == &Self::default() {
            return Ok(());
        }
        let target = match &self.target {
            IncomingPlaylistTarget::Active => "active",
            IncomingPlaylistTarget::New => "new",
            IncomingPlaylistTarget::Named(name) => {
                prefs.set(Some(COMPONENT), "name", name.clone().into());
                "named"
            }
        };
        prefs.set(Some(COMPONENT), "target", target.into());
        prefs.set(
            Some(COMPONENT),
            "append_without_playing",
            self.enqueue_by_default.into(),
        );
        prefs.set(
            Some(COMPONENT),
            "add_in_new_playlist",
            self.add_in_new_playlist.into(),
        );
        if let Some(autoplay) = self.autoplay_playlist_on_open {
            prefs.set(
                Some(COMPONENT),
                "autoplay_playlist_on_open",
                autoplay.into(),
            );
        }
        Ok(())
    }

    #[cfg(feature = "gtk4")]
    pub(crate) fn model(self) -> ddb_gtk4::files::IncomingFilesSettings {
        use ddb_gtk4::files::{IncomingFilesSettings, IncomingFilesTarget as ViewTarget};
        IncomingFilesSettings {
            target: match self.target {
                IncomingPlaylistTarget::Active => ViewTarget::Active,
                IncomingPlaylistTarget::New => ViewTarget::New,
                IncomingPlaylistTarget::Named(name) => ViewTarget::Named(name),
            },
            enqueue_by_default: self.enqueue_by_default,
            add_in_new_playlist: self.add_in_new_playlist,
            autoplay_playlist_on_open: self.autoplay_playlist_on_open,
        }
    }
}

#[cfg(feature = "gtk4")]
impl From<ddb_gtk4::files::IncomingFilesSettings> for Settings {
    fn from(settings: ddb_gtk4::files::IncomingFilesSettings) -> Self {
        use ddb_gtk4::files::IncomingFilesTarget as ViewTarget;
        Self {
            target: match settings.target {
                ViewTarget::Active => IncomingPlaylistTarget::Active,
                ViewTarget::New => IncomingPlaylistTarget::New,
                ViewTarget::Named(name) => IncomingPlaylistTarget::Named(name),
            },
            enqueue_by_default: settings.enqueue_by_default,
            add_in_new_playlist: settings.add_in_new_playlist,
            autoplay_playlist_on_open: settings.autoplay_playlist_on_open,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incoming_preferences_have_a_stable_default_and_explicit_queue_always_appends(
    ) -> io::Result<()> {
        let prefs = Preferences::default();
        let default = Settings::load(&prefs)?;
        assert_eq!(default.target, IncomingPlaylistTarget::Active);
        assert_eq!(default.mode(false), IncomingPlaylistMode::ReplaceAndPlay);
        assert_eq!(default.mode(true), IncomingPlaylistMode::Append);
        let append = Settings {
            target: IncomingPlaylistTarget::New,
            enqueue_by_default: true,
            add_in_new_playlist: true,
            autoplay_playlist_on_open: Some(false),
        };
        assert_eq!(append.mode(false), IncomingPlaylistMode::Append);
        Ok(())
    }

    #[cfg(feature = "gtk4")]
    #[test]
    fn named_policy_round_trips_without_guessing_or_erasing_on_invalid_values() -> io::Result<()> {
        let mut prefs = Preferences::default();
        let named = Settings {
            target: IncomingPlaylistTarget::Named("Import review".into()),
            enqueue_by_default: true,
            add_in_new_playlist: true,
            autoplay_playlist_on_open: Some(false),
        };
        named.store(&mut prefs)?;
        assert_eq!(Settings::load(&prefs)?, named);
        let previous = prefs.clone();
        let invalid = Settings {
            target: IncomingPlaylistTarget::Named("\n".into()),
            enqueue_by_default: false,
            add_in_new_playlist: false,
            autoplay_playlist_on_open: None,
        };
        assert!(invalid.store(&mut prefs).is_err());
        assert_eq!(prefs, previous);

        prefs.set(Some(COMPONENT), "target", "unclear".into());
        assert!(Settings::load(&prefs).is_err());
        Settings::default().store(&mut prefs)?;
        assert_eq!(Settings::load(&prefs)?, Settings::default());
        Ok(())
    }
}
