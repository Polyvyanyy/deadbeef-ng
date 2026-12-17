//! GTK-independent payloads transported by the asynchronous file service.
use super::{ConversionRow, DitherSetting, TrackActionTarget, TrackGainBatchTarget, WavePreset};
use ddb_plugin_api::{PcmRackPreferences, TagMap};
mod batch_two;
pub use batch_two::*;
mod batch_three;
pub use batch_three::*;
use std::{
    path::PathBuf,
    sync::{
        atomic::AtomicBool,
        mpsc::{self, Receiver, SyncSender},
        Arc,
    },
};

#[derive(Clone, Debug)]
pub enum ReleaseRequest {
    BatchTwo(BatchTwoRequest),
    BatchThree(BatchThreeRequest),
    Conversion(ConversionRequest),
    ReplayGain(ReplayGainRequest),
    Metadata(MetadataRequest),
    DspRackLoad,
    DspRackSave(PcmRackPreferences),
    TrackEqSave {
        target: TrackActionTarget,
        settings: ddb_core::track_eq::SuperEqPreset,
    },
    DecodersLoad,
    SoundFontSave(Option<PathBuf>),
    AudioStreams(TrackActionTarget),
    SetAudioStream {
        target: TrackActionTarget,
        stream: u32,
    },
}

#[derive(Clone, Debug)]
pub enum ReleaseReply {
    BatchTwo(BatchTwoReply),
    BatchThree(BatchThreeReply),
    ConversionPresets(Vec<CodecPreset>),
    ConversionPreviewCancelled,
    ConversionPreview {
        ticket: u64,
        outputs: Vec<PathBuf>,
    },
    ConversionDone(Vec<PathBuf>),
    ReplayGainPreview {
        ticket: u64,
        rows: Vec<ReplayGainResult>,
    },
    MetadataPreview {
        ticket: u64,
        rows: Vec<MetadataPreviewRow>,
    },
    DspRack(PcmRackPreferences),
    Decoders(DecoderPreferences),
    AudioStreams(Vec<AudioStreamChoice>),
    Done,
}

/// Backend publishes best-effort bounded updates; the terminal result always
/// comes separately from FileControl::execute. Neither side waits on the queue.
#[derive(Clone, Debug)]
pub struct FileJob {
    pub cancel: Arc<AtomicBool>,
    progress: SyncSender<FileProgress>,
}

impl FileJob {
    pub fn channel() -> (Self, Receiver<FileProgress>) {
        let (progress, receiver) = mpsc::sync_channel(32);
        (
            Self {
                cancel: Arc::new(AtomicBool::new(false)),
                progress,
            },
            receiver,
        )
    }

    pub fn publish(&self, progress: FileProgress) {
        let _ = self.progress.try_send(progress);
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileProgress {
    pub completed: usize,
    pub total: usize,
    pub current: Option<String>,
    /// 0 to 1_000 for the current item, if it has a known duration.
    pub item_permille: Option<u16>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConversionCodec {
    Wave(WavePreset),
    Flac,
    Mp3V0,
    Mp3Cbr320,
    Opus,
    Vorbis,
    AacM4a,
    Alac,
    WavPack,
    /// Spawn argv directly; never interpret it as shell code.
    Command {
        program: PathBuf,
        args: Vec<String>,
        extension: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CodecAvailability {
    Available,
    Missing {
        program: String,
        package: Option<String>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CodecPreset {
    pub id: String,
    pub name: String,
    pub codec: ConversionCodec,
    pub availability: CodecAvailability,
    pub readonly: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CodecPresetEdit {
    /// An existing custom preset to replace; None asks the backend for a new id.
    pub existing_id: Option<String>,
    pub name: String,
    pub codec: ConversionCodec,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CodecConversionOptions {
    pub rows: Vec<ConversionRow>,
    pub folder: PathBuf,
    pub preset_id: String,
    pub filename_pattern: Option<String>,
    pub preserve_structure: bool,
    pub dsp_rack: bool,
    pub replay_gain: bool,
    pub dither: DitherSetting,
    pub copy_tags: bool,
    pub copy_cover: bool,
    pub copy_folder_art: bool,
    pub merge: bool,
    pub write_cue: bool,
    pub sanitize_filenames: bool,
}

#[derive(Clone, Debug)]
pub enum ConversionRequest {
    Presets,
    SavePreset(CodecPresetEdit),
    RemovePreset { id: String },
    Preview { options: CodecConversionOptions, job: FileJob },
    Run { ticket: u64, job: FileJob },
    Discard { ticket: u64 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReplayGainScanMode {
    PerTrack,
    ByAlbumTags,
    SingleAlbum,
    UnscannedOnly,
    Remove,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ReplayGainValues {
    pub track_gain_db: Option<f64>,
    pub track_peak: Option<f64>,
    pub album_gain_db: Option<f64>,
    pub album_peak: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ReplayGainResult {
    pub target: TrackActionTarget,
    pub title: String,
    pub previous: ReplayGainValues,
    pub proposed: ReplayGainValues,
    pub problem: Option<String>,
}

#[derive(Clone, Debug)]
pub enum ReplayGainRequest {
    Preview {
        target: TrackGainBatchTarget,
        mode: ReplayGainScanMode,
        job: FileJob,
    },
    Apply {
        ticket: u64,
        job: FileJob,
    },
    Discard {
        ticket: u64,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArtworkKind {
    Front,
    Back,
}

#[derive(Clone, Debug)]
pub enum ArtworkEdit {
    Import { kind: ArtworkKind, image: PathBuf },
    Remove(ArtworkKind),
}

#[derive(Clone, Debug)]
pub enum MetadataEdit {
    FillFromFilename {
        pattern: String,
    },
    RenameFromTags {
        pattern: String,
        destination_root: Option<PathBuf>,
    },
}

#[derive(Clone, Debug)]
pub enum MetadataRequest {
    Preview {
        target: TrackGainBatchTarget,
        edit: MetadataEdit,
        job: FileJob,
    },
    PreviewArtwork {
        target: TrackActionTarget,
        edit: ArtworkEdit,
    },
    SaveArtwork {
        target: TrackActionTarget,
        kind: ArtworkKind,
        output: PathBuf,
    },
    Apply {
        ticket: u64,
        job: FileJob,
    },
    Discard {
        ticket: u64,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MetadataPreviewRow {
    pub target: TrackActionTarget,
    pub source: PathBuf,
    pub destination: Option<PathBuf>,
    pub tags: TagMap,
    pub problem: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioStreamChoice {
    pub index: u32,
    pub format: ddb_plugin_api::Format,
    pub codec: Option<ddb_plugin_api::SourceCodec>,
    pub selected: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecoderPreferences {
    pub soundfont: Option<PathBuf>,
    pub ffmpeg: CodecAvailability,
    pub retro_codecs: bool,
}
