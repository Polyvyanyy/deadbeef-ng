use crate::{VisualRead, VisualWindow};
use ddb_dsp::{LiveLevels, LiveMeter, Spectrum};
use ddb_plugin_api::WireFormat;
use std::{collections::VecDeque, io};

const SCOPE_FRAMES: usize = 512;
const ENVELOPE_COLUMNS: usize = 256;

/// Select only the analyses needed by the visible panels.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LiveViews {
    pub levels: bool,
    pub spectrum: bool,
    pub oscilloscope: bool,
    pub waveform: bool,
}

impl LiveViews {
    pub fn any(self) -> bool {
        self.levels || self.spectrum || self.oscilloscope || self.waveform
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LiveSpectrum {
    pub fft_frames: usize,
    /// Linear full-scale amplitude, maximum across channels to avoid
    /// cancellation of a signal present in opposing stereo phases.
    /// Includes DC and Nyquist; bin k is k * wire_rate / fft_frames Hz.
    pub amplitudes: Vec<f32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LiveOscilloscope {
    pub first_output_frame: u64,
    /// At most 512 consecutive whole frames. No downmix, interpolation, or
    /// unmarked decimation. For stereo, pairs can also be plotted as x/y.
    pub interleaved_samples: Vec<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaveformColumn {
    pub min: f32,
    pub max: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LiveWaveform {
    pub first_output_frame: u64,
    pub frames_per_column: u32,
    /// Combined signed min/max across channels over recent 4 ms columns.
    /// This is a rolling view, not a whole-file seekbar preview.
    pub columns: Vec<WaveformColumn>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LiveVisualSnapshot {
    pub epoch: u64,
    pub format: WireFormat,
    /// First sample in the current continuous presentation, after the
    /// latest epoch or visual loss. A gap never invents measurement data.
    pub first_output_frame: u64,
    /// Exclusive end of the windows supplied to this visualization worker.
    pub through_output_frame: u64,
    pub levels: Option<LiveLevels>,
    pub spectrum: Option<LiveSpectrum>,
    pub oscilloscope: Option<LiveOscilloscope>,
    pub waveform: Option<LiveWaveform>,
}

struct RecentPcm {
    ring: Vec<f32>,
    next: usize,
    len: usize,
    channels: usize,
}

impl RecentPcm {
    fn new(frame_capacity: usize, channels: usize) -> Self {
        Self {
            ring: vec![0.0; frame_capacity * channels],
            next: 0,
            len: 0,
            channels,
        }
    }

    fn push(&mut self, samples: &[f32]) {
        let cap = self.ring.len();
        let samples = &samples[samples.len().saturating_sub(cap)..];
        let (a, b) = samples.split_at(samples.len().min(cap - self.next));
        self.ring[self.next..self.next + a.len()].copy_from_slice(a);
        self.ring[..b.len()].copy_from_slice(b);
        self.next = (self.next + samples.len()) % cap;
        self.len = (self.len + samples.len()).min(cap);
    }

    fn frames(&self) -> usize {
        self.len / self.channels
    }

    fn slice(&self, frames: usize) -> impl Iterator<Item = f32> + '_ {
        let count = frames.min(self.frames()) * self.channels;
        let start = (self.next + self.ring.len() - count) % self.ring.len();
        let a = count.min(self.ring.len() - start);
        self.ring[start..start + a]
            .iter()
            .chain(&self.ring[..count - a])
            .copied()
    }

    fn reset(&mut self) {
        self.next = 0;
        self.len = 0;
    }
}

struct Envelope {
    columns: VecDeque<WaveformColumn>,
    frames_per_column: u32,
    first: u64,
    current: Option<WaveformColumn>,
    remaining: u32,
}

impl Envelope {
    fn new(rate: u32, first: u64) -> Self {
        let frames_per_column = rate.div_ceil(250);
        Self {
            columns: VecDeque::with_capacity(ENVELOPE_COLUMNS),
            frames_per_column,
            first,
            current: None,
            remaining: frames_per_column,
        }
    }

    fn reset(&mut self, first: u64) {
        self.columns.clear();
        self.first = first;
        self.current = None;
        self.remaining = self.frames_per_column;
    }

    fn push(&mut self, channels: usize, mut samples: &[f32]) {
        while !samples.is_empty() {
            let count = samples.len().min(self.remaining as usize * channels);
            let (part, rest) = samples.split_at(count);
            samples = rest;
            let current = self.current.get_or_insert(WaveformColumn {
                min: part[0],
                max: part[0],
            });
            for &sample in part {
                current.min = current.min.min(sample);
                current.max = current.max.max(sample);
            }
            self.remaining -= (count / channels) as u32;
            if self.remaining == 0 {
                if self.columns.len() == ENVELOPE_COLUMNS {
                    self.columns.pop_front();
                    self.first += u64::from(self.frames_per_column);
                }
                self.columns.push_back(*current);
                self.current = None;
                self.remaining = self.frames_per_column;
            }
        }
    }

    fn snapshot(&self) -> Option<LiveWaveform> {
        (!self.columns.is_empty()).then(|| LiveWaveform {
            first_output_frame: self.first,
            frames_per_column: self.frames_per_column,
            columns: self.columns.iter().copied().collect(),
        })
    }
}

struct SpectrumWork {
    fft: Spectrum,
    mono: Vec<f32>,
    bins: Vec<f32>,
}

impl SpectrumWork {
    fn new(rate: u32) -> io::Result<Self> {
        let frames = (rate as usize / 25).next_power_of_two().clamp(512, 8192);
        Ok(Self {
            fft: Spectrum::new(frames)?,
            mono: vec![0.0; frames],
            bins: vec![0.0; frames / 2 + 1],
        })
    }

    fn snapshot(&mut self, pcm: &RecentPcm) -> Option<LiveSpectrum> {
        let fft_frames = self.fft.size();
        if pcm.frames() < fft_frames {
            return None;
        }
        let mut amplitudes = vec![0.0_f32; self.bins.len()];
        for lane in 0..pcm.channels {
            for (dst, sample) in self
                .mono
                .iter_mut()
                .zip(pcm.slice(fft_frames).skip(lane).step_by(pcm.channels))
            {
                *dst = sample;
            }
            self.fft.analyze(&self.mono, &mut self.bins);
            for (max, &bin) in amplitudes.iter_mut().zip(&self.bins) {
                *max = max.max(bin);
            }
        }
        Some(LiveSpectrum {
            fft_frames,
            amplitudes,
        })
    }
}

struct Analysis {
    epoch: u64,
    format: WireFormat,
    first_frame: u64,
    next_frame: u64,
    levels: Option<LiveMeter>,
    spectrum: Option<SpectrumWork>,
    pcm: Option<RecentPcm>,
    waveform: Option<Envelope>,
}

impl Analysis {
    fn new(window: VisualWindow, views: LiveViews) -> io::Result<Self> {
        let format = window.format;
        let spectrum = views
            .spectrum
            .then(|| SpectrumWork::new(format.rate))
            .transpose()?;
        let fft_frames = spectrum.as_ref().map_or(0, |s| s.fft.size());
        let pcm_frames = fft_frames.max(if views.oscilloscope { SCOPE_FRAMES } else { 0 });
        Ok(Self {
            epoch: window.epoch,
            format,
            first_frame: window.first_output_frame,
            next_frame: window.first_output_frame,
            levels: views.levels.then(|| LiveMeter::new(format)).transpose()?,
            spectrum,
            pcm: (pcm_frames != 0)
                .then(|| RecentPcm::new(pcm_frames, usize::from(format.channels))),
            waveform: views
                .waveform
                .then(|| Envelope::new(format.rate, window.first_output_frame)),
        })
    }

    fn reset(&mut self, epoch: u64, first_frame: u64) {
        self.epoch = epoch;
        self.first_frame = first_frame;
        self.next_frame = first_frame;
        if let Some(meter) = &mut self.levels {
            meter.reset();
        }
        if let Some(pcm) = &mut self.pcm {
            pcm.reset();
        }
        if let Some(wave) = &mut self.waveform {
            wave.reset(first_frame);
        }
    }
}

/// Bounded analysis state, owned by an off-RT caller/worker. Feed the player
/// service's visual windows over a best-effort channel, then publish snapshots
/// only at the view's refresh cadence. No work happens on the audio callback.
pub struct LiveVisualizer {
    views: LiveViews,
    analysis: Option<Analysis>,
}

impl LiveVisualizer {
    pub fn new(views: LiveViews) -> Self {
        Self {
            views,
            analysis: None,
        }
    }

    pub fn set_views(&mut self, views: LiveViews) {
        if self.views != views {
            self.views = views;
            self.clear();
        }
    }

    pub fn clear(&mut self) {
        self.analysis = None;
    }

    /// Send reads in presentation order. Pending/unsupported/stop messages
    /// matter too: they clear stale data as soon as the old epoch is gone.
    /// Only the complete sample prefix described by `read` is observed.
    pub fn consume(&mut self, read: VisualRead, samples: &[f32]) -> io::Result<()> {
        match read {
            VisualRead::Pcm(window) if self.views.any() => {
                let result = self.push(window, samples);
                if result.is_err() {
                    self.clear();
                }
                result
            }
            VisualRead::Pending { epoch, format } => {
                if self
                    .analysis
                    .as_ref()
                    .is_some_and(|a| a.epoch != epoch || a.format != format)
                {
                    self.clear();
                }
                Ok(())
            }
            _ => {
                self.clear();
                Ok(())
            }
        }
    }

    fn push(&mut self, window: VisualWindow, samples: &[f32]) -> io::Result<()> {
        let VisualWindow {
            epoch,
            format,
            first_output_frame,
            frames,
        } = window;
        let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid live PCM window");
        if format.is_passthrough()
            || !(8_000..=768_000).contains(&format.rate)
            || !(1..=32).contains(&format.channels)
            || frames == 0
        {
            return Err(invalid());
        }
        let channels = usize::from(format.channels);
        let count = frames.checked_mul(channels).ok_or_else(invalid)?;
        let next = first_output_frame
            .checked_add(frames as u64)
            .ok_or_else(invalid)?;
        let samples = samples.get(..count).ok_or_else(invalid)?;
        if samples.iter().any(|s| !s.is_finite()) {
            return Err(invalid());
        }
        if self.analysis.as_ref().is_none_or(|a| a.format != format) {
            self.analysis = Some(Analysis::new(window, self.views)?);
        }
        let Some(analysis) = &mut self.analysis else {
            return Ok(());
        };
        if analysis.epoch != epoch || analysis.next_frame != first_output_frame {
            analysis.reset(epoch, first_output_frame);
        }
        if let Some(meter) = &mut analysis.levels {
            meter.push(samples)?;
        }
        if let Some(pcm) = &mut analysis.pcm {
            pcm.push(samples);
        }
        if let Some(waveform) = &mut analysis.waveform {
            waveform.push(channels, samples);
        }
        analysis.next_frame = next;
        Ok(())
    }

    /// Return a new bounded snapshot; invoke only when a visual view needs to
    /// refresh. R128 and FFT evaluation may be expensive and belong off GTK.
    pub fn snapshot(&mut self) -> Option<LiveVisualSnapshot> {
        let a = self.analysis.as_mut()?;
        let spectrum = a
            .spectrum
            .as_mut()
            .zip(a.pcm.as_ref())
            .and_then(|(s, p)| s.snapshot(p));
        let oscilloscope = a.pcm.as_ref().filter(|_| self.views.oscilloscope).map(|p| {
            let frames = p.frames().min(SCOPE_FRAMES);
            LiveOscilloscope {
                first_output_frame: a.next_frame - frames as u64,
                interleaved_samples: p.slice(frames).collect(),
            }
        });
        Some(LiveVisualSnapshot {
            epoch: a.epoch,
            format: a.format,
            first_output_frame: a.first_frame,
            through_output_frame: a.next_frame,
            levels: a.levels.as_mut().map(LiveMeter::snapshot),
            spectrum,
            oscilloscope,
            waveform: a.waveform.as_ref().and_then(Envelope::snapshot),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_plugin_api::WireEncoding;
    use std::f32::consts::TAU;

    fn stereo() -> WireFormat {
        WireFormat {
            rate: 48_000,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::S16Le,
        }
    }

    #[test]
    fn real_pcm_windows_drive_all_panels_without_mono_cancellation() {
        let format = stereo();
        let mut analyzer = LiveVisualizer::new(LiveViews {
            levels: true,
            spectrum: true,
            oscilloscope: true,
            waveform: true,
        });
        let count = 50_000_usize;
        let samples: Vec<_> = (0..count)
            .flat_map(|i| {
                let point = 0.5 * (TAU * (i % 32) as f32 / 32.0).sin();
                [point, -point]
            })
            .collect();
        for (i, part) in samples.chunks(362).enumerate() {
            analyzer
                .consume(
                    VisualRead::Pcm(VisualWindow {
                        epoch: 17,
                        format,
                        frames: part.len() / 2,
                        first_output_frame: 77 + i as u64 * 181,
                    }),
                    part,
                )
                .unwrap();
        }
        let snapshot = analyzer.snapshot().unwrap();
        assert_eq!(
            (
                snapshot.epoch,
                snapshot.first_output_frame,
                snapshot.through_output_frame
            ),
            (17, 77, 50_077)
        );
        let spectrum = snapshot.spectrum.unwrap();
        let max = spectrum
            .amplitudes
            .iter()
            .copied()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap();
        assert_eq!((max.0, spectrum.fft_frames), (64, 2048)); // 48 kHz * 64 / 2048 = 1500 Hz
        assert!((max.1 - 0.5).abs() < 1e-4);
        let scope = snapshot.oscilloscope.unwrap();
        assert_eq!(scope.first_output_frame, 50_077 - 512);
        assert_eq!(scope.interleaved_samples, samples[(count - 512) * 2..]);
        let envelope = snapshot.waveform.unwrap();
        assert_eq!(envelope.frames_per_column, 192);
        assert_eq!(envelope.columns.len(), 256);
        assert_eq!(envelope.first_output_frame, 77 + 4 * 192);
        assert!(envelope.columns.iter().all(|p| *p
            == WaveformColumn {
                min: -0.5,
                max: 0.5
            }));
        let levels = snapshot.levels.unwrap();
        assert_eq!(levels.measured_frames, count as u64);
        assert_eq!(levels.channels()[0].sample_peak, 0.5);
        assert!(levels.momentary_lufs.is_some());
        assert_eq!(levels.short_term_lufs, None);
    }

    #[test]
    fn missed_windows_reset_history_and_new_epoch_clears_before_first_frame() {
        let format = stereo();
        let mut analyzer = LiveVisualizer::new(LiveViews {
            levels: true,
            spectrum: true,
            oscilloscope: true,
            waveform: true,
        });
        let push = |v: &mut LiveVisualizer, first_output_frame, frames, value| {
            v.consume(
                VisualRead::Pcm(VisualWindow {
                    format,
                    epoch: 1,
                    first_output_frame,
                    frames,
                }),
                &vec![value; frames * 2],
            )
            .unwrap();
        };
        push(&mut analyzer, 0, 24_000, 0.25);
        assert!(analyzer.snapshot().unwrap().spectrum.is_some());
        push(&mut analyzer, 24_001, 2, -0.5);
        let after = analyzer.snapshot().unwrap();
        assert_eq!(after.first_output_frame, 24_001);
        assert_eq!(after.through_output_frame, 24_003);
        assert_eq!(after.spectrum, None);
        assert_eq!(after.waveform, None);
        let levels = after.levels.unwrap();
        assert_eq!(levels.measured_frames, 2);
        assert_eq!(levels.momentary_lufs, None);
        assert_eq!(after.oscilloscope.unwrap().interleaved_samples, [-0.5; 4]);

        analyzer
            .consume(VisualRead::Pending { epoch: 2, format }, &[])
            .unwrap();
        assert!(analyzer.snapshot().is_none());
        push(&mut analyzer, 0, 2, 0.2);
        analyzer
            .consume(
                VisualRead::Unsupported {
                    epoch: 2,
                    format: WireFormat {
                        encoding: WireEncoding::DopS32Le,
                        ..format
                    },
                },
                &[],
            )
            .unwrap();
        assert!(analyzer.snapshot().is_none());
        push(&mut analyzer, 4, 2, 0.2);
        analyzer.set_views(LiveViews::default());
        assert!(analyzer.snapshot().is_none());
        push(&mut analyzer, 6, 2, 0.3);
        assert!(analyzer.snapshot().is_none());
    }
}
