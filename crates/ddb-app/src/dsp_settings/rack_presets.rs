//! Named release racks. Store a complete recipe, never a live revision.
use super::full_rack::{load_pcm_rack, prepare_pcm_rack, store_pcm_rack};
use ddb_core::config::Preferences;
use ddb_plugin_api::{NamedPcmRackPreset, PcmRackPreferences};
use serde_json::Value;
use std::io;

const COMPONENT: &str = "named_pcm_racks_v1";
const LIMIT: usize = 32;

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

fn normalized(name: &str) -> io::Result<&str> {
    let name = name.trim();
    if name.is_empty() || name.len() > 96 || name.chars().any(char::is_control) {
        return Err(invalid(
            "Use a rack preset name between 1 and 96 UTF-8 bytes",
        ));
    }
    Ok(name)
}

fn unpack(value: &Value) -> io::Result<PcmRackPreferences> {
    let mut document = Preferences::default();
    document.set(Some("dsp"), "full_rack", value.clone());
    let mut recipe =
        load_pcm_rack(&document)?.ok_or_else(|| invalid("Invalid saved rack recipe"))?;
    recipe.revision = 0;
    Ok(recipe)
}

pub(crate) fn list_rack_presets(prefs: &Preferences) -> io::Result<Vec<NamedPcmRackPreset>> {
    let Some(rows) = prefs.components.get(COMPONENT) else {
        return Ok(Vec::new());
    };
    if rows.len() > LIMIT {
        return Err(invalid("Too many saved PCM rack presets"));
    }
    rows.iter()
        .map(|(name, value)| {
            if normalized(name)? != name {
                return Err(invalid("Invalid saved rack preset name"));
            }
            Ok(NamedPcmRackPreset {
                name: name.clone(),
                rack: unpack(value)?,
            })
        })
        .collect()
}

pub(crate) fn load_rack_preset(prefs: &Preferences, name: &str) -> io::Result<NamedPcmRackPreset> {
    let name = normalized(name)?;
    list_rack_presets(prefs)?
        .into_iter()
        .find(|preset| preset.name == name)
        .ok_or_else(|| invalid("The PCM rack preset no longer exists"))
}

pub(crate) fn save_rack_preset(
    prefs: &mut Preferences,
    mut preset: NamedPcmRackPreset,
    replace: bool,
) -> io::Result<()> {
    let name = normalized(&preset.name)?.to_owned();
    let rows = list_rack_presets(prefs)?;
    let existing = rows
        .iter()
        .find(|row| row.name.to_lowercase() == name.to_lowercase());
    match existing {
        Some(old) if !replace || old.name != name => {
            return Err(invalid("A rack preset with this name already exists"))
        }
        None if replace => return Err(invalid("The PCM rack preset no longer exists")),
        None if rows.len() == LIMIT => {
            return Err(invalid("There are already 32 PCM rack presets"))
        }
        _ => {}
    }
    prepare_pcm_rack(&preset.rack, None)?;
    preset.rack.revision = 0;
    let mut document = Preferences::default();
    store_pcm_rack(&mut document, &preset.rack)?;
    let value = document.components["dsp"]["full_rack"].clone();
    prefs.set(Some(COMPONENT), &name, value);
    Ok(())
}

pub(crate) fn remove_rack_preset(prefs: &mut Preferences, name: &str) -> io::Result<()> {
    let preset = load_rack_preset(prefs, name)?;
    if let Some(rows) = prefs.components.get_mut(COMPONENT) {
        rows.remove(&preset.name);
    }
    Ok(())
}
