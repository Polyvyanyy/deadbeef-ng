//! Typed, read-only planning against a destination snapshot.
use super::{ImportedPlaylist, LegacyPreferences, Preview};
use crate::{config::Preferences, TabSnapshot};
use std::{collections::BTreeSet, fmt};

/// Individually selectable settings with a current application equivalent.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum PreferenceField {
    ResumePreviousSession,
    ResumeAlwaysPaused,
    StopAfterTrackOnce,
    StopAfterQueueOnce,
    StopAfterAlbumOnce,
    DesktopNotifications,
}

impl PreferenceField {
    fn source(self, source: &LegacyPreferences) -> Option<bool> {
        match self {
            Self::ResumePreviousSession => source.resume_last_session,
            Self::ResumeAlwaysPaused => source.resume_always_paused,
            Self::StopAfterTrackOnce => source.stop_after_track_once,
            Self::StopAfterQueueOnce => source.stop_after_queue_once,
            Self::StopAfterAlbumOnce => source.stop_after_album_once,
            Self::DesktopNotifications => source.notifications,
        }
    }

    fn target(self) -> (Option<&'static str>, &'static str) {
        match self {
            Self::ResumePreviousSession => (None, "resume_previous_session"),
            Self::ResumeAlwaysPaused => (None, "resume_paused"),
            Self::StopAfterTrackOnce => (None, "stop_after_track_once"),
            Self::StopAfterQueueOnce => (None, "stop_after_queue_once"),
            Self::StopAfterAlbumOnce => (None, "stop_after_album_once"),
            Self::DesktopNotifications => (Some("desktop"), "notifications"),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Selection {
    pub preferences: BTreeSet<PreferenceField>,
    /// Source indices in the same preview the user selected from.
    pub playlists: BTreeSet<usize>,
}

#[derive(Clone, PartialEq)]
pub struct ApplyPlan {
    /// An edited copy of the destination. Unselected values are unchanged.
    pub preferences: Preferences,
    pub changed_preferences: Vec<PreferenceField>,
    /// Add these playlists as new tabs; no existing tab should be replaced.
    pub new_playlists: Vec<ImportedPlaylist>,
    /// Selected sources whose name and entire ordered playlist already exist.
    pub duplicate_playlists: Vec<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlanError {
    UnavailablePreference(PreferenceField),
    UnavailablePlaylist(usize),
    /// Applying only the paused flag would change whether startup resumes.
    SelectResumePreviousSession,
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnavailablePreference(field) => {
                write!(f, "selected legacy preference {field:?} is missing or invalid")
            }
            Self::UnavailablePlaylist(index) => {
                write!(f, "selected legacy playlist source {index} is unavailable")
            }
            Self::SelectResumePreviousSession => write!(
                f,
                "select Resume previous session too: changing only Resume always paused would also change whether playback resumes"
            ),
        }
    }
}

impl std::error::Error for PlanError {}

fn resume_enabled(prefs: &Preferences) -> bool {
    // The current app falls back to the older resume_paused setting.
    prefs
        .core
        .get("resume_previous_session")
        .and_then(serde_json::Value::as_bool)
        .or_else(|| {
            prefs
                .core
                .get("resume_paused")
                .and_then(serde_json::Value::as_bool)
        })
        .unwrap_or(false)
}

/// Plan only selected changes against the current destination. No I/O, playback,
/// or tab changes are performed. Plan again after destination edits; an index in
/// the selection is valid only for the exact preview it came from.
pub fn plan(
    preview: &Preview,
    selection: &Selection,
    current: &Preferences,
    tabs: &[TabSnapshot],
) -> Result<ApplyPlan, PlanError> {
    let mut next = current.clone();
    let mut changed_preferences = Vec::new();
    for &field in &selection.preferences {
        let value = field
            .source(&preview.preferences)
            .ok_or(PlanError::UnavailablePreference(field))?;
        let (component, key) = field.target();
        let previous = match component {
            Some(name) => current
                .components
                .get(name)
                .and_then(|table| table.get(key)),
            None => current.core.get(key),
        };
        if previous.and_then(serde_json::Value::as_bool) != Some(value) {
            next.set(component, key, value.into());
            changed_preferences.push(field);
        }
    }
    if !selection
        .preferences
        .contains(&PreferenceField::ResumePreviousSession)
        && resume_enabled(current) != resume_enabled(&next)
    {
        return Err(PlanError::SelectResumePreviousSession);
    }

    let mut new_playlists: Vec<ImportedPlaylist> = Vec::new();
    let mut duplicate_playlists = Vec::new();
    for &index in &selection.playlists {
        let mut candidates = preview
            .playlists
            .iter()
            .filter(|item| item.source_index == index);
        let item = candidates
            .next()
            .filter(|_| candidates.next().is_none())
            .ok_or(PlanError::UnavailablePlaylist(index))?;
        let duplicate = tabs.iter().any(|tab| {
            tab.title == item.name
                && tab.entries.len() == item.tracks.len()
                && tab
                    .entries
                    .iter()
                    .zip(&item.tracks)
                    .all(|(existing, track)| existing.track.as_ref() == track)
        }) || new_playlists
            .iter()
            .any(|pending| pending.name == item.name && pending.tracks == item.tracks);
        if duplicate {
            duplicate_playlists.push(index);
        } else {
            new_playlists.push(item.clone());
        }
    }
    Ok(ApplyPlan {
        preferences: next,
        changed_preferences,
        new_playlists,
        duplicate_playlists,
    })
}
