//! Wire the batch file requests to the existing application services.
use super::GtkFiles;
use ddb_core::{
    track_eq::{TrackEqOverride, TrackEqOverrides},
    Control,
};
use ddb_gtk4::files::{
    BatchThreeRequest, BatchTwoRequest, ConversionRequest, FileRequest, MetadataRequest, ReleaseReply, ReleaseRequest,
    ReplayGainRequest,
};
use std::io;

#[path = "release_batch_three.rs"]
mod batch_three;

#[path = "release_waveform.rs"]
mod waveform;

#[path = "release_import.rs"]
mod media_import;

pub(super) fn is_background(request: &FileRequest) -> bool {
    matches!(
        request,
        FileRequest::Release(ReleaseRequest::Conversion(ConversionRequest::Run { .. }))
            | FileRequest::Release(ReleaseRequest::Conversion(ConversionRequest::Preview { .. }))
            | FileRequest::Release(ReleaseRequest::ReplayGain(
                ReplayGainRequest::Preview { .. }
            ))
            | FileRequest::Release(ReleaseRequest::Metadata(MetadataRequest::Preview { .. }))
            | FileRequest::Release(ReleaseRequest::BatchThree(
                BatchThreeRequest::ImportMedia { .. }
                    | BatchThreeRequest::ResolveAlbumArtwork { .. }
                    | BatchThreeRequest::SortPlaylistFileMtime { .. }
                    | BatchThreeRequest::WaveformSeekOverview { .. }
            ))
            | FileRequest::Release(ReleaseRequest::BatchTwo(
                BatchTwoRequest::Browse { .. } | BatchTwoRequest::RunShellAction { .. }
            ))
    )
}

impl GtkFiles {
    pub(super) fn release_profile(&self) -> io::Result<&crate::preferences::Settings> {
        self.preferences
            .as_ref()
            .ok_or_else(|| io::Error::other("No preferences profile is available."))
    }

    pub(super) fn execute_release(&self, request: ReleaseRequest) -> io::Result<ReleaseReply> {
        let player = self.player.as_ref();
        match request {
            ReleaseRequest::BatchThree(request) => {
                self.execute_batch_three(request).map(ReleaseReply::BatchThree)
            }
            ReleaseRequest::BatchTwo(request) => {
                self.execute_batch_two(request).map(ReleaseReply::BatchTwo)
            }
            ReleaseRequest::DecodersLoad => self.decoder_preferences().map(ReleaseReply::Decoders),
            ReleaseRequest::SoundFontSave(path) => {
                self.release_profile()?.save_decoder_soundfont(path)?;
                self.decoder_preferences().map(ReleaseReply::Decoders)
            }
            ReleaseRequest::Conversion(request) => {
                let profile = self.release_profile()?;
                let rack = crate::dsp_settings::resolved_pcm_rack(&profile.load_profile()?)?;
                self.converter
                    .release(player, &profile.codec_presets_location(), request, rack)
            }
            ReleaseRequest::ReplayGain(request) => self.track_gain_batch.release(player, request),
            ReleaseRequest::Metadata(request) => self.tag_editor.release(player, request),
            ReleaseRequest::DspRackLoad => {
                crate::dsp_settings::resolved_pcm_rack(&self.release_profile()?.load_profile()?)
                    .map(ReleaseReply::DspRack)
            }
            ReleaseRequest::DspRackSave(mut rack) => {
                let profile = self.release_profile()?;
                let mut saved = profile.load_profile()?;
                let current = crate::dsp_settings::resolved_pcm_rack(&saved)?;
                if current.revision != rack.revision {
                    return Err(io::Error::other(
                        "The DSP rack changed. Reopen it and try again.",
                    ));
                }
                rack.revision = rack
                    .revision
                    .checked_add(1)
                    .ok_or_else(|| io::Error::other("The DSP rack revision is out of range."))?;
                let current_head = player.snapshot().playhead;
                let active_peq = profile.release_active_peq(player, &saved)?;
                let chain = crate::dsp_settings::prepare_pcm_rack(&rack, active_peq.as_ref())?;
                crate::dsp_settings::store_pcm_rack(&mut saved, &rack)?;
                profile.save_profile(&saved)?;
                if let Some(sender) = &self.live_dsp {
                    let _completion = sender.submit_pcm_rack_with_buffering(
                        current_head.epoch,
                        current_head.entry,
                        chain,
                        rack.buffering,
                    );
                }
                Ok(ReleaseReply::DspRack(rack))
            }
            ReleaseRequest::TrackEqSave { target, settings } => {
                let live = player.snapshot();
                let matches = live
                    .tabs
                    .iter()
                    .flat_map(|tab| tab.entries.iter())
                    .any(|row| row.id == target.entry && row.track.key == target.key);
                if !matches {
                    return Err(io::Error::other(
                        "The track changed. Select it again before saving EQ.",
                    ));
                }
                let profile = self.release_profile()?;
                let mut saved = profile.load_profile()?;
                let mut overrides = TrackEqOverrides::from_preferences(&saved)?;
                overrides.set(target.key, TrackEqOverride::Preset(settings))?;
                overrides.write_preferences(&mut saved)?;
                profile.save_profile(&saved)?;
                if let Some(updates) = &self.track_eq_updates {
                    updates.publish(overrides);
                }
                Ok(ReleaseReply::Done)
            }
            ReleaseRequest::AudioStreams(target) => {
                crate::playback::audio_streams(&target).map(ReleaseReply::AudioStreams)
            }
            ReleaseRequest::SetAudioStream { target, stream } => {
                crate::playback::select_audio_stream(player, &target, stream)?;
                Ok(ReleaseReply::Done)
            }
        }
    }
}
