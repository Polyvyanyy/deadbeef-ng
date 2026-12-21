use crate::playback;
#[cfg(feature = "gtk4")]
use ddb_core::Control;
use ddb_core::{config::Preferences, cue_preferences::CueImportPreferences, ImportOptions, Player};
use ddb_plugin_api::Track;
use std::{
    io,
    path::{Path, PathBuf},
    sync::OnceLock,
};

static CUE_PREFERENCES: OnceLock<Option<PathBuf>> = OnceLock::new();

pub fn configure_cue_preferences(path: Option<PathBuf>) {
    let _ = CUE_PREFERENCES.set(path);
}

fn cue_options_from(prefs: &Preferences) -> io::Result<ImportOptions> {
    let mut options = ImportOptions::default();
    CueImportPreferences::from_preferences(prefs)?.apply_to(&mut options);
    Ok(options)
}

pub fn cue_options() -> io::Result<ImportOptions> {
    if let Some(path) = CUE_PREFERENCES.get().and_then(Option::as_ref) {
        cue_options_from(&Preferences::load(path)?)
    } else {
        Ok(ImportOptions::default())
    }
}

pub(crate) fn incoming_policy() -> io::Result<crate::incoming::Settings> {
    if let Some(path) = CUE_PREFERENCES.get().and_then(Option::as_ref) {
        crate::incoming::Settings::load(&Preferences::load(path)?)
    } else {
        Ok(crate::incoming::Settings::default())
    }
}

#[cfg(feature = "gtk4")]
pub(crate) fn open_playlist(
    player: &Player,
    path: &Path,
) -> io::Result<ddb_plugin_api::PlaylistId> {
    open_playlist_checked(player, path, || Ok(()))
}

pub(crate) fn open_playlist_checked(
    player: &Player,
    path: &Path,
    mut checkpoint: impl FnMut() -> io::Result<()>,
) -> io::Result<ddb_plugin_api::PlaylistId> {
    checkpoint()?;
    let drive_roots = windows_drive_roots()?;
    player.open_playlist_with_metadata_and_drives(path, &drive_roots, |tracks| {
        checkpoint()?;
        #[cfg(all(feature = "gtk4", target_os = "linux"))]
        crate::metadata_reload::hydrate_playlist_metadata(tracks)?;
        #[cfg(not(all(feature = "gtk4", target_os = "linux")))]
        let _ = tracks;
        checkpoint()
    })
}

fn windows_drive_roots() -> io::Result<std::collections::BTreeMap<char, PathBuf>> {
    let mut mapping = std::collections::BTreeMap::new();
    let Some(path) = CUE_PREFERENCES.get().and_then(Option::as_ref) else {
        return Ok(mapping);
    };
    let prefs = Preferences::load(path)?;
    let Some(raw) = prefs
        .components
        .get("paths")
        .and_then(|paths| paths.get("windows_drive_roots"))
    else {
        return Ok(mapping);
    };
    let object = raw
        .as_object()
        .ok_or_else(|| io::Error::other("Windows drive roots must be a map."))?;
    for (key, value) in object {
        let letter = key
            .bytes()
            .next()
            .filter(|letter| key.len() == 1 && letter.is_ascii_alphabetic())
            .ok_or_else(|| {
                io::Error::other("Use a single drive letter for every Windows path mapping.")
            })?;
        let root = value
            .as_str()
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| {
                io::Error::other("Use an absolute Linux directory for every Windows drive root.")
            })?;
        if mapping
            .insert(char::from(letter.to_ascii_uppercase()), root)
            .is_some()
        {
            return Err(io::Error::other(
                "A Windows drive root is specified more than once.",
            ));
        }
    }
    Ok(mapping)
}

pub(crate) fn read_media_tracks(paths: Vec<PathBuf>) -> io::Result<Vec<Track>> {
    read_media_tracks_checked(paths, |_| Ok(()))
}

pub(crate) fn read_media_tracks_checked(
    paths: Vec<PathBuf>,
    mut progress: impl FnMut(ddb_core::ImportStep<'_>) -> io::Result<()>,
) -> io::Result<Vec<Track>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let options = cue_options()?;
    #[cfg(feature = "dsd")]
    let area = CUE_PREFERENCES
        .get()
        .and_then(Option::as_ref)
        .map(|path| Preferences::load(path))
        .transpose()?
        .as_ref()
        .map(crate::preferences::sacd_area)
        .unwrap_or_default();
    let result = ddb_core::import_media_paths_with_container(
        &paths, &options, &playback::probe, &mut progress,
        |path| {
            #[cfg(feature = "dsd")]
            if path.extension().and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("iso"))
            {
                return Some(sacd(path, area));
            }
            let _ = path;
            None
        },
    )?;
    for note in result.warnings.into_iter().take(12) {
        eprintln!("deadbeef-ng: {note}");
    }
    crate::chapters::expand_with_cue_priority_checked(
        result.tracks, options.cue, &paths, || progress(ddb_core::ImportStep::ExpandChapters),
    )
}

#[cfg(feature = "dsd")]
fn sacd(path: &Path, area: ddb_plugin_api::SacdAreaPreference) -> io::Result<Vec<Track>> {
    let path = ddb_vfs::canonicalize_local_path(path)?;
    let uri = path
        .to_str()
        .ok_or_else(|| io::Error::other("media path is not valid UTF-8"))?;
    let mut source = ddb_vfs::open_local_with_metadata(uri)?.0;
    Ok(ddb_dsd::read_toc_with_area(source.as_mut(), area)?
        .into_iter()
        .map(|info| {
            let mut track = ddb_playlist::uri_track(uri);
            track.key.stream = Some(info.stream);
            track.sample_rate = Some(2_822_400);
            track.tags.insert(
                "duration_ms".into(),
                vec![((u128::from(info.frames) * 1000) / 2_822_400).to_string()],
            );
            for (key, value) in [
                ("title", info.title),
                ("artist", info.performer),
                ("album", info.album),
                ("album artist", info.album_artist),
            ] {
                if !value.is_empty() {
                    track.tags.insert(key.into(), vec![value]);
                }
            }
            track
        })
        .collect())
}

#[cfg(feature = "gtk4")]
#[path = "files/batch_two.rs"]
mod batch_two;
#[cfg(feature = "gtk4")]
#[path = "files/release.rs"]
mod release;
#[cfg(feature = "gtk4")]
#[path = "files/session_close.rs"]
mod session_close;

#[cfg(feature = "gtk4")]
pub struct GtkFiles {
    abx: Option<std::sync::Arc<crate::abx::Bridge>>,
    graphic_equalizer: Option<crate::graphic_equalizer::Sender>,
    live_dsp: Option<crate::dsp_live::Sender>,
    track_eq_updates: Option<crate::playback::TrackEqUpdates>,
    player: std::sync::Arc<Player>,
    files: std::sync::Mutex<()>,
    flac_scan: std::sync::Mutex<()>,
    analysis_scan: std::sync::Mutex<()>,
    media_import: std::sync::Mutex<()>,
    tag_editor: crate::track_properties::TagEditor,
    replaygain_write: crate::replaygain_write::GainEditor,
    track_gain_batch: crate::track_gain_batch::Editor,
    #[cfg(target_os = "linux")]
    legacy_replaygain: crate::legacy_replaygain::Editor,
    #[cfg(target_os = "linux")]
    local_trash: crate::local_trash::Editor,
    spectrogram_scan: std::sync::Mutex<()>,
    live_visual: Option<std::sync::Arc<crate::visualization::Lens>>,
    bookmarks: Option<crate::bookmarks::Requester>,
    bookmark_policy: Option<crate::bookmarks::PolicyControl>,
    converter: crate::conversion::Converter,
    cue_reload: crate::cue_reload::CueReloader,
    #[cfg(target_os = "linux")]
    relocation: crate::relocation::Relocator,
    #[cfg(target_os = "linux")]
    front_cover: crate::front_cover::CoverEditor,
    #[cfg(target_os = "linux")]
    artwork_gallery_read: std::sync::Mutex<()>,
    startup_output: Option<ddb_cli::Output>,
    session_exit: Option<std::sync::Arc<crate::session_exit::SessionExit>>,
    preferences: Option<crate::preferences::Settings>,
    #[cfg(feature = "notifications")]
    notification_control: Option<crate::notification_policy::Control>,
    active_layout: Option<PathBuf>,
    service_state_directory: Option<PathBuf>,
    portable_root: Option<PathBuf>,
    #[cfg(feature = "tray")]
    tray_scroll: Option<std::sync::Arc<std::sync::Mutex<ddb_plugin_api::TrayScrollAction>>>,
    #[cfg(feature = "tray")]
    tray_close: Option<(
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    )>,
    migration: Option<crate::migration::Wizard>,
    #[cfg(feature = "sleep-inhibition")]
    sleep_enabled: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    #[cfg(feature = "medialib")]
    library: Option<std::sync::Arc<crate::library::MediaLibrary>>,
}

#[cfg(feature = "gtk4")]
impl GtkFiles {
    pub fn new(player: std::sync::Arc<Player>) -> Self {
        Self {
            abx: None,
            graphic_equalizer: None,
            live_dsp: None,
            track_eq_updates: None,
            player,
            files: std::sync::Mutex::new(()),
            flac_scan: std::sync::Mutex::new(()),
            analysis_scan: std::sync::Mutex::new(()),
            media_import: std::sync::Mutex::new(()),
            tag_editor: crate::track_properties::TagEditor::default(),
            replaygain_write: crate::replaygain_write::GainEditor::default(),
            track_gain_batch: crate::track_gain_batch::Editor::default(),
            #[cfg(target_os = "linux")]
            legacy_replaygain: crate::legacy_replaygain::Editor::default(),
            #[cfg(target_os = "linux")]
            local_trash: crate::local_trash::Editor::default(),
            spectrogram_scan: std::sync::Mutex::new(()),
            live_visual: None,
            bookmarks: None,
            bookmark_policy: None,
            converter: crate::conversion::Converter::default(),
            cue_reload: crate::cue_reload::CueReloader::default(),
            #[cfg(target_os = "linux")]
            relocation: crate::relocation::Relocator::default(),
            #[cfg(target_os = "linux")]
            front_cover: crate::front_cover::CoverEditor::default(),
            #[cfg(target_os = "linux")]
            artwork_gallery_read: std::sync::Mutex::new(()),
            startup_output: None,
            session_exit: None,
            preferences: None,
            #[cfg(feature = "notifications")]
            notification_control: None,
            active_layout: None,
            service_state_directory: None,
            portable_root: None,
            #[cfg(feature = "tray")]
            tray_scroll: None,
            #[cfg(feature = "tray")]
            tray_close: None,
            migration: None,
            #[cfg(feature = "sleep-inhibition")]
            sleep_enabled: None,
            #[cfg(feature = "medialib")]
            library: None,
        }
    }

    pub fn with_graphic_equalizer(
        mut self,
        sender: Option<crate::graphic_equalizer::Sender>,
    ) -> Self {
        self.graphic_equalizer = sender;
        self
    }

    pub(crate) fn with_track_eq_updates(
        mut self,
        updates: Option<crate::playback::TrackEqUpdates>,
    ) -> Self {
        self.track_eq_updates = updates;
        self
    }

    pub fn with_live_dsp(mut self, sender: Option<crate::dsp_live::Sender>) -> Self {
        self.live_dsp = sender;
        self
    }

    pub fn with_abx(mut self, service: Option<std::sync::Arc<crate::abx::Bridge>>) -> Self {
        self.abx = service;
        self
    }

    pub fn with_live_visual(
        mut self,
        lens: Option<std::sync::Arc<crate::visualization::Lens>>,
    ) -> Self {
        self.live_visual = lens;
        self
    }

    pub fn with_bookmarks(mut self, bookmarks: Option<crate::bookmarks::Requester>) -> Self {
        self.bookmarks = bookmarks;
        self
    }

    pub(crate) fn with_session_exit(
        mut self,
        exit: std::sync::Arc<crate::session_exit::SessionExit>,
    ) -> Self {
        self.session_exit = Some(exit);
        self
    }

    pub(crate) fn with_bookmark_policy(
        mut self,
        policy: Option<crate::bookmarks::PolicyControl>,
    ) -> Self {
        self.bookmark_policy = policy;
        self
    }

    #[cfg(feature = "notifications")]
    pub(crate) fn with_notification_control(
        mut self,
        control: Option<crate::notification_policy::Control>,
    ) -> Self {
        self.notification_control = control;
        self
    }

    fn incoming_preferences(&self) -> io::Result<crate::incoming::Settings> {
        self.preferences
            .as_ref()
            .map(|settings| crate::incoming::Settings::load(&settings.load_profile()?))
            .transpose()
            .map(Option::unwrap_or_default)
    }

    fn decoder_preferences(&self) -> io::Result<ddb_gtk4::files::DecoderPreferences> {
        let soundfont = self
            .preferences
            .as_ref()
            .map(crate::preferences::Settings::decoder_soundfont)
            .transpose()?
            .flatten();
        Ok(ddb_gtk4::files::DecoderPreferences {
            soundfont,
            ffmpeg: crate::plugin_inventory::ffmpeg_status(),
            retro_codecs: cfg!(all(target_os = "linux", feature = "retro-codecs")),
        })
    }

    pub fn with_startup_output(mut self, output: ddb_cli::Output) -> Self {
        self.startup_output = Some(output);
        self
    }

    pub fn with_preferences(mut self, settings: crate::preferences::Settings) -> Self {
        self.preferences = Some(settings);
        self
    }

    pub fn with_migration(mut self, preferences: PathBuf) -> Self {
        self.migration = Some(crate::migration::Wizard::new(preferences));
        self
    }

    pub(crate) fn with_service_paths(
        mut self,
        states: Option<PathBuf>,
        portable: Option<PathBuf>,
    ) -> Self {
        self.service_state_directory = states;
        self.portable_root = portable;
        self
    }

    #[cfg(feature = "tray")]
    pub(crate) fn with_tray_scroll(
        mut self,
        scroll: std::sync::Arc<std::sync::Mutex<ddb_plugin_api::TrayScrollAction>>,
    ) -> Self {
        self.tray_scroll = Some(scroll);
        self
    }

    #[cfg(feature = "tray")]
    pub(crate) fn with_tray_close(
        mut self,
        enabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
        available: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        self.tray_close = Some((enabled, available));
        self
    }

    pub fn with_active_layout(mut self, path: PathBuf) -> Self {
        self.active_layout = Some(path);
        self
    }
    #[cfg(feature = "sleep-inhibition")]
    pub fn with_sleep_control(
        mut self,
        enabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        self.sleep_enabled = Some(enabled);
        self
    }

    #[cfg(feature = "medialib")]
    pub fn with_library(mut self, library: std::sync::Arc<crate::library::MediaLibrary>) -> Self {
        self.library = Some(library);
        self
    }
}

#[cfg(feature = "gtk4")]
impl ddb_gtk4::files::FileControl for GtkFiles {
    #[cfg(feature = "tray")]
    fn close_to_tray_available(&self) -> bool {
        use std::sync::atomic::Ordering::Acquire;
        self.tray_close.as_ref().is_some_and(|(enabled, available)| {
            enabled.load(Acquire) && available.load(Acquire)
        })
    }

    fn supports_session_exit(&self) -> bool {
        self.session_exit.is_some()
    }

    fn abx(&self) -> Option<std::sync::Arc<dyn ddb_gtk4::abx_control::AbxControl>> {
        self.abx.clone().map(|service| service as _)
    }

    fn can_reload_metadata(&self) -> bool {
        cfg!(target_os = "linux")
    }

    fn can_relocate_local(&self) -> bool {
        cfg!(target_os = "linux")
    }

    fn can_move_files_to_trash(&self) -> bool {
        cfg!(target_os = "linux")
    }

    fn can_edit_legacy_replaygain(&self) -> bool {
        cfg!(target_os = "linux")
    }

    fn can_convert(&self) -> bool {
        true
    }

    fn can_migrate_legacy(&self) -> bool {
        self.migration.is_some()
    }

    fn can_edit_smart_playlists(&self) -> bool {
        #[cfg(feature = "medialib")]
        {
            self.library.is_some()
        }
        #[cfg(not(feature = "medialib"))]
        {
            false
        }
    }

    fn live_visual(&self) -> Option<std::sync::Arc<dyn ddb_gtk4::files::LiveVisualControl>> {
        self.live_visual
            .clone()
            .map(|lens| lens as std::sync::Arc<_>)
    }

    fn execute(
        &self,
        request: ddb_gtk4::files::FileRequest,
    ) -> Result<ddb_gtk4::files::FileReply, String> {
        use ddb_gtk4::files::{FileReply, FileRequest};
        let _guard = if matches!(
            &request,
            FileRequest::TrackVerifyFlac { .. }
                | FileRequest::ListEmbeddedArtwork { .. }
                | FileRequest::TrackSpectrogram { .. }
                | FileRequest::AnalyzeTrack { .. }
                | FileRequest::PreferencesOutputStatus
                | FileRequest::ApplySavedOutput { .. }
                | FileRequest::AnalyzeTrackGainBatch { .. }
                | FileRequest::PreviewLegacyReplayGain { .. }
                | FileRequest::LibraryRevision
                | FileRequest::LibraryRuntimeStatus
                | FileRequest::LibraryRescan
                | FileRequest::LibraryCancelScan
                | FileRequest::SmartPlaylistEdit(_)
                | FileRequest::SmartPlaylistPreview { .. }
        ) || release::is_background(&request)
        {
            None
        } else if session_close::try_barrier(&request) {
            match self.files.try_lock() {
                Ok(guard) => Some(guard),
                Err(std::sync::TryLockError::WouldBlock) => {
                    return Ok(FileReply::SessionExit(
                        ddb_gtk4::files::SessionExitResult::Busy,
                    ));
                }
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    return Err("The player could not acquire the session save barrier.".into());
                }
            }
        } else {
            Some(
                self.files
                    .lock()
                    .map_err(|_| "file operation is unavailable")?,
            )
        };
        let p = self.player.as_ref();
        let operation = || -> io::Result<FileReply> {
            if session_close::is_exit(&request) {
                return session_close::execute(self.session_exit.as_deref(), p, request);
            }
            if p.session_mutations_closed() {
                return Err(io::Error::other("The playback session is closing."));
            }
            match request {
                FileRequest::Release(request) => {
                    return self.execute_release(request).map(FileReply::Release);
                }
                FileRequest::BeginSessionExit { .. }
                | FileRequest::RetrySessionExit { .. }
                | FileRequest::StayAfterSessionExitFailure { .. }
                | FileRequest::DiscardSessionExit { .. }
                | FileRequest::AcknowledgeSessionExit { .. }
                | FileRequest::RecoverSessionExitFailure { .. } => {
                    unreachable!("session exit requests have a separate barrier");
                }
                FileRequest::LoadActiveLayout => {
                    let Some(path) = &self.active_layout else {
                        return Ok(FileReply::ActiveLayout(None));
                    };
                    return Ok(FileReply::ActiveLayout(
                        ddb_core::config::load_active_layout(path)?,
                    ));
                }
                FileRequest::SaveActiveLayout(layout) => {
                    let path = self
                        .active_layout
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Layout storage is unavailable"))?;
                    ddb_gtk4::layout::Layout::from_json(layout.as_bytes())
                        .map_err(io::Error::other)?;
                    ddb_core::config::save_active_layout(path, &layout)?;
                }
                FileRequest::PluginInventory => {
                    #[cfg(feature = "medialib")]
                    let library_running = self.library.as_ref().is_some_and(|library| {
                        matches!(
                            library.status().mode,
                            crate::library::LibraryMode::NeedsScan
                                | crate::library::LibraryMode::Scanning
                                | crate::library::LibraryMode::Ready
                        )
                    });
                    #[cfg(not(feature = "medialib"))]
                    let library_running = false;
                    return Ok(FileReply::PluginInventory(
                        crate::plugin_inventory::inventory(self.startup_output, library_running),
                    ));
                }
                FileRequest::ClipboardPaste {
                    target,
                    mime,
                    bytes,
                } => {
                    let preview = ddb_core::playlist_paste::PastePreview::parse(&mime, &bytes)?;
                    let rows = p.paste_playlist(&target, &preview)?.len();
                    return Ok(FileReply::ClipboardPasted { rows });
                }
                FileRequest::ConverterPresets => {
                    let prefs = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preset storage is unavailable"))?;
                    return crate::conversion_presets::load(&prefs.converter_presets_path())
                        .map(FileReply::ConverterPresets);
                }
                FileRequest::ConverterNaming => {
                    let Some(prefs) = &self.preferences else {
                        return Ok(FileReply::ConverterNaming {
                            choices: Default::default(),
                            problem: None,
                        });
                    };
                    let path = prefs.converter_presets_path().with_file_name("wave-naming");
                    let (choices, problem) = crate::conversion::naming::load(&path)?;
                    return Ok(FileReply::ConverterNaming { choices, problem });
                }
                FileRequest::ConverterPresetEdit(action) => {
                    let prefs = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preset storage is unavailable"))?;
                    let (entries, selected) =
                        crate::conversion_presets::edit(&prefs.converter_presets_path(), action)?;
                    return Ok(FileReply::ConverterPresetsSaved { entries, selected });
                }
                FileRequest::ConverterPreview(options) => {
                    use ddb_converter::{DitherMode, WavOutputPlan, WavPreset};
                    use ddb_gtk4::files::{ConversionOutput, DitherSetting, WavePreset};
                    let dither = match options.dither {
                        DitherSetting::Off => DitherMode::Off,
                        DitherSetting::Tpdf => DitherMode::Tpdf,
                        DitherSetting::NoiseShaped => DitherMode::NoiseShaped,
                    };
                    let preset = match options.preset {
                        WavePreset::Preserve => WavPreset::Preserve,
                        WavePreset::Pcm16 => WavPreset::Pcm16(dither),
                        WavePreset::Pcm24 => WavPreset::Pcm24(dither),
                        WavePreset::Pcm32 => WavPreset::Pcm32(dither),
                        WavePreset::Float32 => WavPreset::Float32,
                    };
                    let rows = options
                        .rows
                        .into_iter()
                        .map(|row| (row.entry, row.key))
                        .collect();
                    let (ticket, outputs) = self.converter.preview(
                        p,
                        rows,
                        &options.folder,
                        preset,
                        options.filename_pattern.as_deref(),
                        options.preserve_structure,
                    )?;
                    let outputs = outputs
                        .into_iter()
                        .map(|output| {
                            let WavOutputPlan::Ready {
                                destination: path,
                                target,
                                frames,
                                pcm_bytes,
                            } = output
                            else {
                                return Err(io::Error::other(
                                    "The WAVE output could not be staged without overwriting",
                                ));
                            };
                            let bits = match target.format.encoding {
                                ddb_plugin_api::Encoding::F32 => None,
                                ddb_plugin_api::Encoding::S32 { valid_bits } => Some(valid_bits),
                                ddb_plugin_api::Encoding::DsdMsb => {
                                    return Err(io::Error::other(
                                        "WAVE export cannot preserve raw DSD",
                                    ));
                                }
                            };
                            let dither = match target.dither {
                                DitherMode::Off => DitherSetting::Off,
                                DitherMode::Tpdf => DitherSetting::Tpdf,
                                DitherMode::NoiseShaped => DitherSetting::NoiseShaped,
                            };
                            Ok(ConversionOutput {
                                path,
                                frames,
                                pcm_bytes,
                                rate_hz: target.format.rate,
                                channels: target.format.channels,
                                bits,
                                dither,
                            })
                        })
                        .collect::<io::Result<_>>()?;
                    return Ok(FileReply::ConverterPreview { ticket, outputs });
                }
                FileRequest::ConverterDiscardPreview { ticket } => {
                    self.converter.discard_preview(ticket)?;
                    return Ok(FileReply::Done);
                }
                FileRequest::ConverterRun { ticket, cancel } => {
                    let summary = self.converter.run(p, ticket, &cancel)?;
                    let naming_warning = summary.completed_naming.as_ref().and_then(|naming| {
                        if cancel.load(std::sync::atomic::Ordering::Acquire) {
                            return None;
                        }
                        let prefs = self.preferences.as_ref()?;
                        let path = prefs.converter_presets_path().with_file_name("wave-naming");
                        crate::conversion::naming::save(&path, naming)
                            .err()
                            .map(|error| error.to_string())
                    });
                    return Ok(FileReply::ConverterDone {
                        written: summary.written,
                        failures: summary.failures,
                        cancelled: summary.cancelled,
                        naming_warning,
                    });
                }
                FileRequest::DspInspectFir(path) => {
                    let wav = crate::dsp_settings::parse_impulse(&path)?;
                    return Ok(FileReply::DspFir(ddb_gtk4::files::DspFirInfo {
                        rate_hz: wav.sample_rate(),
                        channels: wav.channels(),
                        frames: wav.frames(),
                    }));
                }
                FileRequest::Bookmark { action, entry, key } => {
                    use crate::bookmarks::Request;
                    use ddb_gtk4::files::BookmarkAction;
                    let control = self
                        .bookmarks
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Bookmark storage is unavailable"))?;
                    let snapshot = p.snapshot();
                    let track = snapshot
                        .tabs
                        .iter()
                        .flat_map(|tab| tab.entries.iter())
                        .find(|row| row.id == entry && row.track.key == key)
                        .ok_or_else(|| {
                            io::Error::new(io::ErrorKind::NotFound, "The playlist entry changed")
                        })?;
                    let request = match action {
                        BookmarkAction::SetCurrent => Request::Set {
                            entry,
                            key,
                            epoch: snapshot.playhead.epoch,
                        },
                        BookmarkAction::Resume => Request::Resume {
                            entry,
                            key,
                            source: crate::playback::open_bookmark_source(&track.track)?,
                        },
                        BookmarkAction::Clear => Request::Clear { entry, key },
                    };
                    control.submit(request)?;
                    return Ok(FileReply::Done);
                }
                #[cfg(target_os = "linux")]
                FileRequest::TrackMetadataReload(target) => {
                    let updated = crate::metadata_reload::reload(p, &target)?;
                    return Ok(FileReply::TrackMetadataReloaded { updated });
                }
                #[cfg(target_os = "linux")]
                FileRequest::RelocatePreview {
                    source,
                    destination,
                    all_playlists,
                } => {
                    let (ticket, occurrences, playlists) =
                        self.relocation
                            .preview(p, &source, &destination, all_playlists)?;
                    return Ok(FileReply::RelocatePreview {
                        ticket,
                        occurrences,
                        playlists,
                    });
                }
                #[cfg(target_os = "linux")]
                FileRequest::RelocateApply { ticket } => {
                    let occurrences = self.relocation.apply(p, ticket)?;
                    return Ok(FileReply::Relocated { occurrences });
                }
                #[cfg(target_os = "linux")]
                FileRequest::RelocateDiscard { ticket } => self.relocation.discard(ticket)?,
                #[cfg(not(target_os = "linux"))]
                FileRequest::TrackMetadataReload(_)
                | FileRequest::RelocatePreview { .. }
                | FileRequest::RelocateApply { .. }
                | FileRequest::RelocateDiscard { .. } => {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "Local metadata reload and relocation require the Linux file guard.",
                    ));
                }
                FileRequest::TrackPropertiesLoad { entries } => {
                    let (mut snapshot, ticket) = if let Some(profile) = &self.preferences {
                        let options = crate::track_properties::configured_tag_options(
                            &profile.load_profile()?,
                        )?;
                        self.tag_editor.load_with_options(p, entries, &options)?
                    } else {
                        self.tag_editor.load(p, entries)?
                    };
                    snapshot.write_ticket = ticket;
                    return Ok(FileReply::TrackProperties(snapshot));
                }
                FileRequest::TrackPropertiesSave { ticket, changes } => {
                    let crate::track_properties::TagSaveReport {
                        updated,
                        files_written,
                        failures,
                    } = self.tag_editor.save(p, ticket, changes)?;
                    return Ok(FileReply::TrackPropertiesSaved {
                        updated,
                        files_written,
                        failures,
                    });
                }
                FileRequest::AnalyzeTrack { target, cancel } => {
                    let _scan = self
                        .analysis_scan
                        .try_lock()
                        .map_err(|_| io::Error::other("Another track is already being analyzed"))?;
                    self.replaygain_write.cancel_current()?;
                    let analysis = crate::audio_analysis::analyze(p, target, cancel.as_ref())?;
                    let replaygain_ticket = self.replaygain_write.keep(analysis.write_candidate)?;
                    return Ok(FileReply::TrackAnalysis {
                        values: analysis.values,
                        replaygain_ticket,
                    });
                }
                FileRequest::AnalyzeTrackGainBatch {
                    target,
                    mode,
                    cancel,
                } => {
                    let _scan = self.analysis_scan.try_lock().map_err(|_| {
                        io::Error::other("Another ReplayGain scan is already running")
                    })?;
                    let (ticket, rows) = self.track_gain_batch.scan(p, target, mode, &cancel)?;
                    return Ok(FileReply::TrackGainBatchPreview { ticket, rows });
                }
                FileRequest::ApplyTrackGainBatch { ticket } => {
                    return self
                        .track_gain_batch
                        .apply(p, ticket)
                        .map(FileReply::TrackGainBatchSaved);
                }
                FileRequest::DiscardTrackGainBatch { ticket } => {
                    self.track_gain_batch.discard(ticket)?
                }
                #[cfg(target_os = "linux")]
                FileRequest::PreviewLegacyReplayGain { scope, cancel } => {
                    let _scan = self.analysis_scan.try_lock().map_err(|_| {
                        io::Error::other("Another ReplayGain scan is already running")
                    })?;
                    return self
                        .legacy_replaygain
                        .preview(p, scope, &cancel)
                        .map(FileReply::LegacyReplayGainPreview);
                }
                #[cfg(target_os = "linux")]
                FileRequest::ApplyLegacyReplayGain { ticket } => {
                    return self
                        .legacy_replaygain
                        .apply(p, ticket)
                        .map(FileReply::LegacyReplayGainSaved);
                }
                #[cfg(target_os = "linux")]
                FileRequest::DiscardLegacyReplayGain { ticket } => {
                    self.legacy_replaygain.discard(ticket)?
                }
                #[cfg(not(target_os = "linux"))]
                FileRequest::PreviewLegacyReplayGain { .. }
                | FileRequest::ApplyLegacyReplayGain { .. }
                | FileRequest::DiscardLegacyReplayGain { .. } => {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "Local FLAC ReplayGain requires the Linux file guard.",
                    ));
                }
                #[cfg(target_os = "linux")]
                FileRequest::PreviewMoveToTrash { target } => {
                    let (ticket, paths) = self.local_trash.preview(p, target)?;
                    return Ok(FileReply::MoveToTrashPreview { ticket, paths });
                }
                #[cfg(target_os = "linux")]
                FileRequest::ApplyMoveToTrash { ticket } => {
                    return self
                        .local_trash
                        .apply(p, ticket)
                        .map(FileReply::MoveToTrashFinished);
                }
                #[cfg(target_os = "linux")]
                FileRequest::DiscardMoveToTrash { ticket } => self.local_trash.discard(ticket)?,
                #[cfg(not(target_os = "linux"))]
                FileRequest::PreviewMoveToTrash { .. }
                | FileRequest::ApplyMoveToTrash { .. }
                | FileRequest::DiscardMoveToTrash { .. } => {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "Moving media to Trash requires the Linux local file guard.",
                    ));
                }
                FileRequest::PreviewTrackReplayGain { ticket } => {
                    return Ok(FileReply::TrackReplayGainPreview(
                        self.replaygain_write.preview(p, ticket)?,
                    ));
                }
                FileRequest::ApplyTrackReplayGain { ticket } => {
                    let (destination, changed, refreshed) =
                        self.replaygain_write.apply(p, ticket)?;
                    return Ok(FileReply::TrackReplayGainSaved {
                        destination,
                        changed,
                        refreshed,
                    });
                }
                FileRequest::DiscardTrackReplayGain { ticket } => {
                    self.replaygain_write.discard(ticket)?
                }
                FileRequest::TrackVerifyFlac { entry, cancel } => {
                    let _scan = self.flac_scan.try_lock().map_err(|_| {
                        io::Error::other("Another FLAC verification is already running")
                    })?;
                    return Ok(FileReply::FlacVerification(
                        crate::track_properties::verify_flac(p, entry, cancel.as_ref())?,
                    ));
                }
                #[cfg(target_os = "linux")]
                FileRequest::ListEmbeddedArtwork { target } => {
                    let _read = self.artwork_gallery_read.try_lock().map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "Another embedded artwork read is already in progress",
                        )
                    })?;
                    return crate::front_cover::list_gallery(p, &target)
                        .map(FileReply::EmbeddedArtwork);
                }
                #[cfg(not(target_os = "linux"))]
                FileRequest::ListEmbeddedArtwork { .. } => {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "Embedded artwork requires the Linux local file guard",
                    ));
                }
                #[cfg(target_os = "linux")]
                FileRequest::LoadFrontCover { target } => {
                    return Ok(FileReply::FrontCoverCurrent(
                        self.front_cover.load(p, target)?,
                    ));
                }
                #[cfg(target_os = "linux")]
                FileRequest::PreviewFrontCover { target, edit } => {
                    return Ok(FileReply::FrontCoverPreview(
                        self.front_cover.preview(p, target, edit)?,
                    ));
                }
                #[cfg(target_os = "linux")]
                FileRequest::ApplyFrontCover { ticket } => {
                    return Ok(FileReply::FrontCoverSaved {
                        changed: self.front_cover.apply(p, ticket)?,
                    });
                }
                #[cfg(target_os = "linux")]
                FileRequest::DiscardFrontCover { ticket } => self.front_cover.discard(ticket)?,
                #[cfg(not(target_os = "linux"))]
                FileRequest::LoadFrontCover { .. }
                | FileRequest::PreviewFrontCover { .. }
                | FileRequest::ApplyFrontCover { .. }
                | FileRequest::DiscardFrontCover { .. } => {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "Front cover editing is unavailable",
                    ));
                }
                FileRequest::PreviewCueReload { target, charset } => {
                    return Ok(FileReply::CueReloadPreview(
                        self.cue_reload.preview(p, target, charset)?,
                    ));
                }
                FileRequest::ApplyCueReload { ticket } => {
                    return Ok(FileReply::CueReloaded {
                        rows: self.cue_reload.apply(p, ticket)?,
                    });
                }
                FileRequest::SaveCueSheetEncoding { ticket } => {
                    let prefs = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    self.cue_reload.remember(ticket, |sheet, charset| {
                        prefs.save_cue_sheet_encoding(sheet, charset)
                    })?;
                }
                FileRequest::DiscardCueReload { ticket } => self.cue_reload.discard(ticket)?,
                FileRequest::TrackSpectrogram { entry, cancel } => {
                    let _scan = self.spectrogram_scan.try_lock().map_err(|_| {
                        io::Error::other("Another spectrogram is already being analyzed")
                    })?;
                    return Ok(FileReply::Spectrogram(crate::spectrogram::analyze(
                        p,
                        entry,
                        cancel.as_ref(),
                    )?));
                }
                FileRequest::DeviceProfileLoad { backend, device } => {
                    let prefs = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    let (profile, dop_confirmed, exists) =
                        prefs.load_device_profile(backend, device)?;
                    return Ok(FileReply::DeviceProfile {
                        profile,
                        dop_confirmed,
                        exists,
                    });
                }
                FileRequest::DeviceProfileSave {
                    backend,
                    device,
                    profile,
                    dop_confirmed,
                } => {
                    let prefs = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    prefs.invalidate_saved_output()?;
                    prefs.save_device_profile(backend, device.clone(), profile, dop_confirmed)?;
                    if let Some(sender) = &self.live_dsp {
                        sender.invalidate();
                    }
                    return Ok(FileReply::DeviceProfileSaved(
                        prefs.device_profile_save_effect(backend, &device),
                    ));
                }
                FileRequest::DeviceProfileRemove { backend, device } => {
                    let prefs = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    prefs.invalidate_saved_output()?;
                    prefs.remove_device_profile(backend, device.clone())?;
                    if let Some(sender) = &self.live_dsp {
                        sender.invalidate();
                    }
                    return Ok(FileReply::DeviceProfileSaved(
                        prefs.device_profile_save_effect(backend, &device),
                    ));
                }
                FileRequest::DeviceProfileImportPeq { path } => {
                    let profile = crate::preferences::Settings::import_device_peq(&path)?;
                    return Ok(FileReply::DeviceProfilePeq(profile));
                }
                FileRequest::CueDiscoveryLoad => {
                    let prefs = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    return Ok(FileReply::CueDiscovery(prefs.load_cue_discovery()?));
                }
                FileRequest::CueDiscoverySave(settings) => {
                    let prefs = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    prefs.save_cue_discovery(settings)?;
                }
                FileRequest::WindowTitlesLoad => {
                    let prefs = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    return prefs.load_window_titles().map(FileReply::WindowTitles);
                }
                FileRequest::DspPresetsList => {
                    let prefs = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    return prefs.dsp_presets().map(FileReply::DspPresets);
                }
                FileRequest::DspPresetSaveCurrent { name, replace } => {
                    let prefs = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    return prefs
                        .dsp_preset_save_current(&name, replace)
                        .map(FileReply::DspPresets);
                }
                FileRequest::DspPresetApply { name, generation } => {
                    let prefs = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    let (settings, effect) =
                        prefs.dsp_preset_apply_with_effect(&name, generation)?;
                    if let Some(sender) = &self.live_dsp {
                        sender.invalidate();
                    }
                    use crate::preferences::DspApplyEffect as Effect;
                    use ddb_gtk4::files::DspPresetApplyEffect;
                    let effect = match effect {
                        Effect::ApplyAfterStop => DspPresetApplyEffect::ApplyAfterStop,
                        Effect::CurrentUnchanged => DspPresetApplyEffect::CurrentUnchanged,
                        Effect::StoredOnly => DspPresetApplyEffect::StoredOnly,
                    };
                    return Ok(FileReply::DspPresetApplied { settings, effect });
                }
                FileRequest::DspPresetRemove { name, generation } => {
                    let prefs = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    return prefs
                        .dsp_preset_remove(&name, generation)
                        .map(FileReply::DspPresets);
                }
                FileRequest::GlobalEqualizerLoad => {
                    let prefs = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    return prefs
                        .load_graphic_equalizer()
                        .map(FileReply::GlobalEqualizer);
                }
                FileRequest::GlobalEqualizerSave(settings) => {
                    let prefs = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    let epoch = p.snapshot().playhead.epoch;
                    prefs.invalidate_saved_output()?;
                    prefs.save_graphic_equalizer(settings)?;
                    let delivery = self
                        .graphic_equalizer
                        .as_ref()
                        .map_or(ddb_gtk4::files::EqualizerDelivery::NextStream, |sender| {
                            sender.submit(epoch, settings)
                        });
                    return Ok(FileReply::GlobalEqualizerSaved(delivery));
                }
                FileRequest::GlobalEqualizerImport(path) => {
                    return crate::graphic_equalizer::import(&path)
                        .map(FileReply::GlobalEqualizerPreset);
                }
                FileRequest::GlobalEqualizerExport { path, preset } => {
                    crate::graphic_equalizer::export(&path, preset)?;
                }
                FileRequest::PlaybackFollowLoad => {
                    let prefs = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    return prefs.load_playback_follow().map(FileReply::PlaybackFollow);
                }
                FileRequest::PlaybackFollowSave(value) => {
                    let prefs = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    return prefs
                        .save_playback_follow(value)
                        .map(FileReply::PlaybackFollow);
                }
                FileRequest::PreferencesLoad => {
                    let prefs = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    return Ok(FileReply::Preferences(Box::new(prefs.load()?)));
                }
                FileRequest::StatusBarLoad => {
                    let settings = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    return Ok(FileReply::StatusBarVisible(settings.status_bar_visible()?));
                }
                FileRequest::StatusBarSave(visible) => {
                    let settings = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    settings.save_status_bar_visible(visible)?;
                }
                FileRequest::UiChromeLoad => {
                    let settings = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    return Ok(FileReply::UiChrome(settings.ui_chrome_settings()?));
                }
                FileRequest::UiChromeSave(value) => {
                    let settings = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    settings.save_ui_chrome_settings(value)?;
                }
                FileRequest::CustomPlaylistSortLoad => {
                    let settings = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    return Ok(FileReply::CustomPlaylistSort(
                        settings.load_custom_playlist_sort()?,
                    ));
                }
                FileRequest::CustomPlaylistSortSave(sort) => {
                    let settings = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    settings.save_custom_playlist_sort(sort)?;
                }
                FileRequest::HotkeysLoad => {
                    let prefs = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    return Ok(FileReply::Hotkeys(prefs.load_hotkeys()?));
                }
                FileRequest::HotkeysApply(bindings) => {
                    let prefs = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    prefs.apply_hotkeys(&bindings)?;
                }
                FileRequest::PreferencesDevices { backend } => {
                    return Ok(FileReply::PreferencesDevices(
                        crate::preferences::Settings::devices(backend)?,
                    ));
                }
                FileRequest::PreferencesOutputStatus => {
                    let prefs = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    let mut status = prefs.output_status(p)?;
                    let live = p.snapshot();
                    if let Some(active) = live.signal_path.as_deref().filter(|signal| signal.wire.is_some()) {
                        use ddb_core::SignalBackend;
                        use ddb_gtk4::files::AudioBackend;
                        status.current_backend = match active.backend {
                            SignalBackend::PipeWire => AudioBackend::PipeWire,
                            SignalBackend::Alsa => AudioBackend::Alsa,
                            SignalBackend::Null => AudioBackend::Null,
                            SignalBackend::Unknown => AudioBackend::Auto,
                        };
                        status.current_device = active.actual_sink.clone();
                    } else if let Some(failed) = live.signal_path_failure.as_ref()
                        .filter(|failure| {
                            failure.attempted.epoch == live.playhead.epoch
                                || (live.playhead.status == ddb_core::PlaybackStatus::Stopped
                                    && failure.attempted.epoch.wrapping_add(1) == live.playhead.epoch)
                        })
                    {
                        return Err(io::Error::other(format!("No active audio output: {}", failed.reason)));
                    } else {
                        // An unopened preference is a selection, not a
                        // verified active backend. Keep available Apply offers.
                        status.current_backend = ddb_gtk4::files::AudioBackend::Auto;
                        status.current_device = None;
                    }
                    return Ok(FileReply::PreferencesOutputStatus(status));
                }
                FileRequest::ApplySavedOutput { ticket } => {
                    let prefs = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    return Ok(FileReply::PreferencesOutputStatus(
                        prefs.apply_saved_output(p, ticket)?,
                    ));
                }
                FileRequest::PreferencesSave(values) => {
                    let prefs = self
                        .preferences
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Preferences are unavailable"))?;
                    let stop_after = values.stop_after_policy;
                    #[cfg(feature = "sleep-inhibition")]
                    let prevent_sleep = values.prevent_sleep_while_playing;
                    let target = p.snapshot().playhead;
                    #[cfg(feature = "notifications")]
                    let notification = self.notification_control.as_ref().map(|_| {
                        crate::notification_policy::Snapshot::new(
                            values.notifications,
                            values.notification_templates.clone(),
                        )
                    });
                    let bookmark_policy = crate::bookmarks::AutoPolicy::new(
                        values.bookmark_autosave,
                        values.bookmark_min_duration_seconds,
                    )
                    .ok();
                    let mut saved = prefs.save_report(
                        *values,
                        self.live_dsp.is_some()
                            && target.status == ddb_core::PlaybackStatus::Playing,
                    )?;
                    #[cfg(feature = "notifications")]
                    if saved.effects.notification_policy_changed {
                        if let (Some(control), Some(prepared)) =
                            (&self.notification_control, notification)
                        {
                            control.publish_after_save(prepared, || {
                                let head = p.snapshot().playhead;
                                (head.entry.is_some()
                                    && head.status != ddb_core::PlaybackStatus::Stopped)
                                    .then_some(head.epoch)
                            });
                        }
                    }
                    if saved.effects.bookmark_policy_changed {
                        use crate::bookmarks::PolicyApply;
                        saved.effects.bookmark_policy =
                            Some(match (&self.bookmark_policy, bookmark_policy) {
                                (Some(handle), Some(policy)) => handle
                                    .publish_after_save(policy, || p.snapshot().playhead.epoch),
                                _ => PolicyApply::Unavailable,
                            });
                    }
                    #[cfg(feature = "medialib")]
                    let saved = {
                        let mut saved = saved;
                        if let Some(config) = saved.effects.library_configuration.take() {
                            use crate::library::LibraryMode;
                            saved.effects.library_refresh_notice = match &self.library {
                                Some(library) => match library.apply_saved_lifecycle(
                                    config.enabled,
                                    config.roots,
                                    config.follow_links,
                                ) {
                                    Ok(status) => match status.mode {
                                        LibraryMode::Disabled if config.activation_changed => {
                                            Some("Media Library disabled.".into())
                                        }
                                        LibraryMode::Disabled => None,
                                        LibraryMode::Stopping => Some(
                                            "Media Library is stopping; new queries are disabled."
                                                .into(),
                                        ),
                                        LibraryMode::NeedsScan if config.activation_changed => Some(
                                            "Media Library enabled. Refresh to scan its folders."
                                                .into(),
                                        ),
                                        LibraryMode::NeedsScan => Some(
                                            "Media Library folder changes saved; a rescan is pending."
                                                .into(),
                                        ),
                                        LibraryMode::Scanning => Some(
                                            "Media Library settings applied; a rescan is in progress."
                                                .into(),
                                        ),
                                        LibraryMode::Ready => {
                                            Some("Media Library settings applied.".into())
                                        }
                                        LibraryMode::Unavailable => Some(
                                            "Media Library settings were saved, but its worker is unavailable."
                                                .into(),
                                        ),
                                    },
                                    Err(error) => Some(format!(
                                        "Media Library settings were saved, but could not be applied: {error}"
                                    )),
                                },
                                None => Some(
                                    "Media Library settings were saved, but the runtime service is unavailable."
                                        .into(),
                                ),
                            };
                        }
                        saved
                    };
                    p.set_stop_after_policy(stop_after);
                    #[cfg(feature = "sleep-inhibition")]
                    if let Some(enabled) = &self.sleep_enabled {
                        enabled.store(prevent_sleep, std::sync::atomic::Ordering::Release);
                    }
                    use crate::{dsp_live::Delivery, preferences::SavedRack};
                    let state = match saved.rack {
                        SavedRack::NotChanged => None,
                        SavedRack::ClearPending => {
                            if let Some(sender) = &self.live_dsp {
                                sender.invalidate();
                            }
                            None
                        }
                        SavedRack::RestartRequired => {
                            if let Some(sender) = &self.live_dsp {
                                sender.invalidate();
                            }
                            Some(Delivery::RestartRequired)
                        }
                        SavedRack::Eligible(replacement) => {
                            let tx = self.live_dsp.as_ref().expect("live context exists");
                            Some(
                                tx.submit(target.epoch, target.entry, replacement)
                                    .recv_timeout(std::time::Duration::from_millis(160))
                                    .unwrap_or(Delivery::Unavailable),
                            )
                        }
                    };
                    let message = state.map(|state| match state {
                        Delivery::Queued { first_output_frame } => format!("DSP order queued from PCM frame {first_output_frame}; see Signal Path for what has played."),
                        Delivery::Unchanged => "The current stream already uses this DSP order.".to_owned(),
                        Delivery::Bypassed => "The current stream bypasses PCM effects; the DSP settings were saved.".to_owned(),
                        Delivery::RestartRequired => "This DSP change needs a restart.".to_owned(),
                        Delivery::Superseded => "This live DSP request was superseded. Check Signal Path for the current stream.".to_owned(),
                        Delivery::PreparationFailed(reason) => format!("This DSP change did not apply live: {reason}. Restart to use saved settings."),
                        Delivery::Unavailable => "Live DSP was not confirmed; check Signal Path or restart to apply the saved order.".to_owned(),
                    });
                    let mut footer = saved.effects.footer(message.as_deref());
                    if target.status == ddb_core::PlaybackStatus::Stopped && target.entry.is_none()
                    {
                        if let Ok(status) = prefs.output_status(p) {
                            if let Some(offer) = status.pending.filter(|offer| offer.can_apply) {
                                let note = match prefs.apply_saved_output(p, offer.ticket) {
                                    Ok(_) => "The saved output profile was activated.".to_owned(),
                                    Err(error) => format!(
                                        "The output profile was saved but not activated: {error}"
                                    ),
                                };
                                if !footer.is_empty() {
                                    footer.push(' ');
                                }
                                footer.push_str(&note);
                            }
                        }
                    }
                    return Ok(FileReply::PreferencesSaved(footer));
                }
                FileRequest::Inspect { tab } => {
                    return Ok(FileReply::Info {
                        source: p.playlist_path(tab),
                        dirty: p.playlist_dirty(tab)?,
                    });
                }
                FileRequest::OpenPlaylist(path) => {
                    let autoplay = self
                        .incoming_preferences()?
                        .autoplay_playlist_on_open
                        .unwrap_or(false);
                    let tab = open_playlist(p, &path)?;
                    if autoplay {
                        p.play_first_entry_of_playlist(tab)?;
                    }
                }
                FileRequest::OpenMedia {
                    tab,
                    revision,
                    paths,
                } => {
                    let plan = p.plan_open_media(tab, revision)?;
                    for path in &paths {
                        if !path.is_absolute() || !ddb_vfs::local_metadata(path)?.is_file() {
                            return Err(io::Error::other("Open requires local music files"));
                        }
                        if path
                            .to_str()
                            .is_some_and(|name| ddb_playlist::Format::from_name(name).is_ok())
                        {
                            return Err(io::Error::other(
                                "Use File → Open playlist for a playlist file",
                            ));
                        }
                    }
                    plan.commit(read_media_tracks(paths)?)?;
                }
                FileRequest::PlaylistPickerFolder => {
                    return Ok(FileReply::PlaylistPickerFolder(
                        self.preferences
                            .as_ref()
                            .map(crate::preferences::Settings::playlist_picker_folder)
                            .transpose()?
                            .flatten(),
                    ));
                }
                FileRequest::RememberPlaylistPickerFolder(folder) => {
                    if let Some(settings) = &self.preferences {
                        settings.remember_playlist_picker_folder(&folder)?;
                    }
                }
                FileRequest::Add(paths) => {
                    // In-window Add uses its own opt-in, distinct from
                    // incoming external media and explicit play requests.
                    let target = if self.incoming_preferences()?.add_in_new_playlist {
                        ddb_core::IncomingPlaylistTarget::New
                    } else {
                        ddb_core::IncomingPlaylistTarget::Active
                    };
                    let plan = p
                        .plan_incoming_playlist(target, ddb_core::IncomingPlaylistMode::Append)?
                        .with_derived_name();
                    plan.commit(read_media_tracks(paths)?)?;
                }
                FileRequest::MigrationPreview(inputs) => {
                    let wizard = self
                        .migration
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Migration wizard is unavailable."))?;
                    return wizard
                        .preview_reviewed(inputs, p, self.active_layout.as_deref())
                        .map(FileReply::MigrationPreview);
                }
                FileRequest::MigrationImportPlaylists { ticket, selected } => {
                    let wizard = self
                        .migration
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Migration wizard is unavailable."))?;
                    let (added, skipped_duplicate) =
                        wizard.import_playlists(p, ticket, selected)?;
                    return Ok(FileReply::MigrationPlaylistsImported {
                        added,
                        skipped_duplicate,
                    });
                }
                FileRequest::MigrationApplyPreferences { ticket, selected } => {
                    let wizard = self
                        .migration
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Migration wizard is unavailable."))?;
                    if let Some(prefs) = &self.preferences {
                        prefs.invalidate_saved_output()?;
                    }
                    let changed = wizard.apply_preferences(ticket, selected)?;
                    if changed != 0 {
                        if let Some(sender) = &self.live_dsp {
                            sender.invalidate();
                        }
                    }
                    return Ok(FileReply::MigrationPreferencesApplied { changed });
                }
                FileRequest::MigrationApplyWindowTitles { ticket, selected } => {
                    let wizard = self
                        .migration
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Migration wizard is unavailable."))?;
                    let (titles, changed) = wizard.apply_window_titles(ticket, selected)?;
                    return Ok(FileReply::MigrationWindowTitlesApplied { titles, changed });
                }
                #[cfg(feature = "medialib")]
                FileRequest::SmartPlaylistEdit(tab) => {
                    if self.library.is_none() {
                        return Err(io::Error::other("Media Library is unavailable."));
                    }
                    return Ok(FileReply::SmartPlaylistDraft(p.smart_tab(tab).ok_or_else(
                        || io::Error::other("The current tab is not a Smart Playlist."),
                    )?));
                }
                #[cfg(feature = "medialib")]
                FileRequest::SmartPlaylistPreview {
                    target,
                    name,
                    expression,
                } => {
                    let library = self
                        .library
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Media Library is unavailable."))?;
                    return crate::smart_playlists::preview(library, p, target, name, expression)
                        .map(FileReply::SmartPlaylistPreview);
                }
                #[cfg(feature = "medialib")]
                FileRequest::SmartPlaylistApply { ticket } => {
                    let library = self
                        .library
                        .as_ref()
                        .ok_or_else(|| io::Error::other("Media Library is unavailable."))?;
                    let (tab, matches) = crate::smart_playlists::apply(library, p, ticket)?;
                    return Ok(FileReply::SmartPlaylistApplied { tab, matches });
                }
                #[cfg(not(feature = "medialib"))]
                FileRequest::SmartPlaylistEdit(_)
                | FileRequest::SmartPlaylistPreview { .. }
                | FileRequest::SmartPlaylistApply { .. } => {
                    return Err(io::Error::other("Media Library is unavailable."));
                }
                #[cfg(feature = "medialib")]
                FileRequest::LibraryAdd(path) => self
                    .library
                    .as_ref()
                    .ok_or_else(|| io::Error::other("media library is unavailable"))?
                    .add(&path)?,
                #[cfg(feature = "medialib")]
                FileRequest::LibraryRescan => match self
                    .library
                    .as_ref()
                    .ok_or_else(|| io::Error::other("media library is unavailable"))?
                    .scan()
                {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                },
                #[cfg(feature = "medialib")]
                FileRequest::LibraryCancelScan => self
                    .library
                    .as_ref()
                    .ok_or_else(|| io::Error::other("media library is unavailable"))?
                    .cancel_scan()?,
                FileRequest::LibraryRuntimeStatus => {
                    use ddb_gtk4::files::{
                        LibraryRuntimeMode, LibraryRuntimeStatus, LibraryScanProgress,
                    };
                    let status = LibraryRuntimeStatus {
                        generation: 0,
                        mode: LibraryRuntimeMode::Unavailable,
                        revision: None,
                        progress: None,
                    };
                    #[cfg(feature = "medialib")]
                    let status = self.library.as_ref().map_or(status, |library| {
                        use crate::library::{LibraryMode, LibraryStatus};
                        let LibraryStatus {
                            generation,
                            mode,
                            revision,
                            progress,
                        } = library.status();
                        let mode = match mode {
                            LibraryMode::Disabled => LibraryRuntimeMode::Disabled,
                            LibraryMode::Stopping => LibraryRuntimeMode::Stopping,
                            LibraryMode::NeedsScan => LibraryRuntimeMode::NeedsScan,
                            LibraryMode::Scanning => LibraryRuntimeMode::Scanning,
                            LibraryMode::Ready => LibraryRuntimeMode::Ready,
                            LibraryMode::Unavailable => LibraryRuntimeMode::Unavailable,
                        };
                        LibraryRuntimeStatus {
                            generation,
                            mode,
                            revision,
                            progress: progress
                                .map(|(done, total)| LibraryScanProgress { done, total }),
                        }
                    });
                    return Ok(FileReply::LibraryRuntimeStatus(status));
                }
                #[cfg(feature = "medialib")]
                FileRequest::LibraryRevision => {
                    let library = self
                        .library
                        .as_ref()
                        .ok_or_else(|| io::Error::other("media library is unavailable"))?;
                    return Ok(FileReply::LibraryRevision(library.revision()));
                }
                #[cfg(feature = "medialib")]
                FileRequest::LibraryGroups {
                    albums,
                    filter,
                    offset,
                } => {
                    let library = self
                        .library
                        .as_ref()
                        .ok_or_else(|| io::Error::other("media library is unavailable"))?;
                    return Ok(FileReply::LibraryGroups(
                        library.groups(albums, &filter, offset)?,
                    ));
                }
                #[cfg(feature = "medialib")]
                FileRequest::LibraryCustomPresets => {
                    let library = self
                        .library
                        .as_ref()
                        .ok_or_else(|| io::Error::other("media library is unavailable"))?;
                    return library
                        .custom_presets()
                        .map(FileReply::LibraryCustomPresets);
                }
                #[cfg(feature = "medialib")]
                FileRequest::LibraryCustomEdit(edit) => {
                    let library = self
                        .library
                        .as_ref()
                        .ok_or_else(|| io::Error::other("media library is unavailable"))?;
                    return library
                        .edit_custom_presets(edit)
                        .map(FileReply::LibraryCustomPresets);
                }
                #[cfg(feature = "medialib")]
                FileRequest::LibraryCustomFolderTracks {
                    scope,
                    root,
                    path,
                    filter,
                    revision,
                    offset,
                } => {
                    let library = self
                        .library
                        .as_ref()
                        .ok_or_else(|| io::Error::other("media library is unavailable"))?;
                    let (revision, tracks) = library
                        .custom_folder_tracks(scope, &root, &path, &filter, revision, offset)?;
                    return Ok(FileReply::LibraryFolderTracks { revision, tracks });
                }
                #[cfg(feature = "medialib")]
                FileRequest::LibraryStockCatalog => {
                    let library = self
                        .library
                        .as_ref()
                        .ok_or_else(|| io::Error::other("media library is unavailable"))?;
                    return library.stock_catalog().map(FileReply::LibraryStockCatalog);
                }
                #[cfg(feature = "medialib")]
                FileRequest::LibraryStockEdit {
                    expected_revision,
                    edit,
                } => {
                    let library = self
                        .library
                        .as_ref()
                        .ok_or_else(|| io::Error::other("media library is unavailable"))?;
                    return library
                        .edit_stock_catalog(expected_revision, edit)
                        .map(FileReply::LibraryStockCatalog);
                }
                #[cfg(feature = "medialib")]
                FileRequest::LibraryStockChildren {
                    scope,
                    filter,
                    parent,
                    revision,
                    offset,
                } => {
                    let library = self
                        .library
                        .as_ref()
                        .ok_or_else(|| io::Error::other("media library is unavailable"))?;
                    let (revision, nodes) =
                        library.stock_children(scope, &filter, parent, revision, offset)?;
                    return Ok(FileReply::LibraryPresetChildren { revision, nodes });
                }
                #[cfg(feature = "medialib")]
                FileRequest::LibraryStockFolderTracks {
                    scope,
                    root,
                    path,
                    filter,
                    revision,
                    offset,
                } => {
                    let library = self
                        .library
                        .as_ref()
                        .ok_or_else(|| io::Error::other("media library is unavailable"))?;
                    let (revision, tracks) = library
                        .stock_folder_tracks(scope, &root, &path, &filter, revision, offset)?;
                    return Ok(FileReply::LibraryFolderTracks { revision, tracks });
                }
                #[cfg(feature = "medialib")]
                FileRequest::LibraryPresetViewLoad => {
                    let library = self
                        .library
                        .as_ref()
                        .ok_or_else(|| io::Error::other("media library is unavailable"))?;
                    return library.load_view_preset().map(FileReply::LibraryPresetView);
                }
                #[cfg(feature = "medialib")]
                FileRequest::LibraryPresetViewSave(view) => {
                    let library = self
                        .library
                        .as_ref()
                        .ok_or_else(|| io::Error::other("media library is unavailable"))?;
                    return library
                        .save_view_preset(view)
                        .map(FileReply::LibraryPresetView);
                }
                #[cfg(feature = "medialib")]
                FileRequest::LibraryPresetChildren {
                    view,
                    filter,
                    parent,
                    revision,
                    offset,
                } => {
                    let library = self
                        .library
                        .as_ref()
                        .ok_or_else(|| io::Error::other("media library is unavailable"))?;
                    library.check_unscoped_stock(view)?;
                    let (revision, nodes) =
                        library.preset_children(view, &filter, parent, revision, offset)?;
                    return Ok(FileReply::LibraryPresetChildren { revision, nodes });
                }
                #[cfg(feature = "medialib")]
                FileRequest::LibraryFolderTracks {
                    root,
                    path,
                    filter,
                    revision,
                    offset,
                } => {
                    let library = self
                        .library
                        .as_ref()
                        .ok_or_else(|| io::Error::other("media library is unavailable"))?;
                    library.check_unscoped_stock(ddb_gtk4::files::LibraryViewPreset::Folders)?;
                    let (revision, tracks) =
                        library.folder_tracks(&root, &path, &filter, revision, offset)?;
                    return Ok(FileReply::LibraryFolderTracks { revision, tracks });
                }
                #[cfg(feature = "medialib")]
                FileRequest::LibraryArtwork(selection) => {
                    let library = self
                        .library
                        .as_ref()
                        .ok_or_else(|| io::Error::other("media library is unavailable"))?;
                    return Ok(FileReply::LibraryArtwork(library.artwork(selection)?));
                }
                #[cfg(feature = "medialib")]
                FileRequest::LibrarySelect { selection, play } => {
                    self.library
                        .as_ref()
                        .ok_or_else(|| io::Error::other("media library is unavailable"))?
                        .select(p, selection, play)?;
                }
                #[cfg(not(feature = "medialib"))]
                FileRequest::LibraryAdd(_)
                | FileRequest::LibraryRescan
                | FileRequest::LibraryCancelScan
                | FileRequest::LibraryRevision
                | FileRequest::LibraryGroups { .. }
                | FileRequest::LibraryCustomPresets
                | FileRequest::LibraryCustomEdit(_)
                | FileRequest::LibraryCustomFolderTracks { .. }
                | FileRequest::LibraryStockCatalog
                | FileRequest::LibraryStockEdit { .. }
                | FileRequest::LibraryStockChildren { .. }
                | FileRequest::LibraryStockFolderTracks { .. }
                | FileRequest::LibraryPresetViewLoad
                | FileRequest::LibraryPresetViewSave(_)
                | FileRequest::LibraryPresetChildren { .. }
                | FileRequest::LibraryFolderTracks { .. }
                | FileRequest::LibraryArtwork(_)
                | FileRequest::LibrarySelect { .. } => {
                    return Err(io::Error::other("media library is unavailable"));
                }
                FileRequest::NewTab => {
                    p.create_tab("New playlist")?;
                }
                FileRequest::Close {
                    tab,
                    revision,
                    discard,
                } => {
                    if !p
                        .snapshot()
                        .tabs
                        .iter()
                        .any(|value| value.id == tab && value.revision == revision)
                    {
                        return Err(io::Error::other(
                            "playlist changed; review and try closing again",
                        ));
                    }
                    p.close_tab(tab, discard)?;
                }
                FileRequest::Save(request) => {
                    let state = p.snapshot();
                    let tab = state
                        .tabs
                        .iter()
                        .find(|tab| tab.id == request.tab)
                        .ok_or_else(|| io::Error::other("playlist was closed"))?;
                    if tab.revision != request.revision {
                        return Err(io::Error::other(
                            "playlist changed; review and try saving again",
                        ));
                    }
                    let path = request
                        .destination
                        .as_deref()
                        .or(request.expected_origin.as_deref())
                        .ok_or_else(|| io::Error::other("choose a destination first"))?;
                    let fname = path
                        .to_str()
                        .ok_or_else(|| io::Error::other("destination is not valid UTF-8"))?;
                    let format = ddb_playlist::Format::from_name(fname)?;
                    if !request.allow_loss {
                        let tracks: Vec<_> =
                            tab.entries.iter().map(|row| (*row.track).clone()).collect();
                        let count = ddb_playlist::losses(format, &tracks);
                        if count != 0 {
                            return Ok(FileReply::Loss(count));
                        }
                    }
                    if let Err(error) = p.save_playlist_checked(
                        request.tab,
                        request.revision,
                        request.expected_origin.as_deref(),
                        request.destination.as_deref(),
                        request.relative,
                        request.allow_loss,
                    ) {
                        if let Some(conflict) = error.get_ref().and_then(|reason| {
                            reason.downcast_ref::<ddb_core::PlaylistSaveConflict>()
                        }) {
                            return Ok(FileReply::SaveConflict(conflict.clone()));
                        }
                        return Err(error);
                    }
                }
                FileRequest::SaveConflictCopy {
                    review,
                    destination,
                } => {
                    p.save_conflicted_playlist_copy(&review, &destination)?;
                }
            }
            Ok(FileReply::Done)
        };
        operation().map_err(|err| err.to_string())
    }
}

#[cfg(all(test, feature = "gtk4"))]
mod tests {
    use super::*;
    use ddb_core::Command;
    use ddb_gtk4::files::{FileControl, FileReply, FileRequest, SaveRequest};
    use std::sync::Arc;

    #[test]
    fn playlist_picker_location_persists_and_drops_a_missing_directory() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let initial = tmp.path().join("save");
        let next = initial.join("nested");
        std::fs::create_dir_all(&next)?;
        let preferences = tmp.path().join("profiles/preferences.json");
        let service = || {
            GtkFiles::new(Arc::new(Player::new())).with_preferences(
                crate::preferences::Settings::new(preferences.clone(), ddb_cli::Output::Null),
            )
        };
        let get = |files: &GtkFiles| match files.execute(FileRequest::PlaylistPickerFolder) {
            Ok(FileReply::PlaylistPickerFolder(folder)) => folder,
            reply => panic!("unexpected folder reply: {reply:?}"),
        };
        let remember = |files: &GtkFiles, path: &std::path::Path| {
            files.execute(FileRequest::RememberPlaylistPickerFolder(path.to_owned()))
        };
        let before = service();
        assert_eq!(get(&before), None);
        assert!(remember(&before, &initial).is_ok());
        assert!(remember(&before, &next).is_ok());
        assert_eq!(get(&service()), Some(next.clone()));
        assert!(remember(&before, std::path::Path::new("relative")).is_err());
        assert_eq!(get(&service()), Some(next.clone()));
        std::fs::remove_dir(next)?;
        assert_eq!(get(&service()), None);
        Ok(())
    }

    #[test]
    fn clipboard_service_accepts_only_native_data_at_the_captured_position() -> io::Result<()> {
        use ddb_core::{
            playlist_export::{
                ExportFormat, ExportScope, ExportTarget, OmissionPolicy, PlaylistExport,
            },
            playlist_paste::{PastePosition, PasteTarget, NATIVE_PLAYLIST_MIME},
        };
        use ddb_plugin_api::TrackRange;

        let player = Arc::new(Player::new());
        let tab = player.snapshot().active.unwrap();
        let mut source = ddb_playlist::uri_track("../album/shared.flac");
        source.key.range = TrackRange::new(88_200, Some(176_400))?;
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![source, ddb_playlist::uri_track("../anchor.flac")],
        })?;

        let state = player.snapshot();
        let first = state.tabs[0].entries[0].clone();
        let anchor = state.tabs[0].entries[1].id;
        let target = PasteTarget::capture(&state.tabs[0], PastePosition::Before(anchor))?;
        assert!(!format!("{target:?}").contains("shared.flac"));
        player.apply(Command::Select {
            tab,
            entries: vec![first.id],
        })?;
        let bytes: Arc<[u8]> =
            PlaylistExport::capture(&player.snapshot(), Some(tab), ExportScope::Selected)
                .map_err(io::Error::other)?
                .encode(
                    ExportFormat::Json,
                    ExportTarget::Clipboard,
                    OmissionPolicy::Refuse,
                )
                .map_err(io::Error::other)?
                .bytes
                .into();

        let service = GtkFiles::new(player.clone());
        let request = |mime: &str, bytes: Arc<[u8]>| FileRequest::ClipboardPaste {
            target: target.clone(),
            mime: mime.into(),
            bytes,
        };
        assert!(service
            .execute(request("text/uri-list", bytes.clone()))
            .is_err());
        assert!(service
            .execute(request(NATIVE_PLAYLIST_MIME, Arc::from(&b"{broken}"[..])))
            .is_err());
        assert_eq!(player.snapshot().tabs[0].entries.len(), 2);
        assert!(matches!(
            service.execute(request(NATIVE_PLAYLIST_MIME, bytes.clone())),
            Ok(FileReply::ClipboardPasted { rows: 1 })
        ));
        let pasted = player.snapshot();
        let entries = &pasted.tabs[0].entries;
        assert_eq!(entries.len(), 3);
        assert_eq!((entries[0].id, entries[2].id), (first.id, anchor));
        assert_eq!(entries[1].track, first.track);
        assert_ne!(entries[1].id, first.id);
        assert!(pasted.playing.is_none());
        assert!(service
            .execute(request(NATIVE_PLAYLIST_MIME, bytes))
            .is_err());
        player.apply(Command::Undo)?;
        assert_eq!(player.snapshot().tabs[0].entries.len(), 2);
        Ok(())
    }

    #[test]
    fn cue_discovery_save_validates_patterns_and_preserves_explicit_sheet_encodings(
    ) -> io::Result<()> {
        use ddb_core::{CueCharset, CuePreference};
        use ddb_gtk4::files::CueDiscoverySettings;

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("preferences.json");
        let sheet = dir.path().join("fixed.cue");
        let mut initial = Preferences::default();
        let mut cue = CueImportPreferences::default();
        cue.set_charset(&sheet, CueCharset::named("cp1251")?)?;
        cue.write_to(&mut initial)?;
        initial.set(None, "resume_previous_session", true.into());
        initial.save(&path)?;
        let player = Arc::new(Player::new());
        let settings = crate::preferences::Settings::new(path.clone(), ddb_cli::Output::Null);
        let files = GtkFiles::new(player).with_preferences(settings);
        let values = CueDiscoverySettings {
            policy: CuePreference::ExternalOnly,
            auto_pair: false,
            allow: vec!["Music*.cue".into()],
            deny: vec!["*.bak.cue".into()],
        };
        assert!(matches!(
            files.execute(FileRequest::CueDiscoverySave(values.clone())),
            Ok(FileReply::Done)
        ));
        assert!(
            matches!(files.execute(FileRequest::CueDiscoveryLoad), Ok(FileReply::CueDiscovery(actual)) if actual == values)
        );
        let after = Preferences::load(&path)?;
        let cue = CueImportPreferences::from_preferences(&after)?;
        assert_eq!(cue.charset_for(&sheet), CueCharset::named("cp1251")?);
        assert_eq!(after.core["resume_previous_session"].as_bool(), Some(true));
        let bytes = std::fs::read(&path)?;
        let invalid = CueDiscoverySettings {
            allow: vec!["folder/*.cue".into()],
            ..values
        };
        assert!(files
            .execute(FileRequest::CueDiscoverySave(invalid))
            .is_err());
        assert_eq!(std::fs::read(path)?, bytes);
        Ok(())
    }

    #[test]
    fn linked_save_reports_external_conflict_and_only_allows_a_new_recovery_file() -> io::Result<()>
    {
        let folder = tempfile::tempdir()?;
        let old = folder.path().join("stored.m3u8");
        let existing = folder.path().join("existing.json");
        let copy = folder.path().join("recovered.json");
        let a = ddb_playlist::uri_track("/music/a.flac");
        let b = ddb_playlist::uri_track("/music/b.flac");
        let external = ddb_playlist::uri_track("/music/external.flac");
        ddb_playlist::save(&old, &[a], false, false)?;
        std::fs::write(&existing, b"leave this file alone")?;
        let player = Arc::new(Player::new());
        let tab = player.open_playlist(&old)?;
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![b],
        })?;
        let service = GtkFiles::new(player.clone());
        let before = player.snapshot();
        let rev = before.tabs[0].revision;
        let mut request = SaveRequest {
            tab,
            revision: rev,
            expected_origin: player.playlist_path(tab),
            destination: None,
            relative: false,
            allow_loss: false,
        };
        ddb_playlist::save(&old, &[external], false, false)?;
        let external_bytes = std::fs::read(&old)?;
        let FileReply::SaveConflict(conflict) = service
            .execute(FileRequest::Save(request.clone()))
            .map_err(io::Error::other)?
        else {
            panic!("external replacement must report a playlist save conflict");
        };
        assert_eq!(conflict.path(), old.as_path());
        assert_eq!(player.snapshot(), before);
        assert!(player.playlist_dirty(tab)?);

        request.destination = Some(old.clone());
        assert!(matches!(
            service.execute(FileRequest::Save(request)),
            Ok(FileReply::SaveConflict(_))
        ));
        assert!(service
            .execute(FileRequest::SaveConflictCopy {
                review: conflict.review().clone(),
                destination: existing.clone(),
            })
            .is_err());
        assert_eq!(std::fs::read(&existing)?, b"leave this file alone");
        assert_eq!(player.snapshot(), before);
        assert_eq!(std::fs::read(&old)?, external_bytes);
        assert!(matches!(
            service.execute(FileRequest::SaveConflictCopy {
                review: conflict.review().clone(),
                destination: copy.clone(),
            }),
            Ok(FileReply::Done)
        ));
        assert_eq!(std::fs::read(&old)?, external_bytes);
        let written = ddb_playlist::load(&copy)?;
        assert_eq!(written.len(), 2);
        assert_eq!(written[0].key.uri, "/music/a.flac");
        assert_eq!(written[1].key.uri, "/music/b.flac");
        assert_eq!(player.playlist_path(tab).as_deref(), Some(copy.as_path()));
        let recovered = player.snapshot();
        assert_eq!(recovered.tabs[0].entries, before.tabs[0].entries);
        assert!(!player.playlist_dirty(tab)?);
        player.apply(Command::Undo)?;
        assert!(player.playlist_dirty(tab)?);
        player.apply(Command::Redo)?;
        assert!(!player.playlist_dirty(tab)?);
        assert_eq!(ddb_playlist::load(&copy)?, written);
        Ok(())
    }

    #[test]
    fn gtk_save_actions_preserve_sources_and_never_silently_discard_subtracks() {
        let folder = tempfile::tempdir().unwrap();
        let original = folder.path().join("stored.json");
        let lossy = folder.path().join("export.m3u8");
        let player = Arc::new(Player::new());
        let tab = player.snapshot().active.unwrap();
        let mut ordinary = ddb_playlist::uri_track("/music/ordinary.flac");
        ordinary
            .tags
            .insert("title".into(), vec!["Original".into()]);
        let mut split = ddb_playlist::uri_track("/music/image.flac");
        split.key.range.end = Some(44_100);
        player
            .apply(Command::Insert {
                tab,
                at: None,
                tracks: vec![ordinary, split],
            })
            .unwrap();
        let service = GtkFiles::new(player.clone());
        let rev = player.snapshot().tabs[0].revision;
        let mut request = SaveRequest {
            tab,
            revision: rev,
            expected_origin: None,
            destination: Some(lossy.clone()),
            relative: false,
            allow_loss: false,
        };
        assert!(matches!(
            service.execute(FileRequest::Save(request.clone())).unwrap(),
            FileReply::Loss(1)
        ));
        assert!(!lossy.exists());
        request.destination = Some(original.clone());
        service.execute(FileRequest::Save(request.clone())).unwrap();
        assert!(original.is_file());
        player.rename_tab(tab, "Renamed".into()).unwrap();
        assert_eq!(player.playlist_path(tab), Some(original));
        player
            .apply(Command::Replace {
                tab,
                tracks: vec![ddb_playlist::uri_track("/music/new.flac")],
            })
            .unwrap();
        assert!(service.execute(FileRequest::Save(request)).is_err());
    }
}

#[cfg(test)]
mod cue_tests {
    use super::*;
    use ddb_core::{CueCharset, ProbedSource};

    #[test]
    fn application_options_use_the_saved_encoding_for_only_the_exact_local_sheet() -> io::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let sheet = temp.path().join("album.cue");
        let wave = temp.path().join("album.wav");
        std::fs::write(&wave, b"identity only; fake source clock in this test")?;
        std::fs::write(&sheet, b"FILE album.wav WAVE\r\nTRACK 01 AUDIO\r\nTITLE \"\xd2\xe8\xf5\xee\"\r\nINDEX 01 00:00:00\r\n")?;
        let sheet = sheet.canonicalize()?;
        let mut prefs = Preferences::default();
        let mut cue = CueImportPreferences::from_preferences(&prefs)?;
        cue.set_charset(&sheet, CueCharset::named("cp1251")?)?;
        cue.write_to(&mut prefs)?;
        let persisted = temp.path().join("preferences.json");
        prefs.save(&persisted)?;
        let options = cue_options_from(&Preferences::load(&persisted)?)?;
        let imported = ddb_core::import_media_paths(&[sheet], &options, &|_| {
            Ok(ProbedSource {
                sample_rate: 44_100,
                total_frames: Some(44_100),
            })
        })?;
        assert_eq!(imported.tracks[0].tags["title"], [String::from("Тихо")]);
        Ok(())
    }
}
