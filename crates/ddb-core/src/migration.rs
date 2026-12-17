//! Read-only preview and planning for explicitly supplied DeaDBeeF migration inputs.
use crate::{tf, LoopMode, ShuffleMode};
use ddb_plugin_api::{PlaylistFormat, PlaylistId, Track};
use std::{collections::BTreeMap, io, path::Path};

mod plan;
pub use plan::{plan, ApplyPlan, PlanError, PreferenceField, Selection};

const CONFIG_LIMIT: usize = 512 * 1024;
/// Maximum byte count for an explicitly selected legacy equalizer preset.
pub const LEGACY_EQ_PRESET_MAX_BYTES: usize = 4096;
pub(crate) const PLAYLIST_LIMIT: usize = 64;
const PLAYLIST_BYTES_LIMIT: usize = 32 * 1024 * 1024;
const COLUMN_LIMIT: usize = 128;

#[derive(Clone, Copy, Debug)]
pub struct DbplInput<'a> {
    /// Absolute, local filename used as the base for relative media references.
    /// The preview does not open this path or any media referenced in the playlist.
    pub path: &'a Path,
    pub bytes: &'a [u8],
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Sources<'a> {
    pub config: Option<&'a [u8]>,
    pub playlists: &'a [DbplInput<'a>],
    /// A DeaDBeeF .ddbeq preset: 18 band gains followed by the preamp.
    pub eq_preset: Option<&'a [u8]>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Preview {
    pub preferences: LegacyPreferences,
    pub playlist_columns: Vec<Column>,
    pub search_columns: Vec<Column>,
    pub playlists: Vec<ImportedPlaylist>,
    pub config_eq: Option<ConfigEqualizer>,
    pub eq_preset: Option<EqualizerPreset>,
    pub warnings: Vec<Warning>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LegacyPreferences {
    pub resume_last_session: Option<bool>,
    pub resume_always_paused: Option<bool>,
    pub stop_after_track_once: Option<bool>,
    pub stop_after_queue_once: Option<bool>,
    pub stop_after_album_once: Option<bool>,
    pub notifications: Option<bool>,
    pub repeat: Option<LoopMode>,
    pub shuffle: Option<ShuffleMode>,
    pub titlebar_playing: Option<TitleFormat>,
    pub titlebar_stopped: Option<TitleFormat>,
    pub playlist_group_by: Option<TitleFormat>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TitleFormat {
    pub source: String,
    /// Accepted by the current parser; this does not guarantee identical rendering.
    pub syntax_accepted: bool,
}

impl TitleFormat {
    /// Compile the staged source for a sample in the destination's actual context.
    ///
    /// The caller should preview the result and get explicit approval before
    /// changing settings. Parsing does not guarantee equivalent rendering:
    /// for example, an unsupported function can render empty text.
    pub fn compile(&self) -> io::Result<tf::Program> {
        tf::Program::compile(&self.source)
    }

    /// Inspect the compiled expression for migration review, independent of
    /// whether a particular sample would use these fields or branches.
    /// Missing inputs must be facts about the destination, not one sample's
    /// missing tags. A successful, warning-free review is not a parity promise.
    pub fn diagnostics(&self, unavailable: &[tf::ContextInput]) -> io::Result<tf::Diagnostics> {
        Ok(self.compile()?.diagnostics(unavailable))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    pub title: String,
    pub legacy_id: i32,
    pub width: u32,
    pub alignment: Option<i32>,
    pub format: Option<TitleFormat>,
    pub sort_format: Option<TitleFormat>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportedPlaylist {
    /// Index of the explicitly supplied source; the preview does not bind a save target.
    pub source_index: usize,
    pub name: String,
    pub tracks: Vec<Track>,
}

impl ImportedPlaylist {
    pub(crate) fn matches_tab(&self, tab: &crate::TabSnapshot) -> bool {
        tab.title == self.name
            && tab.entries.len() == self.tracks.len()
            && tab
                .entries
                .iter()
                .zip(&self.tracks)
                .all(|(row, track)| row.track.as_ref() == track)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ImportedTab {
    pub source_index: usize,
    pub tab: PlaylistId,
}

/// Outcome of committing the new playlist tabs, independent of settings.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PlaylistCommit {
    pub added: Vec<ImportedTab>,
    /// Sources identical to a live tab or an earlier addition in this batch.
    pub already_present: Vec<usize>,
}

/// Raw legacy config values. Older releases used different gain calibration;
/// previewing these values does not decide any conversion or turn on the EQ.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConfigEqualizer {
    pub enabled: Option<bool>,
    pub preamp: Option<f32>,
    pub bands: [Option<f32>; 18],
}

#[derive(Clone, Debug, PartialEq)]
pub struct EqualizerPreset {
    pub preamp_db: f64,
    pub bands_db: [f64; 18],
}

/// The explicitly chosen legacy graphic equalizer file format. This is
/// not the old player's raw configuration or its saved DSP chain.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EqualizerPresetFormat {
    /// .ddbeq: 18 decimal dB bands followed by a decimal preamp.
    DeaDBeeF,
    /// .feq as imported by the old player: 18 integer dB bands, preamp 0 dB.
    Foobar2000,
}

/// An independently reviewed, single-destination legacy import.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum MigrationExtra {
    PlaylistColumns,
    PlaylistGrouping,
    EqualizerPreset,
    PlaybackModes,
}

impl MigrationExtra {
    pub const fn label(self) -> &'static str {
        match self {
            Self::PlaylistColumns => "Playlist columns",
            Self::PlaylistGrouping => "Playlist grouping",
            Self::EqualizerPreset => "SuperEQ preset",
            Self::PlaybackModes => "Repeat and shuffle modes",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PreviewOnly {
    RepeatAndShuffle,
    TitleFormatting,
    Columns,
    RawEqualizer,
    EqualizerPreset,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Warning {
    /// Available for comparison, but not eligible for this settings plan.
    PreviewOnly(PreviewOnly),
    IgnoredConfigRows(usize),
    UnsupportedPreference(&'static str),
    InvalidColumns(&'static str),
    InvalidColumn {
        group: &'static str,
        index: usize,
    },
    UnsupportedEqualizerValue,
    InvalidEqualizerPreset,
    InvalidPlaylist(usize),
}

const SETTING_KEYS: &[&str] = &[
    "resume_last_session",
    "resume_always_paused",
    "playlist.stop_after_current_reset",
    "playlist.stop_after_queue_reset",
    "playlist.stop_after_album_reset",
    "notify.enable",
    "playback.loop",
    "playback.order",
    "gtkui.titlebar_playing_tf",
    "gtkui.titlebar_stopped_tf",
    "gtkui.playlist.group_by_tf",
    "gtkui.columns.playlist",
    "gtkui.columns.search",
    "eq.enable",
    "eq.preamp",
];

/// Build a staged preview from caller-supplied bytes, without reading or writing files,
/// loading plugins, starting playback or changing any current configuration.
pub fn preview(sources: Sources<'_>) -> io::Result<Preview> {
    if sources.config.is_some_and(|data| data.len() > CONFIG_LIMIT)
        || sources
            .eq_preset
            .is_some_and(|data| data.len() > LEGACY_EQ_PRESET_MAX_BYTES)
        || sources.playlists.len() > PLAYLIST_LIMIT
        || sources
            .playlists
            .iter()
            .fold(0usize, |total, src| total.saturating_add(src.bytes.len()))
            > PLAYLIST_BYTES_LIMIT
    {
        return Err(invalid("legacy migration input exceeds its size limit"));
    }
    let mut staged = Preview::default();
    if let Some(data) = sources.config {
        let text = std::str::from_utf8(data).map_err(|_| invalid("legacy config is not UTF-8"))?;
        parse_config(text, &mut staged);
    }
    if let Some(data) = sources.eq_preset {
        staged.eq_preset = parse_equalizer_preset(data, EqualizerPresetFormat::DeaDBeeF).ok();
        if staged.eq_preset.is_none() {
            staged.warnings.push(Warning::InvalidEqualizerPreset);
        } else {
            staged
                .warnings
                .push(Warning::PreviewOnly(PreviewOnly::EqualizerPreset));
        }
    }
    for (source_index, input) in sources.playlists.iter().enumerate() {
        let parsed = input
            .path
            .to_str()
            .filter(|_| input.path.is_absolute())
            .and_then(|origin| ddb_playlist::Format::Dbpl.import(input.bytes, origin).ok());
        if let Some(tracks) = parsed {
            let name = input
                .path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("Playlist")
                .to_owned();
            staged.playlists.push(ImportedPlaylist {
                source_index,
                name,
                tracks,
            });
        } else {
            staged.warnings.push(Warning::InvalidPlaylist(source_index));
        }
    }
    Ok(staged)
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

fn parse_config(text: &str, staged: &mut Preview) {
    let mut values = BTreeMap::new();
    let mut ignored = 0;
    for line in text.trim_start_matches('\u{feff}').lines() {
        let line = line.trim_start_matches([' ', '\t']);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (field, value) = line.split_once([' ', '\t']).unwrap_or((line, ""));
        let is_eq_band = field
            .strip_prefix("eq.band")
            .and_then(|index| index.parse::<usize>().ok())
            .is_some_and(|index| index < 18);
        if (SETTING_KEYS.contains(&field) || is_eq_band) && !value.contains('\0') {
            let value = match field {
                "gtkui.titlebar_playing_tf"
                | "gtkui.titlebar_stopped_tf"
                | "gtkui.playlist.group_by_tf" => value.trim_start_matches([' ', '\t']),
                _ => value.trim(),
            };
            values.insert(field, value);
        } else {
            ignored += 1;
        }
    }
    if ignored != 0 {
        staged.warnings.push(Warning::IgnoredConfigRows(ignored));
    }

    let warnings = &mut staged.warnings;
    staged.preferences = LegacyPreferences {
        resume_last_session: read_value(&values, warnings, "resume_last_session", flag),
        resume_always_paused: read_value(&values, warnings, "resume_always_paused", flag),
        stop_after_track_once: read_value(
            &values,
            warnings,
            "playlist.stop_after_current_reset",
            flag,
        ),
        stop_after_queue_once: read_value(
            &values,
            warnings,
            "playlist.stop_after_queue_reset",
            flag,
        ),
        stop_after_album_once: read_value(
            &values,
            warnings,
            "playlist.stop_after_album_reset",
            flag,
        ),
        notifications: read_value(&values, warnings, "notify.enable", flag),
        repeat: read_value(&values, warnings, "playback.loop", |value| match value {
            "0" => Some(LoopMode::Playlist),
            "1" => Some(LoopMode::None),
            "2" => Some(LoopMode::Track),
            _ => None,
        }),
        shuffle: read_value(&values, warnings, "playback.order", |value| match value {
            "0" => Some(ShuffleMode::None),
            "1" => Some(ShuffleMode::Tracks),
            "2" => Some(ShuffleMode::RandomTracks),
            "3" => Some(ShuffleMode::Albums),
            _ => None,
        }),
        titlebar_playing: values
            .get("gtkui.titlebar_playing_tf")
            .copied()
            .map(title_format),
        titlebar_stopped: values
            .get("gtkui.titlebar_stopped_tf")
            .copied()
            .map(title_format),
        playlist_group_by: values
            .get("gtkui.playlist.group_by_tf")
            .copied()
            .map(title_format),
    };
    staged.playlist_columns = columns(&values, warnings, "gtkui.columns.playlist");
    staged.search_columns = columns(&values, warnings, "gtkui.columns.search");
    if values.keys().any(|field| field.starts_with("eq.")) {
        let enabled = read_value(&values, warnings, "eq.enable", flag);
        let preamp = read_value(&values, warnings, "eq.preamp", gain);
        let mut bands = [None; 18];
        for (index, band) in bands.iter_mut().enumerate() {
            if let Some(value) = values.get(format!("eq.band{index}").as_str()) {
                *band = gain(value);
                if band.is_none() {
                    warnings.push(Warning::UnsupportedEqualizerValue);
                }
            }
        }
        staged.config_eq = Some(ConfigEqualizer {
            enabled,
            preamp,
            bands,
        });
        warnings.push(Warning::PreviewOnly(PreviewOnly::RawEqualizer));
    }
    let prefs = &staged.preferences;
    if prefs.repeat.is_some() || prefs.shuffle.is_some() {
        warnings.push(Warning::PreviewOnly(PreviewOnly::RepeatAndShuffle));
    }
    if prefs.titlebar_playing.is_some()
        || prefs.titlebar_stopped.is_some()
        || prefs.playlist_group_by.is_some()
    {
        warnings.push(Warning::PreviewOnly(PreviewOnly::TitleFormatting));
    }
    if !staged.playlist_columns.is_empty() || !staged.search_columns.is_empty() {
        warnings.push(Warning::PreviewOnly(PreviewOnly::Columns));
    }
}

fn flag(value: &str) -> Option<bool> {
    match value {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}

fn read_value<T>(
    values: &BTreeMap<&str, &str>,
    warnings: &mut Vec<Warning>,
    key: &'static str,
    parse: impl FnOnce(&str) -> Option<T>,
) -> Option<T> {
    let parsed = parse(values.get(key)?);
    if parsed.is_none() {
        warnings.push(Warning::UnsupportedPreference(key));
    }
    parsed
}

fn title_format(source: &str) -> TitleFormat {
    TitleFormat {
        source: source.to_owned(),
        syntax_accepted: tf::Program::compile(source).is_ok(),
    }
}

fn columns(
    values: &BTreeMap<&str, &str>,
    warnings: &mut Vec<Warning>,
    key: &'static str,
) -> Vec<Column> {
    let Some(text) = values.get(key) else {
        return Vec::new();
    };
    let Ok(rows) = serde_json::from_str::<Vec<serde_json::Value>>(text) else {
        warnings.push(Warning::InvalidColumns(key));
        return Vec::new();
    };
    if rows.len() > COLUMN_LIMIT {
        warnings.push(Warning::InvalidColumns(key));
        return Vec::new();
    }
    rows.iter()
        .enumerate()
        .filter_map(|(index, row)| {
            let parsed = column(row);
            if parsed.is_none() {
                warnings.push(Warning::InvalidColumn { group: key, index });
            }
            parsed
        })
        .collect()
}

fn column(row: &serde_json::Value) -> Option<Column> {
    let number = |name| {
        let value = row.get(name)?;
        value.as_i64().or_else(|| value.as_str()?.parse().ok())
    };
    let expression = |name| {
        row.get(name)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
            .map(title_format)
    };
    let width = number("size").filter(|width| (1..=8192).contains(width))? as u32;
    Some(Column {
        title: row.get("title")?.as_str()?.to_owned(),
        legacy_id: i32::try_from(number("id")?).ok()?,
        width,
        alignment: number("align").and_then(|align| i32::try_from(align).ok()),
        format: expression("format"),
        sort_format: expression("sort_format"),
    })
}

fn gain(value: &str) -> Option<f32> {
    value
        .trim()
        .parse::<f32>()
        .ok()
        .filter(|gain| gain.is_finite() && gain.abs() <= 120.0)
}

/// Parse a bounded, explicitly selected preset without changing configuration
/// or DSP. Legacy preview values need not fit the current DSP slider limits.
/// Reject malformed/trailing fields rather than partially applying a preset.
pub fn parse_equalizer_preset(
    data: &[u8],
    format: EqualizerPresetFormat,
) -> io::Result<EqualizerPreset> {
    if data.len() > LEGACY_EQ_PRESET_MAX_BYTES {
        return Err(invalid("legacy equalizer preset exceeds its size limit"));
    }
    let text =
        std::str::from_utf8(data).map_err(|_| invalid("legacy equalizer preset is not UTF-8"))?;
    let mut values = text.trim().lines().map(|line| match format {
        EqualizerPresetFormat::DeaDBeeF => line
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|gain| gain.is_finite() && gain.abs() <= 120.0),
        EqualizerPresetFormat::Foobar2000 => line
            .trim()
            .parse::<i16>()
            .ok()
            .filter(|value| (-120..=120).contains(value))
            .map(f64::from),
    });
    let mut bands_db = [0.0; 18];
    for gain_db in &mut bands_db {
        *gain_db = values
            .next()
            .flatten()
            .ok_or_else(|| invalid("legacy equalizer preset requires 18 valid band gains"))?;
    }
    let preamp_db = match format {
        EqualizerPresetFormat::DeaDBeeF => values.next().flatten().ok_or_else(|| {
            invalid("DeaDBeeF preset requires a valid preamp after its band gains")
        })?,
        EqualizerPresetFormat::Foobar2000 => 0.0,
    };
    if values.next().is_some() {
        return Err(invalid("legacy equalizer preset has trailing values"));
    }
    Ok(EqualizerPreset {
        preamp_db,
        bands_db,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_foobar_preset_matches_the_legacy_gtk_band_order_and_neutral_preamp() -> io::Result<()>
    {
        use crate::track_eq::{GlobalSuperEq, SuperEqPreset};

        let gains: [i16; 18] = [
            -60, -20, -12, -9, -8, -7, -6, -5, -4, 0, 1, 2, 4, 6, 8, 10, 12, 24,
        ];
        let data = gains
            .iter()
            .map(|value| format!("{value:+}"))
            .collect::<Vec<_>>()
            .join("\r\n");
        let source = parse_equalizer_preset(data.as_bytes(), EqualizerPresetFormat::Foobar2000)?;
        assert_eq!(source.bands_db, gains.map(f64::from));
        assert_eq!(source.preamp_db, 0.0);
        assert!(parse_equalizer_preset(data.as_bytes(), EqualizerPresetFormat::DeaDBeeF).is_err());
        let current = GlobalSuperEq::default();
        let prospective = GlobalSuperEq {
            preset: SuperEqPreset::new(source.bands_db, source.preamp_db)?,
            ..current
        };
        assert_eq!(prospective.preset.bands_db(), &gains.map(f64::from));
        assert_eq!(prospective.active_preset(), None);
        assert_eq!(current, GlobalSuperEq::default());
        Ok(())
    }

    #[test]
    fn legacy_preset_files_do_not_infer_missing_gains_or_accept_trailing_records() -> io::Result<()>
    {
        use EqualizerPresetFormat::{DeaDBeeF, Foobar2000};

        let valid = format!("{}+3.125\r\n", "2.500000\r\n".repeat(18));
        let preset = parse_equalizer_preset(valid.as_bytes(), DeaDBeeF)?;
        assert_eq!(preset.preamp_db, 3.125);
        assert_eq!(preset.bands_db, [2.5; 18]);
        assert_eq!(
            preview(Sources {
                eq_preset: Some(valid.as_bytes()),
                ..Sources::default()
            })?
            .eq_preset,
            Some(preset)
        );
        assert!(parse_equalizer_preset(valid.as_bytes(), Foobar2000).is_err());

        for bad_band in ["", "NaN", "1.5", "1e1", "1dB", "121", "-121"] {
            let data = format!("{}{}\n{}", "3\n".repeat(4), bad_band, "3\n".repeat(13));
            assert!(
                parse_equalizer_preset(data.as_bytes(), Foobar2000).is_err(),
                "{bad_band:?}"
            );
        }
        for count in [0, 17, 19] {
            assert!(parse_equalizer_preset("1\n".repeat(count).as_bytes(), Foobar2000).is_err());
        }
        for format in [DeaDBeeF, Foobar2000] {
            assert!(parse_equalizer_preset(&[0xff, 0x00], format).is_err());
            assert!(
                parse_equalizer_preset(&vec![b' '; LEGACY_EQ_PRESET_MAX_BYTES + 1], format)
                    .is_err()
            );
        }
        let too_high = format!("{}25\n", "0\n".repeat(17));
        let staged = parse_equalizer_preset(too_high.as_bytes(), Foobar2000)?;
        assert!(crate::track_eq::SuperEqPreset::new(staged.bands_db, 0.0).is_err());
        Ok(())
    }

    #[test]
    fn stages_formatting_source_without_trimming_literal_output() -> io::Result<()> {
        let config = concat!(
            "\u{feff}gtkui.titlebar_playing_tf    \u{a0}%title%  \r\n",
            "gtkui.titlebar_stopped_tf Broken %title\r\n",
            "gtkui.playlist.group_by_tf $upper(%album%)  \r\n",
            "gtkui.columns.playlist [{\"title\":\"Title\",\"id\":-1,\"size\":165,\"format\":\" %title% \",\"sort_format\":\"$lower(%title%)\"}]\r\n",
        );
        let staged = preview(Sources {
            config: Some(config.as_bytes()),
            ..Sources::default()
        })?;
        let mut track = ddb_playlist::uri_track("/synthetic/file.flac");
        track.tags.insert("title".into(), vec!["Snow".into()]);
        track.tags.insert("album".into(), vec!["North".into()]);
        let context = tf::Context {
            track: Some(&track),
            ..Default::default()
        };
        let titlebar = staged.preferences.titlebar_playing.as_ref().unwrap();
        assert_eq!(titlebar.source, "\u{a0}%title%  ");
        assert_eq!(titlebar.compile()?.render(&context)?.text, "\u{a0}Snow  ");

        let broken = staged.preferences.titlebar_stopped.as_ref().unwrap();
        assert_eq!(broken.source, "Broken %title");
        assert!(!broken.syntax_accepted);
        assert!(broken.compile().is_err());

        let group = staged.preferences.playlist_group_by.as_ref().unwrap();
        assert_eq!(group.source, "$upper(%album%)  ");
        assert_eq!(group.compile()?.render(&context)?.text, "NORTH  ");

        let column = &staged.playlist_columns[0];
        let format = column.format.as_ref().unwrap();
        assert_eq!(format.source, " %title% ");
        assert_eq!(format.compile()?.render(&context)?.text, " Snow ");
        let sort = column.sort_format.as_ref().unwrap();
        assert_eq!(sort.compile()?.render(&context)?.text, "snow");
        assert_eq!(
            staged.warnings,
            [
                Warning::PreviewOnly(PreviewOnly::TitleFormatting),
                Warning::PreviewOnly(PreviewOnly::Columns),
            ]
        );
        Ok(())
    }

    #[test]
    fn recognizes_the_legacy_random_tracks_mode_distinct_from_shuffle_tracks() -> io::Result<()> {
        let staged = preview(Sources {
            config: Some(
                b"playback.order 2
",
            ),
            ..Sources::default()
        })?;
        assert_eq!(staged.preferences.shuffle, Some(ShuffleMode::RandomTracks));
        Ok(())
    }

    #[test]
    fn stages_allowlisted_settings_columns_and_eq_without_applying_them() -> io::Result<()> {
        let config = concat!(
            "# synthetic export\r\n",
            "resume_last_session 1\r\n",
            "resume_always_paused 0\r\n",
            "playlist.stop_after_album_reset 1\r\n",
            "playback.loop 2\r\n",
            "playback.order 3\r\n",
            "notify.enable 1\r\n",
            "gtkui.titlebar_playing_tf %artist% — %title%\r\n",
            "gtkui.titlebar_stopped_tf Broken %artist\r\n",
            "gtkui.columns.playlist [{\"title\":\"Track\",\"id\":\"-1\",\"size\":\"186\",\"align\":\"0\",\"format\":\"%title%\",\"sort_format\":\"$lower(%title%)\"}]\r\n",
            "gtkui.columns.search [{\"title\":\"Size\",\"id\":\"0\",\"size\":\"9999999\"}]\r\n",
            "eq.enable 0\r\n",
            "eq.preamp -2.5\r\n",
            "eq.band17 3.5\r\n",
            "example.secret.token synthetic-private-value\r\n",
            "unknown.key synthetic-ignored-value\r\n",
        );
        let mut preset = (0..18)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join("\r\n");
        preset.push_str("\r\n-3.25\r\n");
        let staged = preview(Sources {
            config: Some(config.as_bytes()),
            eq_preset: Some(preset.as_bytes()),
            ..Sources::default()
        })?;
        assert_eq!(staged.preferences.resume_last_session, Some(true));
        assert_eq!(staged.preferences.resume_always_paused, Some(false));
        assert_eq!(staged.preferences.stop_after_album_once, Some(true));
        assert_eq!(staged.preferences.repeat, Some(LoopMode::Track));
        assert_eq!(staged.preferences.shuffle, Some(ShuffleMode::Albums));
        assert_eq!(staged.preferences.notifications, Some(true));
        let titlebar = staged.preferences.titlebar_playing.as_ref().unwrap();
        assert_eq!(titlebar.source, "%artist% — %title%");
        assert!(titlebar.syntax_accepted);
        assert!(
            !staged
                .preferences
                .titlebar_stopped
                .as_ref()
                .unwrap()
                .syntax_accepted
        );
        assert_eq!(staged.playlist_columns.len(), 1);
        let column = &staged.playlist_columns[0];
        assert_eq!(
            (column.legacy_id, column.width, column.alignment),
            (-1, 186, Some(0))
        );
        assert_eq!(column.format.as_ref().unwrap().source, "%title%");
        assert_eq!(
            column.sort_format.as_ref().unwrap().source,
            "$lower(%title%)"
        );
        assert!(staged.search_columns.is_empty());
        let cfg = staged.config_eq.as_ref().unwrap();
        assert_eq!(
            (cfg.enabled, cfg.preamp, cfg.bands[17]),
            (Some(false), Some(-2.5), Some(3.5))
        );
        let eq = staged.eq_preset.as_ref().unwrap();
        assert_eq!(
            (eq.bands_db[0], eq.bands_db[17], eq.preamp_db),
            (0.0, 17.0, -3.25)
        );
        assert_eq!(
            staged.warnings,
            [
                Warning::IgnoredConfigRows(2),
                Warning::InvalidColumn {
                    group: "gtkui.columns.search",
                    index: 0
                },
                Warning::PreviewOnly(PreviewOnly::RawEqualizer),
                Warning::PreviewOnly(PreviewOnly::RepeatAndShuffle),
                Warning::PreviewOnly(PreviewOnly::TitleFormatting),
                Warning::PreviewOnly(PreviewOnly::Columns),
                Warning::PreviewOnly(PreviewOnly::EqualizerPreset),
            ]
        );
        assert!(!format!("{staged:?}").contains("synthetic-private-value"));
        Ok(())
    }

    #[test]
    fn migration_plan_merges_only_selected_settings_and_is_idempotent() -> io::Result<()> {
        use crate::config::Preferences;
        use PreferenceField::*;

        let config = concat!(
            "resume_last_session 1\n",
            "resume_always_paused 1\n",
            "playlist.stop_after_current_reset 0\n",
            "playlist.stop_after_queue_reset 1\n",
            "notify.enable 1\n",
            "playback.loop 2\n",
            "eq.preamp 2.1\n",
            "gtkui.titlebar_playing_tf %title%\n",
            "unrecognized.key missing\n",
        );
        let staged = preview(Sources {
            config: Some(config.as_bytes()),
            ..Sources::default()
        })?;
        let unchanged = staged.clone();
        let mut current = Preferences::default();
        current.set(None, "resume_previous_session", false.into());
        current.set(None, "resume_paused", false.into());
        current.set(None, "stop_after_track_once", false.into());
        current.set(None, "stop_after_queue_once", false.into());
        current.set(None, "other", serde_json::json!({"untouched": [1, null]}));
        current.set(Some("desktop"), "other", "retain".into());
        current.set(Some("another-component"), "enabled", true.into());
        let original = current.clone();

        let empty = plan(&staged, &Selection::default(), &current, &[]).unwrap();
        assert_eq!(empty.preferences, current);
        assert!(empty.changed_preferences.is_empty());
        assert!(empty.new_playlists.is_empty());

        let selection = Selection {
            preferences: [
                ResumePreviousSession,
                StopAfterTrackOnce,
                DesktopNotifications,
            ]
            .into(),
            ..Default::default()
        };
        let changes = plan(&staged, &selection, &current, &[]).unwrap();
        assert_eq!(
            changes.changed_preferences,
            [ResumePreviousSession, DesktopNotifications]
        );
        let mut expected = original.clone();
        expected.set(None, "resume_previous_session", true.into());
        expected.set(Some("desktop"), "notifications", true.into());
        assert_eq!(changes.preferences, expected);
        assert_eq!(current, original);
        assert_eq!(staged, unchanged);
        let repeat = plan(&staged, &selection, &changes.preferences, &[]).unwrap();
        assert_eq!(repeat.preferences, changes.preferences);
        assert!(repeat.changed_preferences.is_empty());
        Ok(())
    }

    #[test]
    fn migration_plan_does_not_implicitly_change_resume() -> io::Result<()> {
        use crate::config::Preferences;
        use PreferenceField::*;

        let staged = preview(Sources {
            config: Some(b"resume_last_session 0\nresume_always_paused 1\n"),
            ..Default::default()
        })?;
        let current = Preferences::default();
        let paused_only = Selection {
            preferences: [ResumeAlwaysPaused].into(),
            ..Default::default()
        };
        assert_eq!(
            plan(&staged, &paused_only, &current, &[]).err(),
            Some(PlanError::SelectResumePreviousSession)
        );
        let paired = Selection {
            preferences: [ResumePreviousSession, ResumeAlwaysPaused].into(),
            ..Default::default()
        };
        let changes = plan(&staged, &paired, &current, &[]).unwrap();
        assert_eq!(
            changes.preferences.core["resume_previous_session"].as_bool(),
            Some(false)
        );
        assert_eq!(
            changes.preferences.core["resume_paused"].as_bool(),
            Some(true)
        );
        let mut explicit = Preferences::default();
        explicit.set(None, "resume_previous_session", false.into());
        let changes = plan(&staged, &paused_only, &explicit, &[]).unwrap();
        assert_eq!(changes.changed_preferences, [ResumeAlwaysPaused]);
        assert_eq!(
            changes.preferences.core["resume_previous_session"].as_bool(),
            Some(false)
        );
        let absent = Selection {
            preferences: [ResumePreviousSession, DesktopNotifications].into(),
            ..Default::default()
        };
        assert_eq!(
            plan(&staged, &absent, &current, &[]).err(),
            Some(PlanError::UnavailablePreference(DesktopNotifications))
        );
        assert_eq!(current, Preferences::default());
        Ok(())
    }

    #[test]
    fn migration_plan_adds_only_selected_non_duplicate_playlist_contents() -> io::Result<()> {
        use crate::{config::Preferences, Command, Control, PlaybackStatus, Player};

        let bytes = synthetic_dbpl();
        let staged = preview(Sources {
            playlists: &[
                DbplInput {
                    path: Path::new("/source/lists/Shared title.dbpl"),
                    bytes: &bytes,
                },
                DbplInput {
                    path: Path::new("/source/lists/Unselected.dbpl"),
                    bytes: &bytes,
                },
                DbplInput {
                    path: Path::new("/different/lists/Shared title.dbpl"),
                    bytes: &bytes,
                },
                DbplInput {
                    path: Path::new("/different/lists/Shared title.dbpl"),
                    bytes: &bytes,
                },
                DbplInput {
                    path: Path::new("/source/lists/Incomplete.dbpl"),
                    bytes: b"DBPL",
                },
            ],
            ..Sources::default()
        })?;
        let player = Player::new();
        let add = |playlist: &ImportedPlaylist| -> io::Result<()> {
            let tab = player.create_tab(&playlist.name)?;
            player.apply(Command::Insert {
                tab,
                at: None,
                tracks: playlist.tracks.clone(),
            })
        };
        add(&staged.playlists[0])?;
        let current = player.snapshot();
        let prefs = Preferences::default();
        let selection = Selection {
            playlists: [0, 2, 3].into(),
            ..Default::default()
        };
        let changes = plan(&staged, &selection, &prefs, &current.tabs).unwrap();
        assert_eq!(changes.preferences, prefs);
        assert_eq!(changes.duplicate_playlists, [0, 3]);
        assert_eq!(changes.new_playlists, [staged.playlists[2].clone()]);
        assert_eq!(player.snapshot(), current);

        let unavailable = Selection {
            playlists: [2, 4].into(),
            ..Default::default()
        };
        assert_eq!(
            plan(&staged, &unavailable, &prefs, &current.tabs).err(),
            Some(PlanError::UnavailablePlaylist(4))
        );

        let committed = player.apply_migration_playlists(&changes.new_playlists)?;
        assert_eq!(committed.added.len(), 1);
        assert_eq!(committed.added[0].source_index, 2);
        assert_eq!(player.playlist_path(committed.added[0].tab), None);
        let applied = player.snapshot();
        assert_eq!(applied.playhead.status, PlaybackStatus::Stopped);
        assert_eq!(&applied.tabs[..current.tabs.len()], current.tabs.as_ref());
        let repeat = plan(&staged, &selection, &changes.preferences, &applied.tabs).unwrap();
        assert!(repeat.new_playlists.is_empty());
        assert_eq!(repeat.duplicate_playlists, [0, 2, 3]);
        Ok(())
    }

    fn synthetic_dbpl() -> Vec<u8> {
        fn field(data: &mut Vec<u8>, bytes: &[u8]) {
            data.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
            data.extend_from_slice(bytes);
        }
        let mut data = b"DBPL\x01\x02".to_vec();
        data.extend_from_slice(&1u32.to_le_bytes());
        field(&mut data, b"../music/synthetic.flac");
        data.push(0); // Decoder name length.
        data.extend_from_slice(&0i16.to_le_bytes());
        data.extend_from_slice(&0i32.to_le_bytes());
        data.extend_from_slice(&(-1i32).to_le_bytes());
        data.extend_from_slice(&2.75f32.to_le_bytes());
        data.push(0); // File type length.
        for value in [0.0f32, 1.0, 0.0, 1.0] {
            data.extend_from_slice(&value.to_le_bytes());
        }
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&1u16.to_le_bytes());
        field(&mut data, b"artist");
        field(&mut data, b"A\0B");
        data
    }

    #[test]
    fn stages_dbpl_with_explicit_base_and_does_not_follow_its_references() -> io::Result<()> {
        let bytes = synthetic_dbpl();
        let staged = preview(Sources {
            playlists: &[
                DbplInput {
                    path: Path::new("/synthetic/lists/Selection.dbpl"),
                    bytes: &bytes,
                },
                DbplInput {
                    path: Path::new("/synthetic/lists/Invalid.dbpl"),
                    bytes: b"DBPL",
                },
                DbplInput {
                    path: Path::new("relative.dbpl"),
                    bytes: &bytes,
                },
            ],
            ..Sources::default()
        })?;
        assert_eq!(staged.playlists.len(), 1);
        let list = &staged.playlists[0];
        assert_eq!(list.source_index, 0);
        assert_eq!(list.name, "Selection");
        assert_eq!(
            list.tracks[0].key.uri,
            "/synthetic/lists/../music/synthetic.flac"
        );
        assert_eq!(list.tracks[0].tags["artist"], ["A", "B"]);
        assert_eq!(
            staged.warnings,
            [Warning::InvalidPlaylist(1), Warning::InvalidPlaylist(2)]
        );
        Ok(())
    }

    #[test]
    fn bounds_inputs_and_rejects_incomplete_or_non_finite_eq_presets() -> io::Result<()> {
        let config = vec![b' '; CONFIG_LIMIT + 1];
        assert!(preview(Sources {
            config: Some(&config),
            ..Sources::default()
        })
        .is_err());
        let sources = [DbplInput {
            path: Path::new("/synthetic/list.dbpl"),
            bytes: b"",
        }; PLAYLIST_LIMIT + 1];
        assert!(preview(Sources {
            playlists: &sources,
            ..Sources::default()
        })
        .is_err());
        for eq in [
            "1\n2".to_owned(),
            format!("{}NaN", "0\n".repeat(18)),
            "0\n".repeat(20),
        ] {
            let staged = preview(Sources {
                eq_preset: Some(eq.as_bytes()),
                ..Sources::default()
            })?;
            assert!(staged.eq_preset.is_none());
            assert_eq!(staged.warnings, [Warning::InvalidEqualizerPreset]);
        }
        Ok(())
    }
}
