//! Copy bounded transport windows to an off-thread analyzer. GTK only reads the newest snapshot.

use ddb_audio::{LiveViews, LiveVisualSnapshot, LiveVisualizer, Playback, VisualRead};
use ddb_gtk4::files::{
    LiveChannelLevel, LiveLevels, LiveOscilloscope, LiveSpectrum, LiveVisualControl,
    LiveVisualData, LiveVisualState, LiveVisualViews, LiveWaveform, LiveWaveformColumn,
};
use ddb_plugin_api::WireFormat;
use std::{
    io,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const BLOCKS: usize = 12;
const SAMPLES: usize = 32 * 1024;
const INTERVAL: Duration = Duration::from_millis(35);

struct Published {
    request: u64,
    sequence: u64,
    state: Arc<LiveVisualState>,
}

#[derive(Default)]
pub struct Lens {
    request: AtomicU64,
    sequence: AtomicU64,
    latest: Mutex<Option<Published>>,
}

fn view_bits(views: LiveVisualViews) -> u64 {
    u64::from(views.levels)
        | (u64::from(views.spectrum) << 1)
        | (u64::from(views.oscilloscope) << 2)
        | (u64::from(views.waveform) << 3)
}

fn audio_views(request: u64) -> LiveViews {
    LiveViews {
        levels: request & 1 != 0,
        spectrum: request & 2 != 0,
        oscilloscope: request & 4 != 0,
        waveform: request & 8 != 0,
    }
}

impl LiveVisualControl for Lens {
    fn set_views(&self, views: LiveVisualViews) {
        let flags = view_bits(views);
        let mut old = self.request.load(Ordering::Acquire);
        while old & 15 != flags {
            let next = (old & !15).wrapping_add(16) | flags;
            match self
                .request
                .compare_exchange_weak(old, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break,
                Err(new) => old = new,
            }
        }
    }

    fn latest(&self) -> Option<Arc<LiveVisualState>> {
        let request = self.request.load(Ordering::Acquire);
        if request & 15 == 0 {
            return None;
        }
        let latest = self.latest.try_lock().ok()?;
        let sequence = self.sequence.load(Ordering::Acquire);
        Some(
            latest
                .as_ref()
                .filter(|entry| entry.request == request && entry.sequence == sequence)
                .map_or_else(
                    || Arc::new(LiveVisualState::Idle),
                    |entry| entry.state.clone(),
                ),
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Presentation {
    Idle,
    Pcm(u64, WireFormat),
    Raw(u64, WireFormat),
}

impl From<VisualRead> for Presentation {
    fn from(read: VisualRead) -> Self {
        match read {
            VisualRead::Pcm(window) => Self::Pcm(window.epoch, window.format),
            VisualRead::Pending { epoch, format } => Self::Pcm(epoch, format),
            VisualRead::Unsupported { epoch, format } => Self::Raw(epoch, format),
            VisualRead::Disabled | VisualRead::NoStream => Self::Idle,
        }
    }
}

struct Packet {
    request: u64,
    sequence: u64,
    read: VisualRead,
    buffer: Option<Vec<f32>>,
}

pub struct Feed {
    lens: Arc<Lens>,
    sender: SyncSender<Packet>,
    spares: Receiver<Vec<f32>>,
    parked: Option<Vec<f32>>,
    last_request: u64,
    tap_enabled: bool,
    last_presentation: Presentation,
    last_sent: Option<(u64, u64)>,
}

impl Feed {
    /// Called from the non-RT playback controller. All copying and queueing
    /// here are bounded and nonblocking, including if analysis falls behind.
    pub fn pulse(&mut self, audio: &mut Playback, playing: bool) {
        let request = self.lens.request.load(Ordering::Acquire);
        let enabled = request & 15 != 0 && playing;
        let toggled = self.tap_enabled != enabled;
        let changed = self.last_request != request;
        self.last_request = request;
        if toggled {
            self.tap_enabled = enabled;
            audio.set_visualization_enabled(enabled);
        }
        if !enabled && !toggled && !changed {
            return;
        }
        for _ in 0..BLOCKS {
            let mut buffer = self.parked.take().or_else(|| self.spares.try_recv().ok());
            let read = if enabled {
                audio.read_visual(buffer.as_deref_mut().unwrap_or(&mut []))
            } else {
                VisualRead::NoStream
            };
            let presentation = Presentation::from(read);
            let mut sequence = self.lens.sequence.load(Ordering::Relaxed);
            if presentation != self.last_presentation {
                self.last_presentation = presentation;
                sequence = self
                    .lens
                    .sequence
                    .fetch_add(1, Ordering::AcqRel)
                    .wrapping_add(1);
            }
            let pcm = matches!(read, VisualRead::Pcm(_));
            if !pcm {
                self.parked = buffer.take();
                if self.last_sent == Some((request, sequence)) {
                    break;
                }
            }
            let packet = Packet {
                request,
                sequence,
                read,
                buffer,
            };
            match self.sender.try_send(packet) {
                Ok(()) => {
                    self.last_sent = Some((request, sequence));
                    if !pcm {
                        break;
                    }
                }
                Err(TrySendError::Full(packet) | TrySendError::Disconnected(packet)) => {
                    if packet.buffer.is_some() {
                        self.parked = packet.buffer;
                    }
                    break;
                }
            }
        }
    }
}

pub fn attach(stop: Arc<AtomicBool>) -> io::Result<(Arc<Lens>, Feed, JoinHandle<()>)> {
    let lens = Arc::new(Lens::default());
    let (sender, receiver) = mpsc::sync_channel::<Packet>(BLOCKS);
    let (free, spares) = mpsc::sync_channel(BLOCKS);
    for _ in 0..BLOCKS {
        let _ = free.try_send(vec![0.0; SAMPLES]);
    }
    let consumer = lens.clone();
    let worker = thread::Builder::new()
        .name("visual-analysis".into())
        .spawn(move || {
            let mut analysis = LiveVisualizer::new(LiveViews::default());
            let mut last_published = None;
            let mut last_refresh = Instant::now();
            while !stop.load(Ordering::Acquire) {
                let mut packet = match receiver.recv_timeout(INTERVAL) {
                    Ok(packet) => packet,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
                if consumer.request.load(Ordering::Acquire) != packet.request
                    || consumer.sequence.load(Ordering::Acquire) != packet.sequence
                {
                    if let Some(buffer) = packet.buffer.take() {
                        let _ = free.try_send(buffer);
                    }
                    continue;
                }
                let stamp = (packet.request, packet.sequence);
                let transitioned = last_published != Some(stamp);
                if transitioned {
                    analysis.set_views(audio_views(packet.request));
                    analysis.clear();
                }
                let had_analysis = analysis
                    .consume(packet.read, packet.buffer.as_deref().unwrap_or(&[]))
                    .is_ok();
                if let Some(buffer) = packet.buffer.take() {
                    let _ = free.try_send(buffer);
                }
                if !transitioned && last_refresh.elapsed() < INTERVAL {
                    continue;
                }
                let state = match Presentation::from(packet.read) {
                    Presentation::Idle => LiveVisualState::Idle,
                    Presentation::Raw(epoch, format) => {
                        LiveVisualState::RawUnsupported { epoch, format }
                    }
                    Presentation::Pcm(epoch, format) => {
                        if had_analysis {
                            analysis.snapshot().map(data).map_or(
                                LiveVisualState::Pending { epoch, format },
                                LiveVisualState::Data,
                            )
                        } else {
                            LiveVisualState::Pending { epoch, format }
                        }
                    }
                };
                if let Ok(mut current) = consumer.latest.lock() {
                    *current = Some(Published {
                        request: packet.request,
                        sequence: packet.sequence,
                        state: Arc::new(state),
                    });
                }
                last_published = Some(stamp);
                last_refresh = Instant::now();
            }
        })?;
    let feed = Feed {
        lens: lens.clone(),
        sender,
        spares,
        parked: None,
        last_request: 0,
        tap_enabled: false,
        last_presentation: Presentation::Idle,
        last_sent: None,
    };
    Ok((lens, feed, worker))
}

fn data(snapshot: LiveVisualSnapshot) -> LiveVisualData {
    LiveVisualData {
        epoch: snapshot.epoch,
        format: snapshot.format,
        first_output_frame: snapshot.first_output_frame,
        through_output_frame: snapshot.through_output_frame,
        levels: snapshot.levels.map(|levels| LiveLevels {
            measured_frames: levels.measured_frames,
            channels: levels
                .channels()
                .iter()
                .map(|channel| LiveChannelLevel {
                    sample_peak: channel.sample_peak,
                    vu: channel.vu,
                })
                .collect(),
            momentary_lufs: levels.momentary_lufs,
            short_term_lufs: levels.short_term_lufs,
        }),
        spectrum: snapshot.spectrum.map(|spectrum| LiveSpectrum {
            fft_frames: spectrum.fft_frames,
            amplitudes: spectrum.amplitudes.into(),
        }),
        oscilloscope: snapshot.oscilloscope.map(|scope| LiveOscilloscope {
            first_output_frame: scope.first_output_frame,
            interleaved_samples: scope.interleaved_samples.into(),
        }),
        waveform: snapshot.waveform.map(|wave| LiveWaveform {
            first_output_frame: wave.first_output_frame,
            frames_per_column: wave.frames_per_column,
            columns: wave
                .columns
                .into_iter()
                .map(|column| LiveWaveformColumn {
                    min: column.min,
                    max: column.max,
                })
                .collect(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_visible_views_or_output_epoch_invalidates_old_views_immediately() {
        let lens = Lens::default();
        let views = LiveVisualViews {
            spectrum: true,
            ..Default::default()
        };
        lens.set_views(views);
        let request = lens.request.load(Ordering::Acquire);
        *lens.latest.lock().unwrap() = Some(Published {
            request,
            sequence: 0,
            state: Arc::new(LiveVisualState::Idle),
        });
        assert!(lens.latest().is_some());
        lens.set_views(views);
        assert!(lens.latest().is_some());
        lens.sequence.fetch_add(1, Ordering::AcqRel);
        assert!(matches!(
            lens.latest().as_deref(),
            Some(LiveVisualState::Idle)
        ));
        lens.set_views(LiveVisualViews::default());
        assert!(lens.latest().is_none());
    }
}
