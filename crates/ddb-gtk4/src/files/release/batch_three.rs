//! GTK-independent request/reply types for final Linux parity work.
use super::TrackActionTarget;
use ddb_plugin_api::{NamedPcmRackPreset, PcmRackPreferences, SacdAreaPreference};

#[derive(Clone, Debug)]
pub enum BatchThreeRequest {
    RackPresets,
    SaveRackPreset {
        preset: NamedPcmRackPreset,
        replace: bool,
    },
    ApplyRackPreset {
        name: String,
    },
    RemoveRackPreset {
        name: String,
    },
    SacdAreaLoad,
    SacdAreaSave(SacdAreaPreference),
    SetTrackSacdArea {
        target: TrackActionTarget,
        area: SacdAreaPreference,
    },
}

#[derive(Clone, Debug)]
pub enum BatchThreeReply {
    RackPresets(Vec<NamedPcmRackPreset>),
    RackApplied(PcmRackPreferences),
    SacdArea(SacdAreaPreference),
    Done,
}
