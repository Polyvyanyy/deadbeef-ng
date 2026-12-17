//! GTK-independent request/reply types for final Linux parity work.
use super::TrackActionTarget;
use ddb_core::SortDirection;
use ddb_plugin_api::PlaylistId;
use ddb_plugin_api::{NamedPcmRackPreset, PcmRackPreferences, SacdAreaPreference};
use std::{path::PathBuf, sync::Arc};

#[derive(Clone, Debug)]
pub enum BatchThreeRequest {
    ImportMedia {
        target: MediaImportTarget,
        paths: Vec<PathBuf>,
        disposition: super::BrowserImportDisposition,
        job: super::FileJob,
    },
    WaveformSeekOverview {
        target: TrackActionTarget,
        columns: u16,
        job: super::FileJob,
    },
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
    MediaImported {
        tab: PlaylistId,
        entries: Vec<ddb_plugin_api::EntryId>,
        post_action_error: Option<String>,
    },
    ImportCancelled,
    AlbumArtwork(Option<Arc<[u8]>>),
    WaveformSeekOverview(WaveformSeekOverview),
    RecentPlaylists(Vec<PathBuf>),
    LibraryExpansion(Vec<PathBuf>),
    RackPresets(Vec<NamedPcmRackPreset>),
    RackApplied(PcmRackPreferences),
    SacdArea(SacdAreaPreference),
    Done,
}

/// Finite source overview for one exact local PCM occurrence. Frames begin
/// at the entry's own origin, regardless of its offset in a containing file.
#[derive(Clone, Debug)]
pub struct WaveformSeekOverview {
    pub rate_hz: u32,
    pub length_frames: u64,
    pub peaks: Arc<[WaveformSeekPeak]>,
}

#[derive(Clone, Copy, Debug)]
pub struct WaveformSeekPeak {
    pub min: f64,
    pub max: f64,
}

#[derive(Clone, Copy, Debug)]
pub enum MediaImportTarget {
    /// Capture the normal Add target once, before scanning.
    Preferred,
    Reviewed(super::BrowserImportTarget),
}
