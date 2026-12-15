//! Read-only preview of explicitly supplied DeaDBeeF migration inputs.
use crate::{tf, LoopMode, ShuffleMode};
use ddb_plugin_api::{PlaylistFormat, Track};
use std::{collections::BTreeMap, io, path::Path};

const CONFIG_LIMIT: usize = 512 * 1024;
const PRESET_LIMIT: usize = 4096;
const PLAYLIST_LIMIT: usize = 64;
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
    pub preamp_db: f32,
    pub bands_db: [f32; 18],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Warning {
    IgnoredConfigRows(usize),
    UnsupportedPreference(&'static str),
    InvalidColumns(&'static str),
    InvalidColumn { group: &'static str, index: usize },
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
            .is_some_and(|data| data.len() > PRESET_LIMIT)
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
        staged.eq_preset = parse_preset(data);
        if staged.eq_preset.is_none() {
            staged.warnings.push(Warning::InvalidEqualizerPreset);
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

fn parse_preset(data: &[u8]) -> Option<EqualizerPreset> {
    let text = std::str::from_utf8(data).ok()?;
    let mut values = text.trim().lines().map(gain);
    let mut bands_db = [0.0; 18];
    for gain_db in &mut bands_db {
        *gain_db = values.next()??;
    }
    let preamp_db = values.next()??;
    values.next().is_none().then_some(EqualizerPreset {
        preamp_db,
        bands_db,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(staged.warnings.is_empty());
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
            ]
        );
        assert!(!format!("{staged:?}").contains("synthetic-private-value"));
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
