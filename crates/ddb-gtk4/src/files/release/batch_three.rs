//! GTK-independent request/reply types for final Linux parity work.
use super::TrackActionTarget;
use ddb_core::SortDirection;
use ddb_plugin_api::PlaylistId;
use ddb_plugin_api::{NamedPcmRackPreset, PcmRackPreferences, SacdAreaPreference};
use std::{path::PathBuf, sync::Arc};

#[derive(Clone, Debug)]
pub enum BatchThreeRequest {
    MigrationApplyExtra {
        ticket: u64,
        extra: ddb_core::migration::MigrationExtra,
    },
    ResolveAlbumArtwork {
        target: TrackActionTarget,
    },
    RecentPlaylists,
    SortPlaylistFileMtime {
        tab: PlaylistId,
        revision: u64,
        direction: SortDirection,
    },
    LoadLibraryExpansion,
    SaveLibraryExpansion(Vec<PathBuf>),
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
    AlbumArtwork(Option<Arc<[u8]>>),
    RecentPlaylists(Vec<PathBuf>),
    LibraryExpansion(Vec<PathBuf>),
    RackPresets(Vec<NamedPcmRackPreset>),
    RackApplied(PcmRackPreferences),
    SacdArea(SacdAreaPreference),
    Done,
}
