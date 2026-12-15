//! Durable, exact-track overrides for the 18-band graphic SuperEQ.
use crate::config::Preferences;
use ddb_plugin_api::{TrackKey, TrackRange};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, io};

const COMPONENT: &str = "dsp";
const KEY: &str = "track_supereq_v1";
const MAX_OVERRIDES: usize = 1024;
const MAX_URI_BYTES: usize = 4096;

pub const SUPER_EQ_BANDS: usize = 18;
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

    pub fn bands_db(&self) -> &[f64; SUPER_EQ_BANDS] {
        &self.bands_db
    }

    pub fn preamp_db(&self) -> f64 {
        self.preamp_db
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
