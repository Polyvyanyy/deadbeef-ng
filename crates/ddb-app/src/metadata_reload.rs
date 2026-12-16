//! Read whole local FLAC and DSF metadata for exact rows or fresh playlist imports.
use ddb_core::{Control, CueSourceStamp, Player, MAX_EXPLICIT_PLAYLIST_MARKS};
use ddb_gtk4::files::TrackMetadataReloadTarget;
use ddb_plugin_api::{EntryId, TagMap, Track};
use ddb_vfs::GuardedLocalDirectory;
use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    os::unix::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

const MAX_READ_BYTES_PER_SOURCE: usize = 16 * 1024 * 1024;
const MAX_BATCH_TAG_BYTES: usize = 16 * 1024 * 1024;
const MAX_FLAC_HEADER_BLOCKS: usize = 4096;
const MAX_IMPORT_ROWS: usize = 65_536;
const MAX_IMPORT_SOURCES: usize = 4_096;
const MAX_IMPORT_READ_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy)]
enum NativeFormat {
    Flac,
    Dsf,
}

impl NativeFormat {
    fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?;
        if ext.eq_ignore_ascii_case("flac") {
            Some(Self::Flac)
        } else if ext.eq_ignore_ascii_case("dsf") {
            Some(Self::Dsf)
        } else {
            None
        }
    }

    fn magic(self) -> &'static [u8; 4] {
        match self {
            Self::Flac => b"fLaC",
            Self::Dsf => b"DSD ",
        }
    }
}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "Reload Metadata needs whole local FLAC or DSF files, not streams or subtracks",
    )
}

fn changed() -> io::Error {
    io::Error::other("The playlist or local source changed; select the tracks and reload again")
}

struct Row {
    entry: EntryId,
    track: Arc<Track>,
    path: PathBuf,
    format: NativeFormat,
}

fn source_candidate(track: &Track) -> io::Result<(PathBuf, NativeFormat)> {
    if track.cue.is_some() || track.key.stream.is_some() || track.key.range != Default::default() {
        return Err(unsupported());
    }
    let path = ddb_vfs::local_path(&track.key.uri).map_err(|_| unsupported())?;
    let route = path.as_os_str().as_bytes();
    if !path.is_absolute() || route.ends_with(b"/") || route.ends_with(b"/.") {
        return Err(unsupported());
    }
    let format = NativeFormat::from_path(&path).ok_or_else(unsupported)?;
    Ok((path, format))
}

fn source_path(track: &Track) -> io::Result<(PathBuf, NativeFormat)> {
    let (path, format) = source_candidate(track)?;
    if path.components().any(|part| part == Component::ParentDir) {
        return Err(unsupported());
    }
    Ok((path, format))
}

fn rows(player: &Player, target: &TrackMetadataReloadTarget) -> io::Result<Vec<Row>> {
    if target.tracks.is_empty() || target.tracks.len() > MAX_EXPLICIT_PLAYLIST_MARKS {
        return Err(io::Error::other(format!(
            "Mark 1–{MAX_EXPLICIT_PLAYLIST_MARKS} whole local FLAC or DSF tracks"
        )));
    }
    let snapshot = player.snapshot();
    if snapshot.active != Some(target.tab) || player.smart_definition(target.tab).is_some() {
        return Err(changed());
    }
    let tab = snapshot
        .tabs
        .iter()
        .find(|tab| tab.id == target.tab && tab.revision == target.revision)
        .ok_or_else(changed)?;
    let mut requested: HashMap<_, _> = target
        .tracks
        .iter()
        .enumerate()
        .map(|(position, row)| (row.entry, (position, &row.key)))
        .collect();
    if requested.len() != target.tracks.len()
        || tab
            .selected
            .iter()
            .filter(|id| requested.contains_key(*id))
            .count()
            != requested.len()
    {
        return Err(changed());
    }
    let mut resolved: Vec<Option<Row>> = (0..requested.len()).map(|_| None).collect();
    for row in tab.entries.iter() {
        if let Some((position, key)) = requested.remove(&row.id) {
            if &row.track.key != key {
                return Err(changed());
            }
            let (path, format) = source_path(&row.track)?;
            resolved[position] = Some(Row {
                entry: row.id,
                track: row.track.clone(),
                path,
                format,
            });
            if requested.is_empty() {
                break;
            }
        }
    }
    resolved
        .into_iter()
        .map(|row| row.ok_or_else(changed))
        .collect()
}

struct Source {
    parent_id: (u64, u64),
    handle: File,
    stamp: CueSourceStamp,
    facts: SourceFacts,
}

struct SourceFacts {
    tags: TagMap,
    source_rate: u32,
    duration_millis: u64,
}

fn parent(path: &Path) -> io::Result<GuardedLocalDirectory> {
    GuardedLocalDirectory::open_absolute(path.parent().ok_or_else(unsupported)?)
}

impl Source {
    fn read(path: &Path, format: NativeFormat) -> io::Result<Self> {
        let mut remaining = MAX_READ_BYTES_PER_SOURCE;
        Self::read_with_budget(path, format, &mut remaining)
    }

    fn read_with_budget(
        path: &Path,
        format: NativeFormat,
        total_bytes: &mut usize,
    ) -> io::Result<Self> {
        let directory = parent(path)?;
        let mut handle = directory.open_regular(path.file_name().ok_or_else(unsupported)?)?;
        let file = handle.metadata()?;
        let stamp = CueSourceStamp::from_open_metadata(&file)?;
        let allowance = (*total_bytes).min(MAX_READ_BYTES_PER_SOURCE);
        let mut reader = ReadBudget {
            handle: &mut handle,
            remaining: allowance,
        };
        let disk = (|| -> io::Result<ddb_tags::Metadata> {
            let mut magic = [0; 4];
            reader.read_exact(&mut magic)?;
            if &magic != format.magic() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "The file is not native FLAC or DSF as named",
                ));
            }
            if matches!(format, NativeFormat::Flac) {
                confirm_flac_comments(&mut reader, file.len())?;
            }
            reader.rewind()?;
            ddb_tags::read(&mut reader, &ddb_tags::Options::default())
        })();
        // Count failed reads too, not only metadata that was successfully used.
        *total_bytes -= allowance - reader.remaining;
        let disk = disk?;
        let source_rate = disk
            .sample_rate
            .filter(|rate| *rate > 0 && disk.channels.is_some_and(|channels| channels > 0))
            .ok_or_else(|| io::Error::other("The file has no valid audio properties"))?;
        let source = Self {
            parent_id: directory.identity()?,
            handle,
            stamp,
            facts: SourceFacts {
                tags: disk.tags,
                source_rate,
                duration_millis: disk.duration_millis,
            },
        };
        source.recheck(path)?;
        Ok(source)
    }

    fn recheck(&self, path: &Path) -> io::Result<()> {
        if CueSourceStamp::from_open_metadata(&self.handle.metadata()?)? != self.stamp {
            return Err(changed());
        }
        let directory = parent(path)?;
        if directory.identity()? != self.parent_id {
            return Err(changed());
        }
        let named = directory.open_regular(path.file_name().ok_or_else(unsupported)?)?;
        if CueSourceStamp::from_open_metadata(&named.metadata()?)? != self.stamp {
            return Err(changed());
        }
        Ok(())
    }
}

struct ReadBudget<'a> {
    handle: &'a mut File,
    remaining: usize,
}
impl Read for ReadBudget<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let len = self.remaining.min(out.len());
        if len == 0 {
            return Err(io::Error::other("Metadata exceeds the per-file read limit"));
        }
        let read = self.handle.read(&mut out[..len])?;
        self.remaining -= read;
        Ok(read)
    }
}
impl Seek for ReadBudget<'_> {
    fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
        self.handle.seek(target)
    }
}

fn malformed_flac() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Malformed FLAC metadata; cached tags were not changed",
    )
}

fn comment_length(bytes: &mut &[u8]) -> io::Result<usize> {
    let mut length = [0; 4];
    bytes
        .read_exact(&mut length)
        .map_err(|_| malformed_flac())?;
    Ok(u32::from_le_bytes(length) as usize)
}

fn comment_text<'a>(bytes: &mut &'a [u8]) -> io::Result<&'a str> {
    let len = comment_length(bytes)?;
    if len > bytes.len() {
        return Err(malformed_flac());
    }
    let current = *bytes;
    let (text, rest) = current.split_at(len);
    *bytes = rest;
    std::str::from_utf8(text).map_err(|_| malformed_flac())
}

fn validate_comments(mut bytes: &[u8]) -> io::Result<()> {
    // The common tag reader is deliberately tolerant for imports. Reload
    // replaces cached fields, so its silently discarded text is not safely
    // distinguishable from a deliberate removal without this check.
    comment_text(&mut bytes)?;
    let count = comment_length(&mut bytes)?;
    if count > bytes.len() / 4 {
        return Err(malformed_flac());
    }
    for _ in 0..count {
        let (key, _) = comment_text(&mut bytes)?
            .split_once('=')
            .ok_or_else(malformed_flac)?;
        if key.is_empty() || !key.bytes().all(|b| (b' '..=b'}').contains(&b)) {
            return Err(malformed_flac());
        }
    }
    if !bytes.is_empty() {
        return Err(malformed_flac());
    }
    Ok(())
}

/// Validate just the metadata chain and the single comment block; decoding
/// and normalizing its fields is still the responsibility of ddb-tags.
fn confirm_flac_comments(reader: &mut ReadBudget<'_>, file_len: u64) -> io::Result<()> {
    let mut seen_comments = false;
    for index in 0..MAX_FLAC_HEADER_BLOCKS {
        let mut header = [0; 4];
        reader.read_exact(&mut header)?;
        let kind = header[0] & 0x7f;
        let len = u32::from_be_bytes([0, header[1], header[2], header[3]]);
        if kind == 127 || (index == 0 && (kind != 0 || len != 34)) || (index > 0 && kind == 0) {
            return Err(malformed_flac());
        }
        let end = reader
            .stream_position()?
            .checked_add(u64::from(len))
            .filter(|end| *end <= file_len)
            .ok_or_else(malformed_flac)?;
        if kind == 4 {
            if seen_comments || len as usize > reader.remaining {
                return Err(malformed_flac());
            }
            seen_comments = true;
            let mut comments = vec![0; len as usize];
            reader.read_exact(&mut comments)?;
            validate_comments(&comments)?;
        } else {
            reader.seek(SeekFrom::Start(end))?;
        }
        if header[0] & 0x80 != 0 {
            return Ok(());
        }
    }
    Err(malformed_flac())
}

fn track_tags(track: &Track, source: &Source) -> io::Result<TagMap> {
    if track
        .sample_rate
        .is_some_and(|rate| rate != source.facts.source_rate)
    {
        return Err(changed());
    }
    let mut tags = source.facts.tags.clone();
    // Importers also store source duration as display facts on playlist rows.
    // Reserve those slots: arbitrary on-disk comments must not erase or
    // substitute the previously observed technical values.
    for key in ["duration", "duration_ms"] {
        tags.remove(key);
        if let Some(values) = track.tags.get(key) {
            tags.insert(key.into(), values.clone());
        }
    }
    Ok(tags)
}

fn field_size(key: &str, values: &[String]) -> usize {
    values
        .iter()
        .fold(64usize.saturating_add(key.len()), |bytes, value| {
            bytes.saturating_add(32).saturating_add(value.len())
        })
}

fn tag_size(tags: &TagMap) -> usize {
    tags.iter().fold(0usize, |bytes, (key, values)| {
        bytes.saturating_add(field_size(key, values))
    })
}

/// Fold relative-parent components only after verifying the directories they
/// would traverse. Lexically removing an unverified alias/.. can choose a
/// different file than the URI. The caller keeps the original playlist URI.
fn playlist_source_path(track: &Track) -> io::Result<(PathBuf, NativeFormat)> {
    let (path, format) = source_candidate(track)?;
    let directory = path.parent().ok_or_else(unsupported)?;
    let mut normalized = PathBuf::from("/");
    for (depth, part) in directory.components().enumerate() {
        if depth > 128 {
            return Err(unsupported());
        }
        match part {
            Component::RootDir => (),
            Component::Normal(name) => normalized.push(name),
            Component::ParentDir => {
                GuardedLocalDirectory::open_absolute(&normalized)?;
                normalized.pop();
            }
            _ => return Err(unsupported()),
        }
    }
    normalized.push(path.file_name().ok_or_else(unsupported)?);
    Ok((normalized, format))
}

fn import_tags(track: &mut Track, source: &SourceFacts, remaining: &mut usize) {
    if track
        .sample_rate
        .is_some_and(|rate| rate != source.source_rate)
    {
        return;
    }
    let existing = &track.tags;
    let missing_fields = || {
        source.tags.iter().filter(move |(key, _)| {
            !matches!(key.as_str(), "duration" | "duration_ms") && !existing.contains_key(*key)
        })
    };
    let add_duration = source.duration_millis > 0
        && !track.tags.contains_key("duration")
        && !track.tags.contains_key("duration_ms");
    let duration_fields = if add_duration {
        TagMap::from([
            (
                "duration".into(),
                vec![(source.duration_millis / 1000).to_string()],
            ),
            (
                "duration_ms".into(),
                vec![source.duration_millis.to_string()],
            ),
        ])
    } else {
        TagMap::new()
    };
    let needed = missing_fields().fold(tag_size(&duration_fields), |n, (key, values)| {
        n.saturating_add(field_size(key, values))
    });
    let Some(budget) = remaining.checked_sub(needed) else {
        return;
    };
    let loaded: TagMap = missing_fields()
        .map(|(key, values)| (key.clone(), values.clone()))
        .collect();
    track.tags.extend(loaded);
    track.tags.extend(duration_fields);
    track.sample_rate.get_or_insert(source.source_rate);
    *remaining = budget;
}

/// Best-effort hydration of already resolved M3U/M3U8 rows. Metadata is
/// optional: unavailable or out-of-scope sources remain the original rows.
/// Existing explicit fields, including EXTINF title and length, take priority.
pub(crate) fn hydrate_playlist_metadata(tracks: &mut [Track]) -> io::Result<()> {
    let mut cache: BTreeMap<PathBuf, Option<SourceFacts>> = BTreeMap::new();
    let mut read_budget = MAX_IMPORT_READ_BYTES;
    let mut cached_tags = MAX_BATCH_TAG_BYTES;
    let mut added_tags = MAX_BATCH_TAG_BYTES;
    for track in tracks.iter_mut().take(MAX_IMPORT_ROWS) {
        let Ok((path, format)) = playlist_source_path(track) else {
            continue;
        };
        if !cache.contains_key(&path) && cache.len() < MAX_IMPORT_SOURCES && read_budget > 0 {
            // Keep only detached metadata, never one live descriptor per URI.
            let facts = Source::read_with_budget(&path, format, &mut read_budget)
                .ok()
                .map(|source| source.facts)
                .filter(|facts| {
                    let Some(left) = cached_tags.checked_sub(tag_size(&facts.tags)) else {
                        return false;
                    };
                    cached_tags = left;
                    true
                });
            cache.insert(path.clone(), facts);
        }
        if let Some(Some(facts)) = cache.get(&path) {
            import_tags(track, facts, &mut added_tags);
        }
    }
    Ok(())
}

pub(crate) fn reload(player: &Player, target: &TrackMetadataReloadTarget) -> io::Result<usize> {
    let mut sources = BTreeMap::<PathBuf, Source>::new();
    let mut updates = Vec::with_capacity(target.tracks.len().min(MAX_EXPLICIT_PLAYLIST_MARKS));
    let mut remaining_tags = MAX_BATCH_TAG_BYTES;
    for row in rows(player, target)? {
        let source = match sources.entry(row.path) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let opened = Source::read(entry.key(), row.format)?;
                entry.insert(opened)
            }
        };
        let tags = track_tags(&row.track, source)?;
        remaining_tags = remaining_tags
            .checked_sub(tag_size(&tags))
            .ok_or_else(|| io::Error::other("The selected metadata exceeds the batch limit"))?;
        updates.push((row.entry, row.track, tags));
    }
    // Do not refresh the playlist until all reads completed and the original
    // descriptors still match their guarded names. Never write audio files.
    for (path, source) in &sources {
        source.recheck(path)?;
    }
    player.refresh_tags_for_entries_checked(target.tab, target.revision, &updates)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_core::Command;
    use ddb_gtk4::files::TrackActionTarget;
    use std::fs;

    fn flac() -> Vec<u8> {
        flac_with_comments(&[
            b"TITLE=Updated",
            b"ARTIST=First",
            b"ARTIST=Second",
            b"DURATION=99",
            b"DURATION_MS=99999",
        ])
    }

    fn flac_with_comments(values: &[&[u8]]) -> Vec<u8> {
        let mut stream = [0; 34];
        stream[..4].copy_from_slice(&[0, 16, 0, 16]);
        stream[10..18].copy_from_slice(&((44_100_u64 << 44) | (15 << 36) | 16).to_be_bytes());
        let mut file = b"fLaC\0\0\0\x22".to_vec();
        file.extend(stream);
        let mut text = Vec::new();
        let mut put = |value: &[u8]| {
            text.extend((value.len() as u32).to_le_bytes());
            text.extend(value);
        };
        put(b"Synthetic metadata");
        text.extend((values.len() as u32).to_le_bytes());
        for value in values {
            text.extend((value.len() as u32).to_le_bytes());
            text.extend_from_slice(value);
        }
        file.push(0x84);
        file.extend(&((text.len() as u32).to_be_bytes()[1..]));
        file.extend(text);
        file
    }

    fn untagged_dsf() -> Vec<u8> {
        let len = 92 + 2 * 4096;
        let mut file = vec![0; len];
        file[..4].copy_from_slice(b"DSD ");
        file[4..12].copy_from_slice(&28_u64.to_le_bytes());
        file[12..20].copy_from_slice(&(len as u64).to_le_bytes());
        file[28..32].copy_from_slice(b"fmt ");
        file[32..40].copy_from_slice(&52_u64.to_le_bytes());
        file[40..44].copy_from_slice(&1_u32.to_le_bytes());
        file[48..52].copy_from_slice(&2_u32.to_le_bytes());
        file[52..56].copy_from_slice(&2_u32.to_le_bytes());
        file[56..60].copy_from_slice(&2_822_400_u32.to_le_bytes());
        file[60..64].copy_from_slice(&1_u32.to_le_bytes());
        file[64..72].copy_from_slice(&32768_u64.to_le_bytes());
        file[72..76].copy_from_slice(&4096_u32.to_le_bytes());
        file[80..84].copy_from_slice(b"data");
        file[84..92].copy_from_slice(&8204_u64.to_le_bytes());
        file[92..].fill(0x69);
        file
    }

    fn row(path: &Path, rate: u32) -> Track {
        let mut track = ddb_playlist::uri_track(path.to_str().unwrap());
        track.sample_rate = Some(rate);
        track.tags = TagMap::from([
            ("title".into(), vec!["Cached".into()]),
            ("comment".into(), vec!["Removed externally".into()]),
            ("duration".into(), vec!["3".into()]),
            ("duration_ms".into(), vec!["3456".into()]),
        ]);
        track
    }

    fn mark(
        player: &Player,
        tracks: Vec<Track>,
        which: &[usize],
    ) -> io::Result<TrackMetadataReloadTarget> {
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks,
        })?;
        let before = player.snapshot();
        let rows = &before.tabs[0].entries;
        let tracks: Vec<_> = which
            .iter()
            .map(|&index| TrackActionTarget {
                entry: rows[index].id,
                key: rows[index].track.key.clone(),
            })
            .collect();
        player.apply(Command::Select {
            tab,
            entries: tracks.iter().map(|row| row.entry).collect(),
        })?;
        Ok(TrackMetadataReloadTarget {
            tab,
            revision: player.snapshot().tabs[0].revision,
            tracks,
        })
    }

    #[test]
    fn refresh_exact_duplicates_and_valid_empty_dsf_without_touching_source() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let flac_path = root.join("record.FLAC");
        let dsf_path = root.join("record.dsf");
        let flac = flac();
        let dsf = untagged_dsf();
        fs::write(&flac_path, &flac)?;
        fs::write(&dsf_path, &dsf)?;
        let stamps = [&flac_path, &dsf_path]
            .map(|path| CueSourceStamp::from_open_metadata(&fs::metadata(path).unwrap()).unwrap());
        let a = row(&flac_path, 44_100);
        let b = row(&dsf_path, 2_822_400);
        let player = Player::new();
        let target = mark(&player, vec![a.clone(), a.clone(), b, a], &[0, 1, 2])?;
        let before = player.snapshot();
        assert!(rows(&player, &target).is_ok());
        assert_eq!(reload(&player, &target)?, 3);
        let after = player.snapshot();
        assert_eq!(before.playhead, after.playhead);
        assert_eq!(before.queue, after.queue);
        assert_eq!(before.tabs[0].selected, after.tabs[0].selected);
        let updated = &after.tabs[0].entries;
        for current in &updated[..2] {
            let actual = &current.track;
            assert_eq!(actual.tags["title"], ["Updated"]);
            assert_eq!(actual.tags["artist"], ["First", "Second"]);
            assert!(!actual.tags.contains_key("comment"));
            assert_eq!(actual.tags["duration"], ["3"]);
            assert_eq!(actual.tags["duration_ms"], ["3456"]);
            assert_eq!(actual.sample_rate, Some(44_100));
        }
        assert_eq!(
            updated[2].track.tags,
            TagMap::from([
                ("duration".into(), vec!["3".into()]),
                ("duration_ms".into(), vec!["3456".into()])
            ])
        );
        assert_eq!(updated[3], before.tabs[0].entries[3]);
        assert_eq!(fs::read(&flac_path)?, flac);
        assert_eq!(fs::read(&dsf_path)?, dsf);
        for (path, stamp) in [&flac_path, &dsf_path].into_iter().zip(stamps) {
            assert_eq!(
                CueSourceStamp::from_open_metadata(&fs::metadata(path)?)?,
                stamp
            );
        }
        assert!(reload(&player, &target).is_err());
        assert_eq!(player.snapshot(), after);
        Ok(())
    }

    #[test]
    fn m3u_hydrates_exact_local_rows_without_overwriting_extinf() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let exports = root.join("exports");
        let music = root.join("music");
        fs::create_dir(&exports)?;
        fs::create_dir(&music)?;
        let flac_path = music.join("native audio.FLAC");
        let dsf_path = music.join("native.dsf");
        let mut flac = flac();
        let streaminfo = (44_100_u64 << 44) | (15 << 36) | 154_350;
        flac[18..26].copy_from_slice(&streaminfo.to_be_bytes());
        let dsf = untagged_dsf();
        fs::write(&flac_path, &flac)?;
        fs::write(&dsf_path, &dsf)?;
        fs::write(music.join("invalid.flac"), b"non-audio")?;
        // Ordinary lexical parent navigation works, but an actual directory
        // alias must not become a different source when that prefix is folded.
        std::os::unix::fs::symlink(&flac_path, music.join("alias.flac"))?;
        std::os::unix::fs::symlink(&exports, root.join("alias-dir"))?;
        let playlist = concat!(
            "#EXTM3U\n",
            "../music/native audio.FLAC\n",
            "#EXTINF:17,Explicit Artist - Explicit title\n",
            "../music/native audio.FLAC\n",
            "../music/native.dsf\n",
            "../music/missing.flac\n",
            "#EXTINF:9,Leave a missing file title\n",
            "../music/invalid.flac\n",
            "../music/alias.flac\n",
            "../alias-dir/../music/native audio.FLAC\n",
            "https://example.invalid/remote.flac\n",
        );
        for suffix in ["m3u", "m3u8"] {
            let path = exports.join(format!("list.{suffix}"));
            fs::write(&path, playlist.as_bytes())?;
            let before = ddb_playlist::load(&path)?;
            let mut after = before.clone();
            hydrate_playlist_metadata(&mut after)?;
            assert_eq!(after.len(), 8);
            for (old, new) in before.iter().zip(&after) {
                assert_eq!(old.key, new.key);
                assert_eq!(old.cue, new.cue);
            }
            assert_eq!(after[0].key, after[1].key);
            assert_eq!(after[0].tags["title"], ["Updated"]);
            assert_eq!(after[0].tags["artist"], ["First", "Second"]);
            assert_eq!(after[0].sample_rate, Some(44_100));
            assert_eq!(after[0].tags["duration"], ["3"]);
            assert_eq!(after[0].tags["duration_ms"], ["3500"]);
            assert_eq!(after[1].sample_rate, Some(44_100));
            assert_eq!(after[1].tags["title"], ["Explicit title"]);
            assert_eq!(after[1].tags["artist"], ["Explicit Artist"]);
            assert_eq!(after[1].tags["duration"], ["17"]);
            assert!(!after[1].tags.contains_key("duration_ms"));
            assert_eq!(after[2].sample_rate, Some(2_822_400));
            assert_eq!(after[2].tags["duration_ms"], ["11"]);
            assert_eq!(after[3..], before[3..]);
            assert_eq!(fs::read(&path)?, playlist.as_bytes());
        }
        assert_eq!(fs::read(&flac_path)?, flac);
        assert_eq!(fs::read(&dsf_path)?, dsf);
        Ok(())
    }

    #[test]
    fn distinguish_empty_flac_comments_from_a_discardable_field() {
        assert!(validate_comments(&[0; 8]).is_ok());
        assert!(validate_comments(&[0; 4]).is_err());
    }

    #[test]
    fn reject_full_batch_when_a_source_is_malformed_or_alias_only() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let good = root.join("good.flac");
        let bad = root.join("bad.dsf");
        let comments = root.join("bad-comments.flac");
        let link = root.join("link.flac");
        fs::write(&good, flac())?;
        fs::write(&bad, b"DSD \0\0")?;
        fs::write(&comments, flac_with_comments(&[b"TITLE", b"ARTIST=Valid"]))?;
        std::os::unix::fs::symlink(&good, &link)?;
        for invalid in [
            row(&bad, 2_822_400),
            row(&comments, 44_100),
            row(&link, 44_100),
        ] {
            let player = Player::new();
            let target = mark(&player, vec![row(&good, 44_100), invalid], &[0, 1])?;
            let before = player.snapshot();
            assert!(reload(&player, &target).is_err());
            assert_eq!(player.snapshot(), before);
        }
        Ok(())
    }

    #[test]
    fn recheck_refuses_a_source_replaced_between_loading_and_commit() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let path = root.join("source.dsf");
        let move_to = root.join("original.dsf");
        let fixture = untagged_dsf();
        fs::write(&path, &fixture)?;
        let source = Source::read(&path, NativeFormat::Dsf)?;
        fs::rename(&path, move_to)?;
        fs::write(&path, fixture)?;
        assert!(source.recheck(&path).is_err());
        Ok(())
    }
}
