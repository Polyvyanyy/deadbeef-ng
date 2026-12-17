//! Read explicitly selected legacy inputs and commit independent migration scopes.
use crate::preferences::{set_window_title, window_title_value, window_titles};
use ddb_core::{
    config::Preferences,
    migration::{
        self, DbplInput, MigrationExtra, PreferenceField, Preview, PreviewOnly, Selection, Sources,
        Warning,
    },
    Control, LoopMode, Player, ShuffleMode,
};
use ddb_gtk4::{
    files::{
        LegacyConfigSource, MigrationInputs, MigrationPlaylist, MigrationPreview,
        MigrationWindowTitle,
    },
    window_title::{TitleFormats, WindowTitleMode},
};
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
    pending: Option<Pending>,
}

struct Pending {
    ticket: u64,
    preview: Preview,
    titles: Option<TitleStage>,
    config: Option<SourceWitness>,
    playlist_sources: Vec<SourceWitness>,
    equalizer_source: Option<SourceWitness>,
    preferences: Option<Preferences>,
    layout: Option<(PathBuf, Option<String>)>,
    modes: Option<(ShuffleMode, LoopMode)>,
    extras: std::collections::BTreeSet<MigrationExtra>,
}

struct SourceWitness {
    path: PathBuf,
    bytes: Vec<u8>,
}

impl SourceWitness {
    fn verify(&self, limit: usize) -> io::Result<()> {
        if bounded(&self.path, limit)? != self.bytes {
            return Err(err("The reviewed legacy file changed. Preview it again."));
        }
        Ok(())
    }
}

struct TitleStage {
    config: PathBuf,
    bytes: Vec<u8>,
    candidates: Vec<TitleCandidate>,
}

struct TitleCandidate {
    mode: WindowTitleMode,
    expression: String,
    previous: Option<serde_json::Value>,
}

const TITLE_MODES: [WindowTitleMode; 2] = [WindowTitleMode::Playing, WindowTitleMode::Stopped];

fn title_rows<'a>(
    bytes: &[u8],
    preview: &'a Preview,
) -> Vec<(MigrationWindowTitle, Option<&'a str>)> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        // Core preview already rejects non-UTF-8 configs.
        return Vec::new();
    };
    let keys = ["gtkui.titlebar_playing_tf", "gtkui.titlebar_stopped_tf"];
    let mut found = [(0usize, ""); 2];
    for line in text.trim_start_matches('\u{feff}').lines() {
        let line = line.trim_start_matches([' ', '\t']);
        let (key, expression) = line.split_once([' ', '\t']).unwrap_or((line, ""));
        if let Some(index) = keys.iter().position(|wanted| *wanted == key) {
            found[index].0 += 1;
            found[index].1 = expression.trim_start_matches([' ', '\t']);
        }
    }
    let parsed = [
        &preview.preferences.titlebar_playing,
        &preview.preferences.titlebar_stopped,
    ];
    TITLE_MODES
        .into_iter()
        .zip(found)
        .zip(parsed)
        .filter_map(|((mode, (count, display)), parsed)| {
            if count == 0 {
                return None;
            }
            let expression = parsed.as_ref().map(|tf| tf.source.as_str());
            let example = match (count, expression) {
                (1, Some(expression)) => mode.migration_example(expression),
                (1, None) => Err("Invalid legacy value; the current title is kept.".into()),
                _ => Err("Ambiguous: the legacy config defines this title more than once.".into()),
            };
            let candidate = expression.filter(|_| example.is_ok());
            Some((
                MigrationWindowTitle {
                    mode,
                    expression: candidate.map_or_else(|| shown(display), str::to_owned),
                    example,
                },
                candidate,
            ))
        })
        .collect()
}

fn err(reason: impl std::fmt::Display) -> io::Error {
    io::Error::other(reason.to_string())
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

    #[cfg(test)]
    pub fn preview(&self, inputs: MigrationInputs) -> io::Result<MigrationPreview> {
        self.preview_reviewed(inputs, &Player::new(), None)
    }

    pub fn preview_reviewed(
        &self,
        mut inputs: MigrationInputs,
        player: &Player,
        active_layout: Option<&Path>,
    ) -> io::Result<MigrationPreview> {
        let mut stage = self
            .stage
            .lock()
            .map_err(|_| err("Migration preview is unavailable."))?;
        stage.pending = None;
        if inputs.playlists.is_empty() {
            if let Some(LegacyConfigSource::Profile(profile)) = &inputs.config {
                match std::fs::read_dir(profile.join("playlists")) {
                    Ok(files) => {
                        for file in files.take(1024) {
                            let file = file?;
                            if file.file_type()?.is_file() && extension(&file.path(), "dbpl") {
                                inputs.playlists.push(file.path());
                            }
                        }
                        inputs.playlists.sort();
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
        }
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
        let mut response = dto(stage.next, &parsed, &inputs.playlists);
        let mut title_stage = None;
        if let Some((path, bytes)) = config_path.clone().zip(config.clone()) {
            let mut rows = title_rows(&bytes, &parsed);
            if rows.iter().any(|(_, candidate)| candidate.is_some()) {
                match Preferences::load(&self.preferences) {
                    Ok(current) => {
                        let candidates = rows
                            .iter()
                            .filter_map(|(row, text)| {
                                Some(TitleCandidate {
                                    mode: row.mode,
                                    expression: text.as_ref()?.to_string(),
                                    previous: window_title_value(&current, row.mode).cloned(),
                                })
                            })
                            .collect();
                        title_stage = Some(TitleStage {
                            config: path,
                            bytes,
                            candidates,
                        });
                    }
                    Err(_) => {
                        for (row, candidate) in &mut rows {
                            if candidate.is_some() {
                                row.example = Err("Cannot read the current title settings. Nothing can be transferred.".into());
                            }
                        }
                    }
                }
            }
            response.window_titles = rows.into_iter().map(|(row, _)| row).collect();
        }
        let preferences = Preferences::load(&self.preferences).ok();
        let layout = active_layout.and_then(|path| {
            ddb_core::config::load_active_layout(path)
                .ok()
                .map(|current| (path.to_owned(), current))
        });
        let current = player.snapshot();
        let modes = Some((current.shuffle, current.loop_mode));
        let mut extras = std::collections::BTreeSet::new();
        if let Some((_, before)) = &layout {
            for extra in [
                MigrationExtra::PlaylistColumns,
                MigrationExtra::PlaylistGrouping,
            ] {
                if legacy_layout_update(&parsed, before.as_deref(), extra).is_ok() {
                    extras.insert(extra);
                }
            }
        }
        if parsed.eq_preset.is_some()
            && preferences.as_ref().is_some_and(|value| {
                ddb_core::track_eq::GlobalSuperEq::from_preferences(value).is_ok()
            })
        {
            extras.insert(MigrationExtra::EqualizerPreset);
        }
        if parsed.preferences.shuffle.is_some() || parsed.preferences.repeat.is_some() {
            extras.insert(MigrationExtra::PlaybackModes);
        }
        response.applicable_extras = extras.iter().copied().collect();
        stage.pending = Some(Pending {
            ticket: stage.next,
            preview: parsed,
            titles: title_stage,
            config: config_path
                .zip(config)
                .map(|(path, bytes)| SourceWitness { path, bytes }),
            playlist_sources: inputs
                .playlists
                .into_iter()
                .zip(storage)
                .map(|(path, bytes)| SourceWitness { path, bytes })
                .collect(),
            equalizer_source: inputs
                .equalizer_preset
                .zip(eq)
                .map(|(path, bytes)| SourceWitness { path, bytes }),
            preferences,
            layout,
            modes,
            extras,
        });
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
        let reviewed = captured(&state, ticket)?;
        for &index in &selected {
            reviewed
                .playlist_sources
                .get(index)
                .ok_or_else(|| err("Unknown reviewed playlist."))?
                .verify(PLAYLIST_BYTES)?;
        }
        let preview = &reviewed.preview;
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
        let reviewed = captured(&state, ticket)?;
        reviewed
            .config
            .as_ref()
            .ok_or_else(|| err("No reviewed legacy config."))?
            .verify(CONFIG_BYTES)?;
        let baseline = reviewed
            .preferences
            .as_ref()
            .ok_or_else(|| err("Current preferences could not be reviewed."))?;
        for &field in &selection.preferences {
            let (component, key) = field.target();
            let get = |value: &Preferences| -> Option<serde_json::Value> {
                component
                    .map_or_else(
                        || value.core.get(key),
                        |name| value.components.get(name).and_then(|table| table.get(key)),
                    )
                    .cloned()
            };
            if get(&current) != get(baseline) {
                // Repeating a successfully applied scope is idempotent, but
                // never overwrite a different destination edited after review.
                let expected = migration::plan(&reviewed.preview, &selection, baseline, &[])
                    .map_err(io::Error::other)?
                    .preferences;
                if get(&current) != get(&expected) {
                    return Err(err("A selected preference changed after review."));
                }
            }
        }
        let plan = migration::plan(&reviewed.preview, &selection, &current, &[])
            .map_err(io::Error::other)?;
        if !plan.changed_preferences.is_empty() {
            plan.preferences.save(&self.preferences)?;
        }
        Ok(plan.changed_preferences.len())
    }

    pub fn apply_reviewed_extra(
        &self,
        player: &Player,
        ticket: u64,
        extra: MigrationExtra,
        active_layout: Option<&Path>,
    ) -> io::Result<()> {
        let mut state = self
            .stage
            .lock()
            .map_err(|_| err("Migration preview is unavailable."))?;
        let reviewed = captured(&state, ticket)?;
        if !reviewed.extras.contains(&extra) {
            return Err(err(
                "This migration scope was not reviewed or was already applied.",
            ));
        }
        match extra {
            MigrationExtra::PlaylistColumns | MigrationExtra::PlaylistGrouping => {
                reviewed
                    .config
                    .as_ref()
                    .ok_or_else(|| err("No reviewed legacy config."))?
                    .verify(CONFIG_BYTES)?;
                let (path, before) = reviewed
                    .layout
                    .as_ref()
                    .ok_or_else(|| err("No reviewed destination layout."))?;
                if active_layout != Some(path.as_path())
                    || ddb_core::config::load_active_layout(path)? != *before
                {
                    return Err(err("The destination layout changed after Preview."));
                }
                let bytes = legacy_layout_update(&reviewed.preview, before.as_deref(), extra)?;
                ddb_core::config::save_active_layout(
                    path,
                    std::str::from_utf8(&bytes).map_err(err)?,
                )?;
                // A following, separately confirmed scope in this preview
                // can build on the layout we just successfully published.
                if let Some((_, baseline)) = state
                    .pending
                    .as_mut()
                    .and_then(|pending| pending.layout.as_mut())
                {
                    *baseline = Some(String::from_utf8(bytes).map_err(err)?);
                }
            }
            MigrationExtra::EqualizerPreset => {
                reviewed
                    .equalizer_source
                    .as_ref()
                    .ok_or_else(|| err("No reviewed EQ preset."))?
                    .verify(PRESET_BYTES)?;
                let baseline = reviewed
                    .preferences
                    .as_ref()
                    .ok_or_else(|| err("No reviewed preferences."))?;
                let mut live = Preferences::load(&self.preferences)?;
                let live_eq = ddb_core::track_eq::GlobalSuperEq::from_preferences(&live)?;
                if live_eq != ddb_core::track_eq::GlobalSuperEq::from_preferences(baseline)? {
                    return Err(err("Current SuperEQ changed after Preview."));
                }
                let updated = ddb_core::track_eq::plan_legacy_super_eq(
                    live_eq,
                    &reviewed.preview,
                    ddb_core::track_eq::LegacySuperEqSelection::PresetFile,
                )?;
                updated.write_preferences(&mut live)?;
                live.save(&self.preferences)?;
            }
            MigrationExtra::PlaybackModes => {
                reviewed
                    .config
                    .as_ref()
                    .ok_or_else(|| err("No reviewed legacy config."))?
                    .verify(CONFIG_BYTES)?;
                let expected = reviewed
                    .modes
                    .ok_or_else(|| err("No reviewed playback modes."))?;
                player.apply_reviewed_migration_modes(
                    expected,
                    reviewed.preview.preferences.shuffle,
                    reviewed.preview.preferences.repeat,
                )?;
            }
        }
        if let Some(pending) = state.pending.as_mut() {
            pending.extras.remove(&extra);
        }
        Ok(())
    }

    pub fn apply_window_titles(
        &self,
        ticket: u64,
        selected: Vec<WindowTitleMode>,
    ) -> io::Result<(TitleFormats, Vec<WindowTitleMode>)> {
        if selected.is_empty()
            || selected.len() > TITLE_MODES.len()
            || (selected.len() == 2 && selected[0] == selected[1])
        {
            return Err(err("Select the reviewed title or titles to transfer."));
        }
        let mut state = self
            .stage
            .lock()
            .map_err(|_| err("Migration preview is unavailable."))?;
        let titles = captured(&state, ticket)?.titles.as_ref().ok_or_else(|| {
            err("No transferable window titles. Preview the selected config again.")
        })?;
        let candidates = selected
            .into_iter()
            .map(|mode| {
                titles
                    .candidates
                    .iter()
                    .find(|candidate| candidate.mode == mode)
                    .ok_or_else(|| {
                        err(format!(
                            "{} cannot be transferred from this preview.",
                            mode.label()
                        ))
                    })
            })
            .collect::<io::Result<Vec<_>>>()?;
        if bounded(&titles.config, CONFIG_BYTES)? != titles.bytes {
            return Err(err(
                "The legacy config changed after Preview. Preview it again before applying.",
            ));
        }

        let mut current = Preferences::load(&self.preferences)?;
        let mut changed = Vec::new();
        for candidate in candidates {
            let previous = window_title_value(&current, candidate.mode);
            if previous != candidate.previous.as_ref() {
                return Err(err(format!(
                    "{} changed after Preview. Review it again before applying.",
                    candidate.mode.label()
                )));
            }
            candidate
                .mode
                .migration_example(&candidate.expression)
                .map_err(err)?;
            if previous.and_then(serde_json::Value::as_str) != Some(candidate.expression.as_str()) {
                set_window_title(&mut current, candidate.mode, candidate.expression.clone());
                changed.push(candidate.mode);
            }
        }
        if !changed.is_empty() {
            current.save(&self.preferences)?;
        }
        // The title permission expires on success; playlist/ordinary preference
        // actions still have their own exact choices in the same preview.
        if let Some(pending) = &mut state.pending {
            pending.titles = None;
        }
        Ok((window_titles(&current), changed))
    }
}

fn legacy_layout_update(
    preview: &Preview,
    before: Option<&str>,
    extra: MigrationExtra,
) -> io::Result<Vec<u8>> {
    use ddb_gtk4::{
        layout::{Kind, Layout, Node, Preset},
        playlist::{Column, Grouping, PlaylistSettings},
    };
    fn find(node: &mut Node) -> Option<&mut Kind> {
        match &mut node.kind {
            Kind::Split { children, .. } => children.iter_mut().find_map(find),
            Kind::Tabs { children } => children.iter_mut().find_map(find),
            kind @ (Kind::Playlist | Kind::PlaylistColumns { .. }) => Some(kind),
            _ => None,
        }
    }
    let mut layout = before.map_or_else(
        || Ok(Layout::preset(Preset::Classic)),
        |json| Layout::from_json(json.as_bytes()).map_err(err),
    )?;
    let node =
        find(&mut layout.root).ok_or_else(|| err("The destination layout has no playlist."))?;
    let mut settings = match node {
        Kind::PlaylistColumns { settings } => settings.clone(),
        _ => PlaylistSettings::default(),
    };
    match extra {
        MigrationExtra::PlaylistColumns => {
            if preview.playlist_columns.is_empty()
                || preview.warnings.iter().any(|warning| {
                    matches!(
                        warning,
                        Warning::InvalidColumns("gtkui.columns.playlist")
                            | Warning::InvalidColumn {
                                group: "gtkui.columns.playlist",
                                ..
                            }
                    )
                })
            {
                return Err(err(
                    "The reviewed legacy playlist columns are missing or invalid.",
                ));
            }
            settings.columns = preview
                .playlist_columns
                .iter()
                // The old album/track artwork widgets have no one-to-one
                // destination column. They are reported, not repurposed.
                .filter(|legacy| !matches!(legacy.legacy_id, 8 | 10))
                .map(|legacy| {
                    // Public DeaDBeeF pl_column_t IDs: 0 number, 1 playing.
                    let playing = legacy.legacy_id == 1;
                    let format = match legacy.legacy_id {
                        0 => "%list_index%".to_owned(),
                        1 => String::new(),
                        _ => legacy
                            .format
                            .as_ref()
                            .filter(|format| format.syntax_accepted)
                            .map(|format| format.source.clone())
                            .ok_or_else(|| {
                                err("This legacy column has no transferable title format.")
                            })?,
                    };
                    let sort_format = legacy
                        .sort_format
                        .as_ref()
                        .map(|sort| {
                            if sort.syntax_accepted {
                                Ok(sort.source.clone())
                            } else {
                                Err(err("A reviewed legacy sort format is unsupported."))
                            }
                        })
                        .transpose()?;
                    Ok(Column {
                        title: legacy.title.clone(),
                        format,
                        sort_format,
                        playback_marker: playing,
                        right_aligned: legacy.alignment == Some(1),
                        center_aligned: legacy.alignment == Some(2),
                        expand: false,
                        width_chars: Some((legacy.width / 8).clamp(1, 64) as u8),
                        lock_width: false,
                        lock_sorting: false,
                    })
                })
                .collect::<io::Result<_>>()?;
        }
        MigrationExtra::PlaylistGrouping => {
            let tf = preview
                .preferences
                .playlist_group_by
                .as_ref()
                .filter(|tf| tf.syntax_accepted)
                .ok_or_else(|| err("There is no transferable playlist grouping."))?;
            settings.grouping = Some(Grouping {
                key: tf.source.clone(),
                label: tf.source.clone(),
            });
            settings.grouped = true;
        }
        _ => return Err(err("This is not a layout migration scope.")),
    }
    *node = Kind::PlaylistColumns { settings };
    layout.to_json().map_err(err)
}

fn captured(state: &Stage, ticket: u64) -> io::Result<&Pending> {
    state
        .pending
        .as_ref()
        .filter(|current| current.ticket == ticket)
        .ok_or_else(|| err("This preview expired. Preview the selected files again."))
}

fn dtype(kind: PreviewOnly) -> &'static str {
    match kind {
        PreviewOnly::RepeatAndShuffle => "Repeat and shuffle",
        PreviewOnly::TitleFormatting => "Playlist grouping",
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
        .filter(|warning| {
            !matches!(warning, Warning::PreviewOnly(PreviewOnly::TitleFormatting))
                || prefs.playlist_group_by.is_some()
        })
        .map(|warning| match warning {
            Warning::PreviewOnly(PreviewOnly::RawEqualizer) =>
                "Raw legacy EQ calibration is review-only; a reviewed preset file can be transferred.".into(),
            Warning::PreviewOnly(kind) => format!("{}: only the explicitly selected compatible settings can transfer.", dtype(*kind)),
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
    if preview
        .playlist_columns
        .iter()
        .any(|column| matches!(column.legacy_id, 8 | 10))
    {
        review_only
            .push("Legacy artwork columns have no matching destination and are skipped.".into());
    }
    if prefs.repeat.is_some() || prefs.shuffle.is_some() {
        review_only.push(format!(
            "Repeat: {:?}; shuffle: {:?}.",
            prefs.repeat, prefs.shuffle
        ));
    }
    if let Some(grouping) = &prefs.playlist_group_by {
        review_only.push(format!(
            "Group by: {} ({})",
            shown(&grouping.source),
            if grouping.syntax_accepted {
                "parser accepts; rendering may differ"
            } else {
                "syntax not accepted"
            }
        ));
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
        window_titles: Vec::new(),
        warnings,
        review_only,
        applicable_extras: Vec::new(),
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
    fn wizard_window_titles_apply_only_checked_exact_scope_and_refuse_stale_reviews(
    ) -> io::Result<()> {
        use WindowTitleMode::{Playing, Stopped};
        let dir = tempfile::tempdir()?;
        let config = dir.path().join("config");
        let target = dir.path().join("preferences.json");
        let legacy_playing = "$if(%ispaused%,PAUSED,PLAY): %artist% / %title%";
        let legacy_stopped = "LEGACY: %_playlist_name%";
        let config_text = format!(
            "gtkui.titlebar_playing_tf {legacy_playing}\ngtkui.titlebar_stopped_tf {legacy_stopped}\n\
             gtkui.playlist.group_by_tf %album%\neq.enable 1\nresume_last_session 1\n"
        );
        std::fs::write(&config, &config_text)?;
        let mut baseline = Preferences::default();
        set_window_title(&mut baseline, Playing, "Current playing".into());
        set_window_title(&mut baseline, Stopped, "Current stopped".into());
        baseline.set(Some("unrelated"), "preserve", true.into());
        baseline.save(&target)?;
        let original = std::fs::read(&target)?;

        let player = std::sync::Arc::new(Player::new());
        let snapshot = player.snapshot();
        let app = crate::files::GtkFiles::new(player.clone()).with_migration(target.clone());
        let ask = |request| app.execute(request).map_err(io::Error::other);
        let preview = || -> io::Result<_> {
            let inputs = MigrationInputs {
                config: Some(LegacyConfigSource::File(config.clone())),
                ..MigrationInputs::default()
            };
            let FileReply::MigrationPreview(preview) = ask(FileRequest::MigrationPreview(inputs))?
            else {
                panic!("expected a migration preview");
            };
            Ok(preview)
        };
        let apply =
            |ticket, selected| ask(FileRequest::MigrationApplyWindowTitles { ticket, selected });
        let first = preview()?;
        assert_eq!(first.window_titles.len(), 2);
        assert_eq!(first.window_titles[0].expression, legacy_playing);
        let example = first.window_titles[0].example.as_ref().unwrap();
        assert!(example.contains("PLAY: Sample Artist / Sample Track"));
        assert!(example.contains("PAUSED: Sample Artist / Sample Track"));
        assert_eq!(
            first.window_titles[1].example.as_deref().unwrap(),
            "LEGACY: Example Playlist",
        );
        assert!(first
            .review_only
            .iter()
            .any(|row| row.starts_with("Group by")));
        assert!(first
            .review_only
            .iter()
            .any(|row| row.starts_with("Config EQ")));
        assert!(!first
            .review_only
            .iter()
            .any(|row| row.contains(legacy_playing)));
        assert_eq!(std::fs::read(&target)?, original);
        assert!(apply(first.ticket, vec![]).is_err());
        assert!(apply(first.ticket, vec![Playing, Playing]).is_err());

        let second = preview()?;
        assert!(apply(first.ticket, vec![Playing]).is_err());
        std::fs::write(&config, format!("{config_text}# file changed\n"))?;
        assert!(apply(second.ticket, vec![Playing])
            .unwrap_err()
            .to_string()
            .contains("legacy config changed"));
        assert_eq!(std::fs::read(&target)?, original);
        std::fs::write(&config, &config_text)?;

        let third = preview()?;
        let mut external = baseline.clone();
        set_window_title(&mut external, Stopped, "Edited after Preview".into());
        external.save(&target)?;
        let concurrent = std::fs::read(&target)?;
        assert!(apply(third.ticket, vec![Playing, Stopped])
            .unwrap_err()
            .to_string()
            .contains("changed after Preview"));
        assert_eq!(
            std::fs::read(&target)?,
            concurrent,
            "no partial commit of first valid field"
        );

        let FileReply::MigrationWindowTitlesApplied { titles, changed } =
            apply(third.ticket, vec![Playing])?
        else {
            panic!("expected a typed result");
        };
        assert_eq!(changed, [Playing]);
        assert_eq!(titles.playing, legacy_playing);
        assert_eq!(titles.stopped, "Edited after Preview");
        set_window_title(&mut external, Playing, legacy_playing.into());
        assert_eq!(Preferences::load(&target)?, external);
        assert_eq!(player.snapshot(), snapshot);
        assert_eq!(std::fs::read_to_string(&config)?, config_text);
        let saved = std::fs::read(&target)?;
        assert!(apply(third.ticket, vec![Stopped]).is_err());
        let no_op = preview()?;
        assert!(matches!(
            apply(no_op.ticket, vec![Playing])?,
            FileReply::MigrationWindowTitlesApplied {changed, ..} if changed.is_empty()
        ));
        assert_eq!(std::fs::read(&target)?, saved);
        Ok(())
    }

    #[test]
    fn wizard_window_titles_reject_blanks_ambiguous_keys_and_unavailable_context() -> io::Result<()>
    {
        use WindowTitleMode::{Playing, Stopped};
        let dir = tempfile::tempdir()?;
        let config = dir.path().join("config");
        let target = dir.path().join("preferences.json");
        let wizard = Wizard::new(target.clone());
        let baseline = br#"{"version":1,"core":{},"components":{"window_titles":{"playing":"Existing","stopped":42}}}"#;
        std::fs::write(&target, baseline)?;
        for (data, mode, diagnostic) in [
            ("gtkui.titlebar_playing_tf \t\n", Playing, "Blank"),
            (
                "gtkui.titlebar_playing_tf %title%\ngtkui.titlebar_playing_tf %title%\n",
                Playing,
                "Ambiguous",
            ),
            (
                "gtkui.titlebar_stopped_tf %title%\n",
                Stopped,
                "unavailable",
            ),
            (
                "gtkui.titlebar_playing_tf $not_supported(%artist%)\n",
                Playing,
                "unsupported",
            ),
            (
                "gtkui.titlebar_stopped_tf $if(%_playlist_name%,\n",
                Stopped,
                "invalid expression",
            ),
            (
                "gtkui.titlebar_playing_tf \0bad\n",
                Playing,
                "Invalid legacy value",
            ),
        ] {
            std::fs::write(&config, data)?;
            let preview = wizard.preview(MigrationInputs {
                config: Some(LegacyConfigSource::File(config.clone())),
                ..MigrationInputs::default()
            })?;
            assert_eq!(preview.window_titles.len(), 1);
            let row = &preview.window_titles[0];
            assert_eq!(row.mode, mode);
            assert!(
                row.example.as_ref().unwrap_err().contains(diagnostic),
                "{row:?}"
            );
            assert!(wizard
                .apply_window_titles(preview.ticket, vec![mode])
                .is_err());
            assert_eq!(std::fs::read(&target)?, baseline);
            assert_eq!(std::fs::read_to_string(&config)?, data);
        }
        // Do not validate/rewrite the unchecked raw value, even if it is invalid.
        std::fs::write(&config, "gtkui.titlebar_playing_tf %title%\n")?;
        let one = wizard.preview(MigrationInputs {
            config: Some(LegacyConfigSource::File(config)),
            ..MigrationInputs::default()
        })?;
        assert!(wizard
            .apply_window_titles(one.ticket, vec![Playing, Stopped])
            .is_err());
        assert_eq!(std::fs::read(&target)?, baseline);
        assert!(wizard
            .apply_window_titles(one.ticket, vec![Playing])
            .is_ok());
        assert_eq!(
            Preferences::load(&target)?.components["window_titles"]["stopped"],
            42
        );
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
