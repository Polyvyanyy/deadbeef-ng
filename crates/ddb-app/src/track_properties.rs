//! Inspect selected entries and apply explicit edits to whole local files.
use ddb_core::{Control, Player};
use ddb_gtk4::files::{FlacVerification, TrackPropertiesSnapshot, TrackPropertyValues};
use ddb_plugin_api::{EntryId, Media, TagMap, Track, TrackRange};
use ddb_tags::{Edit, FieldValues, Metadata, Options};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

const SIMPLE_FIELDS: [&str; 8] = [
    "title",
    "artist",
    "album",
    "album artist",
    "track",
    "date",
    "genre",
    "comment",
];

pub(crate) fn selected(player: &Player, ids: &[EntryId]) -> io::Result<Vec<Arc<Track>>> {
    if ids.is_empty() || ids.len() > 128 {
        return Err(io::Error::other("Select one to 128 tracks"));
    }
    let wanted: HashSet<_> = ids.iter().copied().collect();
    let tracks: HashMap<_, _> = player
        .snapshot()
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
    ddb_vfs::Vfs::new(Duration::ZERO).open(path)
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

fn supports_local_tag_write(path: &Path) -> bool {
    use std::io::Read;

    let Some(uri) = path.to_str() else {
        return false;
    };
    let Ok((mut source, metadata)) = ddb_vfs::open_local_with_metadata(uri) else {
        return false;
    };
    let mut prefix = [0; 16];
    if metadata.permissions().readonly() || source.read_exact(&mut prefix).is_err() {
        return false;
    }
    // DSDIFF metadata is readable, but this app must not offer a writer for it.
    &prefix[..4] != b"FRM8" || &prefix[12..] != b"DSD "
}

pub fn load(player: &Player, entries: Vec<EntryId>) -> io::Result<TrackPropertiesSnapshot> {
    let rows = selected(player, &entries)?;
    let loaded: Vec<_> = rows
        .iter()
        .map(|track| {
            let (path, _) = whole_local(track)?;
            let value = ddb_tags::read_path(&path, &Options::default()).ok()?;
            Some((path, value))
        })
        .collect();
    let mut fields = ddb_tags::common_values(
        rows.iter()
            .zip(&loaded)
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
    let editable = loaded.iter().all(|value| {
        value
            .as_ref()
            .is_some_and(|(path, _)| supports_local_tag_write(path))
    });
    let info = loaded.first().and_then(Option::as_ref).map(|(p, m)| (p, m));
    let analysis_track = match (entries.as_slice(), rows.as_slice()) {
        ([entry], [row]) if crate::audio_analysis::local_media(&row.key).is_ok() => {
            Some(ddb_gtk4::files::TrackActionTarget {
                entry: *entry,
                key: row.key.clone(),
            })
        }
        _ => None,
    };
    let cue_reload_track = match (entries.as_slice(), rows.as_slice()) {
        ([entry], [row]) if crate::cue_reload::local_sidecar(row).is_some() => {
            Some(ddb_gtk4::files::TrackActionTarget {
                entry: *entry,
                key: row.key.clone(),
            })
        }
        _ => None,
    };
    let can_verify_flac = flac_capability(&rows);
    let artwork_track = match (entries.as_slice(), rows.as_slice()) {
        ([entry], [row]) if cfg!(target_os = "linux") && can_verify_flac => {
            Some(ddb_gtk4::files::TrackActionTarget {
                entry: *entry,
                key: row.key.clone(),
            })
        }
        _ => None,
    };
    Ok(TrackPropertiesSnapshot {
        entries,
        fields,
        technical: technical(&rows, info),
        editable,
        read_only_reason: (!editable)
            .then(|| "Only whole local files with readable tags can be edited together".into()),
        can_verify_flac,
        analysis_track,
        cue_reload_track,
        artwork_track,
    })
}

pub fn save(player: &Player, ids: &[EntryId], changes: TagMap) -> io::Result<(usize, Vec<String>)> {
    let tracks = selected(player, ids)?;
    if changes.is_empty() {
        return Ok((0, Vec::new()));
    }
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
    let mut by_file = BTreeMap::new();
    for (id, track) in ids.iter().zip(&tracks) {
        let (path, source) = whole_local(track)
            .ok_or_else(|| io::Error::other("The selection includes a read-only track"))?;
        // Keep lexical alias provenance even if another checked occurrence
        // uses the canonical name. Native DSF must not write through it.
        let alias = ddb_vfs::local_path(&track.key.uri)? != path;
        let (_, entries, includes_alias) = by_file
            .entry(path)
            .or_insert_with(|| (source, Vec::new(), false));
        *includes_alias |= alias;
        entries.push(*id);
    }
    let edit = Edit {
        tags: changes,
        ..Edit::default()
    };
    let mut updated = 0;
    let mut failures = Vec::new();
    let mut tags = Vec::new();
    for (path, (track, entries, includes_alias)) in by_file {
        match ddb_tags::write_local_track_with_alias_scope(&track, &edit, includes_alias) {
            Ok(()) => {
                updated += 1;
                match ddb_tags::read_path(&path, &Options::default()) {
                    Ok(metadata) => {
                        let mut refreshed = metadata.tags;
                        if let Some(duration) = track.tags.get("duration") {
                            refreshed
                                .entry("duration".into())
                                .or_insert_with(|| duration.clone());
                        }
                        if let Some(duration) = track.tags.get("duration_ms") {
                            refreshed
                                .entry("duration_ms".into())
                                .or_insert_with(|| duration.clone());
                        }
                        tags.extend(entries.into_iter().map(|id| (id, refreshed.clone())));
                    }
                    Err(err) => failures.push(format!(
                        "{} was saved but could not be refreshed: {err}",
                        path.display()
                    )),
                }
            }
            Err(err) => failures.push(format!("{}: {err}", path.display())),
        }
    }
    player.refresh_tags_for_entries(&tags);
    Ok((updated, failures))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_core::Command;

    #[cfg(target_os = "linux")]
    #[test]
    fn track_properties_save_refuses_a_dsf_alias_even_with_a_direct_occurrence() -> io::Result<()> {
        use ddb_gtk4::files::{FileControl, FileReply, FileRequest};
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
        let files = crate::files::GtkFiles::new(player);
        let save = |entries| {
            files
                .execute(FileRequest::TrackPropertiesSave {
                    entries,
                    changes: update.tags.clone(),
                })
                .map_err(io::Error::other)
        };
        let FileReply::TrackPropertiesSaved { updated, failures } = save(entries.clone())? else {
            panic!("expected the GTK Save Tags receipt");
        };
        assert_eq!(updated, 0);
        assert_eq!(failures.len(), 1);
        assert!(failures[0].contains("requires a direct local path"));
        assert_eq!(fs::read(&path)?, bytes);
        assert_eq!(fs::read_link(&alias)?, path);

        let FileReply::TrackPropertiesSaved { updated, failures } = save(vec![entries[0]])? else {
            panic!("expected the GTK Save Tags receipt");
        };
        assert_eq!(updated, 1);
        assert!(failures.is_empty());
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
        assert!(!load(&player, vec![id])?.can_verify_flac);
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
        let loaded = load(&player, vec![id])?;
        assert!(loaded.editable);
        assert!(loaded
            .fields
            .iter()
            .any(|(name, value)| name == "title" && matches!(value, TrackPropertyValues::Absent)));
        let (updated, failures) = save(
            &player,
            &[id],
            TagMap::from([("title".into(), vec!["Verified fixture".into()])]),
        )?;
        assert_eq!((updated, failures.len()), (1, 0));
        let after = player.snapshot();
        let tags = &after.tabs[0].entries[0].track.tags;
        assert_eq!(tags["title"], ["Verified fixture"]);
        assert_eq!(tags["duration_ms"], ["1"]);
        assert_eq!(after.playhead, before.playhead);
        assert_eq!(data(&std::fs::read(wav)?), data(&initial));
        Ok(())
    }
}
