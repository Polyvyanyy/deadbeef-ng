//! Read explicitly selected legacy inputs and commit independent migration scopes.
use ddb_core::{
    config::Preferences,
    migration::{
        self, DbplInput, PreferenceField, Preview, PreviewOnly, Selection, Sources, Warning,
    },
    Control, Player,
};
use ddb_gtk4::files::{LegacyConfigSource, MigrationInputs, MigrationPlaylist, MigrationPreview};
use std::{
    io,
    path::{Path, PathBuf},
    sync::Mutex,
};

const CONFIG_BYTES: usize = 512 * 1024;
const PLAYLIST_BYTES: usize = 32 * 1024 * 1024;
const PRESET_BYTES: usize = 4096;
const PLAYLIST_LIMIT: usize = 64;

pub struct Wizard {
    preferences: PathBuf,
    stage: Mutex<Stage>,
}

#[derive(Default)]
struct Stage {
    next: u64,
    pending: Option<(u64, Preview)>,
}

fn err(reason: impl Into<String>) -> io::Error {
    io::Error::other(reason.into())
}

#[cfg(target_os = "linux")]
fn bounded(path: &Path, bytes: usize) -> io::Result<Vec<u8>> {
    if !path.is_absolute() || path.to_str().is_none() {
        return Err(err("Choose a local file with a valid absolute path."));
    }
    let source = ddb_vfs::GuardedLocalFile::read(path, bytes as u64).map_err(|error| {
        err(format!(
            "Cannot preview the selected regular file {}: {error}",
            file_name(path)
        ))
    })?;
    Ok(source.bytes().to_vec())
}

#[cfg(not(target_os = "linux"))]
fn bounded(path: &Path, bytes: usize) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let name = path
        .to_str()
        .filter(|_| path.is_absolute())
        .ok_or_else(|| err("Choose a local file with a valid absolute path."))?;
    let (source, metadata) = ddb_vfs::open_local_with_metadata(name)?;
    if metadata.len() > bytes as u64 {
        return Err(err("A selected legacy input exceeds its size limit."));
    }
    let mut data = Vec::new();
    source.take(bytes as u64 + 1).read_to_end(&mut data)?;
    if data.len() > bytes {
        return Err(err("A selected legacy input exceeds its size limit."));
    }
    Ok(data)
}

fn extension(path: &Path, wanted: &str) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case(wanted))
}

fn shown(text: &str) -> String {
    text.chars()
        .take(180)
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(shown)
        .unwrap_or_else(|| "Selected file".to_owned())
}

fn old_tab_name(config: Option<(&Path, &[u8])>, playlist: &Path) -> Option<String> {
    let (config, data) = config?;
    if playlist.parent()? != config.parent()?.join("playlists") {
        return None;
    }
    let number = playlist.file_stem()?.to_str()?.parse::<u32>().ok()?;
    let key = format!("playlist.tab.{number:05}");
    std::str::from_utf8(data)
        .ok()?
        .lines()
        .rev()
        .find_map(|line| {
            let (field, value) = line.split_once([' ', '\t'])?;
            let value = value.trim();
            (field == key
                && !value.is_empty()
                && value.len() <= 255
                && !value.chars().any(char::is_control))
            .then(|| value.to_owned())
        })
}

impl Wizard {
    pub fn new(preferences: PathBuf) -> Self {
        Self {
            preferences,
            stage: Mutex::default(),
        }
    }

    pub fn preview(&self, inputs: MigrationInputs) -> io::Result<MigrationPreview> {
        let mut stage = self
            .stage
            .lock()
            .map_err(|_| err("Migration preview is unavailable."))?;
        stage.pending = None;
        if inputs.playlists.len() > PLAYLIST_LIMIT {
            return Err(err("Choose at most 64 legacy playlists at a time."));
        }
        if inputs.config.is_none()
            && inputs.playlists.is_empty()
            && inputs.equalizer_preset.is_none()
        {
            return Err(err(
                "Choose a legacy config, playlist, or equalizer preset first.",
            ));
        }
        let config_path = inputs.config.map(|source| match source {
            LegacyConfigSource::File(path) => path,
            LegacyConfigSource::Profile(path) => path.join("config"),
        });
        if let Some(path) = &config_path {
            if path == &self.preferences {
                return Err(err(
                    "This is the current preferences file, not a legacy config.",
                ));
            }
        }
        let config = config_path
            .as_deref()
            .map(|path| bounded(path, CONFIG_BYTES))
            .transpose()?;
        let eq = inputs
            .equalizer_preset
            .as_deref()
            .map(|path| {
                if !extension(path, "ddbeq") {
                    return Err(err("Choose a DeaDBeeF .ddbeq preset."));
                }
                bounded(path, PRESET_BYTES)
            })
            .transpose()?;

        let mut left = PLAYLIST_BYTES;
        let mut storage = Vec::new();
        for path in &inputs.playlists {
            if !extension(path, "dbpl") {
                return Err(err("Choose local DeaDBeeF .dbpl files."));
            }
            let bytes = bounded(path, left)?;
            left -= bytes.len();
            storage.push(bytes);
        }
        let playlists: Vec<_> = inputs
            .playlists
            .iter()
            .zip(&storage)
            .map(|(path, bytes)| DbplInput { path, bytes })
            .collect();
        let mut parsed = migration::preview(Sources {
            config: config.as_deref(),
            playlists: &playlists,
            eq_preset: eq.as_deref(),
        })?;
        if let Some(source) = config_path.as_deref().zip(config.as_deref()) {
            for playlist in &mut parsed.playlists {
                if let Some(name) =
                    old_tab_name(Some(source), &inputs.playlists[playlist.source_index])
                {
                    playlist.name = name;
                }
            }
        }
        stage.next = stage
            .next
            .checked_add(1)
            .ok_or_else(|| err("Migration preview tickets are exhausted."))?;
        let response = dto(stage.next, &parsed, &inputs.playlists);
        stage.pending = Some((stage.next, parsed));
        Ok(response)
    }

    pub fn import_playlists(
        &self,
        player: &Player,
        ticket: u64,
        selected: Vec<usize>,
    ) -> io::Result<(Vec<String>, usize)> {
        if selected.is_empty() || selected.len() > PLAYLIST_LIMIT {
            return Err(err("Select one or more reviewed playlists."));
        }
        let state = self
            .stage
            .lock()
            .map_err(|_| err("Migration preview is unavailable."))?;
        let preview = captured(&state, ticket)?;
        let selection = Selection {
            playlists: selected.into_iter().collect(),
            ..Selection::default()
        };
        let current = player.snapshot();
        let plan = migration::plan(preview, &selection, &Preferences::default(), &current.tabs)
            .map_err(io::Error::other)?;
        let commit = player.apply_migration_playlists(&plan.new_playlists)?;
        let added = commit
            .added
            .iter()
            .filter_map(|row| {
                preview
                    .playlists
                    .iter()
                    .find(|existing| existing.source_index == row.source_index)
                    .map(|existing| shown(&existing.name))
            })
            .collect();
        Ok((
            added,
            plan.duplicate_playlists.len() + commit.already_present.len(),
        ))
    }

    pub fn apply_preferences(
        &self,
        ticket: u64,
        selected: Vec<PreferenceField>,
    ) -> io::Result<usize> {
        if selected.is_empty() || selected.len() > 6 {
            return Err(err("Select one or more reviewed preferences."));
        }
        if !cfg!(feature = "notifications")
            && selected.contains(&PreferenceField::DesktopNotifications)
        {
            return Err(err(
                "Desktop notifications were not compiled in this build.",
            ));
        }
        let state = self
            .stage
            .lock()
            .map_err(|_| err("Migration preview is unavailable."))?;
        let selection = Selection {
            preferences: selected.into_iter().collect(),
            ..Selection::default()
        };
        let current = Preferences::load(&self.preferences)?;
        let plan = migration::plan(captured(&state, ticket)?, &selection, &current, &[])
            .map_err(io::Error::other)?;
        if !plan.changed_preferences.is_empty() {
            plan.preferences.save(&self.preferences)?;
        }
        Ok(plan.changed_preferences.len())
    }
}

fn captured(state: &Stage, ticket: u64) -> io::Result<&Preview> {
    state
        .pending
        .as_ref()
        .filter(|(current, _)| *current == ticket)
        .map(|(_, preview)| preview)
        .ok_or_else(|| err("This preview expired. Preview the selected files again."))
}

fn dtype(kind: PreviewOnly) -> &'static str {
    match kind {
        PreviewOnly::RepeatAndShuffle => "Repeat and shuffle",
        PreviewOnly::TitleFormatting => "Title formatting",
        PreviewOnly::Columns => "Playlist and search columns",
        PreviewOnly::RawEqualizer => "Config equalizer",
        PreviewOnly::EqualizerPreset => "Equalizer preset",
    }
}

fn dto(ticket: u64, preview: &Preview, paths: &[PathBuf]) -> MigrationPreview {
    use PreferenceField::*;
    let prefs = &preview.preferences;
    let preferences = [
        (ResumePreviousSession, prefs.resume_last_session),
        (ResumeAlwaysPaused, prefs.resume_always_paused),
        (StopAfterTrackOnce, prefs.stop_after_track_once),
        (StopAfterQueueOnce, prefs.stop_after_queue_once),
        (StopAfterAlbumOnce, prefs.stop_after_album_once),
        (DesktopNotifications, prefs.notifications),
    ]
    .into_iter()
    .filter(|(field, _)| cfg!(feature = "notifications") || *field != DesktopNotifications)
    .filter_map(|(field, value)| value.map(|value| (field, value)))
    .collect();
    let playlists = preview
        .playlists
        .iter()
        .map(|playlist| MigrationPlaylist {
            source_index: playlist.source_index,
            name: shown(&playlist.name),
            file_name: file_name(&paths[playlist.source_index]),
            tracks: playlist.tracks.len(),
        })
        .collect();
    let warnings = preview
        .warnings
        .iter()
        .map(|warning| match warning {
            Warning::PreviewOnly(kind) => format!("{}: review only; not applied.", dtype(*kind)),
            Warning::IgnoredConfigRows(count) => {
                format!("{count} unsupported config rows were ignored.")
            }
            Warning::UnsupportedPreference(name) => {
                format!("Ignored an unsupported value for {name}.")
            }
            Warning::InvalidColumns(group) => format!("Could not read {group} column definitions."),
            Warning::InvalidColumn { group, index } => {
                format!("Ignored malformed {group} column {}.", index + 1)
            }
            Warning::UnsupportedEqualizerValue => {
                "Ignored an invalid equalizer config value.".into()
            }
            Warning::InvalidEqualizerPreset => "The selected equalizer preset is invalid.".into(),
            Warning::InvalidPlaylist(index) => {
                format!("Could not read playlist {}.", file_name(&paths[*index]))
            }
        })
        .collect();
    let mut review_only = Vec::new();
    if prefs.repeat.is_some() || prefs.shuffle.is_some() {
        review_only.push(format!(
            "Repeat: {:?}; shuffle: {:?}.",
            prefs.repeat, prefs.shuffle
        ));
    }
    for (label, tf) in [
        ("Playing window title", &prefs.titlebar_playing),
        ("Stopped window title", &prefs.titlebar_stopped),
        ("Group by", &prefs.playlist_group_by),
    ] {
        if let Some(tf) = tf {
            review_only.push(format!(
                "{label}: {} ({})",
                shown(&tf.source),
                if tf.syntax_accepted {
                    "parser accepts; rendering may differ"
                } else {
                    "syntax not accepted"
                }
            ));
        }
    }
    for (label, columns) in [
        ("Playlist", &preview.playlist_columns),
        ("Search", &preview.search_columns),
    ] {
        for col in columns {
            let details = col
                .format
                .as_ref()
                .map(|tf| format!(" · {}", shown(&tf.source)))
                .unwrap_or_default();
            review_only.push(format!(
                "{label} column: {} · {} px{details}",
                shown(&col.title),
                col.width
            ));
        }
    }
    if let Some(config) = &preview.config_eq {
        review_only.push(format!(
            "Config EQ: enabled {:?}; raw preamp {:?}; band values {:?}.",
            config.enabled, config.preamp, config.bands
        ));
    }
    if let Some(preset) = &preview.eq_preset {
        review_only.push(format!(
            "Preset EQ: preamp {} dB; 18 bands {:?} dB.",
            preset.preamp_db, preset.bands_db
        ));
    }
    MigrationPreview {
        ticket,
        playlists,
        preferences,
        warnings,
        review_only,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_gtk4::files::{FileControl, FileReply, FileRequest};

    fn playlist(relative_uri: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::from(*b"DBPL\x01\x02");
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&(relative_uri.len() as u16).to_le_bytes());
        bytes.extend_from_slice(relative_uri);
        bytes.extend_from_slice(&[0, 0, 0]);
        bytes.extend_from_slice(&884i32.to_le_bytes());
        bytes.extend_from_slice(&4419i32.to_le_bytes());
        bytes.extend_from_slice(&0.080f32.to_le_bytes());
        bytes.push(0);
        for value in [0.0f32, 1.0, 0.0, 1.0] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes());
        bytes
    }

    #[test]
    fn wizard_keeps_originals_applies_exact_separate_scopes_and_skips_replay() -> io::Result<()> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().join("legacy");
        std::fs::create_dir_all(root.join("playlists"))?;
        let config = root.join("config");
        let data = b"playlist.tab.00000 Imported Sessions\nresume_last_session 1\nresume_always_paused 1\nnotify.enable 0\neq.enable 1\n";
        std::fs::write(&config, data)?;
        let music = root.join("missing");
        let dbpl = root.join("playlists/0.dbpl");
        let source = playlist(b"../missing/synthetic.wav");
        std::fs::write(&dbpl, &source)?;
        let bad_input = root.join("playlists/invalid.dbpl");
        std::fs::write(&bad_input, b"DBPL")?;
        let preset = root.join("example.ddbeq");
        std::fs::write(&preset, "0\n".repeat(19))?;
        let current = temporary.path().join("rust/preferences.json");
        let mut baseline = Preferences::default();
        baseline.set(None, "resume_previous_session", false.into());
        baseline.set(None, "resume_paused", false.into());
        baseline.set(Some("desktop"), "notifications", true.into());
        baseline.set(Some("unrelated"), "setting", "keep me".into());
        baseline.save(&current)?;

        let player = std::sync::Arc::new(Player::new());
        let tab = player.snapshot().active.unwrap();
        player.apply(ddb_core::Command::Insert {
            tab,
            at: None,
            tracks: vec![ddb_playlist::uri_track("/synthetic/unrelated.wav")],
        })?;
        player.enqueue(&[player.snapshot().tabs[0].entries[0].id])?;
        let before = player.snapshot();
        let app = crate::files::GtkFiles::new(player.clone()).with_migration(current.clone());
        assert!(app.can_migrate_legacy());
        let ask = |request| app.execute(request).map_err(io::Error::other);
        let inputs = MigrationInputs {
            config: Some(LegacyConfigSource::Profile(root.clone())),
            playlists: vec![dbpl.clone(), bad_input],
            equalizer_preset: Some(preset),
        };
        let preview = || -> io::Result<_> {
            match ask(FileRequest::MigrationPreview(inputs.clone()))? {
                FileReply::MigrationPreview(preview) => Ok(preview),
                other => panic!("unexpected reply: {other:?}"),
            }
        };
        let preview1 = preview()?;
        assert_eq!(preview1.playlists.len(), 1);
        assert_eq!(preview1.playlists[0].name, "Imported Sessions");
        assert_eq!(preview1.playlists[0].tracks, 1);
        assert!(preview1
            .warnings
            .iter()
            .any(|notice| notice.contains("invalid.dbpl")));
        assert!(preview1
            .review_only
            .iter()
            .any(|section| section.contains("Preset EQ")));
        assert_eq!(Preferences::load(&current)?, baseline);
        assert_eq!(player.snapshot(), before);
        assert!(!music.exists());

        let preview2 = preview()?;
        let import = |ticket, index| {
            ask(FileRequest::MigrationImportPlaylists {
                ticket,
                selected: vec![index],
            })
        };
        assert!(import(preview1.ticket, 0).is_err());
        assert!(import(preview2.ticket, 1).is_err());
        let FileReply::MigrationPlaylistsImported {
            added,
            skipped_duplicate: 0,
        } = import(preview2.ticket, 0)?
        else {
            panic!("expected the exact playlist only");
        };
        assert_eq!(added, ["Imported Sessions"]);
        let after = player.snapshot();
        assert_eq!(after.active, before.active);
        assert_eq!(after.playhead, before.playhead);
        assert_eq!(after.queue, before.queue);
        assert_eq!(after.tabs[0], before.tabs[0]);
        assert_eq!(
            after.tabs[1].entries[0].track.key.uri,
            root.join("playlists/../missing/synthetic.wav")
                .to_str()
                .unwrap()
        );
        assert_eq!(after.tabs[1].entries[0].track.key.range.start, 884);
        assert_eq!(after.tabs[1].entries[0].track.key.range.end, Some(4420));
        assert_eq!(player.playlist_path(after.tabs[1].id), None);
        assert_eq!(Preferences::load(&current)?, baseline);

        let FileReply::MigrationPreferencesApplied { changed: 1 } =
            ask(FileRequest::MigrationApplyPreferences {
                ticket: preview2.ticket,
                selected: vec![PreferenceField::ResumePreviousSession],
            })?
        else {
            panic!("expected one opted-in preference to change");
        };
        baseline.set(None, "resume_previous_session", true.into());
        assert_eq!(Preferences::load(&current)?, baseline);
        assert_eq!(player.snapshot(), after);

        let FileReply::MigrationPlaylistsImported {
            added,
            skipped_duplicate: 1,
        } = import(preview()?.ticket, 0)?
        else {
            panic!("expected identical replay to skip the existing tab");
        };
        assert!(added.is_empty());
        assert_eq!(player.snapshot(), after);
        let session = temporary.path().join("rust/session.json");
        player.save_session(&session)?;
        let restored = Player::load_session(&session)?;
        assert_eq!(restored.snapshot().tabs, after.tabs);
        assert_eq!(restored.snapshot().queue, after.queue);
        assert_eq!(std::fs::read(config)?, data);
        assert_eq!(std::fs::read(dbpl)?, source);
        assert!(!music.exists());
        Ok(())
    }

    #[test]
    fn bounded_reader_refuses_oversized_and_special_sources() -> io::Result<()> {
        let temporary = tempfile::tempdir()?;
        let path = temporary.path().join("oversized");
        std::fs::File::create(&path)?.set_len(CONFIG_BYTES as u64 + 1)?;
        assert!(bounded(&path, CONFIG_BYTES).is_err());
        assert!(bounded(temporary.path(), CONFIG_BYTES).is_err());
        assert!(bounded(Path::new("relative-legacy-file"), CONFIG_BYTES).is_err());
        #[cfg(target_os = "linux")]
        {
            let source = temporary.path().join("real-file");
            std::fs::write(&source, b"legitimate contents")?;
            let alias = temporary.path().join("alias");
            std::os::unix::fs::symlink(&source, &alias)?;
            assert!(bounded(&alias, CONFIG_BYTES).is_err());
            assert_eq!(bounded(&source, CONFIG_BYTES)?, b"legitimate contents");
        }
        Ok(())
    }
}
