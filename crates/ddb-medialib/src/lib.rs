//! Scanning and querying a local media index independent of GTK.
#![forbid(unsafe_code)]

mod custom_query;
pub use custom_query::{
    CustomKey, CustomNode, CustomPath, CustomPreset, CustomPresets, CustomQuery, CustomScope,
    MAX_CUSTOM_LEVELS, MAX_CUSTOM_PAGE, MAX_CUSTOM_PRESETS,
};

mod tree_presets;
pub use tree_presets::{PresetAlbumKey, PresetKey, PresetQuery, TreePreset};

use ddb_plugin_api::{CueRef, Encoding, Format, TagMap, Track, TrackKey, TrackRange};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs,
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_INDEX_BYTES: u64 = 512 * 1024 * 1024;
const SMART_RESULT_LIMIT: usize = 10_000;

#[derive(Clone, Debug)]
pub struct Root {
    pub path: PathBuf,
    pub follow_links: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Library {
    files: BTreeMap<PathBuf, RootIndex>,
    pub offline: BTreeSet<PathBuf>,
    revision: u64,
    search_index: Arc<std::collections::HashMap<TrackKey, String>>,
    cue_covered_uris: Arc<HashSet<String>>,
}

impl PartialEq for Library {
    fn eq(&self, other: &Self) -> bool {
        self.files == other.files && self.offline == other.offline
    }
}

impl Eq for Library {}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct RootIdentity {
    device: u64,
    inode: u64,
    mountpoint: bool,
}

impl RootIdentity {
    fn read(path: &Path) -> io::Result<Self> {
        let meta = fs::metadata(path)?;
        if !meta.is_dir() {
            return Err(io::Error::other("library root is not a directory"));
        }
        let device = meta.dev();
        let mountpoint = path
            .parent()
            .and_then(|parent| fs::metadata(parent).ok())
            .is_some_and(|parent| parent.dev() != device);
        Ok(Self {
            device,
            inode: meta.ino(),
            mountpoint,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
enum RootIndex {
    Tracked {
        identity: RootIdentity,
        files: Vec<File>,
    },
    Legacy(Vec<File>),
}

impl RootIndex {
    fn files(&self) -> &[File] {
        match self {
            Self::Tracked { files, .. } | Self::Legacy(files) => files,
        }
    }

    fn files_mut(&mut self) -> &mut [File] {
        match self {
            Self::Tracked { files, .. } | Self::Legacy(files) => files,
        }
    }

    fn can_publish(&self, next: &Self) -> bool {
        let Self::Tracked { identity, files } = next else {
            return false;
        };
        match self {
            Self::Tracked { identity: old, .. } => {
                // A bare mount directory may still exist after the volume is gone.
                // A replacement mount with real tracks can establish a new identity.
                !(self.exposes_underlying_dir(*identity)
                    || *old != *identity && files.is_empty() && !self.files().is_empty())
            }
            Self::Legacy(previous) => previous.is_empty() || !files.is_empty(),
        }
    }

    fn exposes_underlying_dir(&self, next: RootIdentity) -> bool {
        matches!(self, Self::Tracked { identity, .. } if identity.mountpoint && !next.mountpoint)
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
enum IndexedEncoding {
    Signed { valid_bits: u8 },
    Float,
    Dsd,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct IndexedFormat {
    rate: u32,
    channels: u16,
    channel_mask: u32,
    encoding: IndexedEncoding,
}

impl From<Format> for IndexedFormat {
    fn from(format: Format) -> Self {
        let encoding = match format.encoding {
            Encoding::S32 { valid_bits } => IndexedEncoding::Signed { valid_bits },
            Encoding::F32 => IndexedEncoding::Float,
            Encoding::DsdMsb => IndexedEncoding::Dsd,
        };
        Self {
            rate: format.rate,
            channels: format.channels,
            channel_mask: format.channel_mask,
            encoding,
        }
    }
}

impl From<IndexedFormat> for Format {
    fn from(format: IndexedFormat) -> Self {
        let encoding = match format.encoding {
            IndexedEncoding::Signed { valid_bits } => Encoding::S32 { valid_bits },
            IndexedEncoding::Float => Encoding::F32,
            IndexedEncoding::Dsd => Encoding::DsdMsb,
        };
        Self {
            rate: format.rate,
            channels: format.channels,
            channel_mask: format.channel_mask,
            encoding,
        }
    }
}

/// Facts supplied by the scanner after inspecting this exact track or CUE source.
#[derive(Clone, Debug)]
pub struct ProbedTrack {
    pub track: Track,
    pub source_format: Option<Format>,
}

/// Borrowed metadata for smart predicates. Absent evidence stays unknown.
#[derive(Clone, Copy, Debug)]
pub struct SmartFacts<'a> {
    pub tags: &'a TagMap,
    pub sample_rate: Option<u32>,
    pub source_format: Option<Format>,
}

/// Independent, bounded rows drawn from a single revision of the index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SmartEntries {
    pub revision: u64,
    pub tracks: Vec<Arc<Track>>,
    pub truncated: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ScanProgress {
    pub done: u64,
    pub total: u64,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    ctime_sec: i64,
    ctime_nsec: i64,
}

impl FileStamp {
    fn from_metadata(meta: &fs::Metadata) -> Self {
        Self {
            len: meta.len(),
            mtime_sec: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime_sec: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        }
    }

    fn is_stable(&self, now_sec: i64) -> bool {
        now_sec.saturating_sub(self.mtime_sec) >= 2 && now_sec.saturating_sub(self.ctime_sec) >= 2
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct File {
    path: PathBuf,
    uri: String,
    stream: Option<u32>,
    rate: Option<u32>,
    start: u64,
    end: Option<u64>,
    tags: TagMap,
    cue: Option<(String, u32, bool)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_format: Option<IndexedFormat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stamp: Option<FileStamp>,
}

impl File {
    fn new(path: PathBuf, track: Track) -> Self {
        let Track {
            key,
            sample_rate,
            tags,
            cue,
        } = track;
        Self {
            path,
            uri: key.uri,
            stream: key.stream,
            rate: sample_rate,
            start: key.range.start,
            end: key.range.end,
            tags,
            cue: cue.map(|cue| (cue.sheet_uri, cue.number, cue.embedded)),
            source_format: None,
            stamp: None,
        }
    }

    fn with_format(path: PathBuf, probed: ProbedTrack) -> Self {
        let mut file = Self::new(path, probed.track);
        file.source_format = probed
            .source_format
            .filter(|format| format.validate().is_ok())
            .map(IndexedFormat::from);
        file
    }

    fn with_format_and_stamp(path: PathBuf, probed: ProbedTrack, stamp: FileStamp) -> Self {
        let mut file = Self::with_format(path, probed);
        file.stamp = Some(stamp);
        file
    }

    fn smart_facts(&self) -> SmartFacts<'_> {
        SmartFacts {
            tags: &self.tags,
            sample_rate: self.rate.filter(|rate| *rate != 0),
            source_format: self
                .source_format
                .map(Format::from)
                .filter(|format| format.validate().is_ok()),
        }
    }

    fn key(&self) -> TrackKey {
        TrackKey {
            uri: self.uri.clone(),
            stream: self.stream,
            range: TrackRange {
                start: self.start,
                end: self.end,
            },
        }
    }

    fn track(&self) -> Track {
        Track {
            key: self.key(),
            sample_rate: self.rate,
            tags: self.tags.clone(),
            cue: self
                .cue
                .as_ref()
                .map(|(sheet_uri, number, embedded)| CueRef {
                    sheet_uri: sheet_uri.clone(),
                    number: *number,
                    embedded: *embedded,
                }),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Group {
    Folder,
    Artist,
    Genre,
    Album,
}

/// Album identity is a pair, never a display label or concatenation of tags.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct AlbumKey {
    pub artist: Option<String>,
    pub title: Option<String>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum GroupKey {
    Folder(PathBuf),
    Name(String),
    Album(AlbumKey),
}

type Probe<'a> = dyn Fn(&Path) -> io::Result<Vec<Track>> + 'a;
type FormatProbe<'a> = dyn Fn(&Path) -> io::Result<Vec<ProbedTrack>> + 'a;

impl Library {
    /// Runtime revision of this library instance and its snapshots, not a persisted counter.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Invalidate view keys on a new scan scope even when every indexed row
    /// happened to stay the same. The scope revision is runtime-only.
    pub fn advance_scope_revision(&mut self) -> io::Result<()> {
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or_else(|| io::Error::other("library view revisions are exhausted"))?;
        Ok(())
    }

    fn retain_configured_roots(&mut self, roots: &[Root]) -> bool {
        let old = (self.files.len(), self.offline.len());
        let configured = |path: &PathBuf| roots.iter().any(|root| path == &root.path);
        self.files.retain(|path, _| configured(path));
        self.offline.retain(configured);
        old != (self.files.len(), self.offline.len())
    }

    pub fn retain_roots(&mut self, roots: &[Root]) {
        if self.retain_configured_roots(roots) {
            self.rebuild_search_index();
            self.revision = self.revision.wrapping_add(1);
        }
    }

    /// Scan with the existing probe API. A track's signal family remains unknown.
    pub fn refresh(&mut self, roots: &[Root], probe: &Probe<'_>) {
        self.refresh_with_formats(roots, &|path| {
            probe(path).map(|tracks| {
                tracks
                    .into_iter()
                    .map(|track| ProbedTrack {
                        track,
                        source_format: None,
                    })
                    .collect()
            })
        });
    }

    /// Scan with optional decoder-confirmed formats. Each successful root scan
    /// publishes as a unit. An unavailable root retains its last index.
    pub fn refresh_with_formats(&mut self, roots: &[Root], probe: &FormatProbe<'_>) {
        // This callback cannot interrupt a normal scan.
        let _ = self.refresh_with_formats_until(roots, probe, &|| false);
    }

    /// Scan a private working copy. On interruption it may contain partial
    /// changes; the caller must discard it rather than publish it.
    pub fn refresh_with_formats_until(
        &mut self,
        roots: &[Root],
        probe: &FormatProbe<'_>,
        cancelled: &dyn Fn() -> bool,
    ) -> io::Result<()> {
        check_cancelled(cancelled)?;
        let mut changed = self.retain_configured_roots(roots);
        let mut offline = BTreeSet::new();
        for root in roots {
            check_cancelled(cancelled)?;
            let previous = self.files.get(&root.path);
            let scanned = scan(root, previous, probe, cancelled);
            check_cancelled(cancelled)?;
            match scanned {
                Ok(records) if previous.is_none_or(|previous| previous.can_publish(&records)) => {
                    if previous != Some(&records) {
                        self.files.insert(root.path.clone(), records);
                        changed = true;
                    }
                }
                _ => {
                    offline.insert(root.path.clone());
                }
            }
        }
        if self.offline != offline {
            self.offline = offline;
            changed = true;
        }
        if changed {
            self.rebuild_search_index();
            self.revision = self.revision.wrapping_add(1);
        }
        check_cancelled(cancelled)
    }

    /// Scan a private working copy using incremental file stamps, non-audio
    /// skipping, bounded parallel probing, and progress callbacks.
    pub fn refresh_with_formats_parallel(
        &mut self,
        roots: &[Root],
        probe: &(dyn Fn(&Path) -> io::Result<Vec<ProbedTrack>> + Sync),
        cancelled: &(dyn Fn() -> bool + Sync),
        progress: &(dyn Fn(ScanProgress) + Sync),
    ) -> io::Result<()> {
        check_cancelled(cancelled)?;
        progress(ScanProgress { done: 0, total: 0 });
        let mut changed = self.retain_configured_roots(roots);
        let mut offline = BTreeSet::new();
        let now_sec = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);

        struct PlannedRoot {
            root_path: PathBuf,
            canonical_root: PathBuf,
            identity: RootIdentity,
            cached: Vec<File>,
            to_probe: Vec<(PathBuf, FileStamp)>,
        }

        let mut planned = Vec::with_capacity(roots.len());
        for root in roots {
            check_cancelled(cancelled)?;
            let previous = self.files.get(&root.path);
            let discovered = match discover_files(root, previous, cancelled) {
                Ok(v) => v,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => return Err(err),
                Err(_) => {
                    offline.insert(root.path.clone());
                    continue;
                }
            };
            let (canonical_root, identity, files) = discovered;
            let mut prev_map: HashMap<&Path, Vec<&File>> = HashMap::new();
            if let Some(prev) = previous {
                for f in prev.files() {
                    prev_map.entry(f.path.as_path()).or_default().push(f);
                }
            }

            let mut current_cue_paths: HashSet<&Path> = HashSet::new();
            let mut dirty_cue_dirs: HashSet<PathBuf> = HashSet::new();
            for (path, stamp) in &files {
                if is_cue(path) {
                    current_cue_paths.insert(path.as_path());
                    let unchanged = stamp.is_stable(now_sec)
                        && prev_map.get(path.as_path()).is_some_and(|entries| {
                            !entries.is_empty() && entries.iter().all(|e| e.stamp == Some(*stamp))
                        });
                    if !unchanged {
                        if let Some(dir) = path.parent() {
                            dirty_cue_dirs.insert(dir.to_path_buf());
                        }
                    }
                }
            }
            for prev_path in prev_map.keys() {
                if is_cue(prev_path) && !current_cue_paths.contains(prev_path) {
                    if let Some(dir) = prev_path.parent() {
                        dirty_cue_dirs.insert(dir.to_path_buf());
                    }
                }
            }

            let mut cached = Vec::new();
            let mut to_probe = Vec::new();
            for (path, stamp) in files {
                let cue_file = is_cue(&path);
                let in_dirty_dir = path
                    .parent()
                    .is_some_and(|dir| dirty_cue_dirs.contains(dir));
                let can_reuse = !cue_file
                    && !in_dirty_dir
                    && stamp.is_stable(now_sec)
                    && prev_map.get(path.as_path()).is_some_and(|entries| {
                        !entries.is_empty() && entries.iter().all(|e| e.stamp == Some(stamp))
                    });
                if can_reuse {
                    if let Some(entries) = prev_map.get(path.as_path()) {
                        cached.extend(entries.iter().map(|e| (*e).clone()));
                    }
                } else {
                    to_probe.push((path, stamp));
                }
            }

            planned.push(PlannedRoot {
                root_path: root.path.clone(),
                canonical_root,
                identity,
                cached,
                to_probe,
            });
        }

        let total: u64 = planned.iter().map(|r| r.to_probe.len() as u64).sum();
        progress(ScanProgress { done: 0, total });
        let done = AtomicU64::new(0);

        for plan in planned {
            check_cancelled(cancelled)?;
            let mut records = plan.cached;
            if !plan.to_probe.is_empty() {
                let to_probe = &plan.to_probe;
                let workers = std::thread::available_parallelism()
                    .map(usize::from)
                    .unwrap_or(4)
                    .clamp(1, 8)
                    .min(to_probe.len());
                let cursor = AtomicUsize::new(0);
                let probed_out: Mutex<Vec<File>> = Mutex::new(Vec::new());
                let aborted: Mutex<Option<io::Error>> = Mutex::new(None);
                std::thread::scope(|s| {
                    for _ in 0..workers {
                        s.spawn(|| {
                            let mut local = Vec::new();
                            loop {
                                let idx = cursor.fetch_add(1, Ordering::Relaxed);
                                if idx >= to_probe.len() {
                                    break;
                                }
                                if let Err(err) = check_cancelled(cancelled) {
                                    let mut guard = aborted
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    if guard.is_none() {
                                        *guard = Some(err);
                                    }
                                    break;
                                }
                                let (ref path, stamp) = to_probe[idx];
                                if let Ok(tracks) = probe(path) {
                                    local.extend(tracks.into_iter().map(|track| {
                                        File::with_format_and_stamp(path.clone(), track, stamp)
                                    }));
                                }
                                let d = done.fetch_add(1, Ordering::Relaxed) + 1;
                                progress(ScanProgress { done: d, total });
                            }
                            if !local.is_empty() {
                                let mut guard = probed_out
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                guard.extend(local);
                            }
                        });
                    }
                });
                if let Some(err) = aborted
                    .into_inner()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                {
                    return Err(err);
                }
                records.extend(
                    probed_out
                        .into_inner()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                );
            }

            sort_records(&mut records);
            check_cancelled(cancelled)?;
            let unchanged_root = plan
                .root_path
                .canonicalize()
                .ok()
                .zip(plan.root_path.canonicalize().ok().and_then(|p| RootIdentity::read(&p).ok()))
                .is_some_and(|(after, id)| plan.canonical_root == after && plan.identity == id);
            if !unchanged_root {
                offline.insert(plan.root_path);
                continue;
            }
            let next_index = RootIndex::Tracked {
                identity: plan.identity,
                files: records,
            };
            let previous = self.files.get(&plan.root_path);
            if previous.is_none_or(|prev| prev.can_publish(&next_index)) {
                if previous != Some(&next_index) {
                    self.files.insert(plan.root_path, next_index);
                    changed = true;
                }
            } else {
                offline.insert(plan.root_path);
            }
        }

        if self.offline != offline {
            self.offline = offline;
            changed = true;
        }
        if changed {
            self.rebuild_search_index();
            self.revision = self.revision.wrapping_add(1);
        }
        check_cancelled(cancelled)
    }

    /// Filter one immutable index snapshot, with no source I/O or decoder probes.
    /// The limit is capped at 10,000. Deduplicated matches follow indexed root,
    /// file path and segment order, and use only metadata provided by the scan.
    pub fn smart_entries(
        &self,
        limit: usize,
        mut matches: impl FnMut(SmartFacts<'_>) -> bool,
    ) -> SmartEntries {
        let mut entries = SmartEntries {
            revision: self.revision,
            tracks: Vec::new(),
            truncated: false,
        };
        let limit = limit.min(SMART_RESULT_LIMIT);
        let mut seen = HashSet::new();
        for file in self.visible_files() {
            if !matches(file.smart_facts())
                || !seen.insert((&file.uri, file.stream, file.start, file.end))
            {
                continue;
            }
            if entries.tracks.len() == limit {
                entries.truncated = true;
                break;
            }
            entries.tracks.push(Arc::new(file.track()));
        }
        entries
    }

    /// Read the exact source/range keys for one published index.
    pub fn track_keys(&self) -> impl Iterator<Item = TrackKey> + '_ {
        self.visible_files().map(File::key)
    }

    /// Highest-ranked results, stably ordered on ties, without cloning
    /// sources or retaining more than the requested number of candidates.
    pub fn ranked_smart_entries(
        &self,
        limit: usize,
        mut rank: impl FnMut(&TrackKey) -> Option<u64>,
    ) -> SmartEntries {
        let limit = limit.min(SMART_RESULT_LIMIT);
        let mut seen = HashSet::new();
        let mut best = std::collections::BTreeMap::new();
        let mut matches = 0usize;
        for (index, file) in self.visible_files().enumerate() {
            let key = file.key();
            let Some(score) = rank(&key) else {
                continue;
            };
            if !seen.insert(key) {
                continue;
            }
            matches += 1;
            if limit == 0 {
                continue;
            }
            let order = (std::cmp::Reverse(score), index);
            if best.len() == limit
                && best
                    .last_key_value()
                    .is_some_and(|(worst, _)| order >= *worst)
            {
                continue;
            }
            best.insert(order, file);
            if best.len() > limit {
                best.pop_last();
            }
        }
        SmartEntries {
            revision: self.revision,
            tracks: best
                .into_values()
                .map(|file| Arc::new(file.track()))
                .collect(),
            truncated: matches > limit,
        }
    }

    fn search_text(file: &File) -> String {
        let mut text = file.path.to_string_lossy().into_owned();
        text.push(' ');
        text.push_str(&file.uri);
        for (field, values) in &file.tags {
            text.push(' ');
            text.push_str(field);
            for value in values {
                text.push(' ');
                text.push_str(value);
            }
        }
        text.to_lowercase()
    }

    fn is_shadowed_by_cue(&self, file: &File) -> bool {
        file.cue.is_none() && self.cue_covered_uris.contains(&file.uri)
    }

    fn visible_files(&self) -> impl Iterator<Item = &File> {
        self.files
            .values()
            .flat_map(RootIndex::files)
            .filter(|file| !self.is_shadowed_by_cue(file))
    }

    fn rebuild_search_index(&mut self) {
        let mut search_index = HashMap::new();
        let mut cue_covered_uris = HashSet::new();
        for file in self.files.values().flat_map(RootIndex::files) {
            if file.cue.is_some() {
                cue_covered_uris.insert(file.uri.clone());
            }
            search_index.insert(file.key(), Self::search_text(file));
        }
        self.search_index = Arc::new(search_index);
        self.cue_covered_uris = Arc::new(cue_covered_uris);
    }

    fn matching_files(&self, words: &str) -> impl Iterator<Item = &File> {
        let terms: Vec<_> = words
            .to_lowercase()
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let mut seen = HashSet::new();
        self.visible_files().filter(move |file| {
                if !seen.insert(file.key()) {
                    return false;
                }
                if terms.is_empty() {
                    return true;
                }
                let matches = |text: &str| terms.iter().all(|term| text.contains(term.as_str()));
                self.search_index
                    .get(&file.key())
                    .map_or_else(|| matches(&Self::search_text(file)), |text| matches(text))
            })
    }

    pub fn query(&self, group: Group, words: &str) -> Query {
        let mut entries = BTreeMap::<GroupKey, Vec<Arc<Track>>>::new();
        for file in self.matching_files(words) {
            let track = Arc::new(file.track());
            let keys = match group {
                Group::Folder => vec![GroupKey::Folder(
                    file.path
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_default(),
                )],
                Group::Artist => tags(&file.tags, "artist")
                    .into_iter()
                    .map(GroupKey::Name)
                    .collect(),
                Group::Genre => tags(&file.tags, "genre")
                    .into_iter()
                    .map(GroupKey::Name)
                    .collect(),
                Group::Album => {
                    let artist = first_tag(
                        &file.tags,
                        &[
                            "album artist",
                            "albumartist",
                            "band",
                            "artist",
                            "composer",
                            "performer",
                        ],
                    );
                    let title = first_tag(&file.tags, &["album", "venue"]).or_else(|| {
                        artist
                            .is_none()
                            .then(|| folder_display_name(&file.path))
                            .flatten()
                    });
                    vec![GroupKey::Album(AlbumKey { artist, title })]
                }
            };
            for key in keys {
                entries.entry(key).or_default().push(track.clone());
            }
        }
        Query { entries }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec(&self.files)?;
        if bytes.len() as u64 > MAX_INDEX_BYTES {
            return Err(io::Error::other("library index exceeds size limit"));
        }
        let mut temp = path.to_path_buf();
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::other("invalid index path"))?;
        let mut name = name.to_os_string();
        name.push(format!(".{}.tmp", std::process::id()));
        temp.set_file_name(name);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        let result = file
            .write_all(&bytes)
            .and_then(|()| file.sync_all())
            .and_then(|()| fs::rename(&temp, path));
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        let file = fs::File::open(path)?;
        let mut bytes = Vec::new();
        file.take(MAX_INDEX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_INDEX_BYTES {
            return Err(io::Error::other("library index exceeds size limit"));
        }
        let mut files: BTreeMap<PathBuf, RootIndex> = serde_json::from_slice(&bytes)?;
        for root in files.values_mut() {
            sort_records(root.files_mut());
        }
        let mut library = Self {
            files,
            ..Self::default()
        };
        library.rebuild_search_index();
        Ok(library)
    }
}

fn tags(tags: &TagMap, name: &str) -> Vec<String> {
    tags.iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, values)| {
            values
                .iter()
                .filter(|val| !val.is_empty())
                .cloned()
                .collect::<BTreeSet<_>>()
        })
        .filter(|values| !values.is_empty())
        .unwrap_or_else(|| BTreeSet::from(["Unknown".into()]))
        .into_iter()
        .collect()
}

fn folder_display_name(path: &Path) -> Option<String> {
    let name = path.parent()?.file_name()?.to_string_lossy();
    let trimmed = name.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn first_tag(tags: &TagMap, names: &[&str]) -> Option<String> {
    names
        .iter()
        .filter_map(|name| tags.get(*name))
        .flatten()
        .find_map(|value| {
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_owned())
        })
}

pub struct Query {
    entries: BTreeMap<GroupKey, Vec<Arc<Track>>>,
}

impl Query {
    pub fn groups(&self, offset: usize, limit: usize) -> impl Iterator<Item = (&GroupKey, usize)> {
        self.entries
            .iter()
            .skip(offset)
            .take(limit)
            .map(|(group, rows)| (group, rows.len()))
    }

    /// The ordered tracks of one exact group without expanding or cloning its
    /// neighbors. Folder groups contain direct tracks, never descendants.
    pub fn group_tracks(&self, group: &GroupKey) -> &[Arc<Track>] {
        self.entries.get(group).map_or(&[], Vec::as_slice)
    }

    pub fn selection<'a>(&self, groups: impl IntoIterator<Item = &'a GroupKey>) -> Vec<Arc<Track>> {
        let mut seen = HashSet::new();
        groups
            .into_iter()
            .filter_map(|group| self.entries.get(group))
            .flatten()
            .filter(|track| seen.insert(&track.key))
            .cloned()
            .collect()
    }
}

fn sort_records(records: &mut [File]) {
    records.sort_by(|a, b| {
        (
            &a.path,
            a.cue.as_ref().map(|(_, number, _)| *number),
            a.start,
            a.stream,
            a.end,
            &a.uri,
        )
            .cmp(&(
                &b.path,
                b.cue.as_ref().map(|(_, number, _)| *number),
                b.start,
                b.stream,
                b.end,
                &b.uri,
            ))
    });
}

fn check_cancelled(cancelled: &dyn Fn() -> bool) -> io::Result<()> {
    if cancelled() {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "library scan was cancelled",
        ))
    } else {
        Ok(())
    }
}

fn is_cue(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cue"))
}

fn is_ignored_non_audio(path: &Path) -> bool {
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        if matches!(
            name.to_ascii_lowercase().as_str(),
            ".ds_store" | "thumbs.db" | ".directory" | "desktop.ini"
        ) {
            return true;
        }
    }
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "jpg"
            | "jpeg"
            | "png"
            | "webp"
            | "gif"
            | "bmp"
            | "tif"
            | "tiff"
            | "svg"
            | "ico"
            | "avif"
            | "heic"
            | "pdf"
            | "txt"
            | "log"
            | "md5"
            | "sha1"
            | "sha256"
            | "sha512"
            | "sfv"
            | "nfo"
            | "accurip"
            | "m3u"
            | "m3u8"
            | "pls"
            | "xspf"
            | "dbpl"
            | "ini"
            | "db"
            | "json"
            | "xml"
            | "html"
            | "htm"
            | "md"
            | "rtf"
            | "doc"
            | "docx"
            | "lrc"
            | "srt"
            | "ass"
            | "vtt"
            | "torrent"
            | "par2"
            | "url"
            | "desktop"
            | "exe"
            | "dll"
            | "sh"
            | "py"
    )
}

fn discover_files(
    root: &Root,
    previous: Option<&RootIndex>,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<(PathBuf, RootIdentity, Vec<(PathBuf, FileStamp)>)> {
    check_cancelled(cancelled)?;
    let canonical_root = root.path.canonicalize()?;
    let identity = RootIdentity::read(&canonical_root)?;
    if previous.is_some_and(|previous| previous.exposes_underlying_dir(identity)) {
        return Err(io::Error::other("library volume is not mounted"));
    }
    let mut pending = vec![canonical_root.clone()];
    let mut visited = HashSet::new();
    let mut files = Vec::new();
    while let Some(path) = pending.pop() {
        check_cancelled(cancelled)?;
        let info = fs::symlink_metadata(&path)?;
        let resolved = if info.is_symlink() {
            if !root.follow_links {
                continue;
            }
            let Ok(target) = path.canonicalize() else {
                continue;
            };
            if !target.starts_with(&canonical_root) {
                continue;
            }
            target
        } else {
            path
        };
        let meta = fs::metadata(&resolved)?;
        if !visited.insert((meta.dev(), meta.ino())) {
            continue;
        }
        if meta.is_dir() {
            let mut children = Vec::new();
            for entry in fs::read_dir(&resolved)? {
                check_cancelled(cancelled)?;
                children.push(entry?.path());
            }
            children.sort_unstable();
            pending.extend(children.into_iter().rev());
        } else if meta.is_file() && !is_ignored_non_audio(&resolved) {
            files.push((resolved, FileStamp::from_metadata(&meta)));
        }
    }
    Ok((canonical_root, identity, files))
}

fn scan(
    root: &Root,
    previous: Option<&RootIndex>,
    probe: &FormatProbe<'_>,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<RootIndex> {
    check_cancelled(cancelled)?;
    let canonical_root = root.path.canonicalize()?;
    let identity = RootIdentity::read(&canonical_root)?;
    if previous.is_some_and(|previous| previous.exposes_underlying_dir(identity)) {
        return Err(io::Error::other("library volume is not mounted"));
    }
    let mut pending = vec![canonical_root.clone()];
    let mut visited = HashSet::new();
    let mut records = Vec::new();
    while let Some(path) = pending.pop() {
        check_cancelled(cancelled)?;
        let info = fs::symlink_metadata(&path)?;
        let resolved = if info.is_symlink() {
            if !root.follow_links {
                continue;
            }
            let Ok(target) = path.canonicalize() else {
                continue;
            };
            if !target.starts_with(&canonical_root) {
                continue;
            }
            target
        } else {
            path
        };
        let meta = fs::metadata(&resolved)?;
        if !visited.insert((meta.dev(), meta.ino())) {
            continue;
        }
        if meta.is_dir() {
            let mut children = Vec::new();
            for entry in fs::read_dir(&resolved)? {
                check_cancelled(cancelled)?;
                children.push(entry?.path());
            }
            children.sort_unstable();
            // Traverse aliases in a stable order before deduplicating by inode.
            pending.extend(children.into_iter().rev());
        } else if meta.is_file() {
            // Unsupported files are not fatal to an index. Root and traversal I/O errors are.
            check_cancelled(cancelled)?;
            if let Ok(tracks) = probe(&resolved) {
                records.extend(
                    tracks
                        .into_iter()
                        .map(|track| File::with_format(resolved.clone(), track)),
                );
            }
        }
    }
    sort_records(&mut records);
    check_cancelled(cancelled)?;
    let after = root.path.canonicalize()?;
    if canonical_root != after || identity != RootIdentity::read(&after)? {
        return Err(io::Error::other("library root changed during the scan"));
    }
    Ok(RootIndex::Tracked {
        identity,
        files: records,
    })
}

/// File events are edge-triggered: while a rescan is queued, repeats are coalesced.
pub fn watch(
    roots: &[Root],
) -> notify::Result<(notify::RecommendedWatcher, std::sync::mpsc::Receiver<()>)> {
    use notify::{RecursiveMode, Watcher};
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if event.map_or(true, |e| !e.kind.is_access()) {
            let _ = sender.try_send(());
        }
    })?;
    for root in roots {
        if root.path.is_dir() {
            watcher.watch(&root.path, RecursiveMode::Recursive)?;
        }
    }
    Ok((watcher, receiver))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> io::Result<Self> {
            let root =
                std::env::temp_dir().join(format!("ddb-library-{name}-{}", std::process::id()));
            fs::create_dir(&root)?;
            Ok(Self(root))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn probe(path: &Path) -> io::Result<Vec<Track>> {
        Ok(vec![Track {
            key: TrackKey {
                uri: path.display().to_string(),
                stream: None,
                range: TrackRange::default(),
            },
            sample_rate: Some(44_100),
            tags: BTreeMap::from([("artist".into(), vec!["A".into(), "B".into(), "A".into()])]),
            cue: None,
        }])
    }

    #[test]
    fn smart_rows_track_index_revisions_and_do_not_infer_format_from_names() -> io::Result<()> {
        let scratch = Scratch::new("smart")?;
        let media = scratch.0.join("media");
        fs::create_dir(&media)?;
        let first = media.join("a.flac");
        let second = media.join("z.flac");
        let unconfirmed = media.join("unconfirmed.dsf");
        fs::write(&second, "Jazz")?;
        fs::write(&first, "JAZZ")?;
        fs::write(&unconfirmed, "unconfirmed")?;
        let roots = [Root {
            path: media,
            follow_links: false,
        }];
        let scan_with_facts = |path: &Path| -> io::Result<Vec<ProbedTrack>> {
            let metadata = fs::read_to_string(path)?;
            let mut track = probe(path)?.remove(0);
            let source_format = if metadata == "unconfirmed" {
                track.sample_rate = None;
                None
            } else {
                Some(Format {
                    rate: 2_822_400,
                    channels: 2,
                    channel_mask: 0,
                    encoding: Encoding::DsdMsb,
                })
            };
            track
                .tags
                .insert("genre".into(), vec!["Blues".into(), metadata]);
            Ok(vec![ProbedTrack {
                track,
                source_format,
            }])
        };
        let matches = |facts: SmartFacts<'_>| {
            facts
                .source_format
                .is_some_and(|format| format.encoding == Encoding::DsdMsb)
                && facts.tags["genre"]
                    .iter()
                    .any(|tag| tag.eq_ignore_ascii_case("Jazz"))
        };
        let mut lib = Library::default();
        assert_eq!(lib.revision(), 0);
        lib.refresh_with_formats(&roots, &scan_with_facts);
        let initial = lib.smart_entries(1, matches);
        assert_eq!(initial.revision, 1);
        assert!(initial.truncated);
        assert_eq!(initial.tracks[0].key.uri, first.to_str().unwrap());
        let unknown = lib.smart_entries(10, |facts| {
            facts.source_format.is_none()
                && facts.sample_rate.is_none()
                && !facts.tags.contains_key("rating")
        });
        assert_eq!(unknown.tracks.len(), 1);
        assert_eq!(unknown.tracks[0].key.uri, unconfirmed.to_str().unwrap());
        assert!(lib.smart_entries(0, matches).truncated);
        lib.refresh_with_formats(&roots, &scan_with_facts);
        assert_eq!(lib.smart_entries(1, matches), initial);

        let cache = scratch.0.join("index.json");
        lib.save(&cache)?;
        let reloaded = Library::load(&cache)?;
        let cached = reloaded.smart_entries(10, matches);
        assert_eq!(cached.tracks.len(), 2);
        assert_eq!(cached.revision, 0);
        assert_eq!(lib, reloaded);

        fs::write(&first, "Rock")?;
        lib.refresh_with_formats(&roots, &scan_with_facts);
        let edited = lib.smart_entries(10, matches);
        assert_eq!(edited.revision, 2);
        assert_eq!(edited.tracks.len(), 1);
        assert_eq!(edited.tracks[0].key.uri, second.to_str().unwrap());
        assert!(!edited.truncated);
        assert_eq!(initial.tracks[0].tags["genre"], ["Blues", "JAZZ"]);

        fs::remove_file(&second)?;
        lib.refresh_with_formats(&roots, &scan_with_facts);
        let removed = lib.smart_entries(10, matches);
        assert_eq!(removed.revision, 3);
        assert!(removed.tracks.is_empty());
        assert_eq!(edited.tracks.len(), 1);
        lib.retain_roots(&[]);
        assert_eq!(lib.revision(), 4);
        assert!(lib.smart_entries(10, |_| true).tracks.is_empty());
        Ok(())
    }

    #[test]
    fn cycle_and_missing_mount_preserve_index_and_multivalue_membership() -> io::Result<()> {
        let scratch = Scratch::new("missing")?;
        let media = scratch.0.join("media");
        fs::create_dir(&media)?;
        fs::write(media.join("song.flac"), [])?;
        std::os::unix::fs::symlink(&media, media.join("cycle"))?;
        let input = Root {
            path: media.clone(),
            follow_links: true,
        };
        let mut lib = Library::default();
        lib.refresh(std::slice::from_ref(&input), &probe);
        let matches = lib.query(Group::Artist, "media");
        assert_eq!(
            matches.groups(0, 10).collect::<Vec<_>>(),
            vec![
                (&GroupKey::Name("A".into()), 1),
                (&GroupKey::Name("B".into()), 1)
            ]
        );
        assert_eq!(
            matches
                .selection([&GroupKey::Name("A".into()), &GroupKey::Name("B".into())])
                .len(),
            1
        );
        let index = scratch.0.join("index.json");
        lib.save(&index)?;
        fs::rename(&media, scratch.0.join("offline"))?;
        let mut lib = Library::load(&index)?;
        lib.refresh(&[input], &probe);
        assert!(lib.offline.contains(&media));
        assert_eq!(
            lib.query(Group::Artist, "")
                .selection([&GroupKey::Name("A".into())])
                .len(),
            1
        );
        Ok(())
    }

    #[test]
    fn built_in_artist_tree_uses_album_artist_disc_and_exact_filtered_track() -> io::Result<()> {
        let scratch = Scratch::new("artist-tree")?;
        let source = Root {
            path: scratch.0.clone(),
            follow_links: false,
        };
        // Index order is not track order. Distinct guests on a compilation
        // still belong to the album artist; equal album names do not merge.
        let fixtures = [
            ("first.flac", "Guest", "Aster", "1", "10/12", "Ten"),
            ("second.flac", "Other Guest", "ASTER", "1", "2/12", "Two"),
            ("third.flac", "Guest", "Aster", "2", "1", "Disc Two"),
            ("fourth.flac", "Birch", "", "1", "1", "Birch"),
        ];
        for (file, ..) in fixtures {
            fs::write(source.path.join(file), [])?;
        }
        let mut library = Library::default();
        library.refresh(&[source], &|path| {
            let (_, artist, album_artist, disc, track, title) = fixtures
                .into_iter()
                .find(|(file, ..)| path.file_name().is_some_and(|name| name == *file))
                .unwrap();
            let mut rows = probe(path)?;
            rows[0].tags = [
                ("artist", artist),
                ("ALBUMARTIST", album_artist),
                ("album", "Shared"),
                ("disc", disc),
                ("track", track),
                ("title", title),
            ]
            .into_iter()
            .map(|(name, text)| (name.into(), vec![text.into()]))
            .collect();
            Ok(rows)
        });

        let query = library.query_preset(TreePreset::Artists, "");
        let aster = Some("Aster".into());
        let birch = Some("Birch".into());
        assert_eq!(query.revision(), library.revision());
        assert_eq!(
            query.categories(0, 10).collect::<Vec<_>>(),
            [(&aster, 3), (&birch, 1)]
        );
        assert_eq!(query.categories(1, 1).collect::<Vec<_>>(), [(&birch, 1)]);
        let albums = query.albums(&aster, 0, 10).collect::<Vec<_>>();
        assert_eq!(albums.len(), 2);
        let (disc_one, count) = albums[0];
        assert_eq!(count, 2);
        assert_eq!(disc_one.disc.as_deref(), Some("1"));
        assert_eq!(albums[1].0.disc.as_deref(), Some("2"));
        let rows = query.tracks(&aster, disc_one, 0, 10).collect::<Vec<_>>();
        assert_eq!(rows[0].tags["title"], ["Two"]);
        assert_eq!(rows[1].tags["title"], ["Ten"]);
        let selected = PresetKey::Track {
            category: aster.clone(),
            album: disc_one.clone(),
            track: rows[1].key.clone(),
        };
        assert_eq!(query.selection(&selected), [Arc::clone(rows[1])]);
        assert!(query
            .selection(&PresetKey::Track {
                category: birch,
                album: disc_one.clone(),
                track: rows[1].key.clone(),
            })
            .is_empty());

        let filtered = library.query_preset(TreePreset::Artists, "other guest");
        // The display spelling comes from the surviving track's actual tags.
        // The key remains case-insensitive: selecting with "Aster" still works.
        assert_eq!(
            filtered.categories(0, 10).collect::<Vec<_>>(),
            [(&Some("ASTER".to_owned()), 1)]
        );
        assert!(filtered.selection(&selected).is_empty());
        assert_eq!(
            filtered.selection(&PresetKey::Category(aster))[0].tags["title"],
            ["Two"]
        );
        Ok(())
    }

    #[test]
    fn built_in_genre_tree_joins_genre_tags_and_keeps_missing_identity() -> io::Result<()> {
        let scratch = Scratch::new("genre-tree")?;
        let source = Root {
            path: scratch.0.clone(),
            follow_links: false,
        };
        for file in [
            "joint.flac",
            "mixed-case.flac",
            "literal.flac",
            "missing.flac",
        ] {
            fs::write(source.path.join(file), [])?;
        }
        let mut library = Library::default();
        library.refresh(&[source], &|path| {
            let mut rows = probe(path)?;
            let values: &[&str] = match path.file_name().and_then(|name| name.to_str()) {
                Some("joint.flac") => &["Jazz", "Fusion"],
                Some("mixed-case.flac") => &["JAZZ", "FUSION"],
                Some("literal.flac") => &["<?>"],
                _ => &[],
            };
            if !values.is_empty() {
                rows[0]
                    .tags
                    .insert("Genre".into(), values.iter().map(|v| (*v).into()).collect());
            }
            Ok(rows)
        });

        let query = library.query_preset(TreePreset::Genres, "");
        let keys = query.categories(0, 10).collect::<Vec<_>>();
        assert_eq!(keys.len(), 3);
        assert_eq!(keys[0], (&None, 1));
        assert_eq!(keys[1], (&Some("<?>".into()), 1));
        assert_eq!(keys[2], (&Some("Jazz, Fusion".into()), 2));
        assert!(query
            .selection(&PresetKey::Category(Some("Jazz".into())))
            .is_empty());
        assert_eq!(
            query
                .selection(&PresetKey::Category(Some("jazz, fusion".into())))
                .len(),
            2,
        );
        assert!(query.selection(&PresetKey::Category(None))[0]
            .key
            .uri
            .ends_with("missing.flac"));
        assert!(query.selection(&PresetKey::Category(Some("<?>".into())))[0]
            .key
            .uri
            .ends_with("literal.flac"));
        Ok(())
    }

    #[test]
    fn album_artist_is_part_of_the_key_and_selection_uses_the_filtered_query() -> io::Result<()> {
        let scratch = Scratch::new("album-identities")?;
        let root = Root {
            path: scratch.0.clone(),
            follow_links: false,
        };
        let fixtures = [
            ("aster-one.flac", "Aster", "", "Shared Skies", "Tuning"),
            ("aster-two.flac", "Guest", "Aster", "Shared Skies", "Duet"),
            ("birch-one.flac", "Birch", "", "Shared Skies", "Current"),
            ("birch-two.flac", "Birch", "", "Shared Skies", "Still"),
            ("ambiguous-one.flac", "X – Y", "", "Z", "One"),
            ("ambiguous-two.flac", "X", "", "Y – Z", "Two"),
        ];
        for (file, ..) in fixtures {
            fs::write(root.path.join(file), [])?;
        }
        let mut library = Library::default();
        library.refresh(&[root], &|path| {
            let (_, artist, album_artist, album, title) = fixtures
                .into_iter()
                .find(|(file, ..)| path.file_name().is_some_and(|name| name == *file))
                .unwrap();
            let mut track = Track {
                key: TrackKey {
                    uri: path.to_string_lossy().into_owned(),
                    stream: None,
                    range: TrackRange::default(),
                },
                tags: TagMap::new(),
                sample_rate: None,
                cue: None,
            };
            for (name, value) in [
                ("artist", artist),
                ("album artist", album_artist),
                ("album", album),
                ("title", title),
            ] {
                track.tags.insert(name.into(), vec![value.into()]);
            }
            Ok(vec![track])
        });

        let all = library.query(Group::Album, "");
        assert_eq!(all.groups(0, 10).count(), 4);
        let album = |artist| {
            GroupKey::Album(AlbumKey {
                artist: Some(String::from(artist)),
                title: Some("Shared Skies".into()),
            })
        };
        assert_eq!(all.selection([&album("Aster")]).len(), 2);
        assert_eq!(all.selection([&album("Birch")]).len(), 2);
        let filtered = library.query(Group::Album, "birch current");
        let birch = album("Birch");
        assert_eq!(filtered.groups(0, 10).collect::<Vec<_>>(), [(&birch, 1)]);
        assert!(filtered.selection([&album("Aster")]).is_empty());
        assert_eq!(filtered.selection([&birch])[0].tags["title"], ["Current"]);
        assert_eq!(filtered.selection([&birch]).len(), 1);
        Ok(())
    }

    #[test]
    fn empty_replacement_preserves_cache_until_the_root_returns() -> io::Result<()> {
        let scratch = Scratch::new("replacement")?;
        let media = scratch.0.join("media");
        let away = scratch.0.join("away");
        let second = scratch.0.join("second");
        fs::create_dir(&media)?;
        fs::create_dir(&second)?;
        fs::write(media.join("old.flac"), [])?;
        let inputs = [media.clone(), second.clone()].map(|path| Root {
            path,
            follow_links: false,
        });
        let index = scratch.0.join("index.json");
        let mut lib = Library::default();
        lib.refresh(&inputs, &probe);
        lib.save(&index)?;
        fs::rename(&media, &away)?;
        fs::create_dir(&media)?;
        fs::write(second.join("new.flac"), [])?;

        let mut lib = Library::load(&index)?;
        lib.refresh(&inputs, &probe);
        assert_eq!(lib.offline, BTreeSet::from([media.clone()]));
        assert_eq!(
            lib.query(Group::Artist, "old.flac")
                .selection([&GroupKey::Name("A".into())])
                .len(),
            1
        );
        assert_eq!(
            lib.query(Group::Artist, "new.flac")
                .selection([&GroupKey::Name("A".into())])
                .len(),
            1
        );

        fs::remove_dir(&media)?;
        fs::rename(&away, &media)?;
        lib.refresh(&inputs, &probe);
        assert!(lib.offline.is_empty());
        fs::remove_file(media.join("old.flac"))?;
        lib.refresh(&inputs, &probe);
        assert!(lib.offline.is_empty());
        assert!(lib
            .query(Group::Artist, "old.flac")
            .selection([&GroupKey::Name("A".into())])
            .is_empty());
        Ok(())
    }

    #[test]
    fn obsolete_cache_survives_empty_mount_directory_and_migrates() -> io::Result<()> {
        let scratch = Scratch::new("legacy")?;
        let media = scratch.0.join("media");
        fs::create_dir(&media)?;
        let old_path = media.join("old.flac");
        let cached = File::new(old_path.clone(), probe(&old_path)?.remove(0));
        let index = scratch.0.join("index.json");
        fs::write(
            &index,
            serde_json::to_vec(&BTreeMap::from([(&media, vec![cached])]))?,
        )?;
        let mut lib = Library::load(&index)?;
        let inputs = [Root {
            path: media.clone(),
            follow_links: false,
        }];
        lib.refresh(&inputs, &probe);
        assert!(lib.offline.contains(&media));
        assert_eq!(
            lib.query(Group::Artist, "")
                .selection([&GroupKey::Name("A".into())])
                .len(),
            1
        );

        fs::write(old_path, [])?;
        lib.refresh(&inputs, &probe);
        assert!(lib.offline.is_empty());
        assert!(matches!(lib.files[&media], RootIndex::Tracked { .. }));
        lib.save(&index)?;
        assert_eq!(Library::load(&index)?, lib);
        Ok(())
    }

    #[test]
    fn mountpoint_cache_cannot_be_replaced_by_underlying_files() -> io::Result<()> {
        let old = PathBuf::from("old.flac");
        let new = PathBuf::from("new.flac");
        let file = |path: &Path| -> io::Result<File> {
            Ok(File::new(path.to_path_buf(), probe(path)?.remove(0)))
        };
        let previous = RootIndex::Tracked {
            identity: RootIdentity {
                device: 2,
                inode: 2,
                mountpoint: true,
            },
            files: vec![file(&old)?],
        };
        let candidate = |device, mountpoint| -> io::Result<RootIndex> {
            Ok(RootIndex::Tracked {
                identity: RootIdentity {
                    device,
                    inode: 3,
                    mountpoint,
                },
                files: vec![file(&new)?],
            })
        };
        assert!(!previous.can_publish(&candidate(1, false)?));
        assert!(previous.can_publish(&candidate(3, true)?));
        Ok(())
    }

    #[test]
    fn cue_tracks_shadow_matching_whole_files_and_sort_by_track_number() -> io::Result<()> {
        let scratch = Scratch::new("cue-shadow")?;
        let media = scratch.0.join("album");
        fs::create_dir(&media)?;
        let track1 = media.join("01.flac");
        let track2 = media.join("02.flac");
        let bonus = media.join("03.flac");
        let sheet = media.join("album.cue");
        for file in [&track1, &track2, &bonus, &sheet] {
            fs::write(file, [])?;
        }
        let make_track = |uri: &Path, end: Option<u64>, title: &str, cue: Option<CueRef>| Track {
            key: TrackKey {
                uri: uri.to_string_lossy().into_owned(),
                stream: None,
                range: TrackRange { start: 0, end },
            },
            sample_rate: Some(44_100),
            tags: BTreeMap::from([
                ("artist".into(), vec!["Artist".into()]),
                ("album".into(), vec!["Album".into()]),
                ("title".into(), vec![title.into()]),
            ]),
            cue,
        };
        let sheet_uri = sheet.to_string_lossy().into_owned();
        let raw_files = vec![
            File::new(track1.clone(), make_track(&track1, None, "Raw 1", None)),
            File::new(track2.clone(), make_track(&track2, None, "Raw 2", None)),
            File::new(bonus.clone(), make_track(&bonus, None, "Bonus", None)),
            // Track 2 is shorter than track 1, so sorting by `end` would invert them.
            File::new(
                sheet.clone(),
                make_track(
                    &track2,
                    Some(100),
                    "Cue 2",
                    Some(CueRef {
                        sheet_uri: sheet_uri.clone(),
                        number: 2,
                        embedded: false,
                    }),
                ),
            ),
            File::new(
                sheet.clone(),
                make_track(
                    &track1,
                    Some(200),
                    "Cue 1",
                    Some(CueRef {
                        sheet_uri,
                        number: 1,
                        embedded: false,
                    }),
                ),
            ),
        ];
        // Simulate an older on-disk library.json where CUE entries were sorted by `end`.
        let index = scratch.0.join("library.json");
        fs::write(
            &index,
            serde_json::to_vec(&BTreeMap::from([(&media, raw_files)]))?,
        )?;
        let lib = Library::load(&index)?;
        let album = GroupKey::Album(AlbumKey {
            artist: Some("Artist".into()),
            title: Some("Album".into()),
        });
        let query = lib.query(Group::Album, "");
        let titles: Vec<_> = query
            .group_tracks(&album)
            .iter()
            .map(|t| t.tags["title"][0].as_str())
            .collect();
        // `03.flac` sorts before `album.cue` by source path; within `album.cue`,
        // tracks follow `cue.number` rather than `end`.
        assert_eq!(titles, ["Bonus", "Cue 1", "Cue 2"]);
        assert_eq!(lib.track_keys().count(), 3);
        assert_eq!(lib.smart_entries(10, |_| true).tracks.len(), 3);
        assert_eq!(lib.ranked_smart_entries(10, |_| Some(1)).tracks.len(), 3);
        Ok(())
    }
}
