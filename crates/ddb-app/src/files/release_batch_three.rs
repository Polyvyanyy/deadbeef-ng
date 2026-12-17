use super::GtkFiles;
use ddb_core::config::Preferences;
use ddb_gtk4::files::{BatchThreeReply, BatchThreeRequest, ReleaseReply, ReleaseRequest};
use ddb_plugin_api::{NamedPcmRackPreset, PcmRackPreferences};
use serde_json::Value;
use std::io;

const RACK_PRESETS: &str = "dsp_rack_presets";
const MAX_RACK_PRESETS: usize = 128;

fn bad(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn preset_name(name: &str) -> io::Result<&str> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 96 || trimmed.chars().any(char::is_control) {
        return Err(bad("Enter a rack preset name of at most 96 bytes."));
    }
    Ok(trimmed)
}

fn decode_rack(value: &Value) -> io::Result<PcmRackPreferences> {
    let mut isolated = Preferences::default();
    isolated.set(Some("dsp"), "full_rack", value.clone());
    crate::dsp_settings::load_pcm_rack(&isolated)?
        .ok_or_else(|| bad("The saved rack preset is missing its stages."))
}

fn encode_rack(rack: &PcmRackPreferences) -> io::Result<Value> {
    let mut isolated = Preferences::default();
    let mut rack = rack.clone();
    rack.revision = 0;
    crate::dsp_settings::store_pcm_rack(&mut isolated, &rack)?;
    isolated
        .components
        .get_mut("dsp")
        .and_then(|dsp| dsp.remove("full_rack"))
        .ok_or_else(|| bad("The rack settings could not be saved."))
}

fn read_presets(prefs: &Preferences) -> io::Result<Vec<NamedPcmRackPreset>> {
    let Some(presets) = prefs.components.get(RACK_PRESETS) else {
        return Ok(Vec::new());
    };
    if presets.len() > MAX_RACK_PRESETS {
        return Err(bad("The rack preset list exceeds its capacity."));
    }
    presets
        .iter()
        .map(|(name, value)| {
            preset_name(name)?;
            Ok(NamedPcmRackPreset {
                name: name.clone(),
                rack: decode_rack(value)?,
            })
        })
        .collect()
}

impl GtkFiles {
    pub(super) fn execute_batch_three(
        &self,
        request: BatchThreeRequest,
    ) -> io::Result<BatchThreeReply> {
        let profile = self.release_profile()?;
        match request {
            BatchThreeRequest::RackPresets => {
                read_presets(&profile.load_profile()?).map(BatchThreeReply::RackPresets)
            }
            BatchThreeRequest::SaveRackPreset { preset, replace } => {
                let name = preset_name(&preset.name)?;
                let mut prefs = profile.load_profile()?;
                let peq = profile.release_active_peq(&self.player, &prefs)?;
                // A preset must be admissible before persistence; never change live audio here.
                crate::dsp_settings::prepare_pcm_rack(&preset.rack, peq.as_ref())?;
                let existing = prefs.components.get(RACK_PRESETS);
                if existing.is_some_and(|rows| rows.contains_key(name)) {
                    if !replace {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            "That rack preset already exists. Confirm replacement to change it.",
                        ));
                    }
                } else if existing.is_some_and(|rows| rows.len() >= MAX_RACK_PRESETS) {
                    return Err(bad("Remove a rack preset before adding another."));
                }
                prefs.set(Some(RACK_PRESETS), name, encode_rack(&preset.rack)?);
                let updated = read_presets(&prefs)?;
                profile.save_profile(&prefs)?;
                Ok(BatchThreeReply::RackPresets(updated))
            }
            BatchThreeRequest::ApplyRackPreset { name } => {
                let name = preset_name(&name)?;
                let prefs = profile.load_profile()?;
                let value = prefs
                    .components
                    .get(RACK_PRESETS)
                    .and_then(|rows| rows.get(name))
                    .ok_or_else(|| bad("That rack preset no longer exists."))?;
                let mut rack = decode_rack(value)?;
                rack.revision = crate::dsp_settings::resolved_pcm_rack(&prefs)?.revision;
                match self.execute_release(ReleaseRequest::DspRackSave(rack))? {
                    ReleaseReply::DspRack(applied) => Ok(BatchThreeReply::RackApplied(applied)),
                    _ => Err(io::Error::other("The DSP rack was not applied.")),
                }
            }
            BatchThreeRequest::RemoveRackPreset { name } => {
                let name = preset_name(&name)?;
                let mut prefs = profile.load_profile()?;
                prefs
                    .components
                    .get_mut(RACK_PRESETS)
                    .and_then(|rows| rows.remove(name))
                    .ok_or_else(|| bad("That rack preset no longer exists."))?;
                let updated = read_presets(&prefs)?;
                profile.save_profile(&prefs)?;
                Ok(BatchThreeReply::RackPresets(updated))
            }
            BatchThreeRequest::SacdAreaLoad => Ok(BatchThreeReply::SacdArea(
                crate::preferences::sacd_area(&profile.load_profile()?),
            )),
            BatchThreeRequest::SacdAreaSave(area) => {
                let mut prefs = profile.load_profile()?;
                prefs.set(Some("decoders"), "sacd_area", area.as_str().into());
                profile.save_profile(&prefs)?;
                Ok(BatchThreeReply::SacdArea(area))
            }
            BatchThreeRequest::SetTrackSacdArea { target, area } => {
                #[cfg(feature = "dsd")]
                {
                    let path = ddb_vfs::local_path(&target.key.uri)?;
                    if !path
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("iso"))
                    {
                        return Err(bad("Select a local SACD track first."));
                    }
                    let number = target
                        .key
                        .stream
                        .filter(|stream| *stream > 0)
                        .map(|stream| stream & 0xffff)
                        .ok_or_else(|| bad("The track does not identify an SACD area."))?;
                    let variants = crate::files::sacd(&path, area)?;
                    let stream = variants
                        .iter()
                        .filter_map(|track| track.key.stream)
                        .find(|stream| stream & 0xffff == number)
                        .ok_or_else(|| {
                            bad("This track is not present in the selected SACD area.")
                        })?;
                    self.player.set_entry_stream(
                        target.entry,
                        &target.key,
                        stream,
                        Some(2_822_400),
                    )?;
                    Ok(BatchThreeReply::Done)
                }
                #[cfg(not(feature = "dsd"))]
                {
                    let _ = (target, area);
                    Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "SACD decoding is not enabled in this build.",
                    ))
                }
            }
        }
    }
}
