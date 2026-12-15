//! Bridge from player intent to the non-real-time audio controller.

use ddb_audio::{DsdMode, Playback, PlaybackOptions, PlaybackSegment};
use ddb_cli::Output;
use ddb_core::{Control, Event, PlaybackStatus, Player, Snapshot};
use ddb_plugin_api::{AudioOutput, Decoder, DecoderFactory, EntryId, Track};
use std::{
    collections::HashSet,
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
    options: PlaybackOptions,
    replaygain: crate::preferences::ReplayPreferences,
    headless: bool,
) -> io::Result<JoinHandle<()>> {
    let output = output(kind, &options)?;
    let dsd_mode = options.dsd_mode;
    let events = player.subscribe(128);
    thread::Builder::new()
        .name("playback-control".into())
        .spawn(move || {
            drive(
                &player,
                stop,
                events,
                Playback::new(output, options),
                dsd_mode,
                replaygain,
                headless,
            );
        })
}

fn output(kind: Output, _options: &PlaybackOptions) -> io::Result<Box<dyn AudioOutput>> {
    Ok(match kind {
        #[cfg(feature = "pipewire")]
        Output::PipeWire => {
            let mut output = ddb_output_pipewire::PipeWireOutput::default();
            // audio_setup has verified the opt-in for this exact sink.
            output.allow_dop = _options.dsd_mode == DsdMode::Dop && _options.device.is_some();
            Box::new(output)
        }
        #[cfg(feature = "alsa")]
        Output::Alsa => Box::new(ddb_output_alsa::AlsaOutput::default()),
        #[cfg(feature = "null-output")]
        Output::Null => Box::new(ddb_output_null::NullOutput::clocked()),
        #[allow(unreachable_patterns)]
        _ => return Err(io::Error::other("selected output was not built")),
    })
}

fn plan(
    player: &Player,
    snapshot: &Snapshot,
    id: EntryId,
    first: &Track,
    natural: bool,
) -> Vec<PlaybackSegment> {
    let mut segments = vec![PlaybackSegment {
        entry: id,
        range: first.key.range,
        pregap_frames: 0,
    }];
    if natural && first.cue.is_some() {
        if let Ok(cue) = ddb_core::reload_cue_track(first, &Default::default(), &probe) {
            segments[0].pregap_frames = cue.pregap_frames;
            if let Some(index00) = cue.index00 {
                segments[0].range.start = index00.range.start;
            }
        }
    }
    if first.cue.is_none() || first.key.range.end.is_none() {
        return segments;
    }
    let Some(next) = player.continuous_next(id) else {
        return segments;
    };
    let Some(rows) = snapshot.tabs.iter().find_map(|tab| {
        let i = tab.entries.iter().position(|entry| entry.id == next.id)?;
        tab.entries.get(i..)
    }) else {
        return segments;
    };
    for row in rows.iter().take(128) {
        let track = &row.track;
        if track.key.uri != first.key.uri || track.key.stream != first.key.stream {
            break;
        }
        let previous_end = segments.last().and_then(|segment| segment.range.end);
        let mut range = track.key.range;
        let mut pregap_frames = 0;
        if track.cue.is_some() {
            if let Ok(cue) = ddb_core::reload_cue_track(track, &Default::default(), &probe) {
                pregap_frames = cue.pregap_frames;
                if let Some(index00) = cue.index00 {
                    if previous_end == Some(index00.range.start) {
                        range.start = index00.range.start;
                    }
                }
            }
        }
        if previous_end != Some(range.start) {
            break;
        }
        segments.push(PlaybackSegment {
            entry: row.id,
            range,
            pregap_frames,
        });
    }
    segments
}

fn drive(
    player: &Player,
    stop: Arc<AtomicBool>,
    events: mpsc::Receiver<Event>,
    mut audio: Playback,
    dsd_mode: DsdMode,
    replaygain: crate::preferences::ReplayPreferences,
    headless: bool,
) {
    let mut epoch = None;
    let mut paused = false;
    let mut gain = None;
    let mut position = None;
    let mut natural_epoch = None;
    let mut divisor = 1u64;
    let mut source_format = None;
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
                audio.set_gain(head.linear_gain)?;
                gain = Some(head.linear_gain.to_bits());
                position = None;
                source_format = None;
                if let (Some(id), Some(track)) = (head.entry, &snapshot.playing) {
                    let (decoder, seekable) = open(track)?;
                    source_format = Some(decoder.format());
                    let segments = plan(
                        player,
                        &snapshot,
                        id,
                        track,
                        natural_epoch == Some(head.epoch),
                    );
                    divisor = 1;
                    #[cfg(feature = "dsd")]
                    let (decoder, segments) = if dsd_mode == DsdMode::Auto
                        && decoder.format().encoding == ddb_plugin_api::Encoding::DsdMsb
                    {
                        let rate = decoder.format().rate;
                        let pcm = ddb_dsd::PcmDecoder::for_playback(decoder)?;
                        divisor = u64::from(rate / pcm.format().rate);
                        let mut mapped = segments;
                        for segment in &mut mapped {
                            segment.range = pcm.map_range(segment.range)?;
                            segment.pregap_frames = segment.pregap_frames.div_ceil(divisor);
                        }
                        (Box::new(pcm) as Box<dyn Decoder>, mapped)
                    } else {
                        (decoder, segments)
                    };
                    let origin = track.key.range.start.div_ceil(divisor);
                    let rate = decoder.format().rate;
                    let len = track
                        .key
                        .range
                        .end
                        .map(|end| end.div_ceil(divisor).saturating_sub(origin))
                        .or_else(|| {
                            decoder
                                .total_frames()
                                .and_then(|end| end.checked_sub(origin))
                        });
                    // Configure the whole lookahead plan before it can decode a
                    // frame. Waiting for a visible CUE transition is too late.
                    audio.clear_replaygain();
                    if let Some(settings) = replaygain.for_playback(snapshot.shuffle) {
                        let mut pending: HashSet<_> = segments.iter().map(|s| s.entry).collect();
                        for row in snapshot.tabs.iter().flat_map(|tab| tab.entries.iter()) {
                            if pending.remove(&row.id) {
                                audio.set_replaygain(row.id, settings, &row.track.tags);
                            }
                            if pending.is_empty() {
                                break;
                            }
                        }
                    }
                    let restored = if seekable {
                        resume_frame(head.position_frames, head.rate_hz, rate, len)
                    } else {
                        0
                    };
                    audio.play_segments(decoder, &segments)?;
                    if restored != 0 {
                        audio.seek(origin.saturating_add(restored))?;
                    }
                    if !player.report_ready(head.epoch, rate, len, seekable) {
                        audio.stop()?;
                        return Ok(());
                    }
                    if let Some(format) = source_format {
                        player.report_source_format(head.epoch, format);
                    }
                    if restored != head.position_frames {
                        player.report_position(head.epoch, restored);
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
                    audio.seek(
                        track
                            .key
                            .range
                            .start
                            .div_ceil(divisor)
                            .saturating_add(relative),
                    )?;
                    position = None;
                } else if current.entry != head.entry && current.entry.is_some() {
                    // The sink has crossed a boundary without reopening the decoder.
                    // Keep its queued PCM only while core still chooses that same row.
                    let mut expected = head.epoch;
                    for _ in 0..128 {
                        let before = player.snapshot();
                        if before.playhead.epoch != expected {
                            audio.stop()?;
                            break;
                        }
                        if before.playhead.entry == current.entry {
                            if let Some(track) = &before.playing {
                                epoch = Some(expected);
                                player.report_ready(
                                    expected,
                                    current.rate_hz,
                                    track.key.range.end.map(|n| {
                                        n.div_ceil(divisor)
                                            - track.key.range.start.div_ceil(divisor)
                                    }),
                                    head.seekable,
                                );
                                if let Some(format) = source_format {
                                    player.report_source_format(expected, format);
                                }
                                let relative = current
                                    .absolute_frames
                                    .saturating_sub(track.key.range.start.div_ceil(divisor));
                                player.report_position(expected, relative);
                                position = Some(relative);
                                if current.ended && player.report_ended(expected) {
                                    natural_epoch = Some(player.snapshot().playhead.epoch);
                                }
                            }
                            break;
                        }
                        let planned = before
                            .playhead
                            .entry
                            .and_then(|entry| player.continuous_next(entry))
                            .map(|row| row.id);
                        if !player.report_ended(expected) {
                            audio.stop()?;
                            break;
                        }
                        let after = player.snapshot().playhead;
                        if after.entry != planned
                            || planned.is_none()
                            || after.epoch != expected.wrapping_add(1)
                        {
                            audio.stop()?;
                            natural_epoch = Some(after.epoch);
                            break;
                        }
                        expected = after.epoch;
                    }
                } else if current.ended {
                    if player.report_ended(head.epoch) {
                        natural_epoch = Some(player.snapshot().playhead.epoch);
                    }
                } else {
                    let relative = current
                        .absolute_frames
                        .saturating_sub(track.key.range.start.div_ceil(divisor));
                    if position != Some(relative) {
                        position = Some(relative);
                        player.report_position(head.epoch, relative);
                    }
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            let _ = audio.stop();
            let forced_dsd = dsd_mode != DsdMode::Auto
                && source_format
                    .is_some_and(|fmt| fmt.encoding == ddb_plugin_api::Encoding::DsdMsb);
            let reason = if forced_dsd {
                let mode = if dsd_mode == DsdMode::Native {
                    "Native DSD"
                } else {
                    "DoP"
                };
                format!("{mode} failed on the selected output: {error}. PCM fallback is disabled for this mode.")
            } else {
                error.to_string()
            };
            let reported = if forced_dsd {
                player.report_terminal_error(head.epoch, reason.clone())
            } else {
                player.report_error(head.epoch, reason.clone())
            };
            if reported && headless {
                eprintln!("deadbeef-rs: playback failed: {reason}");
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    let _ = audio.stop();
}

fn resume_frame(position: u64, old_rate: u32, new_rate: u32, length: Option<u64>) -> u64 {
    let mapped = rescale_frames(position, old_rate, new_rate);
    length.map_or(mapped, |len| mapped.min(len.saturating_sub(1)))
}

pub fn rescale_frames(position: u64, old_rate: u32, new_rate: u32) -> u64 {
    if old_rate == 0 || new_rate == 0 || old_rate == new_rate {
        position
    } else {
        u64::try_from(u128::from(position) * u128::from(new_rate) / u128::from(old_rate))
            .unwrap_or(u64::MAX)
    }
}

pub fn probe(uri: &str) -> io::Result<ddb_core::ProbedSource> {
    let (decoder, _) = open(&ddb_playlist::uri_track(uri))?;
    Ok(ddb_core::ProbedSource {
        sample_rate: decoder.format().rate,
        total_frames: decoder.total_frames(),
    })
}

fn open(track: &Track) -> io::Result<(Box<dyn Decoder>, bool)> {
    let source = crate::network::open(&track.key.uri)?;
    let seekable = source.is_seekable();
    #[cfg(feature = "dsd")]
    if seekable
        && track
            .key
            .uri
            .rsplit('.')
            .next()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("iso"))
    {
        return ddb_dsd::SacdFactory
            .open(source, track.key.stream)
            .map(|decoder| (decoder, true));
    }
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
    let decoded = ddb_decoders::PcmFactory.open(source, track.key.stream);
    #[cfg(feature = "ffmpeg-extra")]
    let decoded = decoded.or_else(|error| {
        if !seekable
            || track.cue.is_some()
            || track.key.range != ddb_plugin_api::TrackRange::default()
            || track.key.uri.starts_with("zip:")
            || track.key.uri.starts_with("http:")
            || track.key.uri.starts_with("https:")
        {
            return Err(error);
        }
        let Ok(path) = ddb_vfs::local_path(&track.key.uri) else {
            return Err(error);
        };
        ddb_decoders::ffmpeg_extra::open_local(&path, track.key.stream)
    });
    decoded.map(|decoder| (decoder, seekable))
}

#[cfg(test)]
mod playback_start_tests {
    use super::resume_frame;

    #[test]
    fn resume_maps_saved_time_to_the_new_decoder_clock() {
        assert_eq!(resume_frame(82_000, 48_000, 48_000, None), 82_000);
        assert_eq!(resume_frame(5_644_800, 2_822_400, 176_400, None), 352_800);
        assert_eq!(resume_frame(200, 100, 50, Some(90)), 89);
        assert_eq!(resume_frame(450, 0, 1, Some(0)), 0);
    }
}
