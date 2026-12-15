//! Scanning and querying a local media index independent of GTK.
#![forbid(unsafe_code)]

use ddb_plugin_api::{CueRef, TagMap, Track, TrackKey, TrackRange};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};

const MAX_INDEX_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Root {
    pub path: PathBuf,
    pub follow_links: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Library {
    files: BTreeMap<PathBuf, Vec<File>>,
    pub offline: BTreeSet<PathBuf>,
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
        }
    }

    fn track(&self) -> Track {
        Track {
            key: TrackKey {
                uri: self.uri.clone(),
                stream: self.stream,
                range: TrackRange {
                    start: self.start,
                    end: self.end,
                },
            },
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

type Probe<'a> = dyn Fn(&Path) -> io::Result<Vec<Track>> + 'a;

impl Library {
    /// Each successful root scan publishes as a unit. An unavailable root retains its last index.
    pub fn refresh(&mut self, roots: &[Root], probe: &Probe<'_>) {
        self.files
            .retain(|path, _| roots.iter().any(|root| path == &root.path));
        self.offline.clear();
        for root in roots {
            let result = scan(root, probe);
            match result {
                Ok(records) => {
                    self.files.insert(root.path.clone(), records);
                }
                Err(_) => {
                    self.offline.insert(root.path.clone());
                }
            }
        }
    }

    pub fn query(&self, group: Group, words: &str) -> Query {
        let mut seen = HashSet::new();
        let mut entries = BTreeMap::<String, Vec<Arc<Track>>>::new();
        let words = words.to_lowercase();
        let terms: Vec<_> = words.split_whitespace().collect();
        for files in self.files.values() {
            for file in files {
                let track = file.track();
                if !seen.insert(track.key.clone()) {
                    continue;
                }
                let searchable = format!(
                    "{} {}",
                    file.path.to_string_lossy(),
                    file.tags
                        .values()
                        .flatten()
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .join(" ")
                )
                .to_lowercase();
                if !terms.iter().all(|term| searchable.contains(term)) {
                    continue;
                }
                let track = Arc::new(track);
                let labels = match group {
                    Group::Folder => vec![file
                        .path
                        .parent()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default()],
                    Group::Artist => tags(&file.tags, "artist"),
                    Group::Genre => tags(&file.tags, "genre"),
                    Group::Album => tags(&file.tags, "album"),
                };
                for label in labels {
                    entries.entry(label).or_default().push(track.clone());
                }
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
        let files = serde_json::from_slice(&bytes)?;
        Ok(Self {
            files,
            ..Self::default()
        })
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

pub struct Query {
    entries: BTreeMap<String, Vec<Arc<Track>>>,
}

impl Query {
    pub fn groups(&self, offset: usize, limit: usize) -> impl Iterator<Item = (&str, usize)> {
        self.entries
            .iter()
            .skip(offset)
            .take(limit)
            .map(|(group, rows)| (group.as_str(), rows.len()))
    }

    pub fn selection<'a>(&self, groups: impl IntoIterator<Item = &'a str>) -> Vec<Arc<Track>> {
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

fn scan(root: &Root, probe: &Probe<'_>) -> io::Result<Vec<File>> {
    let canonical_root = root.path.canonicalize()?;
    if !canonical_root.is_dir() {
        return Err(io::Error::other("library root is not a directory"));
    }
    let mut pending = vec![canonical_root.clone()];
    let mut visited = HashSet::new();
    let mut records = Vec::new();
    while let Some(path) = pending.pop() {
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
            for entry in fs::read_dir(&resolved)? {
                pending.push(entry?.path());
            }
        } else if meta.is_file() {
            // Unsupported files are not fatal to an index. Root and traversal I/O errors are.
            if let Ok(tracks) = probe(&resolved) {
                records.extend(
                    tracks
                        .into_iter()
                        .map(|track| File::new(resolved.clone(), track)),
                );
            }
        }
    }
    records.sort_by(|a, b| (&a.path, a.start, a.stream).cmp(&(&b.path, b.start, b.stream)));
    Ok(records)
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

    #[test]
    fn cycle_and_missing_mount_preserve_index_and_multivalue_membership() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("ddb-library-{}", std::process::id()));
        fs::create_dir(&root)?;
        let media = root.join("media");
        fs::create_dir(&media)?;
        fs::write(media.join("song.flac"), [])?;
        std::os::unix::fs::symlink(&media, media.join("cycle"))?;
        let input = Root {
            path: media.clone(),
            follow_links: true,
        };
        let mut lib = Library::default();
        let probe = |path: &Path| {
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
        };
        lib.refresh(std::slice::from_ref(&input), &probe);
        let matches = lib.query(Group::Artist, "media");
        assert_eq!(
            matches.groups(0, 10).collect::<Vec<_>>(),
            vec![("A", 1), ("B", 1)]
        );
        assert_eq!(matches.selection(["A", "B"]).len(), 1);
        let index = root.join("index.json");
        lib.save(&index)?;
        fs::rename(&media, root.join("offline"))?;
        let mut lib = Library::load(&index)?;
        lib.refresh(&[input], &probe);
        assert!(lib.offline.contains(&media));
        assert_eq!(lib.query(Group::Artist, "").selection(["A"]).len(), 1);
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
