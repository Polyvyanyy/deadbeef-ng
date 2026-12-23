use super::GtkFiles;
use crate::dsp_settings::rack_presets::{
    list_rack_presets, load_rack_preset, remove_rack_preset, save_rack_preset,
};
use ddb_gtk4::files::{BatchThreeReply, BatchThreeRequest, ReleaseReply, ReleaseRequest};
use std::io;

fn bad(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

impl GtkFiles {
    pub(super) fn execute_batch_three(
        &self,
        request: BatchThreeRequest,
    ) -> io::Result<BatchThreeReply> {
        match request {
            BatchThreeRequest::ImportMedia { target, paths, disposition, job } => {
                match self.import_media(target, paths, disposition, &job) {
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                        Ok(BatchThreeReply::ImportCancelled)
                    }
                    reply => reply,
                }
            }
            BatchThreeRequest::WaveformSeekOverview {
                target,
                columns,
                job,
            } => self
                .waveform_seek_overview(&target, columns, &job)
                .map(BatchThreeReply::WaveformSeekOverview),
            BatchThreeRequest::MigrationApplyExtra { ticket, extra } => {
                let wizard = self.migration.as_ref()
                    .ok_or_else(|| io::Error::other("Migration wizard is unavailable."))?;
                wizard.apply_reviewed_extra(
                    &self.player,
                    ticket,
                    extra,
                    self.active_layout.as_deref(),
                )?;
                Ok(BatchThreeReply::Done)
            }
            BatchThreeRequest::ResolveAlbumArtwork { target } => {
                #[cfg(target_os = "linux")]
                {
                    let prefs = self.release_profile()?.load_profile()?;
                    let settings = ddb_desktop::services::Settings::load(&prefs)?;
                    #[cfg(feature = "medialib")]
                    let thumb_dir = self.library.as_ref().and_then(|lib| lib.thumb_dir());
                    #[cfg(not(feature = "medialib"))]
                    let thumb_dir: Option<&std::path::Path> = None;
                    crate::front_cover::album_artwork_preview_with_thumbs(
                        &self.player,
                        &target,
                        &settings,
                        thumb_dir,
                    )
                    .map(BatchThreeReply::AlbumArtwork)
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = target;
                    Ok(BatchThreeReply::AlbumArtwork(None))
                }
            }
            BatchThreeRequest::RecentPlaylists => Ok(BatchThreeReply::RecentPlaylists(
                self.player.recent_playlist_paths(),
            )),
            BatchThreeRequest::SortPlaylistFileMtime {
                tab,
                revision,
                direction,
            } => {
                self.player
                    .sort_playlist_file_mtime(tab, revision, direction)?;
                Ok(BatchThreeReply::Done)
            }
            BatchThreeRequest::LoadLibraryExpansion => {
                #[cfg(feature = "medialib")]
                if let Some(library) = &self.library {
                    return library
                        .load_folder_expansion()
                        .map(BatchThreeReply::LibraryExpansion);
                }
                Ok(BatchThreeReply::LibraryExpansion(Vec::new()))
            }
            BatchThreeRequest::SaveLibraryExpansion(paths) => {
                #[cfg(feature = "medialib")]
                if let Some(library) = &self.library {
                    return library
                        .save_folder_expansion(paths)
                        .map(BatchThreeReply::LibraryExpansion);
                }
                Ok(BatchThreeReply::LibraryExpansion(paths))
            }
            BatchThreeRequest::RackPresets => {
                list_rack_presets(&self.release_profile()?.load_profile()?)
                    .map(BatchThreeReply::RackPresets)
            }
            BatchThreeRequest::SaveRackPreset { preset, replace } => {
                let profile = self.release_profile()?;
                let mut prefs = profile.load_profile()?;
                save_rack_preset(&mut prefs, preset, replace)?;
                let updated = list_rack_presets(&prefs)?;
                profile.save_profile(&prefs)?;
                Ok(BatchThreeReply::RackPresets(updated))
            }
            BatchThreeRequest::ApplyRackPreset { name } => {
                let prefs = self.release_profile()?.load_profile()?;
                let mut rack = load_rack_preset(&prefs, &name)?.rack;
                rack.revision = crate::dsp_settings::resolved_pcm_rack(&prefs)?.revision;
                match self.execute_release(ReleaseRequest::DspRackSave(rack))? {
                    ReleaseReply::DspRack(applied) => Ok(BatchThreeReply::RackApplied(applied)),
                    _ => Err(io::Error::other("The DSP rack was not applied.")),
                }
            }
            BatchThreeRequest::RemoveRackPreset { name } => {
                let profile = self.release_profile()?;
                let mut prefs = profile.load_profile()?;
                remove_rack_preset(&mut prefs, &name)?;
                let updated = list_rack_presets(&prefs)?;
                profile.save_profile(&prefs)?;
                Ok(BatchThreeReply::RackPresets(updated))
            }
            BatchThreeRequest::SacdAreaLoad => Ok(BatchThreeReply::SacdArea(
                crate::preferences::sacd_area(&self.release_profile()?.load_profile()?),
            )),
            BatchThreeRequest::SacdAreaSave(area) => {
                let profile = self.release_profile()?;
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
