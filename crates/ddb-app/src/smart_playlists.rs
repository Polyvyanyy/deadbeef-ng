//! Tie one explicit preview to one library publication and one Core definition.
use crate::library::MediaLibrary;
use ddb_core::{smart_playlist::Definition, Control, Player, SmartTabToken};
use ddb_gtk4::files::SmartPlaylistPreview;
use ddb_medialib::{Library, SmartEntries};
use ddb_plugin_api::{EntryId, PlaylistId, Track};
use std::{io, sync::Arc};

const LIMIT: usize = 10_000;
const PREVIEW_TITLES: usize = 12;

struct Draft {
    ticket: u64,
    target: Option<SmartTabToken>,
    index: Arc<Library>,
    definition: Definition,
    result: SmartEntries,
}

#[derive(Default)]
pub struct Drafts {
    next: u64,
    pending: Option<Draft>,
}

fn evaluate(index: &Library, player: &Player, definition: &Definition) -> io::Result<SmartEntries> {
    if let Some(kind) = definition.query().autoplaylist() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        let statistics = player.track_statistics_index();
        return Ok(index.ranked_smart_entries(LIMIT, |key| kind.rank(statistics.get(key), now)));
    }
    let entries = index.smart_entries(LIMIT, |facts| {
        // Legacy caches and imported playlist records may contain author-
        // supplied text and sample rates. Only observed sources participate.
        facts.source_format.is_some_and(|format| {
            definition
                .query()
                .matches_metadata(facts.tags, None, Some(format))
        })
    });
    if entries.truncated {
        return Err(io::Error::other(
            "This query matches more than 10,000 tracks. Narrow the expression and preview again.",
        ));
    }
    Ok(entries)
}

fn title(track: &Track) -> String {
    track
        .tags
        .get("title")
        .and_then(|values| values.first())
        .filter(|value| !value.trim().is_empty())
        .map(|value| {
            value
                .chars()
                .take(180)
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .collect()
        })
        .unwrap_or_else(|| "Untitled track".into())
}

pub fn preview(
    library: &MediaLibrary,
    player: &Player,
    target: Option<SmartTabToken>,
    name: String,
    expression: String,
) -> io::Result<SmartPlaylistPreview> {
    let mut drafts = library
        .drafts
        .try_lock()
        .map_err(|_| io::Error::other("Smart Playlists are busy. Try again."))?;
    drafts.pending = None;
    if target.as_ref().is_some_and(|target| {
        player
            .smart_tab(target.tab())
            .is_none_or(|live| &live.token != target)
    }) {
        return Err(io::Error::other(
            "This Smart Playlist was changed or closed. Reopen the editor.",
        ));
    }
    let definition = Definition::new(name, expression)?;
    let index = library.ready_index()?;
    let result = evaluate(&index, player, &definition)?;
    library.with_current_index(&index, || {
        drafts.next = drafts
            .next
            .checked_add(1)
            .ok_or_else(|| io::Error::other("Smart Playlist preview IDs are exhausted"))?;
        let reply = SmartPlaylistPreview {
            ticket: drafts.next,
            matches: result.tracks.len(),
            title_sample: result
                .tracks
                .iter()
                .take(PREVIEW_TITLES)
                .map(|track| title(track))
                .collect(),
            offline_roots: index.offline.len(),
        };
        drafts.pending = Some(Draft {
            ticket: reply.ticket,
            target,
            index: index.clone(),
            definition,
            result,
        });
        Ok(reply)
    })
}

pub fn apply(
    library: &MediaLibrary,
    player: &Player,
    ticket: u64,
) -> io::Result<(PlaylistId, usize)> {
    let mut drafts = library
        .drafts
        .try_lock()
        .map_err(|_| io::Error::other("Smart Playlists are busy. Try again."))?;
    if drafts
        .pending
        .as_ref()
        .is_none_or(|draft| draft.ticket != ticket)
    {
        return Err(io::Error::other(
            "This Smart Playlist preview expired. Preview again.",
        ));
    }
    let Some(draft) = drafts.pending.take() else {
        return Err(io::Error::other("Smart Playlist preview is unavailable."));
    };
    library.with_current_index(&draft.index, || {
        let token = if let Some(target) = draft.target {
            player.edit_smart_tab(&target, draft.definition)?
        } else {
            let tab = player.create_smart_tab(draft.definition)?;
            player
                .smart_tab(tab)
                .ok_or_else(|| io::Error::other("The new Smart Playlist was closed."))?
                .token
        };
        player.refresh_smart_tab(&token, draft.result.revision, &draft.result.tracks)?;
        Ok((token.tab(), draft.result.tracks.len()))
    })
}

#[derive(Default)]
pub struct Reconciler {
    index: Option<Arc<Library>>,
    tabs: Vec<(SmartTabToken, bool)>,
    cursor: Option<(u64, Option<EntryId>)>,
    statistics_revision: Option<(u64, u64)>,
}

impl Reconciler {
    /// Called on the library worker. Untouched definitions are only
    /// re-evaluated when the index changes; a playhead move can release an
    /// excluded, held row with no second predicate scan.
    pub fn update(&mut self, library: &MediaLibrary, player: &Player) {
        let index = library.index();
        if self
            .index
            .as_ref()
            .is_none_or(|old| !Arc::ptr_eq(old, &index))
        {
            player.record_library_additions(index.track_keys());
            self.tabs.clear();
            self.index = Some(index.clone());
        }
        let playhead = player.snapshot().playhead;
        let cursor = Some((playhead.epoch, playhead.entry));
        let moved = self.cursor != cursor;
        self.cursor = cursor;
        let definitions = player.smart_tabs();
        let day = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs() / 86_400);
        let stats = Some((player.statistics_revision(), day));
        let stats_changed = self.statistics_revision != stats;
        self.statistics_revision = stats;
        self.tabs.retain(|(token, _)| {
            definitions.iter().any(|definition| {
                &definition.token == token
                    && (!stats_changed || definition.definition.query().autoplaylist().is_none())
            })
        });
        for current in definitions {
            if let Some((_, loaded)) = self.tabs.iter().find(|(token, _)| *token == current.token) {
                if moved && *loaded {
                    let _ = library.with_current_index(&index, || {
                        player.refresh_smart_tab(&current.token, index.revision(), &[])
                    });
                }
                continue;
            }
            let result = match evaluate(&index, player, &current.definition) {
                Ok(result) => result,
                Err(error) => {
                    eprintln!("deadbeef-rs: Smart Playlist rows were kept: {error}");
                    self.tabs.push((current.token, false));
                    continue;
                }
            };
            if library
                .with_current_index(&index, || {
                    if current.definition.query().autoplaylist().is_some() {
                        player.refresh_autoplaylist_tab(
                            &current.token,
                            result.revision,
                            &result.tracks,
                        )
                    } else {
                        player.refresh_smart_tab(&current.token, result.revision, &result.tracks)
                    }
                })
                .is_ok()
            {
                self.tabs.push((current.token, true));
            }
        }
    }
}
