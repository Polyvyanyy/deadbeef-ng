//! Immutable Last Played rows and explicit replay targets.
use crate::Command;
use ddb_plugin_api::{EntryId, PlaylistId, Track, TrackKey};
use std::{sync::Arc, time::SystemTime};

/// A previously logged track. Keeping a row does not imply that the exact
/// playlist occurrence is still available.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecentTrack {
    pub played_at: Option<SystemTime>,
    pub available: Option<HistoryTarget>,
    pub(crate) recorded: Arc<Track>,
}

/// The same live playlist occurrence and source as recorded in the log.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HistoryTarget {
    pub tab: PlaylistId,
    pub entry_id: EntryId,
    pub(crate) track: Arc<Track>,
}

impl RecentTrack {
    pub fn track_key(&self) -> &TrackKey {
        &self.recorded.key
    }

    /// The title tag captured at playback; absent when no title was known.
    pub fn recorded_title(&self) -> Option<&str> {
        title(&self.recorded)
    }

    /// Build an explicit action. No playback or playlist selection changes
    /// until the caller submits it, and the core then checks the row again.
    pub fn play_command(&self) -> Option<Command> {
        Some(Command::PlayHistoryEntry {
            entry: self.available.as_ref()?.entry_id,
            key: self.track_key().clone(),
        })
    }
}

impl HistoryTarget {
    /// The title in the live playlist, not a guess from the URI or log.
    pub fn title(&self) -> Option<&str> {
        title(&self.track)
    }
}

fn title(track: &Track) -> Option<&str> {
    track
        .tags
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("title"))
        .and_then(|(_, values)| values.iter().find(|value| !value.trim().is_empty()))
        .map(String::as_str)
}
