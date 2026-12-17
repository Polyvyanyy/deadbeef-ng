//! Inspect selected entries and apply explicit edits to whole local files.
use ddb_core::{Control, Player, Snapshot};
use ddb_gtk4::files::{FlacVerification, TrackPropertiesSnapshot, TrackPropertyValues};
#[cfg(target_os = "linux")]
use ddb_plugin_api::PlaylistId;
use ddb_plugin_api::{EntryId, Media, TagMap, Track, TrackRange};
#[cfg(target_os = "linux")]
use ddb_tags::{reviewed_tags, Edit};
use ddb_tags::{FieldValues, Metadata, Options};
#[cfg(target_os = "linux")]
use std::collections::BTreeMap;
#[cfg(target_os = "linux")]
use std::sync::Mutex;
use std::{
    collections::{HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

#[cfg(target_os = "linux")]
#[path = "track_properties/release.rs"]
mod release;

const SIMPLE_FIELDS: [&str; 15] = [
    "title",
    "artist",
    "album",
    "album artist",
    "track",
    "date",
    "genre",
    "comment",
    "lyrics",
    "titlesort",
    "artistsort",
    "albumsort",
    "albumartistsort",
    "encoder",
    "rating",
];

/// The tags component controls MP3 source order without changing how other
/// containers select their native metadata.
pub(crate) fn configured_tag_options(prefs: &ddb_core::config::Preferences) -> io::Result<Options> {
    let mut options = Options::default();
    let Some(tags) = prefs.components.get("tags") else {
        return Ok(options);
    };
    if let Some(order) = tags.get("mp3_priority") {
        let order = order
            .as_array()
            .ok_or_else(|| io::Error::other("MP3 tag priority must be an array"))?;
        let mut priority = Vec::new();
        for value in order {
            let source = match value.as_str().map(str::to_ascii_lowercase).as_deref() {
                Some("id3v2") => ddb_tags::TagSource::Id3v2,
                Some("apev2" | "ape") => ddb_tags::TagSource::Ape,
                Some("id3v1") => ddb_tags::TagSource::Id3v1,
                _ => return Err(io::Error::other("Unrecognized MP3 tag source")),
            };
            if priority.contains(&source) {
                return Err(io::Error::other("Repeated MP3 tag source"));
            }
            priority.push(source);
        }
        if priority.len() != 3 {
            return Err(io::Error::other("List all three MP3 tag sources"));
        }
        options.priority = priority;
    }
    if let Some(first) = tags.get("first_tag_only") {
        options.first_tag_only = first
            .as_bool()
            .ok_or_else(|| io::Error::other("MP3 first_tag_only must be true or false"))?;
    }
    Ok(options)
}

pub(crate) fn selected(player: &Player, ids: &[EntryId]) -> io::Result<Vec<Arc<Track>>> {
    selected_in(&player.snapshot(), ids)
}

fn selected_in(snapshot: &Snapshot, ids: &[EntryId]) -> io::Result<Vec<Arc<Track>>> {
    if ids.is_empty() || ids.len() > 128 {
        return Err(io::Error::other("Select one to 128 tracks"));
    }
    let wanted: HashSet<_> = ids.iter().copied().collect();
    let tracks: HashMap<_, _> = snapshot
        .tabs
        .iter()
        .flat_map(|tab| tab.entries.iter())
        .filter(|row| wanted.contains(&row.id))
        .map(|row| (row.id, row.track.clone()))
        .collect();
    if tracks.len() != wanted.len() {
        return Err(io::Error::other(
            "The playlist selection changed; reopen Track Properties",
        ));
    }
    Ok(ids.iter().map(|id| tracks[id].clone()).collect())
}

fn whole_local(track: &Track) -> Option<(PathBuf, Track)> {
    if track.cue.is_some() || track.key.stream.is_some() || track.key.range != TrackRange::default()
    {
        return None;
    }
    let path = ddb_vfs::local_path(&track.key.uri).ok()?;
    if !path.is_absolute() {
        return None;
    }
    let path = path.canonicalize().ok()?;
    if !path.is_file() {
        return None;
    }
    let mut whole = track.clone();
    whole.key.uri = path.to_str()?.into();
    Some((path, whole))
}

fn open_local_media(path: &Path) -> io::Result<Box<dyn Media>> {
    let path = path
        .to_str()
        .ok_or_else(|| io::Error::other("Cannot open a non-UTF-8 media path"))?;
    // whole_local returns a canonical absolute filesystem path, never a URL or archive.
    ddb_vfs::open_local_with_metadata(path).map(|(source, _)| source)
}

pub(crate) fn flac_capability(rows: &[Arc<Track>]) -> bool {
    let [track] = rows else { return false };
    let Some((path, _)) = whole_local(track) else {
        return false;
    };
    open_local_media(&path)
        .and_then(|mut media| ddb_decoders::is_native_flac(media.as_mut()))
        .unwrap_or(false)
}

pub fn verify_flac(
    player: &Player,
    entry: EntryId,
    cancel: &AtomicBool,
) -> io::Result<FlacVerification> {
    if cancel.load(Ordering::Acquire) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "FLAC checksum verification cancelled",
        ));
    }
    let tracks = selected(player, &[entry])?;
    let (path, _) = whole_local(&tracks[0]).ok_or_else(|| {
        io::Error::other(
            "FLAC verification requires one complete local file, not a CUE segment or stream",
        )
    })?;
    let source = open_local_media(&path)?;
    let result = ddb_decoders::verify_flac_md5(source, || cancel.load(Ordering::Acquire))?;
    Ok(match result {
        ddb_decoders::FlacMd5::NotAvailable => FlacVerification::NotAvailable,
        ddb_decoders::FlacMd5::Match { digest, frames } => {
            FlacVerification::Match { digest, frames }
        }
        ddb_decoders::FlacMd5::Mismatch {
            expected,
            actual,
            frames,
        } => FlacVerification::Mismatch {
            expected,
            actual,
            frames,
        },
    })
}

fn technical(rows: &[Arc<Track>], local: Option<(&PathBuf, &Metadata)>) -> Vec<(String, String)> {
    if rows.len() != 1 {
        return vec![("Selected tracks".into(), rows.len().to_string())];
    }
    let [track] = rows else { unreachable!() };
    let mut info = Vec::new();
    if let Some((path, tags)) = local {
        info.push(("File".into(), path.display().to_string()));
        if let Some(rate) = tags.sample_rate.or(track.sample_rate) {
            info.push(("Sample rate".into(), format!("{rate} Hz")));
        }
        if let Some(channels) = tags.channels {
            info.push(("Channels".into(), channels.to_string()));
        }
        if tags.duration_millis > 0 {
            let ms = tags.duration_millis;
            info.push((
                "Duration".into(),
                format!("{}:{:02}.{:03}", ms / 60_000, ms / 1_000 % 60, ms % 1_000),
            ));
        }
    } else {
        let kind = if track.cue.is_some() {
            "CUE subtrack"
        } else if track.key.stream.is_some() {
            "Container stream"
        } else {
            "Read-only source"
        };
        info.push(("Source".into(), kind.into()));
        if let Some(rate) = track.sample_rate {
            info.push(("Sample rate".into(), format!("{rate} Hz")));
        }
    }
    info.extend(crate::source_info::technical_fields(
        &track.key.uri,
        track.key.stream,
    ));
    info
}

fn read_only_media(track: &Track) -> Option<(PathBuf, Metadata)> {
    let (path, _) = whole_local(track)?;
    let metadata = ddb_tags::read_path(&path, &Options::default()).ok()?;
    Some((path, metadata))
}

fn properties_snapshot(
    entries: Vec<EntryId>,
    rows: &[Arc<Track>],
    loaded: &[Option<(PathBuf, Metadata)>],
    editable: bool,
) -> TrackPropertiesSnapshot {
    let mut fields = ddb_tags::common_values(
        rows.iter()
            .zip(loaded)
            .map(|(row, disk)| disk.as_ref().map_or(&row.tags, |(_, value)| &value.tags)),
    );
    for field in SIMPLE_FIELDS {
        fields.entry(field.into()).or_default();
    }
    let fields = fields
        .into_iter()
        .map(|(field, value)| {
            let value = match value {
                FieldValues::Absent => TrackPropertyValues::Absent,
                FieldValues::Common(values) => TrackPropertyValues::Common(values),
                FieldValues::Mixed => TrackPropertyValues::Mixed,
            };
            (field, value)
        })
        .collect();
    let info = loaded.first().and_then(Option::as_ref).map(|(p, m)| (p, m));
    let analysis_track = match (entries.as_slice(), rows) {
        ([entry], [row]) if crate::audio_analysis::local_media(&row.key).is_ok() => {
            Some(ddb_gtk4::files::TrackActionTarget {
                entry: *entry,
                key: row.key.clone(),
            })
        }
        _ => None,
    };
    let cue_reload_track = match (entries.as_slice(), rows) {
        ([entry], [row]) if crate::cue_reload::local_sidecar(row).is_some() => {
            Some(ddb_gtk4::files::TrackActionTarget {
                entry: *entry,
                key: row.key.clone(),
            })
        }
        _ => None,
    };
    let can_verify_flac = flac_capability(rows);
    let artwork_track = match (entries.as_slice(), rows) {
        ([entry], [row])
            if cfg!(target_os = "linux") && info.is_some() && whole_local(row).is_some() =>
        {
            Some(ddb_gtk4::files::TrackActionTarget {
                entry: *entry,
                key: row.key.clone(),
            })
        }
        _ => None,
    };
    TrackPropertiesSnapshot {
        entries,
        fields,
        technical: technical(rows, info),
        editable,
        write_ticket: None,
        read_only_reason: (!editable).then(|| {
            "Save Tags requires an unchanged selection of direct, writable whole local files".into()
        }),
        can_verify_flac,
        analysis_track,
        cue_reload_track,
        artwork_track,
    }
}

#[derive(Debug, Default)]
pub(crate) struct TagSaveReport {
    pub updated: usize,
    pub files_written: usize,
    pub failures: Vec<String>,
}

#[derive(Default)]
pub(crate) struct TagEditor {
    #[cfg(target_os = "linux")]
    reviews: Mutex<TagReviews>,
    #[cfg(target_os = "linux")]
    release: Mutex<release::State>,
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct TagReviews {
    issued: u64,
    pending: BTreeMap<u64, Review>,
}

#[cfg(target_os = "linux")]
struct ReviewedFile {
    stamp: reviewed_tags::TagSourceStamp,
    rows: Vec<usize>,
}

#[cfg(target_os = "linux")]
struct Review {
    tab: PlaylistId,
    revision: u64,
    rows: Vec<(EntryId, Arc<Track>)>,
    files: BTreeMap<PathBuf, ReviewedFile>,
    options: Options,
}

fn review_changed() -> io::Error {
    io::Error::other("The reviewed selection or media changed; reopen Track Properties")
}

#[cfg(target_os = "linux")]
impl Review {
    fn check(&self, player: &Player) -> io::Result<()> {
        player
            .confirm_tag_review(self.tab, self.revision, &self.rows)
            .map_err(|_| review_changed())
    }
}

#[cfg(target_os = "linux")]
fn plain_uri_segment(part: &str) -> Option<()> {
    let hex = |byte: u8| char::from(byte).to_digit(16).map(|value| value as u8);
    let mut bytes = part.bytes();
    let mut length = 0usize;
    let mut only_dots = true;
    while let Some(byte) = bytes.next() {
        let value = if byte == b'%' {
            (hex(bytes.next()?)? * 16) + hex(bytes.next()?)?
        } else {
            byte
        };
        if value.is_ascii_control() || matches!(value, b'/' | b'\\') {
            return None;
        }
        length += 1;
        only_dots &= value == b'.';
    }
    (length > 2 || (length != 0 && !only_dots)).then_some(())
}

#[cfg(target_os = "linux")]
fn review_local_path(track: &Track) -> Option<PathBuf> {
    let uri = &track.key.uri;
    if track.cue.is_some()
        || track.key.stream.is_some()
        || track.key.range != TrackRange::default()
        || uri.len() > 8192
        || uri.chars().any(char::is_control)
    {
        return None;
    }
    if !uri.starts_with('/') {
        let prefix = uri.get(..7)?;
        let path = uri.get(7..)?.strip_prefix('/')?;
        if !prefix.eq_ignore_ascii_case("file://") || uri.contains(['?', '#', '\\']) {
            return None;
        }
        // URL normalization must not change the reviewed path by folding an
        // encoded parent, separator or relative component.
        if path
            .split('/')
            .any(|part| plain_uri_segment(part).is_none())
        {
            return None;
        }
    }
    let path = ddb_vfs::local_path(uri).ok()?;
    let text = path.to_str()?;
    let rest = text.strip_prefix('/')?;
    if text.chars().any(char::is_control)
        || rest.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return None;
    }
    Some(path)
}

fn validate_tag_edit(changes: &TagMap) -> io::Result<()> {
    if changes.len() > 64
        || changes.iter().any(|(key, values)| {
            key.trim().is_empty()
                || key.len() > 128
                || key.chars().any(char::is_control)
                || values.len() > 64
                || values.iter().any(|v| v.len() > 8_192 || v.contains('\0'))
        })
    {
        return Err(io::Error::other(
            "A tag edit exceeds the field or value limit",
        ));
    }
    Ok(())
}

impl TagEditor {
    pub(crate) fn load(
        &self,
        player: &Player,
        entries: Vec<EntryId>,
    ) -> io::Result<(TrackPropertiesSnapshot, Option<u64>)> {
        self.load_with_options(player, entries, &Options::default())
    }

    pub(crate) fn load_with_options(
        &self,
        player: &Player,
        entries: Vec<EntryId>,
        options: &Options,
    ) -> io::Result<(TrackPropertiesSnapshot, Option<u64>)> {
        let snapshot = player.snapshot();
        let rows = selected_in(&snapshot, &entries)?;
        #[cfg(not(target_os = "linux"))]
        {
            let loaded = rows
                .iter()
                .map(|row| read_only_media(row))
                .collect::<Vec<_>>();
            Ok((properties_snapshot(entries, &rows, &loaded, false), None))
        }
        #[cfg(target_os = "linux")]
        {
            let tab = snapshot
                .tabs
                .iter()
                .find(|tab| Some(tab.id) == snapshot.active)
                .filter(|tab| player.smart_tab(tab.id).is_none());
            let mut editable = tab.is_some()
                && entries.iter().copied().collect::<HashSet<_>>().len() == entries.len();
            let mut loaded = Vec::with_capacity(rows.len());
            let mut files = BTreeMap::<PathBuf, ReviewedFile>::new();
            let mut inspected = BTreeMap::new();
            for (index, row) in rows.iter().enumerate() {
                let path = review_local_path(row);
                let value = if let Some(path) = &path {
                    inspected
                        .entry(path.clone())
                        .or_insert_with(|| reviewed_tags::inspect(path, options).ok())
                        .as_ref()
                } else {
                    None
                };
                let written_scope = value.and_then(|(_, stamp)| *stamp);
                if let (Some(path), Some(stamp)) = (&path, written_scope) {
                    files
                        .entry(path.clone())
                        .or_insert_with(|| ReviewedFile {
                            stamp,
                            rows: Vec::new(),
                        })
                        .rows
                        .push(index);
                } else {
                    editable = false;
                }
                loaded.push(match (path, value) {
                    (Some(path), Some((metadata, _))) => Some((path, metadata.clone())),
                    _ => read_only_media(row),
                });
            }
            // Different spellings must not authorize two writes to a single
            // inode (for example, on a case-folded directory).
            let physical = files
                .values()
                .map(|file| file.stamp)
                .collect::<HashSet<_>>();
            editable &= physical.len() == files.len();
            let review = tab
                .filter(|_| editable)
                .map(|tab| Review {
                    tab: tab.id,
                    revision: tab.revision,
                    rows: entries.iter().copied().zip(rows.iter().cloned()).collect(),
                    files,
                    options: options.clone(),
                })
                .filter(|review| review.check(player).is_ok());
            let ticket = if let Some(review) = review {
                let mut state = self.reviews.lock().map_err(|_| review_changed())?;
                state.issued = state
                    .issued
                    .checked_add(1)
                    .ok_or_else(|| io::Error::other("Track Properties review limit exhausted"))?;
                let ticket = state.issued;
                if state.pending.len() == 8 {
                    let _ = state.pending.pop_first();
                }
                state.pending.insert(ticket, review);
                Some(ticket)
            } else {
                None
            };
            Ok((
                properties_snapshot(entries, &rows, &loaded, ticket.is_some()),
                ticket,
            ))
        }
    }

    pub(crate) fn save(
        &self,
        player: &Player,
        ticket: u64,
        changes: TagMap,
    ) -> io::Result<TagSaveReport> {
        validate_tag_edit(&changes)?;
        if changes.is_empty() {
            return Ok(TagSaveReport::default());
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (player, ticket);
            Err(review_changed())
        }
        #[cfg(target_os = "linux")]
        {
            let review = self
                .reviews
                .lock()
                .map_err(|_| review_changed())?
                .pending
                .remove(&ticket)
                .ok_or_else(review_changed)?;
            review.check(player)?;
            let edit = Edit {
                tags: changes,
                ..Edit::default()
            };
            for (path, file) in &review.files {
                reviewed_tags::verify_edit(path, file.stamp, &edit).map_err(|error| {
                    io::Error::new(
                        error.kind(),
                        format!("{}: {error}; reopen Track Properties", path.display()),
                    )
                })?;
            }
            review.check(player)?;

            let mut result = TagSaveReport::default();
            let mut refresh = Vec::new();
            for (path, file) in &review.files {
                if let Err(error) = review.check(player) {
                    result.failures.push(error.to_string());
                    break;
                }
                match reviewed_tags::write_with_options(
                    path,
                    file.stamp,
                    &edit,
                    &review.options,
                    || review.check(player),
                ) {
                    Ok(receipt) => {
                        result.files_written += usize::from(receipt.written);
                        match receipt.refreshed {
                            Ok(metadata) => {
                                for &index in &file.rows {
                                    let (id, track) = &review.rows[index];
                                    let mut tags = metadata.tags.clone();
                                    for field in ["duration", "duration_ms"] {
                                        if let Some(value) = track.tags.get(field) {
                                            tags.insert(field.into(), value.clone());
                                        }
                                    }
                                    refresh.push((*id, track.clone(), tags));
                                }
                            }
                            Err(error) => {
                                let prefix = if receipt.written {
                                    "was saved but its tags could not be reread"
                                } else {
                                    "was unchanged but its tags could not be reread"
                                };
                                result
                                    .failures
                                    .push(format!("{} {prefix}: {error}", path.display()));
                            }
                        }
                    }
                    Err(error) => result.failures.push(format!("{}: {error}", path.display())),
                }
            }
            if !refresh.is_empty() {
                match player.refresh_tags_for_entries_checked(review.tab, review.revision, &refresh)
                {
                    Ok(_) => result.updated = refresh.len(),
                    Err(error) => result
                        .failures
                        .push(format!("The playlist could not be refreshed: {error}")),
                }
            }
            Ok(result)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_core::Command;

    #[cfg(target_os = "linux")]
    #[test]
    fn track_properties_save_refuses_a_dsf_alias_even_with_a_direct_occurrence() -> io::Result<()> {
        use std::{fs, os::unix::fs::symlink};

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("direct.dsf");
        let alias = dir.path().join("alias.media");
        let mut bytes = vec![0; 92 + 2 * 4096];
        let length = bytes.len() as u64;
        bytes[..4].copy_from_slice(b"DSD ");
        bytes[4..12].copy_from_slice(&28_u64.to_le_bytes());
        bytes[12..20].copy_from_slice(&length.to_le_bytes());
        bytes[28..32].copy_from_slice(b"fmt ");
        bytes[32..40].copy_from_slice(&52_u64.to_le_bytes());
        bytes[40..44].copy_from_slice(&1_u32.to_le_bytes());
        bytes[48..52].copy_from_slice(&2_u32.to_le_bytes());
        bytes[52..56].copy_from_slice(&2_u32.to_le_bytes());
        bytes[56..60].copy_from_slice(&2_822_400_u32.to_le_bytes());
        bytes[60..64].copy_from_slice(&1_u32.to_le_bytes());
        bytes[64..72].copy_from_slice(&32_768_u64.to_le_bytes());
        bytes[72..76].copy_from_slice(&4096_u32.to_le_bytes());
        bytes[80..84].copy_from_slice(b"data");
        bytes[84..92].copy_from_slice(&8204_u64.to_le_bytes());
        bytes[92..].fill(0x69);
        fs::write(&path, &bytes)?;
        symlink(&path, &alias)?;
        let update = Edit {
            tags: TagMap::from([("title".into(), vec!["Edited title".into()])]),
            ..Edit::default()
        };
        assert!(ddb_tags::write_path(&alias, &update).is_err());
        assert_eq!(fs::read(&path)?, bytes);

        let player = Arc::new(Player::new());
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: [&path, &alias]
                .into_iter()
                .map(|path| ddb_playlist::uri_track(path.to_string_lossy()))
                .collect(),
        })?;
        let entries: Vec<_> = player.snapshot().tabs[0]
            .entries
            .iter()
            .map(|e| e.id)
            .collect();
        let editor = TagEditor::default();
        let (aliases, ticket) = editor.load(&player, entries.clone())?;
        assert!(!aliases.editable);
        assert!(ticket.is_none());
        assert_eq!(fs::read(&path)?, bytes);
        assert_eq!(fs::read_link(&alias)?, path);

        let (source, ticket) = editor.load(&player, vec![entries[0]])?;
        assert!(source.editable);
        let saved = editor.save(&player, ticket.unwrap(), update.tags)?;
        assert_eq!(saved.updated, 1);
        assert_eq!(saved.files_written, 1);
        assert!(saved.failures.is_empty());
        let changed = fs::read(&path)?;
        assert_eq!(&changed[28..bytes.len()], &bytes[28..]);
        assert_eq!(
            ddb_tags::read_path(&path, &Options::default())?.tags["title"],
            ["Edited title"]
        );
        assert_eq!(fs::read_link(&alias)?, path);
        assert_eq!(fs::read_dir(dir.path())?.count(), 2);
        Ok(())
    }

    #[test]
    fn flac_capability_comes_from_content_and_pre_cancel_is_distinct() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("mislabelled.flac");
        std::fs::write(&path, pcm_wav(&[1, -2, 3]))?;
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let track = ddb_playlist::uri_track(path.to_str().unwrap());
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![track],
        })?;
        let id = player.snapshot().tabs[0].entries[0].id;
        let (loaded, _) = TagEditor::default().load(&player, vec![id])?;
        assert!(!loaded.can_verify_flac);
        let cancel = AtomicBool::new(true);
        assert_eq!(
            verify_flac(&player, id, &cancel).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        let cancel = AtomicBool::new(false);
        assert!(verify_flac(&player, id, &cancel).is_err());
        assert_eq!(std::fs::read(path)?, pcm_wav(&[1, -2, 3]));
        Ok(())
    }

    fn pcm_wav(samples: &[i16]) -> Vec<u8> {
        let bytes = 2 * samples.len() as u32;
        let mut file = b"RIFF".to_vec();
        file.extend_from_slice(&(36 + bytes).to_le_bytes());
        file.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
        file.extend_from_slice(&8_000_u32.to_le_bytes());
        file.extend_from_slice(&16_000_u32.to_le_bytes());
        file.extend_from_slice(b"\x02\0\x10\0data");
        file.extend_from_slice(&bytes.to_le_bytes());
        file.extend(samples.iter().flat_map(|sample| sample.to_le_bytes()));
        file
    }

    fn data(file: &[u8]) -> Option<&[u8]> {
        let mut offset = 12;
        while let Some(header) = file.get(offset..offset + 8) {
            let size = u32::from_le_bytes(header[4..8].try_into().ok()?) as usize;
            let start = offset + 8;
            if &header[..4] == b"data" {
                return file.get(start..start + size);
            }
            offset = start + size + (size & 1);
        }
        None
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn locked_playlist_cannot_authorize_or_finish_a_tag_review() -> io::Result<()> {
        use std::fs;
        const FLAC: &[u8] = include_bytes!("../../../tests/fixtures/fixed.flac");
        let dir = tempfile::tempdir()?;
        let path = dir.path().canonicalize()?.join("track.flac");
        fs::write(&path, FLAC)?;
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![ddb_playlist::uri_track(path.to_str().unwrap())],
        })?;
        let entry = player.snapshot().tabs[0].entries[0].id;
        let editor = TagEditor::default();
        player.set_playlist_rules(tab, true, false)?;
        let (locked, ticket) = editor.load(&player, vec![entry])?;
        assert!(!locked.editable && ticket.is_none());
        player.set_playlist_rules(tab, false, false)?;
        let (_, ticket) = editor.load(&player, vec![entry])?;
        let ticket = ticket.unwrap();
        player.set_playlist_rules(tab, true, false)?;
        assert!(editor
            .save(
                &player,
                ticket,
                TagMap::from([("title".into(), vec!["Must not be saved".into()])])
            )
            .is_err());
        assert_eq!(fs::read(path)?, FLAC);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unsupported_wav_edit_is_rejected_before_another_file_is_written() -> io::Result<()> {
        use std::fs;
        const FLAC: &[u8] = include_bytes!("../../../tests/fixtures/fixed.flac");
        let dir = tempfile::tempdir()?;
        let folder = dir.path().canonicalize()?;
        let a = folder.join("a.flac");
        let z = folder.join("z.wav");
        let mut wave = pcm_wav(&[1, -2]);
        wave.extend_from_slice(b"LIST\x10\0\0\0INFOINAM\x04\0\0\0old\0");
        let size = (wave.len() - 8) as u32;
        wave[4..8].copy_from_slice(&size.to_le_bytes());
        fs::write(&a, FLAC)?;
        fs::write(&z, &wave)?;
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: [&a, &z]
                .into_iter()
                .map(|path| ddb_playlist::uri_track(path.to_str().unwrap()))
                .collect(),
        })?;
        let ids = player.snapshot().tabs[0]
            .entries
            .iter()
            .map(|row| row.id)
            .collect();
        let editor = TagEditor::default();
        let (_, ticket) = editor.load(&player, ids)?;
        let error = editor
            .save(
                &player,
                ticket.unwrap(),
                TagMap::from([
                    ("title".into(), vec!["new title".into()]),
                    ("artist".into(), vec!["new artist".into()]),
                ]),
            )
            .unwrap_err();
        assert!(error.to_string().contains("WAV INFO title separately"));
        assert_eq!(fs::read(a)?, FLAC);
        assert_eq!(fs::read(z)?, wave);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_replaced_source_rejects_the_whole_review_before_any_write() -> io::Result<()> {
        use std::fs;
        const FLAC: &[u8] = include_bytes!("../../../tests/fixtures/fixed.flac");
        let temporary = tempfile::tempdir()?;
        let folder = temporary.path().canonicalize()?;
        let a = folder.join("a.flac");
        let z = folder.join("z.flac");
        fs::write(&a, FLAC)?;
        fs::write(&z, FLAC)?;
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: [&a, &z]
                .iter()
                .map(|path| ddb_playlist::uri_track(path.to_str().unwrap()))
                .collect(),
        })?;
        let ids = player.snapshot().tabs[0]
            .entries
            .iter()
            .map(|row| row.id)
            .collect();
        let editor = TagEditor::default();
        let (snapshot, ticket) = editor.load(&player, ids)?;
        assert!(snapshot.editable);
        let ticket = ticket.unwrap();

        let same = folder.join("replacement.flac");
        let original_time = fs::metadata(&z)?.modified()?;
        fs::write(&same, FLAC)?;
        fs::File::open(&same)?.set_times(fs::FileTimes::new().set_modified(original_time))?;
        fs::rename(&same, &z)?; // exact same length, bytes and mtime, different inode
        let changes = TagMap::from([("title".into(), vec!["Must not be saved".into()])]);
        assert!(editor.save(&player, ticket, changes.clone()).is_err());
        assert!(editor.save(&player, ticket, changes).is_err());
        assert_eq!(fs::read(&a)?, FLAC);
        assert_eq!(fs::read(&z)?, FLAC);
        assert_eq!(fs::read_dir(folder)?.count(), 2);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_exact_occurrence_moved_to_another_file_needs_a_new_review() -> io::Result<()> {
        use ddb_core::LocalRelocationScope;
        use std::fs;
        const FLAC: &[u8] = include_bytes!("../../../tests/fixtures/fixed.flac");
        let temporary = tempfile::tempdir()?;
        let folder = temporary.path().canonicalize()?;
        let before_dir = folder.join("first");
        let later_dir = folder.join("later");
        fs::create_dir(&before_dir)?;
        fs::create_dir(&later_dir)?;
        let before = before_dir.join("song.flac");
        let later = later_dir.join("song.flac");
        fs::write(&before, FLAC)?;
        fs::write(&later, FLAC)?;
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![ddb_playlist::uri_track(before.to_str().unwrap())],
        })?;
        let view = player.snapshot();
        let id = view.tabs[0].entries[0].id;
        let editor = TagEditor::default();
        let (_, ticket) = editor.load(&player, vec![id])?;
        let plan = player.preview_local_relocation(
            LocalRelocationScope::Active {
                tab,
                revision: view.tabs[0].revision,
            },
            &before_dir,
            &later_dir,
        )?;
        assert_eq!(player.apply_local_relocation(&plan)?, 1);
        assert_eq!(player.snapshot().tabs[0].entries[0].id, id);
        assert_eq!(
            player.snapshot().tabs[0].entries[0].track.key.uri,
            later.to_str().unwrap()
        );
        let changes = TagMap::from([("title".into(), vec!["Must not cross relocation".into()])]);
        assert!(editor.save(&player, ticket.unwrap(), changes).is_err());
        assert_eq!(fs::read(before)?, FLAC);
        assert_eq!(fs::read(later)?, FLAC);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn duplicate_occurrences_of_one_guarded_file_are_written_once() -> io::Result<()> {
        use std::fs;
        let temporary = tempfile::tempdir()?;
        let path = temporary.path().canonicalize()?.join("a.flac");
        fs::write(&path, include_bytes!("../../../tests/fixtures/fixed.flac"))?;
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let a = ddb_playlist::uri_track(path.to_str().unwrap());
        let b = ddb_playlist::uri_track(format!("file://{}", path.display()));
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![a, b],
        })?;
        let ids = player.snapshot().tabs[0]
            .entries
            .iter()
            .map(|row| row.id)
            .collect();
        let editor = TagEditor::default();
        let (_, ticket) = editor.load(&player, ids)?;
        let ticket = ticket.unwrap();
        let changes = TagMap::from([("title".into(), vec!["One edit, two rows".into()])]);
        let saved = editor.save(&player, ticket, changes.clone())?;
        assert_eq!(
            (saved.updated, saved.files_written, saved.failures.len()),
            (2, 1, 0)
        );
        assert!(editor.save(&player, ticket, changes).is_err());
        for row in player.snapshot().tabs[0].entries.iter() {
            assert_eq!(row.track.tags["title"], ["One edit, two rows"]);
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn properties_at_stop_apply_only_changed_metadata_and_keep_pcm() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let wav = dir.path().join("fixture.wav");
        let initial = pcm_wav(&[3, 34, -350, 700]);
        std::fs::write(&wav, &initial)?;
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let mut track = ddb_playlist::uri_track(wav.to_str().unwrap());
        track.tags.insert("duration_ms".into(), vec!["1".into()]);
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![track],
        })?;
        let before = player.snapshot();
        let id = before.tabs[0].entries[0].id;
        let editor = TagEditor::default();
        let (loaded, ticket) = editor.load(&player, vec![id])?;
        assert!(loaded.editable);
        assert!(loaded
            .fields
            .iter()
            .any(|(name, value)| name == "title" && matches!(value, TrackPropertyValues::Absent)));
        let saved = editor.save(
            &player,
            ticket.unwrap(),
            TagMap::from([("title".into(), vec!["Verified fixture".into()])]),
        )?;
        assert_eq!(
            (saved.updated, saved.files_written, saved.failures.len()),
            (1, 1, 0)
        );
        let after = player.snapshot();
        let tags = &after.tabs[0].entries[0].track.tags;
        assert_eq!(tags["title"], ["Verified fixture"]);
        assert_eq!(tags["duration_ms"], ["1"]);
        assert_eq!(after.playhead, before.playhead);
        assert_eq!(data(&std::fs::read(wav)?), data(&initial));
        Ok(())
    }
}
