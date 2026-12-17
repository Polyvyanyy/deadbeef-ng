//! Off-main-thread contracts for Batch 2 desktop services and file navigation.
use super::{FileJob, TrackActionTarget};
use ddb_core::TrackStatistics;
use ddb_plugin_api::{
    CoverSearchSource, EntryId, OutputRecoveryPolicy, PlaylistId, RadioPreferences,
    ScrobbleProvider, TrayScrollAction,
};
use std::{fmt, path::PathBuf};

#[derive(Clone, Debug)]
pub enum BatchTwoRequest {
    DesktopLoad,
    SaveAlbumArtwork {
        target: TrackActionTarget,
        folder: PathBuf,
    },
    OpenAlbumArtwork {
        target: TrackActionTarget,
    },
    ImportPaths {
        target: BrowserImportTarget,
        paths: Vec<PathBuf>,
        disposition: BrowserImportDisposition,
    },
    Mp3TagPriorityLoad,
    Mp3TagPrioritySave(Mp3TagPriority),
    PlaylistPresentationLoad,
    PlaylistPresentationSave(PlaylistPresentation),
    DesktopSave(DesktopPreferences),
    ScrobbleCredential {
        provider: ScrobbleProvider,
        credential: Option<CredentialInput>,
    },
    RunShellAction {
        id: String,
        targets: Vec<TrackActionTarget>,
        job: FileJob,
    },
    OutputLoad,
    OutputSave(OutputRecoveryPolicy),
    Browse {
        directory: PathBuf,
    },
    RadioLoad(TrackActionTarget),
    RadioSave {
        target: TrackActionTarget,
        preferences: RadioPreferences,
    },
    RefreshStreamMetadata(TrackActionTarget),
    Lyrics(TrackActionTarget),
    Statistics(TrackActionTarget),
}

#[derive(Clone, Debug)]
pub enum BatchTwoReply {
    Desktop(DesktopPreferences),
    Imported {
        tab: PlaylistId,
        entries: Vec<EntryId>,
    },
    Mp3TagPriority(Mp3TagPriority),
    PlaylistPresentation(PlaylistPresentation),
    Output(OutputRecoveryPolicy),
    Browser(Vec<FileBrowserEntry>),
    Radio(RadioPreferences),
    Lyrics(Vec<LyricLine>),
    Statistics(TrackStatistics),
    Done,
}

/// Credentials are write-only in the file service and redacted from Debug.
#[derive(Clone)]
pub struct CredentialInput(String);

impl CredentialInput {
    pub fn new(value: String) -> Self {
        Self(value)
    }
    pub fn into_inner(self) -> String {
        self.0
    }
}

impl fmt::Debug for CredentialInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DesktopPreferences {
    pub shell_actions: Vec<ShellAction>,
    pub last_fm: ScrobbleStatus,
    pub listen_brainz: ScrobbleStatus,
    pub close_to_tray: bool,
    pub tray_scroll: TrayScrollAction,
    pub pause_on_lock: bool,
    pub resume_on_unlock: bool,
    pub cover_priority: [CoverSearchSource; 3],
    pub portable_root: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ScrobbleStatus {
    pub enabled: bool,
    pub has_credential: bool,
    pub pending: usize,
    /// A safe display message with no secrets, request bodies or file paths.
    pub issue: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellSelectionMode {
    PerFile,
    SingleArgumentList,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShellAction {
    pub id: String,
    pub label: String,
    pub executable: PathBuf,
    /// Expand Title Formatting into each argument; never evaluate it as a shell command.
    pub argument_templates: Vec<String>,
    pub selection: ShellSelectionMode,
    pub reload_metadata: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileBrowserKind {
    Directory,
    Audio,
    Playlist,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileBrowserEntry {
    pub path: PathBuf,
    pub name: String,
    pub kind: FileBrowserKind,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LyricLine {
    pub start_ms: Option<u64>,
    pub text: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BrowserImportTarget {
    Tab { tab: PlaylistId, revision: u64 },
    New,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BrowserImportDisposition {
    Add,
    Play,
    Enqueue,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mp3TagKind {
    Id3v2,
    ApeV2,
    Id3v1,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Mp3TagPriority {
    pub order: [Mp3TagKind; 3],
    pub first_tag_only: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PlaylistPresentation {
    pub named_groups: Vec<(String, String)>,
    pub status_bar_format: Option<String>,
}
