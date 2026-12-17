//! App-side actions for the second Linux release batch.
use super::GtkFiles;
use ddb_core::{
    config::Preferences, tf::Program, Control, IncomingPlaylistMode, IncomingPlaylistTarget, Player,
};
use ddb_gtk4::files::{
    BatchTwoReply, BatchTwoRequest, BrowserImportDisposition, BrowserImportTarget,
    FileBrowserEntry, FileBrowserKind, Mp3TagKind, Mp3TagPriority, PlaylistPresentation,
    TrackActionTarget,
};
use ddb_plugin_api::{Entry, PlaylistId};
use std::{io, path::PathBuf};

fn bad(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn checked_row(
    player: &Player,
    target: &TrackActionTarget,
) -> io::Result<(PlaylistId, u64, Entry)> {
    player
        .snapshot()
        .tabs
        .iter()
        .find_map(|tab| {
            tab.entries
                .iter()
                .find(|row| row.id == target.entry && row.track.key == target.key)
                .map(|row| (tab.id, tab.revision, row.clone()))
        })
        .ok_or_else(|| bad("This track changed. Select it again."))
}

fn mp3_priority(prefs: &Preferences) -> io::Result<Mp3TagPriority> {
    let options = crate::track_properties::configured_tag_options(prefs)?;
    let kinds = options
        .priority
        .iter()
        .map(|kind| match kind {
            ddb_tags::TagSource::Id3v2 => Ok(Mp3TagKind::Id3v2),
            ddb_tags::TagSource::Ape => Ok(Mp3TagKind::ApeV2),
            ddb_tags::TagSource::Id3v1 => Ok(Mp3TagKind::Id3v1),
            _ => Err(bad("Unknown MP3 tag source")),
        })
        .collect::<io::Result<Vec<_>>>()?;
    Ok(Mp3TagPriority {
        order: kinds
            .try_into()
            .map_err(|_| bad("Specify all three MP3 tag sources"))?,
        first_tag_only: options.first_tag_only,
    })
}

fn save_mp3_priority(prefs: &mut Preferences, value: &Mp3TagPriority) -> io::Result<()> {
    if value
        .order
        .iter()
        .enumerate()
        .any(|(index, kind)| value.order[..index].contains(kind))
    {
        return Err(bad("Specify each MP3 tag source once"));
    }
    let order = value.order.map(|kind| match kind {
        Mp3TagKind::Id3v2 => "id3v2",
        Mp3TagKind::ApeV2 => "apev2",
        Mp3TagKind::Id3v1 => "id3v1",
    });
    prefs.set(Some("tags"), "mp3_priority", serde_json::to_value(order)?);
    prefs.set(Some("tags"), "first_tag_only", value.first_tag_only.into());
    Ok(())
}

fn browse(directory: PathBuf) -> io::Result<Vec<FileBrowserEntry>> {
    if !directory.is_absolute() {
        return Err(bad("Choose an absolute directory to browse."));
    }
    const CAP: usize = 8_192;
    let entries = ddb_vfs::read_local_directory(&directory, CAP + 1)?;
    if entries.len() > CAP {
        return Err(bad(
            "This folder has too many entries for the file browser. Use the file picker.",
        ));
    }
    let mut rows: Vec<_> = entries
        .into_iter()
        .filter_map(|entry| {
            let kind = if entry.file_type.is_dir() {
                FileBrowserKind::Directory
            } else if !entry.file_type.is_file() {
                return None;
            } else if crate::playlist(&entry.path) {
                FileBrowserKind::Playlist
            } else {
                let extension = entry.path.extension()?.to_str()?.to_ascii_lowercase();
                if !matches!(
                    extension.as_str(),
                    "aac"
                        | "ac3"
                        | "aif"
                        | "aiff"
                        | "alac"
                        | "amr"
                        | "ape"
                        | "au"
                        | "caf"
                        | "cue"
                        | "dff"
                        | "dsf"
                        | "dts"
                        | "eac3"
                        | "flac"
                        | "gbs"
                        | "iso"
                        | "it"
                        | "m4a"
                        | "m4b"
                        | "mid"
                        | "midi"
                        | "mka"
                        | "mkv"
                        | "mod"
                        | "mp3"
                        | "mp4"
                        | "mpc"
                        | "nsf"
                        | "oga"
                        | "ogg"
                        | "opus"
                        | "ra"
                        | "rf64"
                        | "s3m"
                        | "sap"
                        | "shn"
                        | "snd"
                        | "spc"
                        | "spx"
                        | "tak"
                        | "tta"
                        | "vgm"
                        | "vgz"
                        | "w64"
                        | "wav"
                        | "webm"
                        | "wma"
                        | "wv"
                        | "xm"
                        | "zip"
                ) {
                    return None;
                }
                FileBrowserKind::Audio
            };
            Some(FileBrowserEntry {
                path: entry.path,
                name: entry.name.to_string_lossy().into_owned(),
                kind,
            })
        })
        .collect();
    rows.sort_by(|left, right| {
        (
            left.kind != FileBrowserKind::Directory,
            left.name.to_lowercase(),
        )
            .cmp(&(
                right.kind != FileBrowserKind::Directory,
                right.name.to_lowercase(),
            ))
            .then_with(|| left.name.cmp(&right.name))
    });
    Ok(rows)
}

const PRESENTATION: &str = "playlist_presentation";

fn validate_presentation(value: &PlaylistPresentation) -> io::Result<()> {
    if value.named_groups.len() > 64 {
        return Err(bad("Save up to 64 named grouping formats"));
    }
    let mut labels = std::collections::BTreeSet::new();
    for (label, format) in &value.named_groups {
        if label.trim().is_empty()
            || label.len() > 96
            || label.chars().any(char::is_control)
            || !labels.insert(label.to_lowercase())
        {
            return Err(bad(
                "Use a distinct, nonempty name for each grouping format",
            ));
        }
        if format.is_empty() || format.len() > 4096 || format.contains('\0') {
            return Err(bad("Use a nonempty grouping format of at most 4096 bytes"));
        }
        Program::compile(format)?;
    }
    if let Some(format) = &value.status_bar_format {
        if format.is_empty() || format.len() > 4096 || format.contains('\0') {
            return Err(bad("Use a nonempty status format of at most 4096 bytes"));
        }
        Program::compile(format)?;
    }
    Ok(())
}

fn presentation(prefs: &Preferences) -> io::Result<PlaylistPresentation> {
    let value = |key| {
        prefs
            .components
            .get(PRESENTATION)
            .and_then(|fields| fields.get(key))
    };
    let named_groups = value("named_groups")
        .map(|value| serde_json::from_value(value.clone()))
        .transpose()?
        .unwrap_or_default();
    let status_bar_format = value("status_bar_format")
        .map(|value| serde_json::from_value(value.clone()))
        .transpose()?
        .flatten();
    let value = PlaylistPresentation {
        named_groups,
        status_bar_format,
    };
    validate_presentation(&value)?;
    Ok(value)
}

fn save_presentation(prefs: &mut Preferences, value: &PlaylistPresentation) -> io::Result<()> {
    validate_presentation(value)?;
    prefs.set(
        Some(PRESENTATION),
        "named_groups",
        serde_json::to_value(&value.named_groups)?,
    );
    prefs.set(
        Some(PRESENTATION),
        "status_bar_format",
        serde_json::to_value(&value.status_bar_format)?,
    );
    Ok(())
}

fn import_paths(
    player: &Player,
    target: BrowserImportTarget,
    paths: Vec<PathBuf>,
    disposition: BrowserImportDisposition,
) -> io::Result<BatchTwoReply> {
    if paths.is_empty() || paths.len() > 4096 || paths.iter().any(|path| !path.is_absolute()) {
        return Err(bad("Select up to 4096 local files or folders"));
    }
    let (tab, entries) = match target {
        BrowserImportTarget::Tab { tab, revision } => {
            let tracks = super::read_media_tracks(paths)?;
            (tab, player.append_reviewed_tracks(tab, revision, tracks)?)
        }
        BrowserImportTarget::New => {
            let plan = player
                .plan_incoming_playlist(IncomingPlaylistTarget::New, IncomingPlaylistMode::Append)?
                .with_derived_name();
            let (applied, entries) = plan.commit_with_entries(super::read_media_tracks(paths)?)?;
            (applied.tab, entries)
        }
    };
    let ids: Vec<_> = entries.iter().map(|entry| entry.id).collect();
    match disposition {
        BrowserImportDisposition::Add => {}
        BrowserImportDisposition::Play => {
            if let Some(entry) = entries.first() {
                player.play_entry_matching(entry.id, &entry.track.key)?;
            }
        }
        BrowserImportDisposition::Enqueue => {
            if !ids.is_empty() {
                player.enqueue(&ids)?;
            }
        }
    }
    Ok(BatchTwoReply::Imported { tab, entries: ids })
}

impl GtkFiles {
    fn desktop_service_preferences(&self) -> io::Result<ddb_gtk4::files::DesktopPreferences> {
        let state = self
            .service_state_directory
            .as_deref()
            .ok_or_else(|| bad("No desktop service state directory is available."))?;
        crate::desktop_preferences::load(
            &self.release_profile()?.load_profile()?,
            state,
            self.portable_root.clone(),
        )
    }

    pub(super) fn execute_batch_two(&self, request: BatchTwoRequest) -> io::Result<BatchTwoReply> {
        let player = self.player.as_ref();
        match request {
            BatchTwoRequest::ImportPaths {
                target,
                paths,
                disposition,
            } => import_paths(player, target, paths, disposition),
            BatchTwoRequest::Mp3TagPriorityLoad => {
                mp3_priority(&self.release_profile()?.load_profile()?)
                    .map(BatchTwoReply::Mp3TagPriority)
            }
            BatchTwoRequest::Mp3TagPrioritySave(value) => {
                let profile = self.release_profile()?;
                let mut prefs = profile.load_profile()?;
                save_mp3_priority(&mut prefs, &value)?;
                profile.save_profile(&prefs)?;
                Ok(BatchTwoReply::Mp3TagPriority(value))
            }
            BatchTwoRequest::PlaylistPresentationLoad => {
                presentation(&self.release_profile()?.load_profile()?)
                    .map(BatchTwoReply::PlaylistPresentation)
            }
            BatchTwoRequest::PlaylistPresentationSave(value) => {
                let profile = self.release_profile()?;
                let mut prefs = profile.load_profile()?;
                save_presentation(&mut prefs, &value)?;
                profile.save_profile(&prefs)?;
                Ok(BatchTwoReply::PlaylistPresentation(value))
            }
            BatchTwoRequest::Browse { directory } => browse(directory).map(BatchTwoReply::Browser),
            BatchTwoRequest::DesktopLoad => self
                .desktop_service_preferences()
                .map(BatchTwoReply::Desktop),
            BatchTwoRequest::DesktopSave(value) => {
                let profile = self.release_profile()?;
                let mut prefs = profile.load_profile()?;
                #[cfg(feature = "tray")]
                let (tray_scroll, close_to_tray) = (value.tray_scroll, value.close_to_tray);
                crate::desktop_preferences::save(&mut prefs, value)?;
                profile.save_profile(&prefs)?;
                #[cfg(feature = "tray")]
                if let Some(shared) = &self.tray_scroll {
                    *shared
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = tray_scroll;
                }
                #[cfg(feature = "tray")]
                if let Some((enabled, _)) = &self.tray_close {
                    enabled.store(close_to_tray, std::sync::atomic::Ordering::Release);
                }
                self.desktop_service_preferences()
                    .map(BatchTwoReply::Desktop)
            }
            BatchTwoRequest::ScrobbleCredential {
                provider,
                credential,
            } => {
                #[cfg(feature = "scrobbling")]
                {
                    let state = self
                        .service_state_directory
                        .as_deref()
                        .ok_or_else(|| bad("No scrobbling state directory is available."))?;
                    ddb_desktop::scrobble::set_credential(
                        state,
                        provider,
                        credential.map(ddb_gtk4::files::CredentialInput::into_inner),
                    )?;
                    self.desktop_service_preferences()
                        .map(BatchTwoReply::Desktop)
                }
                #[cfg(not(feature = "scrobbling"))]
                {
                    let _ = (provider, credential);
                    Err(bad("Scrobbling was not built."))
                }
            }
            BatchTwoRequest::RunShellAction { id, targets, job } => {
                let prefs = self.release_profile()?.load_profile()?;
                crate::desktop_preferences::run_shell(player, &prefs, &id, targets, &job)?;
                Ok(BatchTwoReply::Done)
            }
            BatchTwoRequest::SaveAlbumArtwork { target, folder } => {
                #[cfg(target_os = "linux")]
                {
                    let prefs = self.release_profile()?.load_profile()?;
                    let settings = ddb_desktop::services::Settings::load(&prefs)?;
                    crate::front_cover::save_album_artwork(player, &target, &folder, &settings)?;
                    Ok(BatchTwoReply::Done)
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = (target, folder);
                    Err(bad("Album artwork export is only available on Linux."))
                }
            }
            BatchTwoRequest::OpenAlbumArtwork { target } => {
                #[cfg(target_os = "linux")]
                {
                    use gio::prelude::FileExt as _;
                    let prefs = self.release_profile()?.load_profile()?;
                    let settings = ddb_desktop::services::Settings::load(&prefs)?;
                    let cache = self
                        .service_state_directory
                        .as_deref()
                        .ok_or_else(|| bad("No artwork cache directory is available."))?
                        .join("artwork-cache");
                    let path =
                        crate::front_cover::open_album_artwork(player, &target, &cache, &settings)?;
                    let file = gio::File::for_path(path);
                    gio::AppInfo::launch_default_for_uri(
                        &file.uri(),
                        None::<&gio::AppLaunchContext>,
                    )
                    .map_err(io::Error::other)?;
                    Ok(BatchTwoReply::Done)
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = target;
                    Err(bad("Album artwork viewing is only available on Linux."))
                }
            }
            BatchTwoRequest::Lyrics(target) => {
                crate::desktop_preferences::lyrics(player, target).map(BatchTwoReply::Lyrics)
            }
            BatchTwoRequest::OutputLoad => Ok(BatchTwoReply::Output(
                crate::output_binding::load_output_recovery_policy(
                    &self.release_profile()?.load_profile()?,
                ),
            )),
            BatchTwoRequest::OutputSave(policy) => {
                let profile = self.release_profile()?;
                let mut prefs = profile.load_profile()?;
                crate::output_binding::store_output_recovery_policy(&mut prefs, policy);
                profile.save_profile(&prefs)?;
                crate::output_binding::publish_output_recovery_policy(policy);
                Ok(BatchTwoReply::Output(policy))
            }
            BatchTwoRequest::Statistics(target) => {
                let (_, _, row) = checked_row(player, &target)?;
                Ok(BatchTwoReply::Statistics(
                    player.track_statistics(&row.track.key),
                ))
            }
            BatchTwoRequest::RadioLoad(target) => {
                let (_, _, row) = checked_row(player, &target)?;
                crate::network::radio_preferences(&row.track).map(BatchTwoReply::Radio)
            }
            BatchTwoRequest::RadioSave {
                target,
                preferences,
            } => {
                let (tab, revision, row) = checked_row(player, &target)?;
                let tags = crate::network::radio_save_tags(&row.track, preferences.clone())?;
                player.refresh_tags_for_entries_checked(
                    tab,
                    revision,
                    &[(row.id, row.track, tags)],
                )?;
                Ok(BatchTwoReply::Radio(preferences))
            }
            BatchTwoRequest::RefreshStreamMetadata(target) => {
                let (tab, revision, row) = checked_row(player, &target)?;
                let tags = crate::network::radio_refresh_tags(&row.track)?;
                player.refresh_tags_for_entries_checked(
                    tab,
                    revision,
                    &[(row.id, row.track, tags)],
                )?;
                Ok(BatchTwoReply::Done)
            }
        }
    }
}
