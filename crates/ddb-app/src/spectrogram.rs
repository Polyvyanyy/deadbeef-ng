//! The offline GTK tool owns a separate, seekable local decoder, not the playing stream.

use ddb_core::Player;
#[cfg(feature = "dsd")]
use ddb_gtk4::files::DsdSpectrogramInfo;
use ddb_gtk4::files::SpectrogramData;
use ddb_plugin_api::EntryId;
#[cfg(feature = "dsd")]
use ddb_plugin_api::{Decoder, Encoding};
use std::{
    io,
    sync::atomic::{AtomicBool, Ordering},
};

pub fn analyze(
    player: &Player,
    entry: EntryId,
    cancel: &AtomicBool,
) -> io::Result<SpectrogramData> {
    if cancel.load(Ordering::Acquire) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Spectrogram cancelled",
        ));
    }
    let mut track = (*crate::track_properties::selected(player, &[entry])?[0]).clone();
    let path = ddb_vfs::local_path(&track.key.uri)
        .map_err(|_| io::Error::other("Spectrogram requires a seekable local track"))?;
    if !path.is_absolute() || !path.is_file() {
        return Err(io::Error::other(
            "Spectrogram requires a regular local media file",
        ));
    }
    let canonical = path.canonicalize()?;
    track.key.uri = canonical
        .to_str()
        .ok_or_else(|| io::Error::other("Media path is not valid UTF-8"))?
        .to_owned();
    let (decoder, seekable) = crate::playback::open(&track)?;
    if !seekable {
        return Err(io::Error::other(
            "Spectrogram requires a seekable local track",
        ));
    }
    let range = track.key.range;
    #[cfg(feature = "dsd")]
    let (mut decoder, range, dsd_analysis) = if decoder.format().encoding == Encoding::DsdMsb {
        let (pcm, description) = ddb_dsd::PcmDecoder::for_analysis(decoder)?;
        let analysis_range = pcm.map_range(range)?;
        let info = DsdSpectrogramInfo {
            source_bit_rate_hz: description.source_bit_rate,
            cutoff_hz: description.fir_cutoff_hz.round() as u32,
        };
        (
            Box::new(pcm) as Box<dyn Decoder>,
            analysis_range,
            Some(info),
        )
    } else {
        (decoder, range, None)
    };
    #[cfg(not(feature = "dsd"))]
    let (mut decoder, dsd_analysis) = (decoder, None);
    let analysis = ddb_dsp::analyze_spectrogram(
        decoder.as_mut(),
        range,
        ddb_dsp::SpectrogramOptions::default(),
        || cancel.load(Ordering::Acquire),
    )?;
    Ok(SpectrogramData {
        rate_hz: analysis.sample_rate,
        start_frame: analysis.analyzed_range.start,
        end_frame: analysis
            .analyzed_range
            .end
            .ok_or_else(|| io::Error::other("Spectrogram has no analysis end"))?,
        fft_size: analysis.fft_size,
        bins: analysis.bins,
        columns: analysis.columns,
        frames_per_column: analysis.frames_per_column,
        floor_dbfs: analysis.floor_dbfs,
        dbfs: analysis.dbfs.into(),
        dsd_analysis,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_core::{Command, Control};
    use ddb_plugin_api::TrackRange;

    #[test]
    fn analyzes_only_the_selected_range_and_preserves_input() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("synthetic-range.wav");
        let mut bytes = b"RIFF".to_vec();
        let data_size = 8192u32;
        bytes.extend_from_slice(&(36 + data_size).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
        bytes.extend_from_slice(&8_000u32.to_le_bytes());
        bytes.extend_from_slice(&16_000u32.to_le_bytes());
        bytes.extend_from_slice(b"\x02\0\x10\0data");
        bytes.extend_from_slice(&data_size.to_le_bytes());
        bytes.resize(bytes.len() + data_size as usize, 0);
        std::fs::write(&path, &bytes)?;
        let player = Player::new();
        let mut track = ddb_playlist::uri_track(path.to_str().unwrap());
        track.key.range = TrackRange::new(100, Some(3_000))?;
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![track],
        })?;
        let entry = player.snapshot().tabs[0].entries[0].id;
        let data = analyze(&player, entry, &AtomicBool::new(false))?;
        assert_eq!(
            (data.rate_hz, data.start_frame, data.end_frame),
            (8_000, 100, 3_000)
        );
        assert_eq!(data.dbfs.len(), data.bins * data.columns);
        assert!(data.dsd_analysis.is_none());
        assert!(
            matches!(analyze(&player, entry, &AtomicBool::new(true)), Err(e) if e.kind() == io::ErrorKind::Interrupted)
        );
        assert_eq!(std::fs::read(path)?, bytes);
        Ok(())
    }
}
