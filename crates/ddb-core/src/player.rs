#[cfg(target_os = "linux")]
#[path = "front_cover_write.rs"]
pub mod front_cover_write;
#[path = "incoming_playlist.rs"]
mod incoming_playlist;
#[path = "transport_receipts.rs"]
mod transport_receipts;
pub use transport_receipts::{
    LiveRouteIntent, PlaybackBoundaryCommit, PlaybackBoundaryKind, PlaybackBoundaryReceipt,
};
#[path = "playlist_organization.rs"]
mod playlist_organization;
use playlist_organization::date_order;
#[path = "library_statistics.rs"]
mod library_statistics;
use library_statistics::Statistics;
pub use library_statistics::{ScreenLockPause, TrackStatisticsIndex};
#[path = "release_player.rs"]
mod release_player;
pub use incoming_playlist::{
    IncomingPlaylist, IncomingPlaylistApplied, IncomingPlaylistMode, IncomingPlaylistTarget,
};
use release_player::SleepTimer;
#[path = "local_relocation.rs"]
mod local_relocation;
pub use local_relocation::{LocalRelocationPlan, LocalRelocationRow, LocalRelocationScope};
#[cfg(target_os = "linux")]
#[path = "local_trash.rs"]
pub mod local_trash;
#[path = "migration_apply.rs"]
mod migration_apply;
#[path = "playlist_save.rs"]
mod playlist_save;
#[cfg(test)]
#[path = "playlist_tab_action_tests.rs"]
mod playlist_tab_action_tests;
#[cfg(target_os = "linux")]
#[path = "replaygain_write.rs"]
pub mod replaygain_write;
pub use playlist_save::{PlaylistSaveConflict, PlaylistSaveCopyReview};
#[path = "session.rs"]
pub(crate) mod session;
#[path = "smart_tab.rs"]
mod smart_tab;

use crate::*;
use ddb_playlist::Format as PlaylistFormat;
use ddb_plugin_api::{Encoding, TagMap, TrackKey};
use smart_tab::SmartTab;
pub use smart_tab::{SmartTabSnapshot, SmartTabToken};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    io,
    path::{Path, PathBuf},
    sync::{
        mpsc::{self, SyncSender, TrySendError},
        Mutex, MutexGuard, TryLockError, Weak,
    },
};

const UNDO_LIMIT: usize = 32;
const LOG_LIMIT: usize = 1000;

fn load_origin(path: &Path) -> io::Result<(Vec<Track>, Option<ddb_playlist::PlaylistFileVersion>)> {
    #[cfg(target_os = "linux")]
    {
        let (tracks, version) = ddb_playlist::load_guarded(path)?;
        Ok((tracks, Some(version)))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok((ddb_playlist::load(path)?, None))
    }
}

fn bad(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn all_queue_entries_exist(
    requested: &[EntryId],
    visible: impl IntoIterator<Item = EntryId>,
) -> bool {
    match requested {
        [] => true,
        [id] => visible.into_iter().any(|entry| entry == *id),
        ids => {
            // Deduplicate only the validation work. Queue order and repetitions
            // come from the input, not from this unordered membership check.
            let mut wanted: HashSet<_> = ids.iter().copied().collect();
            visible
                .into_iter()
                .any(|entry| wanted.remove(&entry) && wanted.is_empty())
        }
    }
}

/// Keep stored marks in playlist order so exact saved IDs compare directly.
fn normalize_checked_marks(rows: &[Entry], marks: &[EntryId]) -> io::Result<Arc<[EntryId]>> {
    if marks.len() > rows.len() {
        return Err(bad("more playlist marks than live rows"));
    }
    if marks.is_empty() {
        return Ok(Arc::from([]));
    }
    // GTK Select All, Invert and contiguous ranges normally arrive in row
    // order. A subsequence check needs no per-row table or temporary IDs.
    let mut remaining = marks.iter();
    let mut next = remaining.next();
    for row in rows {
        if next == Some(&row.id) {
            next = remaining.next();
            if next.is_none() {
                return Ok(Arc::from(marks));
            }
        }
    }

    // Reprojection may submit a different order. Validate distinct exact
    // occurrence IDs first, then recover playlist order in one linear pass.
    let mut wanted = HashSet::new();
    wanted.try_reserve(marks.len()).map_err(io::Error::other)?;
    if marks.iter().copied().any(|id| !wanted.insert(id)) {
        return Err(bad("duplicate occurrence in playlist marks"));
    }
    let mut selected = Vec::new();
    selected
        .try_reserve_exact(wanted.len())
        .map_err(io::Error::other)?;
    for row in rows {
        if wanted.remove(&row.id) {
            selected.push(row.id);
            if wanted.is_empty() {
                break;
            }
        }
    }
    if !wanted.is_empty() {
        return Err(bad("playlist mark does not belong to the active playlist"));
    }
    Ok(selected.into())
}

#[derive(Clone)]
struct Origin {
    path: PathBuf,
    signature: Vec<TrackKey>,
    tags_dirty: bool,
    file_version: Option<ddb_playlist::PlaylistFileVersion>,
    // A Save establishes a new baseline even when path and row keys match.
    binding: Arc<()>,
}

#[derive(Clone)]
struct Tab {
    data: TabSnapshot,
    viewport: Option<PlaylistViewport>,
    origin: Option<Origin>,
    manual: Vec<EntryId>,
    sort: Option<Sort>,
    locked: bool,
    duplicate_filter: bool,
    playback_modes: Option<(ShuffleMode, LoopMode)>,
    smart: Option<SmartTab>,
}

#[derive(Clone)]
struct Sort {
    expression: crate::tf::Program,
    raw: String,
    ascending: bool,
}

impl Tab {
    fn new(id: PlaylistId, title: String) -> Self {
        Self {
            data: TabSnapshot {
                id,
                revision: 0,
                title,
                entries: Arc::from([]),
                selected: Arc::from([]),
            },
            viewport: None,
            origin: None,
            manual: Vec::new(),
            sort: None,
            locked: false,
            duplicate_filter: false,
            playback_modes: None,
            smart: None,
        }
    }

    fn replace(&mut self, entries: Vec<Entry>) {
        self.data.entries = entries.into();
        self.data.revision = self.data.revision.wrapping_add(1);
        if !self.data.selected.is_empty() {
            let before = self.data.selected.clone();
            self.select(before.iter().copied());
        }
    }

    fn select(&mut self, entries: impl IntoIterator<Item = EntryId>) {
        let mut wanted: HashSet<_> = entries.into_iter().collect();
        let mut selected = Vec::with_capacity(wanted.len().min(self.data.entries.len()));
        for row in self.data.entries.iter() {
            if wanted.is_empty() {
                break;
            }
            if wanted.remove(&row.id) {
                selected.push(row.id);
            }
        }
        if self.data.selected.as_ref() != selected.as_slice() {
            self.data.selected = selected.into();
        }
    }

    fn checked_viewport(&self) -> Option<PlaylistViewport> {
        self.viewport
            .filter(|viewport| self.accepts_viewport(*viewport))
    }

    fn accepts_viewport(&self, viewport: PlaylistViewport) -> bool {
        viewport.valid_offset()
            && self
                .data
                .entries
                .iter()
                .any(|row| row.id == viewport.anchor)
    }

    fn signature(&self) -> Vec<TrackKey> {
        self.data
            .entries
            .iter()
            .map(|e| e.track.key.clone())
            .collect()
    }

    fn is_dirty(&self) -> bool {
        if self.smart.is_some() {
            return false;
        }
        self.origin
            .as_ref()
            .map_or(!self.data.entries.is_empty(), |origin| {
                origin.tags_dirty || origin.signature != self.signature()
            })
    }

    fn tag_export_format(&self) -> Option<PlaylistFormat> {
        self.origin
            .as_ref()
            .and_then(|origin| origin.path.to_str())
            .and_then(|path| PlaylistFormat::from_name(path).ok())
    }

    fn refresh_tracks(&mut self, tracks: &BTreeMap<EntryId, Arc<Track>>) -> bool {
        if !self
            .data
            .entries
            .iter()
            .any(|row| tracks.contains_key(&row.id))
        {
            return false;
        }
        self.data.entries = self
            .data
            .entries
            .iter()
            .cloned()
            .map(|mut row| {
                if let Some(track) = tracks.get(&row.id) {
                    row.track = track.clone();
                }
                row
            })
            .collect();
        true
    }

    fn sort(&mut self, entries: &mut [Entry]) {
        let Some(sort) = &self.sort else { return };
        entries.sort_by_cached_key(|e| {
            let text = sort
                .expression
                .render(&crate::tf::Context {
                    track: Some(&e.track),
                    ..Default::default()
                })
                .unwrap_or_default()
                .text;
            SortKey {
                parts: sort_parts(&text),
                ascending: sort.ascending,
            }
        });
    }
}

fn exported_tags_changed(format: PlaylistFormat, track: &Track, tags: &TagMap) -> bool {
    if !ddb_playlist::can_represent(format, track) {
        return false;
    }
    let fields: &[&str] = match format {
        PlaylistFormat::Json => return track.tags != *tags,
        PlaylistFormat::M3u | PlaylistFormat::M3u8 | PlaylistFormat::Xspf => {
            &["title", "artist", "duration"]
        }
        PlaylistFormat::Pls => &["title", "duration"],
        PlaylistFormat::Dbpl => return false,
    };
    fn first_value<'a>(map: &'a TagMap, field: &str) -> Option<&'a String> {
        map.get(field).and_then(|values| values.first())
    }
    fields
        .iter()
        .any(|field| first_value(&track.tags, field) != first_value(tags, field))
}

#[derive(Eq, PartialEq, Ord, PartialOrd)]
enum Part {
    Number(u128),
    Text(String),
}
#[derive(Eq, PartialEq)]
struct SortKey {
    parts: Vec<Part>,
    ascending: bool,
}
impl Ord for SortKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.ascending.cmp(&other.ascending).then_with(|| {
            let order = self.parts.cmp(&other.parts);
            if self.ascending {
                order
            } else {
                order.reverse()
            }
        })
    }
}
impl PartialOrd for SortKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn sort_parts(s: &str) -> Vec<Part> {
    let mut result = Vec::new();
    let mut rest = s;
    while !rest.is_empty() {
        let numeric = rest.as_bytes()[0].is_ascii_digit();
        let end = rest
            .bytes()
            .position(|b| b.is_ascii_digit() != numeric)
            .unwrap_or(rest.len());
        let (part, tail) = rest.split_at(end);
        result.push(
            part.parse()
                .map(Part::Number)
                .unwrap_or_else(|_| Part::Text(part.to_lowercase())),
        );
        rest = tail;
    }
    result
}

// The legacy Date menu compares a numeric prefix by value and the
// remaining text without regard to case, rather than parsing a display year.
struct DateSortKey {
    text: String,
    prefix_len: usize,
}

impl DateSortKey {
    fn for_track(track: &Track) -> io::Result<Self> {
        let values = ["year", "date"].into_iter().find_map(|name| {
            track.tags.get(name).filter(|values| {
                values.len() > 1 || values.first().is_some_and(|value| !value.is_empty())
            })
        });
        let text = if let Some(values) = values {
            let total = values.iter().try_fold(0usize, |sum, value| {
                sum.checked_add(value.len())?.checked_add(2)
            });
            if total.is_none_or(|total| total > 65_536) {
                return Err(bad("playlist date sort key exceeds limit"));
            }
            values.join(", ").to_lowercase()
        } else {
            String::new()
        };
        let prefix_len = text.bytes().take_while(u8::is_ascii_digit).count();
        Ok(Self { text, prefix_len })
    }

    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        if self.prefix_len == 0 || other.prefix_len == 0 {
            return self.text.cmp(&other.text);
        }
        let (a, a_tail) = self.text.split_at(self.prefix_len);
        let (b, b_tail) = other.text.split_at(other.prefix_len);
        let a = a.trim_start_matches('0');
        let b = b.trim_start_matches('0');
        a.len()
            .cmp(&b.len())
            .then_with(|| a.cmp(b))
            .then_with(|| a_tail.cmp(b_tail))
    }
}

fn random_seed(salt: u64) -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    (now.as_secs().rotate_left(31) ^ u64::from(now.subsec_nanos()) ^ salt).max(1)
}

// Xorshift has a nonzero state cycle. Subtracting one and rejecting the
// high remainder gives an unbiased index without floating point/out-of-bounds.
fn random_below(state: &mut u64, upper: usize) -> usize {
    debug_assert!(upper > 0);
    let upper = upper as u64;
    let limit = u64::MAX - u64::MAX % upper;
    loop {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        let value = state.wrapping_sub(1);
        if value < limit {
            return (value % upper) as usize;
        }
    }
}

#[derive(Clone)]
struct Edit {
    before: BTreeMap<PlaylistId, Tab>,
    after: BTreeMap<PlaylistId, Tab>,
    relocates_media: bool,
    created_active: Option<PlaylistId>,
}

#[derive(Clone, Debug)]
pub struct HistoryEntry {
    pub entry: Entry,
    pub timestamp: std::time::SystemTime,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StopAfter {
    #[default]
    Off,
    Track,
    Album,
    Queue,
    Entry(EntryId),
}

/// Whether each stop-after mode switches off after reaching its boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StopAfterPolicy {
    pub track_once: bool,
    pub queue_once: bool,
    pub album_once: bool,
}

impl Default for StopAfterPolicy {
    fn default() -> Self {
        Self {
            track_once: true,
            queue_once: true,
            album_once: true,
        }
    }
}

impl StopAfterPolicy {
    fn resets(self, mode: StopAfter) -> bool {
        match mode {
            StopAfter::Off => false,
            StopAfter::Track => self.track_once,
            StopAfter::Queue => self.queue_once,
            StopAfter::Album => self.album_once,
            // An entry targets one specific occurrence, not every subsequent track.
            StopAfter::Entry(_) => true,
        }
    }
}

#[derive(Clone, Copy)]
struct ResumePosition {
    entry: EntryId,
    position_frames: u64,
    length_frames: Option<u64>,
    rate_hz: u32,
    paused: bool,
}

struct QueuedContinuation {
    tab: PlaylistId,
    repeat: LoopMode,
    successors: Vec<EntryId>,
}

#[derive(Clone, Copy)]
struct StartedPlaybackFollow {
    start: PlaybackFollowStart,
    view_authority: u64,
    available: bool,
}

/// The raw queue retains restorable edit records, but neither GTK nor
/// interactive capacity should see unavailable occurrences.
#[derive(Default)]
struct LiveQueue {
    raw: VecDeque<EntryId>,
    tabs: Vec<(PlaylistId, Weak<[Entry]>)>,
    membership: HashMap<EntryId, bool>,
    entries: Arc<[EntryId]>,
    indices: Vec<usize>,
}

impl LiveQueue {
    fn update(&mut self, raw: &VecDeque<EntryId>, tabs: &BTreeMap<PlaylistId, Tab>) {
        if raw.is_empty() {
            if !self.raw.is_empty() {
                *self = Self::default();
            }
            return;
        }
        let same_tabs = self.tabs.len() == tabs.len()
            && tabs
                .iter()
                .zip(&self.tabs)
                .all(|((id, tab), (old_id, old))| {
                    id == old_id && std::ptr::eq(Arc::as_ptr(&tab.data.entries), old.as_ptr())
                });
        if self.raw == *raw && same_tabs {
            return;
        }

        // A queue pop/reorder only changes indices. Do not walk the library
        // again unless a new ID or a different playlist revision requires it.
        let wanted: HashSet<_> = raw.iter().copied().collect();
        if same_tabs {
            self.membership.retain(|entry, _| wanted.contains(entry));
        } else {
            self.membership.clear();
        }
        let mut unknown: HashSet<_> = wanted
            .into_iter()
            .filter(|id| !self.membership.contains_key(id))
            .collect();
        if !unknown.is_empty() {
            for entry in tabs.values().flat_map(|tab| tab.data.entries.iter()) {
                if unknown.remove(&entry.id) {
                    self.membership.insert(entry.id, true);
                    if unknown.is_empty() {
                        break;
                    }
                }
            }
            self.membership
                .extend(unknown.into_iter().map(|id| (id, false)));
        }
        self.indices.clear();
        let membership = &self.membership;
        let indices = &mut self.indices;
        self.entries = raw
            .iter()
            .enumerate()
            .filter_map(|(index, &entry)| {
                if membership.get(&entry) == Some(&true) {
                    indices.push(index);
                    Some(entry)
                } else {
                    None
                }
            })
            .collect();
        self.raw.clone_from(raw);
        self.tabs = tabs
            .iter()
            .map(|(&id, tab)| (id, Arc::downgrade(&tab.data.entries)))
            .collect();
    }
}

struct State {
    tabs: BTreeMap<PlaylistId, Tab>,
    active: PlaylistId,
    next_id: u64,
    request_id: u64,
    version: u64,
    durable_version: u64,
    view_authority: u64,
    view_active: PlaylistId,
    follow_pending_from: Option<u64>,
    started_follow: Option<StartedPlaybackFollow>,
    playhead: Playhead,
    transport_revision: u64,
    route_revision: u64,
    boundary_revision: u64,
    statistics: Statistics,
    failed_http_attempts: u8,
    // Last accepted (generation, relative position) within this epoch.
    // Position reports are observations, not user intent.
    latest_seek: Option<(u64, u64)>,
    signal_path: Option<Arc<SignalPath>>,
    signal_path_failure: Option<Arc<SignalPathFailure>>,
    playing: Option<Entry>,
    paused_pending: bool,
    shuffle: ShuffleMode,
    loop_mode: LoopMode,
    order: Vec<EntryId>,
    order_scope: Option<PlaylistId>,
    order_dirty: bool,
    random: u64,
    random_tracks: u64,
    random_sort: u64,
    all_tabs: bool,
    stop_after: StopAfter,
    stop_after_policy: StopAfterPolicy,
    playback_controls: PlaybackControls,
    sleep_timer: Option<SleepTimer>,
    restart_after_stop: bool,
    prepared_after_stop: Option<EntryId>,
    queue: VecDeque<EntryId>,
    live_queue: RefCell<LiveQueue>,
    queue_return: Option<EntryId>,
    queue_continuation: Option<QueuedContinuation>,
    from_queue: bool,
    stopped_at: Option<EntryId>,
    terminal_retry: Option<EntryId>,
    resume: Option<ResumePosition>,
    startup_focus: Option<SessionFocus>,
    restoring_saved: bool,
    failed: BTreeSet<EntryId>,
    recent: VecDeque<HistoryEntry>,
    recent_playlists: VecDeque<PathBuf>,
    per_playlist_modes: bool,
    history_cursor: Option<usize>,
    history_from: Option<u64>,
    undo: VecDeque<Edit>,
    redo: VecDeque<Edit>,
    closed: bool,
    exit_cleanup_pending: bool,
    session_identity: Arc<()>,
    subscribers: Vec<SyncSender<Event>>,
}

impl State {
    fn new() -> Self {
        let tab = Tab::new(PlaylistId(1), "Default".into());
        Self {
            tabs: BTreeMap::from([(tab.data.id, tab)]),
            active: PlaylistId(1),
            next_id: 2,
            request_id: 0,
            version: 0,
            durable_version: 0,
            view_authority: 0,
            view_active: PlaylistId(1),
            follow_pending_from: None,
            started_follow: None,
            latest_seek: None,
            transport_revision: 0,
            route_revision: 0,
            boundary_revision: 0,
            statistics: Statistics::default(),
            failed_http_attempts: 0,
            playhead: Playhead {
                linear_gain: 1.0,
                volume_writable: true,
                ..Default::default()
            },
            signal_path: None,
            signal_path_failure: None,
            playing: None,
            paused_pending: false,
            shuffle: ShuffleMode::None,
            loop_mode: LoopMode::None,
            order: Vec::new(),
            order_scope: None,
            order_dirty: true,
            random: 0x7129_67ba_f04e_7ab1,
            random_tracks: random_seed(0x892d_c055_179b_77bd),
            random_sort: random_seed(0xbcd7_6a11_493a_2289),
            all_tabs: false,
            stop_after: StopAfter::Off,
            stop_after_policy: StopAfterPolicy::default(),
            playback_controls: PlaybackControls::default(),
            sleep_timer: None,
            restart_after_stop: false,
            prepared_after_stop: None,
            queue: VecDeque::new(),
            live_queue: RefCell::default(),
            queue_return: None,
            queue_continuation: None,
            from_queue: false,
            stopped_at: None,
            terminal_retry: None,
            resume: None,
            startup_focus: None,
            restoring_saved: false,
            failed: BTreeSet::new(),
            recent: VecDeque::new(),
            recent_playlists: VecDeque::new(),
            per_playlist_modes: false,
            history_cursor: None,
            history_from: None,
            undo: VecDeque::new(),
            redo: VecDeque::new(),
            closed: false,
            exit_cleanup_pending: false,
            session_identity: Arc::new(()),
            subscribers: Vec::new(),
        }
    }

    fn id(&mut self) -> io::Result<u64> {
        let result = self.next_id;
        self.next_id = result
            .checked_add(1)
            .ok_or_else(|| io::Error::other("identifier space exhausted"))?;
        Ok(result)
    }

    fn notify(&mut self, event: Event) {
        self.subscribers.retain(|tx| {
            !matches!(
                tx.try_send(event.clone()),
                Err(TrySendError::Disconnected(_))
            )
        });
    }

    fn note_view_intent(&mut self) {
        self.view_authority = self.view_authority.wrapping_add(1);
    }

    fn changed(&mut self) {
        self.changed_inner(true);
    }

    fn changed_transient(&mut self) {
        self.changed_inner(false);
    }

    fn changed_inner(&mut self, durable: bool) {
        if self.view_active != self.active {
            if self.playhead.status == PlaybackStatus::Stopped {
                self.select_playlist_modes(self.active);
            }
            self.view_active = self.active;
            self.note_view_intent();
        }
        self.version = self.version.wrapping_add(1);
        if durable {
            self.durable_version = self.durable_version.wrapping_add(1);
        }
        self.notify(Event::Changed {
            version: self.version,
        });
    }

    fn entry(&self, id: EntryId) -> Option<(PlaylistId, Entry)> {
        self.tabs.iter().find_map(|(tab, value)| {
            value
                .data
                .entries
                .iter()
                .find(|entry| entry.id == id)
                .map(|entry| (*tab, entry.clone()))
        })
    }

    fn entry_matching(&self, id: EntryId, key: &TrackKey) -> Option<(PlaylistId, Entry)> {
        self.entry(id).filter(|(_, entry)| &entry.track.key == key)
    }

    fn playback_follow_scope(&self, start: PlaybackFollowStart) -> Option<PlaybackFollowScope> {
        let observed = self.started_follow?;
        if self.closed
            || !observed.available
            || observed.start != start
            || observed.view_authority != self.view_authority
            || self.playhead.epoch != start.epoch
            || self.playhead.entry != Some(start.entry)
            || self.playhead.status != PlaybackStatus::Playing
        {
            return None;
        }
        let playing = self
            .playing
            .as_ref()
            .filter(|entry| entry.id == start.entry)?;
        let (tab, _) = self.entry_matching(start.entry, &playing.track.key)?;
        let revision = self.tabs.get(&tab)?.data.revision;
        Some(PlaybackFollowScope {
            target: SessionFocus {
                tab,
                entry: start.entry,
            },
            revision,
            foreground: self.active == tab,
            start,
            view_authority: observed.view_authority,
        })
    }

    fn note_playback_follow_progress(&mut self, frames: u64, position: u64) {
        let Some(from) = self.follow_pending_from else {
            return;
        };
        if self.playhead.status != PlaybackStatus::Playing {
            self.follow_pending_from = Some(position);
            return;
        }
        if position == frames && position > from {
            self.follow_pending_from = None;
            // The playback worker records only a constant-size observation.
            // Resolve the owning playlist later on the control plane.
            self.started_follow = self.playhead.entry.map(|entry| StartedPlaybackFollow {
                start: PlaybackFollowStart {
                    epoch: self.playhead.epoch,
                    entry,
                },
                view_authority: self.view_authority,
                available: true,
            });
        }
    }

    fn recent_view(&self, limit: usize) -> Arc<[RecentTrack]> {
        let recent: Vec<_> = self
            .recent
            .iter()
            .rev()
            .take(limit.min(LOG_LIMIT))
            .collect();
        if recent.is_empty() {
            return Arc::from([]);
        }
        let wanted: BTreeSet<_> = recent.iter().map(|row| row.entry.id).collect();
        let mut live = HashMap::with_capacity(wanted.len());
        for (&tab, value) in &self.tabs {
            for entry in value.data.entries.iter() {
                if wanted.contains(&entry.id) {
                    live.insert(entry.id, (tab, entry));
                }
            }
            if live.len() == wanted.len() {
                break;
            }
        }
        recent
            .into_iter()
            .map(|row| {
                let available = live.get(&row.entry.id).and_then(|(tab, entry)| {
                    (entry.track.key == row.entry.track.key).then(|| HistoryTarget {
                        tab: *tab,
                        entry_id: entry.id,
                        track: entry.track.clone(),
                    })
                });
                RecentTrack {
                    // Existing session files used the epoch as their unknown
                    // timestamp sentinel, including an out-of-range duration.
                    played_at: (row.timestamp != std::time::SystemTime::UNIX_EPOCH)
                        .then_some(row.timestamp),
                    available,
                    recorded: row.entry.track.clone(),
                }
            })
            .collect()
    }

    fn checked_playback_queue_tab(&self, id: PlaylistId, revision: u64) -> io::Result<&Tab> {
        if self.active != id {
            return Err(bad(
                "the active playlist changed; open its queue action again",
            ));
        }
        let tab = self
            .tabs
            .get(&id)
            .filter(|tab| tab.data.revision == revision)
            .ok_or_else(|| bad("playlist changed; open its queue action again"))?;
        if tab.smart.is_some() {
            return Err(bad(
                "playback queue actions are unavailable for a dynamic playlist",
            ));
        }
        Ok(tab)
    }

    fn editable(&self, id: PlaylistId) -> io::Result<&Tab> {
        Player::ensure_open(self)?;
        let tab = self
            .tabs
            .get(&id)
            .filter(|tab| !tab.locked)
            .ok_or_else(|| bad("playlist missing or locked"))?;
        if tab.smart.is_some() {
            return Err(bad("convert the smart playlist to edit it"));
        }
        Ok(tab)
    }

    fn measured_cue_rows(
        &self,
        mut wanted: HashMap<EntryId, (Option<PlaylistId>, &Arc<Track>)>,
    ) -> io::Result<Vec<(PlaylistId, Entry)>> {
        let mut selected = Vec::with_capacity(wanted.len());
        for (&tab, data) in &self.tabs {
            for row in data.data.entries.iter() {
                if let Some((expected_tab, expected_track)) = wanted.remove(&row.id) {
                    self.editable(tab)?;
                    if expected_tab.is_some_and(|expected| expected != tab)
                        || !Arc::ptr_eq(&row.track, expected_track)
                    {
                        return Err(bad("measured CUE row changed; preview and scan it again"));
                    }
                    selected.push((tab, row.clone()));
                    if wanted.is_empty() {
                        return Ok(selected);
                    }
                }
            }
        }
        Err(bad("measured CUE row is no longer in the playlist"))
    }

    fn continuous_next(&self, current: EntryId) -> Option<&Entry> {
        self.continuous_pair(current).map(|(_, next)| next)
    }

    fn continuous_pair(&self, current: EntryId) -> Option<(&Entry, &Entry)> {
        if self.closed
            || self.playhead.entry != Some(current)
            || self.loop_mode != LoopMode::None
            || self.shuffle != ShuffleMode::None
            || self.stop_after != StopAfter::Off
            || self.playback_controls.follows_cursor
            || self
                .playback_controls
                .repeat_ab
                .and_then(|range| range.b)
                .is_some()
            || self
                .sleep_timer
                .as_ref()
                .is_some_and(SleepTimer::at_track_boundary)
            || self.with_live_queue(|queue| !queue.entries.is_empty())
            || self.from_queue
            || self.all_tabs
        {
            return None;
        }
        self.tabs.values().find_map(|tab| {
            let entries = &tab.data.entries;
            let current_position = entries.iter().position(|e| e.id == current)?;
            Some((
                &entries[current_position],
                entries.get(current_position + 1)?,
            ))
        })
    }

    fn seek_generation(&self) -> u64 {
        self.latest_seek.map_or(0, |(generation, _)| generation)
    }

    fn accept_audio_report(&self, epoch: u64) -> bool {
        !self.closed && self.playhead.epoch == epoch && self.playhead.entry.is_some()
    }

    fn current_cue_intent(&self, plan: &CrossFileCuePrelude) -> bool {
        !self.closed
            && self.playhead.entry == Some(plan.from)
            && plan.matches_intent(self.playhead.epoch, self.seek_generation())
    }

    fn sequential_cue_rows(&self, plan: &CrossFileCuePrelude) -> bool {
        self.playing
            .as_ref()
            .zip(self.continuous_pair(plan.from))
            .is_some_and(|(playing, (current, next))| plan.matches_rows(playing, current, next))
    }

    fn new_entries(&mut self, tracks: Vec<Track>) -> io::Result<Vec<Entry>> {
        let entries = tracks
            .into_iter()
            .map(|track| {
                Ok(Entry {
                    id: EntryId(self.id()?),
                    track: Arc::new(track),
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        self.added_tracks(&entries);
        Ok(entries)
    }

    fn with_live_queue<T>(&self, f: impl FnOnce(&LiveQueue) -> T) -> T {
        let mut cache = self.live_queue.borrow_mut();
        cache.update(&self.queue, &self.tabs);
        f(&cache)
    }

    fn discard_unavailable_queue_prefix(&mut self) {
        let skipped = self
            .with_live_queue(|queue| queue.indices.first().copied())
            .unwrap_or(self.queue.len());
        if skipped != 0 {
            self.queue.drain(..skipped);
        }
    }

    fn prune_expired_queue_rows(&mut self) {
        // Do not grow hidden slots indefinitely if the user repeatedly
        // queues and removes rows, but never destroy an Undo/Redo restoration.
        if self.queue.len() < MAX_INTERACTIVE_PLAYBACK_QUEUE * 2 {
            return;
        }
        let live = self.with_live_queue(|queue| queue.entries.clone());
        if live.len() == self.queue.len() {
            return;
        }
        let mut reachable: HashSet<_> = live.iter().copied().collect();
        let mut missing: HashSet<_> = self
            .queue
            .iter()
            .copied()
            .filter(|id| !reachable.contains(id))
            .collect();
        let archived = self.undo.iter().rev().chain(self.redo.iter().rev());
        for row in archived
            .flat_map(|edit| edit.before.values().chain(edit.after.values()))
            .flat_map(|tab| tab.data.entries.iter())
        {
            if missing.remove(&row.id) {
                reachable.insert(row.id);
                if missing.is_empty() {
                    return;
                }
            }
        }
        self.queue.retain(|id| reachable.contains(id));
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            version: self.version,
            playhead: self.playhead,
            playback_follow_start: self.started_follow.map(|follow| follow.start),
            tabs: self.tabs.values().map(|tab| tab.data.clone()).collect(),
            active: Some(self.active),
            queue: self.with_live_queue(|queue| queue.entries.clone()),
            playing: self.playing.as_ref().map(|entry| entry.track.clone()),
            loop_mode: self.loop_mode,
            shuffle: self.shuffle,
            stop_after: self.stop_after,
            stop_after_policy: self.stop_after_policy,
            playback_controls: PlaybackControls {
                sleep_timer: self.sleep_timer.as_ref().map(SleepTimer::snapshot),
                ..self.playback_controls
            },
            signal_path: self.signal_path.clone(),
            signal_path_failure: self.signal_path_failure.clone(),
        }
    }

    fn remember(&mut self, before: impl IntoIterator<Item = (PlaylistId, Tab)>) {
        self.remember_edit(before, false);
    }

    fn remember_edit(
        &mut self,
        before: impl IntoIterator<Item = (PlaylistId, Tab)>,
        relocates_media: bool,
    ) {
        self.note_view_intent();
        self.invalidate_boundary();
        let before: BTreeMap<_, _> = before.into_iter().collect();
        let after = before
            .keys()
            .filter_map(|id| self.tabs.get(id).map(|tab| (*id, tab.clone())))
            .collect();
        self.undo.push_back(Edit {
            before,
            after,
            relocates_media,
            created_active: None,
        });
        if self.undo.len() > UNDO_LIMIT {
            self.undo.pop_front();
        }
        self.redo.clear();
        self.order_dirty = true;
    }

    fn remember_created_tabs(&mut self, ids: impl IntoIterator<Item = PlaylistId>) {
        let after: BTreeMap<_, _> = ids
            .into_iter()
            .filter_map(|id| self.tabs.get(&id).map(|tab| (id, tab.clone())))
            .collect();
        if after.is_empty() {
            return;
        }
        self.note_view_intent();
        self.invalidate_boundary();
        self.undo.push_back(Edit {
            before: BTreeMap::new(),
            after,
            relocates_media: false,
            created_active: Some(self.active),
        });
        if self.undo.len() > UNDO_LIMIT {
            self.undo.pop_front();
        }
        self.redo.clear();
        self.order_dirty = true;
    }

    fn restore_edit(&mut self, redo: bool) -> io::Result<()> {
        let pending = if redo {
            self.redo.back()
        } else {
            self.undo.back()
        };
        if pending.is_some_and(|edit| {
            edit.before
                .keys()
                .chain(edit.after.keys())
                .any(|id| self.tabs.get(id).is_some_and(|tab| tab.locked))
        }) {
            return Err(bad(
                "unlock the playlist before undoing or redoing its edits",
            ));
        }
        if pending.is_some_and(|edit| edit.relocates_media)
            && (self.playhead.status != PlaybackStatus::Stopped || self.playing.is_some())
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "stop playback before undoing or redoing relocation",
            ));
        }
        if !redo
            && pending.is_some_and(|edit| {
                edit.created_active.is_some()
                    && (self.tabs.len() <= edit.after.len()
                        || self.playhead.entry.is_some_and(|id| {
                            self.entry(id)
                                .is_some_and(|(tab, _)| edit.after.contains_key(&tab))
                        }))
            })
        {
            return Err(bad(
                "stop playback or keep another playlist before undoing this import",
            ));
        }
        if redo
            && pending.is_some_and(|edit| {
                edit.created_active.is_some()
                    && self.tabs.len().saturating_add(edit.after.len()) > session::MAX_SESSION_TABS
            })
        {
            return Err(bad("redo would exceed the session playlist limit"));
        }
        let transaction = if redo {
            self.redo.pop_back()
        } else {
            self.undo.pop_back()
        };
        let Some(mut transaction) = transaction else {
            return Ok(());
        };
        self.note_view_intent();
        self.invalidate_boundary();
        if let Some(previous_active) = transaction.created_active {
            if redo {
                for (&id, saved) in &mut transaction.after {
                    saved.data.revision = saved.data.revision.wrapping_add(1);
                    self.tabs.insert(id, saved.clone());
                }
                self.undo.push_back(transaction);
            } else {
                for id in transaction.after.keys() {
                    self.tabs.remove(id);
                }
                if !self.tabs.contains_key(&self.active) {
                    self.active = if self.tabs.contains_key(&previous_active) {
                        previous_active
                    } else {
                        *self
                            .tabs
                            .keys()
                            .next()
                            .ok_or_else(|| bad("no remaining playlist"))?
                    };
                }
                self.redo.push_back(transaction);
            }
            self.order_dirty = true;
            return Ok(());
        }
        let changes = if redo {
            &transaction.after
        } else {
            &transaction.before
        };
        for (id, saved) in changes {
            if let Some(current) = self.tabs.get_mut(id) {
                let mut origin = current.origin.take();
                // A relocation can change the file behind an occurrence ID.
                // Restore the archived metadata dirty bit only if the archived
                // row snapshot was compared with the very same export.
                if let Some((live, archived)) =
                    origin
                        .as_mut()
                        .zip(saved.origin.as_ref())
                        .filter(|(live, archived)| {
                            transaction.relocates_media
                                && Arc::ptr_eq(&live.binding, &archived.binding)
                        })
                {
                    live.tags_dirty = archived.tags_dirty;
                }
                let revision = current.data.revision;
                let viewport = current.viewport;
                let duplicate_filter = current.duplicate_filter;
                let playback_modes = current.playback_modes;
                *current = saved.clone();
                current.playback_modes = playback_modes;
                current.locked = false;
                current.duplicate_filter = duplicate_filter;
                current.origin = origin;
                current.viewport = viewport;
                current.data.revision = revision.wrapping_add(1);
            }
        }
        if redo {
            self.undo.push_back(transaction);
        } else {
            self.redo.push_back(transaction);
        }
        self.order_dirty = true;
        Ok(())
    }

    fn insert(
        &mut self,
        tab: PlaylistId,
        at: Option<EntryId>,
        tracks: Vec<Track>,
        replace: bool,
    ) -> io::Result<()> {
        let saved = self.editable(tab)?.clone();
        let mut inserted = self.new_entries(tracks)?;
        let value = self
            .tabs
            .get_mut(&tab)
            .ok_or_else(|| bad("unknown playlist"))?;
        let mut entries = if replace {
            Vec::new()
        } else {
            value.data.entries.to_vec()
        };
        if value.duplicate_filter {
            let mut known: std::collections::HashSet<_> =
                entries.iter().map(|e| e.track.key.clone()).collect();
            inserted.retain(|entry| known.insert(entry.track.key.clone()));
        }
        let at = at
            .and_then(|id| entries.iter().position(|e| e.id == id))
            .unwrap_or(entries.len());
        let manual_at = entries
            .get(at)
            .and_then(|anchor| value.manual.iter().position(|id| *id == anchor.id))
            .unwrap_or(value.manual.len());
        if replace {
            value.manual.clear();
        }
        value.manual.splice(
            manual_at.min(value.manual.len())..manual_at.min(value.manual.len()),
            inserted.iter().map(|e| e.id),
        );
        value.sort(&mut inserted);
        if value.sort.is_some() && !replace {
            value.sort(&mut entries);
            entries.extend(inserted);
            value.sort(&mut entries);
        } else {
            entries.splice(at..at, inserted);
        }
        value.replace(entries);
        self.remember([(tab, saved)]);
        Ok(())
    }

    fn clear_playlist(&mut self, tab: PlaylistId, revision: u64) -> io::Result<bool> {
        if self.active != tab {
            return Err(bad("active playlist changed; review before clearing"));
        }
        let value = self.editable(tab)?;
        if value.data.revision != revision {
            return Err(bad("playlist changed; review before clearing"));
        }
        if value.data.entries.is_empty() {
            return Ok(false);
        }
        // Keep Replace's queue and playback semantics: removed occurrences
        // are skipped by navigation, not destroyed outside this undo edit.
        self.insert(tab, None, Vec::new(), true)?;
        Ok(true)
    }

    fn edit_playlist_selection(
        &mut self,
        tab: PlaylistId,
        revision: u64,
        marked: Vec<EntryId>,
        disposition: PlaylistSelectionDisposition,
    ) -> io::Result<bool> {
        if self.active != tab {
            return Err(bad("active playlist changed; review the marked rows again"));
        }
        let value = self.editable(tab)?;
        if value.data.revision != revision {
            return Err(bad("playlist changed; review the marked rows again"));
        }
        if marked.is_empty() {
            return Err(bad("mark one or more playlist rows first"));
        }
        if marked.len() > MAX_PLAYLIST_SELECTION_MARKS {
            return Err(bad("too many marked playlist rows"));
        }
        let size = value.data.entries.len();
        if marked.len() > size {
            return Err(bad("a marked row no longer belongs to this playlist"));
        }
        let count = marked.len();
        let marked: HashSet<_> = marked.into_iter().collect();
        if marked.len() != count {
            return Err(bad("marked playlist rows must be distinct"));
        }

        let keep_marked = disposition == PlaylistSelectionDisposition::KeepMarked;
        let capacity = if keep_marked { count } else { size - count };
        let mut retained = Vec::with_capacity(capacity);
        let mut found = 0;
        for row in value.data.entries.iter() {
            let is_marked = marked.contains(&row.id);
            found += usize::from(is_marked);
            if is_marked == keep_marked {
                retained.push(row.clone());
            }
        }
        if found != count {
            return Err(bad("a marked row no longer belongs to this playlist"));
        }
        if retained.len() == size {
            return Ok(false);
        }

        let before = value.clone();
        let target = self
            .tabs
            .get_mut(&tab)
            .ok_or_else(|| bad("unknown playlist"))?;
        target
            .manual
            .retain(|entry| marked.contains(entry) == keep_marked);
        target.replace(retained);
        self.remember([(tab, before)]);
        Ok(true)
    }

    fn sort_playlist(&mut self, id: PlaylistId, sort: &PlaylistSort) -> io::Result<bool> {
        let old = self.editable(id)?.clone();
        if old.sort.is_some() && *sort != PlaylistSort::OriginalOrder {
            return Err(bad("disable automatic sorting before sorting once"));
        }
        let rows: Vec<_> = match sort {
            PlaylistSort::TitleFormat {
                expression,
                direction,
            } => {
                if expression.trim().is_empty() {
                    return Err(bad("empty playlist sort expression"));
                }
                let expression = crate::tf::Program::compile(expression)?;
                let include_statistics = expression.uses_statistics();
                let mut rows: Vec<_> = old
                    .data
                    .entries
                    .iter()
                    .enumerate()
                    .map(|(index, row)| {
                        let text = expression.render_sort_key(&crate::tf::Context {
                            track: Some(&row.track),
                            statistics: include_statistics
                                .then(|| self.statistics_for(&row.track.key)),
                            playlist: Some(&old.data.title),
                            list_index: Some(index + 1),
                            list_total: Some(old.data.entries.len()),
                            suppress_dynamic: true,
                            ..Default::default()
                        })?;
                        Ok((
                            SortKey {
                                parts: sort_parts(&text),
                                ascending: *direction == SortDirection::Ascending,
                            },
                            row.clone(),
                        ))
                    })
                    .collect::<io::Result<_>>()?;
                rows.sort_by(|(a, _), (b, _)| a.cmp(b));
                rows.into_iter().map(|(_, row)| row).collect()
            }
            PlaylistSort::Date => {
                let mut rows = old
                    .data
                    .entries
                    .iter()
                    .map(|row| Ok((DateSortKey::for_track(&row.track)?, row.clone())))
                    .collect::<io::Result<Vec<_>>>()?;
                rows.sort_by(|(a, _), (b, _)| a.cmp(b));
                rows.into_iter().map(|(_, row)| row).collect()
            }
            PlaylistSort::DateAdded(direction) => {
                let mut rows = old.data.entries.to_vec();
                rows.sort_by_cached_key(|row| {
                    date_order(
                        self.statistics_for(&row.track.key).added_unix_secs,
                        *direction,
                    )
                });
                rows
            }
            PlaylistSort::Random => {
                let mut rows = old.data.entries.to_vec();
                for i in (1..rows.len()).rev() {
                    let selected = random_below(&mut self.random_sort, i + 1);
                    rows.swap(i, selected);
                }
                rows
            }
            PlaylistSort::OriginalOrder => {
                let order: BTreeMap<_, _> = old
                    .manual
                    .iter()
                    .enumerate()
                    .map(|(i, id)| (*id, i))
                    .collect();
                let mut rows = old.data.entries.to_vec();
                rows.sort_by_cached_key(|row| order.get(&row.id).copied().unwrap_or(usize::MAX));
                rows
            }
        };
        if old.sort.is_none()
            && old
                .data
                .entries
                .iter()
                .zip(&rows)
                .all(|(old, new)| old.id == new.id)
        {
            return Ok(false);
        }

        let tab = self
            .tabs
            .get_mut(&id)
            .ok_or_else(|| bad("unknown playlist"))?;
        tab.sort = None;
        tab.replace(rows);
        self.remember([(id, old)]);
        Ok(true)
    }

    fn move_entries(
        &mut self,
        src: PlaylistId,
        dst: PlaylistId,
        ids: Vec<EntryId>,
        before: Option<EntryId>,
    ) -> io::Result<()> {
        let old_src = self.editable(src)?.clone();
        let old_dst = self.editable(dst)?.clone();
        let requested: BTreeSet<_> = ids.into_iter().collect();
        if requested
            .iter()
            .any(|id| !old_src.data.entries.iter().any(|e| e.id == *id))
        {
            return Err(bad("unknown source entry"));
        }
        if src == dst && before.is_some_and(|id| requested.contains(&id)) {
            return Ok(());
        }
        let (moved, mut retained): (Vec<_>, Vec<_>) = old_src
            .data
            .entries
            .iter()
            .cloned()
            .partition(|e| requested.contains(&e.id));
        if moved.is_empty() {
            return Ok(());
        }
        let mut dest = if src == dst {
            std::mem::take(&mut retained)
        } else {
            old_dst.data.entries.to_vec()
        };
        let at = before
            .and_then(|id| dest.iter().position(|e| e.id == id))
            .unwrap_or(dest.len());
        let moved_ids: Vec<_> = moved.iter().map(|row| row.id).collect();
        dest.splice(at..at, moved);
        if src != dst {
            let from = self
                .tabs
                .get_mut(&src)
                .ok_or_else(|| bad("unknown source playlist"))?;
            from.manual.retain(|id| !requested.contains(id));
            from.replace(retained);
        }
        let to = self
            .tabs
            .get_mut(&dst)
            .ok_or_else(|| bad("unknown destination playlist"))?;
        // Apply the drag to the saved baseline by identity too, without
        // folding unrelated rows' temporary display order into that baseline.
        to.manual.retain(|id| !requested.contains(id));
        let manual_at = before
            .and_then(|anchor| to.manual.iter().position(|id| *id == anchor))
            .unwrap_or(to.manual.len());
        to.manual.splice(manual_at..manual_at, moved_ids);
        if src != dst {
            to.sort(&mut dest);
        }
        to.replace(dest);
        if src == dst {
            self.remember([(src, old_src)]);
        } else {
            self.remember([(src, old_src), (dst, old_dst)]);
        }
        Ok(())
    }

    fn start_entry(&mut self, tab: PlaylistId, entry: Entry) -> u64 {
        self.failed.clear();
        self.failed_http_attempts = 0;
        self.resume = None;
        self.clear_queue_continuation();
        self.from_queue = false;
        self.active = tab;
        self.select_playlist_modes(tab);
        self.play(entry, true);
        self.playhead.epoch
    }

    fn play(&mut self, entry: Entry, note: bool) {
        self.stopped_at = None;
        self.restart_after_stop = false;
        self.prepared_after_stop = None;
        self.playback_controls.repeat_ab = None;
        self.terminal_retry = None;
        self.restoring_saved = false;
        self.latest_seek = None;
        self.playhead.epoch = self.playhead.epoch.wrapping_add(1);
        self.playhead.entry = Some(entry.id);
        self.playhead.source_format = None;
        self.playhead.source_codec = None;
        self.playhead.source_file_kbps = None;
        self.playhead.wire_format = None;
        self.signal_path = None;
        self.signal_path_failure = None;
        let saved = self.resume.take().filter(|saved| saved.entry == entry.id);
        let source_rate = entry.track.sample_rate.unwrap_or(0);
        let rate = saved
            .map(|saved| saved.rate_hz)
            .filter(|rate| *rate != 0)
            .unwrap_or(source_rate);
        self.playhead.rate_hz = rate;
        let length = saved.and_then(|saved| saved.length_frames).or_else(|| {
            (rate == source_rate)
                .then(|| entry.track.key.range.len())
                .flatten()
        });
        self.playhead.length_frames = length;
        self.playhead.position_frames = saved.map_or(0, |saved| {
            length.map_or(saved.position_frames, |len| saved.position_frames.min(len))
        });
        self.playhead.seekable = false;
        self.playhead.status = PlaybackStatus::Buffering;
        self.paused_pending = false;
        self.statistics.begin(&entry.track);
        self.playing = Some(entry);
        self.started_follow = None;
        // A saved position is restoration, not a new playlist interaction.
        // History replay can still follow even if it does not add a log row.
        self.follow_pending_from = saved.is_none().then_some(self.playhead.position_frames);
        self.history_from = note.then_some(self.playhead.position_frames);
        if note {
            self.history_cursor = None;
        }
    }

    fn note_playback(&mut self) {
        if self.history_from.take().is_none() {
            return;
        }
        let Some(entry) = self.playing.clone() else {
            return;
        };
        self.recent.push_back(HistoryEntry {
            entry,
            timestamp: std::time::SystemTime::now(),
        });
        if self.recent.len() > LOG_LIMIT {
            self.recent.pop_front();
        }
        self.history_cursor = Some(self.recent.len() - 1);
    }

    fn stop(&mut self) {
        self.playback_controls.repeat_ab = None;
        self.follow_pending_from = None;
        self.started_follow = None;
        self.history_from = None;
        self.terminal_retry = None;
        self.restoring_saved = false;
        self.latest_seek = None;
        self.playhead.epoch = self.playhead.epoch.wrapping_add(1);
        self.playhead.status = PlaybackStatus::Stopped;
        self.playhead.position_frames = 0;
        self.playhead.seekable = false;
        self.playhead.entry = None;
        self.playhead.source_format = None;
        self.playhead.source_codec = None;
        self.playhead.source_file_kbps = None;
        self.playhead.wire_format = None;
        self.signal_path = None;
        self.signal_path_failure = None;
        self.playing = None;
        self.paused_pending = false;
    }

    fn group(&self, track: &Track, mode: ShuffleMode) -> String {
        let path = Path::new(&track.key.uri);
        let dir = path.parent().and_then(Path::to_str).unwrap_or("");
        if mode == ShuffleMode::Folders {
            return dir.to_owned();
        }
        let tag = |name: &str| {
            track
                .tags
                .get(name)
                .and_then(|v| v.first())
                .map_or("", String::as_str)
        };
        let album = tag("album");
        let artist = tag("album artist");
        if album.is_empty() {
            format!("{dir}\0{}", track.key.uri)
        } else {
            format!("{dir}\0{artist}\0{album}")
        }
    }

    fn shuffle_indices(&mut self, count: usize) -> Vec<usize> {
        let mut order: Vec<_> = (0..count).collect();
        for idx in (1..count).rev() {
            self.random ^= self.random << 13;
            self.random ^= self.random >> 7;
            self.random ^= self.random << 17;
            order.swap(idx, (self.random % (idx as u64 + 1)) as usize);
        }
        order
    }

    fn refresh_order(&mut self, current: Option<EntryId>) {
        let playing_tab = current
            .and_then(|id| self.entry(id))
            .map_or(self.active, |(tab, _)| tab);
        let scope =
            (!self.all_tabs && self.shuffle != ShuffleMode::AllPlaylists).then_some(playing_tab);
        if self.order_scope != scope {
            self.order.clear();
            self.order_scope = scope;
        }
        if !self.order_dirty && !self.order.is_empty() {
            return;
        }
        self.order_dirty = false;
        let entries: Vec<_> = self
            .tabs
            .iter()
            .filter(|(id, _)| scope.is_none_or(|tab| tab == **id))
            .flat_map(|(_, tab)| tab.data.entries.iter().cloned())
            .collect();
        match self.shuffle {
            ShuffleMode::None => self.order = entries.into_iter().map(|e| e.id).collect(),
            ShuffleMode::Tracks | ShuffleMode::AllPlaylists => {
                let mut missing: HashSet<_> = entries.iter().map(|entry| entry.id).collect();
                self.order.retain(|id| missing.remove(id));
                let missing: Vec<_> = entries
                    .iter()
                    .filter(|entry| missing.contains(&entry.id))
                    .collect();
                let shuffled = self.shuffle_indices(missing.len());
                self.order
                    .extend(shuffled.into_iter().map(|i| missing[i].id));
            }
            // RandomTracks uses a fresh draw instead of a permutation.
            ShuffleMode::RandomTracks => self.order.clear(),
            mode @ (ShuffleMode::Albums | ShuffleMode::Folders) => {
                let mut groups = Vec::<Vec<EntryId>>::new();
                let mut indices = BTreeMap::new();
                let mut membership = HashMap::new();
                for entry in &entries {
                    let group = self.group(&entry.track, mode);
                    let index = *indices.entry(group).or_insert_with(|| {
                        groups.push(Vec::new());
                        groups.len() - 1
                    });
                    groups[index].push(entry.id);
                    membership.insert(entry.id, index);
                }
                let mut represented = HashSet::new();
                let mut order: Vec<_> = self
                    .order
                    .iter()
                    .filter_map(|id| membership.get(id).copied())
                    .filter(|index| represented.insert(*index))
                    .collect();
                let unrepresented: Vec<_> = (0..groups.len())
                    .filter(|index| !represented.contains(index))
                    .collect();
                order.extend(
                    self.shuffle_indices(unrepresented.len())
                        .into_iter()
                        .map(|i| unrepresented[i]),
                );
                // Starting the first cycle in the middle of a permutation
                // must not silently skip all albums before the current one.
                if self.order.is_empty() {
                    if let Some(position) = current
                        .and_then(|id| membership.get(&id))
                        .and_then(|group| order.iter().position(|index| index == group))
                    {
                        order.rotate_left(position);
                    }
                }
                self.order = order
                    .into_iter()
                    .flat_map(|index| groups[index].iter().copied())
                    .collect();
            }
        }
    }

    fn navigate_ordered(&mut self, direction: AlbumDirection, by_album: bool) -> bool {
        let current = self.playhead.entry.or(self.stopped_at);
        self.failed.clear();
        self.refresh_order(current);
        // RandomTracks has no cycle. Shuffle distinct albums for an explicit
        // album skip; ordinary Random Previous keeps drawing individual rows.
        let order = if self.shuffle == ShuffleMode::RandomTracks {
            let tab = current
                .and_then(|id| self.entry(id))
                .map_or(self.active, |(tab, _)| tab);
            let ids: Vec<_> = self.random_candidates(tab, None).collect();
            self.shuffle_indices(ids.len())
                .into_iter()
                .map(|i| ids[i])
                .collect()
        } else {
            self.order.clone()
        };
        let entries: HashMap<_, _> = self
            .tabs
            .values()
            .flat_map(|tab| {
                tab.data
                    .entries
                    .iter()
                    .map(move |entry| (entry.id, (tab.data.id, entry)))
            })
            .collect();
        let position = current.and_then(|id| order.iter().position(|entry| *entry == id));
        let mut next = match (position, direction) {
            (Some(i), AlbumDirection::Next) => (i + 1) % order.len(),
            (Some(i), AlbumDirection::Previous) => (i + order.len() - 1) % order.len(),
            (None, AlbumDirection::Next) => 0,
            (None, AlbumDirection::Previous) => order.len().saturating_sub(1),
        };
        if order.is_empty() {
            return false;
        }
        if by_album {
            let group = |index| {
                entries
                    .get(&order[index])
                    .map(|(_, entry)| self.group(&entry.track, ShuffleMode::Albums))
            };
            let old = position.and_then(group);
            let step = |i| match direction {
                AlbumDirection::Next => (i + 1) % order.len(),
                AlbumDirection::Previous => (i + order.len() - 1) % order.len(),
            };
            // A track-permutation may have noncontiguous rows for one album.
            // Its first (playlist-order) occurrence is the target.
            for _ in 0..order.len() {
                let candidate = group(next);
                if candidate.is_some() && candidate != old {
                    let tab = entries[&order[next]].0;
                    let first = self.tabs[&tab]
                        .data
                        .entries
                        .iter()
                        .find(|entry| {
                            candidate.as_ref().is_some_and(|album| {
                                self.group(&entry.track, ShuffleMode::Albums) == *album
                            })
                        })
                        .cloned();
                    if let Some(entry) = first {
                        self.from_queue = false;
                        self.clear_queue_continuation();
                        self.resume = None;
                        self.play(entry, true);
                        return true;
                    }
                }
                next = step(next);
            }
            return false;
        }
        let Some((_, entry)) = entries.get(&order[next]) else {
            return false;
        };
        let entry = (*entry).clone();
        self.from_queue = false;
        self.clear_queue_continuation();
        self.resume = None;
        self.play(entry, true);
        true
    }

    fn first_in_play_order(&self, mut matches: impl FnMut(&Entry) -> bool) -> Option<EntryId> {
        let (&first, remaining) = self.order.split_first()?;
        // A repeat of the first album normally ends here. Otherwise find the
        // eligible live rows once; only the playback order chooses the winner.
        if self.entry(first).is_some_and(|(_, entry)| matches(&entry)) {
            return Some(first);
        }
        if remaining.is_empty() {
            return None;
        }
        let eligible: HashSet<_> = self
            .tabs
            .values()
            .flat_map(|tab| tab.data.entries.iter())
            .filter(|entry| entry.id != first && matches(entry))
            .map(|entry| entry.id)
            .collect();
        remaining.iter().copied().find(|id| eligible.contains(id))
    }

    fn random_candidates<'a>(
        &'a self,
        playing_tab: PlaylistId,
        album: Option<&'a str>,
    ) -> impl Iterator<Item = EntryId> + 'a {
        self.tabs
            .iter()
            .filter(move |(id, _)| {
                self.all_tabs || self.shuffle == ShuffleMode::AllPlaylists || **id == playing_tab
            })
            .flat_map(|(_, tab)| tab.data.entries.iter())
            .filter(move |row| {
                !self.failed.contains(&row.id)
                    && album
                        .is_none_or(|group| self.group(&row.track, ShuffleMode::Albums) == group)
            })
            .map(|row| row.id)
    }

    fn random_track(&mut self, current: Option<EntryId>, album: Option<&str>) -> Option<EntryId> {
        self.random_track_in_scope(current, current, album)
    }

    fn random_track_in_scope(
        &mut self,
        scope_entry: Option<EntryId>,
        current: Option<EntryId>,
        album: Option<&str>,
    ) -> Option<EntryId> {
        let playing_tab = scope_entry
            .and_then(|id| self.entry(id))
            .map_or(self.active, |(tab, _)| tab);
        let alternatives = self
            .random_candidates(playing_tab, album)
            .filter(|id| Some(*id) != current)
            .count();
        if alternatives == 0 {
            // One eligible row may replay. Do not resurrect stale or failed IDs.
            return self.random_candidates(playing_tab, album).next();
        }
        let draw = random_below(&mut self.random_tracks, alternatives);
        self.random_candidates(playing_tab, album)
            .filter(|id| Some(*id) != current)
            .nth(draw)
    }

    fn successor(&mut self, current: Option<EntryId>, natural_end: bool) -> Option<EntryId> {
        if self.shuffle == ShuffleMode::RandomTracks {
            if natural_end && self.loop_mode == LoopMode::Track {
                return current;
            }
            let album = (natural_end && self.loop_mode == LoopMode::Album)
                .then(|| current.and_then(|id| self.entry(id)))
                .flatten()
                .map(|(_, row)| self.group(&row.track, ShuffleMode::Albums));
            return self.random_track(current, album.as_deref());
        }
        self.refresh_order(current);
        let pos = current.and_then(|id| self.order.iter().position(|x| *x == id));
        if natural_end && self.loop_mode == LoopMode::Track {
            return current;
        }
        let next = match pos {
            Some(i) => self.order.get(i + 1).copied(),
            None => self.order.first().copied(),
        };
        if natural_end && self.loop_mode == LoopMode::Album {
            if let Some((_, track)) = current.and_then(|id| self.entry(id)) {
                let group = self.group(&track.track, ShuffleMode::Albums);
                if next
                    .and_then(|id| self.entry(id))
                    .is_none_or(|(_, next)| group != self.group(&next.track, ShuffleMode::Albums))
                {
                    return self.first_in_play_order(|row| {
                        group == self.group(&row.track, ShuffleMode::Albums)
                    });
                }
            }
        }
        if next.is_none()
            && self.shuffle == ShuffleMode::Albums
            && self.loop_mode == LoopMode::Playlist
        {
            let tail_album = current
                .and_then(|id| self.entry(id))
                .map(|(_, row)| self.group(&row.track, ShuffleMode::Albums));
            self.order.clear();
            self.refresh_order(current);
            if let Some(first_other) = self.first_in_play_order(|entry| {
                tail_album
                    .as_ref()
                    .is_none_or(|album| self.group(&entry.track, ShuffleMode::Albums) != *album)
            }) {
                if let Some(index) = self.order.iter().position(|id| *id == first_other) {
                    self.order.rotate_left(index);
                }
            }
        }
        next.or_else(|| {
            (self.loop_mode == LoopMode::Playlist)
                .then(|| self.order.first().copied())
                .flatten()
        })
    }

    fn finish_current(&mut self) {
        let epoch = self.playhead.epoch;
        // A short, bounded segment can finish between two position reports.
        // Gapless CUE can report that completion before a separate ready event.
        if !self.restoring_saved
            && matches!(
                self.playhead.status,
                PlaybackStatus::Playing | PlaybackStatus::Buffering
            )
            && self
                .history_from
                .zip(self.playhead.length_frames)
                .is_some_and(|(from, end)| end > from)
        {
            self.note_playback();
        }
        if self
            .playhead
            .length_frames
            .is_some_and(|end| self.wrap_repeat_at(epoch, self.seek_generation(), end))
        {
            self.changed();
            return;
        }
        if let Some(end) = self.playhead.length_frames {
            self.record_listen_progress(self.playhead.position_frames, end);
        }
        self.notify(Event::Ended { epoch });
        if let Some(action) = self
            .sleep_timer
            .as_mut()
            .and_then(SleepTimer::track_finished)
        {
            self.sleep_timer = None;
            if action == SleepTimerAction::Pause {
                self.advance(true);
            }
            self.sleep_now(action);
        } else {
            self.advance(true);
        }
        self.changed();
    }

    fn clear_queue_continuation(&mut self) {
        self.queue_return = None;
        self.queue_continuation = None;
    }

    fn remember_queue_continuation(
        &mut self,
        interrupted: Option<EntryId>,
        first: Option<EntryId>,
    ) {
        self.queue_return = first;
        self.queue_continuation = None;
        // Use the already resolved order of the interrupted ordinary
        // playlist; do not infer a successor from a queued item's own tab
        // or replace the distinct shuffle/Random Tracks contracts.
        if self.shuffle != ShuffleMode::None || self.all_tabs {
            return;
        }
        let Some((tab, _)) = interrupted.and_then(|id| self.entry(id)) else {
            return;
        };
        let mut successors = Vec::new();
        if let Some(start) = first.and_then(|id| self.order.iter().position(|held| *held == id)) {
            let wrap = if self.loop_mode == LoopMode::Playlist {
                start
            } else {
                0
            };
            if successors
                .try_reserve_exact(self.order.len() - start - 1 + wrap)
                .is_ok()
            {
                successors.extend_from_slice(&self.order[start + 1..]);
                successors.extend_from_slice(&self.order[..wrap]);
            }
        }
        self.queue_continuation = Some(QueuedContinuation {
            tab,
            repeat: self.loop_mode,
            successors,
        });
    }

    fn ordinary_queue_scope(&self) -> Option<&QueuedContinuation> {
        self.queue_continuation.as_ref().filter(|scope| {
            self.shuffle == ShuffleMode::None && !self.all_tabs && scope.repeat == self.loop_mode
        })
    }

    fn original_queue_successor(&self) -> Option<EntryId> {
        let first = self.queue_return.filter(|id| !self.failed.contains(id));
        let Some(scope) = self.ordinary_queue_scope() else {
            return first.filter(|id| self.entry(*id).is_some());
        };
        let rows = &self.tabs.get(&scope.tab)?.data.entries;
        if let Some(first) = first.filter(|id| rows.iter().any(|row| row.id == *id)) {
            return Some(first);
        }
        let mut remaining: HashSet<_> = scope
            .successors
            .iter()
            .copied()
            .filter(|id| !self.failed.contains(id))
            .collect();
        if remaining.is_empty() {
            return None;
        }
        let matching: HashSet<_> = rows
            .iter()
            .filter_map(|row| remaining.remove(&row.id).then_some(row.id))
            .collect();
        scope
            .successors
            .iter()
            .find(|&&id| matching.contains(&id))
            .copied()
    }

    fn advance(&mut self, natural_end: bool) {
        self.restart_after_stop = false;
        let prepared = self
            .prepared_after_stop
            .take()
            .filter(|id| self.entry(*id).is_some());
        let stopped_at = self.stopped_at.take();
        let retry = self.terminal_retry.take();
        let current = self.playhead.entry.or(stopped_at).or(retry);

        // Deleted queue rows should not keep Stop After Queue armed past its last track.
        self.discard_unavailable_queue_prefix();
        let queued = self.queue.front().copied();
        let successor = if self.from_queue {
            if queued.is_some() {
                None
            } else if self.shuffle == ShuffleMode::RandomTracks {
                // Keep the originating playlist but draw at queue exhaustion,
                // excluding the actually played last queued occurrence.
                self.random_track_in_scope(self.queue_return.or(current), current, None)
            } else {
                self.original_queue_successor()
            }
        } else {
            prepared
                .or_else(|| self.cursor_successor(current, natural_end))
                .or_else(|| self.successor(current, natural_end))
        };
        let stop = natural_end
            && match self.stop_after {
                StopAfter::Off => false,
                StopAfter::Track => true,
                StopAfter::Entry(id) => current == Some(id),
                StopAfter::Queue => self.from_queue && queued.is_none(),
                StopAfter::Album => self
                    .playing
                    .as_ref()
                    .zip(queued.or(successor).and_then(|id| self.entry(id)))
                    .is_none_or(|(old, (_, new))| {
                        self.group(&old.track, ShuffleMode::Albums)
                            != self.group(&new.track, ShuffleMode::Albums)
                    }),
            };
        if stop {
            let next = queued.or_else(|| {
                if self.from_queue {
                    if self.shuffle == ShuffleMode::RandomTracks {
                        self.queue_return
                    } else {
                        self.original_queue_successor()
                    }
                } else {
                    self.cursor_successor(current, false)
                        .or_else(|| self.successor(current, false))
                }
            });
            self.restart_after_stop =
                self.stop_after == StopAfter::Track && !self.playback_controls.stop_after_advance;
            if !self.restart_after_stop {
                if let Some((tab, entry)) = next.and_then(|id| self.entry(id)) {
                    if let Some(value) = self.tabs.get_mut(&tab) {
                        value.data.selected = Arc::from([entry.id]);
                    }
                    if self.stop_after == StopAfter::Track {
                        self.active = tab;
                        self.prepared_after_stop = if queued.is_none() && !self.from_queue {
                            next
                        } else {
                            None
                        };
                    }
                }
            }
            // Keep the interrupted track and queue context. Play/Next must
            // advance from that boundary instead of restarting at the active tab.
            self.stopped_at = current;
            if self.stop_after_policy.resets(self.stop_after) {
                self.stop_after = StopAfter::Off;
            }
            self.stop();
            return;
        }
        if let Some((_, entry)) = self.queue.pop_front().and_then(|id| self.entry(id)) {
            if !self.from_queue {
                let first = if natural_end {
                    self.successor(current, false)
                } else {
                    successor
                };
                self.remember_queue_continuation(current, first);
            }
            self.from_queue = true;
            self.play(entry, true);
            return;
        }
        self.from_queue = false;
        self.clear_queue_continuation();
        if let Some((_, entry)) = successor.and_then(|id| self.entry(id)) {
            self.play(entry, true);
        } else {
            self.stop();
        }
    }

    fn skip_failed(&mut self, current: EntryId) {
        self.failed.insert(current);
        let queued = self.with_live_queue(|queue| {
            queue
                .indices
                .iter()
                .zip(queue.entries.iter())
                .find(|(_, id)| !self.failed.contains(*id))
                .map(|(&raw, &entry)| (raw, entry))
        });
        if let Some((raw, (_, entry))) =
            queued.and_then(|(raw, id)| self.entry(id).map(|row| (raw, row)))
        {
            self.queue.drain(..=raw);
            if !self.from_queue {
                let first = self.successor(Some(current), false);
                self.remember_queue_continuation(Some(current), first);
            }
            self.from_queue = true;
            self.play(entry, true);
            return;
        }
        self.queue.clear();
        if self.from_queue {
            let next = self.original_queue_successor();
            let had_ordinary_scope = self.ordinary_queue_scope().is_some();
            self.from_queue = false;
            self.clear_queue_continuation();
            if let Some((_, entry)) = next.and_then(|id| self.entry(id)) {
                self.play(entry, true);
                return;
            }
            if had_ordinary_scope {
                self.stop();
                return;
            }
        }
        if self.shuffle == ShuffleMode::RandomTracks {
            if let Some((_, entry)) = self
                .random_track(Some(current), None)
                .and_then(|id| self.entry(id))
            {
                self.play(entry, true);
            } else {
                self.stop();
            }
            return;
        }
        self.refresh_order(Some(current));
        let first = self
            .order
            .iter()
            .position(|id| *id == current)
            .map_or(0, |index| index + 1);
        let end = if self.loop_mode == LoopMode::Playlist {
            first
        } else {
            0
        };
        let next = self.order[first..]
            .iter()
            .chain(self.order[..end].iter())
            .find(|id| !self.failed.contains(id))
            .and_then(|id| self.entry(*id));
        if let Some((_, entry)) = next {
            self.play(entry, true);
        } else {
            self.stop();
        }
    }

    fn apply(&mut self, command: Command) -> io::Result<bool> {
        if matches!(
            command,
            Command::SetLoop(_)
                | Command::SetShuffle(_)
                | Command::EditPlaybackQueue { .. }
                | Command::SetStopAfter(_)
                | Command::SetStopAfterAdvance(_)
                | Command::SetPlaybackFollowsCursor(_)
                | Command::SetRepeatA { .. }
                | Command::SetRepeatB { .. }
                | Command::ClearRepeatAB { .. }
                | Command::StartSleepTimer(_)
                | Command::CancelSleepTimer
        ) {
            self.invalidate_boundary();
        }

        if matches!(
            command,
            Command::Play
                | Command::Toggle
                | Command::Pause
                | Command::Stop
                | Command::Next
                | Command::Prev
                | Command::Seek { .. }
        ) {
            self.transport_revision = self.transport_revision.wrapping_add(1);
            self.failed_http_attempts = 0;
        }
        if matches!(
            command,
            Command::Play | Command::Stop | Command::Next | Command::Prev
        ) {
            self.failed.clear();
        }
        match command {
            Command::Play | Command::Toggle => match self.playhead.status {
                PlaybackStatus::Playing | PlaybackStatus::Buffering
                    if command == Command::Toggle =>
                {
                    self.paused_pending = self.playhead.status == PlaybackStatus::Buffering;
                    self.playhead.status = PlaybackStatus::Paused;
                }
                PlaybackStatus::Paused => {
                    self.playhead.status = if self.paused_pending {
                        PlaybackStatus::Buffering
                    } else {
                        PlaybackStatus::Playing
                    }
                }
                PlaybackStatus::Stopped => {
                    if let Some((_, entry)) = self
                        .restart_after_stop
                        .then_some(self.stopped_at)
                        .flatten()
                        .and_then(|id| self.entry(id))
                    {
                        self.play(entry, true);
                    } else if let Some(id) = self.terminal_retry.take() {
                        if let Some((_, entry)) = self.entry(id) {
                            self.play(entry, true);
                        }
                    } else if let Some((_, entry)) =
                        self.resume.and_then(|saved| self.entry(saved.entry))
                    {
                        self.discard_unavailable_queue_prefix();
                        if self.queue.front().copied() == Some(entry.id) {
                            self.queue.pop_front();
                        }
                        self.play(entry, true);
                    } else {
                        self.advance(false);
                    }
                }
                _ => {}
            },
            Command::PlayEntry(id) => {
                let Some((tab, entry)) = self.entry(id) else {
                    self.failed.clear();
                    return Err(bad("unknown entry"));
                };
                self.start_entry(tab, entry);
            }
            Command::PlayHistoryEntry { entry, key } => {
                if !self
                    .recent
                    .iter()
                    .any(|row| row.entry.id == entry && row.entry.track.key == key)
                {
                    return Err(bad("played track no longer has this playlist entry"));
                }
                let (tab, target) = self
                    .entry_matching(entry, &key)
                    .ok_or_else(|| bad("played track no longer has this playlist entry"))?;
                self.start_entry(tab, target);
            }
            Command::PlayHistoryTrack { key } => {
                let live = self
                    .tabs
                    .get(&self.active)
                    .and_then(|tab| {
                        tab.data
                            .entries
                            .iter()
                            .find(|entry| entry.track.key == key)
                            .map(|entry| (self.active, entry.clone()))
                    })
                    .or_else(|| {
                        self.tabs.iter().find_map(|(&tab_id, tab)| {
                            tab.data
                                .entries
                                .iter()
                                .find(|entry| entry.track.key == key)
                                .map(|entry| (tab_id, entry.clone()))
                        })
                    });
                if let Some((tab, target)) = live {
                    self.start_entry(tab, target);
                } else {
                    let recorded = self
                        .recent
                        .iter()
                        .rev()
                        .find(|row| row.entry.track.key == key)
                        .map(|row| row.entry.track.as_ref().clone())
                        .ok_or_else(|| bad("played track is no longer in history"))?;
                    if !recorded.key.uri.contains("://")
                        && !std::path::Path::new(&recorded.key.uri).is_file()
                    {
                        return Err(bad("source file is no longer available"));
                    }
                    let history_tab = match self.tabs.iter().find_map(|(&tab_id, tab)| {
                        (tab.data.title == "Last Played" && !tab.locked && tab.smart.is_none())
                            .then_some(tab_id)
                    }) {
                        Some(id) => id,
                        None => {
                            let id = PlaylistId(self.id()?);
                            self.tabs.insert(id, Tab::new(id, "Last Played".into()));
                            self.order_dirty = true;
                            id
                        }
                    };
                    self.insert(history_tab, None, vec![recorded], false)?;
                    let target = self
                        .tabs
                        .get(&history_tab)
                        .and_then(|tab| {
                            tab.data
                                .entries
                                .iter()
                                .rev()
                                .find(|entry| entry.track.key == key)
                                .cloned()
                        })
                        .ok_or_else(|| bad("could not insert track into Last Played playlist"))?;
                    self.start_entry(history_tab, target);
                }
            }
            Command::ClearHistory => {
                self.recent.clear();
                self.history_cursor = None;
            }
            Command::Pause => {
                if matches!(
                    self.playhead.status,
                    PlaybackStatus::Playing | PlaybackStatus::Buffering
                ) {
                    self.paused_pending = self.playhead.status == PlaybackStatus::Buffering;
                    self.playhead.status = PlaybackStatus::Paused;
                }
            }
            Command::Stop => {
                self.from_queue = false;
                self.clear_queue_continuation();
                self.stopped_at = None;
                self.restart_after_stop = false;
                self.prepared_after_stop = None;
                self.resume = None;
                self.stop();
            }
            Command::Next => self.advance(false),
            Command::Prev if self.previous_restarts() => {
                self.seek_to(self.playhead.epoch, 0)?;
            }
            Command::Prev if self.shuffle == ShuffleMode::Albums && !self.from_queue => {
                return Ok(self.navigate_ordered(AlbumDirection::Previous, false));
            }
            Command::Prev if self.shuffle == ShuffleMode::RandomTracks => {
                // Unlike Next, legacy random Previous leaves the queued
                // occurrences waiting. It makes a new draw, not a history jump.
                let current = self.playhead.entry.or(self.stopped_at);
                if let Some((_, entry)) = self
                    .random_track(current, None)
                    .and_then(|id| self.entry(id))
                {
                    self.from_queue = false;
                    self.clear_queue_continuation();
                    self.resume = None;
                    self.play(entry, true);
                }
            }
            Command::Prev => {
                let position = self.history_cursor.unwrap_or(self.recent.len());
                // A history record is evidence of past playback, not a live
                // source. Never replay an old key from a removed/retargeted row.
                let previous = self
                    .recent
                    .iter()
                    .take(position)
                    .enumerate()
                    .rev()
                    .find_map(|(index, history)| {
                        self.entry_matching(history.entry.id, &history.entry.track.key)
                            .map(|(_, entry)| (index, entry))
                    });
                if let Some((index, entry)) = previous {
                    self.history_cursor = Some(index);
                    self.play(entry, false);
                }
            }
            Command::Seek { epoch, target } => {
                let target = match target {
                    SeekTarget::AbsoluteFrames(frames) => frames,
                    SeekTarget::RelativeFrames(frames) => {
                        self.playhead.position_frames.saturating_add_signed(frames)
                    }
                };
                self.seek_to(epoch, target)?;
            }
            Command::SetGain(gain) => {
                if !self.playhead.volume_writable
                    || !gain.is_finite()
                    || !(0.0..=4.0).contains(&gain)
                {
                    return Err(bad("gain unavailable or out of range"));
                }
                self.playhead.linear_gain = gain;
            }
            Command::SetLoop(mode) => {
                if self.loop_mode == mode {
                    return Ok(false);
                }
                self.loop_mode = mode;
                self.remember_playlist_modes();
            }
            Command::SetShuffle(mode) => {
                if self.shuffle == mode {
                    return Ok(false);
                }
                self.shuffle = mode;
                self.order.clear();
                self.remember_playlist_modes();
            }
            Command::SetStopAfter(mode) => {
                if matches!(mode, StopAfter::Entry(id) if self.entry(id).is_none()) {
                    return Err(bad("unknown stop-after entry"));
                }
                return Ok(std::mem::replace(&mut self.stop_after, mode) != mode);
            }
            cmd @ (Command::SetPlaybackFollowsCursor(_)
            | Command::SetPreviousRestartThresholdMs(_)
            | Command::SetStopAfterAdvance(_)
            | Command::SetRepeatA { .. }
            | Command::SetRepeatB { .. }
            | Command::ClearRepeatAB { .. }
            | Command::StartSleepTimer(_)
            | Command::CancelSleepTimer
            | Command::SkipAlbum(_)
            | Command::RemoveDeadItems { .. }
            | Command::RemoveDuplicates { .. }
            | Command::SetPlaylistLocked { .. }
            | Command::AddEntriesToPlaylist { .. }) => return self.apply_release_command(cmd),
            Command::EditPlaybackQueue { expected, edit } => {
                return self.apply_playback_queue_change(&expected, edit);
            }
            Command::SortPlaylist { tab, sort } => {
                self.sort_playlist(tab, &sort)?;
            }
            Command::Insert { tab, at, tracks } => self.insert(tab, at, tracks, false)?,
            Command::Replace { tab, tracks } => self.insert(tab, None, tracks, true)?,
            Command::ClearPlaylist { tab, revision } => return self.clear_playlist(tab, revision),
            Command::EditPlaylistSelection {
                tab,
                revision,
                marked,
                disposition,
            } => {
                return self.edit_playlist_selection(tab, revision, marked, disposition);
            }
            Command::Move {
                src,
                dst,
                entries,
                before,
            } => self.move_entries(src, dst, entries, before)?,
            Command::Select { tab, entries } => {
                let value = self
                    .tabs
                    .get_mut(&tab)
                    .ok_or_else(|| bad("unknown playlist"))?;
                value.select(entries);
                self.active = tab;
                self.note_view_intent();
            }
            Command::Undo => self.restore_edit(false)?,
            Command::Redo => self.restore_edit(true)?,
            Command::Shutdown => {
                self.closed = true;
                self.stop();
                self.notify(Event::Shutdown);
            }
        }
        Ok(true)
    }
}

/// Outcome of acknowledging a drained, cross-FILE CUE transition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use]
pub enum CrossFileCueCompletion {
    /// The exact sequential successor is now selected. Check its open file too.
    Natural { epoch: u64 },
    /// Normal EOF policy already ran; do not suppress an incoming pregap.
    Other { epoch: u64 },
    /// No change. Retry the same completion after resume.
    Paused,
    /// Another intent superseded this EOF. Do not report it again.
    Stale,
}

/// One-based positions in a playlist's manual baseline, independent of its
/// current sort or filter. Identical tracks in different rows have separate IDs.
#[derive(Clone, Debug)]
pub struct OriginalOrder {
    playlist: PlaylistId,
    revision: u64,
    rows: Weak<[Entry]>,
    positions: Arc<HashMap<EntryId, usize>>,
}

impl OriginalOrder {
    /// Check once when reusing a projection. Selection-only edits do not
    /// invalidate the baseline; a change of rows or revision does.
    pub fn matches(&self, tab: &TabSnapshot) -> bool {
        self.playlist == tab.id
            && self.revision == tab.revision
            && self.rows.ptr_eq(&Arc::downgrade(&tab.entries))
    }

    /// Look up an occurrence in the bound snapshot without locking the player.
    pub fn position(&self, entry: EntryId) -> Option<usize> {
        self.positions.get(&entry).copied()
    }
}

struct PlaylistOpenScope {
    tab: PlaylistId,
    revision: u64,
    rows: Arc<[Entry]>,
    binding: Option<Arc<()>>,
    locked: bool,
    smart: bool,
    view_authority: u64,
}

impl PlaylistOpenScope {
    fn capture(state: &State) -> io::Result<Self> {
        let tab = state
            .tabs
            .get(&state.active)
            .ok_or_else(|| bad("no active playlist"))?;
        Ok(Self {
            tab: state.active,
            revision: tab.data.revision,
            rows: tab.data.entries.clone(),
            binding: tab.origin.as_ref().map(|origin| origin.binding.clone()),
            locked: tab.locked,
            smart: tab.smart.is_some(),
            view_authority: state.view_authority,
        })
    }

    fn matches(&self, state: &State) -> bool {
        if self.tab != state.active || self.view_authority != state.view_authority {
            return false;
        }
        state.tabs.get(&self.tab).is_some_and(|tab| {
            let same_binding = match (&self.binding, &tab.origin) {
                (Some(binding), Some(origin)) => Arc::ptr_eq(binding, &origin.binding),
                (None, None) => true,
                _ => false,
            };
            same_binding
                && tab.data.revision == self.revision
                && Arc::ptr_eq(&tab.data.entries, &self.rows)
                && tab.locked == self.locked
                && tab.smart.is_some() == self.smart
        })
    }
}

/// A one-use authorization for the same player's still-stopped transport.
/// It does not reserve the player, a route, or a backend.
#[must_use = "dropping this intent leaves the selected output unchanged"]
pub struct StoppedOutputIntent<'a> {
    player: &'a Player,
    epoch: u64,
}

impl StoppedOutputIntent<'_> {
    /// Recheck and publish in one serialized section without issuing a
    /// playback command. The caller must already have prepared its new owner
    /// and verified release of its old backend outside all Core locks.
    ///
    /// Publish only in-memory state here: do not reenter Core, do I/O, open
    /// or stop an output, wait on workers, or drop prepared or retired owners.
    /// Keep the prepared owner in a caller-owned slot until success, and
    /// return retired ownership to the caller to drop outside the lock.
    pub fn commit<T>(self, publish: impl FnOnce() -> T) -> io::Result<T> {
        let state = self.player.lock();
        if let Err(error) = Player::check_stopped_output_epoch(&state, self.epoch) {
            drop(state);
            return Err(error);
        }
        let committed = publish();
        drop(state);
        Ok(committed)
    }
}

pub struct Player {
    state: Mutex<State>,
}
impl Default for Player {
    fn default() -> Self {
        Self::new()
    }
}

impl Player {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn ensure_open(state: &State) -> io::Result<()> {
        if state.closed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "player has shut down",
            ));
        }
        Ok(())
    }

    /// Capture the exact stopped epoch requested by the caller. There is no
    /// request allocation, notification or reservation. A later Stop (even
    /// while already stopped), or a start followed by Stop, invalidates it.
    pub fn capture_stopped_output_intent(
        &self,
        expected_epoch: u64,
    ) -> io::Result<StoppedOutputIntent<'_>> {
        Self::check_stopped_output_epoch(&self.lock(), expected_epoch)?;
        Ok(StoppedOutputIntent {
            player: self,
            epoch: expected_epoch,
        })
    }

    fn check_stopped_output_epoch(state: &State, expected_epoch: u64) -> io::Result<()> {
        Self::ensure_open(state)?;
        if state.playhead.epoch != expected_epoch {
            return Err(bad(
                "playback changed since the output change was requested",
            ));
        }
        if state.playhead.status != PlaybackStatus::Stopped
            || state.playhead.entry.is_some()
            || state.playing.is_some()
            || state.playhead.position_frames != 0
            || state.playhead.seekable
            || state.paused_pending
            || state.restoring_saved
            || state.latest_seek.is_some()
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "stop playback before applying the selected output",
            ));
        }
        Ok(())
    }

    /// A sealed normal exit denies both single Core commands and split App
    /// writes. App callers check this while owning their file-operation barrier.
    pub fn session_mutations_closed(&self) -> bool {
        self.lock().closed
    }

    pub fn apply(&self, command: Command) -> io::Result<()> {
        let mut state = self.lock();
        // The same process owner may perform the terminal teardown once,
        // after the exact saved (or explicitly discarded) session is sealed.
        // It is not a new user command; try_command still refuses all input.
        if state.exit_cleanup_pending && matches!(command, Command::Shutdown) {
            state.exit_cleanup_pending = false;
        } else {
            Self::ensure_open(&state)?;
        }
        if state.apply(command)? {
            state.changed();
        }
        Ok(())
    }

    /// Start an explicit entry only if it still refers to this exact source.
    ///
    /// Lookup, playback start and epoch capture occur under the same lock. A
    /// missing ID or changed URI, stream or range returns `NotFound` without
    /// changing playback or selection. Moving the same entry between tabs
    /// does not change its identity. Does not open or check the media file.
    pub fn play_entry_matching(&self, id: EntryId, key: &TrackKey) -> io::Result<u64> {
        let mut state = self.lock();
        Self::ensure_open(&state)?;
        let (tab, entry) = state.entry_matching(id, key).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "playlist entry no longer refers to the expected source",
            )
        })?;
        let epoch = state.start_entry(tab, entry);
        state.changed();
        Ok(epoch)
    }

    pub fn create_tab(&self, title: impl Into<String>) -> io::Result<PlaylistId> {
        let mut state = self.lock();
        Self::ensure_open(&state)?;
        let id = PlaylistId(state.id()?);
        state.tabs.insert(id, Tab::new(id, title.into()));
        state.active = id;
        state.order_dirty = true;
        state.changed();
        Ok(id)
    }

    pub fn rename_tab(&self, id: PlaylistId, name: String) -> io::Result<()> {
        Self::rename_tab_locked(&mut self.lock(), id, name)
    }

    fn rename_tab_locked(state: &mut State, id: PlaylistId, name: String) -> io::Result<()> {
        let before = state.editable(id)?.clone();
        let tab = state
            .tabs
            .get_mut(&id)
            .ok_or_else(|| bad("unknown playlist"))?;
        tab.data.title = name;
        tab.data.revision = tab.data.revision.wrapping_add(1);
        state.remember([(id, before)]);
        state.changed();
        Ok(())
    }

    pub fn close_tab(&self, id: PlaylistId, discard_unsaved: bool) -> io::Result<()> {
        Self::close_tab_locked(&mut self.lock(), id, discard_unsaved)
    }

    fn close_tab_locked(
        state: &mut State,
        id: PlaylistId,
        discard_unsaved: bool,
    ) -> io::Result<()> {
        Self::ensure_open(state)?;
        let tab = state.tabs.get(&id).ok_or_else(|| bad("unknown playlist"))?;
        if tab.smart.is_some()
            && state
                .playhead
                .entry
                .is_some_and(|id| tab.data.entries.iter().any(|row| row.id == id))
        {
            return Err(bad("stop playback before closing this smart playlist"));
        }
        if !discard_unsaved && tab.is_dirty() {
            return Err(io::Error::other("playlist has unsaved changes"));
        }
        // Do not remove the last tab unless we can allocate its replacement.
        let replacement = if state.tabs.len() == 1 {
            Some(PlaylistId(state.id()?))
        } else {
            None
        };
        state.tabs.remove(&id);
        if let Some(new_id) = replacement {
            state
                .tabs
                .insert(new_id, Tab::new(new_id, "Default".into()));
        }
        if state.active == id {
            state.active = *state
                .tabs
                .keys()
                .next()
                .ok_or_else(|| bad("no remaining playlist"))?;
        }
        let unrelated =
            |edit: &Edit| !edit.before.contains_key(&id) && !edit.after.contains_key(&id);
        state.undo.retain(unrelated);
        state.redo.retain(unrelated);
        state.order_dirty = true;
        state.changed();
        Ok(())
    }

    fn check_tab_action_revision(state: &State, id: PlaylistId, revision: u64) -> io::Result<()> {
        Self::ensure_open(state)?;
        if state
            .tabs
            .get(&id)
            .is_none_or(|tab| tab.data.revision != revision)
        {
            return Err(bad("playlist changed; open its tab action again"));
        }
        Ok(())
    }

    pub fn open_playlist(&self, path: &Path) -> io::Result<PlaylistId> {
        self.open_playlist_path(ddb_vfs::canonicalize_local_path(path)?)
    }

    /// Read a fresh M3U/M3U8 and fill absent media metadata before publishing
    /// its rows. The callback runs without the player lock; it must use
    /// bounded, read-only inspection and leave track identities untouched.
    /// Existing bindings and other playlist formats keep their ordinary
    /// open behavior and do not invoke the callback.
    pub fn open_playlist_with_metadata<F>(&self, path: &Path, hydrate: F) -> io::Result<PlaylistId>
    where
        F: FnOnce(&mut [Track]) -> io::Result<()>,
    {
        self.open_playlist_with_metadata_and_drives(path, &BTreeMap::new(), hydrate)
    }

    /// Open an M3U/M3U8 with optional explicit Windows drive-prefix maps.
    /// Existing saved bindings still take precedence over re-import.
    pub fn open_playlist_with_metadata_and_drives<F>(
        &self,
        path: &Path,
        drive_roots: &BTreeMap<char, PathBuf>,
        hydrate: F,
    ) -> io::Result<PlaylistId>
    where
        F: FnOnce(&mut [Track]) -> io::Result<()>,
    {
        let path = ddb_vfs::canonicalize_local_path(path)?;
        let format = path
            .to_str()
            .and_then(|name| PlaylistFormat::from_name(name).ok());
        if !matches!(format, Some(PlaylistFormat::M3u | PlaylistFormat::M3u8)) {
            return self.open_playlist_path(path);
        }
        let scope = {
            let mut state = self.lock();
            Self::ensure_open(&state)?;
            if let Some(id) = Self::activate_bound_playlist(&mut state, &path) {
                return Ok(id);
            }
            PlaylistOpenScope::capture(&state)?
        };
        #[cfg(target_os = "linux")]
        let (mut tracks, file_version) =
            ddb_playlist::load_guarded_with_drive_roots(&path, drive_roots)
                .map(|(tracks, version)| (tracks, Some(version)))?;
        #[cfg(not(target_os = "linux"))]
        let (mut tracks, file_version) = {
            let _ = drive_roots;
            load_origin(&path)?
        };
        let mut inspected = tracks.clone();
        hydrate(&mut inspected)?;
        for (track, enriched) in tracks.iter_mut().zip(inspected) {
            if track.key != enriched.key || track.cue != enriched.cue {
                return Err(bad(
                    "metadata inspection changed the playlist source or order",
                ));
            }
            track.sample_rate = track
                .sample_rate
                .or(enriched.sample_rate.filter(|&rate| rate > 0));
            let has_duration =
                track.tags.contains_key("duration") || track.tags.contains_key("duration_ms");
            for (field, values) in enriched.tags {
                if has_duration && matches!(field.as_str(), "duration" | "duration_ms") {
                    continue;
                }
                track.tags.entry(field).or_insert(values);
            }
        }

        let mut state = self.lock();
        Self::ensure_open(&state)?;
        if !scope.matches(&state) {
            return Err(bad("the active playlist changed; open the playlist again"));
        }
        Self::publish_opened_playlist(&mut state, path, tracks, file_version)
    }

    fn activate_bound_playlist(state: &mut State, path: &Path) -> Option<PlaylistId> {
        let id = state.tabs.iter().find_map(|(id, tab)| {
            tab.origin
                .as_ref()
                .filter(|origin| origin.path == path)
                .map(|_| *id)
        })?;
        state.active = id;
        state.note_recent_playlist(path);
        state.changed();
        Some(id)
    }

    fn open_playlist_path(&self, path: PathBuf) -> io::Result<PlaylistId> {
        {
            let mut state = self.lock();
            Self::ensure_open(&state)?;
            if let Some(id) = Self::activate_bound_playlist(&mut state, &path) {
                return Ok(id);
            }
        }
        let (tracks, file_version) = load_origin(&path)?;
        Self::publish_opened_playlist(&mut self.lock(), path, tracks, file_version)
    }

    fn publish_opened_playlist(
        state: &mut State,
        path: PathBuf,
        tracks: Vec<Track>,
        file_version: Option<ddb_playlist::PlaylistFileVersion>,
    ) -> io::Result<PlaylistId> {
        Self::ensure_open(state)?;
        if let Some(id) = Self::activate_bound_playlist(state, &path) {
            return Ok(id);
        }
        let id = match state.tabs.get(&state.active) {
            Some(tab)
                if tab.data.entries.is_empty()
                    && tab.origin.is_none()
                    && !tab.locked
                    && tab.smart.is_none() =>
            {
                state.active
            }
            _ => PlaylistId(state.id()?),
        };
        let mut tab = Tab::new(
            id,
            path.file_stem()
                .and_then(|x| x.to_str())
                .unwrap_or("Playlist")
                .into(),
        );
        // Reusing an empty tab keeps its ID, so its revision may not
        // restart at one and collide with a stale command for prior rows.
        if let Some(previous) = state.tabs.get(&id) {
            tab.data.revision = previous.data.revision;
        }
        let entries = state.new_entries(tracks)?;
        tab.manual = entries.iter().map(|row| row.id).collect();
        tab.replace(entries);
        state.note_recent_playlist(&path);
        tab.origin = Some(Origin {
            signature: tab.signature(),
            path,
            tags_dirty: false,
            file_version,
            binding: Arc::new(()),
        });
        state.tabs.insert(id, tab);
        state.active = id;
        state.order_dirty = true;
        state.changed();
        Ok(id)
    }

    pub fn playlist_path(&self, id: PlaylistId) -> Option<PathBuf> {
        self.lock()
            .tabs
            .get(&id)
            .and_then(|tab| tab.origin.as_ref().map(|origin| origin.path.clone()))
    }

    pub fn playlist_dirty(&self, id: PlaylistId) -> io::Result<bool> {
        let state = self.lock();
        let tab = state.tabs.get(&id).ok_or_else(|| bad("unknown playlist"))?;
        Ok(tab.is_dirty())
    }

    /// Append exact live playlist occurrences in request order, retaining repeats.
    /// A requested ID that no longer exists rejects the entire batch.
    pub fn enqueue(&self, entries: &[EntryId]) -> io::Result<()> {
        let mut state = self.lock();
        Self::ensure_open(&state)?;
        let visible = state
            .tabs
            .values()
            .flat_map(|tab| tab.data.entries.iter().map(|row| row.id));
        if !all_queue_entries_exist(entries, visible) {
            return Err(bad("unknown queue entry"));
        }
        if entries.is_empty() {
            return Ok(());
        }
        state.prune_expired_queue_rows();
        state.queue.extend(entries.iter().copied());
        state.invalidate_boundary();
        state.changed();
        Ok(())
    }

    pub fn remove_queue_position(&self, position: usize) -> bool {
        let mut state = self.lock();
        if state.closed {
            return false;
        }
        let raw = state.with_live_queue(|queue| queue.indices.get(position).copied());
        let changed = raw.and_then(|index| state.queue.remove(index)).is_some();
        if changed {
            state.invalidate_boundary();
            state.changed();
        }
        changed
    }

    /// Select a stop-after mode without changing playback or its reset policy.
    pub fn set_stop_after(&self, mode: StopAfter) {
        let mut state = self.lock();
        if !state.closed && state.stop_after != mode {
            state.stop_after = mode;
            state.invalidate_boundary();
            state.changed();
        }
    }

    /// Change the reset policy for future boundaries without arming any mode.
    /// This runtime policy is not stored in the playback session.
    pub fn set_stop_after_policy(&self, policy: StopAfterPolicy) {
        let mut state = self.lock();
        if !state.closed && state.stop_after_policy != policy {
            state.stop_after_policy = policy;
            state.invalidate_boundary();
            state.changed();
        }
    }

    pub fn set_all_tabs(&self, enabled: bool) {
        let mut state = self.lock();
        if state.closed || state.all_tabs == enabled {
            return;
        }
        state.invalidate_boundary();
        state.all_tabs = enabled;
        state.order.clear();
        state.changed();
    }

    pub fn remove_entries(&self, id: PlaylistId, entries: &[EntryId]) -> io::Result<()> {
        let mut state = self.lock();
        let before = state.editable(id)?.clone();
        let remove: BTreeSet<_> = entries.iter().copied().collect();
        if !before
            .data
            .entries
            .iter()
            .any(|entry| remove.contains(&entry.id))
        {
            return Ok(());
        }
        let tab = state
            .tabs
            .get_mut(&id)
            .ok_or_else(|| bad("unknown playlist"))?;
        tab.manual.retain(|entry| !remove.contains(entry));
        tab.replace(
            before
                .data
                .entries
                .iter()
                .filter(|entry| !remove.contains(&entry.id))
                .cloned()
                .collect(),
        );
        state.remember([(id, before)]);
        state.changed();
        Ok(())
    }

    pub fn copy_entries(
        &self,
        source: PlaylistId,
        destination: PlaylistId,
        entries: &[EntryId],
        before: Option<EntryId>,
    ) -> io::Result<()> {
        let mut state = self.lock();
        Self::ensure_open(&state)?;
        let source = state
            .tabs
            .get(&source)
            .ok_or_else(|| bad("unknown source playlist"))?;
        let requested: BTreeSet<_> = entries.iter().copied().collect();
        let tracks: Vec<_> = source
            .data
            .entries
            .iter()
            .filter(|entry| requested.contains(&entry.id))
            .map(|entry| (*entry.track).clone())
            .collect();
        if tracks.len() != requested.len() {
            return Err(bad("unknown source entry"));
        }
        state.insert(destination, before, tracks, false)?;
        state.changed();
        Ok(())
    }

    /// Paste validated native rows at the approved location in one Undo edit.
    /// Stale snapshots, read-only tabs, or rules that would change the exact
    /// positioning or drop copied occurrences are refused without mutation.
    pub fn paste_playlist(
        &self,
        target: &crate::playlist_paste::PasteTarget,
        preview: &crate::playlist_paste::PastePreview,
    ) -> io::Result<Vec<EntryId>> {
        use crate::playlist_paste::PastePosition;

        let tracks = preview.tracks().to_vec();
        let mut state = self.lock();
        Self::ensure_open(&state)?;
        let tab = state.editable(target.tab)?;
        if tab.data.revision != target.revision || !Arc::ptr_eq(&target.rows, &tab.data.entries) {
            return Err(bad(
                "paste destination changed; capture its current position again",
            ));
        }
        let anchor = match target.position {
            PastePosition::End => None,
            PastePosition::Before(entry) if tab.data.entries.iter().any(|row| row.id == entry) => {
                Some(entry)
            }
            PastePosition::Before(_) => return Err(bad("paste anchor no longer exists")),
        };
        if tab.sort.is_some() {
            return Err(bad(
                "disable automatic sorting before pasting at an exact position",
            ));
        }
        if tab.duplicate_filter {
            let mut keys: std::collections::HashSet<_> = tab
                .data
                .entries
                .iter()
                .map(|entry| &entry.track.key)
                .collect();
            if tracks.iter().any(|track| !keys.insert(&track.key)) {
                return Err(bad("duplicate filtering would drop pasted rows"));
            }
        }
        let begin = state.next_id;
        let end = begin
            .checked_add(tracks.len() as u64)
            .ok_or_else(|| io::Error::other("identifier space exhausted"))?;
        state.insert(target.tab, anchor, tracks, false)?;
        state.changed();
        Ok((begin..end).map(EntryId).collect())
    }

    pub fn set_playlist_rules(
        &self,
        id: PlaylistId,
        locked: bool,
        skip_duplicates: bool,
    ) -> io::Result<()> {
        let mut state = self.lock();
        Self::ensure_open(&state)?;
        let tab = state
            .tabs
            .get_mut(&id)
            .ok_or_else(|| bad("unknown playlist"))?;
        if tab.smart.is_some() {
            return Err(bad("convert the smart playlist to edit its rules"));
        }
        tab.locked = locked;
        tab.duplicate_filter = skip_duplicates;
        state.changed();
        Ok(())
    }

    /// Capture the manual baseline for exactly this snapshot. Build the
    /// lookup outside the player lock, once per projection of this revision.
    /// Dynamic playlists lack a manual baseline until explicitly converted.
    pub fn original_order(&self, tab: &TabSnapshot) -> Option<OriginalOrder> {
        let ids = {
            let state = self.lock();
            let live = state.tabs.get(&tab.id)?;
            if state.closed
                || live.smart.is_some()
                || live.data.revision != tab.revision
                || !Arc::ptr_eq(&live.data.entries, &tab.entries)
            {
                return None;
            }
            live.manual.clone()
        };
        Some(OriginalOrder {
            playlist: tab.id,
            revision: tab.revision,
            rows: Arc::downgrade(&tab.entries),
            positions: Arc::new(
                ids.into_iter()
                    .enumerate()
                    .map(|(index, entry)| (entry, index + 1))
                    .collect(),
            ),
        })
    }

    /// Sort once without changing the manual baseline or enabling autosort.
    pub fn sort_playlist(&self, id: PlaylistId, pattern: &str, ascending: bool) -> io::Result<()> {
        self.change_playlist_sort(
            id,
            PlaylistSort::TitleFormat {
                expression: pattern.to_owned(),
                direction: if ascending {
                    SortDirection::Ascending
                } else {
                    SortDirection::Descending
                },
            },
        )
    }

    pub fn set_autosort(
        &self,
        id: PlaylistId,
        pattern: Option<&str>,
        ascending: bool,
    ) -> io::Result<()> {
        let expression = pattern.map(crate::tf::Program::compile).transpose()?;
        let mut state = self.lock();
        let old = state.editable(id)?.clone();
        let tab = state
            .tabs
            .get_mut(&id)
            .ok_or_else(|| bad("unknown playlist"))?;
        tab.sort = expression.zip(pattern).map(|(expression, raw)| Sort {
            expression,
            raw: raw.to_owned(),
            ascending,
        });
        let mut rows = tab.data.entries.to_vec();
        tab.sort(&mut rows);
        tab.replace(rows);
        state.remember([(id, old)]);
        state.changed();
        Ok(())
    }

    pub fn restore_manual_order(&self, id: PlaylistId) -> io::Result<()> {
        self.change_playlist_sort(id, PlaylistSort::OriginalOrder)
    }

    fn change_playlist_sort(&self, id: PlaylistId, sort: PlaylistSort) -> io::Result<()> {
        let mut state = self.lock();
        if state.closed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "player has shut down",
            ));
        }
        if state.sort_playlist(id, &sort)? {
            state.changed();
        }
        Ok(())
    }

    /// Replace tag maps already reread by the caller without touching the media files.
    ///
    /// Only existing IDs are updated. If an ID appears twice, the last map wins.
    /// Returns the number of changed rows; stale IDs and identical maps are no-ops.
    pub fn refresh_tags_for_entries(&self, updates: &[(EntryId, TagMap)]) -> usize {
        if updates.is_empty() {
            return 0;
        }
        let tags = updates.iter().map(|(id, tags)| (*id, tags)).collect();
        let mut state = self.lock();
        if state.closed {
            return 0;
        }
        Self::refresh_tags_locked(&mut state, tags)
    }

    /// Check whether a bounded review still describes editable, exact
    /// occurrences. This check never edits tags or grants filesystem access.
    pub fn confirm_tag_review(
        &self,
        tab: PlaylistId,
        expected_revision: u64,
        rows: &[(EntryId, Arc<Track>)],
    ) -> io::Result<()> {
        let state = self.lock();
        Self::check_metadata_rows(
            &state,
            tab,
            expected_revision,
            rows.len(),
            rows.iter().map(|(id, expected)| (*id, expected)),
        )
    }

    /// Commit a complete read-only metadata refresh to the exact scoped rows.
    ///
    /// The caller must verify the media read before calling this method. The
    /// revision, row identities and captured track objects are validated under
    /// the same lock that applies the tags. A stale or invalid row rejects the
    /// entire request without touching the playlist or playback.
    pub fn refresh_tags_for_entries_checked(
        &self,
        tab: PlaylistId,
        expected_revision: u64,
        updates: &[(EntryId, Arc<Track>, TagMap)],
    ) -> io::Result<usize> {
        let mut state = self.lock();
        Self::check_metadata_rows(
            &state,
            tab,
            expected_revision,
            updates.len(),
            updates.iter().map(|(id, expected, _)| (*id, expected)),
        )?;
        let tags = updates.iter().map(|(id, _, tags)| (*id, tags)).collect();
        Ok(Self::refresh_tags_locked(&mut state, tags))
    }

    fn check_metadata_rows<'a>(
        state: &State,
        tab: PlaylistId,
        expected_revision: u64,
        len: usize,
        expected: impl Iterator<Item = (EntryId, &'a Arc<Track>)>,
    ) -> io::Result<()> {
        if len == 0 || len > MAX_EXPLICIT_PLAYLIST_MARKS {
            return Err(bad("choose a bounded selection of tracks"));
        }
        let mut remaining = HashMap::with_capacity(len);
        for (id, track) in expected {
            if remaining.insert(id, track).is_some() {
                return Err(bad("duplicate occurrence in metadata edit"));
            }
        }
        Self::ensure_open(state)?;
        let current = state.editable(tab)?;
        if state.active != tab || current.data.revision != expected_revision {
            return Err(bad("playlist changed; review its metadata again"));
        }
        for row in current.data.entries.iter() {
            if let Some(expected) = remaining.remove(&row.id) {
                if !Arc::ptr_eq(&row.track, expected) {
                    return Err(bad("track changed; review its metadata again"));
                }
                if remaining.is_empty() {
                    return Ok(());
                }
            }
        }
        Err(bad("metadata edit row is no longer in this playlist"))
    }

    fn refresh_tags_locked(state: &mut State, tags: BTreeMap<EntryId, &TagMap>) -> usize {
        let mut refreshed = BTreeMap::new();
        for tab in state.tabs.values_mut() {
            if tab.smart.is_some() {
                continue;
            }
            let format = tab.tag_export_format();
            let mut tags_dirty = false;
            for row in tab.data.entries.iter() {
                let Some(&values) = tags.get(&row.id) else {
                    continue;
                };
                if *values == row.track.tags {
                    continue;
                }
                tags_dirty |=
                    format.is_some_and(|format| exported_tags_changed(format, &row.track, values));
                let mut track = (*row.track).clone();
                track.tags = values.clone();
                refreshed.insert(row.id, Arc::new(track));
            }
            if tags_dirty {
                if let Some(origin) = &mut tab.origin {
                    origin.tags_dirty = true;
                }
            }
            if tab.refresh_tracks(&refreshed) {
                tab.data.revision = tab.data.revision.wrapping_add(1);
            }
        }
        if refreshed.is_empty() {
            return 0;
        }
        if let Some(row) = &mut state.playing {
            if let Some(track) = refreshed
                .get(&row.id)
                .filter(|new| new.key == row.track.key)
            {
                row.track = track.clone();
            }
        }
        // Keep tags fresh across structural Undo/Redo where that occurrence
        // still names the same source. Do not replace an older source or its
        // provenance just because it has the same entry ID.
        let State { undo, redo, .. } = state;
        for edit in undo.iter_mut().chain(redo.iter_mut()) {
            for tab in edit.before.values_mut().chain(edit.after.values_mut()) {
                let format = tab.tag_export_format();
                let mut tags_dirty = false;
                let replacements = tab
                    .data
                    .entries
                    .iter()
                    .filter_map(|row| {
                        let track = refreshed.get(&row.id)?;
                        if track.key != row.track.key || track.tags == row.track.tags {
                            return None;
                        }
                        tags_dirty |= format.is_some_and(|format| {
                            exported_tags_changed(format, &row.track, &track.tags)
                        });
                        let mut saved = (*row.track).clone();
                        saved.tags = track.tags.clone();
                        Some((row.id, Arc::new(saved)))
                    })
                    .collect();
                if tags_dirty {
                    if let Some(origin) = &mut tab.origin {
                        origin.tags_dirty = true;
                    }
                }
                tab.refresh_tracks(&replacements);
            }
        }
        state.changed();
        refreshed.len()
    }

    /// Resolve the explicitly selected occurrences in one editable tab.
    /// No media I/O or format probing. The returned selection must preview
    /// the full sheet before scanning, then match the unfiltered result group.
    pub fn prepare_cue_album_selection(
        &self,
        tab: PlaylistId,
        revision: u64,
        selected: &[(EntryId, TrackKey)],
    ) -> io::Result<CueAlbumSelection> {
        if selected.is_empty() || selected.len() > MAX_RELOAD_ROWS {
            return Err(bad("choose the CUE album tracks to scan"));
        }
        let indices: HashMap<_, _> = selected
            .iter()
            .enumerate()
            .map(|(index, (id, _))| (*id, index))
            .collect();
        if indices.len() != selected.len() {
            return Err(bad("CUE album selection repeats a playlist row"));
        }
        let mut rows = vec![None; selected.len()];
        {
            let state = self.lock();
            Self::ensure_open(&state)?;
            let live = state.editable(tab)?;
            if live.data.revision != revision {
                return Err(bad("playlist changed; select the CUE album again"));
            }
            for row in live.data.entries.iter() {
                if let Some(&index) = indices.get(&row.id) {
                    if row.track.key != selected[index].1 {
                        return Err(bad("a selected CUE row now refers to different audio"));
                    }
                    rows[index] = Some(row.clone());
                }
            }
        }
        let rows = rows
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| bad("a selected CUE row is no longer in this playlist"))?;
        CueAlbumSelection::new(rows)
    }

    /// Review explicitly measured CUE gains against a CUE preview made before
    /// scanning. Captures exact row identities and opens a guarded sidecar
    /// without mutation. Off UI/audio threads.
    pub fn preview_measured_cue_replaygain(
        &self,
        preview: &CueReloadPreview,
        measured: &[MeasuredCueReplayGain],
        include_album: bool,
    ) -> io::Result<MeasuredCueReplayGainProposal> {
        let plan = preview.propose_measured_replaygain(measured, include_album)?;
        let measured: HashSet<_> = measured.iter().map(|row| row.entry).collect();
        let wanted = preview
            .rows
            .iter()
            .filter(|row| measured.contains(&row.entry))
            .map(|row| (row.entry, (None, &row.before)))
            .collect();
        let selected = {
            let state = self.lock();
            Self::ensure_open(&state)?;
            state.measured_cue_rows(wanted)?
        };
        preview.bind_measured_replaygain(plan, selected)
    }

    /// Commit the exact reviewed sidecar replacement only after explicit
    /// approval. Call off UI/audio threads with playback stopped. Does not
    /// update playlist metadata, read audio samples or modify any media file.
    /// Changed highlights never retarget the review. Atomic rename is not a
    /// filesystem compare-and-swap against external writers.
    pub fn commit_measured_cue_replaygain(
        &self,
        proposal: MeasuredCueReplayGainProposal,
    ) -> io::Result<CueReplayGainCommit> {
        #[cfg(target_os = "linux")]
        {
            // Fail early, and again after the staged file has been synced.
            drop(self.authorize_measured_cue_write(proposal.selected())?);
            proposal.write_checked(|| self.authorize_measured_cue_write(proposal.selected()))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = proposal;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "guarded CUE writes require Linux",
            ))
        }
    }

    #[cfg(target_os = "linux")]
    fn authorize_measured_cue_write(
        &self,
        selected: &[(PlaylistId, Entry)],
    ) -> io::Result<MutexGuard<'_, State>> {
        let state = self.lock();
        Self::ensure_open(&state)?;
        if state.playing.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "stop playback before writing measured CUE gains",
            ));
        }
        let wanted = selected
            .iter()
            .map(|(tab, row)| (row.id, (Some(*tab), &row.track)))
            .collect();
        state.measured_cue_rows(wanted)?;
        Ok(state)
    }

    /// Apply a read-only CUE preview atomically to the same existing rows.
    /// Call off the UI and audio threads: the sidecar bytes and source file
    /// revisions are checked again before acquiring the player lock. This
    /// rejects observed changes, not concurrent changes after verification.
    /// Existing entry IDs, selection, order and queue are not replaced. A
    /// same-sheet or same-image play plan may already include authored gaps
    /// and upcoming rows, so leave the entire preview pending until it stops.
    pub fn apply_cue_reload(&self, preview: &CueReloadPreview) -> io::Result<usize> {
        preview.verify_current_inputs()?;
        let mut state = self.lock();
        if state.closed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "player has shut down",
            ));
        }
        for row in &preview.rows {
            let (tab, entry) = state
                .entry(row.entry)
                .ok_or_else(|| bad("CUE reload row no longer exists"))?;
            state.editable(tab)?;
            if entry.track != row.before {
                return Err(bad("CUE reload is stale; preview the current rows again"));
            }
        }
        if state.playing.as_ref().is_some_and(|playing| {
            let track = &playing.track;
            track
                .cue
                .as_ref()
                .is_some_and(|cue| !cue.embedded && cue.sheet_uri == preview.sheet_uri)
                || preview.rows.iter().any(|row| {
                    row.before.key.uri == track.key.uri && row.before.key.stream == track.key.stream
                })
        }) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "stop playback of this CUE sheet before applying its reload",
            ));
        }
        let replacements: BTreeMap<_, _> = preview
            .rows
            .iter()
            .filter(|row| row.before.as_ref() != &row.after.track)
            .map(|row| (row.entry, Arc::new(row.after.track.clone())))
            .collect();
        if replacements.is_empty() {
            return Ok(0);
        }

        for tab in state.tabs.values_mut() {
            if let Some(origin) = &mut tab.origin {
                if let Some(format) = origin
                    .path
                    .to_str()
                    .and_then(|path| PlaylistFormat::from_name(path).ok())
                {
                    origin.tags_dirty |= tab.data.entries.iter().any(|row| {
                        replacements.get(&row.id).is_some_and(|next| {
                            format == PlaylistFormat::Json
                                || exported_tags_changed(format, &row.track, &next.tags)
                        })
                    });
                }
            }
            if tab.refresh_tracks(&replacements) {
                tab.data.revision = tab.data.revision.wrapping_add(1);
            }
        }
        let State { undo, redo, .. } = &mut *state;
        for edit in undo.iter_mut().chain(redo.iter_mut()) {
            for tab in edit.before.values_mut().chain(edit.after.values_mut()) {
                tab.refresh_tracks(&replacements);
            }
        }
        state.changed();
        Ok(replacements.len())
    }

    pub fn history(&self) -> Vec<HistoryEntry> {
        self.lock().recent.iter().cloned().collect()
    }

    pub fn recent_history(&self, limit: usize) -> Arc<[RecentTrack]> {
        self.lock().recent_view(limit)
    }

    pub fn update_playhead(&self, epoch: u64, update: impl FnOnce(&mut Playhead)) -> bool {
        let mut state = self.lock();
        if state.closed || state.playhead.epoch != epoch {
            return false;
        }
        let entry = state.playhead.entry;
        let source_format = state.playhead.source_format;
        let source_codec = state.playhead.source_codec;
        let source_file_kbps = state.playhead.source_file_kbps;
        let wire_format = state.playhead.wire_format;
        update(&mut state.playhead);
        state.playhead.epoch = epoch;
        state.playhead.entry = entry;
        state.playhead.source_format = source_format;
        state.playhead.source_codec = source_codec;
        state.playhead.source_file_kbps = source_file_kbps;
        state.playhead.wire_format = wire_format;
        state.changed();
        true
    }

    pub fn report_error(&self, epoch: u64, reason: impl Into<String>) -> bool {
        let mut state = self.lock();
        if !state.accept_audio_report(epoch) {
            return false;
        }
        let Some(current) = state.playhead.entry else {
            return false;
        };
        state.notify(Event::Failure {
            request_id: RequestId(0),
            reason: reason.into(),
        });
        let failed_http = state.playing.as_ref().is_some_and(|row| {
            row.track
                .key
                .uri
                .split_once(':')
                .is_some_and(|(scheme, _)| {
                    scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
                })
        });
        if failed_http {
            state.failed_http_attempts = state.failed_http_attempts.saturating_add(1);
        } else {
            state.failed_http_attempts = 0;
        }
        if state.restoring_saved || state.failed_http_attempts >= 3 {
            // Automatic startup and a broken-stream cascade never skip further.
            state.stop();
        } else {
            state.skip_failed(current);
        }
        state.changed();
        true
    }

    /// Stop after a playback failure that must not trigger automatic fallback.
    ///
    /// Keep the selection and queue unchanged. A subsequent Play retries the
    /// failed entry, if still present, without consuming the queue. A stale
    /// epoch or an already stopped player is left untouched.
    pub fn report_terminal_error(&self, epoch: u64, reason: impl Into<String>) -> bool {
        let mut state = self.lock();
        if !state.accept_audio_report(epoch) {
            return false;
        }
        let Some(current) = state.playhead.entry else {
            return false;
        };
        Self::stop_with_terminal_error(&mut state, current, reason.into());
        true
    }

    /// Fail a deferred, not-yet-ready plan only if it still matches the
    /// exact fresh intent required by report_fresh_plan_ready. A same-epoch
    /// Pause, accepted seek, or changed occurrence does not get an error
    /// from the superseded attempt. Never acknowledges readiness or consumes
    /// any queued entries; explicit Play can retry the same occurrence.
    pub fn report_fresh_plan_error(
        &self,
        epoch: u64,
        entry: EntryId,
        key: &TrackKey,
        reason: impl Into<String>,
    ) -> bool {
        let reason = reason.into();
        let mut state = self.lock();
        if !Self::matches_fresh_plan(&state, epoch, entry, key) {
            return false;
        }
        Self::stop_with_terminal_error(&mut state, entry, reason);
        true
    }

    fn stop_with_terminal_error(state: &mut State, entry: EntryId, reason: String) {
        let epoch = state.playhead.epoch;
        let attempted = state
            .signal_path
            .as_deref()
            .cloned()
            .unwrap_or_else(|| SignalPath {
                epoch,
                source: state.playhead.source_format,
                wire: state.playhead.wire_format,
                ..Default::default()
            });
        state.notify(Event::Failure {
            request_id: RequestId(0),
            reason: reason.clone(),
        });
        state.stop();
        state.signal_path_failure = Some(Arc::new(SignalPathFailure { attempted, reason }));
        state.terminal_retry = Some(entry);
        state.changed();
    }

    /// Preview an uninterrupted sequential continuation without consuming the queue.
    pub fn continuous_next(&self, current: EntryId) -> Option<Entry> {
        self.lock().continuous_next(current).cloned()
    }

    /// Preflight a cross-FILE CUE lead-in from one freshly resolved same-sheet
    /// preview containing the exact outgoing and incoming playlist rows.
    /// Call off the UI/audio threads. No playback or playlist state changes.
    ///
    /// A candidate belongs only to a natural completion of this epoch into
    /// the same sequential successor. Never use it for direct selection,
    /// manual Next, or after the playback/queue policy changes. Recheck the
    /// epoch, successor and opened source geometry before using the plan.
    /// The outgoing decoder's open descriptor must also match the plan's
    /// source revision via `CrossFileCuePrelude::matches_open_tail_source`.
    pub fn preflight_cross_file_cue_prelude(
        &self,
        preview: &CueReloadPreview,
        epoch: u64,
        current: EntryId,
        expected_next: EntryId,
    ) -> io::Result<Option<CrossFileCuePrelude>> {
        let generation = self.lock().seek_generation();
        let Some(plan) = preview.cross_file_candidate(epoch, generation, current, expected_next)
        else {
            return Ok(None);
        };
        let still_sequential = || {
            let state = self.lock();
            state.current_cue_intent(&plan) && state.sequential_cue_rows(&plan)
        };
        if !still_sequential() {
            return Ok(None);
        }
        preview.verify_measured_inputs()?;
        Ok(still_sequential().then_some(plan))
    }

    /// Latest accepted seek in this epoch, even if a subscriber missed its event.
    /// The generation starts at one. The target is exactly the Seeked position:
    /// frames relative to the current entry, not the start of its source file.
    pub fn latest_seek(&self, epoch: u64) -> Option<(u64, u64)> {
        let state = self.lock();
        state.latest_seek.filter(|_| state.playhead.epoch == epoch)
    }

    /// One locked producer-side admission decision. No media I/O or snapshot.
    pub fn allows_cross_file_cue(&self, plan: &CrossFileCuePrelude) -> bool {
        let state = self.lock();
        state.playhead.status != PlaybackStatus::Paused
            && state.current_cue_intent(plan)
            && state.sequential_cue_rows(plan)
    }

    /// Call only after the output confirms full drain of this plan. Check
    /// eligibility before EOF consumes the queue, then confirm the actual
    /// successor under the same lock. A queue pick of the same row is not
    /// an uninterrupted continuation. Never additionally call report_ended.
    pub fn complete_cross_file_cue(&self, plan: &CrossFileCuePrelude) -> CrossFileCueCompletion {
        let mut state = self.lock();
        if !state.current_cue_intent(plan) {
            return CrossFileCueCompletion::Stale;
        }
        if state.playhead.status == PlaybackStatus::Paused {
            return CrossFileCueCompletion::Paused;
        }
        let ordinary = state.sequential_cue_rows(plan);
        state.finish_current();
        let epoch = state.playhead.epoch;
        if ordinary
            && !state.from_queue
            && state
                .playing
                .as_ref()
                .is_some_and(|row| plan.matches_program(row))
        {
            CrossFileCueCompletion::Natural { epoch }
        } else {
            CrossFileCueCompletion::Other { epoch }
        }
    }

    /// Prepare the saved session at its previous position without beginning playback.
    pub fn resume_paused(&self) -> io::Result<bool> {
        self.resume_saved(true)
    }

    /// Restore the saved entry and offset on explicit request.
    ///
    /// Playing sessions buffer before starting; paused sessions and sessions from
    /// older versions without a saved mode stay paused. With `always_paused`, both
    /// modes stay paused. A missing entry leaves the player stopped.
    pub fn resume_saved(&self, always_paused: bool) -> io::Result<bool> {
        let mut state = self.lock();
        if state.closed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "player has shut down",
            ));
        }
        if state.playhead.status != PlaybackStatus::Stopped {
            return Ok(false);
        }
        let Some(saved) = state.resume else {
            return Ok(false);
        };
        let Some((_, entry)) = state.entry(saved.entry) else {
            state.resume = None;
            return Ok(false);
        };
        state.play(entry, true);
        state.restoring_saved = true;
        if always_paused || saved.paused {
            state.playhead.status = PlaybackStatus::Paused;
            state.paused_pending = true;
        }
        state.changed();
        Ok(true)
    }

    /// Publish the currently observed signal path for its active playback epoch.
    /// Unchanged observations are accepted without notifying subscribers.
    pub fn report_signal_path(&self, path: SignalPath) -> bool {
        let mut state = self.lock();
        if !state.accept_audio_report(path.epoch)
            || path.source.is_some_and(|format| format.validate().is_err())
            || path
                .wire
                .is_some_and(|wire| wire.rate == 0 || wire.channels == 0)
            || path.output.graph_rate_hz == Some(0)
            || path.expected_dop_rate_hz == Some(0)
            || path.alsa_route.is_some()
                && (path.backend != crate::SignalBackend::Alsa || path.wire.is_none())
            || path.dsp.is_some_and(|dsp| {
                path.wire.is_none_or(|wire| wire.is_passthrough()) || !dsp.valid()
            })
        {
            return false;
        }
        if state.signal_path.as_deref() != Some(&path) {
            state.signal_path = Some(Arc::new(path));
            state.changed();
        }
        true
    }

    /// Report the original decoder format, without codec evidence.
    pub fn report_source_format(&self, epoch: u64, format: Format) -> bool {
        self.report_decoded_source(epoch, format, None)
    }

    /// Report source facts from the accepted decoder before conversion,
    /// not from the output transport. `None` explicitly clears codec
    /// evidence; stale epochs or invalid pairs leave the snapshot untouched.
    pub fn report_decoded_source(
        &self,
        epoch: u64,
        format: Format,
        codec: Option<SourceCodec>,
    ) -> bool {
        self.report_decoded_source_with_bitrate(epoch, format, codec, None)
    }

    /// Include the whole-file average only for confirmed native FLAC from
    /// one regular descriptor. Other codecs and zero are unknown.
    pub fn report_decoded_source_with_bitrate(
        &self,
        epoch: u64,
        format: Format,
        codec: Option<SourceCodec>,
        source_file_kbps: Option<u32>,
    ) -> bool {
        let source_file_kbps = source_file_kbps.filter(|&rate| {
            rate > 0
                && codec == Some(SourceCodec::Flac)
                && matches!(format.encoding, Encoding::S32 { .. })
        });
        let encoding_matches = match codec {
            None => true,
            Some(SourceCodec::Tta) => matches!(format.encoding, Encoding::S32 { .. }),
            Some(SourceCodec::Dsd) => format.encoding == Encoding::DsdMsb,
            Some(_) => {
                matches!(format.encoding, Encoding::S32 { .. } | Encoding::F32)
            }
        };
        let mut state = self.lock();
        if !state.accept_audio_report(epoch) || format.validate().is_err() || !encoding_matches {
            return false;
        }
        let mut changed = state.playhead.source_format != Some(format)
            || state.playhead.source_codec != codec
            || state.playhead.source_file_kbps != source_file_kbps;
        state.playhead.source_format = Some(format);
        state.playhead.source_codec = codec;
        state.playhead.source_file_kbps = source_file_kbps;
        if let Some(path) = &mut state.signal_path {
            if path.source != Some(format) {
                Arc::make_mut(path).source = Some(format);
                changed = true;
            }
        }
        if changed {
            state.changed();
        }
        true
    }

    /// Report the accepted output transport format, or `None` after release.
    ///
    /// This does not change the source format or the playhead's time base.
    pub fn report_wire_format(&self, epoch: u64, format: Option<WireFormat>) -> bool {
        let mut state = self.lock();
        if !state.accept_audio_report(epoch)
            || format.is_some_and(|wire| wire.rate == 0 || wire.channels == 0)
        {
            return false;
        }
        let mut changed = state.playhead.wire_format != format;
        state.playhead.wire_format = format;
        if let Some(path) = &mut state.signal_path {
            let released = format.is_none()
                && (path.output != OutputDiagnostics::default()
                    || path.actual_sink.is_some()
                    || path.alsa_route.is_some()
                    || path.dsp.is_some());
            if path.wire != format || released {
                let path = Arc::make_mut(path);
                path.wire = format;
                path.output = OutputDiagnostics::default();
                path.actual_sink = None;
                path.alsa_route = None;
                path.dsp = None;
                changed = true;
            }
        }
        if changed {
            state.changed();
        }
        true
    }

    pub fn report_ready(
        &self,
        epoch: u64,
        rate_hz: u32,
        length_frames: Option<u64>,
        seekable: bool,
    ) -> bool {
        let mut state = self.lock();
        if !state.accept_audio_report(epoch) || rate_hz == 0 {
            return false;
        }
        Self::accept_ready(&mut state, rate_hz, length_frames, seekable);
        true
    }

    /// Acknowledge readiness for a new seekable plan that may apply deferred
    /// preferences. The caller has already checked the source and output.
    /// Unlike generic readiness, a same-epoch Pause (even after Play returned
    /// it to Buffering), seek, saved resume, or changed exact occurrence must
    /// not consume the new plan. Rejection leaves Core unchanged.
    pub fn report_fresh_plan_ready(
        &self,
        epoch: u64,
        entry: EntryId,
        key: &TrackKey,
        rate_hz: u32,
        length_frames: Option<u64>,
    ) -> bool {
        let mut state = self.lock();
        if rate_hz == 0 || !Self::matches_fresh_plan(&state, epoch, entry, key) {
            return false;
        }
        Self::accept_ready(&mut state, rate_hz, length_frames, true);
        true
    }

    fn matches_fresh_plan(state: &State, epoch: u64, entry: EntryId, key: &TrackKey) -> bool {
        !state.closed
            && state.playhead.epoch == epoch
            && state.playhead.entry == Some(entry)
            && state.playhead.status == PlaybackStatus::Buffering
            && !state.paused_pending
            && !state.restoring_saved
            && !state.playhead.seekable
            && state.playhead.position_frames == 0
            && state.latest_seek.is_none()
            && state
                .playing
                .as_ref()
                .is_some_and(|row| row.id == entry && &row.track.key == key)
            && state.entry_matching(entry, key).is_some()
    }

    fn accept_ready(state: &mut State, rate_hz: u32, length_frames: Option<u64>, seekable: bool) {
        state.failed.clear();
        state.restoring_saved = false;
        if state.playhead.status == PlaybackStatus::Buffering || state.paused_pending {
            let old_rate = state.playhead.rate_hz;
            state.history_from = state.history_from.map(|from| {
                if !seekable {
                    return 0;
                }
                // The backend may rebase a saved seek into a different decoder clock.
                // That position correction is not playback progress.
                let mapped = if old_rate == 0 || old_rate == rate_hz {
                    from
                } else {
                    u64::try_from(u128::from(from) * u128::from(rate_hz) / u128::from(old_rate))
                        .unwrap_or(u64::MAX)
                };
                length_frames.map_or(mapped, |len| mapped.min(len.saturating_sub(1)))
            });
        }
        state.playhead.rate_hz = rate_hz;
        state.playhead.length_frames = length_frames;
        state.playhead.seekable = seekable;
        state.paused_pending = false;
        if state.playhead.status == PlaybackStatus::Buffering {
            state.playhead.status = PlaybackStatus::Playing;
        }
        state.changed();
    }

    /// Monotonic revision for durable session state. Excludes transient
    /// playback-position ticks so background recovery does not rewrite disk.
    pub fn session_version(&self) -> u64 {
        self.lock().durable_version
    }

    pub fn report_position(&self, epoch: u64, frames: u64) -> bool {
        self.report_position_inner(epoch, frames, true)
    }

    /// Report a decoder cursor correction during setup, not accepted output.
    /// Position and existing history bookkeeping are unchanged, but a rebase
    /// does not issue a new-playback playlist-follow authorization.
    pub fn report_rebased_position(&self, epoch: u64, frames: u64) -> bool {
        self.report_position_inner(epoch, frames, false)
    }

    fn report_position_inner(&self, epoch: u64, frames: u64, progressed: bool) -> bool {
        let mut state = self.lock();
        if !state.accept_audio_report(epoch) {
            return false;
        }
        let position = state
            .playhead
            .length_frames
            .map_or(frames, |total| frames.min(total));
        let previous = state.playhead.position_frames;
        state.playhead.position_frames = position;
        if progressed {
            if frames == position {
                let audible = state
                    .playback_controls
                    .repeat_ab
                    .and_then(|range| range.b)
                    .map_or(position, |b| b.min(position));
                state.record_listen_progress(previous, audible);
            }
            state.note_playback_follow_progress(frames, position);
        } else if state.follow_pending_from.is_some() {
            state.follow_pending_from = Some(position);
        }
        if let Some(from) = state.history_from {
            if state.playhead.status != PlaybackStatus::Playing {
                state.history_from = Some(position);
            } else if position == frames && position > from {
                state.note_playback();
            }
        }
        // Off-RT fallback for transports without an exact submitted boundary.
        if progressed
            && state
                .playback_controls
                .repeat_ab
                .and_then(|range| range.b)
                .is_some_and(|b| previous < b && position >= b)
        {
            let generation = state.seek_generation();
            state.wrap_repeat_at(epoch, generation, position);
        }
        state.changed_transient();
        true
    }

    pub fn report_ended(&self, epoch: u64) -> bool {
        let mut state = self.lock();
        if !state.accept_audio_report(epoch) {
            return false;
        }
        state.finish_current();
        true
    }
}

impl Control for Player {
    fn try_command(&self, cmd: Command) -> Result<RequestId, BusyOrClosed> {
        let mut state = match self.state.try_lock() {
            Ok(lock) => lock,
            Err(TryLockError::WouldBlock) => return Err(BusyOrClosed::Busy),
            Err(TryLockError::Poisoned(poison)) => poison.into_inner(),
        };
        if state.closed {
            return Err(BusyOrClosed::Closed);
        }
        state.request_id = state.request_id.wrapping_add(1);
        let request_id = RequestId(state.request_id);
        match state.apply(cmd) {
            Ok(true) => state.changed(),
            Ok(false) => (),
            Err(error) => state.notify(Event::Failure {
                request_id,
                reason: error.to_string(),
            }),
        }
        Ok(request_id)
    }

    fn snapshot(&self) -> Arc<Snapshot> {
        Arc::new(self.lock().snapshot())
    }

    fn jump_to_current_track(
        &self,
        expected_epoch: u64,
        expected_entry: EntryId,
    ) -> io::Result<SessionFocus> {
        let mut state = self.lock();
        Self::ensure_open(&state)?;
        if state.playhead.epoch != expected_epoch
            || state.playhead.entry != Some(expected_entry)
            || state.playhead.status == PlaybackStatus::Stopped
        {
            return Err(bad(
                "playback changed before the current track could be located",
            ));
        }
        let playing = state
            .playing
            .as_ref()
            .filter(|playing| playing.id == expected_entry)
            .ok_or_else(|| bad("there is no current track"))?;
        let key = &playing.track.key;
        let (tab, _) = state.entry_matching(expected_entry, key).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "the current occurrence no longer belongs to a playlist",
            )
        })?;
        let activate = state.active != tab;
        let target = state
            .tabs
            .get_mut(&tab)
            .ok_or_else(|| bad("unknown playlist"))?;
        let mark = target.data.selected.as_ref() != [expected_entry];
        if mark {
            target.data.selected = Arc::from([expected_entry]);
        }
        state.note_view_intent();
        if activate || mark {
            state.active = tab;
            state.startup_focus = None;
            state.changed();
        }
        Ok(SessionFocus {
            tab,
            entry: expected_entry,
        })
    }

    fn sort_playlist_matching(
        &self,
        tab: PlaylistId,
        expected_revision: u64,
        sort: PlaylistSort,
    ) -> io::Result<u64> {
        let mut state = self.lock();
        Self::ensure_open(&state)?;
        if state.active != tab || state.editable(tab)?.data.revision != expected_revision {
            return Err(bad(
                "the active playlist changed; sort its current rows again",
            ));
        }
        if state.sort_playlist(tab, &sort)? {
            state.changed();
        }
        Ok(state.editable(tab)?.data.revision)
    }

    fn original_order(&self, tab: &TabSnapshot) -> Option<OriginalOrder> {
        Player::original_order(self, tab)
    }

    fn startup_focus(&self) -> Option<SessionFocus> {
        let state = self.lock();
        let focus = state.startup_focus?;
        let tab = state.tabs.get(&focus.tab)?;
        (!state.closed && state.active == focus.tab && tab.data.selected.contains(&focus.entry))
            .then_some(focus)
    }

    fn playback_follow_scope(&self, start: PlaybackFollowStart) -> Option<PlaybackFollowScope> {
        self.lock().playback_follow_scope(start)
    }

    fn follow_playback(
        &self,
        scope: &PlaybackFollowScope,
        cursor: bool,
        scroll: bool,
        allow_foreground: bool,
        has_foreground_view: bool,
    ) -> io::Result<PlaybackFollowApplied> {
        let mut state = self.lock();
        Self::ensure_open(&state)?;
        if state.playback_follow_scope(scope.start).as_ref() != Some(scope) {
            return Err(bad(
                "playback or playlist view changed before following the track",
            ));
        }
        let mut result = PlaybackFollowApplied {
            target: scope.target,
            revision: scope.revision,
            marks_changed: false,
            scroll_foreground: false,
            background_viewport_changed: false,
        };
        if let Some(started) = &mut state.started_follow {
            // Retain the informational marker for a delayed GTK paint
            // check, but never grant the same automatic mutation twice.
            started.available = false;
        }
        if scope.foreground && !allow_foreground {
            return Ok(result);
        }
        let tab = state
            .tabs
            .get_mut(&scope.target.tab)
            .ok_or_else(|| bad("unknown playlist"))?;
        if cursor && tab.data.selected.as_ref() != [scope.target.entry] {
            tab.data.selected = Arc::from([scope.target.entry]);
            result.marks_changed = true;
        }
        if scroll {
            if scope.foreground && has_foreground_view {
                result.scroll_foreground = true;
            } else {
                let intended = Some(PlaylistViewport {
                    anchor: scope.target.entry,
                    row_offset_per_mille: 0,
                });
                if tab.viewport != intended {
                    tab.viewport = intended;
                    result.background_viewport_changed = true;
                }
            }
        }
        if result.marks_changed {
            if state
                .startup_focus
                .is_some_and(|focus| focus.tab == scope.target.tab)
            {
                state.startup_focus = None;
            }
            state.changed();
        }
        Ok(result)
    }

    fn replace_playlist_marks(
        &self,
        tab: PlaylistId,
        revision: u64,
        expected: &[EntryId],
        marks: &[EntryId],
    ) -> io::Result<()> {
        if marks.len() > MAX_PLAYLIST_SELECTION_MARKS {
            return Err(bad("too many explicit playlist marks"));
        }
        let mut state = self.lock();
        Self::ensure_open(&state)?;
        if state.active != tab {
            return Err(bad(
                "the active playlist changed; select its current rows again",
            ));
        }
        // Marking a row is view state, not a playlist edit. Locked and
        // dynamic playlists are eligible for the same exact-view check.
        let tab = state
            .tabs
            .get_mut(&tab)
            .filter(|tab| tab.data.revision == revision && tab.data.selected.as_ref() == expected)
            .ok_or_else(|| bad("playlist rows or marks changed; select the current rows again"))?;
        if expected == marks {
            state.note_view_intent();
            return Ok(());
        }

        let selected = normalize_checked_marks(&tab.data.entries, marks)?;
        let changed = selected.as_ref() != expected;
        if changed {
            tab.data.selected = selected;
            state.startup_focus = None;
        }
        state.note_view_intent();
        if changed {
            state.changed();
        }
        Ok(())
    }

    fn can_edit_playback_queue(&self, tab: PlaylistId, expected_revision: u64) -> bool {
        let state = self.lock();
        !state.closed
            && state
                .checked_playback_queue_tab(tab, expected_revision)
                .is_ok()
    }

    fn edit_playback_queue(
        &self,
        tab: PlaylistId,
        expected_revision: u64,
        visible: &[EntryId],
        edit: PlaybackQueueEdit,
    ) -> io::Result<usize> {
        if visible.is_empty() || visible.len() > MAX_PLAYLIST_SELECTION_MARKS {
            return Err(bad("select valid playlist rows for the playback queue"));
        }
        let mut state = self.lock();
        Self::ensure_open(&state)?;
        let target = state.checked_playback_queue_tab(tab, expected_revision)?;
        if visible.len() > target.data.entries.len() {
            return Err(bad("a queued row no longer belongs to this playlist"));
        }
        if edit != PlaybackQueueEdit::Remove
            && visible.len()
                > MAX_INTERACTIVE_PLAYBACK_QUEUE
                    .saturating_sub(state.with_live_queue(|queue| queue.entries.len()))
        {
            return Err(bad("playback queue capacity is 100 entries"));
        }

        let mut wanted = HashSet::new();
        wanted
            .try_reserve(visible.len())
            .map_err(io::Error::other)?;
        if visible.iter().copied().any(|id| !wanted.insert(id)) {
            return Err(bad("playback queue action rows must be distinct"));
        }
        let found = target
            .data
            .entries
            .iter()
            .filter(|row| wanted.contains(&row.id))
            .take(wanted.len())
            .count();
        if found != wanted.len() {
            return Err(bad("a queued row no longer belongs to this playlist"));
        }

        let changed = match edit {
            PlaybackQueueEdit::PlayNext | PlaybackQueueEdit::PlayLater => {
                state
                    .queue
                    .try_reserve(visible.len())
                    .map_err(io::Error::other)?;
                state.prune_expired_queue_rows();
                if edit == PlaybackQueueEdit::PlayNext {
                    for id in visible.iter().rev() {
                        state.queue.push_front(*id);
                    }
                } else {
                    state.queue.extend(visible.iter().copied());
                }
                visible.len()
            }
            PlaybackQueueEdit::Remove => {
                let before = state.queue.len();
                state.queue.retain(|id| !wanted.contains(id));
                before - state.queue.len()
            }
        };
        if changed != 0 {
            state.invalidate_boundary();
            state.changed();
        }
        Ok(changed)
    }

    fn is_playlist_locked(&self, tab: PlaylistId) -> Option<bool> {
        self.playlist_locked(tab)
    }

    fn rename_playlist_matching(
        &self,
        tab: PlaylistId,
        expected_revision: u64,
        name: String,
    ) -> io::Result<()> {
        let trimmed = name.trim();
        if trimmed.is_empty() || trimmed.len() > 256 || name.chars().any(char::is_control) {
            return Err(bad(
                "playlist title must be nonempty, control-free, and at most 256 bytes",
            ));
        }
        let mut state = self.lock();
        Self::check_tab_action_revision(&state, tab, expected_revision)?;
        if state.editable(tab)?.data.title == trimmed {
            return Ok(());
        }
        Self::rename_tab_locked(&mut state, tab, trimmed.to_owned())
    }

    fn close_playlist_matching(
        &self,
        tab: PlaylistId,
        expected_revision: u64,
        discard: bool,
    ) -> io::Result<()> {
        let mut state = self.lock();
        Self::check_tab_action_revision(&state, tab, expected_revision)?;
        Self::close_tab_locked(&mut state, tab, discard)
    }

    fn playlist_viewport(
        &self,
        tab: PlaylistId,
        expected_revision: u64,
    ) -> Option<PlaylistViewport> {
        let state = self.lock();
        if state.closed {
            return None;
        }
        state
            .tabs
            .get(&tab)
            .filter(|tab| tab.data.revision == expected_revision)?
            .checked_viewport()
    }

    fn set_playlist_viewport(
        &self,
        tab: PlaylistId,
        expected_revision: u64,
        viewport: Option<PlaylistViewport>,
    ) -> io::Result<()> {
        let mut state = self.lock();
        Self::ensure_open(&state)?;
        let tab = state
            .tabs
            .get_mut(&tab)
            .filter(|tab| tab.data.revision == expected_revision)
            .ok_or_else(|| bad("playlist changed; cannot remember this view"))?;
        if viewport.is_some_and(|viewport| !tab.accepts_viewport(viewport)) {
            return Err(bad("playlist viewport has a missing row or invalid inset"));
        }
        tab.viewport = viewport;
        state.note_view_intent();
        Ok(())
    }

    fn recent_history(&self, limit: usize) -> Arc<[RecentTrack]> {
        Player::recent_history(self, limit)
    }

    fn subscribe(&self, capacity: usize) -> Receiver<Event> {
        let (tx, rx) = mpsc::sync_channel(capacity);
        self.lock().subscribers.push(tx);
        rx
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FollowFixture {
        player: Player,
        scope: PlaybackFollowScope,
        other: PlaylistId,
        sibling: EntryId,
        decoy: EntryId,
        prior_viewport: PlaylistViewport,
    }

    fn playback_follow_fixture(foreground: bool) -> io::Result<FollowFixture> {
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let rows = insert_named(&player, tab, &["same.flac", "same.flac"]);
        let sibling = rows[0];
        let exact = rows[1];
        let other = player.create_tab("Other")?;
        let decoy = insert_named(&player, other, &["same.flac"])[0];
        player.apply(Command::Select {
            tab,
            entries: vec![sibling],
        })?;
        player.apply(Command::PlayEntry(exact))?;
        player.apply(Command::Select {
            tab: other,
            entries: vec![decoy],
        })?;
        if foreground {
            player.apply(Command::Select {
                tab,
                entries: vec![sibling],
            })?;
        }
        player.enqueue(&[sibling, decoy])?;
        let epoch = player.snapshot().playhead.epoch;
        let revision = player.snapshot().tabs[0].revision;
        let prior_viewport = PlaylistViewport {
            anchor: sibling,
            row_offset_per_mille: 125,
        };
        player.set_playlist_viewport(tab, revision, Some(prior_viewport))?;

        assert!(player.snapshot().playback_follow_start.is_none());
        assert!(player.report_ready(epoch, 48_000, Some(48_000), true));
        assert!(player.report_position(epoch, 0));
        assert!(player.report_rebased_position(epoch, 100));
        assert!(player.report_position(epoch, 100));
        assert!(player.snapshot().playback_follow_start.is_none());
        assert!(player.report_position(epoch, 600));
        let start = player.snapshot().playback_follow_start.unwrap();
        assert_eq!(
            start,
            PlaybackFollowStart {
                epoch,
                entry: exact
            }
        );
        let scope = player.playback_follow_scope(start).unwrap();
        assert_eq!(scope.target, SessionFocus { tab, entry: exact });
        assert_eq!(scope.revision, revision);
        assert_eq!(scope.foreground, foreground);
        Ok(FollowFixture {
            player,
            scope,
            other,
            sibling,
            decoy,
            prior_viewport,
        })
    }

    #[test]
    fn playback_follow_marks_and_viewport_are_independent_on_a_background_tab() -> io::Result<()> {
        for (cursor, scroll) in [(false, false), (true, false), (false, true), (true, true)] {
            let FollowFixture {
                player,
                scope,
                other,
                sibling,
                decoy,
                prior_viewport,
            } = playback_follow_fixture(false)?;
            let before = player.snapshot();
            let undo = player.lock().undo.len();
            let history = player.history();
            let result = player.follow_playback(&scope, cursor, scroll, false, false)?;
            assert_eq!(result.target, scope.target);
            assert_eq!(result.marks_changed, cursor);
            assert_eq!(result.background_viewport_changed, scroll);
            assert!(!result.scroll_foreground);
            assert_eq!(result.revision, scope.revision);

            let after = player.snapshot();
            assert_eq!(after.active, Some(other));
            assert_eq!(after.tabs[1].selected.as_ref(), &[decoy]);
            assert_eq!(
                after.tabs[0].selected.as_ref(),
                &[if cursor { scope.target.entry } else { sibling }],
            );
            assert_eq!(
                player.playlist_viewport(scope.target.tab, scope.revision),
                Some(if scroll {
                    PlaylistViewport {
                        anchor: scope.target.entry,
                        row_offset_per_mille: 0,
                    }
                } else {
                    prior_viewport
                }),
            );
            assert_eq!(after.tabs[0].revision, scope.revision);
            assert_eq!(after.playhead, before.playhead);
            assert_eq!(after.queue, before.queue);
            assert_eq!(after.playback_follow_start, before.playback_follow_start);
            assert_eq!(player.lock().undo.len(), undo);
            assert_eq!(player.history().len(), history.len());
            assert_eq!(player.history()[0].entry.id, history[0].entry.id);
            assert_eq!(player.history()[0].timestamp, history[0].timestamp);
            assert!(player.playback_follow_scope(scope.start).is_none());
            assert!(player
                .follow_playback(&scope, true, true, true, true)
                .is_err());
        }
        Ok(())
    }

    #[test]
    fn playback_follow_distinguishes_visible_unmapped_and_busy_foreground() -> io::Result<()> {
        for (allow, mapped) in [(true, true), (true, false), (false, true)] {
            let FollowFixture {
                player,
                scope,
                sibling,
                prior_viewport,
                ..
            } = playback_follow_fixture(true)?;
            let before = player.snapshot();
            let result = player.follow_playback(&scope, true, true, allow, mapped)?;
            assert_eq!(result.marks_changed, allow);
            assert_eq!(result.scroll_foreground, allow && mapped);
            assert_eq!(result.background_viewport_changed, allow && !mapped);
            let after = player.snapshot();
            assert_eq!(after.active, before.active);
            assert_eq!(after.playhead, before.playhead);
            assert_eq!(
                after.tabs[0].selected.as_ref(),
                &[if allow { scope.target.entry } else { sibling }]
            );
            let expected = if allow && !mapped {
                PlaylistViewport {
                    anchor: scope.target.entry,
                    row_offset_per_mille: 0,
                }
            } else {
                prior_viewport
            };
            assert_eq!(
                player.playlist_viewport(scope.target.tab, scope.revision),
                Some(expected)
            );
            assert_eq!(after.playback_follow_start, Some(scope.start));
            assert!(player.playback_follow_scope(scope.start).is_none());
        }
        Ok(())
    }

    #[test]
    fn playback_follow_cannot_override_new_view_intent_or_seek() -> io::Result<()> {
        let FollowFixture {
            player,
            scope,
            sibling,
            prior_viewport,
            ..
        } = playback_follow_fixture(true)?;
        // An accepted explicit mark transaction is newer even if the
        // resulting set is identical to what was captured at song start.
        player.replace_playlist_marks(scope.target.tab, scope.revision, &[sibling], &[sibling])?;
        let before = player.snapshot();
        assert!(player
            .follow_playback(&scope, true, true, true, true)
            .is_err());
        assert_eq!(player.snapshot(), before);
        assert_eq!(
            player.playlist_viewport(scope.target.tab, scope.revision),
            Some(prior_viewport)
        );

        let FollowFixture {
            player,
            scope,
            prior_viewport,
            ..
        } = playback_follow_fixture(true)?;
        player.set_playlist_viewport(scope.target.tab, scope.revision, None)?;
        player.set_playlist_viewport(scope.target.tab, scope.revision, Some(prior_viewport))?;
        assert!(player
            .follow_playback(&scope, true, true, true, true)
            .is_err());

        let FollowFixture { player, scope, .. } = playback_follow_fixture(true)?;
        player.apply(Command::Seek {
            epoch: scope.start.epoch,
            target: SeekTarget::AbsoluteFrames(1_000),
        })?;
        assert!(player.snapshot().playback_follow_start.is_none());
        assert!(player.report_position(scope.start.epoch, 1_001));
        assert!(player.snapshot().playback_follow_start.is_none());
        assert!(player
            .follow_playback(&scope, true, true, true, true)
            .is_err());
        Ok(())
    }

    #[test]
    fn playback_follow_does_not_treat_restoring_a_saved_selection_as_a_new_start() -> io::Result<()>
    {
        let scratch = tempfile::tempdir()?;
        let path = scratch.path().join("session.json");
        let FollowFixture {
            player,
            other,
            decoy,
            ..
        } = playback_follow_fixture(false)?;
        player.save_session(&path)?;
        let resumed = Player::load_session(&path)?;
        assert!(resumed.snapshot().playback_follow_start.is_none());
        assert!(resumed.resume_saved(false)?);
        let epoch = resumed.snapshot().playhead.epoch;
        assert!(resumed.report_ready(epoch, 48_000, Some(48_000), true));
        assert!(resumed.report_position(epoch, 700));
        assert!(resumed.snapshot().playback_follow_start.is_none());
        assert_eq!(resumed.snapshot().active, Some(other));
        assert_eq!(resumed.snapshot().tabs[1].selected.as_ref(), &[decoy]);
        Ok(())
    }

    #[test]
    fn jump_marks_the_current_duplicate_in_its_tab_without_transport_side_effects() -> io::Result<()>
    {
        let player = Player::new();
        let control: &dyn Control = &player;
        let other = control.snapshot().active.unwrap();
        let decoy = insert_named(&player, other, &["same.flac"])[0];
        let tab = player.create_tab("Current")?;
        let ids = insert_named(&player, tab, &["same.flac", "same.flac"]);
        let exact = ids[1];

        player.apply(Command::PlayEntry(exact))?;
        let epoch = control.snapshot().playhead.epoch;
        assert!(player.report_ready(epoch, 48_000, Some(48_000), true));
        assert!(player.report_position(epoch, 600));
        player.enqueue(&[decoy, ids[0]])?;
        player.apply(Command::Pause)?;
        player.apply(Command::Select {
            tab,
            entries: vec![ids[0]],
        })?;
        player.apply(Command::Select {
            tab: other,
            entries: vec![decoy],
        })?;

        let before = control.snapshot();
        let undo_depth = player.lock().undo.len();
        let target = before.tabs.iter().find(|entry| entry.id == tab).unwrap();
        let viewport = PlaylistViewport {
            anchor: ids[0],
            row_offset_per_mille: 125,
        };
        control.set_playlist_viewport(tab, target.revision, Some(viewport))?;
        assert_eq!(target.entries[0].track.key, target.entries[1].track.key);
        assert_ne!(target.entries[0].id, target.entries[1].id);
        assert_eq!(before.playhead.status, PlaybackStatus::Paused);

        assert_eq!(
            control.jump_to_current_track(epoch, exact)?,
            SessionFocus { tab, entry: exact },
        );
        let after = control.snapshot();
        let selected = after.tabs.iter().find(|entry| entry.id == tab).unwrap();
        let untouched = after.tabs.iter().find(|entry| entry.id == other).unwrap();
        assert_eq!(after.active, Some(tab));
        assert_eq!(selected.selected.as_ref(), [exact]);
        assert_eq!(untouched.selected.as_ref(), [decoy]);
        assert_eq!(selected.revision, target.revision);
        assert!(Arc::ptr_eq(&selected.entries, &target.entries));
        assert_eq!(after.playhead, before.playhead);
        assert_eq!(after.queue, before.queue);
        assert_eq!(
            control.playlist_viewport(tab, target.revision),
            Some(viewport)
        );
        assert_eq!(player.lock().undo.len(), undo_depth);
        assert_eq!(
            player
                .history()
                .iter()
                .map(|row| row.entry.id)
                .collect::<Vec<_>>(),
            [exact],
        );
        control.jump_to_current_track(epoch, exact)?;
        assert_eq!(control.snapshot(), after);
        Ok(())
    }

    #[test]
    fn stale_jump_cannot_select_a_new_epoch_or_a_same_source_lookalike() -> io::Result<()> {
        let player = Player::new();
        let control: &dyn Control = &player;
        let other = control.snapshot().active.unwrap();
        let decoy = insert_named(&player, other, &["same.flac"])[0];
        let tab = player.create_tab("Current")?;
        let exact = insert_named(&player, tab, &["same.flac"])[0];
        player.apply(Command::PlayEntry(exact))?;
        let old_epoch = control.snapshot().playhead.epoch;
        player.apply(Command::PlayEntry(exact))?;
        player.apply(Command::Select {
            tab: other,
            entries: vec![decoy],
        })?;
        let current = control.snapshot();
        let epoch = current.playhead.epoch;
        assert_ne!(old_epoch, epoch);
        assert!(control.jump_to_current_track(old_epoch, exact).is_err());
        assert!(control.jump_to_current_track(epoch, decoy).is_err());
        assert_eq!(control.snapshot(), current);

        player.close_tab(tab, true)?;
        let detached = control.snapshot();
        // A playlist close can leave the active decoder playing an orphan.
        assert_eq!(detached.playhead.entry, Some(exact));
        assert_eq!(
            control
                .jump_to_current_track(detached.playhead.epoch, exact)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound,
        );
        assert_eq!(control.snapshot(), detached);
        player.apply(Command::Stop)?;
        let stopped = control.snapshot();
        assert!(control
            .jump_to_current_track(stopped.playhead.epoch, exact)
            .is_err());
        assert_eq!(control.snapshot(), stopped);
        Ok(())
    }

    #[test]
    fn checked_marks_do_not_change_transport_or_undo() -> io::Result<()> {
        let player = Player::new();
        let control: &dyn Control = &player;
        let tab = control.snapshot().active.unwrap();
        let ids = insert_named(&player, tab, &["same.flac", "same.flac", "third.flac"]);
        let other = player.create_tab("Other")?;
        let foreign = insert_named(&player, other, &["same.flac"])[0];
        player.apply(Command::Select {
            tab,
            entries: vec![ids[0], ids[2]],
        })?;
        player.enqueue(&[foreign, ids[1]])?;
        player.apply(Command::PlayEntry(ids[0]))?;

        let focus = SessionFocus { tab, entry: ids[0] };
        player.lock().startup_focus = Some(focus);
        let before = control.snapshot();
        let revision = before.tabs[0].revision;
        let expected = before.tabs[0].selected.as_ref();
        assert_eq!(expected, &[ids[0], ids[2]]);
        let undo_sizes = {
            let state = player.lock();
            (state.undo.len(), state.redo.len())
        };
        let events = control.subscribe(8);
        for (scope, stamp, read, write) in [
            (other, before.tabs[1].revision, &[][..], &[foreign][..]),
            (tab, revision.wrapping_add(1), expected, &[ids[1]][..]),
            (tab, revision, &[ids[2], ids[0]][..], &[ids[1]][..]),
            (tab, revision, &[ids[0], ids[0]][..], &[ids[1]][..]),
            (tab, revision, expected, &[ids[1], ids[1]][..]),
            (tab, revision, expected, &[ids[1], foreign][..]),
        ] {
            assert!(control
                .replace_playlist_marks(scope, stamp, read, write)
                .is_err());
        }
        control.replace_playlist_marks(tab, revision, expected, &[ids[2], ids[0]])?;
        assert_eq!(control.snapshot(), before);
        assert_eq!(control.startup_focus(), Some(focus));
        assert!(events.try_recv().is_err());

        control.replace_playlist_marks(tab, revision, expected, &[ids[1], ids[0]])?;
        let mut wanted = before.as_ref().clone();
        wanted.version = wanted.version.wrapping_add(1);
        let mut tabs = wanted.tabs.to_vec();
        tabs[0].selected = vec![ids[0], ids[1]].into();
        wanted.tabs = tabs.into();
        assert_eq!(control.snapshot().as_ref(), &wanted);
        // The focused row is still among the marks. A real edit must clear
        // the one-shot token, not merely hide it until the row is reselected.
        assert!(control.startup_focus().is_none());
        assert_eq!(
            events.try_recv().unwrap(),
            Event::Changed {
                version: wanted.version
            }
        );
        assert!(events.try_recv().is_err());
        assert!(control
            .replace_playlist_marks(tab, revision, expected, &[])
            .is_err());
        let state = player.lock();
        assert_eq!((state.undo.len(), state.redo.len()), undo_sizes);
        assert_eq!(state.startup_focus, None);
        Ok(())
    }

    #[test]
    fn checked_marks_beyond_the_tool_budget_persist_for_locked_and_smart_tabs() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("session.json");
        let player = Player::new();
        let control: &dyn Control = &player;
        let tab = control.snapshot().active.unwrap();
        let tracks = (0..=MAX_EXPLICIT_PLAYLIST_MARKS)
            .map(|n| ddb_playlist::uri_track(format!("/test/tape-{n}.flac")))
            .collect();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks,
        })?;
        player.set_playlist_rules(tab, true, false)?;
        let before = control.snapshot();
        let revision = before.tabs[0].revision;
        let ids: Vec<_> = before.tabs[0].entries.iter().map(|row| row.id).collect();
        assert!(control
            .replace_playlist_marks(tab, revision, &ids, &[])
            .is_err());
        let mut too_many_for_tab = ids.clone();
        too_many_for_tab.push(ids[0]);
        assert!(control
            .replace_playlist_marks(tab, revision, &[], &too_many_for_tab)
            .is_err());
        let locked_marks = ids.as_slice();
        control.replace_playlist_marks(tab, revision, &[], locked_marks)?;
        assert_eq!(control.snapshot().tabs[0].revision, revision);
        assert_eq!(control.snapshot().tabs[0].selected.as_ref(), locked_marks);

        let smart = player.create_smart_tab(crate::smart_playlist::Definition::new(
            "Jazz",
            r#"genre HAS "Jazz""#,
        )?)?;
        let token = player.smart_tab(smart).unwrap().token;
        let mut track = ddb_playlist::uri_track("/test/jazz.flac");
        track.tags.insert("genre".into(), vec!["Jazz".into()]);
        player.refresh_smart_tab(&token, 1, &[Arc::new(track)])?;
        let snap = control.snapshot();
        let smart_tab = snap.tabs.iter().find(|row| row.id == smart).unwrap();
        let marked = smart_tab.entries[0].id;
        control.replace_playlist_marks(smart, smart_tab.revision, &[], &[marked])?;
        player.save_session(&path)?;

        let restored = Player::load_session(&path)?;
        let snap = restored.snapshot();
        assert_eq!(snap.active, Some(smart));
        assert_eq!(snap.tabs[0].selected.as_ref(), locked_marks);
        assert_eq!(
            snap.tabs
                .iter()
                .find(|row| row.id == smart)
                .unwrap()
                .selected
                .as_ref(),
            &[marked],
        );
        assert_eq!(snap.playhead.status, PlaybackStatus::Stopped);
        assert_eq!(snap.queue.as_ref(), &[]);
        Ok(())
    }

    #[test]
    fn exact_large_marks_survive_crop_undo_and_saved_session_without_changing_active_tab(
    ) -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("session.json");
        let player = Player::new();
        let control: &dyn Control = &player;
        let tab = control.snapshot().active.unwrap();
        let other = player.create_tab("Other")?;
        // Identical sources deliberately make URI matching useless.
        let other_id = insert_named(&player, other, &["/test/same.flac"])[0];
        const MANY: usize = 100_000;
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![ddb_playlist::uri_track("/test/same.flac"); MANY],
        })?;
        let before = control.snapshot();
        let rows = &before.tabs[0];
        let revision = rows.revision;
        let ids: Vec<_> = rows.entries.iter().map(|entry| entry.id).collect();
        assert_eq!(before.active, Some(other));
        assert!(control
            .replace_playlist_marks(tab, revision, &[], &ids)
            .is_err());
        assert_eq!(control.snapshot(), before);

        player.apply(Command::Select {
            tab,
            entries: vec![],
        })?;
        let undo = player.lock().undo.len();
        let reversed: Vec<_> = ids.iter().rev().copied().collect();
        // Canonical fast path, then the unordered path must compare as a no-op.
        control.replace_playlist_marks(tab, revision, &[], &ids)?;
        let all = control.snapshot();
        assert_eq!(all.tabs[0].selected.as_ref(), ids.as_slice());
        control.replace_playlist_marks(tab, revision, &all.tabs[0].selected, &reversed)?;
        assert_eq!(control.snapshot(), all);
        assert_eq!(player.lock().undo.len(), undo);

        let mut foreign = reversed;
        foreign[0] = other_id;
        assert!(control
            .replace_playlist_marks(tab, revision, &ids, &foreign)
            .is_err());
        assert_eq!(control.snapshot(), all);

        let keep = &ids[..MANY - 1];
        control.replace_playlist_marks(tab, revision, &ids, keep)?;
        player.apply(Command::EditPlaylistSelection {
            tab,
            revision,
            marked: keep.to_vec(),
            disposition: PlaylistSelectionDisposition::KeepMarked,
        })?;
        let cropped = control.snapshot();
        assert_eq!(cropped.tabs[0].entries.len(), MANY - 1);
        assert_eq!(cropped.tabs[0].selected.as_ref(), keep);
        assert_eq!(player.lock().undo.len(), undo + 1);
        assert!(control
            .replace_playlist_marks(tab, revision, keep, &ids)
            .is_err());

        player.apply(Command::Undo)?;
        let restored = control.snapshot();
        assert_eq!(restored.tabs[0].entries.as_ref(), rows.entries.as_ref());
        assert_eq!(restored.tabs[0].selected.as_ref(), keep);
        assert_ne!(restored.tabs[0].revision, revision);
        player.apply(Command::Select {
            tab: other,
            entries: vec![other_id],
        })?;
        player.save_session(&path)?;

        let reloaded = Player::load_session(&path)?.snapshot();
        assert_eq!(reloaded.active, Some(other));
        assert_eq!(reloaded.tabs[0].entries.as_ref(), rows.entries.as_ref());
        assert_eq!(reloaded.tabs[0].selected.as_ref(), keep);
        assert_eq!(reloaded.tabs[1].selected.as_ref(), &[other_id]);
        assert!(reloaded.playhead.entry.is_none());
        assert!(reloaded.queue.is_empty());
        Ok(())
    }

    #[test]
    fn checked_header_sort_accepts_only_the_active_revision_and_reports_noops() -> io::Result<()> {
        let player = Player::new();
        let control: &dyn Control = &player;
        let tab = control.snapshot().active.unwrap();
        let ids = insert_named(&player, tab, &["Z.flac", "A.flac"]);
        let sort = || PlaylistSort::TitleFormat {
            expression: "%title%".into(),
            direction: SortDirection::Ascending,
        };
        let initial = control.snapshot();
        let revision = control.sort_playlist_matching(tab, initial.tabs[0].revision, sort())?;
        let after = control.snapshot();
        assert_eq!(revision, after.tabs[0].revision);
        assert_ne!(revision, initial.tabs[0].revision);
        assert_eq!(after.tabs[0].entries[0].id, ids[1]);
        assert_eq!(
            control.sort_playlist_matching(tab, revision, sort())?,
            revision
        );
        assert_eq!(control.snapshot(), after);
        assert!(control
            .sort_playlist_matching(tab, initial.tabs[0].revision, sort())
            .is_err());
        assert_eq!(control.snapshot(), after);

        let other = player.create_tab("Other tab")?;
        player.apply(Command::Select {
            tab: other,
            entries: vec![],
        })?;
        let inactive = control.snapshot();
        assert!(control
            .sort_playlist_matching(tab, revision, PlaylistSort::OriginalOrder)
            .is_err());
        assert_eq!(control.snapshot(), inactive);
        player.apply(Command::Select {
            tab,
            entries: vec![],
        })?;
        let revision =
            control.sort_playlist_matching(tab, revision, PlaylistSort::OriginalOrder)?;
        let original = control.snapshot();
        assert_eq!(original.tabs[0].revision, revision);
        assert_eq!(original.tabs[0].entries[0].id, ids[0]);
        Ok(())
    }

    #[test]
    fn opening_into_reused_tab_cannot_revive_an_old_checked_sort() -> io::Result<()> {
        let player = Player::new();
        let control: &dyn Control = &player;
        let tab = control.snapshot().active.unwrap();
        insert_named(&player, tab, &["Old.flac"]);
        let displayed = control.snapshot().tabs[0].revision;
        assert_eq!(displayed, 1);
        player.apply(Command::ClearPlaylist {
            tab,
            revision: displayed,
        })?;
        let cleared = control.snapshot().tabs[0].revision;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("replacement.json");
        std::fs::write(
            &path,
            br#"{"version":1,"tracks":[{"uri":"Z.flac"},{"uri":"A.flac"}]}"#,
        )?;
        assert_eq!(player.open_playlist(&path)?, tab);
        let reopened = control.snapshot();
        assert_eq!(reopened.tabs[0].revision, cleared + 1);
        let by_title = || PlaylistSort::TitleFormat {
            expression: "%title%".into(),
            direction: SortDirection::Ascending,
        };
        assert!(control
            .sort_playlist_matching(tab, displayed, by_title())
            .is_err());
        assert_eq!(control.snapshot(), reopened);
        let accepted =
            control.sort_playlist_matching(tab, reopened.tabs[0].revision, by_title())?;
        assert_eq!(control.snapshot().tabs[0].revision, accepted);
        player.apply(Command::Undo)?;
        let undone = control.snapshot().tabs[0].revision;
        assert_eq!(undone, accepted + 1);
        player.apply(Command::Redo)?;
        assert_eq!(control.snapshot().tabs[0].revision, undone + 1);
        Ok(())
    }

    fn loaded() -> (Player, PlaylistId, Vec<EntryId>) {
        let player = Player::new();
        let tab = PlaylistId(1);
        let tracks = ["a.flac", "b.flac", "a.flac"]
            .into_iter()
            .map(ddb_playlist::uri_track)
            .collect();
        player
            .apply(Command::Insert {
                tab,
                at: None,
                tracks,
            })
            .unwrap();
        let ids = player.snapshot().tabs[0]
            .entries
            .iter()
            .map(|x| x.id)
            .collect();
        (player, tab, ids)
    }

    #[test]
    fn multi_selection_order_follows_rows_through_edits_undo_and_session() -> io::Result<()> {
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let ids = insert_named(
            &player,
            tab,
            &["zebra.flac", "alpha.flac", "middle.flac", "alpha.flac"],
        );
        let [zebra, alpha, middle, duplicate] = ids.as_slice() else {
            panic!("expected four entries");
        };
        let (zebra, alpha, middle, duplicate) = (*zebra, *alpha, *middle, *duplicate);
        let background = player.create_tab("Other")?;
        let other = insert_named(&player, background, &["other.flac"])[0];
        player.apply(Command::PlayEntry(middle))?;
        let epoch = player.snapshot().playhead.epoch;
        assert!(player.report_ready(epoch, 44_100, Some(88_200), true));
        assert!(player.report_position(epoch, 6_123));
        player.enqueue(&[duplicate, zebra, zebra])?;
        player.apply(Command::Select {
            tab,
            entries: vec![duplicate, other, zebra, alpha, duplicate, EntryId(u64::MAX)],
        })?;
        let initial = player.snapshot();
        assert_eq!(
            initial.tabs[0].selected.as_ref(),
            &[zebra, alpha, duplicate]
        );
        assert!(initial.tabs[1].selected.is_empty());

        player.sort_playlist(tab, "%filename%", true)?;
        let sorted = player.snapshot();
        assert_eq!(
            sorted.tabs[0]
                .entries
                .iter()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            [alpha, duplicate, middle, zebra],
        );
        assert_eq!(sorted.tabs[0].selected.as_ref(), &[alpha, duplicate, zebra]);
        player.remove_entries(tab, &[duplicate])?;
        assert_eq!(player.snapshot().tabs[0].selected.as_ref(), &[alpha, zebra]);
        player.apply(Command::Undo)?;
        assert_eq!(player.snapshot().tabs[0].selected, sorted.tabs[0].selected);
        player.apply(Command::Undo)?;
        assert_eq!(player.snapshot().tabs[0].selected, initial.tabs[0].selected);
        player.apply(Command::Redo)?;
        let edited = player.snapshot();
        assert_eq!(edited.tabs[0].selected, sorted.tabs[0].selected);
        assert_eq!(edited.tabs[1], initial.tabs[1]);
        assert_eq!(edited.playhead, initial.playhead);
        assert_eq!(edited.playing, initial.playing);
        assert_eq!(edited.queue, initial.queue);

        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.json");
        player.save_session(&file)?;
        let mut session: serde_json::Value = serde_json::from_slice(&std::fs::read(&file)?)?;
        // Older saved sessions didn't normalize this field on load.
        session["tabs"][0]["selected"] =
            serde_json::json!([zebra.0, other.0, zebra.0, u64::MAX, duplicate.0, alpha.0]);
        std::fs::write(&file, serde_json::to_vec(&session)?)?;
        let loaded = Player::load_session(&file)?.snapshot();
        assert_eq!(loaded.tabs[0].entries, edited.tabs[0].entries);
        assert_eq!(loaded.tabs[0].selected, sorted.tabs[0].selected);
        assert_eq!(loaded.tabs[1].selected, edited.tabs[1].selected);
        assert_eq!(loaded.queue, initial.queue);
        assert_eq!(loaded.playhead.status, PlaybackStatus::Stopped);
        Ok(())
    }

    #[test]
    fn checked_queue_actions_keep_order_repeats_and_exact_same_source_identity() -> io::Result<()> {
        use PlaybackQueueEdit::*;
        let player = Player::new();
        let control: &dyn Control = &player;
        let other = control.snapshot().active.unwrap();
        let keep = insert_named(&player, other, &["same.flac"])[0];
        let other_revision = control.snapshot().tabs[0].revision;
        assert_eq!(
            control.edit_playback_queue(other, other_revision, &[keep], PlayLater)?,
            1
        );

        let tab = player.create_tab("Actual occurrences")?;
        let ids = insert_named(&player, tab, &["same.flac", "pivot.flac", "same.flac"]);
        player.set_playlist_rules(tab, true, false)?;
        player.apply(Command::PlayEntry(ids[2]))?;
        let epoch = control.snapshot().playhead.epoch;
        assert!(player.report_ready(epoch, 48_000, Some(48_000), true));
        assert!(player.report_position(epoch, 123));
        player.apply(Command::Select {
            tab,
            entries: vec![ids[1]],
        })?;
        let baseline = control.snapshot();
        let revision = baseline.tabs[1].revision;
        assert!(control.can_edit_playback_queue(tab, revision));
        assert!(!control.can_edit_playback_queue(other, other_revision));
        assert!(!control.can_edit_playback_queue(tab, revision.wrapping_add(1)));
        let history = player.history();
        let undo = player.lock().undo.len();

        assert_eq!(
            control.edit_playback_queue(tab, revision, &[ids[1], ids[0]], PlayLater)?,
            2
        );
        assert_eq!(
            control.edit_playback_queue(tab, revision, &[ids[0], ids[2]], PlayNext)?,
            2
        );
        assert_eq!(
            control.edit_playback_queue(tab, revision, &[ids[0]], PlayNext)?,
            1
        );
        assert_eq!(
            control.snapshot().queue.as_ref(),
            &[ids[0], ids[0], ids[2], keep, ids[1], ids[0]]
        );
        assert_eq!(
            control.edit_playback_queue(tab, revision, &[ids[0], ids[1]], Remove)?,
            4
        );
        let after = control.snapshot();
        assert_eq!(after.queue.as_ref(), &[ids[2], keep]);
        assert_eq!(after.active, baseline.active);
        assert_eq!(after.tabs, baseline.tabs);
        assert_eq!(after.playhead, baseline.playhead);
        assert_eq!(after.playing, baseline.playing);
        assert_eq!(player.lock().undo.len(), undo);
        assert_eq!(player.history().len(), history.len());
        assert_eq!(player.history()[0].entry.id, history[0].entry.id);
        assert_eq!(player.history()[0].timestamp, history[0].timestamp);
        assert_eq!(
            control.edit_playback_queue(tab, revision, &[ids[0]], Remove)?,
            0
        );
        assert_eq!(control.snapshot(), after);
        Ok(())
    }

    #[test]
    fn checked_queue_actions_refuse_stale_foreign_duplicate_or_over_budget_atomically(
    ) -> io::Result<()> {
        use PlaybackQueueEdit::*;
        let player = Player::new();
        let control: &dyn Control = &player;
        let other = control.snapshot().active.unwrap();
        let foreign = insert_named(&player, other, &["same.flac"])[0];
        let tab = player.create_tab("Queue candidates")?;
        let ids = insert_named(&player, tab, &["same.flac", "same.flac"]);
        player.enqueue(&[ids[0]; MAX_INTERACTIVE_PLAYBACK_QUEUE - 1])?;
        let before = control.snapshot();
        let revision = before.tabs[1].revision;
        for (scope, stamp, rows, action) in [
            (other, before.tabs[0].revision, &[foreign][..], PlayLater),
            (tab, revision.wrapping_add(1), &[ids[0]][..], Remove),
            (tab, revision, &[ids[0], foreign][..], Remove),
            (tab, revision, &[ids[0], ids[0]][..], Remove),
            (tab, revision, &ids[..], PlayNext),
            (tab, revision, &ids[..], PlayLater),
            (tab, revision, &[][..], Remove),
        ] {
            assert!(control
                .edit_playback_queue(scope, stamp, rows, action)
                .is_err());
            assert_eq!(control.snapshot(), before);
        }
        assert_eq!(
            control.edit_playback_queue(tab, revision, &[ids[1]], PlayNext)?,
            1
        );
        let full = control.snapshot();
        assert_eq!(full.queue.len(), MAX_INTERACTIVE_PLAYBACK_QUEUE);
        assert_eq!(full.queue[0], ids[1]);
        assert!(control
            .edit_playback_queue(tab, revision, &[ids[1]], PlayLater)
            .is_err());
        assert_eq!(control.snapshot(), full);

        // Existing programmatic/saved queues need not be trimmed on load;
        // removal is still safe when an old queue exceeds the legacy cap.
        player.enqueue(&[ids[1]])?;
        assert_eq!(
            control.edit_playback_queue(tab, revision, &[ids[1]], Remove)?,
            2
        );
        assert!(control.snapshot().queue.iter().all(|&id| id == ids[0]));
        assert_eq!(
            control.snapshot().queue.len(),
            MAX_INTERACTIVE_PLAYBACK_QUEUE - 1
        );

        let smart = player.create_smart_tab(crate::smart_playlist::Definition::new(
            "Dynamic",
            r#"genre HAS "Jazz""#,
        )?)?;
        let token = player.smart_tab(smart).unwrap().token;
        let mut track = ddb_playlist::uri_track("/test/jazz.flac");
        track.tags.insert("genre".into(), vec!["Jazz".into()]);
        player.refresh_smart_tab(&token, 1, &[Arc::new(track)])?;
        let dynamic = control.snapshot();
        let view = dynamic.tabs.iter().find(|tab| tab.id == smart).unwrap();
        assert!(!control.can_edit_playback_queue(smart, view.revision));
        assert!(control
            .edit_playback_queue(smart, view.revision, &[view.entries[0].id], PlayLater)
            .is_err());
        assert_eq!(control.snapshot(), dynamic);
        Ok(())
    }

    #[test]
    fn queue_numbering_and_capacity_ignore_undoable_missing_occurrences() -> io::Result<()> {
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let a = insert_named(&player, tab, &["a.flac"])[0];
        let other = player.create_tab("Other")?;
        let b = insert_named(&player, other, &["b.flac"])[0];
        player.enqueue(&[a, b, a])?;

        player.remove_entries(tab, &[a])?;
        assert_eq!(player.snapshot().queue.as_ref(), &[b]);
        player.apply(Command::Undo)?;
        assert_eq!(player.snapshot().queue.as_ref(), &[a, b, a]);
        player.apply(Command::Redo)?;
        assert_eq!(player.snapshot().queue.as_ref(), &[b]);
        assert!(player.remove_queue_position(0));
        assert!(player.snapshot().queue.is_empty());
        player.apply(Command::Undo)?;
        assert_eq!(player.snapshot().queue.as_ref(), &[a, a]);

        player.enqueue(&[a; MAX_INTERACTIVE_PLAYBACK_QUEUE])?;
        player.remove_entries(tab, &[a])?;
        let before = player.snapshot();
        assert!(before.queue.is_empty());
        assert_eq!(before.active, Some(other));
        let revision = before
            .tabs
            .iter()
            .find(|tab| tab.id == other)
            .unwrap()
            .revision;
        assert_eq!(
            player.edit_playback_queue(other, revision, &[b], PlaybackQueueEdit::PlayLater)?,
            1
        );
        let queued = player.snapshot();
        assert_eq!(queued.queue.as_ref(), &[b]);
        assert_eq!(queued.playhead, before.playhead);
        assert_eq!(queued.tabs, before.tabs);

        let dir = tempfile::tempdir()?;
        let session = dir.path().join("session.json");
        player.save_session(&session)?;
        assert_eq!(
            Player::load_session(&session)?.snapshot().queue.as_ref(),
            &[b]
        );
        player.apply(Command::Undo)?;
        let restored = player.snapshot();
        assert_eq!(restored.queue.len(), MAX_INTERACTIVE_PLAYBACK_QUEUE + 3);
        assert!(restored.queue[..restored.queue.len() - 1]
            .iter()
            .all(|id| *id == a));
        assert_eq!(restored.queue.last(), Some(&b));
        Ok(())
    }

    #[test]
    fn large_hidden_queue_prunes_only_expired_edits_and_reuses_the_live_projection(
    ) -> io::Result<()> {
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let ids = insert_named(&player, tab, &["retired.flac", "undoable.flac"]);
        let other = player.create_tab("Other")?;
        let b = insert_named(&player, other, &["b.flac"])[0];
        player.enqueue(&[ids[0]; MAX_INTERACTIVE_PLAYBACK_QUEUE + 1])?;
        player.enqueue(&[ids[1]; MAX_INTERACTIVE_PLAYBACK_QUEUE])?;
        player.remove_entries(tab, &[ids[0]])?;
        for index in 0..UNDO_LIMIT {
            player.rename_tab(other, format!("Other {index}"))?;
        }
        player.remove_entries(tab, &[ids[1]])?;
        assert!(player.snapshot().queue.is_empty());
        assert_eq!(
            player.lock().queue.len(),
            MAX_INTERACTIVE_PLAYBACK_QUEUE * 2 + 1
        );

        player.enqueue(&[b])?;
        assert_eq!(
            player.lock().queue.len(),
            MAX_INTERACTIVE_PLAYBACK_QUEUE + 1
        );
        let before = player.snapshot();
        assert_eq!(before.queue.as_ref(), &[b]);
        assert!(Arc::ptr_eq(&before.queue, &player.snapshot().queue));

        player.apply(Command::Undo)?;
        let restored = player.snapshot();
        assert_eq!(restored.queue.len(), MAX_INTERACTIVE_PLAYBACK_QUEUE + 1);
        assert!(restored.queue[..MAX_INTERACTIVE_PLAYBACK_QUEUE]
            .iter()
            .all(|id| *id == ids[1]));
        assert_eq!(restored.queue.last(), Some(&b));
        player.apply(Command::Redo)?;
        assert_eq!(player.snapshot().queue.as_ref(), &[b]);
        Ok(())
    }

    #[test]
    fn explicit_saved_resume_consumes_the_first_live_matching_queue_row() -> io::Result<()> {
        let (player, tab, ids) = loaded();
        player.enqueue(&[ids[0], ids[1], ids[2]])?;
        player.remove_entries(tab, &[ids[0]])?;
        player.lock().resume = Some(ResumePosition {
            entry: ids[1],
            position_frames: 88,
            rate_hz: 44_100,
            length_frames: None,
            paused: false,
        });
        assert_eq!(player.snapshot().queue.as_ref(), &[ids[1], ids[2]]);
        player.apply(Command::Play)?;
        let resumed = player.snapshot();
        assert_eq!(resumed.playhead.entry, Some(ids[1]));
        assert_eq!(resumed.playhead.position_frames, 88);
        assert_eq!(resumed.queue.as_ref(), &[ids[2]]);
        Ok(())
    }

    #[test]
    fn bulk_queue_validation_visits_each_row_at_most_once() {
        const ROWS: u64 = 2048;
        let requested = (1..=ROWS).rev().map(EntryId).collect::<Vec<_>>();
        let visits = std::cell::Cell::new(0_u64);
        let visible = || {
            (1..=ROWS)
                .map(EntryId)
                .inspect(|_| visits.set(visits.get() + 1))
        };
        assert!(all_queue_entries_exist(&requested, visible()));
        assert_eq!(visits.get(), ROWS);
        visits.set(0);
        assert!(all_queue_entries_exist(&[], visible()));
        assert_eq!(visits.get(), 0);
        assert!(all_queue_entries_exist(&[EntryId(3)], visible()));
        assert_eq!(visits.get(), 3);
        visits.set(0);
        assert!(!all_queue_entries_exist(
            &[EntryId(2), EntryId(ROWS + 1), EntryId(2)],
            visible()
        ));
        assert_eq!(visits.get(), ROWS);
    }

    #[test]
    fn enqueue_large_selection_is_exact_and_atomic_across_tabs() -> io::Result<()> {
        const PER_TAB: usize = 50_000;
        let player = Player::new();
        let first = player.snapshot().active.unwrap();
        let second = player.create_tab("Other occurrences")?;
        for tab in [first, second] {
            player.apply(Command::Insert {
                tab,
                at: None,
                tracks: vec![ddb_playlist::uri_track("same-source.flac"); PER_TAB],
            })?;
        }
        let back = player.snapshot();
        let current = back.tabs[0].entries[0].id;
        let already_queued = back.tabs[1].entries[0].id;
        player.apply(Command::PlayEntry(current))?;
        let epoch = player.snapshot().playhead.epoch;
        assert!(player.report_ready(epoch, 44_100, Some(88_200), true));
        assert!(player.report_position(epoch, 1234));
        player.apply(Command::Select {
            tab: first,
            entries: vec![current],
        })?;
        player.enqueue(&[already_queued])?;
        let before = player.snapshot();

        let mut requested: Vec<_> = before.tabs[1]
            .entries
            .iter()
            .rev()
            .zip(before.tabs[0].entries.iter().rev())
            .flat_map(|(right, left)| [right.id, left.id])
            .collect();
        let repeated = requested[0];
        requested.extend([repeated, already_queued]);

        requested.push(EntryId(u64::MAX));
        assert_eq!(
            player.enqueue(&requested).unwrap_err().to_string(),
            "unknown queue entry"
        );
        assert_eq!(player.snapshot(), before);
        requested.pop();

        player.enqueue(&requested)?;
        let after = player.snapshot();
        assert_eq!(after.queue[0], already_queued);
        assert_eq!(&after.queue[1..], requested);
        assert_eq!(after.active, before.active);
        assert_eq!(after.tabs, before.tabs);
        assert_eq!(after.playhead, before.playhead);
        assert_eq!(after.playing, before.playing);
        Ok(())
    }

    #[test]
    fn clear_playlist_confirmation_requires_the_same_active_tab_and_revision() -> io::Result<()> {
        let (player, tab, _) = loaded();
        let matching_revision = || player.snapshot().tabs[0].revision;
        let reject = |revision, reason: &str| {
            let prior = player.snapshot();
            let events = player.subscribe(2);
            let request_id = player
                .try_command(Command::ClearPlaylist { tab, revision })
                .unwrap();
            assert_eq!(
                events.try_recv().unwrap(),
                Event::Failure {
                    request_id,
                    reason: reason.into()
                }
            );
            assert!(events.try_recv().is_err());
            assert_eq!(player.snapshot(), prior);
        };

        let before_insert = matching_revision();
        insert_named(&player, tab, &["new.flac"]);
        reject(before_insert, "playlist changed; review before clearing");

        let before_sort = matching_revision();
        player.apply(Command::SortPlaylist {
            tab,
            sort: PlaylistSort::TitleFormat {
                expression: "%title%".into(),
                direction: SortDirection::Ascending,
            },
        })?;
        reject(before_sort, "playlist changed; review before clearing");

        player.create_tab("Other active tab")?;
        reject(
            matching_revision(),
            "active playlist changed; review before clearing",
        );

        player.apply(Command::Select {
            tab,
            entries: Vec::new(),
        })?;
        player.set_playlist_rules(tab, true, false)?;
        reject(matching_revision(), "playlist missing or locked");
        Ok(())
    }

    #[test]
    fn clear_playlist_is_one_undoable_edit_and_keeps_existing_transport_policy() -> io::Result<()> {
        let (player, tab, ids) = loaded();
        let other = player.create_tab("Other occurrences")?;
        let queued = insert_named(&player, other, &["other.flac"])[0];
        player.apply(Command::PlayEntry(ids[0]))?;
        let epoch = player.snapshot().playhead.epoch;
        assert!(player.report_ready(epoch, 44_100, Some(88_200), true));
        assert!(player.report_position(epoch, 12_345));
        player.apply(Command::Select {
            tab,
            entries: vec![ids[2], ids[0]],
        })?;
        player.apply(Command::SetLoop(LoopMode::Playlist))?;
        player.apply(Command::SetStopAfter(StopAfter::Queue))?;
        player.set_stop_after_policy(StopAfterPolicy {
            queue_once: false,
            ..StopAfterPolicy::default()
        });
        player.enqueue(&[ids[1], queued, queued])?;
        let folder = tempfile::tempdir()?;
        let stored = folder.path().join("original.json");
        player.save_playlist(tab, Some(&stored), false, false)?;
        let file_bytes = std::fs::read(&stored)?;

        let prior = player.snapshot();
        let undo_len = player.lock().undo.len();
        let events = player.subscribe(2);
        let active_tab = &prior.tabs[0];
        player
            .try_command(Command::ClearPlaylist {
                tab,
                revision: active_tab.revision,
            })
            .unwrap();
        let cleared = player.snapshot();
        assert_eq!(cleared.version, prior.version.wrapping_add(1));
        assert_eq!(
            events.try_recv().unwrap(),
            Event::Changed {
                version: cleared.version
            }
        );
        assert!(events.try_recv().is_err());
        assert_eq!(player.lock().undo.len(), undo_len + 1);
        assert!(cleared.tabs[0].entries.is_empty() && cleared.tabs[0].selected.is_empty());
        assert_eq!(
            cleared.tabs[0].revision,
            active_tab.revision.wrapping_add(1)
        );
        assert_eq!(cleared.tabs[1], prior.tabs[1]);
        assert_eq!(cleared.active, prior.active);
        assert_eq!(cleared.playing, prior.playing);
        assert_eq!(cleared.playhead, prior.playhead);
        assert_eq!(cleared.queue.as_ref(), &[queued, queued]);
        assert_eq!(cleared.loop_mode, prior.loop_mode);
        assert_eq!(cleared.stop_after, prior.stop_after);
        assert_eq!(cleared.stop_after_policy, prior.stop_after_policy);
        assert_eq!(player.playlist_path(tab), Some(stored.clone()));
        assert!(player.playlist_dirty(tab)?);

        player.apply(Command::Undo)?;
        let undone = player.snapshot();
        assert_eq!(undone.tabs[0].entries, active_tab.entries);
        assert_eq!(undone.tabs[0].selected, active_tab.selected);
        assert_eq!(undone.tabs[1], prior.tabs[1]);
        assert_eq!(undone.playhead, prior.playhead);
        assert_eq!(undone.queue, prior.queue);
        assert!(!player.playlist_dirty(tab)?);

        player.apply(Command::Redo)?;
        assert!(player.report_position(epoch, 20_000));
        assert!(player.report_ended(epoch));
        let advanced = player.snapshot();
        assert_eq!(advanced.playhead.entry, Some(queued));
        assert_eq!(advanced.queue.as_ref(), &[queued]);
        assert_eq!(advanced.tabs[1], prior.tabs[1]);
        assert_eq!(advanced.stop_after, StopAfter::Queue);
        assert_eq!(std::fs::read(stored)?, file_bytes);
        Ok(())
    }

    #[test]
    fn remove_and_crop_use_visual_occurrences_not_core_selection_or_duplicate_sources(
    ) -> io::Result<()> {
        use PlaylistSelectionDisposition::{KeepMarked, RemoveMarked};

        let (player, tab, ids) = loaded();
        let other = player.create_tab("Independent tab")?;
        let queued = insert_named(&player, other, &["different.flac"])[0];
        player.apply(Command::PlayEntry(ids[1]))?;
        let epoch = player.snapshot().playhead.epoch;
        assert!(player.report_ready(epoch, 48_000, Some(144_000), true));
        assert!(player.report_position(epoch, 15_000));
        player.apply(Command::Select {
            tab,
            entries: vec![ids[2]],
        })?;
        player.apply(Command::SetStopAfter(StopAfter::Entry(ids[1])))?;
        player.enqueue(&[ids[0], queued, ids[2]])?;
        let dir = tempfile::tempdir()?;
        let original = dir.path().join("playlist.json");
        player.save_playlist(tab, Some(&original), false, false)?;
        let file_bytes = std::fs::read(&original)?;
        let prior = player.snapshot();
        let active = &prior.tabs[0];
        assert_eq!(active.entries[0].track.key, active.entries[2].track.key);
        assert_ne!(ids[0], ids[2]);

        for (disposition, marked, expect) in [
            (RemoveMarked, vec![ids[0]], vec![ids[1], ids[2]]),
            (KeepMarked, vec![ids[2], ids[0]], vec![ids[0], ids[2]]),
        ] {
            let open = player.snapshot();
            let histories = player.lock().undo.len();
            let request = Command::EditPlaylistSelection {
                tab,
                revision: open.tabs[0].revision,
                marked,
                disposition,
            };
            let events = player.subscribe(2);
            player.try_command(request).unwrap();
            let edited = player.snapshot();
            assert_eq!(
                events.try_recv().unwrap(),
                Event::Changed {
                    version: edited.version
                }
            );
            assert!(events.try_recv().is_err());
            assert_eq!(player.lock().undo.len(), histories + 1);
            assert_eq!(
                edited.tabs[0]
                    .entries
                    .iter()
                    .map(|row| row.id)
                    .collect::<Vec<_>>(),
                expect
            );
            for survivor in edited.tabs[0].entries.iter() {
                let old_row = active
                    .entries
                    .iter()
                    .find(|row| row.id == survivor.id)
                    .unwrap();
                assert!(Arc::ptr_eq(&survivor.track, &old_row.track));
            }
            assert_eq!(edited.tabs[0].selected, active.selected);
            assert_eq!(edited.tabs[1], prior.tabs[1]);
            assert_eq!(edited.active, prior.active);
            assert_eq!(edited.playhead, prior.playhead);
            assert_eq!(edited.playing, prior.playing);
            let expected_queue = if disposition == RemoveMarked {
                vec![queued, ids[2]]
            } else {
                prior.queue.to_vec()
            };
            assert_eq!(edited.queue.as_ref(), expected_queue.as_slice());
            assert_eq!(edited.stop_after, prior.stop_after);
            assert_eq!(player.playlist_path(tab), Some(original.clone()));
            assert!(player.playlist_dirty(tab)?);

            player.apply(Command::Undo)?;
            assert_eq!(player.snapshot().tabs[0].entries, active.entries);
            assert_eq!(player.snapshot().tabs[0].selected, active.selected);
            assert!(!player.playlist_dirty(tab)?);
        }

        let before_noop = player.snapshot();
        let events = player.subscribe(2);
        player
            .try_command(Command::EditPlaylistSelection {
                tab,
                revision: before_noop.tabs[0].revision,
                marked: ids.to_vec(),
                disposition: KeepMarked,
            })
            .unwrap();
        assert_eq!(player.snapshot(), before_noop);
        assert!(events.try_recv().is_err());
        player.apply(Command::Redo)?;
        assert_eq!(
            player.snapshot().tabs[0]
                .entries
                .iter()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            [ids[0], ids[2]]
        );
        assert_eq!(std::fs::read(&original)?, file_bytes);
        Ok(())
    }

    #[test]
    fn visual_membership_edit_refuses_bad_or_stale_marks_before_any_mutation() -> io::Result<()> {
        let (player, tab, ids) = loaded();
        let other = player.create_tab("Other rows")?;
        let foreign = insert_named(&player, other, &["foreign.flac"])[0];
        let revision = || player.snapshot().tabs[0].revision;
        let reject = |expected_revision, marks: Vec<EntryId>, reason: &str| {
            let before = player.snapshot();
            let undo = player.lock().undo.len();
            let events = player.subscribe(2);
            let request_id = player
                .try_command(Command::EditPlaylistSelection {
                    tab,
                    revision: expected_revision,
                    marked: marks,
                    disposition: PlaylistSelectionDisposition::KeepMarked,
                })
                .unwrap();
            assert_eq!(
                events.try_recv().unwrap(),
                Event::Failure {
                    request_id,
                    reason: reason.into()
                }
            );
            assert!(events.try_recv().is_err());
            assert_eq!(player.snapshot(), before);
            assert_eq!(player.lock().undo.len(), undo);
        };

        reject(
            revision(),
            vec![ids[0]],
            "active playlist changed; review the marked rows again",
        );
        player.apply(Command::Select {
            tab,
            entries: Vec::new(),
        })?;
        reject(
            revision(),
            Vec::new(),
            "mark one or more playlist rows first",
        );
        reject(
            revision(),
            vec![ids[0], ids[0]],
            "marked playlist rows must be distinct",
        );
        reject(
            revision(),
            vec![ids[0], foreign],
            "a marked row no longer belongs to this playlist",
        );
        reject(
            revision(),
            vec![ids[0]; MAX_PLAYLIST_SELECTION_MARKS + 1],
            "too many marked playlist rows",
        );

        let before_insert = revision();
        insert_named(&player, tab, &["added.flac"]);
        reject(
            before_insert,
            vec![ids[0]],
            "playlist changed; review the marked rows again",
        );
        let before_sort = revision();
        player.sort_playlist(tab, "%title%", true)?;
        reject(
            before_sort,
            vec![ids[0]],
            "playlist changed; review the marked rows again",
        );
        player.set_playlist_rules(tab, true, false)?;
        reject(revision(), vec![ids[0]], "playlist missing or locked");
        Ok(())
    }

    #[test]
    fn visual_crop_retains_stable_order_for_large_reverse_order_marks() -> io::Result<()> {
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![ddb_playlist::uri_track("same.flac"); 100_000],
        })?;
        let before = player.snapshot();
        let rows = &before.tabs[0].entries;
        let expected: Vec<_> = rows.iter().step_by(2).map(|row| row.id).collect();
        player.apply(Command::EditPlaylistSelection {
            tab,
            revision: before.tabs[0].revision,
            marked: expected.iter().rev().copied().collect(),
            disposition: PlaylistSelectionDisposition::KeepMarked,
        })?;
        assert_eq!(
            player.snapshot().tabs[0]
                .entries
                .iter()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            expected
        );
        player.apply(Command::Undo)?;
        assert_eq!(player.snapshot().tabs[0].entries, *rows);
        Ok(())
    }

    #[test]
    fn clearing_an_empty_playlist_does_not_publish_changes_or_discard_redo() -> io::Result<()> {
        let (player, tab, _) = loaded();
        let initially = player.snapshot().tabs[0].entries.clone();
        player.apply(Command::Undo)?;
        let prior = player.snapshot();
        assert!(prior.tabs[0].entries.is_empty());
        let events = player.subscribe(2);
        let command = Command::ClearPlaylist {
            tab,
            revision: prior.tabs[0].revision,
        };
        player.apply(command.clone())?;
        player.try_command(command).unwrap();
        assert!(events.try_recv().is_err());
        assert_eq!(player.snapshot(), prior);
        player.apply(Command::Redo)?;
        assert_eq!(player.snapshot().tabs[0].entries, initially);
        Ok(())
    }

    #[test]
    fn stopped_output_intent_serializes_one_pure_commit_without_changing_core() -> io::Result<()> {
        use std::cell::Cell;

        struct DropCheck<'a> {
            player: &'a Player,
            drops_outside_lock: &'a Cell<usize>,
        }

        impl Drop for DropCheck<'_> {
            fn drop(&mut self) {
                assert!(self.player.state.try_lock().is_ok());
                self.drops_outside_lock
                    .set(self.drops_outside_lock.get() + 1);
            }
        }

        let (player, tab, ids) = loaded();
        player.apply(Command::Select {
            tab,
            entries: vec![ids[2]],
        })?;
        player.enqueue(&[ids[2], ids[1]])?;
        let before = player.snapshot();
        let request = player.lock().request_id;
        let events = player.subscribe(4);
        let epoch = before.playhead.epoch;
        let drops = Cell::new(0);
        let mut prepared = Some("new output");
        let mut selected = "old output";
        let mut publications = 0;
        let selected_owner = DropCheck {
            player: &player,
            drops_outside_lock: &drops,
        };
        let stopped = player.capture_stopped_output_intent(epoch)?;
        let retired = stopped.commit(|| {
            publications += 1;
            selected = prepared
                .take()
                .expect("the prepared owner was still available");
            selected_owner
        })?;
        assert_eq!(publications, 1);
        assert_eq!(selected, "new output");
        assert!(prepared.is_none());
        assert_eq!(drops.get(), 0);
        assert_eq!(player.snapshot(), before);
        assert_eq!(player.lock().request_id, request);
        assert!(events.try_recv().is_err());
        drop(retired);
        assert_eq!(drops.get(), 1);

        // Also ensure rejecting a caller-owned pending preparation retains
        // it without moving or dropping it under Core's lock.
        let stopped = player.capture_stopped_output_intent(epoch)?;
        player.apply(Command::Stop)?;
        let mut still_pending = Some(DropCheck {
            player: &player,
            drops_outside_lock: &drops,
        });
        assert!(stopped.commit(|| still_pending.take().unwrap()).is_err());
        assert!(still_pending.is_some());
        assert_eq!(drops.get(), 1);
        drop(still_pending);
        assert_eq!(drops.get(), 2);
        Ok(())
    }

    #[test]
    fn stopped_output_intent_rejects_new_transport_epochs_and_shutdown() -> io::Result<()> {
        let (player, _, ids) = loaded();
        let stopped_epoch = player.snapshot().playhead.epoch;
        assert!(matches!(
            player.capture_stopped_output_intent(stopped_epoch.wrapping_add(1)),
            Err(error) if error.kind() == io::ErrorKind::InvalidInput
        ));

        for commands in [
            vec![Command::Stop],
            vec![Command::PlayEntry(ids[2]), Command::Stop],
        ] {
            let old = player.snapshot();
            assert_eq!(old.playhead.status, PlaybackStatus::Stopped);
            let intent = player.capture_stopped_output_intent(old.playhead.epoch)?;
            for command in commands {
                player.apply(command)?;
            }
            let newer = player.snapshot();
            let events = player.subscribe(4);
            assert_eq!(newer.playhead.status, PlaybackStatus::Stopped);
            assert_ne!(newer.playhead.epoch, old.playhead.epoch);
            assert!(matches!(
                intent.commit::<()>(|| panic!("a newer Stop supersedes this output Apply")),
                Err(error) if error.kind() == io::ErrorKind::InvalidInput
            ));
            assert_eq!(player.snapshot(), newer);
            assert!(events.try_recv().is_err());
        }

        player.apply(Command::PlayEntry(ids[0]))?;
        assert!(matches!(
            player.capture_stopped_output_intent(player.snapshot().playhead.epoch),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock
        ));
        player.apply(Command::Stop)?;
        let intent = player.capture_stopped_output_intent(player.snapshot().playhead.epoch)?;
        player.apply(Command::Shutdown)?;
        assert_eq!(player.snapshot().playhead.status, PlaybackStatus::Stopped);
        assert!(matches!(
            intent.commit::<()>(|| panic!("shutdown is not a stopped playback authorization")),
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe
        ));
        assert!(matches!(
            player.capture_stopped_output_intent(player.snapshot().playhead.epoch),
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe
        ));
        Ok(())
    }

    #[test]
    fn fresh_plan_ready_does_not_consume_pause_in_the_same_epoch() -> io::Result<()> {
        let (player, _, ids) = loaded();
        player.apply(Command::PlayEntry(ids[0]))?;
        player.enqueue(&[ids[2], ids[1]])?;
        let before_open_ready = player.snapshot();
        let epoch = before_open_ready.playhead.epoch;
        let key = &before_open_ready.playing.as_ref().unwrap().key;
        assert_eq!(before_open_ready.playhead.status, PlaybackStatus::Buffering);

        // Deterministically place Pause after a plausible worker pre-check
        // and before the Core acknowledgement takes its lock.
        player.apply(Command::Pause)?;
        let paused = player.snapshot();
        let events = player.subscribe(8);
        assert_eq!(paused.playhead.epoch, epoch);
        assert_eq!(paused.playhead.status, PlaybackStatus::Paused);
        assert!(!player.report_fresh_plan_ready(epoch, ids[0], key, 48_000, Some(96_000)));
        assert_eq!(player.snapshot(), paused);
        assert!(events.try_recv().is_err());

        // Play changes the visible state back to Buffering but does not
        // erase the pending Pause marker from this unready transport.
        player.apply(Command::Play)?;
        let toggled = player.snapshot();
        assert_eq!(toggled.playhead.epoch, epoch);
        assert_eq!(toggled.playhead.status, PlaybackStatus::Buffering);
        assert!(!player.report_fresh_plan_ready(epoch, ids[0], key, 48_000, Some(96_000)));
        assert_eq!(player.snapshot(), toggled);

        // Generic readiness still permits the normal fallback decoder to
        // become seekable without making a paused plan start playing.
        player.apply(Command::Pause)?;
        assert!(player.report_ready(epoch, 44_100, Some(88_200), true));
        let generic = player.snapshot();
        assert_eq!(generic.playhead.status, PlaybackStatus::Paused);
        assert_eq!(generic.playhead.rate_hz, 44_100);
        assert!(generic.playhead.seekable);
        assert_eq!(generic.queue.as_ref(), &[ids[2], ids[1]]);
        Ok(())
    }

    #[test]
    fn fresh_plan_ready_checks_exact_live_occurrence_key_and_initial_cursor() -> io::Result<()> {
        let (player, tab, ids) = loaded();
        player.apply(Command::PlayEntry(ids[0]))?;
        player.enqueue(&[ids[2]])?;
        let buffering = player.snapshot();
        let epoch = buffering.playhead.epoch;
        let source = buffering.playing.as_ref().unwrap();
        let key = &source.key;
        assert_eq!(&buffering.tabs[0].entries[2].track.key, key);

        assert!(!player.report_fresh_plan_ready(epoch, ids[2], key, 48_000, None));
        assert!(!player.report_fresh_plan_ready(
            epoch,
            ids[0],
            &buffering.tabs[0].entries[1].track.key,
            48_000,
            None,
        ));
        assert!(!player.report_fresh_plan_ready(epoch, ids[0], key, 0, None));
        assert!(!player.report_fresh_plan_ready(epoch.wrapping_add(1), ids[0], key, 48_000, None));
        assert_eq!(player.snapshot(), buffering);

        assert!(player.report_rebased_position(epoch, 12));
        let shifted = player.snapshot();
        assert!(!player.report_fresh_plan_ready(epoch, ids[0], key, 48_000, None));
        assert_eq!(player.snapshot(), shifted);
        assert!(player.report_rebased_position(epoch, 0));

        // The already loaded row still has the old key, while a playlist
        // refresh kept the same occurrence ID but replaced its range.
        {
            let mut state = player.lock();
            let mut replacement = source.as_ref().clone();
            replacement.key.range.start += 1;
            state
                .tabs
                .get_mut(&tab)
                .unwrap()
                .refresh_tracks(&BTreeMap::from([(ids[0], Arc::new(replacement))]));
            state.changed();
        }
        let changed_key = player.snapshot();
        assert_eq!(&changed_key.playing.as_ref().unwrap().key, key);
        assert!(!player.report_fresh_plan_ready(epoch, ids[0], key, 48_000, None));
        assert_eq!(player.snapshot(), changed_key);

        player.apply(Command::PlayEntry(ids[2]))?;
        let fresh = player.snapshot();
        let fresh_epoch = fresh.playhead.epoch;
        let events = player.subscribe(8);
        assert!(player.report_fresh_plan_ready(fresh_epoch, ids[2], key, 48_000, Some(96_000)));
        let ready = player.snapshot();
        assert_eq!(ready.playhead.status, PlaybackStatus::Playing);
        assert_eq!(ready.playhead.rate_hz, 48_000);
        assert_eq!(ready.playhead.length_frames, Some(96_000));
        assert!(ready.playhead.seekable);
        assert_eq!(ready.queue, fresh.queue);
        assert_eq!(
            events.try_recv(),
            Ok(Event::Changed {
                version: ready.version
            })
        );
        player.apply(Command::Seek {
            epoch: fresh_epoch,
            target: SeekTarget::AbsoluteFrames(0),
        })?;
        assert!(!player.report_fresh_plan_ready(fresh_epoch, ids[2], key, 48_000, None));
        Ok(())
    }

    #[test]
    fn fresh_plan_error_rejects_pause_or_seek_and_preserves_exact_terminal_retry() -> io::Result<()>
    {
        let (player, tab, ids) = loaded();
        player.apply(Command::PlayEntry(ids[0]))?;
        player.apply(Command::Select {
            tab,
            entries: vec![ids[0]],
        })?;
        player.enqueue(&[ids[2], ids[1]])?;
        let precheck = player.snapshot();
        let old_epoch = precheck.playhead.epoch;
        let key = &precheck.playing.as_ref().unwrap().key;

        // Simulate the failed setup returning just after a same-epoch Pause.
        player.apply(Command::Pause)?;
        let paused = player.snapshot();
        let events = player.subscribe(8);
        assert_eq!(paused.playhead.epoch, old_epoch);
        assert!(!player.report_fresh_plan_error(old_epoch, ids[0], key, "stale FIR error"));
        assert_eq!(player.snapshot(), paused);
        assert!(events.try_recv().is_err());

        player.apply(Command::Play)?;
        let unpaused_but_pending = player.snapshot();
        assert_eq!(
            unpaused_but_pending.playhead.status,
            PlaybackStatus::Buffering
        );
        assert!(!player.report_fresh_plan_error(old_epoch, ids[0], key, "unready pause"));
        assert_eq!(player.snapshot(), unpaused_but_pending);

        // A same-position accepted seek also retires a fresh setup's authority.
        assert!(player.report_ready(old_epoch, 44_100, Some(88_200), true));
        player.apply(Command::Seek {
            epoch: old_epoch,
            target: SeekTarget::AbsoluteFrames(0),
        })?;
        let sought = player.snapshot();
        assert_eq!(sought.playhead.epoch, old_epoch);
        assert_eq!(sought.playhead.position_frames, 0);
        assert!(!player.report_fresh_plan_error(old_epoch, ids[0], key, "stale pre-seek error"));
        assert_eq!(player.snapshot(), sought);

        // Only a fresh exact row (not its equal-source duplicate) can issue
        // the terminal failure. No successful ready/source is fabricated.
        player.apply(Command::PlayEntry(ids[0]))?;
        let before = player.snapshot();
        let epoch = before.playhead.epoch;
        assert!(!player.report_fresh_plan_error(epoch, ids[2], key, "wrong occurrence"));
        assert!(!player.report_fresh_plan_error(old_epoch, ids[0], key, "old epoch"));
        assert_eq!(player.snapshot(), before);
        let events = player.subscribe(4);
        assert!(player.report_fresh_plan_error(epoch, ids[0], key, "FIR setup failed"));
        let stopped = player.snapshot();
        assert_eq!(stopped.playhead.status, PlaybackStatus::Stopped);
        assert_eq!(stopped.playhead.entry, None);
        let failure = stopped.signal_path_failure.as_ref().unwrap();
        assert_eq!(failure.attempted.epoch, epoch);
        assert_eq!(failure.attempted.source, None);
        assert_eq!(failure.attempted.wire, None);
        assert_eq!(failure.reason, "FIR setup failed");
        assert_eq!(stopped.active, before.active);
        assert_eq!(stopped.tabs, before.tabs);
        assert_eq!(stopped.queue.as_ref(), &[ids[2], ids[1]]);
        assert_eq!(
            events.try_recv(),
            Ok(Event::Failure {
                request_id: RequestId(0),
                reason: "FIR setup failed".into(),
            })
        );
        assert_eq!(
            events.try_recv(),
            Ok(Event::Changed {
                version: stopped.version
            })
        );
        assert!(events.try_recv().is_err());
        player.apply(Command::Play)?;
        let retry = player.snapshot();
        assert_eq!(retry.playhead.entry, Some(ids[0]));
        assert_eq!(retry.queue, stopped.queue);
        Ok(())
    }

    #[test]
    fn queue_resumes_original_track_and_stale_seek_does_not_apply() {
        let (player, _, ids) = loaded();
        assert_ne!(ids[0], ids[2]);
        player.apply(Command::PlayEntry(ids[0])).unwrap();
        let old = player.snapshot().playhead.epoch;
        player.enqueue(&[ids[2]]).unwrap();
        assert!(player.report_ended(old));
        assert_eq!(player.snapshot().playhead.entry, Some(ids[2]));
        assert!(!player.report_position(old, 2));
        let queued = player.snapshot().playhead.epoch;
        assert!(player.report_ended(queued));
        assert_eq!(player.snapshot().playhead.entry, Some(ids[1]));
    }

    fn insert_named(player: &Player, tab: PlaylistId, names: &[&str]) -> Vec<EntryId> {
        player
            .apply(Command::Insert {
                tab,
                at: None,
                tracks: names
                    .iter()
                    .map(|&name| ddb_playlist::uri_track(name))
                    .collect(),
            })
            .unwrap();
        player
            .snapshot()
            .tabs
            .iter()
            .find(|row| row.id == tab)
            .unwrap()
            .entries
            .iter()
            .map(|row| row.id)
            .collect()
    }

    fn finish(player: &Player, expected: EntryId) {
        let head = player.snapshot().playhead;
        assert_eq!(head.entry, Some(expected));
        assert!(player.report_ready(head.epoch, 44_100, Some(1_000), true));
        assert!(player.report_ended(head.epoch));
    }

    #[test]
    fn queue_return_skips_removed_prospective_successors_in_the_original_playlist() -> io::Result<()>
    {
        for fail_queued in [false, true] {
            let player = Player::new();
            let album = player.snapshot().active.unwrap();
            let ids = insert_named(&player, album, &["first", "next", "same", "last"]);
            let other = player.create_tab("Queued elsewhere")?;
            let queued = insert_named(&player, other, &["queued", "same", "unrelated"])[0];

            player.apply(Command::PlayEntry(ids[0]))?;
            player.enqueue(&[queued])?;
            finish(&player, ids[0]);
            player.remove_entries(album, &ids[1..3])?;
            assert!(player.snapshot().queue.is_empty());
            if fail_queued {
                let head = player.snapshot().playhead;
                assert_eq!(head.entry, Some(queued));
                assert!(player.report_error(head.epoch, "synthetic bad media"));
            } else {
                finish(&player, queued);
            }
            assert_eq!(player.snapshot().playhead.entry, Some(ids[3]));
        }
        Ok(())
    }

    #[test]
    fn queue_return_does_not_select_an_unrelated_duplicate_after_origin_is_closed() -> io::Result<()>
    {
        let player = Player::new();
        let original = player.snapshot().active.unwrap();
        let ids = insert_named(&player, original, &["first", "same", "last"]);
        let other = player.create_tab("Queued elsewhere")?;
        let queued = insert_named(&player, other, &["queued", "same", "last"])[0];
        player.apply(Command::PlayEntry(ids[0]))?;
        player.enqueue(&[queued])?;
        finish(&player, ids[0]);
        player.close_tab(original, true)?;
        finish(&player, queued);
        let done = player.snapshot();
        assert_eq!(done.playhead.status, PlaybackStatus::Stopped);
        assert!(done.playhead.entry.is_none());
        Ok(())
    }

    #[test]
    fn queue_resume_stays_in_the_origin_after_move_and_obeys_a_new_random_policy() -> io::Result<()>
    {
        for random_now in [false, true] {
            let player = Player::new();
            let original = player.snapshot().active.unwrap();
            let ids = insert_named(&player, original, &["first", "moved", "last"]);
            let other = player.create_tab("Queue")?;
            let q = insert_named(&player, other, &["queued", "other next"]);
            player.apply(Command::PlayEntry(ids[0]))?;
            player.enqueue(&[q[0]])?;
            finish(&player, ids[0]);
            player.apply(Command::Move {
                src: original,
                dst: other,
                entries: vec![ids[1]],
                before: None,
            })?;
            if random_now {
                player.remove_entries(other, &[ids[1]])?;
                player.apply(Command::SetShuffle(ShuffleMode::RandomTracks))?;
                let head = player.snapshot().playhead;
                assert!(player.report_error(head.epoch, "synthetic bad media"));
                assert_eq!(player.snapshot().playhead.entry, Some(q[1]));
            } else {
                finish(&player, q[0]);
                assert_eq!(player.snapshot().playhead.entry, Some(ids[2]));
            }
        }
        Ok(())
    }

    #[test]
    fn queue_continues_the_interrupted_playlist() {
        for cross_tab in [false, true] {
            for use_next in [false, true] {
                let player = Player::new();
                let songs = player.snapshot().active.unwrap();
                let (ids, queued, queue_tab) = if cross_tab {
                    let ids = insert_named(&player, songs, &["A", "B", "C", "D"]);
                    let queue_tab = player.create_tab("Requests").unwrap();
                    (
                        ids,
                        insert_named(&player, queue_tab, &["X", "Y"])[0],
                        Some(queue_tab),
                    )
                } else {
                    let ids = insert_named(&player, songs, &["A", "B", "C", "D", "X", "Y"]);
                    let queued = ids[4];
                    (ids, queued, None)
                };
                player.try_command(Command::PlayEntry(ids[0])).unwrap();
                finish(&player, ids[0]);
                player.enqueue(&[queued]).unwrap();
                finish(&player, ids[1]);
                if let Some(tab) = queue_tab {
                    player
                        .try_command(Command::Select {
                            tab,
                            entries: vec![queued],
                        })
                        .unwrap();
                    // Invalidate the order cache while playing X. The next two
                    // entries must still follow the original tab, not the visible one.
                    player.rename_tab(tab, "Incoming".into()).unwrap();
                }
                if use_next {
                    let head = player.snapshot().playhead;
                    assert_eq!(head.entry, Some(queued));
                    player.try_command(Command::Next).unwrap();
                    assert!(!player.report_ended(head.epoch));
                } else {
                    finish(&player, queued);
                }
                finish(&player, ids[2]);
                assert_eq!(player.snapshot().playhead.entry, Some(ids[3]));
                assert_eq!(player.snapshot().active, queue_tab.or(Some(songs)));
                assert!(player.snapshot().queue.is_empty());
            }
        }
    }

    #[test]
    fn stop_after_command_overrides_repeat_only_at_the_armed_boundary() {
        let (player, tab, ids) = loaded();
        player.apply(Command::SetStopAfterAdvance(true)).unwrap();
        let control: &dyn Control = &player;
        control
            .try_command(Command::SetLoop(LoopMode::Track))
            .unwrap();
        control
            .try_command(Command::SetStopAfter(StopAfter::Track))
            .unwrap();
        let armed = control.snapshot();
        assert_eq!(armed.stop_after, StopAfter::Track);
        assert_eq!(armed.playhead.status, PlaybackStatus::Stopped);
        assert!(armed.playhead.entry.is_none());

        control.try_command(Command::PlayEntry(ids[0])).unwrap();
        finish(&player, ids[0]);
        let stopped = control.snapshot();
        assert_eq!(stopped.playhead.status, PlaybackStatus::Stopped);
        assert_eq!(stopped.stop_after, StopAfter::Off);
        assert_eq!(stopped.loop_mode, LoopMode::Track);
        assert_eq!(stopped.tabs[0].id, tab);
        assert_eq!(stopped.tabs[0].selected.as_ref(), &ids[1..2]);

        control.try_command(Command::Play).unwrap();
        player
            .apply(Command::SetStopAfter(StopAfter::Track))
            .unwrap();
        let before_clear = control.snapshot();
        player.apply(Command::SetStopAfter(StopAfter::Off)).unwrap();
        assert_eq!(control.snapshot().playhead, before_clear.playhead);
        finish(&player, ids[1]);
        let repeated = control.snapshot();
        assert_eq!(repeated.playhead.entry, Some(ids[1]));
        assert_ne!(repeated.playhead.epoch, before_clear.playhead.epoch);
    }

    #[test]
    fn stop_after_command_rejects_a_removed_entry_without_changing_mode() {
        let (player, tab, ids) = loaded();
        player.remove_entries(tab, &ids[1..2]).unwrap();
        player
            .apply(Command::SetStopAfter(StopAfter::Track))
            .unwrap();
        let before = player.snapshot();
        let events = player.subscribe(2);

        let request_id = player
            .try_command(Command::SetStopAfter(StopAfter::Entry(ids[1])))
            .unwrap();
        assert!(
            matches!(events.try_recv(), Ok(Event::Failure {request_id: id, ..}) if id == request_id)
        );
        assert_eq!(player.snapshot(), before);
    }

    #[test]
    fn stop_after_moves_selection_and_preserves_the_queue_return() {
        for stale_queue_tail in [false, true] {
            let player = Player::new();
            player.apply(Command::SetStopAfterAdvance(true)).unwrap();
            let songs = player.snapshot().active.unwrap();
            let ids = insert_named(&player, songs, &["A", "B", "C", "D", "E"]);
            let requests = player.create_tab("Requests").unwrap();
            let queued = insert_named(&player, requests, &["X", "Y"]);
            player.try_command(Command::PlayEntry(ids[0])).unwrap();
            player.set_stop_after(StopAfter::Track);

            // An explicit Next skips the current track without triggering the stop.
            player.try_command(Command::Next).unwrap();
            finish(&player, ids[1]);
            let stopped = player.snapshot();
            assert_eq!(stopped.playhead.status, PlaybackStatus::Stopped);
            assert_eq!(stopped.tabs[0].selected.as_ref(), &[ids[2]]);
            player.try_command(Command::Play).unwrap();
            assert_eq!(player.snapshot().playhead.entry, Some(ids[2]));

            player.set_stop_after(StopAfter::Track);
            player.enqueue(&queued).unwrap();
            finish(&player, ids[2]);
            let stopped = player.snapshot();
            assert_eq!(stopped.playhead.status, PlaybackStatus::Stopped);
            assert_eq!(stopped.tabs[1].selected.as_ref(), &queued[..1]);
            assert_eq!(stopped.queue.as_ref(), queued.as_slice());

            player.try_command(Command::Play).unwrap();
            assert_eq!(player.snapshot().playhead.entry, Some(queued[0]));
            player
                .try_command(Command::SetStopAfter(StopAfter::Queue))
                .unwrap();
            if stale_queue_tail {
                player.remove_entries(requests, &queued[1..]).unwrap();
                finish(&player, queued[0]);
            } else {
                finish(&player, queued[0]);
                finish(&player, queued[1]);
            }
            let stopped = player.snapshot();
            assert_eq!(stopped.playhead.status, PlaybackStatus::Stopped);
            assert_eq!(stopped.tabs[0].selected.as_ref(), &[ids[3]]);
            assert!(stopped.queue.is_empty());
            player.try_command(Command::Next).unwrap();
            finish(&player, ids[3]);
            assert_eq!(player.snapshot().playhead.entry, Some(ids[4]));
        }
    }

    #[test]
    fn stop_after_track_can_rearm_but_a_specific_entry_is_always_one_shot() {
        for (track_once, single_entry) in [(true, false), (false, false), (false, true)] {
            let (player, _, ids) = loaded();
            player.apply(Command::SetStopAfterAdvance(true)).unwrap();
            let policy = StopAfterPolicy {
                track_once,
                ..Default::default()
            };
            let mode = if single_entry {
                StopAfter::Entry(ids[0])
            } else {
                StopAfter::Track
            };
            player.set_stop_after_policy(policy);
            player.try_command(Command::SetStopAfter(mode)).unwrap();
            let armed = player.snapshot();
            assert_eq!(armed.stop_after_policy, policy);
            assert_eq!(armed.stop_after, mode);
            assert_eq!(armed.playhead.status, PlaybackStatus::Stopped);
            assert_eq!(armed.playhead.entry, None);

            player.apply(Command::PlayEntry(ids[0])).unwrap();
            finish(&player, ids[0]);
            let stopped = player.snapshot();
            assert_eq!(stopped.playhead.status, PlaybackStatus::Stopped);
            assert_eq!(stopped.tabs[0].selected.as_ref(), &[ids[1]]);
            let repeat = !track_once && !single_entry;
            assert_eq!(
                stopped.stop_after,
                if repeat { mode } else { StopAfter::Off }
            );

            player.apply(Command::Play).unwrap();
            finish(&player, ids[1]);
            let head = player.snapshot().playhead;
            if repeat {
                assert_eq!(head.status, PlaybackStatus::Stopped);
                assert_eq!(player.snapshot().tabs[0].selected.as_ref(), &[ids[2]]);
            } else {
                assert_eq!(head.entry, Some(ids[2]));
            }
        }
    }

    #[test]
    fn stop_after_album_honors_its_own_reset_policy() {
        for album_once in [true, false] {
            let player = Player::new();
            let tab = player.snapshot().active.unwrap();
            let tracks = ["A", "A", "B", "B", "C"]
                .into_iter()
                .enumerate()
                .map(|(i, album)| {
                    let mut row = ddb_playlist::uri_track(format!("{i}.flac"));
                    row.tags.insert("album".into(), vec![album.into()]);
                    row
                })
                .collect();
            player
                .apply(Command::Insert {
                    tab,
                    at: None,
                    tracks,
                })
                .unwrap();
            let rows = player.snapshot();
            let ids: Vec<_> = rows.tabs[0].entries.iter().map(|row| row.id).collect();
            player.set_stop_after_policy(StopAfterPolicy {
                album_once,
                ..Default::default()
            });
            player
                .apply(Command::SetStopAfter(StopAfter::Album))
                .unwrap();

            player.apply(Command::Play).unwrap();
            finish(&player, ids[0]);
            finish(&player, ids[1]);
            let stopped = player.snapshot();
            assert_eq!(stopped.playhead.status, PlaybackStatus::Stopped);
            assert_eq!(stopped.tabs[0].selected.as_ref(), &[ids[2]]);
            assert_eq!(
                stopped.stop_after,
                if album_once {
                    StopAfter::Off
                } else {
                    StopAfter::Album
                }
            );

            player.apply(Command::Next).unwrap();
            finish(&player, ids[2]);
            finish(&player, ids[3]);
            if album_once {
                assert_eq!(player.snapshot().playhead.entry, Some(ids[4]));
            } else {
                assert_eq!(player.snapshot().playhead.status, PlaybackStatus::Stopped);
                assert_eq!(player.snapshot().tabs[0].selected.as_ref(), &[ids[4]]);
            }
        }
    }

    #[test]
    fn stop_after_queue_can_remain_armed_without_starting_on_reload() -> io::Result<()> {
        for queue_once in [true, false] {
            let player = Player::new();
            let source = player.snapshot().active.unwrap();
            let ids = insert_named(&player, source, &["A", "B", "C"]);
            let requests = player.create_tab("Requests")?;
            let queued = insert_named(&player, requests, &["X", "Y"]);
            player.set_stop_after_policy(StopAfterPolicy {
                queue_once,
                ..Default::default()
            });
            player.set_stop_after(StopAfter::Queue);

            player.apply(Command::PlayEntry(ids[0]))?;
            player.enqueue(&[queued[0]])?;
            finish(&player, ids[0]);
            finish(&player, queued[0]);
            let stopped = player.snapshot();
            assert_eq!(stopped.playhead.status, PlaybackStatus::Stopped);
            assert_eq!(stopped.tabs[0].selected.as_ref(), &[ids[1]]);
            assert_eq!(
                stopped.stop_after,
                if queue_once {
                    StopAfter::Off
                } else {
                    StopAfter::Queue
                }
            );

            let dir = tempfile::tempdir()?;
            let session = dir.path().join("session.json");
            player.save_session(&session)?;
            assert_eq!(player.snapshot().playhead.status, PlaybackStatus::Stopped);
            let loaded = Player::load_session(&session)?;
            assert_eq!(loaded.snapshot().stop_after, StopAfter::Off);
            assert_eq!(
                loaded.snapshot().stop_after_policy,
                StopAfterPolicy::default()
            );
            assert!(!loaded.resume_saved(false)?);
            assert_eq!(loaded.snapshot().playhead.entry, None);
            assert_eq!(loaded.snapshot().playhead.status, PlaybackStatus::Stopped);

            player.apply(Command::Play)?;
            player.enqueue(&[queued[1]])?;
            finish(&player, ids[1]);
            finish(&player, queued[1]);
            if queue_once {
                assert_eq!(player.snapshot().playhead.entry, Some(ids[2]));
            } else {
                assert_eq!(player.snapshot().playhead.status, PlaybackStatus::Stopped);
                player.apply(Command::Play)?;
                assert_eq!(player.snapshot().playhead.entry, Some(ids[2]));
            }
        }
        Ok(())
    }

    fn play_audibly(player: &Player, entry: EntryId) -> io::Result<u64> {
        player.apply(Command::PlayEntry(entry))?;
        let epoch = player.snapshot().playhead.epoch;
        assert!(player.report_ready(epoch, 44_100, Some(10_000), true));
        assert!(player.report_position(epoch, 77));
        Ok(epoch)
    }

    #[test]
    fn exact_entry_start_refuses_stale_identity_and_returns_the_started_epoch() -> io::Result<()> {
        let (player, playing_tab, ids) = loaded();
        let candidate_tab = player.create_tab("Bookmarks")?;
        let mut candidate = ddb_playlist::uri_track("/synthetic/concert.flac");
        candidate.key.stream = Some(2);
        candidate.key.range = ddb_plugin_api::TrackRange::new(441, Some(1_323))?;
        player.apply(Command::Insert {
            tab: candidate_tab,
            at: None,
            tracks: vec![candidate.clone(), candidate.clone()],
        })?;
        let snap = player.snapshot();
        let candidates = &snap
            .tabs
            .iter()
            .find(|tab| tab.id == candidate_tab)
            .unwrap()
            .entries;
        let removed_id = candidates[0].id;
        let target = candidates[1].id;

        let old_epoch = play_audibly(&player, ids[0])?;
        player.apply(Command::Select {
            tab: playing_tab,
            entries: vec![ids[0]],
        })?;
        player.enqueue(&[ids[1]])?;
        player.remove_entries(candidate_tab, &[removed_id])?;
        let before = player.snapshot();
        let events = player.subscribe(8);
        assert_eq!(
            player
                .play_entry_matching(removed_id, &candidate.key)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        for key in [
            TrackKey {
                uri: "/synthetic/other.flac".into(),
                ..candidate.key.clone()
            },
            TrackKey {
                stream: Some(3),
                ..candidate.key.clone()
            },
            TrackKey {
                range: ddb_plugin_api::TrackRange::new(441, Some(1_324))?,
                ..candidate.key.clone()
            },
        ] {
            assert_eq!(
                player.play_entry_matching(target, &key).unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
        }
        assert!(player
            .apply(Command::PlayHistoryEntry {
                entry: target,
                key: candidate.key.clone(),
            })
            .is_err());
        assert_eq!(player.snapshot(), before);
        assert!(events.try_recv().is_err());
        assert_eq!(player.history().len(), 1);

        let epoch = player.play_entry_matching(target, &candidate.key)?;
        let started = player.snapshot();
        assert_ne!(epoch, old_epoch);
        assert_eq!(started.playhead.epoch, epoch);
        assert_eq!(started.playhead.entry, Some(target));
        assert_eq!(started.playhead.status, PlaybackStatus::Buffering);
        assert_eq!(started.active, Some(candidate_tab));
        assert_eq!(started.queue, before.queue);
        assert_eq!(
            events.try_recv(),
            Ok(Event::Changed {
                version: started.version
            })
        );
        assert!(!player.report_ready(old_epoch, 44_100, Some(882), true));
        assert!(player.report_ready(epoch, 44_100, Some(882), true));
        Ok(())
    }

    #[test]
    fn recent_view_keeps_recorded_metadata_but_replays_only_an_exact_live_target() -> io::Result<()>
    {
        let player = Player::new();
        let control: &dyn Control = &player;
        let tab = player.snapshot().active.unwrap();
        let mut historical = ddb_playlist::uri_track("/synthetic/history.flac");
        historical.key.range = ddb_plugin_api::TrackRange::new(88, Some(10_088))?;
        historical
            .tags
            .insert("title".into(), vec!["Original title".into()]);
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![
                historical.clone(),
                ddb_playlist::uri_track("/synthetic/next.flac"),
            ],
        })?;
        let original = player.snapshot().tabs[0].entries[0].id;
        let next = player.snapshot().tabs[0].entries[1].id;
        play_audibly(&player, original)?;
        player.apply(Command::PlayEntry(next))?;
        let before_report = player.snapshot();
        assert!(player.report_ready(before_report.playhead.epoch, 44_100, Some(1_000), true));
        assert!(player.report_position(before_report.playhead.epoch, 0));
        let playing = player.snapshot();

        assert!(control.recent_history(0).is_empty());
        let view = control.recent_history(usize::MAX);
        assert_eq!(view.len(), 1);
        assert_eq!(view[0].track_key(), &historical.key);
        assert_eq!(view[0].recorded_title(), Some("Original title"));
        assert_eq!(view[0].played_at, Some(player.history()[0].timestamp));
        assert_eq!(view[0].available.as_ref().unwrap().entry_id, original);
        assert_eq!(view[0].available.as_ref().unwrap().tab, tab);
        assert_eq!(player.snapshot(), playing);

        let title = TagMap::from([("TITLE".into(), vec!["Renamed title".into()])]);
        assert_eq!(player.refresh_tags_for_entries(&[(original, title)]), 1);
        assert_eq!(
            view[0].available.as_ref().unwrap().title(),
            Some("Original title")
        );
        let view = control.recent_history(1);
        assert_eq!(view[0].recorded_title(), Some("Original title"));
        assert_eq!(
            view[0].available.as_ref().unwrap().title(),
            Some("Renamed title")
        );
        let replay = view[0].play_command().unwrap();
        control.try_command(replay.clone()).unwrap();
        assert_eq!(player.snapshot().playhead.entry, Some(original));
        assert_eq!(control.recent_history(10).len(), 1);

        player.apply(Command::PlayEntry(next))?;
        // A range refresh can keep the occurrence ID while changing its source key.
        {
            let mut state = player.lock();
            let mut replacement = state.entry(original).unwrap().1.track.as_ref().clone();
            replacement.key.range.start += 1;
            state
                .tabs
                .get_mut(&tab)
                .unwrap()
                .refresh_tracks(&BTreeMap::from([(original, Arc::new(replacement))]));
            state.changed();
        }
        let after_refresh = player.snapshot();
        let events = control.subscribe(4);
        let request = control.try_command(replay).unwrap();
        assert!(
            matches!(events.try_recv(), Ok(Event::Failure { request_id, .. }) if request_id == request)
        );
        assert_eq!(player.snapshot(), after_refresh);
        let edited = control.recent_history(1);
        assert!(edited[0].available.is_none());
        assert!(edited[0].play_command().is_none());
        player.remove_entries(tab, &[original])?;
        let removed = control.recent_history(1);
        assert!(removed[0].available.is_none());
        assert_eq!(removed[0].recorded_title(), Some("Original title"));
        Ok(())
    }

    #[test]
    fn play_history_track_matches_by_key_across_tabs_or_readds_from_disk() -> io::Result<()> {
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let other = player.create_tab("Other")?;
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("ddb-history-replay-{unique}.flac"));
        std::fs::write(&path, b"dummy")?;
        let uri = path.to_string_lossy().into_owned();
        let key = TrackKey {
            uri: uri.clone(),
            stream: None,
            range: Default::default(),
        };
        let track = Track {
            key: key.clone(),
            sample_rate: Some(44_100),
            tags: TagMap::from([("title".into(), vec!["Saved Track".into()])]),
            cue: None,
        };
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![track.clone()],
        })?;
        let original = player.snapshot().tabs.iter().find(|t| t.id == tab).unwrap().entries[0].id;
        play_audibly(&player, original)?;
        player.apply(Command::Stop)?;

        // Case 1: Original entry removed, same TrackKey re-inserted in another tab.
        player.remove_entries(tab, &[original])?;
        player.apply(Command::Insert {
            tab: other,
            at: None,
            tracks: vec![track],
        })?;
        let replacement = player.snapshot().tabs.iter().find(|t| t.id == other).unwrap().entries[0].id;
        assert_ne!(original, replacement);
        player.apply(Command::PlayHistoryTrack { key: key.clone() })?;
        assert_eq!(player.snapshot().playhead.entry, Some(replacement));
        assert_eq!(player.snapshot().playhead.status, PlaybackStatus::Buffering);

        // Case 2: Removed from all tabs, file still exists on disk -> added to "Last Played" tab.
        player.apply(Command::Stop)?;
        player.remove_entries(other, &[replacement])?;
        player.apply(Command::Select { tab, entries: vec![] })?;
        player.apply(Command::PlayHistoryTrack { key: key.clone() })?;
        let snap = player.snapshot();
        let hist_tab = snap.tabs.iter().find(|t| t.title == "Last Played").unwrap();
        assert_eq!(snap.active, Some(hist_tab.id));
        assert!(snap.tabs.iter().any(|t| t.id == tab && t.entries.is_empty()));
        assert_eq!(hist_tab.entries.len(), 1);
        assert_eq!(snap.playhead.entry, Some(hist_tab.entries[0].id));

        // Case 3: Removed from all tabs and deleted from disk -> clean error.
        let _ = std::fs::remove_file(&path);
        player.apply(Command::Stop)?;
        player.remove_entries(hist_tab.id, &[hist_tab.entries[0].id])?;
        assert!(player.apply(Command::PlayHistoryTrack { key }).is_err());
        Ok(())
    }

    #[test]
    fn clear_history_is_explicit_persistent_and_keeps_the_live_transport() -> io::Result<()> {
        let (player, tab, ids) = loaded();
        let other = player.create_tab("Other")?;
        play_audibly(&player, ids[0])?;
        let epoch = play_audibly(&player, ids[1])?;
        player.enqueue(&[ids[2], ids[0]])?;
        player.apply(Command::Select {
            tab: other,
            entries: Vec::new(),
        })?;
        let before = player.snapshot();
        let recent = player.recent_history(1);
        assert_eq!(recent[0].available.as_ref().unwrap().entry_id, ids[1]);
        assert_eq!(recent[0].available.as_ref().unwrap().tab, tab);
        let stale_replay = recent[0].play_command().unwrap();

        let control: &dyn Control = &player;
        control.try_command(Command::ClearHistory).unwrap();
        let after = player.snapshot();
        assert_eq!(after.tabs, before.tabs);
        assert_eq!(after.active, before.active);
        assert_eq!(after.queue, before.queue);
        assert_eq!(after.playhead, before.playhead);
        assert_eq!(after.playing, before.playing);
        assert!(control.recent_history(20).is_empty());
        assert!(player.history().is_empty());
        assert!(player.apply(stale_replay).is_err());
        player.apply(Command::Prev)?;
        assert_eq!(player.snapshot().playhead, before.playhead);
        assert!(player.report_position(epoch, 100));
        assert!(control.recent_history(20).is_empty());

        let dir = tempfile::tempdir()?;
        let session = dir.path().join("session.json");
        player.save_session(&session)?;
        let reopened = Player::load_session(&session)?;
        assert!(reopened.recent_history(20).is_empty());
        assert_eq!(reopened.snapshot().queue, before.queue);
        assert_eq!(reopened.snapshot().active, before.active);
        assert_eq!(reopened.snapshot().playhead.status, PlaybackStatus::Stopped);
        Ok(())
    }

    #[test]
    fn saved_history_keeps_known_times_and_deleted_entry_ids_are_not_reused() -> io::Result<()> {
        use std::time::{Duration, SystemTime};

        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let mut track = ddb_playlist::uri_track("/synthetic/no-title.flac");
        track.tags.clear();
        let insert = |player: &Player| {
            player.apply(Command::Insert {
                tab,
                at: None,
                tracks: vec![track.clone()],
            })
        };
        insert(&player)?;
        let entry = player.snapshot().tabs[0].entries[0].id;
        play_audibly(&player, entry)?;
        let recorded = player.recent_history(1);
        let seconds = recorded[0]
            .played_at
            .unwrap()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert_eq!(recorded[0].recorded_title(), None);
        player.apply(Command::Stop)?;
        player.remove_entries(tab, &[entry])?;

        let dir = tempfile::tempdir()?;
        let session = dir.path().join("session.json");
        player.save_session(&session)?;
        let restored = Player::load_session(&session)?;
        let view = restored.recent_history(1);
        assert_eq!(view[0].track_key(), &track.key);
        assert_eq!(
            view[0].played_at,
            SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
        );
        assert!(view[0].available.is_none());
        insert(&restored)?;
        assert_ne!(restored.snapshot().tabs[0].entries[0].id, entry);
        assert!(restored.recent_history(1)[0].available.is_none());

        let mut saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&session)?).map_err(io::Error::other)?;
        saved["history"][0][1] = serde_json::Value::from(0);
        std::fs::write(
            &session,
            serde_json::to_vec(&saved).map_err(io::Error::other)?,
        )?;
        let unknown = Player::load_session(&session)?.recent_history(1);
        assert_eq!(unknown[0].played_at, None);
        assert_eq!(unknown[0].recorded_title(), None);
        Ok(())
    }

    #[test]
    fn history_skips_unplayed_rows_and_previous_replays_without_appending() -> io::Result<()> {
        let player = Player::new();
        let songs = player.snapshot().active.unwrap();
        let ids = insert_named(&player, songs, &["A", "Bad", "B", "C"]);
        let other = player.create_tab("Other")?;
        insert_named(&player, other, &["D"]);
        let history = || {
            player
                .history()
                .iter()
                .map(|played| played.entry.id)
                .collect::<Vec<_>>()
        };
        let current = || player.snapshot().playhead;
        player.apply(Command::PlayEntry(ids[0]))?;
        let first = current().epoch;
        assert!(player.report_ready(first, 44_100, Some(1_000), true));
        assert!(player.report_position(first, 0));
        assert!(player.report_position(first, 1_001));
        assert!(history().is_empty());
        assert!(player.report_position(first, 1));
        assert!(player.report_ready(first, 44_100, Some(1_000), true));
        assert!(player.report_position(first, 2));
        assert_eq!(history(), [ids[0]]);
        assert!(player.report_ended(first));

        let bad_media = current();
        assert_eq!(bad_media.entry, Some(ids[1]));
        assert!(player.report_ready(bad_media.epoch, 44_100, Some(1_000), true));
        assert!(player.report_position(bad_media.epoch, 0));
        assert!(player.report_error(bad_media.epoch, "decoder failed before playback"));
        assert!(!player.report_position(bad_media.epoch, 20));
        assert_eq!(current().entry, Some(ids[2]));
        assert_eq!(history(), [ids[0]]);

        player.apply(Command::Select {
            tab: other,
            entries: vec![],
        })?;
        player.apply(Command::SetShuffle(ShuffleMode::Tracks))?;
        player.apply(Command::Prev)?;
        assert_eq!(current().entry, Some(ids[0]));
        let replay = current().epoch;
        assert!(player.report_ready(replay, 44_100, Some(1_000), true));
        assert!(player.report_position(replay, 1));
        assert_eq!(history(), [ids[0]]);
        player.apply(Command::PlayEntry(ids[2]))?;
        let second = current().epoch;
        assert!(player.report_ready(second, 44_100, Some(1_000), true));
        assert!(player.report_position(second, 1));
        assert_eq!(history(), [ids[0], ids[2]]);
        player.apply(Command::Prev)?;
        assert_eq!(current().entry, Some(ids[0]));
        assert_eq!(history(), [ids[0], ids[2]]);
        Ok(())
    }

    #[test]
    fn previous_skips_removed_and_retargeted_history_without_choosing_a_duplicate() -> io::Result<()>
    {
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let ids = insert_named(
            &player,
            tab,
            &["A.flac", "B.flac", "C.flac", "D.flac", "B.flac"],
        );
        for &id in &ids[..4] {
            play_audibly(&player, id)?;
        }
        player.enqueue(&[ids[4]])?;
        player.remove_entries(tab, &[ids[1]])?;
        {
            let mut state = player.lock();
            let mut track = state.entry(ids[2]).unwrap().1.track.as_ref().clone();
            track.key.uri = "new-source.flac".into();
            state
                .tabs
                .get_mut(&tab)
                .unwrap()
                .refresh_tracks(&BTreeMap::from([(ids[2], Arc::new(track))]));
            state.changed();
        }
        let recorded = player.history();
        let before = player.snapshot();
        assert_eq!(before.playhead.entry, Some(ids[3]));
        player.apply(Command::Prev)?;
        let replay = player.snapshot();
        assert_eq!(replay.playhead.entry, Some(ids[0]));
        assert_eq!(replay.queue, before.queue);
        assert_eq!(
            player
                .history()
                .iter()
                .map(|row| row.entry.id)
                .collect::<Vec<_>>(),
            recorded.iter().map(|row| row.entry.id).collect::<Vec<_>>(),
        );
        player.apply(Command::Prev)?;
        let unchanged = player.snapshot();
        assert_eq!(unchanged.playhead, replay.playhead);
        assert_eq!(unchanged.queue, replay.queue);
        Ok(())
    }

    #[test]
    fn an_ended_bounded_gapless_segment_counts_without_a_position_poll() -> io::Result<()> {
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let mut first = ddb_playlist::uri_track("image.flac");
        first.key.range = ddb_plugin_api::TrackRange::new(0, Some(2))?;
        let mut second = first.clone();
        second.key.range = ddb_plugin_api::TrackRange::new(2, Some(4))?;
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![first, second],
        })?;
        player.apply(Command::Play)?;
        let a = player.snapshot().playhead;
        assert!(player.report_ready(a.epoch, 44_100, Some(2), true));
        assert!(player.report_ended(a.epoch));
        let b = player.snapshot().playhead;
        assert_eq!(b.status, PlaybackStatus::Buffering);
        assert!(player.report_ended(b.epoch));
        let history = player.history();
        assert_eq!(history.len(), 2);
        assert_eq!(Some(history[0].entry.id), a.entry);
        assert_eq!(Some(history[1].entry.id), b.entry);
        assert!(!player.report_ended(b.epoch));
        Ok(())
    }

    #[test]
    fn terminal_error_stops_and_explicit_play_retries_without_consuming_queue() -> io::Result<()> {
        let player = Player::new();
        let songs = player.snapshot().active.unwrap();
        let ids = insert_named(&player, songs, &["first.dsf", "second.flac"]);
        let requests = player.create_tab("Requests")?;
        let queued = insert_named(&player, requests, &["queued.flac"])[0];
        player.apply(Command::PlayEntry(ids[0]))?;
        player.apply(Command::Select {
            tab: songs,
            entries: ids.clone(),
        })?;
        player.enqueue(&[queued])?;
        let epoch = player.snapshot().playhead.epoch;
        let dsd = Format {
            rate: 2_822_400,
            channels: 2,
            channel_mask: 0,
            encoding: ddb_plugin_api::Encoding::DsdMsb,
        };
        assert!(player.report_source_format(epoch, dsd));
        let before = player.snapshot();
        let events = player.subscribe(8);

        assert!(player.report_terminal_error(epoch, "selected output cannot play this format"));
        let stopped = player.snapshot();
        assert_ne!(stopped.playhead.epoch, epoch);
        assert_eq!(stopped.playhead.status, PlaybackStatus::Stopped);
        assert_eq!(stopped.playhead.entry, None);
        assert_eq!(stopped.playhead.source_format, None);
        assert_eq!(stopped.playing, None);
        assert_eq!(stopped.active, before.active);
        assert_eq!(stopped.tabs, before.tabs);
        assert_eq!(stopped.queue.as_ref(), &[queued]);
        assert_eq!(
            events.try_recv(),
            Ok(Event::Failure {
                request_id: RequestId(0),
                reason: "selected output cannot play this format".into(),
            })
        );
        assert_eq!(
            events.try_recv(),
            Ok(Event::Changed {
                version: stopped.version
            })
        );
        assert!(!player.report_terminal_error(epoch, "stale output error"));
        assert!(!player.report_terminal_error(stopped.playhead.epoch, "already stopped"));
        assert!(!player.report_ended(epoch));
        assert_eq!(events.try_iter().count(), 0);
        assert_eq!(player.snapshot(), stopped);

        // A new output configuration can explicitly retry the same source.
        player.apply(Command::Play)?;
        let retry = player.snapshot();
        assert_eq!(retry.playhead.entry, Some(ids[0]));
        assert_eq!(retry.playhead.status, PlaybackStatus::Buffering);
        assert_eq!(retry.queue.as_ref(), &[queued]);
        assert!(!player.report_terminal_error(epoch, "retired output"));
        assert!(player.report_source_format(retry.playhead.epoch, dsd));
        assert!(player.report_ready(retry.playhead.epoch, 176_400, Some(10_000), true));
        assert_eq!(player.snapshot().playhead.status, PlaybackStatus::Playing);

        // Ordinary errors still skip to the queue. A terminal error within that
        // queue does not drop the interrupted playlist's continuation point.
        assert!(player.report_error(retry.playhead.epoch, "ordinary decode error"));
        let queue_epoch = player.snapshot().playhead.epoch;
        assert_eq!(player.snapshot().playhead.entry, Some(queued));
        assert!(player.report_terminal_error(queue_epoch, "terminal queued error"));
        player.apply(Command::Play)?;
        finish(&player, queued);
        assert_eq!(player.snapshot().playhead.entry, Some(ids[1]));
        Ok(())
    }

    #[test]
    fn confirmed_source_format_belongs_to_the_current_playback_epoch() {
        use ddb_plugin_api::Encoding;

        let (player, _, ids) = loaded();
        let dsd = Format {
            rate: 2_822_400,
            channels: 2,
            channel_mask: 0,
            encoding: Encoding::DsdMsb,
        };
        let pcm = Format {
            rate: 44_100,
            channels: 2,
            channel_mask: 0,
            encoding: Encoding::S32 { valid_bits: 24 },
        };
        let idle = player.snapshot();
        assert!(!player.report_source_format(idle.playhead.epoch, dsd));
        player.apply(Command::PlayEntry(ids[0])).unwrap();
        let opening = player.snapshot();
        let epoch = opening.playhead.epoch;
        assert_eq!(opening.playhead.source_format, None);
        assert!(!player.report_source_format(epoch, Format { rate: 0, ..dsd }));
        assert_eq!(player.snapshot().version, opening.version);

        assert!(player.report_source_format(epoch, dsd));
        let confirmed = player.snapshot();
        assert!(confirmed.version > opening.version);
        assert_eq!(confirmed.playhead.source_format, Some(dsd));
        assert_eq!(confirmed.playhead.status, PlaybackStatus::Buffering);
        assert!(player.report_ready(epoch, 176_400, Some(352_800), true));
        assert!(player.update_playhead(epoch, |head| head.source_format = Some(pcm)));
        let playing = player.snapshot().playhead;
        assert_eq!(playing.source_format, Some(dsd));
        assert_eq!(playing.status, PlaybackStatus::Playing);
        assert_eq!(playing.rate_hz, 176_400);

        player.apply(Command::Next).unwrap();
        let next = player.snapshot().playhead;
        assert_eq!(next.entry, Some(ids[1]));
        assert_eq!(next.source_format, None);
        assert!(!player.report_source_format(epoch, dsd));
        assert!(player.report_source_format(next.epoch, pcm));
        assert!(!player.report_error(epoch, "old decoder failed"));
        assert_eq!(player.snapshot().playhead.source_format, Some(pcm));

        assert!(player.report_error(next.epoch, "current decoder failed"));
        let recovery = player.snapshot().playhead;
        assert_eq!(recovery.entry, Some(ids[2]));
        assert_eq!(recovery.source_format, None);
        assert!(!player.report_source_format(next.epoch, pcm));
        assert!(player.report_source_format(recovery.epoch, pcm));
        player.apply(Command::Stop).unwrap();
        let stopped = player.snapshot().playhead;
        assert_eq!(stopped.source_format, None);
        assert!(!player.report_source_format(recovery.epoch, pcm));
        assert!(!player.report_source_format(stopped.epoch, pcm));
    }

    #[test]
    fn native_file_average_rate_is_cleared_for_an_unconfirmed_source() -> io::Result<()> {
        let (player, _, ids) = loaded();
        player.apply(Command::PlayEntry(ids[0]))?;
        let epoch = player.snapshot().playhead.epoch;
        let pcm = Format {
            rate: 48_000,
            channels: 2,
            channel_mask: 3,
            encoding: Encoding::S32 { valid_bits: 24 },
        };
        assert!(player.report_decoded_source_with_bitrate(
            epoch,
            pcm,
            Some(SourceCodec::Flac),
            Some(921)
        ));
        assert_eq!(player.snapshot().playhead.source_file_kbps, Some(921));
        assert!(player.update_playhead(epoch, |head| head.source_file_kbps = Some(99_999)));
        assert_eq!(player.snapshot().playhead.source_file_kbps, Some(921));
        player.apply(Command::PlayEntry(ids[1]))?;
        let next = player.snapshot().playhead;
        assert_eq!(next.source_file_kbps, None);
        assert!(!player.report_decoded_source_with_bitrate(
            epoch,
            pcm,
            Some(SourceCodec::Flac),
            Some(921)
        ));
        assert!(player.report_decoded_source_with_bitrate(
            next.epoch,
            pcm,
            Some(SourceCodec::Vorbis),
            Some(921)
        ));
        assert_eq!(player.snapshot().playhead.source_file_kbps, None);
        Ok(())
    }

    #[test]
    fn verified_source_codec_is_atomic_and_never_carried_to_a_new_seek_or_entry() -> io::Result<()>
    {
        use ddb_plugin_api::Encoding;

        let (player, _, ids) = loaded();
        let native = Format {
            rate: 96_000,
            channels: 2,
            channel_mask: 3,
            encoding: Encoding::S32 { valid_bits: 24 },
        };
        let tta = Some(SourceCodec::Tta);
        assert!(!player.report_decoded_source(player.snapshot().playhead.epoch, native, tta));
        player.apply(Command::PlayEntry(ids[0]))?;
        let opening = player.snapshot();
        let epoch = opening.playhead.epoch;
        assert!(!player.report_decoded_source(epoch, Format { rate: 0, ..native }, tta));
        assert!(!player.report_decoded_source(
            epoch,
            Format {
                encoding: Encoding::F32,
                ..native
            },
            tta
        ));
        assert_eq!(player.snapshot(), opening);

        assert!(player.report_decoded_source(epoch, native, tta));
        let observed = player.snapshot();
        assert_eq!(observed.playhead.source_format, Some(native));
        assert_eq!(observed.playhead.source_codec, tta);
        assert_eq!(observed.version, opening.version + 1);
        assert!(player.report_decoded_source(epoch, native, tta));
        assert_eq!(player.snapshot(), observed);
        assert!(player.update_playhead(epoch, |head| head.source_codec = None));
        assert_eq!(player.snapshot().playhead.source_codec, tta);
        let dsd = Format {
            rate: 2_822_400,
            encoding: Encoding::DsdMsb,
            ..native
        };
        let before_invalid_pair = player.snapshot();
        for codec in [SourceCodec::Tta, SourceCodec::Flac, SourceCodec::Vorbis] {
            assert!(!player.report_decoded_source(epoch, dsd, Some(codec)));
        }
        assert_eq!(player.snapshot(), before_invalid_pair);
        assert!(player.report_source_format(epoch, dsd));
        let raw = player.snapshot().playhead;
        assert_eq!((raw.source_format, raw.source_codec), (Some(dsd), None));
        assert!(player.report_decoded_source(epoch, native, tta));
        assert!(player.report_ready(epoch, 48_000, Some(96_000), true));

        assert!(player
            .apply(Command::Seek {
                epoch: epoch.wrapping_add(1),
                target: SeekTarget::AbsoluteFrames(22),
            })
            .is_err());
        assert_eq!(player.snapshot().playhead.source_codec, tta);
        player.apply(Command::Seek {
            epoch,
            target: SeekTarget::AbsoluteFrames(42),
        })?;
        let seeking = player.snapshot().playhead;
        assert_eq!(seeking.source_codec, None);
        assert_eq!(seeking.source_format, Some(native));
        assert_eq!(seeking.epoch, epoch);
        assert_eq!(seeking.position_frames, 42);
        assert!(player.report_decoded_source(epoch, native, tta));
        assert!(player.report_source_format(epoch, native));
        assert_eq!(player.snapshot().playhead.source_codec, None);
        assert!(player.report_decoded_source(epoch, native, tta));

        player.apply(Command::PlayEntry(ids[1]))?;
        let next = player.snapshot().playhead;
        assert!(next.source_format.is_none() && next.source_codec.is_none());
        assert!(!player.report_decoded_source(epoch, native, tta));
        assert_eq!(player.snapshot().playhead, next);
        assert!(player.report_decoded_source(next.epoch, native, tta));
        assert!(player.report_terminal_error(next.epoch, "synthetic decoder failure"));
        let stopped = player.snapshot().playhead;
        assert!(stopped.source_format.is_none() && stopped.source_codec.is_none());
        assert!(!player.report_decoded_source(next.epoch, native, tta));
        Ok(())
    }

    #[test]
    fn signal_path_is_epoch_scoped_and_terminal_attempts_are_not_active() -> io::Result<()> {
        let (player, _, ids) = loaded();
        player.apply(Command::PlayEntry(ids[0]))?;
        let epoch = player.snapshot().playhead.epoch;
        let wire = WireFormat {
            rate: 176_400,
            channels: 2,
            channel_mask: 0,
            encoding: ddb_plugin_api::WireEncoding::DopS32Le,
        };
        let mut path = SignalPath {
            epoch,
            source: Some(Format {
                rate: 2_822_400,
                channels: 2,
                channel_mask: 0,
                encoding: ddb_plugin_api::Encoding::DsdMsb,
            }),
            wire: Some(wire),
            output: OutputDiagnostics {
                graph_rate_hz: Some(48_000),
                sink_volume_unity: None,
                raw_link_verified: Some(false),
            },
            backend: crate::SignalBackend::PipeWire,
            alsa_route: None,
            requested_sink: Some("configured-output".into()),
            actual_sink: Some("observed-output".into()),
            processing: SignalProcessing::Bypassed,
            dsp: None,
            expected_dop_rate_hz: Some(176_400),
        };
        assert!(player.report_wire_format(epoch, Some(wire)));
        assert!(player.report_signal_path(path.clone()));
        let first = player.snapshot();
        let events = player.subscribe(8);
        assert!(player.report_signal_path(path.clone()));
        assert_eq!(player.snapshot().version, first.version);
        assert!(!player.report_signal_path(SignalPath {
            epoch: epoch.wrapping_sub(1),
            ..path.clone()
        }));
        assert_eq!(events.try_iter().count(), 0);
        assert_eq!(first.signal_path.as_deref(), Some(&path));

        assert!(player.report_wire_format(epoch, None));
        let released = player.snapshot();
        let observed = released.signal_path.as_ref().unwrap();
        assert_eq!(observed.source, path.source);
        assert_eq!(observed.wire, None);
        assert_eq!(observed.actual_sink, None);
        assert_eq!(observed.output, OutputDiagnostics::default());
        assert_eq!(observed.requested_sink, path.requested_sink);
        assert_eq!(first.signal_path.as_deref(), Some(&path));

        assert!(player.report_wire_format(epoch, Some(wire)));
        path.output.graph_rate_hz = Some(176_400);
        assert!(player.report_signal_path(path.clone()));
        assert!(player.report_terminal_error(epoch, "output refused raw transport"));
        let stopped = player.snapshot();
        assert_eq!(stopped.playhead.status, PlaybackStatus::Stopped);
        assert_eq!(stopped.signal_path, None);
        let failure = stopped.signal_path_failure.as_ref().unwrap();
        assert_eq!(failure.attempted, path);
        assert_eq!(failure.reason, "output refused raw transport");
        assert!(!player.report_signal_path(path.clone()));
        assert!(!player.report_terminal_error(epoch, "stale failure"));
        assert_eq!(player.snapshot(), stopped);

        player.apply(Command::Play)?;
        let retry = player.snapshot();
        assert_eq!(retry.playhead.entry, Some(ids[0]));
        assert_ne!(retry.playhead.epoch, epoch);
        assert_eq!(retry.signal_path, None);
        assert_eq!(retry.signal_path_failure, None);
        assert!(player.report_signal_path(SignalPath {
            epoch: retry.playhead.epoch,
            ..path
        }));
        player.apply(Command::Next)?;
        assert_eq!(player.snapshot().signal_path, None);
        assert_eq!(player.snapshot().signal_path_failure, None);
        Ok(())
    }

    #[test]
    fn alsa_route_needs_an_active_alsa_transport_and_clears_on_release() -> io::Result<()> {
        let (player, _, ids) = loaded();
        player.apply(Command::PlayEntry(ids[0]))?;
        let epoch = player.snapshot().playhead.epoch;
        let wire = WireFormat {
            rate: 48_000,
            channels: 2,
            channel_mask: 3,
            encoding: ddb_plugin_api::WireEncoding::S16Le,
        };
        let mut path = SignalPath {
            epoch,
            wire: Some(wire),
            backend: crate::SignalBackend::Alsa,
            alsa_route: Some(ddb_plugin_api::AlsaRoute::SoftwarePlugin),
            ..Default::default()
        };
        assert!(!player.report_signal_path(SignalPath {
            wire: None,
            ..path.clone()
        }));
        assert!(!player.report_signal_path(SignalPath {
            backend: crate::SignalBackend::PipeWire,
            ..path.clone()
        }));
        assert!(player.report_wire_format(epoch, Some(wire)));
        assert!(player.report_signal_path(path.clone()));
        assert!(player.report_wire_format(epoch, None));
        path.wire = None;
        path.alsa_route = None;
        assert_eq!(player.snapshot().signal_path.as_deref(), Some(&path));
        Ok(())
    }

    #[test]
    fn listed_dsp_is_scoped_to_accepted_pcm_and_forgotten_after_release() -> io::Result<()> {
        use crate::{SignalDsp, SignalDspStages};
        let (player, _, ids) = loaded();
        player.apply(Command::PlayEntry(ids[0]))?;
        let epoch = player.snapshot().playhead.epoch;
        let pcm = WireFormat {
            rate: 48_000,
            channels: 2,
            channel_mask: 3,
            encoding: ddb_plugin_api::WireEncoding::F32Le,
        };
        let bs2b = SignalDspStages {
            bs2b: true,
            ..Default::default()
        };
        let mut path = SignalPath {
            epoch,
            wire: Some(pcm),
            dsp: Some(SignalDsp {
                prepared: bs2b,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(player.report_signal_path(path.clone()));
        path.dsp.as_mut().unwrap().submitted = SignalDspStages {
            resampler: true,
            ..Default::default()
        };
        assert!(!player.report_signal_path(path.clone()));
        path.dsp.as_mut().unwrap().submitted = bs2b;
        use crate::{SignalDspRack, SignalRackStage::*};
        let rack = SignalDspRack {
            prepared: [Some(Fir), None, None, None],
            submitted: [Some(Bs2b), None, None, None],
        };
        // A safe future live reorder can be prepared while the old order
        // still owns the last frame confirmed by the callback.
        let effects = path.dsp.as_mut().unwrap();
        effects.rack = Some(rack);
        effects.prepared = SignalDspStages {
            fir_convolver: true,
            ..Default::default()
        };
        assert!(player.report_signal_path(path.clone()));
        path.dsp.as_mut().unwrap().rack = Some(SignalDspRack {
            submitted: [Some(Bs2b), Some(Bs2b), None, None],
            ..rack
        });
        assert!(!player.report_signal_path(path.clone()));
        path.dsp.as_mut().unwrap().rack = Some(rack);
        assert!(player.report_signal_path(path));
        assert!(
            player
                .snapshot()
                .signal_path
                .as_ref()
                .unwrap()
                .dsp
                .unwrap()
                .submitted
                .bs2b
        );
        assert!(player.report_wire_format(epoch, None));
        assert!(player
            .snapshot()
            .signal_path
            .as_ref()
            .unwrap()
            .dsp
            .is_none());
        Ok(())
    }

    #[test]
    fn wire_format_tracks_output_lifetime_without_replacing_the_source_clock() -> io::Result<()> {
        use ddb_plugin_api::{BitOrder, DsdWord, Encoding, WireEncoding};

        let (player, _, ids) = loaded();
        let source = Format {
            rate: 2_822_400,
            channels: 2,
            channel_mask: 0,
            encoding: Encoding::DsdMsb,
        };
        let native = WireFormat {
            rate: 88_200,
            channels: 2,
            channel_mask: 0,
            encoding: WireEncoding::NativeDsd {
                word: DsdWord::U32Le,
                order: BitOrder::LsbFirst,
            },
        };
        let dop = WireFormat {
            rate: 176_400,
            encoding: WireEncoding::DopS32Le,
            ..native
        };
        assert!(!player.report_wire_format(player.snapshot().playhead.epoch, Some(native)));
        player.apply(Command::PlayEntry(ids[0]))?;
        let epoch = player.snapshot().playhead.epoch;
        assert!(player.report_source_format(epoch, source));
        assert!(player.report_wire_format(epoch, Some(native)));
        assert!(player.report_ready(epoch, source.rate, Some(10_000), true));

        let active = player.snapshot();
        assert_eq!(active.playhead.wire_format, Some(native));
        assert_eq!(active.playhead.source_format, Some(source));
        assert_eq!(active.playhead.rate_hz, source.rate);
        let events = player.subscribe(8);
        assert!(player.report_wire_format(epoch, Some(native)));
        assert!(!player.report_wire_format(epoch, Some(WireFormat { rate: 0, ..native })));
        assert_eq!(events.try_iter().count(), 0);
        assert_eq!(player.snapshot(), active);

        assert!(player.report_wire_format(epoch, Some(dop)));
        let negotiated = player.snapshot();
        assert_eq!(negotiated.playhead.wire_format, Some(dop));
        assert_eq!(negotiated.playhead.source_format, Some(source));
        assert_eq!(negotiated.playhead.rate_hz, source.rate);
        assert_eq!(
            events.try_recv(),
            Ok(Event::Changed {
                version: negotiated.version
            })
        );

        player.apply(Command::Pause)?;
        assert!(player.report_wire_format(epoch, None));
        let released = player.snapshot();
        assert_eq!(released.playhead.status, PlaybackStatus::Paused);
        assert_eq!(released.playhead.wire_format, None);
        assert_eq!(released.playhead.source_format, Some(source));
        assert!(player.report_wire_format(epoch, None));
        assert_eq!(player.snapshot().version, released.version);

        player.apply(Command::Play)?;
        assert!(player.report_wire_format(epoch, Some(dop)));
        assert!(player.update_playhead(epoch, |head| head.wire_format = None));
        assert_eq!(player.snapshot().playhead.wire_format, Some(dop));
        player.apply(Command::Next)?;
        let next = player.snapshot();
        assert_eq!(next.playhead.entry, Some(ids[1]));
        assert_eq!(next.playhead.wire_format, None);
        assert!(!player.report_wire_format(epoch, Some(native)));
        assert!(!player.report_wire_format(epoch, None));
        assert_eq!(player.snapshot(), next);

        assert!(player.report_wire_format(next.playhead.epoch, Some(dop)));
        assert!(player.report_error(next.playhead.epoch, "simulated output failure"));
        let recovery = player.snapshot().playhead;
        assert_eq!(recovery.entry, Some(ids[2]));
        assert_eq!(recovery.wire_format, None);
        assert!(player.report_wire_format(recovery.epoch, Some(native)));
        assert!(player.report_terminal_error(recovery.epoch, "terminal output failure"));
        let stopped = player.snapshot().playhead;
        assert_eq!(stopped.status, PlaybackStatus::Stopped);
        assert_eq!(stopped.wire_format, None);
        Ok(())
    }

    #[test]
    fn repeat_album_wrap_is_linear_for_an_album_at_the_end_of_a_large_tab() -> io::Result<()> {
        const ROWS: usize = 100_000;
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let album_track = |name: &str, album: &str| {
            let mut track = ddb_playlist::uri_track(name);
            track.tags.insert("album".into(), vec![album.into()]);
            track
        };
        let mut tracks = vec![album_track("/synthetic/library/earlier.flac", "Earlier"); ROWS - 2];
        tracks.push(album_track("/synthetic/library/first.flac", "Repeat"));
        tracks.push(album_track("/synthetic/library/end.flac", "Repeat"));
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks,
        })?;
        let before = player.snapshot();
        let expected = before.tabs[0].entries[ROWS - 2].id;
        let last = before.tabs[0].entries[ROWS - 1].id;
        player.apply(Command::SetLoop(LoopMode::Album))?;
        let epoch = play_audibly(&player, last)?;

        // Count the actual eligible-row checks in the fallback, not wall time.
        let checked = {
            let mut state = player.lock();
            state.refresh_order(Some(last));
            let album = state.group(&before.tabs[0].entries[ROWS - 1].track, ShuffleMode::Albums);
            let mut checked = 0;
            assert_eq!(
                state.first_in_play_order(|row| {
                    checked += 1;
                    state.group(&row.track, ShuffleMode::Albums) == album
                }),
                Some(expected)
            );
            checked
        };
        assert_eq!(checked, ROWS);
        // Previously each candidate 1..=99,999 started a new sequential ID lookup.
        let old_id_comparisons = (ROWS as u64 - 1) * ROWS as u64 / 2;
        eprintln!("album wrap: old {old_id_comparisons} ID comparisons; new {checked} eligibility checks plus at most {ROWS} playback-order entries");

        assert!(player.report_ended(epoch));
        let after = player.snapshot();
        assert_eq!(after.playhead.entry, Some(expected));
        assert_ne!(after.playhead.epoch, epoch);
        assert_eq!(after.active, before.active);
        Ok(())
    }

    #[test]
    fn repeat_album_uses_playback_order_across_tabs_not_playlist_walk_order() -> io::Result<()> {
        let player = Player::new();
        let first_tab = player.snapshot().active.unwrap();
        let second_tab = player.create_tab("Library")?;
        let track = |name, album: &str| {
            let mut row = ddb_playlist::uri_track(name);
            row.tags.insert("album".into(), vec![album.into()]);
            row
        };
        player.apply(Command::Insert {
            tab: first_tab,
            at: None,
            tracks: vec![
                track("/synthetic/a.flac", "Repeat"),
                track("/synthetic/end.flac", "Repeat"),
            ],
        })?;
        player.apply(Command::Insert {
            tab: second_tab,
            at: None,
            tracks: vec![
                track("/synthetic/other.flac", "Other"),
                track("/synthetic/b.flac", "Repeat"),
            ],
        })?;
        let snapshot = player.snapshot();
        let first = snapshot.tabs[0].entries[0].id;
        let last = snapshot.tabs[0].entries[1].id;
        let unrelated = snapshot.tabs[1].entries[0].id;
        let expected = snapshot.tabs[1].entries[1].id;
        player.set_all_tabs(true);
        player.apply(Command::SetShuffle(ShuffleMode::Tracks))?;
        player.apply(Command::SetLoop(LoopMode::Album))?;
        let epoch = play_audibly(&player, last)?;
        // Explicitly fix the generated order to make the cross-tab assertion deterministic.
        player.lock().order = vec![unrelated, expected, first, last];
        assert!(player.report_ended(epoch));
        assert_eq!(player.snapshot().playhead.entry, Some(expected));
        Ok(())
    }

    #[test]
    fn continuous_next_obeys_playback_control_policy() {
        let (player, tab, ids) = loaded();
        player.apply(Command::PlayEntry(ids[0])).unwrap();
        assert_eq!(player.continuous_next(ids[0]).unwrap().id, ids[1]);
        player.set_stop_after(StopAfter::Track);
        assert!(player.continuous_next(ids[0]).is_none());
        player.set_stop_after(StopAfter::Off);
        player.enqueue(&[ids[2]]).unwrap();
        assert!(player.continuous_next(ids[0]).is_none());
        player.remove_entries(tab, &[ids[2]]).unwrap();
        assert_eq!(player.continuous_next(ids[0]).unwrap().id, ids[1]);
        player.apply(Command::Undo).unwrap();
        assert!(player.continuous_next(ids[0]).is_none());
    }

    #[test]
    fn invalid_streams_do_not_loop_on_repeat_playlist() {
        let (player, _, ids) = loaded();
        player.apply(Command::SetLoop(LoopMode::Playlist)).unwrap();
        player.apply(Command::PlayEntry(ids[0])).unwrap();
        for id in ids {
            let head = player.snapshot().playhead;
            assert_eq!(head.entry, Some(id));
            assert!(player.report_error(head.epoch, "unavailable"));
        }
        assert_eq!(player.snapshot().playhead.status, PlaybackStatus::Stopped);
    }

    #[test]
    fn legacy_random_tracks_draws_with_replacement_and_keeps_queue_priority() -> io::Result<()> {
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let [a, b] = insert_named(&player, tab, &["same.flac", "same.flac"])
            .try_into()
            .unwrap();
        let other = player.create_tab("Other")?;
        let foreign = insert_named(&player, other, &["other.flac"])[0];
        player.apply(Command::PlayEntry(a))?;
        player.apply(Command::SetShuffle(ShuffleMode::RandomTracks))?;
        player.lock().random_tracks = 1;
        player.enqueue(&[foreign, b])?;
        player.apply(Command::Prev)?;
        assert_eq!(player.snapshot().playhead.entry, Some(b));
        assert_eq!(player.snapshot().queue.as_ref(), &[foreign, b]);
        player.apply(Command::Next)?;
        assert_eq!(player.snapshot().playhead.entry, Some(foreign));
        player.apply(Command::Next)?;
        assert_eq!(player.snapshot().playhead.entry, Some(b));
        assert!(player.snapshot().queue.is_empty());

        // With repeat disabled, keep drawing, never the same live occurrence
        // twice in a row even though both rows name the same URI.
        for next in [a, b, a, b] {
            assert!(player.report_ended(player.snapshot().playhead.epoch));
            assert_eq!(player.snapshot().playhead.entry, Some(next));
        }
        assert_eq!(player.snapshot().loop_mode, LoopMode::None);
        player.apply(Command::SetLoop(LoopMode::Track))?;
        let head = player.snapshot().playhead;
        assert!(player.report_ended(head.epoch));
        assert_eq!(player.snapshot().playhead.entry, Some(b));

        // Two unsupported entries must stop rather than retry forever.
        assert!(player.report_error(player.snapshot().playhead.epoch, "unavailable"));
        assert_eq!(player.snapshot().playhead.entry, Some(a));
        assert!(player.report_error(player.snapshot().playhead.epoch, "unavailable"));
        assert_eq!(player.snapshot().playhead.status, PlaybackStatus::Stopped);

        // Additive v1 ID 4 must round-trip without remapping Albums/Folders.
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.json");
        player.save_session(&file)?;
        let bytes = std::fs::read(&file)?;
        let doc: serde_json::Value = serde_json::from_slice(&bytes)?;
        assert_eq!(doc["shuffle"].as_u64(), Some(4));
        assert_eq!(
            Player::load_session(&file)?.snapshot().shuffle,
            ShuffleMode::RandomTracks
        );
        Ok(())
    }

    #[test]
    fn legacy_date_and_random_sorts_preserve_exact_playlist_transport_and_undo() -> io::Result<()> {
        let player = Player::new();
        let control: &dyn Control = &player;
        let tab = control.snapshot().active.unwrap();
        let tracks = [
            ("later-month.flac", Some(("date", "2024-2"))),
            ("dupe.flac", Some(("year", "2024-10"))),
            ("missing.flac", None),
            ("dupe.flac", Some(("year", "2024-10"))),
            ("short-prefix.flac", Some(("date", "9"))),
        ]
        .into_iter()
        .map(|(uri, value)| {
            let mut track = ddb_playlist::uri_track(uri);
            if let Some((key, value)) = value {
                track.tags.insert(key.into(), vec![value.into()]);
            }
            track
        })
        .collect();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks,
        })?;
        let other = player.create_tab("Other")?;
        let foreign = insert_named(&player, other, &["untouched.flac"])[0];
        let order = |p: &Player| {
            p.snapshot().tabs[0]
                .entries
                .iter()
                .map(|row| row.id)
                .collect::<Vec<_>>()
        };
        let ids = order(&player);
        player.apply(Command::PlayEntry(ids[3]))?;
        player.enqueue(&[ids[1], foreign])?;
        player.apply(Command::Select {
            tab,
            entries: vec![ids[3], ids[1]],
        })?;
        let initial = control.snapshot();
        let rev =
            control.sort_playlist_matching(tab, initial.tabs[0].revision, PlaylistSort::Date)?;
        let date = order(&player);
        assert_eq!(date, [ids[2], ids[4], ids[1], ids[3], ids[0]]);
        assert_eq!(
            control.sort_playlist_matching(tab, rev, PlaylistSort::Date)?,
            rev
        );
        assert!(control
            .sort_playlist_matching(tab, initial.tabs[0].revision, PlaylistSort::Random)
            .is_err());
        assert_eq!(order(&player), date);

        player.lock().random_sort = 1;
        control.sort_playlist_matching(tab, rev, PlaylistSort::Random)?;
        let permutation = order(&player);
        assert_ne!(permutation, date);
        assert_eq!(
            permutation.iter().copied().collect::<BTreeSet<_>>(),
            ids.iter().copied().collect()
        );
        let after = control.snapshot();
        assert_eq!(
            after.tabs[0]
                .selected
                .iter()
                .copied()
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([ids[1], ids[3]])
        );
        assert_eq!(after.tabs[1], initial.tabs[1]);
        assert_eq!(after.playhead, initial.playhead);
        assert_eq!(after.queue, initial.queue);
        assert_eq!(after.shuffle, initial.shuffle);

        player.apply(Command::Undo)?;
        assert_eq!(order(&player), date);
        player.apply(Command::Undo)?;
        assert_eq!(order(&player), ids);
        player.apply(Command::Redo)?;
        player.apply(Command::Redo)?;
        assert_eq!(order(&player), permutation);
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.json");
        player.save_session(&file)?;
        let restored = Player::load_session(&file)?;
        assert_eq!(order(&restored), permutation);
        restored.restore_manual_order(tab)?;
        assert_eq!(order(&restored), ids);
        Ok(())
    }

    #[test]
    fn one_shot_title_format_sort_is_stable_and_undoable() -> io::Result<()> {
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let make_track = |name: &str, title: &str| {
            let mut row = ddb_playlist::uri_track(name);
            row.tags.insert("title".into(), vec![title.into()]);
            row
        };
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: [
                ("a.flac", "Set 10"),
                ("b.flac", "Set 2"),
                ("c.flac", "set 2"),
                ("d.flac", "Intro"),
            ]
            .into_iter()
            .map(|(name, title)| make_track(name, title))
            .collect(),
        })?;
        let other = player.create_tab("Unrelated")?;
        let other_ids = insert_named(&player, other, &["unchanged.flac"]);
        let order = |tab| {
            player
                .snapshot()
                .tabs
                .iter()
                .find(|row| row.id == tab)
                .unwrap()
                .entries
                .iter()
                .map(|row| row.id)
                .collect::<Vec<_>>()
        };
        let ids = order(tab);
        player.apply(Command::PlayEntry(ids[2]))?;
        let started = player.snapshot().playhead;
        assert!(player.report_ready(started.epoch, 44_100, Some(44_100), true));
        assert!(player.report_position(started.epoch, 12_345));
        player.enqueue(&[ids[1], ids[0]])?;
        player.apply(Command::Select {
            tab,
            entries: vec![ids[2], ids[0]],
        })?;
        let initial = player.snapshot();

        player
            .try_command(Command::SortPlaylist {
                tab,
                sort: PlaylistSort::TitleFormat {
                    expression: "%title%".into(),
                    direction: SortDirection::Ascending,
                },
            })
            .unwrap();
        assert_eq!(order(tab), [ids[3], ids[1], ids[2], ids[0]]);
        player.apply(Command::SortPlaylist {
            tab,
            sort: PlaylistSort::TitleFormat {
                expression: "$lower(%title%)".into(),
                direction: SortDirection::Descending,
            },
        })?;
        assert_eq!(order(tab), [ids[0], ids[1], ids[2], ids[3]]);
        let sorted = player.snapshot();
        assert_eq!(sorted.playhead, initial.playhead);
        assert_eq!(sorted.playing, initial.playing);
        assert_eq!(sorted.active, initial.active);
        assert_eq!(sorted.queue, initial.queue);
        assert_eq!(sorted.tabs[0].selected, initial.tabs[0].selected);
        assert_eq!(order(other), other_ids);

        for invalid in [
            "%title",
            "$no_such_sort_function()%title%",
            "$repeat(ab,65536)",
        ] {
            assert!(player.sort_playlist(tab, invalid, true).is_err());
            assert_eq!(player.snapshot(), sorted);
        }
        let events = player.subscribe(2);
        let request_id = player
            .try_command(Command::SortPlaylist {
                tab,
                sort: PlaylistSort::TitleFormat {
                    expression: "%title".into(),
                    direction: SortDirection::Ascending,
                },
            })
            .unwrap();
        assert!(matches!(
            events.try_recv(),
            Ok(Event::Failure { request_id: id, .. }) if id == request_id
        ));
        player.sort_playlist(tab, "%title%", false)?;
        assert_eq!(player.snapshot(), sorted);

        player.apply(Command::Undo)?;
        assert_eq!(order(tab), [ids[3], ids[1], ids[2], ids[0]]);
        player.apply(Command::Undo)?;
        assert_eq!(order(tab), ids);
        assert_eq!(player.snapshot().playhead, initial.playhead);
        player.apply(Command::Redo)?;
        assert_eq!(order(tab), [ids[3], ids[1], ids[2], ids[0]]);

        // Later insertion is not automatically sorted, and the previous manual
        // baseline remains available independently of the one-off order.
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![make_track("new.flac", "Aardvark")],
        })?;
        let with_new = order(tab);
        assert_eq!(with_new[..4], [ids[3], ids[1], ids[2], ids[0]]);
        player.restore_manual_order(tab)?;
        assert_eq!(order(tab), [ids[0], ids[1], ids[2], ids[3], with_new[4]]);

        player.set_autosort(tab, Some("%title%"), true)?;
        let auto = player.snapshot();
        assert!(player.sort_playlist(tab, "%title%", false).is_err());
        assert_eq!(player.snapshot(), auto);
        Ok(())
    }

    #[test]
    fn original_positions_follow_occurrences_across_sort_drag_undo_and_restart() -> io::Result<()> {
        let player = Player::new();
        let control: &dyn Control = &player;
        let tab = player.snapshot().active.unwrap();
        let [c1, a, c2, b] = insert_named(&player, tab, &["C.flac", "A.flac", "C.flac", "B.flac"])
            .try_into()
            .unwrap();
        let other = player.create_tab("Other")?;
        let [x] = insert_named(&player, other, &["X.flac"])
            .try_into()
            .unwrap();
        let view = |control: &dyn Control, id| {
            control
                .snapshot()
                .tabs
                .iter()
                .find(|tab| tab.id == id)
                .unwrap()
                .clone()
        };
        let indices = |control: &dyn Control, rows: &TabSnapshot| {
            let order = control.original_order(rows).unwrap();
            assert!(order.matches(rows));
            rows.entries
                .iter()
                .map(|row| (row.id, order.position(row.id).unwrap()))
                .collect::<Vec<_>>()
        };

        let start = view(control, tab);
        let baseline = control.original_order(&start).unwrap();
        assert_eq!(baseline.position(c1), Some(1));
        assert_eq!(baseline.position(c2), Some(3));
        assert_eq!(baseline.position(x), None);
        assert!(!baseline.matches(&view(control, other)));
        let mut copied_rows = start.clone();
        copied_rows.entries = start.entries.to_vec().into();
        assert!(control.original_order(&copied_rows).is_none());
        assert!(!baseline.matches(&copied_rows));

        player.apply(Command::Select {
            tab,
            entries: vec![c2, c1],
        })?;
        assert!(baseline.matches(&view(control, tab)));
        player.sort_playlist(tab, "%title%", true)?;
        assert!(control.original_order(&start).is_none());
        let sorted = view(control, tab);
        assert_eq!(
            indices(control, &sorted),
            [(a, 2), (b, 4), (c1, 1), (c2, 3)]
        );
        assert!(!baseline.matches(&sorted));
        assert_eq!(baseline.position(c2), Some(3)); // Frozen view remains unchanged.
        assert_eq!(indices(control, &view(control, other)), [(x, 1)]);

        player.apply(Command::Move {
            src: tab,
            dst: tab,
            entries: vec![b],
            before: Some(c1),
        })?;
        let dragged = view(control, tab);
        assert_eq!(
            indices(control, &dragged),
            [(a, 3), (b, 1), (c1, 2), (c2, 4)]
        );
        assert!(control.original_order(&sorted).is_none());
        player.apply(Command::Undo)?;
        let undone = view(control, tab);
        assert_eq!(
            indices(control, &undone),
            [(a, 2), (b, 4), (c1, 1), (c2, 3)]
        );
        assert!(Arc::ptr_eq(&undone.entries, &sorted.entries));
        assert!(control.original_order(&sorted).is_none()); // Undo advances the revision.
        player.apply(Command::Redo)?;
        assert_eq!(
            indices(control, &view(control, tab)),
            [(a, 3), (b, 1), (c1, 2), (c2, 4)]
        );

        player.set_autosort(tab, Some("%title%"), false)?;
        let saved = view(control, tab);
        assert_eq!(indices(control, &saved), [(c1, 2), (c2, 4), (b, 1), (a, 3)]);
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.json");
        player.save_session(&file)?;
        let restored = Player::load_session(&file)?;
        assert!(restored.original_order(&saved).is_none());
        let reloaded = view(&restored, tab);
        assert_eq!(indices(&restored, &reloaded), indices(control, &saved));
        restored.restore_manual_order(tab)?;
        assert_eq!(
            indices(&restored, &view(&restored, tab)),
            [(b, 1), (c1, 2), (a, 3), (c2, 4)]
        );
        Ok(())
    }

    #[test]
    fn playlist_manual_order_survives_sorted_drags_and_session_reload() -> io::Result<()> {
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let ids = insert_named(&player, tab, &["C.flac", "A.flac", "D.flac", "B.flac"]);
        let [c, a, d, b] = ids.try_into().unwrap();
        let other = player.create_tab("Requests")?;
        let requests = insert_named(&player, other, &["X.flac", "Y.flac"]);
        let [x, y] = requests.try_into().unwrap();
        let view = |player: &Player, playlist| {
            player
                .snapshot()
                .tabs
                .iter()
                .find(|row| row.id == playlist)
                .unwrap()
                .entries
                .iter()
                .map(|row| row.id)
                .collect::<Vec<_>>()
        };
        let move_before = |src, entry, before| {
            player.apply(Command::Move {
                src,
                dst: tab,
                entries: vec![entry],
                before: Some(before),
            })
        };
        let sort_by_title = || Command::SortPlaylist {
            tab,
            sort: PlaylistSort::TitleFormat {
                expression: "%title%".into(),
                direction: SortDirection::Ascending,
            },
        };
        let restore = || Command::SortPlaylist {
            tab,
            sort: PlaylistSort::OriginalOrder,
        };

        move_before(tab, b, a)?;
        assert_eq!(view(&player, tab), [c, b, a, d]);
        player.apply(Command::PlayEntry(d))?;
        player.apply(Command::Select {
            tab,
            entries: vec![b, d],
        })?;
        player.enqueue(&[x, a])?;
        let before = player.snapshot();
        player.apply(sort_by_title())?;
        assert_eq!(view(&player, tab), [a, b, c, d]);

        move_before(other, x, a)?;
        move_before(tab, d, c)?;
        player.apply(Command::Insert {
            tab,
            at: Some(b),
            tracks: vec![ddb_playlist::uri_track("M.flac")],
        })?;
        let inserted = view(&player, tab)[2];
        assert_eq!(view(&player, tab), [x, a, inserted, b, d, c]);
        player.apply(sort_by_title())?;
        let sorted = [a, b, c, d, inserted, x];
        assert_eq!(view(&player, tab), sorted);
        assert_eq!(view(&player, other), [y]);
        assert_eq!(player.snapshot().queue, before.queue);
        assert_eq!(player.snapshot().playhead, before.playhead);
        assert_eq!(player.snapshot().tabs[0].selected, before.tabs[0].selected);
        assert_eq!(player.snapshot().active, before.active);

        let dir = tempfile::tempdir()?;
        let file = dir.path().join("session.json");
        player.save_session(&file)?;
        let restored = Player::load_session(&file)?;
        assert_eq!(view(&restored, tab), sorted);
        assert_eq!(restored.snapshot().playhead.status, PlaybackStatus::Stopped);
        assert_eq!(restored.snapshot().queue, before.queue);

        restored.try_command(restore()).unwrap();
        let original = [d, c, inserted, b, x, a];
        assert_eq!(view(&restored, tab), original);
        assert_eq!(view(&restored, other), [y]);
        assert_eq!(restored.snapshot().tabs[0].selected.as_ref(), &[d, b]);
        restored.apply(Command::Undo)?;
        assert_eq!(view(&restored, tab), sorted);
        restored.apply(Command::Redo)?;
        assert_eq!(view(&restored, tab), original);
        assert_eq!(restored.snapshot().queue, before.queue);
        assert!(restored.resume_saved(true)?);
        assert_eq!(restored.snapshot().playhead.entry, Some(d));
        assert_eq!(restored.snapshot().playhead.status, PlaybackStatus::Paused);
        Ok(())
    }

    #[test]
    fn tag_refresh_updates_now_playing_without_resetting_the_row_or_transport() -> io::Result<()> {
        use ddb_plugin_api::{CueRef, TrackRange};

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("list.json");
        let session = dir.path().join("session.json");
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let mut track = ddb_playlist::uri_track("album.flac");
        track.key.range = TrackRange::new(44_100, Some(88_200))?;
        track.sample_rate = Some(44_100);
        track.cue = Some(CueRef {
            sheet_uri: "album.cue".into(),
            number: 2,
            embedded: false,
        });
        track.tags = TagMap::from([("title".into(), vec!["Before".into()])]);
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![track.clone(), track.clone()],
        })?;
        let initial = player.snapshot();
        let a = initial.tabs[0].entries[0].id;
        let b = initial.tabs[0].entries[1].id;
        player.apply(Command::Select {
            tab,
            entries: vec![a, b],
        })?;
        player.apply(Command::PlayEntry(a))?;
        let head = player.snapshot().playhead;
        assert!(player.report_ready(head.epoch, 44_100, Some(44_100), true));
        assert!(player.report_position(head.epoch, 12_345));
        player.apply(Command::Pause)?;
        player.enqueue(&[b])?;
        player.save_playlist(tab, Some(&path), false, false)?;
        player.rename_tab(tab, "Renamed".into())?;
        let before = player.snapshot();
        assert!(!player.playlist_dirty(tab)?);

        let tags = TagMap::from([("title".into(), vec!["After".into(), "Encore".into()])]);
        assert_eq!(
            player.refresh_tags_for_entries_checked(
                tab,
                before.tabs[0].revision,
                &[(a, before.tabs[0].entries[0].track.clone(), tags.clone())],
            )?,
            1
        );
        let after = player.snapshot();
        assert_eq!(after.playhead, before.playhead);
        assert_eq!(after.active, before.active);
        assert_eq!(after.queue, before.queue);
        assert_eq!(after.tabs[0].selected, before.tabs[0].selected);
        assert_eq!(
            after.tabs[0].revision,
            before.tabs[0].revision.wrapping_add(1)
        );
        assert_eq!(after.version, before.version.wrapping_add(1));
        let current = &after.tabs[0].entries[0];
        assert_eq!(current.id, a);
        assert_eq!(current.track.key, track.key);
        assert_eq!(current.track.cue, track.cue);
        assert_eq!(current.track.sample_rate, track.sample_rate);
        assert_eq!(current.track.tags, tags);
        assert!(Arc::ptr_eq(after.playing.as_ref().unwrap(), &current.track));
        assert_eq!(after.tabs[0].entries[1], before.tabs[0].entries[1]);
        assert_eq!(before.playing.as_ref().unwrap().tags, track.tags);
        assert!(player.playlist_dirty(tab)?);

        player.apply(Command::Undo)?;
        let undone = player.snapshot();
        assert_eq!(undone.tabs[0].title, initial.tabs[0].title);
        assert_eq!(undone.tabs[0].entries[0].track.tags, tags);
        player.apply(Command::Redo)?;
        let redone = player.snapshot();
        assert_eq!(redone.tabs[0].title, "Renamed");
        assert_eq!(redone.tabs[0].entries[0].track.tags, tags);

        player.save_session(&session)?;
        assert!(Player::load_session(&session)?.playlist_dirty(tab)?);
        player.save_playlist(tab, None, false, false)?;
        assert!(!player.playlist_dirty(tab)?);
        assert_eq!(player.refresh_tags_for_entries(&[(a, tags)]), 0);
        player.remove_entries(tab, &[a])?;
        let removed = player.snapshot();
        assert_eq!(player.refresh_tags_for_entries(&[(a, TagMap::new())]), 0);
        assert_eq!(player.snapshot(), removed);
        Ok(())
    }

    #[test]
    fn checked_metadata_refresh_rejects_partial_and_stale_batches() -> io::Result<()> {
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let other = player.create_tab("Other")?;
        let track = ddb_playlist::uri_track("/music/one.dsf");
        for owner in [tab, other] {
            player.apply(Command::Insert {
                tab: owner,
                at: None,
                tracks: vec![track.clone(), track.clone()],
            })?;
        }
        player.apply(Command::Select {
            tab,
            entries: vec![],
        })?;
        let before = player.snapshot();
        let first = &before.tabs[0].entries[0];
        let second = &before.tabs[0].entries[1];
        let foreign = &before.tabs[1].entries[0];
        let revision = before.tabs[0].revision;
        let fresh = TagMap::from([("title".into(), vec!["fresh".into()])]);
        let update = |row: &Entry| (row.id, row.track.clone(), fresh.clone());
        let forged = (second.id, Arc::new((*second.track).clone()), fresh.clone());
        for batch in [
            vec![update(first), forged],
            vec![update(first), update(foreign)],
            vec![update(first), update(first)],
        ] {
            assert!(player
                .refresh_tags_for_entries_checked(tab, revision, &batch)
                .is_err());
            assert_eq!(player.snapshot(), before);
        }
        assert!(player
            .refresh_tags_for_entries_checked(tab, revision.wrapping_add(1), &[update(first)])
            .is_err());
        assert!(player
            .refresh_tags_for_entries_checked(other, before.tabs[1].revision, &[update(foreign)],)
            .is_err());
        assert_eq!(player.snapshot(), before);

        let both = vec![update(first), update(second)];
        assert_eq!(
            player.refresh_tags_for_entries_checked(tab, revision, &both)?,
            2
        );
        let after = player.snapshot();
        assert_eq!(after.version, before.version + 1);
        assert_eq!(after.tabs[1], before.tabs[1]);
        assert!(player
            .refresh_tags_for_entries_checked(tab, revision, &both)
            .is_err());
        let no_change: Vec<_> = after.tabs[0].entries.iter().map(update).collect();
        assert_eq!(
            player.refresh_tags_for_entries_checked(tab, after.tabs[0].revision, &no_change,)?,
            0
        );
        assert_eq!(player.snapshot(), after);
        Ok(())
    }

    #[test]
    fn m3u_metadata_is_published_once_and_keeps_relative_duplicate_occurrences() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = std::fs::canonicalize(dir.path())?;
        let exports = root.join("exports");
        std::fs::create_dir(&exports)?;
        let path = exports.join("relative.m3u8");
        let input = b"#EXTM3U\n#EXTINF:44,Explicit - Saved title\n../music/a.flac\n../music/b.dsf\n../music/a.flac\n";
        std::fs::write(&path, input)?;
        let blank = exports.join("already-bound.m3u");
        std::fs::write(&blank, b"#EXTM3U\n")?;
        let player = Player::new();
        let previous = player.open_playlist(&blank)?;
        let before = player.snapshot();
        let tab = player.open_playlist_with_metadata(&path, |tracks| {
            // The source callback is not called under the state mutex, and no
            // partial playlist has been published by the time it can run.
            assert_eq!(player.snapshot(), before);
            assert_eq!(tracks.len(), 3);
            assert_eq!(tracks[0].key, tracks[2].key);
            assert_eq!(
                tracks[0].key.uri,
                exports.join("../music/a.flac").to_str().unwrap()
            );
            for (index, track) in tracks.iter_mut().enumerate() {
                track.sample_rate = Some(if index == 1 { 2_822_400 } else { 44_100 });
                track.tags.insert("title".into(), vec!["On disk".into()]);
                track
                    .tags
                    .insert("artist".into(), vec!["Media tags".into()]);
                track.tags.insert("duration".into(), vec!["14".into()]);
                track
                    .tags
                    .insert("duration_ms".into(), vec!["14000".into()]);
            }
            Ok(())
        })?;
        assert_ne!(tab, previous, "an empty tab with a binding is not reusable");
        let after = player.snapshot();
        assert_eq!(after.active, Some(tab));
        assert_eq!(after.version, before.version + 1);
        assert_eq!(after.playhead, before.playhead);
        assert_eq!(after.queue, before.queue);
        assert_eq!(after.tabs[0], before.tabs[0]);
        let rows = &after.tabs[1].entries;
        assert_eq!(rows.len(), 3);
        assert_ne!(rows[0].id, rows[2].id);
        assert_eq!(rows[0].track.key, rows[2].track.key);
        assert_eq!(rows[0].track.tags["title"], ["Saved title"]);
        assert_eq!(rows[0].track.tags["artist"], ["Explicit"]);
        assert_eq!(rows[0].track.tags["duration"], ["44"]);
        assert!(!rows[0].track.tags.contains_key("duration_ms"));
        assert_eq!(rows[1].track.sample_rate, Some(2_822_400));
        assert_eq!(rows[2].track.tags["title"], ["On disk"]);
        assert_eq!(rows[2].track.tags["duration_ms"], ["14000"]);
        assert_eq!(player.playlist_path(tab).as_deref(), Some(path.as_path()));
        assert!(!player.playlist_dirty(tab)?);
        assert_eq!(std::fs::read(&path)?.as_slice(), input);

        // An already opened document is reactivated rather than rescanned
        // or given different row identities.
        assert_eq!(
            player.open_playlist_with_metadata(&path, |_| {
                Err(io::Error::other(
                    "bound playlist must not be hydrated again",
                ))
            })?,
            tab
        );
        assert_eq!(player.snapshot().tabs[1], after.tabs[1]);
        Ok(())
    }

    #[test]
    fn m3u_metadata_cannot_retarget_a_later_view_or_replace_identity() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("two.m3u");
        std::fs::write(&path, b"a.flac\nb.flac\n")?;
        let player = Player::new();
        let before = player.snapshot();
        assert!(player
            .open_playlist_with_metadata(&path, |tracks| {
                tracks.swap(0, 1);
                Ok(())
            })
            .is_err());
        assert_eq!(player.snapshot(), before);
        assert!(player
            .open_playlist_with_metadata(&path, |_| Err(io::Error::other("media probe failed")))
            .is_err());
        assert_eq!(player.snapshot(), before);

        // Returning to the original tab is still a newer view choice.
        let prior = before.active.unwrap();
        assert!(player
            .open_playlist_with_metadata(&path, |_| {
                player.create_tab("Explicit tab choice")?;
                player.apply(Command::Select {
                    tab: prior,
                    entries: vec![],
                })
            })
            .is_err());
        let changed = player.snapshot();
        assert_eq!(changed.active, Some(prior));
        assert_eq!(changed.tabs.len(), 2);
        assert!(changed.tabs.iter().all(|tab| tab.entries.is_empty()));
        assert!(changed
            .tabs
            .iter()
            .all(|tab| player.playlist_path(tab.id).is_none()));
        Ok(())
    }

    #[test]
    fn other_playlist_formats_keep_the_existing_open_path() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("one.pls");
        std::fs::write(
            &path,
            b"[playlist]\nFile1=a.flac\nNumberOfEntries=1\nVersion=2\n",
        )?;
        let player = Player::new();
        let tab = player.open_playlist_with_metadata(&path, |_| {
            Err(io::Error::other("non-M3U must not invoke media enrichment"))
        })?;
        let snapshot = player.snapshot();
        assert_eq!(snapshot.active, Some(tab));
        assert_eq!(snapshot.tabs[0].entries.len(), 1);
        assert_eq!(snapshot.tabs[0].entries[0].track.sample_rate, None);
        assert!(!player.playlist_dirty(tab)?);
        Ok(())
    }

    #[test]
    fn relative_playlist_survives_moving_the_media_tree() -> io::Result<()> {
        use ddb_plugin_api::{CueRef, TrackRange};
        use std::fs;

        let dir = tempfile::tempdir()?;
        let original = dir.path().join("first computer");
        let moved = dir.path().join("second computer");
        let image = "music/suite ♫.flac";
        let sheet = "music/suite.cue";
        let list = "lists/live.json";
        let stream = "https://example.invalid/radio?quality=high";
        fs::create_dir_all(original.join("music"))?;
        fs::create_dir_all(original.join("lists"))?;
        fs::File::create(original.join(image))?;
        fs::File::create(original.join(sheet))?;

        let mut track = ddb_playlist::uri_track(original.join(image).to_str().unwrap());
        track.key.range = TrackRange::new(44_100, Some(88_200))?;
        track.sample_rate = Some(44_100);
        track.cue = Some(CueRef {
            sheet_uri: original.join(sheet).to_str().unwrap().into(),
            number: 2,
            embedded: false,
        });
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![track.clone(), ddb_playlist::uri_track(stream)],
        })?;
        player.save_playlist(tab, Some(&original.join(list)), true, false)?;
        let stored: serde_json::Value = serde_json::from_slice(&fs::read(original.join(list))?)?;
        assert_eq!(stored["tracks"][0]["uri"], format!("../{image}"));
        assert_eq!(
            stored["tracks"][0]["cue"]["sheet_uri"],
            format!("../{sheet}")
        );
        assert_eq!(stored["tracks"][1]["uri"], stream);

        fs::rename(&original, &moved)?;
        let player = Player::new();
        let tab = player.open_playlist(&moved.join(list))?;
        let snapshot = player.snapshot();
        let entries = &snapshot
            .tabs
            .iter()
            .find(|row| row.id == tab)
            .unwrap()
            .entries;
        assert_eq!(entries.len(), 2);
        let local = &entries[0].track;
        assert_eq!(
            fs::canonicalize(&local.key.uri)?,
            fs::canonicalize(moved.join(image))?
        );
        let cue = local.cue.as_ref().unwrap();
        assert_eq!(
            fs::canonicalize(&cue.sheet_uri)?,
            fs::canonicalize(moved.join(sheet))?
        );
        assert_eq!(local.key.range, track.key.range);
        assert_eq!(local.sample_rate, track.sample_rate);
        assert_eq!((cue.number, cue.embedded), (2, false));
        assert_eq!(entries[1].track.key.uri, stream);
        assert_eq!(
            player.playlist_path(tab),
            Some(fs::canonicalize(moved.join(list))?)
        );
        assert!(!player.playlist_dirty(tab)?);
        Ok(())
    }

    #[test]
    fn save_as_refuses_to_replace_a_destination_when_every_row_would_be_omitted() -> io::Result<()>
    {
        use std::fs;
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("исходный.json");
        let mut cue = ddb_playlist::uri_track(dir.path().join("аудио.wav").to_str().unwrap());
        cue.key.range = ddb_plugin_api::TrackRange::new(588, Some(44_100))?;
        cue.cue = Some(ddb_plugin_api::CueRef {
            sheet_uri: dir.path().join("раскладка.cue").to_str().unwrap().into(),
            number: 1,
            embedded: false,
        });
        let mut chapter = cue.clone();
        chapter.cue = None;
        chapter.key.range = ddb_plugin_api::TrackRange::new(0, Some(588))?;
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![cue, chapter],
        })?;
        player.save_playlist(tab, Some(&source), true, false)?;
        let stored = fs::read(&source)?;
        let snapshot = player.snapshot();
        for ext in ["m3u", "m3u8", "pls", "xspf"] {
            let existing = dir.path().join(format!("не заменять.{ext}"));
            let fresh = dir.path().join(format!("не создавать.{ext}"));
            let sentinel = b"existing destination must survive";
            fs::write(&existing, sentinel)?;
            for path in [&existing, &fresh] {
                let refused = player
                    .save_playlist(tab, Some(path), true, false)
                    .unwrap_err();
                assert_eq!(
                    refused.to_string(),
                    "playlist format cannot represent 2 subtrack(s)"
                );
                let still_refused = player
                    .save_playlist(tab, Some(path), true, true)
                    .unwrap_err();
                assert_eq!(still_refused.kind(), io::ErrorKind::InvalidInput);
                assert_eq!(
                    still_refused.to_string(),
                    "none of these tracks can be saved in this format; choose JSON"
                );
            }
            assert_eq!(fs::read(existing)?, sentinel);
            assert!(!fresh.exists());
            assert_eq!(player.snapshot(), snapshot);
            assert_eq!(player.playlist_path(tab), Some(source.clone()));
            assert!(!player.playlist_dirty(tab)?);
            assert_eq!(fs::read(&source)?, stored);
        }

        let empty = player.create_tab("Intentionally empty")?;
        let empty_path = dir.path().join("пустой.m3u8");
        player.save_playlist(empty, Some(&empty_path), true, false)?;
        assert!(ddb_playlist::load(&empty_path)?.is_empty());
        Ok(())
    }

    #[test]
    fn save_as_origins_and_undo_clean_state() {
        let (player, tab, ids) = loaded();
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("songs.json");
        player
            .save_playlist(tab, Some(&path), false, false)
            .unwrap();
        player
            .apply(Command::Move {
                src: tab,
                dst: tab,
                entries: vec![ids[0]],
                before: None,
            })
            .unwrap();
        assert!(player.playlist_dirty(tab).unwrap());
        player.apply(Command::Undo).unwrap();
        assert!(!player.playlist_dirty(tab).unwrap());
        assert_eq!(player.open_playlist(&path).unwrap(), tab);
        assert_eq!(player.snapshot().tabs.len(), 1);
    }
}
