//! Bridge from player intent to the non-real-time audio controller.

use ddb_audio::{Playback, PlaybackOptions};
use ddb_cli::Output;
use ddb_core::{Control, Event, PlaybackStatus, Player};
use ddb_plugin_api::{AudioOutput, Decoder, DecoderFactory, Track};
use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

pub fn start(
    player: Arc<Player>,
    stop: Arc<AtomicBool>,
    kind: Output,
) -> io::Result<JoinHandle<()>> {
    let output = output(kind)?;
    let events = player.subscribe(128);
    thread::Builder::new()
        .name("playback-control".into())
        .spawn(move || {
            drive(
                &player,
                stop,
                events,
                Playback::new(output, PlaybackOptions::default()),
            );
        })
}

fn output(kind: Output) -> io::Result<Box<dyn AudioOutput>> {
    Ok(match kind {
        #[cfg(feature = "pipewire")]
        Output::PipeWire => Box::new(ddb_output_pipewire::PipeWireOutput::default()),
        #[cfg(feature = "alsa")]
        Output::Alsa => Box::new(ddb_output_alsa::AlsaOutput::default()),
        #[cfg(feature = "null-output")]
        Output::Null => Box::new(ddb_output_null::NullOutput::clocked()),
        #[allow(unreachable_patterns)]
        _ => return Err(io::Error::other("selected output was not built")),
    })
}

fn drive(
    player: &Player,
    stop: Arc<AtomicBool>,
    events: mpsc::Receiver<Event>,
    mut audio: Playback,
) {
    let mut epoch = None;
    let mut paused = false;
    let mut gain = None;
    let mut position = None;
    while !stop.load(Ordering::Acquire) {
        let snapshot = player.snapshot();
        let head = snapshot.playhead;
        let seek = events
            .try_iter()
            .take(128)
            .filter_map(|event| match event {
                Event::Seeked {
                    epoch,
                    position_frames,
                } if epoch == head.epoch => Some(position_frames),
                _ => None,
            })
            .last();
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            if epoch != Some(head.epoch) {
                let _ = audio.stop();
                epoch = Some(head.epoch);
                paused = false;
                gain = None;
                position = None;
                if let (Some(id), Some(track)) = (head.entry, &snapshot.playing) {
                    let (decoder, seekable) = open(track)?;
                    let rate = decoder.format().rate;
                    let len = track.key.range.len().or_else(|| {
                        decoder
                            .total_frames()
                            .and_then(|end| end.checked_sub(track.key.range.start))
                    });
                    audio.play(id, decoder, track.key.range)?;
                    if !player.report_ready(head.epoch, rate, len, seekable) {
                        audio.stop()?;
                        return Ok(());
                    }
                } else {
                    return Ok(());
                }
            }
            if let Some(track) = &snapshot.playing {
                let wants_pause = head.status == PlaybackStatus::Paused;
                if wants_pause != paused {
                    if wants_pause {
                        audio.pause()?;
                    } else {
                        audio.resume()?;
                    }
                    paused = wants_pause;
                }
                let current = audio.poll()?;
                if current.volume_writable && gain != Some(head.linear_gain.to_bits()) {
                    audio.set_gain(head.linear_gain)?;
                    gain = Some(head.linear_gain.to_bits());
                } else if current.volume_writable != head.volume_writable {
                    player.update_playhead(head.epoch, |h| {
                        h.volume_writable = current.volume_writable
                    });
                }
                if let Some(relative) = seek {
                    audio.seek(track.key.range.start.saturating_add(relative))?;
                    position = None;
                } else if current.ended {
                    player.report_ended(head.epoch);
                } else if position != Some(current.position_frames) {
                    position = Some(current.position_frames);
                    player.report_position(head.epoch, current.position_frames);
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            let _ = audio.stop();
            player.report_error(head.epoch, error.to_string());
        }
        thread::sleep(Duration::from_millis(10));
    }
    let _ = audio.stop();
}

fn open(track: &Track) -> io::Result<(Box<dyn Decoder>, bool)> {
    let source = ddb_vfs::Vfs::new(Duration::from_secs(3)).open(&track.key.uri)?;
    let seekable = source.is_seekable();
    #[cfg(feature = "dsd")]
    let source = {
        let mut source = source;
        if seekable {
            let mut prefix = [0; 4096];
            let size = source.read(&mut prefix)?;
            source.seek(io::SeekFrom::Start(0))?;
            if ddb_dsd::DsdFactory.probe(&prefix[..size], Some(&track.key.uri)) > 0 {
                return ddb_dsd::DsdFactory
                    .open(source, track.key.stream)
                    .map(|decoder| (decoder, true));
            }
        }
        source
    };
    ddb_decoders::PcmFactory
        .open(source, track.key.stream)
        .map(|decoder| (decoder, seekable))
}
