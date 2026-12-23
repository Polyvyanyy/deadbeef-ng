pub use crate::appearance::palette::{
    PaletteColor, PlaybackBarColors, PlaybackBarsPalette, PlaylistRowColors, PlaylistRowsPalette,
    PlaylistSelectionPalette, SelectionColors, SelectionPaletteError, VisualizationColor,
    VisualizationPalette,
};
pub use crate::appearance::playlist_detail::{PlaylistDetailColor, PlaylistDetailPalette};
pub use crate::appearance::tabs_palette::{PlaylistTabColors, PlaylistTabsPalette};
use crate::hotkeys::{HotkeyBinding, HotkeysSnapshot};
use ddb_core::{
    device_profiles::{DeviceProfile, PeqProfile},
    migration::PreferenceField,
};
use ddb_core::{
    playlist_paste::PasteTarget, Control, SmartTabSnapshot, SmartTabToken, StopAfterPolicy,
    TabSnapshot,
};
use ddb_plugin_api::{EntryId, PlaylistId, TagMap, TrackKey, WireFormat};
use gtk::{gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{atomic::AtomicBool, Arc},
    task::{Poll, Waker},
};

mod release;
pub use release::*;

#[derive(Clone, Debug)]
pub enum FileRequest {
    Release(ReleaseRequest),
    Inspect {
        tab: PlaylistId,
    },
    OpenPlaylist(PathBuf),
    StatusBarLoad,
    StatusBarSave(bool),
    UiChromeLoad,
    UiChromeSave(UiChromeSettings),
    CustomPlaylistSortLoad,
    CustomPlaylistSortSave(CustomPlaylistSortSettings),
    /// Replace the ordinary active tab captured before showing the chooser.
    OpenMedia {
        tab: PlaylistId,
        revision: u64,
        paths: Vec<PathBuf>,
    },
    PreviewMoveToTrash {
        target: TrackGainBatchTarget,
    },
    ApplyMoveToTrash {
        ticket: u64,
    },
    DiscardMoveToTrash {
        ticket: u64,
    },
    RelocatePreview {
        source: PathBuf,
        destination: PathBuf,
        all_playlists: bool,
    },
    RelocateApply {
        ticket: u64,
    },
    RelocateDiscard {
        ticket: u64,
    },
    TrackMetadataReload(TrackMetadataReloadTarget),
    PlaylistPickerFolder,
    RememberPlaylistPickerFolder(PathBuf),
    Add(Vec<PathBuf>),
    NewTab,
    LoadActiveLayout,
    SaveActiveLayout(String),
    BeginSessionExit {
        request: u64,
    },
    RecoverSessionExitFailure {
        action: SessionExitAction,
    },
    RetrySessionExit {
        failure: u64,
    },
    StayAfterSessionExitFailure {
        failure: u64,
    },
    DiscardSessionExit {
        failure: u64,
    },
    AcknowledgeSessionExit {
        permit: u64,
    },
    PreferencesLoad,
    WindowTitlesLoad,
    CueDiscoveryLoad,
    CueDiscoverySave(CueDiscoverySettings),
    PlaybackFollowLoad,
    PlaybackFollowSave(PlaybackFollowSettings),
    PreferencesDevices {
        backend: AudioBackend,
    },
    PreferencesOutputStatus,
    ApplySavedOutput {
        ticket: u64,
    },
    PreferencesSave(Box<PreferencesValues>),
    HotkeysLoad,
    HotkeysApply(Vec<HotkeyBinding>),
    /// Inspect compiled Rust modules and their project notices without opening services.
    PluginInventory,
    /// Apply explicitly read native playlist data to the captured destination.
    ClipboardPaste {
        target: PasteTarget,
        mime: String,
        bytes: Arc<[u8]>,
    },
    /// Load the durable global graphic equalizer without changing playback.
    GlobalEqualizerLoad,
    GlobalEqualizerSave(ddb_core::track_eq::GlobalSuperEq),
    /// Inspect a local preset; this request does not replace settings.
    GlobalEqualizerImport(PathBuf),
    /// Save a native preset to a new local path without modifying settings.
    GlobalEqualizerExport {
        path: PathBuf,
        preset: ddb_core::track_eq::SuperEqPreset,
    },
    /// Inspect a local WAV impulse response without saving or activating it.
    DspInspectFir(PathBuf),
    DspPresetsList,
    DspPresetSaveCurrent {
        name: String,
        replace: Option<u64>,
    },
    DspPresetApply {
        name: String,
        generation: u64,
    },
    DspPresetRemove {
        name: String,
        generation: u64,
    },
    DeviceProfileLoad {
        backend: AudioBackend,
        device: String,
    },
    DeviceProfileSave {
        backend: AudioBackend,
        device: String,
        profile: DeviceProfile,
        dop_confirmed: bool,
    },
    DeviceProfileRemove {
        backend: AudioBackend,
        device: String,
    },
    /// Parse a local preset; this request neither saves the profile nor opens an output.
    DeviceProfileImportPeq {
        path: PathBuf,
    },
    TrackPropertiesLoad {
        entries: Vec<EntryId>,
    },
    /// Consume the exact local-file review returned by TrackPropertiesLoad.
    TrackPropertiesSave {
        ticket: u64,
        changes: TagMap,
    },
    TrackVerifyFlac {
        entry: EntryId,
        cancel: Arc<AtomicBool>,
    },
    AnalyzeTrack {
        target: TrackActionTarget,
        cancel: Arc<AtomicBool>,
    },
    PreviewTrackReplayGain {
        ticket: u64,
    },
    ApplyTrackReplayGain {
        ticket: u64,
    },
    DiscardTrackReplayGain {
        ticket: u64,
    },
    PreviewLegacyReplayGain {
        scope: LegacyReplayGainScope,
        cancel: Arc<AtomicBool>,
    },
    ApplyLegacyReplayGain {
        ticket: u64,
    },
    DiscardLegacyReplayGain {
        ticket: u64,
    },
    AnalyzeTrackGainBatch {
        target: TrackGainBatchTarget,
        mode: TrackGainBatchMode,
        cancel: Arc<AtomicBool>,
    },
    ApplyTrackGainBatch {
        ticket: u64,
    },
    DiscardTrackGainBatch {
        ticket: u64,
    },
    ListEmbeddedArtwork {
        target: TrackActionTarget,
    },
    LoadFrontCover {
        target: TrackActionTarget,
    },
    PreviewFrontCover {
        target: TrackActionTarget,
        edit: FrontCoverEditRequest,
    },
    ApplyFrontCover {
        ticket: u64,
    },
    DiscardFrontCover {
        ticket: u64,
    },
    PreviewCueReload {
        target: TrackActionTarget,
        charset: CueReloadCharset,
    },
    ApplyCueReload {
        ticket: u64,
    },
    SaveCueSheetEncoding {
        ticket: u64,
    },
    DiscardCueReload {
        ticket: u64,
    },
    TrackSpectrogram {
        entry: EntryId,
        cancel: Arc<AtomicBool>,
    },
    Bookmark {
        action: BookmarkAction,
        entry: EntryId,
        key: TrackKey,
    },
    ConverterPresets,
    ConverterNaming,
    ConverterPresetEdit(ConversionPresetEdit),
    /// Inspect and stage a WAVE export. Does not create output files.
    ConverterPreview(ConversionOptions),
    /// Release this exact pending preview without changing any newer ticket.
    ConverterDiscardPreview {
        ticket: u64,
    },
    /// Execute one exact preview after explicit confirmation. Tickets are single-use.
    ConverterRun {
        ticket: u64,
        cancel: Arc<AtomicBool>,
    },
    MigrationPreview(MigrationInputs),
    MigrationImportPlaylists {
        ticket: u64,
        selected: Vec<usize>,
    },
    MigrationApplyPreferences {
        ticket: u64,
        selected: Vec<PreferenceField>,
    },
    MigrationApplyWindowTitles {
        ticket: u64,
        selected: Vec<crate::window_title::WindowTitleMode>,
    },
    SmartPlaylistEdit(PlaylistId),
    SmartPlaylistPreview {
        target: Option<SmartTabToken>,
        name: String,
        expression: String,
    },
    SmartPlaylistApply {
        ticket: u64,
    },
    LibraryAdd(PathBuf),
    LibraryRescan,
    LibraryCancelScan,
    LibraryRuntimeStatus,
    LibraryRevision,
    LibraryPresetViewLoad,
    LibraryPresetViewSave(LibraryViewPreset),
    LibraryCustomPresets,
    LibraryCustomEdit(LibraryCustomEdit),
    LibraryCustomFolderTracks {
        scope: LibraryCustomFolderScope,
        root: PathBuf,
        path: PathBuf,
        filter: String,
        revision: u64,
        offset: usize,
    },
    LibraryStockCatalog,
    LibraryStockEdit {
        expected_revision: u64,
        edit: LibraryStockEdit,
    },
    LibraryStockChildren {
        scope: LibraryStockScope,
        filter: String,
        parent: Option<LibraryPresetKey>,
        revision: Option<u64>,
        offset: usize,
    },
    LibraryStockFolderTracks {
        scope: LibraryStockScope,
        root: PathBuf,
        path: PathBuf,
        filter: String,
        revision: u64,
        offset: usize,
    },
    LibraryPresetChildren {
        view: LibraryViewPreset,
        filter: String,
        parent: Option<LibraryPresetKey>,
        revision: Option<u64>,
        offset: usize,
    },
    LibraryFolderTracks {
        root: PathBuf,
        path: PathBuf,
        filter: String,
        revision: u64,
        offset: usize,
    },
    LibraryGroups {
        albums: bool,
        filter: String,
        offset: usize,
    },
    LibraryArtwork(LibrarySelection),
    LibrarySelect {
        selection: LibrarySelection,
        play: bool,
    },
    Save(SaveRequest),
    SaveConflictCopy {
        review: ddb_core::PlaylistSaveCopyReview,
        destination: PathBuf,
    },
    Close {
        tab: PlaylistId,
        revision: u64,
        discard: bool,
    },
}

/// Explicit bookmark actions. Implementations recheck the exact live entry and local source.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BookmarkAction {
    SetCurrent,
    Resume,
    Clear,
}

#[derive(Clone, Debug)]
pub struct SaveRequest {
    pub tab: PlaylistId,
    pub revision: u64,
    pub expected_origin: Option<PathBuf>,
    pub destination: Option<PathBuf>,
    pub relative: bool,
    pub allow_loss: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CustomPlaylistSortSettings {
    pub expression: String,
    pub direction: ddb_core::SortDirection,
}

impl Default for CustomPlaylistSortSettings {
    fn default() -> Self {
        Self {
            expression: String::new(),
            direction: ddb_core::SortDirection::Ascending,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionExitAction {
    Begin { request: u64 },
    Retry { failure: u64 },
    Discard { failure: u64 },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SessionExitResult {
    Authorized {
        permit: u64,
    },
    Failure {
        id: u64,
        can_retry: bool,
        reason: String,
    },
    Busy,
    Rejected,
}

#[derive(Clone, Debug)]
pub enum FileReply {
    Release(ReleaseReply),
    Done,
    SessionExit(SessionExitResult),
    StatusBarVisible(bool),
    UiChrome(UiChromeSettings),
    CustomPlaylistSort(CustomPlaylistSortSettings),
    ActiveLayout(Option<String>),
    PlaylistPickerFolder(Option<PathBuf>),
    Info {
        source: Option<PathBuf>,
        dirty: bool,
    },
    Loss(usize),
    SaveConflict(ddb_core::PlaylistSaveConflict),
    Preferences(Box<PreferencesSnapshot>),
    PreferencesSaved(String),
    WindowTitles(crate::window_title::TitleFormats),
    CueDiscovery(CueDiscoverySettings),
    PlaybackFollow(PlaybackFollowSettings),
    Hotkeys(HotkeysSnapshot),
    PluginInventory(PluginInventory),
    ClipboardPasted {
        rows: usize,
    },
    GlobalEqualizer(ddb_core::track_eq::GlobalSuperEq),
    GlobalEqualizerSaved(EqualizerDelivery),
    GlobalEqualizerPreset(ddb_core::track_eq::SuperEqPreset),
    DspFir(DspFirInfo),
    DspPresets(Vec<DspPresetInfo>),
    DspPresetApplied {
        settings: DspSettings,
        effect: DspPresetApplyEffect,
    },
    PreferencesDevices(Vec<DeviceChoice>),
    PreferencesOutputStatus(OutputApplyStatus),
    DeviceProfile {
        profile: DeviceProfile,
        dop_confirmed: bool,
        exists: bool,
    },
    DeviceProfileSaved(DeviceProfileSaveEffect),
    DeviceProfilePeq(PeqProfile),
    TrackProperties(TrackPropertiesSnapshot),
    MoveToTrashPreview {
        ticket: u64,
        paths: Vec<String>,
    },
    MoveToTrashFinished(Vec<MoveToTrashOutcome>),
    RelocatePreview {
        ticket: u64,
        occurrences: usize,
        playlists: usize,
    },
    Relocated {
        occurrences: usize,
    },
    TrackMetadataReloaded {
        updated: usize,
    },
    TrackPropertiesSaved {
        /// Selected playlist occurrences confirmed updated or already matching.
        updated: usize,
        /// Physical files written, including writes whose readback failed.
        files_written: usize,
        failures: Vec<String>,
    },
    FlacVerification(FlacVerification),
    TrackAnalysis {
        values: TrackAnalysis,
        replaygain_ticket: Option<u64>,
    },
    TrackReplayGainPreview(TrackReplayGainPreview),
    TrackGainBatchPreview {
        ticket: u64,
        rows: Vec<TrackGainBatchRow>,
    },
    TrackGainBatchSaved(Vec<TrackGainBatchOutcome>),
    LegacyReplayGainPreview(LegacyReplayGainReview),
    LegacyReplayGainSaved(Vec<TrackGainBatchOutcome>),
    TrackReplayGainSaved {
        destination: ReplayGainDestination,
        changed: bool,
        refreshed: bool,
    },
    EmbeddedArtwork(EmbeddedArtworkView),
    FrontCoverCurrent(FrontCoverView),
    FrontCoverPreview(FrontCoverSummary),
    FrontCoverSaved {
        changed: bool,
    },
    CueReloadPreview(CueReloadSummary),
    CueReloaded {
        rows: usize,
    },
    Spectrogram(SpectrogramData),
    ConverterPresets(Vec<ConversionPreset>),
    ConverterNaming {
        choices: ConversionNaming,
        problem: Option<String>,
    },
    ConverterPresetsSaved {
        entries: Vec<ConversionPreset>,
        selected: u64,
    },
    ConverterPreview {
        ticket: u64,
        outputs: Vec<ConversionOutput>,
    },
    ConverterDone {
        written: Vec<PathBuf>,
        failures: Vec<String>,
        cancelled: bool,
        naming_warning: Option<String>,
    },
    MigrationPreview(MigrationPreview),
    MigrationPlaylistsImported {
        added: Vec<String>,
        skipped_duplicate: usize,
    },
    MigrationPreferencesApplied {
        changed: usize,
    },
    MigrationWindowTitlesApplied {
        titles: crate::window_title::TitleFormats,
        changed: Vec<crate::window_title::WindowTitleMode>,
    },
    SmartPlaylistDraft(SmartTabSnapshot),
    SmartPlaylistPreview(SmartPlaylistPreview),
    SmartPlaylistApplied {
        tab: PlaylistId,
        matches: usize,
    },
    LibraryGroups(LibraryPage),
    LibraryPresetView(LibraryViewPreset),
    LibraryCustomPresets(Vec<LibraryCustomPreset>),
    LibraryStockCatalog(LibraryStockCatalog),
    LibraryPresetChildren {
        revision: u64,
        nodes: Vec<LibraryPresetNode>,
    },
    LibraryFolderTracks {
        revision: u64,
        tracks: Vec<LibraryFolderTrack>,
    },
    LibraryArtwork(Option<LibraryArtwork>),
    LibraryRuntimeStatus(LibraryRuntimeStatus),
    LibraryRevision(u64),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LibraryRuntimeMode {
    Disabled,
    Stopping,
    NeedsScan,
    Scanning,
    Ready,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LibraryScanProgress {
    pub done: u64,
    pub total: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LibraryRuntimeStatus {
    pub generation: u64,
    pub mode: LibraryRuntimeMode,
    /// Ready, or the still-usable committed index during a same-scope scan.
    pub revision: Option<u64>,
    pub progress: Option<LibraryScanProgress>,
}

/// One exact playlist row, including stream/range identity for local CUE tracks.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConversionRow {
    pub entry: EntryId,
    pub key: TrackKey,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WavePreset {
    #[default]
    Preserve,
    Pcm16,
    Pcm24,
    Pcm32,
    Float32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConversionPreset {
    pub id: u64,
    pub name: String,
    pub preset: WavePreset,
    pub dither: DitherSetting,
    pub readonly: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConversionPresetEdit {
    Add {
        name: String,
        preset: WavePreset,
        dither: DitherSetting,
    },
    Update {
        expected: ConversionPreset,
        name: String,
        preset: WavePreset,
        dither: DitherSetting,
    },
    Copy {
        expected: ConversionPreset,
        name: String,
    },
    Remove {
        expected: ConversionPreset,
    },
}

pub const CONVERSION_FILENAME_PATTERN_MAX_BYTES: usize = 512;
pub const CONVERSION_CLASSIC_FILENAME_PATTERN: &str = "[%tracknumber%. ][%artist% - ]%title%";

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ConversionNaming {
    pub filename_pattern: Option<String>,
    pub preserve_structure: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConversionOptions {
    pub rows: Vec<ConversionRow>,
    pub folder: PathBuf,
    pub preset: WavePreset,
    pub dither: DitherSetting,
    /// None keeps the existing automatic title/filename naming.
    pub filename_pattern: Option<String>,
    /// Opt in to mirroring directories below the selected sources' common parent.
    pub preserve_structure: bool,
}

/// Predicted audio payload, excluding the WAVE header and any metadata.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConversionOutput {
    pub path: PathBuf,
    pub frames: u64,
    pub pcm_bytes: u32,
    pub rate_hz: u32,
    pub channels: u16,
    /// A reported integer PCM word size in bits, or None for IEEE float.
    pub bits: Option<u8>,
    /// Effective dither (Off when the selected preset keeps original precision).
    pub dither: DitherSetting,
}

/// Bounded, independent analysis of a selected source range, not a playback tap.
#[derive(Clone)]
pub struct SpectrogramData {
    pub rate_hz: u32,
    pub start_frame: u64,
    pub end_frame: u64,
    pub fft_size: usize,
    pub bins: usize,
    pub columns: usize,
    pub frames_per_column: u64,
    pub floor_dbfs: f32,
    /// Column-major magnitude in dBFS. Bin frequency is bin × rate / FFT size.
    pub dbfs: Arc<[f32]>,
    pub dsd_analysis: Option<DsdSpectrogramInfo>,
}

impl std::fmt::Debug for SpectrogramData {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.debug_struct("SpectrogramData")
            .field("rate_hz", &self.rate_hz)
            .field("analyzed_range", &(self.start_frame..self.end_frame))
            .field("fft_size", &self.fft_size)
            .field("bins", &self.bins)
            .field("columns", &self.columns)
            .field("frames_per_column", &self.frames_per_column)
            .field("floor_dbfs", &self.floor_dbfs)
            .field("cells", &self.dbfs.len())
            .field("dsd_analysis", &self.dsd_analysis)
            .finish()
    }
}

/// Rates from the software analysis decoder, not from playback or a DAC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DsdSpectrogramInfo {
    pub source_bit_rate_hz: u32,
    pub cutoff_hz: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginInventory {
    pub modules: Vec<PluginInfo>,
    pub version: String,
    pub license_expression: String,
    pub mit_license: String,
    pub apache_license: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginInfo {
    pub id: String,
    pub name: String,
    pub category: String,
    pub info: String,
    pub settings: Option<PluginSettingsPage>,
    /// The requested startup route is not evidence of a connected output.
    pub startup_output: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PluginSettingsPage {
    Sound,
    Playback,
    Dsp,
    Interface,
    Library,
    Network,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioBackend {
    Auto,
    PipeWire,
    Alsa,
    Null,
}

/// Effect of a confirmed durable save or removal of an exact device profile.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DspPresetApplyEffect {
    ApplyAfterStop,
    CurrentUnchanged,
    StoredOnly,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceProfileSaveEffect {
    CurrentUnchanged,
    ApplyAfterStop,
    WhenSelected,
    StoredOnly,
}

/// Authoritative running audio route and an optional durable route to apply.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OutputApplyStatus {
    pub current_backend: AudioBackend,
    pub current_device: Option<String>,
    pub pending: Option<SavedOutputOffer>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SavedOutputOffer {
    pub ticket: u64,
    pub backend: AudioBackend,
    pub device: String,
    /// False until the service permits an explicit apply of this offer.
    pub can_apply: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DsdSetting {
    Auto,
    Native,
    Dop,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PcmRateSetting {
    #[default]
    Original,
    Fixed(u32),
    Family {
        fallback_hz: u32,
        hz_44100_family: u32,
        hz_48000_family: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcmPrecisionOverride {
    S16,
    S24,
    S32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PcmPrecisionSetting {
    pub widen_8_to_16: bool,
    pub widen_16_to_24: bool,
    pub override_precision: Option<PcmPrecisionOverride>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplayGainSourceSetting {
    PlaybackOrder,
    Track,
    Album,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplayGainProcessingSetting {
    None,
    Gain,
    PreventClipping,
    GainAndPreventClipping,
    PreventClippingWithLimiter,
    GainAndPreventClippingWithLimiter,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PcmFirSetting {
    pub divisor: u32,
    pub cutoff_hz: u32,
    pub gain_db: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Bs2bSetting {
    #[default]
    Off,
    Default,
    ChuMoy,
    JanMeier,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DitherSetting {
    #[default]
    Off,
    Tpdf,
    NoiseShaped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DspRackStage {
    GraphicEq,
    ParametricEq,
    Fir,
    Bs2b,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DspRackSetting {
    #[default]
    Automatic,
    Custom(Vec<DspRackStage>),
    /// Preserve malformed on-disk state until the user explicitly repairs it.
    Invalid(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DspSettings {
    pub rack: DspRackSetting,
    pub bs2b: Bs2bSetting,
    pub fir_wav: Option<PathBuf>,
    pub dither: DitherSetting,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DspPresetInfo {
    pub name: String,
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EqualizerDelivery {
    Staged,
    Bypassed,
    NextStream,
    Pending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DspFirInfo {
    pub rate_hz: u32,
    pub channels: u16,
    pub frames: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaybackFollowSettings {
    pub cursor: bool,
    pub scroll: bool,
}

impl Default for PlaybackFollowSettings {
    fn default() -> Self {
        Self {
            cursor: true,
            scroll: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlaylistDensity {
    Compact,
    #[default]
    Normal,
    Relaxed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AppearanceSettings {
    pub playlist_density: PlaylistDensity,
    pub alternating_rows: bool,
    pub selection_palette: PlaylistSelectionPalette,
    pub row_palette: PlaylistRowsPalette,
    pub bar_palette: PlaybackBarsPalette,
    pub visualization_palette: VisualizationPalette,
    pub tab_palette: PlaylistTabsPalette,
    pub playlist_detail_palette: PlaylistDetailPalette,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiColorScheme {
    #[default]
    Auto,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiThemePalette {
    #[default]
    DeaDBeeF,
    Gnome,
    LedMatrix,
}

impl UiThemePalette {
    pub const fn as_key(self) -> &'static str {
        match self {
            Self::DeaDBeeF => "deadbeef",
            Self::Gnome => "gnome",
            Self::LedMatrix => "led_matrix",
        }
    }

    pub fn from_key(key: &str) -> Self {
        match key {
            "gnome" => Self::Gnome,
            "led_matrix" | "matrix" | "vfd_matrix" => Self::LedMatrix,
            _ => Self::DeaDBeeF,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::DeaDBeeF => "DeaDBeeF",
            Self::Gnome => "GNOME",
            Self::LedMatrix => "LED Matrix",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiAccentColor {
    #[default]
    System,
    Blue,
    Teal,
    Green,
    Yellow,
    Orange,
    Red,
    Pink,
    Purple,
    Slate,
}

impl UiAccentColor {
    pub const ALL: [Self; 10] = [
        Self::System,
        Self::Blue,
        Self::Teal,
        Self::Green,
        Self::Yellow,
        Self::Orange,
        Self::Red,
        Self::Pink,
        Self::Purple,
        Self::Slate,
    ];

    pub const fn as_key(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Blue => "blue",
            Self::Teal => "teal",
            Self::Green => "green",
            Self::Yellow => "yellow",
            Self::Orange => "orange",
            Self::Red => "red",
            Self::Pink => "pink",
            Self::Purple => "purple",
            Self::Slate => "slate",
        }
    }

    pub fn from_key(key: &str) -> Self {
        match key {
            "blue" => Self::Blue,
            "teal" => Self::Teal,
            "green" => Self::Green,
            "yellow" => Self::Yellow,
            "orange" => Self::Orange,
            "red" => Self::Red,
            "pink" => Self::Pink,
            "purple" => Self::Purple,
            "slate" => Self::Slate,
            _ => Self::System,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Blue => "Blue",
            Self::Teal => "Teal",
            Self::Green => "Green",
            Self::Yellow => "Yellow",
            Self::Orange => "Orange",
            Self::Red => "Red",
            Self::Pink => "Pink",
            Self::Purple => "Purple",
            Self::Slate => "Slate",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiChromeSettings {
    pub modern_ui: bool,
    pub color_scheme: UiColorScheme,
    pub theme_palette: UiThemePalette,
    pub accent_color: UiAccentColor,
    pub sidebar_visible: bool,
    pub inspector_visible: bool,
}

impl Default for UiChromeSettings {
    fn default() -> Self {
        Self {
            modern_ui: true,
            color_scheme: UiColorScheme::Auto,
            theme_palette: UiThemePalette::DeaDBeeF,
            accent_color: UiAccentColor::System,
            sidebar_visible: true,
            inspector_visible: false,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum IncomingFilesTarget {
    #[default]
    Active,
    Named(String),
    New,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct IncomingFilesSettings {
    pub target: IncomingFilesTarget,
    /// Append to the destination playlist without starting playback.
    pub enqueue_by_default: bool,
    pub add_in_new_playlist: bool,
    /// None preserves external-open playback and in-window load-only defaults.
    pub autoplay_playlist_on_open: Option<bool>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PreferencesValues {
    pub window_titles: crate::window_title::TitleFormats,
    pub appearance: AppearanceSettings,
    pub backend: AudioBackend,
    pub device: Option<String>,
    pub pcm_rate: PcmRateSetting,
    pub pcm_precision: PcmPrecisionSetting,
    pub dsd: DsdSetting,
    /// None selects the existing automatic DSD-to-PCM route.
    pub dsd_pcm_fir: Option<PcmFirSetting>,
    /// The user vouched for DoP on the exact configured PipeWire device.
    pub pipewire_dop_confirmed: bool,
    pub resume_previous: bool,
    pub resume_paused: bool,
    pub bookmark_autosave: bool,
    pub incoming_files: IncomingFilesSettings,
    pub dsp: DspSettings,
    pub bookmark_min_duration_seconds: u64,
    pub stop_after_policy: StopAfterPolicy,
    pub network_user_agent: Option<String>,
    pub network_proxy_enabled: bool,
    pub network_proxy_endpoint: Option<String>,
    pub rg_source: ReplayGainSourceSetting,
    pub rg_processing: ReplayGainProcessingSetting,
    pub rg_preamp_db: f64,
    pub rg_missing_preamp_db: f64,
    pub library_enabled: bool,
    pub library_roots: Vec<PathBuf>,
    pub scan_library_on_startup: bool,
    pub follow_library_links: bool,
    pub notifications: bool,
    pub notification_templates: ddb_desktop::notification_format::Templates,
    pub prevent_sleep_while_playing: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CueDiscoverySettings {
    pub policy: ddb_core::CuePreference,
    pub auto_pair: bool,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct PreferencesSnapshot {
    pub values: PreferencesValues,
    /// A persisted PCM policy that must be repaired via an explicit Save.
    pub pcm_rate_warning: Option<String>,
    pub pcm_precision_warning: Option<String>,
    pub incoming_files_warning: Option<String>,
    pub backends: Vec<AudioBackend>,
    pub current_backend: AudioBackend,
    pub bookmarks_available: bool,
    pub dsd_pcm_fir_available: bool,
    pub medialib_available: bool,
    pub notifications_available: bool,
    /// Whether the app was built with the inhibitor, not whether a provider was found.
    pub sleep_inhibition_available: bool,
}

#[derive(Clone, Debug)]
pub struct DeviceChoice {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrackPropertyValues {
    Absent,
    Common(Vec<String>),
    Mixed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackPropertiesSnapshot {
    pub entries: Vec<EntryId>,
    pub fields: Vec<(String, TrackPropertyValues)>,
    pub technical: Vec<(String, String)>,
    pub editable: bool,
    pub write_ticket: Option<u64>,
    pub read_only_reason: Option<String>,
    /// A single whole local source was identified as FLAC by the file service.
    pub can_verify_flac: bool,
    pub analysis_track: Option<TrackActionTarget>,
    pub cue_reload_track: Option<TrackActionTarget>,
    pub artwork_track: Option<TrackActionTarget>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrackActionTarget {
    pub entry: EntryId,
    pub key: TrackKey,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrackMetadataReloadTarget {
    pub tab: PlaylistId,
    pub revision: u64,
    pub tracks: Vec<TrackActionTarget>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrackGainBatchTarget {
    pub tab: PlaylistId,
    pub revision: u64,
    pub tracks: Vec<TrackActionTarget>,
}

/// Maximum number of action occurrences in a checked ReplayGain review.
pub const MAX_LEGACY_REPLAYGAIN_ROWS: usize = 256;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LegacyReplayGainScope {
    UnscannedPlaylist { tab: PlaylistId, revision: u64 },
    RemoveMarked(TrackGainBatchTarget),
}

#[derive(Clone, Debug, PartialEq)]
pub enum LegacyReplayGainRow {
    Write(TrackGainBatchRow),
    Remove {
        file_name: String,
        fields: Vec<String>,
    },
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LegacyReplayGainSkips {
    pub already_scanned: usize,
    pub unsupported: usize,
    pub duplicate: usize,
    pub unavailable: usize,
    pub unchanged: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LegacyReplayGainReview {
    /// Present only if the checked preview contains at least one planned write.
    pub ticket: Option<u64>,
    /// Examined occurrences: each is represented by one row or one skip.
    pub scanned: usize,
    pub rows: Vec<LegacyReplayGainRow>,
    pub skips: LegacyReplayGainSkips,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrackGainBatchMode {
    PerTrack,
    SingleAlbum,
    ByTags,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TrackGainBatchRow {
    pub title: String,
    pub track_db: f64,
    pub track_peak: f64,
    pub album_db: Option<f64>,
    pub album_peak: Option<f64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrackGainBatchOutcome {
    pub file_name: String,
    pub result: String,
}

/// Maximum exact playlist occurrences for a single checked Trash confirmation.
pub const MAX_TRASH_FILES: usize = 32;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MoveToTrashOutcome {
    pub path: String,
    pub status: String,
}

#[derive(Clone, Debug)]
pub enum FrontCoverEditRequest {
    Image(PathBuf),
    Remove,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrontCoverAction {
    Add,
    Replace,
    Remove,
    Unchanged,
}

#[derive(Clone, Debug)]
pub struct FrontCoverDetails {
    pub format: Option<&'static str>,
    pub width: u32,
    pub height: u32,
    pub byte_len: usize,
}

#[derive(Clone)]
pub struct FrontCoverThumbnail {
    pub mime: &'static str,
    pub width: u32,
    pub height: u32,
    pub bytes: Arc<[u8]>,
}

impl std::fmt::Debug for FrontCoverThumbnail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrontCoverThumbnail")
            .field("mime", &self.mime)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("byte_len", &self.bytes.len())
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct EmbeddedArtworkView {
    /// Native PICTURE blocks, in physical order; preview absence is not absence of the block.
    pub pictures: Vec<EmbeddedArtworkItem>,
    /// Set when the bounded listing could not identify or include every block.
    pub truncated: bool,
}

#[derive(Clone, Debug)]
pub struct EmbeddedArtworkItem {
    /// One-based ordinal among all native PICTURE blocks.
    pub ordinal: u32,
    pub picture_type: u32,
    pub thumbnail: Option<FrontCoverThumbnail>,
}

#[derive(Clone, Debug)]
pub struct FrontCoverView {
    pub file_name: String,
    pub existing: Option<FrontCoverDetails>,
    pub thumbnail: Option<FrontCoverThumbnail>,
}

#[derive(Clone, Debug)]
pub struct FrontCoverSummary {
    pub ticket: u64,
    pub action: FrontCoverAction,
    pub current: FrontCoverView,
    pub proposed: Option<FrontCoverThumbnail>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CueReloadCharset {
    Saved,
    Auto,
    Utf8,
    Windows1251,
    Windows1252,
    ShiftJis,
}

#[derive(Clone, Debug)]
pub struct CueReloadSummary {
    pub ticket: u64,
    pub sheet: String,
    pub charset: Option<String>,
    pub before_title: String,
    pub after_title: String,
    pub before_range: (u64, Option<u64>),
    pub after_range: (u64, Option<u64>),
    pub pregap_frames: u64,
    pub changed: bool,
    pub can_remember_encoding: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReplayGainDestination {
    Flac,
    CueSheet,
}

#[derive(Clone, Debug)]
pub struct TrackReplayGainPreview {
    pub ticket: u64,
    pub destination: ReplayGainDestination,
    pub file_name: String,
    pub gain_db: f64,
    pub peak: f64,
    pub will_write: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrackAnalysis {
    pub start: u64,
    pub end: u64,
    pub rate_hz: u32,
    pub integrated_lufs: Option<f64>,
    pub true_peak_dbtp: Option<f64>,
    pub dynamic_range_db: Option<f64>,
    pub sample_peak: f64,
    pub track_gain_db: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlacVerification {
    NotAvailable,
    Match {
        digest: [u8; 16],
        frames: u64,
    },
    Mismatch {
        expected: [u8; 16],
        actual: [u8; 16],
        frames: u64,
    },
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LibraryViewPreset {
    #[default]
    Folders,
    Artists,
    Genres,
    Albums,
    Custom(u64),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LibraryCustomTree {
    TitleFormat,
    FolderTree,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LibraryCustomFolderScope {
    pub id: u64,
    pub generation: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LibraryCustomPreset {
    pub id: u64,
    pub generation: u64,
    pub name: String,
    pub expressions: Vec<String>,
    pub tree: LibraryCustomTree,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LibraryCustomEdit {
    Add {
        name: String,
        expressions: Vec<String>,
    },
    Replace {
        id: u64,
        generation: u64,
        name: String,
        expressions: Vec<String>,
    },
    Copy {
        id: u64,
        generation: u64,
        name: String,
    },
    Remove {
        id: u64,
        generation: u64,
    },
    Reset {
        expected: Vec<(u64, u64)>,
    },
}

/// Stock slot identity is stable across renames and recipe edits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LibraryStockScope {
    pub view: LibraryViewPreset,
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LibraryStockTree {
    Native(LibraryViewPreset),
    TitleFormat,
    FolderTree,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LibraryStockPreset {
    pub view: LibraryViewPreset,
    pub generation: u64,
    pub name: String,
    pub expressions: Vec<String>,
    pub visible: bool,
    pub tree: LibraryStockTree,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LibraryStockCatalog {
    pub revision: u64,
    pub rows: Vec<LibraryStockPreset>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LibraryStockEdit {
    Replace {
        view: LibraryViewPreset,
        generation: u64,
        name: String,
        expressions: Vec<String>,
    },
    Remove {
        view: LibraryViewPreset,
        generation: u64,
    },
    RestoreDefault {
        view: LibraryViewPreset,
        generation: u64,
    },
    /// Complete ordered permutation, including any currently removed slots.
    Reorder {
        rows: Vec<(LibraryViewPreset, u64)>,
    },
    Duplicate {
        view: LibraryViewPreset,
        generation: u64,
        name: String,
    },
    ResetAll,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LibraryPresetKey {
    Category(Option<String>),
    Album {
        category: Option<String>,
        artist: Option<String>,
        title: Option<String>,
        disc: Option<String>,
    },
    Track {
        category: Option<String>,
        artist: Option<String>,
        title: Option<String>,
        disc: Option<String>,
        track: TrackKey,
    },
    Custom {
        generation: u64,
        parts: Vec<Option<String>>,
        track: Option<TrackKey>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LibraryPresetNode {
    pub key: LibraryPresetKey,
    pub title: String,
    pub track_count: usize,
    pub expandable: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LibraryFolderTrack {
    pub key: TrackKey,
    pub title: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LibraryGroupKey {
    /// Bind a physical folder or leaf to the exact custom folder recipe.
    CustomFolder {
        scope: LibraryCustomFolderScope,
        node: Box<LibraryGroupKey>,
    },
    /// Bind a selection to the stock recipe from which it was displayed.
    Stock {
        scope: LibraryStockScope,
        node: Box<LibraryGroupKey>,
    },
    Preset {
        view: LibraryViewPreset,
        node: LibraryPresetKey,
    },
    Folder {
        root: PathBuf,
        path: PathBuf,
    },
    FolderTrack {
        root: PathBuf,
        path: PathBuf,
        track: TrackKey,
    },
    Album {
        artist: Option<String>,
        title: Option<String>,
    },
}

#[derive(Clone, Debug)]
pub enum LibraryArtwork {
    LocalFile(PathBuf),
    Embedded(Arc<[u8]>),
}

#[derive(Clone, Debug)]
pub struct LibraryGroup {
    pub key: LibraryGroupKey,
    pub track_count: usize,
    pub artwork: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct LibraryPage {
    pub revision: u64,
    pub groups: Vec<LibraryGroup>,
    pub has_more: bool,
}

/// Bind an action to the already displayed result, not pending search text.
#[derive(Clone, Debug)]
pub struct LibrarySelection {
    pub revision: u64,
    pub filter: String,
    pub key: LibraryGroupKey,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LiveVisualViews {
    pub levels: bool,
    pub spectrum: bool,
    pub oscilloscope: bool,
    pub waveform: bool,
}

impl LiveVisualViews {
    pub fn any(self) -> bool {
        self.levels || self.spectrum || self.oscilloscope || self.waveform
    }
}

/// Latest observations of submitted PCM, not of physical DAC output.
#[derive(Clone, Debug)]
pub enum LiveVisualState {
    Idle,
    Pending { epoch: u64, format: WireFormat },
    RawUnsupported { epoch: u64, format: WireFormat },
    Data(LiveVisualData),
}

#[derive(Clone, Debug)]
pub struct LiveVisualData {
    pub epoch: u64,
    pub format: WireFormat,
    /// First frame of this continuous presentation; changes after a discontinuity.
    pub first_output_frame: u64,
    /// Exclusive end position of submitted frames covered by this state.
    pub through_output_frame: u64,
    pub levels: Option<LiveLevels>,
    pub spectrum: Option<LiveSpectrum>,
    pub oscilloscope: Option<LiveOscilloscope>,
    pub waveform: Option<LiveWaveform>,
}

#[derive(Clone, Copy, Debug)]
pub struct LiveChannelLevel {
    /// Maximum absolute PCM sample since the preceding snapshot. Not true peak.
    pub sample_peak: f32,
    /// 300 ms VU-style deflection. 0 VU is calibrated to -18 dBFS RMS.
    pub vu: Option<f32>,
}

#[derive(Clone, Debug)]
pub struct LiveLevels {
    pub measured_frames: u64,
    pub channels: Arc<[LiveChannelLevel]>,
    /// Unknown before the full window, for silence, or on unmeasurable layouts.
    pub momentary_lufs: Option<f64>,
    pub short_term_lufs: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct LiveSpectrum {
    pub fft_frames: usize,
    /// One-sided linear peak amplitudes. Bin k is k * wire rate / FFT size Hz.
    pub amplitudes: Arc<[f32]>,
}

#[derive(Clone, Debug)]
pub struct LiveOscilloscope {
    pub first_output_frame: u64,
    /// Actual consecutive PCM frames, interleaved by output channel.
    pub interleaved_samples: Arc<[f32]>,
}

#[derive(Clone, Copy, Debug)]
pub struct LiveWaveformColumn {
    pub min: f32,
    pub max: f32,
}

#[derive(Clone, Debug)]
pub struct LiveWaveform {
    pub first_output_frame: u64,
    pub frames_per_column: u32,
    /// Recent signed min/max PCM envelopes, not a whole-file seek preview.
    pub columns: Arc<[LiveWaveformColumn]>,
}

pub trait LiveVisualControl: Send + Sync {
    /// Called from GTK. Publish interest without blocking or audio/device I/O.
    fn set_views(&self, views: LiveVisualViews);

    /// Do not block GTK. None means no new state could be read; use Idle to clear a view.
    fn latest(&self) -> Option<Arc<LiveVisualState>>;
}

/// Preview of one validated query against one immutable index; no playlist was changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SmartPlaylistPreview {
    pub ticket: u64,
    pub matches: usize,
    pub title_sample: Vec<String>,
    pub offline_roots: usize,
}

/// Files are explicitly chosen by the user. Profile means its config file only.
#[derive(Clone, Debug)]
pub enum LegacyConfigSource {
    File(PathBuf),
    Profile(PathBuf),
}

#[derive(Clone, Debug, Default)]
pub struct MigrationInputs {
    pub config: Option<LegacyConfigSource>,
    pub playlists: Vec<PathBuf>,
    pub equalizer_preset: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationPlaylist {
    pub source_index: usize,
    pub name: String,
    pub file_name: String,
    pub tracks: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationWindowTitle {
    pub mode: crate::window_title::WindowTitleMode,
    pub expression: String,
    pub example: Result<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationPreview {
    pub ticket: u64,
    pub playlists: Vec<MigrationPlaylist>,
    pub preferences: Vec<(PreferenceField, bool)>,
    pub window_titles: Vec<MigrationWindowTitle>,
    pub warnings: Vec<String>,
    pub review_only: Vec<String>,
    pub applicable_extras: Vec<ddb_core::migration::MigrationExtra>,
}

pub trait FileControl: Send + Sync {
    /// Optional service for an explicitly started blind PCM comparison.
    fn abx(&self) -> Option<Arc<dyn crate::abx_control::AbxControl>> {
        None
    }

    /// Called off the GTK main thread. Successful replies indicate completed work.
    fn execute(&self, request: FileRequest) -> Result<FileReply, String>;

    /// Cached policy and verified StatusNotifier watcher. Must not perform I/O.
    fn close_to_tray_available(&self) -> bool {
        false
    }

    /// Reports whether the normal Quit path has an authoritative checkpoint owner.
    /// Must not do I/O. Standalone frontends without profile storage return false.
    fn supports_session_exit(&self) -> bool {
        false
    }

    /// Reports whether this build has checked local metadata reload. Must not perform I/O.
    fn can_reload_metadata(&self) -> bool {
        false
    }

    /// Reports whether the native local FLAC ReplayGain actions are connected.
    fn can_edit_legacy_replaygain(&self) -> bool {
        false
    }

    /// Reports whether local relocation is connected. Must not perform I/O.
    fn can_relocate_local(&self) -> bool {
        false
    }

    /// Reports whether checked system Trash is available. Must not perform I/O.
    fn can_move_files_to_trash(&self) -> bool {
        false
    }

    /// Reports whether this build has a WAVE preview/run service. Must not perform I/O.
    fn can_convert(&self) -> bool {
        false
    }

    /// Reports whether Smart Playlist editing and rescan are connected. Does no I/O.
    /// Reports whether both current profile storage and migration are available.
    fn can_migrate_legacy(&self) -> bool {
        false
    }

    fn can_edit_smart_playlists(&self) -> bool {
        false
    }

    fn live_visual(&self) -> Option<Arc<dyn LiveVisualControl>> {
        None
    }
}

pub(crate) async fn ask(
    service: Arc<dyn FileControl>,
    request: FileRequest,
) -> Result<FileReply, String> {
    gio::spawn_blocking(move || service.execute(request))
        .await
        .map_err(|_| "file operation did not finish".to_owned())?
}

const FORMATS: [&str; 5] = ["json", "m3u8", "m3u", "pls", "xspf"];

fn source_format(path: Option<&std::path::Path>) -> &'static str {
    path.and_then(|path| path.extension())
        .and_then(|ext| ext.to_str())
        .and_then(|ext| {
            FORMATS
                .iter()
                .copied()
                .find(|format| ext.eq_ignore_ascii_case(format))
        })
        .unwrap_or("json")
}

fn default_name(title: &str, format: &str) -> String {
    let cleaned: String = title
        .trim()
        .chars()
        .take(100)
        .map(|c| {
            if c.is_control() || "/\\:*?\"<>|".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('.');
    format!(
        "{}.{format}",
        if cleaned.is_empty() {
            "playlist"
        } else {
            cleaned
        }
    )
}

fn active(control: &dyn Control) -> Option<TabSnapshot> {
    let snap = control.snapshot();
    snap.tabs
        .iter()
        .find(|tab| Some(tab.id) == snap.active)
        .cloned()
}

#[derive(Clone, Copy)]
enum Operation {
    OpenMedia,
    AddFiles,
    AddFolder,
    OpenPlaylist,
    New,
    Save,
    SaveAs,
    Close,
}

struct SaveOptions {
    selection: u32,
    relative: bool,
}

async fn pick_save_options(
    window: &gtk::ApplicationWindow,
    source: Option<&Path>,
    previous_relative: bool,
) -> Option<SaveOptions> {
    type Reply = Rc<RefCell<(Option<Option<SaveOptions>>, Option<Waker>)>>;
    fn complete(reply: &Reply, value: Option<SaveOptions>) {
        let mut state = reply.borrow_mut();
        if state.0.is_none() {
            state.0 = Some(value);
            if let Some(waker) = state.1.take() {
                waker.wake();
            }
        }
    }
    let reply: Reply = Rc::new(RefCell::new((None, None)));
    let dialog = crate::overlay_dialog::Sheet::new(
        window,
        "Playlist export format",
        380,
        -1,
        false,
    );
    dialog.set_resizable(false);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
    content.set_margin_start(16);
    content.set_margin_end(16);
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    content.append(
        &gtk::Label::builder()
            .label("Save playlist as")
            .xalign(0.0)
            .build(),
    );
    let format = gtk::DropDown::from_strings(&["JSON", "M3U8", "M3U", "PLS", "XSPF"]);
    format.set_selected(
        FORMATS
            .iter()
            .position(|&fmt| fmt == source_format(source))
            .unwrap_or(0) as u32,
    );
    content.append(&format);
    let relative = gtk::CheckButton::with_label("Write relative paths");
    relative.set_active(previous_relative);
    content.append(&relative);
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    actions.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    let next = gtk::Button::with_label("Choose location…");
    next.add_css_class("suggested-action");
    actions.append(&cancel);
    actions.append(&next);
    content.append(&actions);
    dialog.set_child(Some(&content));
    dialog.set_default_widget(Some(&next));
    let state = reply.clone();
    dialog.connect_close_request(move || {
        complete(&state, None);
        glib::Propagation::Proceed
    });
    let weak = dialog.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(dialog) = weak.upgrade() {
            dialog.close();
        }
    });
    let state = reply.clone();
    let weak = dialog.downgrade();
    next.connect_clicked(move |_| {
        complete(
            &state,
            Some(SaveOptions {
                selection: format.selected() + 1,
                relative: relative.is_active(),
            }),
        );
        if let Some(dialog) = weak.upgrade() {
            dialog.close();
        }
    });
    let weak = dialog.downgrade();
    dialog.on_escape(move || {
        if let Some(dialog) = weak.upgrade() {
            dialog.close();
        }
    });
    dialog.present();
    std::future::poll_fn(|cx| {
        let mut state = reply.borrow_mut();
        if let Some(value) = state.0.take() {
            return Poll::Ready(value);
        }
        state.1 = Some(cx.waker().clone());
        Poll::Pending
    })
    .await
}

async fn playlist_picker_folder(
    service: &Arc<dyn FileControl>,
    source: Option<&Path>,
) -> Option<PathBuf> {
    // Save As for a bound tab always starts beside that tab's own file.
    if let Some(folder) = source.and_then(Path::parent).filter(|p| p.is_absolute()) {
        return Some(folder.to_path_buf());
    }
    match ask(service.clone(), FileRequest::PlaylistPickerFolder).await {
        Ok(FileReply::PlaylistPickerFolder(folder)) => folder,
        _ => None,
    }
}

async fn remember_playlist_choice(service: &Arc<dyn FileControl>, path: &Path) {
    if let Some(folder) = path.parent().filter(|p| p.is_absolute()) {
        // This convenience preference must not block opening or saving the
        // selected file if the profile directory is temporarily unwritable.
        let _ = ask(
            service.clone(),
            FileRequest::RememberPlaylistPickerFolder(folder.to_path_buf()),
        )
        .await;
    }
}

async fn save_conflicted_playlist_copy(
    window: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    conflict: ddb_core::PlaylistSaveConflict,
) -> bool {
    let review = adw::AlertDialog::builder()
        .heading("The playlist file was not overwritten")
        .body(format!(
            "{}\n{}\n\nYour edits are still open. Save them to a new JSON file, or Cancel to keep this tab as it is.",
            conflict.path().display(),
            conflict.reason()
        ))
        .close_response("cancel")
        .default_response("cancel")
        .build();
    adw::prelude::AlertDialogExt::add_response(&review, "cancel", "Cancel");
    adw::prelude::AlertDialogExt::add_response(&review, "copy", "Save a copy…");
    adw::prelude::AlertDialogExt::set_response_appearance(
        &review,
        "copy",
        adw::ResponseAppearance::Suggested,
    );
    if adw::prelude::AlertDialogExtManual::choose_future(review, window).await != "copy" {
        return false;
    }

    let path = conflict.path();
    let dialog = gtk::FileDialog::builder()
        .title("Save a playlist copy")
        .modal(true)
        .build();
    if let Some(folder) = path.parent() {
        dialog.set_initial_folder(Some(&gio::File::for_path(folder)));
    }
    let basename = path
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or("Playlist");
    dialog.set_initial_name(Some(&default_name(&format!("{basename}-copy"), "json")));
    let Ok(file) = dialog.save_future(Some(window)).await else {
        return false;
    };

    let Some(destination) = file.path() else {
        show_copy_problem(window, "Choose a new local JSON file.");
        return false;
    };
    match ask(
        service.clone(),
        FileRequest::SaveConflictCopy {
            review: conflict.review().clone(),
            destination: destination.clone(),
        },
    )
    .await
    {
        Ok(FileReply::Done) => {
            remember_playlist_choice(&service, &destination).await;
            true
        }
        Ok(_) => {
            show_copy_problem(window, "The player did not confirm writing the copy.");
            false
        }
        Err(error) => {
            show_copy_problem(window, &error);
            false
        }
    }
}

fn show_copy_problem(window: &gtk::ApplicationWindow, reason: &str) {
    let dialog = adw::AlertDialog::builder()
        .heading("Playlist copy not confirmed")
        .body(reason)
        .close_response("ok")
        .default_response("ok")
        .build();
    adw::prelude::AlertDialogExt::add_response(&dialog, "ok", "OK");
    adw::prelude::AdwDialogExt::present(&dialog, Some(window));
}

fn open_chooser_result<T>(result: Result<T, glib::Error>) -> Result<Option<T>, String> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error)
            if error.matches(gtk::DialogError::Dismissed)
                || error.matches(gtk::DialogError::Cancelled)
                || error.matches(gio::IOErrorEnum::Cancelled) =>
        {
            Ok(None)
        }
        Err(error) => Err(format!("Could not open the file chooser: {error}")),
    }
}

async fn operate(
    operation: Operation,
    window: gtk::ApplicationWindow,
    control: Arc<dyn Control>,
    service: Arc<dyn FileControl>,
    relative: Rc<Cell<bool>>,
) -> Result<bool, String> {
    match operation {
        Operation::New => {
            ask(service, FileRequest::NewTab).await?;
        }
        Operation::OpenMedia => {
            let tab = active(control.as_ref()).ok_or("No active playlist")?;
            let dialog = gtk::FileDialog::builder()
                .title("Open File(s)…")
                .modal(true)
                .build();
            let Some(list) = open_chooser_result(dialog.open_multiple_future(Some(&window)).await)?
            else {
                return Ok(false);
            };
            let paths = (0..list.n_items())
                .map(|i| {
                    list.item(i)
                        .and_then(|item| item.downcast::<gio::File>().ok())
                        .and_then(|file| file.path())
                        .ok_or("Open requires local music files")
                })
                .collect::<Result<Vec<_>, _>>()?;
            if paths.is_empty() {
                return Ok(false);
            }
            let FileReply::Done = ask(
                service,
                FileRequest::OpenMedia {
                    tab: tab.id,
                    revision: tab.revision,
                    paths,
                },
            )
            .await?
            else {
                return Err("The player did not confirm opening the music files".into());
            };
        }
        Operation::AddFiles => {
            let dialog = gtk::FileDialog::builder()
                .title("Add music")
                .modal(true)
                .build();
            let Ok(list) = dialog.open_multiple_future(Some(&window)).await else {
                return Ok(false);
            };
            let paths: Vec<_> = (0..list.n_items())
                .filter_map(|i| list.item(i))
                .filter_map(|item| item.downcast::<gio::File>().ok())
                .filter_map(|file| file.path())
                .collect();
            if paths.is_empty() {
                return Err("Select local music files".into());
            }
            if crate::batch_two_ui::import_with_progress(
                window.upcast_ref(), service, MediaImportTarget::Preferred,
                paths, BrowserImportDisposition::Add,
            ).await?.is_none() {
                return Ok(false);
            }
        }
        Operation::AddFolder => {
            let dialog = gtk::FileDialog::builder()
                .title("Add music folder")
                .modal(true)
                .build();
            let Ok(file) = dialog.select_folder_future(Some(&window)).await else {
                return Ok(false);
            };
            let path = file.path().ok_or("Select a local folder")?;
            if crate::batch_two_ui::import_with_progress(
                window.upcast_ref(), service, MediaImportTarget::Preferred,
                vec![path], BrowserImportDisposition::Add,
            ).await?.is_none() {
                return Ok(false);
            }
        }
        Operation::OpenPlaylist => {
            let dialog = gtk::FileDialog::builder()
                .title("Open playlist")
                .modal(true)
                .build();
            if let Some(folder) = playlist_picker_folder(&service, None).await {
                dialog.set_initial_folder(Some(&gio::File::for_path(folder)));
            }
            let Some(file) = open_chooser_result(dialog.open_future(Some(&window)).await)? else {
                return Ok(false);
            };
            let path = file.path().ok_or("Select a local playlist")?;
            remember_playlist_choice(&service, &path).await;
            let FileReply::Done = ask(service, FileRequest::OpenPlaylist(path)).await? else {
                return Err("The player did not confirm opening the playlist".into());
            };
        }
        Operation::Save | Operation::SaveAs | Operation::Close => {
            let tab = active(control.as_ref()).ok_or("No active playlist")?;
            let FileReply::Info { source, dirty } =
                ask(service.clone(), FileRequest::Inspect { tab: tab.id }).await?
            else {
                return Err("Player did not return playlist information".into());
            };
            let closing = matches!(operation, Operation::Close);
            if closing {
                if !dirty {
                    ask(
                        service,
                        FileRequest::Close {
                            tab: tab.id,
                            revision: tab.revision,
                            discard: false,
                        },
                    )
                    .await?;
                    return Ok(true);
                }
                let warning = adw::AlertDialog::builder()
                    .heading(format!("Save changes to {}?", tab.title))
                    .body(
                        "Closing without saving will discard the current version of this playlist.",
                    )
                    .close_response("cancel")
                    .default_response("save")
                    .build();
                adw::prelude::AlertDialogExt::add_response(&warning, "cancel", "Cancel");
                adw::prelude::AlertDialogExt::add_response(
                    &warning,
                    "discard",
                    "Close without saving",
                );
                adw::prelude::AlertDialogExt::add_response(&warning, "save", "Save");
                adw::prelude::AlertDialogExt::set_response_appearance(
                    &warning,
                    "discard",
                    adw::ResponseAppearance::Destructive,
                );
                adw::prelude::AlertDialogExt::set_response_appearance(
                    &warning,
                    "save",
                    adw::ResponseAppearance::Suggested,
                );
                match adw::prelude::AlertDialogExtManual::choose_future(warning, &window)
                    .await
                    .as_str()
                {
                    "discard" => {
                        ask(
                            service,
                            FileRequest::Close {
                                tab: tab.id,
                                revision: tab.revision,
                                discard: true,
                            },
                        )
                        .await?;
                        return Ok(true);
                    }
                    "save" => {}
                    _ => return Ok(false),
                }
            }
            let writable_source = source
                .as_deref()
                .and_then(std::path::Path::extension)
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    FORMATS
                        .iter()
                        .any(|format| ext.eq_ignore_ascii_case(format))
                });
            let must_choose = matches!(operation, Operation::SaveAs) || !writable_source;
            let options = if must_choose {
                let Some(options) =
                    pick_save_options(&window, source.as_deref(), relative.get()).await
                else {
                    return Ok(false);
                };
                options
            } else {
                SaveOptions {
                    selection: 0,
                    relative: relative.get(),
                }
            };
            let format = options
                .selection
                .checked_sub(1)
                .and_then(|index| FORMATS.get(index as usize).copied())
                .unwrap_or_else(|| source_format(source.as_deref()));
            let destination = if must_choose {
                let dialog = gtk::FileDialog::builder()
                    .title("Save playlist as")
                    .modal(true)
                    .build();
                if let Some(folder) = playlist_picker_folder(&service, source.as_deref()).await {
                    dialog.set_initial_folder(Some(&gio::File::for_path(folder)));
                }
                let suggestion = source
                    .as_ref()
                    .and_then(|path| path.file_stem())
                    .and_then(|stem| stem.to_str())
                    .unwrap_or(&tab.title);
                dialog.set_initial_name(Some(&default_name(suggestion, format)));
                let Ok(file) = dialog.save_future(Some(&window)).await else {
                    return Ok(false);
                };
                let path = file.path().ok_or("Select a local destination")?;
                remember_playlist_choice(&service, &path).await;
                if !path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case(format))
                {
                    return Err(format!(
                        "Use the .{format} extension for the selected format"
                    ));
                }
                Some(path)
            } else {
                None
            };
            let mut request = SaveRequest {
                tab: tab.id,
                revision: tab.revision,
                expected_origin: source,
                destination,
                relative: options.relative,
                allow_loss: false,
            };
            let mut reply = ask(service.clone(), FileRequest::Save(request.clone())).await?;
            let mut lossy = false;
            if let FileReply::Loss(count) = reply {
                let warning = adw::AlertDialog::builder()
                    .heading(format!("{count} track(s) cannot be stored in this format"))
                    .body("Use JSON to keep CUE and other subtracks. Exporting without them does not mark this tab as saved.")
                    .close_response("cancel")
                    .default_response("cancel")
                    .build();
                adw::prelude::AlertDialogExt::add_response(&warning, "cancel", "Cancel");
                adw::prelude::AlertDialogExt::add_response(
                    &warning,
                    "export",
                    "Export without them",
                );
                adw::prelude::AlertDialogExt::set_response_appearance(
                    &warning,
                    "export",
                    adw::ResponseAppearance::Destructive,
                );
                if adw::prelude::AlertDialogExtManual::choose_future(warning, &window).await
                    != "export"
                {
                    return Ok(false);
                }
                request.allow_loss = true;
                lossy = true;
                reply = ask(service.clone(), FileRequest::Save(request)).await?;
            }
            match reply {
                FileReply::Done if lossy => {
                    // The omitted rows remain dirty and Close cannot silently discard them.
                    return Ok(true);
                }
                FileReply::Done => {}
                FileReply::SaveConflict(conflict) => {
                    if !save_conflicted_playlist_copy(&window, service.clone(), conflict).await {
                        return Ok(false);
                    }
                }
                _ => return Err("The player did not confirm saving the playlist".into()),
            }
            relative.set(options.relative);
            if closing {
                ask(
                    service,
                    FileRequest::Close {
                        tab: tab.id,
                        revision: tab.revision,
                        discard: false,
                    },
                )
                .await?;
            }
        }
    }
    Ok(true)
}

/// GTK-local guard for our native choosers and their continuation. A
/// portal-backed chooser may not have a GTK toplevel to discover on Quit.
#[derive(Default)]
pub(crate) struct WindowFileWork {
    active: Cell<usize>,
    exiting: Cell<bool>,
}

impl WindowFileWork {
    pub(super) fn start(self: &Rc<Self>) -> Option<WindowFileJob> {
        if self.exiting.get() {
            return None;
        }
        self.active.set(self.active.get() + 1);
        Some(WindowFileJob(self.clone()))
    }

    pub(super) fn try_exit(&self) -> bool {
        if self.active.get() != 0 || self.exiting.get() {
            return false;
        }
        self.exiting.set(true);
        true
    }

    pub(super) fn is_exiting(&self) -> bool {
        self.exiting.get()
    }

    pub(super) fn stay(&self) {
        self.exiting.set(false);
    }
}

pub(crate) struct WindowFileJob(Rc<WindowFileWork>);

impl Drop for WindowFileJob {
    fn drop(&mut self) {
        self.0.active.set(self.0.active.get() - 1);
    }
}

pub(crate) fn install(
    window: &gtk::ApplicationWindow,
    control: Arc<dyn Control>,
    service: Arc<dyn FileControl>,
    notice: &gtk::Label,
    runtime_notice: &Rc<crate::runtime_notice::RuntimeNotice>,
    file_work: Rc<WindowFileWork>,
) {
    let relative = Rc::new(Cell::new(false));
    for (action, operation, accelerator) in [
        ("open-media", Operation::OpenMedia, "<Control>o"),
        ("add-files", Operation::AddFiles, ""),
        ("add-folder", Operation::AddFolder, "<Control><Shift>o"),
        ("open-playlist", Operation::OpenPlaylist, ""),
        ("new-playlist", Operation::New, "<Control>t"),
        ("save-playlist", Operation::Save, "<Control>s"),
        ("save-playlist-as", Operation::SaveAs, "<Control><Shift>s"),
        ("close-playlist", Operation::Close, "<Control>w"),
    ] {
        let command = gio::SimpleAction::new(action, None);
        let service = service.clone();
        let control = control.clone();
        let weak_window = window.downgrade();
        let weak_notice = notice.downgrade();
        let relative = relative.clone();
        let file_work = file_work.clone();
        let runtime_notice = runtime_notice.clone();
        command.connect_activate(move |_, _| {
            let (Some(window), Some(notice)) = (weak_window.upgrade(), weak_notice.upgrade())
            else {
                return;
            };
            let Some(job) = file_work.start() else {
                return;
            };
            let control = control.clone();
            let service = service.clone();
            let relative = relative.clone();
            let runtime_notice = runtime_notice.clone();
            glib::MainContext::default().spawn_local(async move {
                let _job = job;
                let outcome = operate(operation, window.clone(), control, service, relative).await;
                if matches!(operation, Operation::OpenMedia | Operation::OpenPlaylist) {
                    runtime_notice.open_finished(outcome);
                    return;
                }
                match outcome {
                    Ok(true) => {
                        notice.set_label("");
                        let _ = gtk::prelude::WidgetExt::activate_action(
                            &window,
                            "win.reload-recent-playlists",
                            None,
                        );
                    }
                    Ok(false) => {}
                    Err(message) => notice.set_label(&message),
                }
            });
        });
        window.add_action(&command);
        if let (false, Some(app)) = (accelerator.is_empty(), window.application()) {
            app.set_accels_for_action(&format!("win.{action}"), &[accelerator]);
        }
    }
    let drop_target = gtk::DropTarget::new(
        gtk::gdk::FileList::static_type(),
        gtk::gdk::DragAction::COPY,
    );
    let weak_notice = notice.downgrade();
    let drop_control = control.clone();
    drop_target.connect_drop(move |_, value, _, _| {
        let Ok(files) = value.get::<gtk::gdk::FileList>() else {
            return false;
        };
        let paths: Vec<_> = files.files().iter().filter_map(gio::File::path).collect();
        if paths.is_empty() {
            return false;
        }
        let Some(job) = file_work.start() else {
            return false;
        };
        let Some(tab) = active(drop_control.as_ref()) else {
            return false;
        };
        let service = service.clone();
        let weak_notice = weak_notice.clone();
        glib::MainContext::default().spawn_local(async move {
            let _job = job;
            let result = ask(
                service,
                FileRequest::OpenMedia {
                    tab: tab.id,
                    revision: tab.revision,
                    paths,
                },
            )
            .await;
            if let Some(notice) = weak_notice.upgrade() {
                match result {
                    Ok(FileReply::Done) => notice.set_text(""),
                    Err(message) => notice.set_text(&message),
                    _ => notice.set_text("The player did not confirm opening the dropped files."),
                }
            }
        });
        true
    });
    window.add_controller(drop_target);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_typed_open_cancellation_is_quiet() {
        for error in [
            glib::Error::new(gtk::DialogError::Dismissed, "fixture dismiss"),
            glib::Error::new(gtk::DialogError::Cancelled, "fixture cancel"),
            glib::Error::new(gio::IOErrorEnum::Cancelled, "fixture Gio cancel"),
        ] {
            assert_eq!(open_chooser_result::<()>(Err(error)), Ok(None));
        }
        let failure = glib::Error::new(gtk::DialogError::Failed, "fixture cannot open chooser");
        assert_eq!(
            open_chooser_result::<()>(Err(failure)),
            Err("Could not open the file chooser: fixture cannot open chooser".into())
        );
        assert_eq!(open_chooser_result(Ok(42)), Ok(Some(42)));
    }

    #[test]
    fn filename_never_carries_directories_or_wrong_format() {
        assert_eq!(
            default_name("../First/Second", "m3u8"),
            "_First_Second.m3u8"
        );
        assert_eq!(default_name("...", "xspf"), "playlist.xspf");
        assert_eq!(source_format(Some(std::path::Path::new("mix.PLS"))), "pls");
        assert_eq!(
            source_format(Some(std::path::Path::new("old.dbpl"))),
            "json"
        );
    }
}
