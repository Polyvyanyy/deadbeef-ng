//! Versioned user DSP chains. Catalog changes do not apply a chain; applying
//! a preset touches only the corresponding persisted DSP keys.
use super::{parse_impulse, Rack, RackStage, Settings};
use ddb_audio::Bs2bPreset;
use ddb_core::{config::Preferences, track_eq::GlobalSuperEq};
use serde_json::{json, Value};
use std::{collections::HashSet, io, path::Path};

const DSP: &str = "dsp";
const CATALOG: &str = "named_racks";
const LIMIT: usize = 32;

fn invalid(text: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, text)
}

fn name(raw: &str) -> io::Result<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 96 || trimmed.chars().any(char::is_control) {
        return Err(invalid(
            "Use a DSP preset name between 1 and 96 UTF-8 bytes",
        ));
    }
    Ok(trimmed)
}

pub(crate) struct Preset {
    pub name: String,
    pub generation: u64,
    settings: Value,
}

#[derive(Default)]
pub(crate) struct Catalog {
    generation: u64,
    entries: Vec<Preset>,
}

fn validate_settings(settings: &Value, check_impulse: bool) -> io::Result<Preferences> {
    let object = settings
        .as_object()
        .filter(|map| {
            map.keys().all(|key| {
                matches!(
                    key.as_str(),
                    "rack" | "fir_wav" | "bs2b" | "global_supereq_v1"
                )
            })
        })
        .ok_or_else(|| invalid("Invalid DSP preset settings"))?;
    let mut selected = Preferences::default();
    for (field, value) in object {
        selected.set(Some(DSP), field, value.clone());
    }
    let rack = Rack::load(&selected)?;
    let active = Settings::load(&selected);
    let _ = GlobalSuperEq::from_preferences(&selected)?;
    if let Some(wav) = object.get("fir_wav") {
        let wav = wav
            .as_str()
            .ok_or_else(|| invalid("Invalid FIR impulse path in DSP preset"))?;
        if !wav.is_empty()
            && (wav.len() > 4096
                || !Path::new(wav).is_absolute()
                || wav.chars().any(char::is_control))
        {
            return Err(invalid(
                "A DSP preset FIR impulse must be a local absolute path",
            ));
        }
    }
    if let Some(mode) = object.get("bs2b") {
        if !matches!(
            mode.as_str(),
            Some("off" | "default" | "chumoy" | "janmeier")
        ) {
            return Err(invalid("Unsupported BS2B mode in DSP preset"));
        }
    }
    let use_fir = rack
        .as_ref()
        .is_none_or(|rack| rack.stages().contains(&RackStage::Fir));
    if check_impulse && use_fir {
        if let Some(path) = &active.fir_wav {
            parse_impulse(path)?;
        } else if rack.is_some() {
            return Err(invalid("The DSP preset requires a local FIR impulse file"));
        }
    }
    Ok(selected)
}

impl Catalog {
    pub(crate) fn load(prefs: &Preferences) -> io::Result<Self> {
        let Some(data) = prefs.components.get(DSP).and_then(|cfg| cfg.get(CATALOG)) else {
            return Ok(Self::default());
        };
        let malformed = || invalid("Invalid saved DSP preset catalogue");
        if data.get("version").and_then(Value::as_u64) != Some(1) {
            return Err(malformed());
        }
        let generation = data
            .get("generation")
            .and_then(Value::as_u64)
            .ok_or_else(malformed)?;
        let rows = data
            .get("presets")
            .and_then(Value::as_array)
            .filter(|rows| rows.len() <= LIMIT)
            .ok_or_else(malformed)?;
        let mut names = HashSet::new();
        let entries = rows
            .iter()
            .map(|row| {
                let raw = row
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(malformed)?;
                let text = name(raw)?;
                if raw != text || !names.insert(text.to_lowercase()) {
                    return Err(malformed());
                }
                let stamp = row
                    .get("generation")
                    .and_then(Value::as_u64)
                    .filter(|stamp| *stamp != 0 && *stamp <= generation)
                    .ok_or_else(malformed)?;
                let settings = row.get("settings").ok_or_else(malformed)?;
                validate_settings(settings, false)?;
                Ok(Preset {
                    name: text.into(),
                    generation: stamp,
                    settings: settings.clone(),
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        Ok(Self {
            generation,
            entries,
        })
    }

    pub(crate) fn entries(&self) -> &[Preset] {
        &self.entries
    }

    pub(crate) fn store(&self, prefs: &mut Preferences) {
        prefs.set(
            Some(DSP),
            CATALOG,
            json!({
                "version": 1, "generation": self.generation,
                "presets": self.entries.iter().map(|row| json!({
                    "name": row.name, "generation": row.generation, "settings": row.settings,
                })).collect::<Vec<_>>(),
            }),
        );
    }

    pub(crate) fn save_current(
        &mut self,
        prefs: &Preferences,
        desired: &str,
        replace: Option<u64>,
    ) -> io::Result<()> {
        let desired = name(desired)?;
        let key = desired.to_lowercase();
        let existing = self
            .entries
            .iter()
            .position(|row| row.name.to_lowercase() == key);
        match (existing, replace) {
            (None, None) if self.entries.len() < LIMIT => {}
            (Some(index), Some(stamp))
                if self.entries[index].generation == stamp
                    && self.entries[index].name == desired => {}
            (None, None) => return Err(invalid("There are already 32 DSP presets")),
            (Some(_), None) => return Err(invalid("A DSP preset with this name already exists")),
            _ => return Err(invalid("The DSP preset changed; reload the list")),
        }
        let mut active = serde_json::Map::new();
        if let Some(component) = prefs.components.get(DSP) {
            for field in ["rack", "fir_wav", "bs2b", "global_supereq_v1"] {
                if let Some(value) = component.get(field) {
                    active.insert(field.into(), value.clone());
                }
            }
        }
        let settings = Value::Object(active);
        validate_settings(&settings, true)?;
        if let Some(index) = existing {
            if self.entries[index].settings == settings {
                return Ok(());
            }
        }
        let generation = self
            .generation
            .checked_add(1)
            .ok_or_else(|| invalid("DSP preset catalogue is full"))?;
        let row = Preset {
            name: desired.into(),
            generation,
            settings,
        };
        if let Some(index) = existing {
            self.entries[index] = row;
        } else {
            self.entries.push(row);
        }
        self.generation = generation;
        Ok(())
    }

    fn exact(&self, name: &str, generation: u64) -> io::Result<usize> {
        self.entries
            .iter()
            .position(|row| row.name == name && row.generation == generation)
            .ok_or_else(|| invalid("The DSP preset changed; reload the list"))
    }

    pub(crate) fn remove(&mut self, name: &str, generation: u64) -> io::Result<()> {
        let at = self.exact(name, generation)?;
        self.entries.remove(at);
        Ok(())
    }

    pub(crate) fn apply(
        &self,
        prefs: &mut Preferences,
        name: &str,
        generation: u64,
    ) -> io::Result<()> {
        let at = self.exact(name, generation)?;
        let selected = validate_settings(&self.entries[at].settings, true)?;
        let saved = selected.components.get(DSP);
        let active = Settings::load(&selected);
        let crossfeed = match active.bs2b {
            None => "off",
            Some(Bs2bPreset::Default) => "default",
            Some(Bs2bPreset::ChuMoy) => "chumoy",
            Some(Bs2bPreset::JanMeier) => "janmeier",
        };
        prefs.set(Some(DSP), "bs2b", crossfeed.into());
        let wav = saved
            .and_then(|component| component.get("fir_wav"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        prefs.set(Some(DSP), "fir_wav", wav.into());
        Rack::store(prefs, Rack::load(&selected)?.as_ref());
        GlobalSuperEq::from_preferences(&selected)?.write_preferences(prefs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_core::track_eq::SuperEqPreset;

    #[test]
    fn named_presets_capture_only_dsp_members_and_restore_without_touching_output() -> io::Result<()>
    {
        let mut prefs = Preferences::default();
        Rack::store(
            &mut prefs,
            Some(&Rack::new(vec![RackStage::Bs2b, RackStage::GraphicEq])?),
        );
        prefs.set(Some(DSP), "bs2b", "chumoy".into());
        prefs.set(Some("output"), "dither", "tpdf".into());
        let eq = GlobalSuperEq {
            enabled: true,
            preset: SuperEqPreset::new([2.0; 18], -3.0)?,
        };
        eq.write_preferences(&mut prefs)?;
        let mut catalog = Catalog::load(&prefs)?;
        catalog.save_current(&prefs, "Room", None)?;
        assert!(catalog.save_current(&prefs, "ROOM", None).is_err());
        catalog.store(&mut prefs);
        let mut restored = Catalog::load(&prefs)?;
        let old = restored.entries()[0].generation;
        let bytes = prefs.components.clone();
        assert!(restored.apply(&mut prefs, "Room", old + 10).is_err());
        assert_eq!(prefs.components, bytes);
        Rack::store(&mut prefs, None);
        prefs.set(Some(DSP), "bs2b", "off".into());
        GlobalSuperEq::default().write_preferences(&mut prefs)?;
        restored.apply(&mut prefs, "Room", old)?;
        assert_eq!(Settings::load(&prefs).bs2b, Some(Bs2bPreset::ChuMoy));
        assert_eq!(
            Rack::load(&prefs)?.unwrap().stages(),
            [RackStage::Bs2b, RackStage::GraphicEq]
        );
        assert_eq!(GlobalSuperEq::from_preferences(&prefs)?, eq);
        assert_eq!(prefs.components["output"]["dither"].as_str(), Some("tpdf"));
        let missing = Rack::new(vec![RackStage::Fir])?;
        Rack::store(&mut prefs, Some(&missing));
        assert!(restored.save_current(&prefs, "Invalid FIR", None).is_err());
        restored.remove("Room", old)?;
        Rack::store(&mut prefs, None);
        restored.save_current(&prefs, "Room", None)?;
        assert!(restored.entries()[0].generation > old);
        Ok(())
    }
}
