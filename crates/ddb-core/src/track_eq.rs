//! Durable global settings and exact-track overrides for the 18-band graphic SuperEQ.
use crate::{
    config::Preferences,
    migration::{parse_equalizer_preset, EqualizerPresetFormat},
};
pub use ddb_plugin_api::SUPER_EQ_BAND_HZ;
use ddb_plugin_api::{TrackKey, TrackRange};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, io};

const COMPONENT: &str = "dsp";
const GLOBAL_KEY: &str = "global_supereq_v1";
const KEY: &str = "track_supereq_v1";
const MAX_OVERRIDES: usize = 1024;
const MAX_URI_BYTES: usize = 4096;

pub const SUPER_EQ_BANDS: usize = SUPER_EQ_BAND_HZ.len();
pub const SUPER_EQ_GAIN_MIN_DB: f64 = -60.0;
pub const SUPER_EQ_GAIN_MAX_DB: f64 = 24.0;

/// Gain values in the native SuperEQ band order, independent of PEQ and ReplayGain.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "PresetWire")]
pub struct SuperEqPreset {
    bands_db: [f64; SUPER_EQ_BANDS],
    preamp_db: f64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PresetWire {
    bands_db: [f64; SUPER_EQ_BANDS],
    preamp_db: f64,
}

impl TryFrom<PresetWire> for SuperEqPreset {
    type Error = io::Error;

    fn try_from(wire: PresetWire) -> io::Result<Self> {
        Self::new(wire.bands_db, wire.preamp_db)
    }
}

impl SuperEqPreset {
    /// Use the same limits as the audio SuperEQ setter; never clamp or
    /// implicitly convert legacy coefficients into this gain scale.
    pub fn new(bands_db: [f64; SUPER_EQ_BANDS], preamp_db: f64) -> io::Result<Self> {
        if bands_db
            .iter()
            .chain(std::iter::once(&preamp_db))
            .any(|gain| !(SUPER_EQ_GAIN_MIN_DB..=SUPER_EQ_GAIN_MAX_DB).contains(gain))
        {
            return Err(invalid(
                "SuperEQ gains must be finite and between -60 and 24 dB",
            ));
        }
        Ok(Self {
            bands_db,
            preamp_db,
        })
    }

    /// Decode the exact legacy band order and dB units. This does not
    /// import raw legacy config, enable any effect or edit preferences.
    pub fn from_legacy_bytes(data: &[u8], format: EqualizerPresetFormat) -> io::Result<Self> {
        let file = parse_equalizer_preset(data, format)?;
        Self::new(file.bands_db, file.preamp_db)
    }

    /// Encode the legacy text without hidden clipping, precision loss or a
    /// fabricated preamp. File selection and writing belong to the caller.
    pub fn to_legacy_bytes(&self, format: EqualizerPresetFormat) -> io::Result<Vec<u8>> {
        let mut text = String::with_capacity(256);
        match format {
            EqualizerPresetFormat::DeaDBeeF => {
                // The old preset writer used one six-decimal dB value per
                // line: bands low to high, then the preamp.
                for gain in self.bands_db.into_iter().chain([self.preamp_db]) {
                    let encoded = format!("{gain:.6}");
                    if encoded.parse::<f64>().ok() != Some(gain) {
                        return Err(invalid("a gain exceeds the six-decimal .ddbeq precision"));
                    }
                    text.push_str(&encoded);
                    text.push('\n');
                }
            }
            EqualizerPresetFormat::Foobar2000 => {
                if self.preamp_db != 0.0 || self.bands_db.iter().any(|gain| gain.fract() != 0.0) {
                    return Err(invalid(".feq requires integer bands and zero preamp"));
                }
                for gain in self.bands_db {
                    text.push_str(&(gain as i16).to_string());
                    text.push('\n');
                }
            }
        }
        Ok(text.into_bytes())
    }

    pub fn bands_db(&self) -> &[f64; SUPER_EQ_BANDS] {
        &self.bands_db
    }

    pub fn preamp_db(&self) -> f64 {
        self.preamp_db
    }
}

/// The inherited graphic EQ preset, with a separate enable switch. Disabling
/// it retains all slider settings and does not veto an explicit per-track preset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlobalSuperEq {
    pub enabled: bool,
    pub preset: SuperEqPreset,
}

impl GlobalSuperEq {
    /// An absent modern key defaults to disabled/flat, regardless of any
    /// legacy EQ values in the profile. Malformed modern data is an error.
    pub fn from_preferences(prefs: &Preferences) -> io::Result<Self> {
        let Some(value) = prefs
            .components
            .get(COMPONENT)
            .and_then(|dsp| dsp.get(GLOBAL_KEY))
        else {
            return Ok(Self::default());
        };
        if !value
            .get("preset")
            .is_some_and(serde_json::Value::is_object)
        {
            return Err(data_error("global SuperEQ must contain a preset object"));
        }
        Self::deserialize(value).map_err(data_error)
    }

    /// Stage only these settings; saving and audio activation are separate.
    pub fn write_preferences(&self, prefs: &mut Preferences) -> io::Result<()> {
        prefs.set(
            Some(COMPONENT),
            GLOBAL_KEY,
            serde_json::to_value(self).map_err(io::Error::other)?,
        );
        Ok(())
    }

    /// Supply this value to the exact per-track resolver. This does not
    /// determine whether the audio path permits PCM effects.
    pub fn active_preset(&self) -> Option<SuperEqPreset> {
        self.enabled.then_some(self.preset)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LegacySuperEqSelection {
    #[default]
    KeepCurrent,
    /// The selected .ddbeq file, not raw legacy configuration coefficients.
    PresetFile,
}

/// After an explicit selection, stage the preview's .ddbeq gains as modern
/// slider values. The preset supplies no enable flag; retain the current one.
/// Old raw eq.* settings have version-specific calibration and stay preview-only.
pub fn plan_legacy_super_eq(
    current: GlobalSuperEq,
    preview: &crate::migration::Preview,
    selection: LegacySuperEqSelection,
) -> io::Result<GlobalSuperEq> {
    match selection {
        LegacySuperEqSelection::KeepCurrent => Ok(current),
        LegacySuperEqSelection::PresetFile => {
            let chosen = preview.eq_preset.as_ref().ok_or_else(|| {
                invalid("no valid .ddbeq preset was selected in this migration preview")
            })?;
            let preset = SuperEqPreset::new(chosen.bands_db, chosen.preamp_db)?;
            Ok(GlobalSuperEq { preset, ..current })
        }
    }
}

/// Absence of a stored override inherits the global setting. An explicit Off
/// affects only SuperEQ for this exact logical track, not other DSP stages.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "preset",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum TrackEqOverride {
    Off,
    Preset(SuperEqPreset),
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "TrackRange", deny_unknown_fields)]
struct RangeWire {
    start: u64,
    end: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "TrackKey", deny_unknown_fields)]
struct KeyWire {
    uri: String,
    stream: Option<u32>,
    #[serde(with = "RangeWire")]
    range: TrackRange,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    #[serde(with = "KeyWire")]
    key: TrackKey,
    setting: TrackEqOverride,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrackEqOverrides(HashMap<TrackKey, TrackEqOverride>);

impl TrackEqOverrides {
    /// Decode only this component's versioned key. Missing data defaults to
    /// inheritance; malformed or ambiguous entries fail rather than falling back.
    pub fn from_preferences(prefs: &Preferences) -> io::Result<Self> {
        let Some(raw) = prefs
            .components
            .get(COMPONENT)
            .and_then(|values| values.get(KEY))
        else {
            return Ok(Self::default());
        };
        let Some(records) = raw
            .as_array()
            .filter(|records| records.len() <= MAX_OVERRIDES)
        else {
            return Err(data_error(
                "expected at most 1024 per-track SuperEQ overrides",
            ));
        };
        let mut settings = HashMap::with_capacity(records.len());
        for record in records {
            if record
                .pointer("/key/uri")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|uri| uri.len() > MAX_URI_BYTES)
            {
                return Err(data_error("per-track SuperEQ location exceeds 4096 bytes"));
            }
            let record = Record::deserialize(record).map_err(data_error)?;
            validate_key(&record.key).map_err(data_error)?;
            if settings.insert(record.key, record.setting).is_some() {
                return Err(data_error("duplicate per-track SuperEQ override"));
            }
        }
        Ok(Self(settings))
    }

    /// Stage only the modern SuperEQ override table; the caller decides when to
    /// save Preferences. Keep all other DSP settings, device profiles and legacy values.
    pub fn write_preferences(&self, prefs: &mut Preferences) -> io::Result<()> {
        if self.0.is_empty() {
            if let Some(dsp) = prefs.components.get_mut(COMPONENT) {
                dsp.remove(KEY);
            }
            return Ok(());
        }
        let mut rows: Vec<_> = self.0.iter().collect();
        rows.sort_unstable_by(|(a, _), (b, _)| {
            (&a.uri, a.stream, a.range.start, a.range.end).cmp(&(
                &b.uri,
                b.stream,
                b.range.start,
                b.range.end,
            ))
        });
        let records: Vec<_> = rows
            .into_iter()
            .map(|(key, setting)| Record {
                key: key.clone(),
                setting: *setting,
            })
            .collect();
        prefs.set(
            Some(COMPONENT),
            KEY,
            serde_json::to_value(records).map_err(io::Error::other)?,
        );
        Ok(())
    }

    pub fn get(&self, key: &TrackKey) -> Option<TrackEqOverride> {
        self.0.get(key).copied()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Use the exact stored URI, stream and half-open range; no path lookup,
    /// case folding or fallback to another range of the same source is applied.
    pub fn set(&mut self, key: TrackKey, setting: TrackEqOverride) -> io::Result<()> {
        validate_key(&key)?;
        if self.0.len() == MAX_OVERRIDES && !self.0.contains_key(&key) {
            return Err(invalid("at most 1024 per-track SuperEQ overrides"));
        }
        self.0.insert(key, setting);
        Ok(())
    }

    /// Return this exact track to global inheritance, not to explicit Off.
    pub fn remove(&mut self, key: &TrackKey) -> bool {
        self.0.remove(key).is_some()
    }

    /// Select the requested graphic EQ only. Audio must still independently
    /// bypass PCM effects on exact PCM, DoP, and native DSD playback paths.
    pub fn resolve(&self, key: &TrackKey, global: Option<SuperEqPreset>) -> Option<SuperEqPreset> {
        match self.get(key) {
            Some(TrackEqOverride::Off) => None,
            Some(TrackEqOverride::Preset(preset)) => Some(preset),
            None => global,
        }
    }
}

fn validate_key(key: &TrackKey) -> io::Result<()> {
    if key.uri.trim().is_empty()
        || key.uri.len() > MAX_URI_BYTES
        || key.uri.chars().any(char::is_control)
        || key.range.end.is_some_and(|end| end < key.range.start)
    {
        return Err(invalid("invalid exact track key for SuperEQ"));
    }
    Ok(())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn data_error(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key(start: u64, end: Option<u64>, stream: Option<u32>) -> TrackKey {
        TrackKey {
            uri: "/synthetic/album/image.flac".into(),
            stream,
            range: TrackRange::new(start, end).unwrap(),
        }
    }

    fn preset(preamp: f64) -> SuperEqPreset {
        let mut bands = [0.0; SUPER_EQ_BANDS];
        bands[0] = SUPER_EQ_GAIN_MIN_DB;
        bands[17] = SUPER_EQ_GAIN_MAX_DB;
        SuperEqPreset::new(bands, preamp).unwrap()
    }

    #[test]
    fn legacy_supereq_preset_files_roundtrip_without_gain_conversion() -> io::Result<()> {
        use EqualizerPresetFormat::{DeaDBeeF, Foobar2000};

        let native = b"-60.000000\n-18.500000\n-12.250000\n-9.000000\n-8.125000\n-7.000000\n-6.000000\n-5.000000\n-4.000000\n0.000000\n0.100001\n2.000000\n4.000000\n6.000000\n8.000000\n10.000000\n12.000000\n24.000000\n-3.125000\n";
        let preset = SuperEqPreset::from_legacy_bytes(native, DeaDBeeF)?;
        assert_eq!(preset.bands_db()[0], -60.0);
        assert_eq!(preset.bands_db()[1], -18.5);
        assert_eq!(preset.bands_db()[10], 0.100001);
        assert_eq!(preset.bands_db()[17], 24.0);
        assert_eq!(preset.preamp_db(), -3.125);
        let encoded = preset.to_legacy_bytes(DeaDBeeF)?;
        assert_eq!(encoded.as_slice(), native);
        assert_eq!(
            SuperEqPreset::from_legacy_bytes(&encoded, DeaDBeeF)?,
            preset
        );

        let feq = "0\r\n".repeat(17) + "+24\r\n";
        let preset = SuperEqPreset::from_legacy_bytes(feq.as_bytes(), Foobar2000)?;
        assert_eq!(preset.preamp_db(), 0.0);
        assert_eq!(preset.bands_db()[17], 24.0);
        let encoded = preset.to_legacy_bytes(Foobar2000)?;
        assert_eq!(encoded, ("0\n".repeat(17) + "24\n").into_bytes());
        assert_eq!(
            SuperEqPreset::from_legacy_bytes(&encoded, Foobar2000)?,
            preset
        );
        assert!(SuperEqPreset::from_legacy_bytes(&encoded, DeaDBeeF).is_err());
        assert!(SuperEqPreset::from_legacy_bytes(native, Foobar2000).is_err());
        assert!(SuperEqPreset::new([1.5; SUPER_EQ_BANDS], 0.0)?
            .to_legacy_bytes(Foobar2000)
            .is_err());
        assert!(SuperEqPreset::new([1.0; SUPER_EQ_BANDS], -1.0)?
            .to_legacy_bytes(Foobar2000)
            .is_err());
        assert!(SuperEqPreset::new([0.0000001; SUPER_EQ_BANDS], 0.0)?
            .to_legacy_bytes(DeaDBeeF)
            .is_err());

        // A decimal just beyond the DSP bound must not be rounded into range.
        let out_of_range = "0\n".repeat(18) + "24.0000001\n";
        assert!(parse_equalizer_preset(out_of_range.as_bytes(), DeaDBeeF).is_ok());
        assert!(SuperEqPreset::from_legacy_bytes(out_of_range.as_bytes(), DeaDBeeF).is_err());
        Ok(())
    }

    #[test]
    fn exact_presets_off_and_inheritance_survive_preferences_round_trip() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("new-profile/preferences.json");
        let mut prefs = Preferences::default();
        prefs.set(None, "eq.enable", json!(true));
        prefs.set(Some("dsp"), "bs2b", json!("janmeier"));
        prefs.set(Some("device_profiles"), "other", json!({"exact": 1}));
        let unrelated = prefs.clone();
        let default = TrackEqOverrides::from_preferences(&prefs)?;
        default.write_preferences(&mut prefs)?;
        assert_eq!(prefs, unrelated);
        let first = key(0, Some(441), None);
        let second = key(441, Some(882), None);
        let stream = key(0, Some(441), Some(3));
        let changed_range = key(0, Some(442), None);
        let whole = key(0, None, None);
        let mut another_uri = first.clone();
        another_uri.uri = format!("file://{}", first.uri);
        let global = Some(preset(-2.5));
        assert_eq!(default.resolve(&first, None), None);
        assert_eq!(default.resolve(&first, global), global);

        let mut overrides = default;
        overrides.set(first.clone(), TrackEqOverride::Preset(preset(-3.5)))?;
        overrides.set(second.clone(), TrackEqOverride::Off)?;
        overrides.set(stream.clone(), TrackEqOverride::Preset(preset(1.5)))?;
        overrides.write_preferences(&mut prefs)?;
        let order: Vec<_> = prefs.components[COMPONENT][KEY]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| {
                (
                    entry["key"]["stream"].as_u64(),
                    entry["key"]["range"]["start"].as_u64(),
                )
            })
            .collect();
        assert_eq!(
            order,
            [(None, Some(0)), (None, Some(441)), (Some(3), Some(0))]
        );
        prefs.save(&path)?;
        let mut reloaded = Preferences::load(&path)?;
        let mut state = TrackEqOverrides::from_preferences(&reloaded)?;
        assert_eq!(state, overrides);
        assert_eq!(state.resolve(&first, global), Some(preset(-3.5)));
        assert_eq!(state.resolve(&second, global), None);
        assert_eq!(state.get(&second), Some(TrackEqOverride::Off));
        assert_eq!(state.resolve(&stream, global), Some(preset(1.5)));
        for absent in [&changed_range, &whole, &another_uri] {
            assert_eq!(state.get(absent), None);
            assert_eq!(state.resolve(absent, global), global);
        }

        assert!(state.remove(&second));
        state.write_preferences(&mut reloaded)?;
        reloaded.save(&path)?;
        let mut final_prefs = Preferences::load(&path)?;
        let mut state = TrackEqOverrides::from_preferences(&final_prefs)?;
        assert_eq!(state.get(&second), None);
        assert_eq!(state.resolve(&second, global), global);
        assert_eq!(state.resolve(&first, None), Some(preset(-3.5)));
        assert!(state.remove(&first));
        assert!(state.remove(&stream));
        state.write_preferences(&mut final_prefs)?;
        assert_eq!(final_prefs, unrelated);
        Ok(())
    }

    #[test]
    fn global_bypass_preserves_sliders_and_exact_track_overrides() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("new-profile/preferences.json");
        let mut prefs = Preferences::default();
        prefs.set(None, "eq.enable", json!(true));
        prefs.set(
            Some(COMPONENT),
            "fir_wav",
            json!("/synthetic/older-setting.wav"),
        );
        prefs.set(
            Some("device_profiles"),
            "untouched",
            json!({"present": true}),
        );
        assert_eq!(
            GlobalSuperEq::from_preferences(&prefs)?,
            GlobalSuperEq::default()
        );
        assert!(GlobalSuperEq::from_preferences(&prefs)?
            .active_preset()
            .is_none());

        let inherit = key(0, Some(441), None);
        let off = key(441, Some(882), None);
        let forced = key(0, Some(441), Some(3));
        let mut tracks = TrackEqOverrides::default();
        tracks.set(off.clone(), TrackEqOverride::Off)?;
        tracks.set(forced.clone(), TrackEqOverride::Preset(preset(3.5)))?;
        tracks.write_preferences(&mut prefs)?;
        let bypassed = GlobalSuperEq {
            enabled: false,
            preset: preset(-2.5),
        };
        bypassed.write_preferences(&mut prefs)?;
        prefs.save(&path)?;

        let mut saved = Preferences::load(&path)?;
        let mut global = GlobalSuperEq::from_preferences(&saved)?;
        assert_eq!(global, bypassed);
        assert_eq!(global.preset.preamp_db(), -2.5);
        let restored = TrackEqOverrides::from_preferences(&saved)?;
        assert_eq!(restored, tracks);
        let resolve =
            |track, global: GlobalSuperEq| restored.resolve(track, global.active_preset());
        assert_eq!(resolve(&inherit, global), None);
        assert_eq!(resolve(&off, global), None);
        assert_eq!(resolve(&forced, global), Some(preset(3.5)));

        global.enabled = true;
        global.write_preferences(&mut saved)?;
        saved.save(&path)?;
        let saved = Preferences::load(&path)?;
        let enabled = GlobalSuperEq::from_preferences(&saved)?;
        assert_eq!(enabled.preset, bypassed.preset);
        assert_eq!(resolve(&inherit, enabled), Some(preset(-2.5)));
        assert_eq!(resolve(&off, enabled), None);
        assert_eq!(resolve(&forced, enabled), Some(preset(3.5)));
        assert_eq!(TrackEqOverrides::from_preferences(&saved)?, tracks);
        assert_eq!(saved.core["eq.enable"], json!(true));
        assert_eq!(
            saved.components[COMPONENT]["fir_wav"],
            json!("/synthetic/older-setting.wav")
        );
        assert_eq!(
            saved.components["device_profiles"]["untouched"],
            json!({"present": true})
        );
        Ok(())
    }

    #[test]
    fn malformed_global_settings_do_not_silently_change_inheritance() {
        let valid = json!({"enabled":false,"preset":{"bands_db":vec![0; 18],"preamp_db":0}});
        let bad_count = json!({"enabled":false,"preset":{"bands_db":vec![0; 17],"preamp_db":0}});
        let out_of_range =
            json!({"enabled":false,"preset":{"bands_db":vec![0; 18],"preamp_db":25}});
        for bad in [
            json!({"enabled": true}),
            json!({"preset": valid["preset"].clone()}),
            json!({"enabled": "yes", "preset": valid["preset"].clone()}),
            json!([false, valid["preset"].clone()]),
            json!({"enabled": false, "preset": [vec![0; 18], 0]}),
            bad_count,
            out_of_range,
            serde_json::Value::Null,
        ] {
            let mut prefs = Preferences::default();
            prefs.set(Some(COMPONENT), GLOBAL_KEY, bad);
            assert_eq!(
                GlobalSuperEq::from_preferences(&prefs).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn only_an_explicit_compatible_ddbeq_candidate_changes_the_staged_sliders() -> io::Result<()> {
        use crate::migration::{self, Sources};
        let text = |first: f32, last: f32, preamp: f32| {
            let mut bands = [0.0f32; 18];
            bands[0] = first;
            bands[17] = last;
            bands
                .into_iter()
                .chain(std::iter::once(preamp))
                .map(|v| format!("{v}\n"))
                .collect::<String>()
        };
        let raw = b"eq.enable 1\neq.preamp 6\neq.band0 8\n";
        let data = text(-60.0, 24.0, -4.5);
        let candidate = migration::preview(Sources {
            config: Some(raw),
            eq_preset: Some(data.as_bytes()),
            ..Sources::default()
        })?;
        assert_eq!(candidate.config_eq.as_ref().unwrap().enabled, Some(true));
        let current = GlobalSuperEq {
            enabled: false,
            preset: preset(-1.0),
        };
        assert_eq!(
            plan_legacy_super_eq(current, &candidate, LegacySuperEqSelection::default())?,
            current
        );
        let staged = plan_legacy_super_eq(current, &candidate, LegacySuperEqSelection::PresetFile)?;
        assert!(!staged.enabled);
        assert_eq!(staged.preset, preset(-4.5));
        let enabled = GlobalSuperEq {
            enabled: true,
            ..current
        };
        assert!(
            plan_legacy_super_eq(enabled, &candidate, LegacySuperEqSelection::PresetFile)?.enabled
        );

        let config_only = migration::preview(Sources {
            config: Some(raw),
            ..Sources::default()
        })?;
        assert!(config_only.config_eq.is_some());
        assert!(
            plan_legacy_super_eq(current, &config_only, LegacySuperEqSelection::PresetFile)
                .is_err()
        );

        let too_high = text(50.0, 0.0, 0.0);
        let legacy_accepted = migration::preview(Sources {
            eq_preset: Some(too_high.as_bytes()),
            ..Sources::default()
        })?;
        assert!(legacy_accepted.eq_preset.is_some());
        assert!(plan_legacy_super_eq(
            current,
            &legacy_accepted,
            LegacySuperEqSelection::PresetFile
        )
        .is_err());

        let malformed = migration::preview(Sources {
            eq_preset: Some(b"1\n2\n"),
            ..Sources::default()
        })?;
        assert!(malformed.eq_preset.is_none());
        assert!(
            plan_legacy_super_eq(current, &malformed, LegacySuperEqSelection::PresetFile).is_err()
        );

        let prefs = Preferences::default();
        let plan =
            migration::plan(&candidate, &migration::Selection::default(), &prefs, &[]).unwrap();
        assert_eq!(plan.preferences, prefs);
        assert!(plan.changed_preferences.is_empty());
        Ok(())
    }

    #[test]
    fn rejects_invalid_gains_keys_duplicates_and_unbounded_tables() -> io::Result<()> {
        for bad in [-60.01, 24.01, f64::NAN, f64::INFINITY] {
            let mut bands = [0.0; SUPER_EQ_BANDS];
            bands[8] = bad;
            assert!(SuperEqPreset::new(bands, 0.0).is_err());
            assert!(SuperEqPreset::new([0.0; SUPER_EQ_BANDS], bad).is_err());
        }
        assert_eq!(preset(-60.0).preamp_db(), SUPER_EQ_GAIN_MIN_DB);
        assert_eq!(preset(24.0).bands_db()[17], SUPER_EQ_GAIN_MAX_DB);
        let mut wrong_range = key(0, Some(12), None);
        wrong_range.range.start = 13;
        assert!(TrackEqOverrides::default()
            .set(wrong_range, TrackEqOverride::Off)
            .is_err());

        let mut prefs = Preferences::default();
        let mut overrides = TrackEqOverrides::default();
        overrides.set(
            key(0, Some(1024), None),
            TrackEqOverride::Preset(preset(0.0)),
        )?;
        overrides.write_preferences(&mut prefs)?;
        let record = prefs.components[COMPONENT][KEY][0].clone();
        let check = |rows| {
            let mut prefs = Preferences::default();
            prefs.set(Some(COMPONENT), KEY, rows);
            assert_eq!(
                TrackEqOverrides::from_preferences(&prefs)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
        };
        check(json!([record.clone(), record.clone()]));
        check(json!(vec![record.clone(); MAX_OVERRIDES + 1]));
        for (path, value) in [
            (
                "/setting/preset/bands_db",
                json!(vec![0; SUPER_EQ_BANDS - 1]),
            ),
            ("/setting/preset/preamp_db", json!(120.0)),
            ("/setting/preset/preamp_db", json!(null)),
            ("/key/range/end", json!(-1)),
            ("/key/uri", json!("x".repeat(MAX_URI_BYTES + 1))),
        ] {
            let mut invalid = record.clone();
            *invalid.pointer_mut(path).unwrap() = value;
            check(json!([invalid]));
        }
        Ok(())
    }
}
