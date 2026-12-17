//! A streaming PCM rack owned by a decoder/producer or offline renderer.
//! The realtime output callback only reads the already formatted FIFO.
use crate::{EqPreset, PcmDspChain, PcmStageKind, PcmStageSpec};
use ddb_dsp::{
    Bs2bCrossfeed, ChannelMatrix, FirConvolver, ParametricEq, PeakLimiter, PitchTempo,
    SincResampler, SuperEq,
};
use ddb_plugin_api::{Dsp, Encoding, Format, PcmRackDither};
use std::io;

enum Processor {
    Eq {
        filter: SuperEq,
        delay: usize,
        skip: usize,
    },
    Peq(ParametricEq),
    Bs2b(Bs2bCrossfeed),
    Fir {
        filter: FirConvolver,
        wet: f32,
    },
    Limiter(PeakLimiter),
    Matrix {
        filter: ChannelMatrix,
        input: usize,
        output: usize,
    },
    Tempo(PitchTempo),
    Resample(SincResampler),
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

impl Processor {
    fn process(
        &mut self,
        samples: &mut Vec<f32>,
        scratch: &mut Vec<f32>,
        channels: usize,
    ) -> io::Result<()> {
        match self {
            Self::Eq { filter, skip, .. } => {
                filter.process(samples);
                let count = (*skip * channels).min(samples.len());
                *skip -= count / channels;
                samples.drain(..count);
            }
            Self::Peq(filter) => filter.process(samples),
            Self::Bs2b(filter) => filter.process(samples),
            Self::Fir { filter, wet } => {
                scratch.clear();
                scratch.extend_from_slice(samples);
                filter.process(samples);
                for (out, dry) in samples.iter_mut().zip(scratch.iter().copied()) {
                    *out = dry * (1.0 - *wet) + *out * *wet;
                }
            }
            Self::Limiter(filter) => {
                scratch.clear();
                filter.push(samples, scratch);
                std::mem::swap(samples, scratch);
            }
            Self::Matrix {
                filter,
                input,
                output,
            } => {
                scratch.resize(samples.len() / *input * *output, 0.0);
                filter.process(samples, scratch);
                std::mem::swap(samples, scratch);
            }
            Self::Tempo(filter) => {
                scratch.clear();
                filter.push(samples, scratch)?;
                std::mem::swap(samples, scratch);
            }
            Self::Resample(filter) => {
                scratch.clear();
                filter.push(samples, scratch)?;
                std::mem::swap(samples, scratch);
            }
        }
        Ok(())
    }

    fn finish(&mut self, out: &mut Vec<f32>, channels: usize) -> io::Result<()> {
        match self {
            Self::Eq {
                filter,
                delay,
                skip,
            } => {
                out.resize(*delay * channels, 0.0);
                filter.process(out);
                out.drain(..*skip * channels);
            }
            Self::Limiter(filter) => filter.finish(out),
            Self::Tempo(filter) => filter.finish(out)?,
            Self::Resample(filter) => filter.finish(out)?,
            _ => {}
        }
        Ok(())
    }
}

/// Fresh off-RT processor state prepared against one exact decoder format.
/// Dither is reported separately and must be applied once, at integer packing.
/// Crossfade is a transport operation and does not alter standalone exports.
pub struct PreparedPcmRack {
    processors: Vec<(Processor, usize, PcmStageSpec)>,
    input: Format,
    output: Format,
    samples: Vec<f32>,
    scratch: Vec<f32>,
    dither: Option<PcmRackDither>,
    finished: bool,
}

impl PreparedPcmRack {
    pub(crate) fn validate(chain: &PcmDspChain) -> io::Result<()> {
        Self::geometry(
            chain,
            Format {
                rate: 48_000,
                channels: 2,
                channel_mask: 3,
                encoding: Encoding::F32,
            },
        )?;
        Ok(())
    }

    fn check_stage(stage: &PcmStageSpec) -> io::Result<()> {
        match stage {
            PcmStageSpec::Limiter {
                threshold_dbfs,
                release_ms,
            } if !(-60.0..=0.0).contains(threshold_dbfs)
                || !(1.0..=5_000.0).contains(release_ms) =>
            {
                Err(invalid("invalid peak limiter threshold or release"))
            }
            PcmStageSpec::ChannelMatrix {
                input_channels,
                output_channels,
                coefficients,
            } if !(1..=32).contains(input_channels)
                || !(1..=32).contains(output_channels)
                || coefficients.len()
                    != usize::from(*input_channels) * usize::from(*output_channels)
                || coefficients
                    .iter()
                    .any(|gain| !gain.is_finite() || gain.abs() > 16.0) =>
            {
                Err(invalid("invalid channel matrix"))
            }
            PcmStageSpec::Tempo {
                tempo_percent,
                pitch_semitones,
                rate_percent,
            } if !(50.0..=200.0).contains(tempo_percent)
                || !(-12.0..=12.0).contains(pitch_semitones)
                || !(50.0..=200.0).contains(rate_percent) =>
            {
                Err(invalid("invalid tempo, pitch or rate"))
            }
            PcmStageSpec::FirMix { wet, .. } if !(0.0..=1.0).contains(wet) => {
                Err(invalid("FIR wet mix must be 0 to 1"))
            }
            PcmStageSpec::Resampler { rate_hz } if !(8_000..=768_000).contains(rate_hz) => {
                Err(invalid("invalid rack resampler rate"))
            }
            PcmStageSpec::Crossfade { duration_ms, .. } if *duration_ms > 10_000 => {
                Err(invalid("crossfade cannot exceed ten seconds"))
            }
            PcmStageSpec::Bs2bCustom { cutoff_hz, feed_db } => {
                Bs2bCrossfeed::with_parameters(*cutoff_hz, *feed_db).map(|_| ())
            }
            _ => Ok(()),
        }
    }

    fn output_for(stage: &PcmStageSpec, mut format: Format) -> Format {
        if let PcmStageSpec::ChannelMatrix {
            input_channels,
            output_channels,
            ..
        } = stage
        {
            if *input_channels == format.channels && *output_channels != format.channels {
                format.channels = *output_channels;
                format.channel_mask = match *output_channels {
                    1 => 4,
                    2 => 3,
                    _ => 0,
                };
            }
        }
        if let PcmStageSpec::Resampler { rate_hz } = stage {
            format.rate = *rate_hz;
        }
        format
    }

    /// Determine channel remap and explicit resampling without constructing DSP.
    pub fn geometry(chain: &PcmDspChain, mut format: Format) -> io::Result<Format> {
        for stage in chain.stages() {
            Self::check_stage(stage)?;
            if format.encoding != Encoding::DsdMsb {
                format = Self::output_for(stage, format);
            }
        }
        Ok(format)
    }

    pub fn prepare(
        chain: &PcmDspChain,
        source: Format,
        graphic_eq: Option<EqPreset>,
    ) -> io::Result<Self> {
        source.validate()?;
        if source.encoding == Encoding::DsdMsb || source.channels > 32 {
            return Err(invalid(
                "rack requires ordinary PCM with at most 32 channels",
            ));
        }
        let mut format = Format {
            encoding: Encoding::F32,
            ..source
        };
        let mut processors = Vec::new();
        let mut dither = None;
        for stage in chain.stages() {
            Self::check_stage(stage)?;
            let channels = usize::from(format.channels);
            let effect = match stage {
                PcmStageSpec::GraphicEq => {
                    let mut filter = SuperEq::new(graphic_eq.unwrap_or_default());
                    filter.keep_latency(true);
                    filter.prepare(format)?;
                    let delay = filter.latency_frames();
                    Some(Processor::Eq {
                        filter,
                        delay,
                        skip: delay,
                    })
                }
                PcmStageSpec::ParametricEq(preset) if !preset.is_bypass() => {
                    let mut filter = ParametricEq::new(preset.clone())?;
                    filter.prepare(format)?;
                    Some(Processor::Peq(filter))
                }
                PcmStageSpec::Bs2b(preset) if Bs2bCrossfeed::supports(format) => {
                    let mut filter = Bs2bCrossfeed::new(*preset);
                    filter.prepare(format)?;
                    Some(Processor::Bs2b(filter))
                }
                PcmStageSpec::Bs2bCustom { cutoff_hz, feed_db }
                    if Bs2bCrossfeed::supports(format) =>
                {
                    let mut filter = Bs2bCrossfeed::with_parameters(*cutoff_hz, *feed_db)?;
                    filter.prepare(format)?;
                    Some(Processor::Bs2b(filter))
                }
                PcmStageSpec::Fir(impulse) | PcmStageSpec::FirMix { impulse, .. }
                    if format.channels <= 2
                        && (impulse.channels() == 1 || impulse.channels() == format.channels) =>
                {
                    let wet = match stage {
                        PcmStageSpec::FirMix { wet, .. } => *wet,
                        _ => 1.0,
                    };
                    let mut filter = FirConvolver::new(impulse.at_rate(format.rate)?);
                    filter.prepare(format)?;
                    Some(Processor::Fir { filter, wet })
                }
                PcmStageSpec::Limiter {
                    threshold_dbfs,
                    release_ms,
                } => Some(Processor::Limiter(PeakLimiter::new(
                    format.rate,
                    format.channels,
                    *threshold_dbfs,
                    *release_ms,
                )?)),
                PcmStageSpec::ChannelMatrix {
                    input_channels,
                    output_channels,
                    coefficients,
                } if *input_channels == format.channels => Some(Processor::Matrix {
                    filter: ChannelMatrix::new(
                        channels,
                        usize::from(*output_channels),
                        coefficients.clone(),
                    )?,
                    input: channels,
                    output: usize::from(*output_channels),
                }),
                PcmStageSpec::Tempo {
                    tempo_percent,
                    pitch_semitones,
                    rate_percent,
                } => {
                    let rate = f64::from(*rate_percent) / 100.0;
                    let speed = f64::from(*tempo_percent) / 100.0 * rate;
                    let semitones = f64::from(*pitch_semitones) + 12.0 * rate.log2();
                    if speed == 1.0 && semitones == 0.0 {
                        None
                    } else {
                        Some(Processor::Tempo(PitchTempo::with_combined_controls(
                            format.rate,
                            channels,
                            speed,
                            semitones,
                        )?))
                    }
                }
                PcmStageSpec::Resampler { rate_hz } if *rate_hz != format.rate => Some(
                    Processor::Resample(SincResampler::new(format.rate, *rate_hz, channels)?),
                ),
                PcmStageSpec::Dither(mode) => {
                    dither = Some(*mode);
                    None
                }
                _ => None,
            };
            if let Some(effect) = effect {
                processors.push((effect, channels, stage.clone()));
            }
            format = Self::output_for(stage, format);
        }
        Ok(Self {
            processors,
            input: source,
            output: format,
            samples: Vec::new(),
            scratch: Vec::new(),
            dither,
            finished: false,
        })
    }

    pub fn output_format(&self) -> Format {
        self.output
    }

    pub fn dither(&self) -> Option<PcmRackDither> {
        self.dither
    }

    /// Move unchanged processing history into the newly prepared rack.
    /// A buffered processor in the changed suffix would discard real frames,
    /// so reject that live edit without mutating either rack.
    pub(crate) fn inherit_live_prefix(&mut self, current: &mut Self) -> bool {
        let prefix = current
            .processors
            .iter()
            .zip(&self.processors)
            .take_while(|((_, old_channels, old), (_, new_channels, new))| {
                old_channels == new_channels && old == new
            })
            .count();
        if current.processors[prefix..]
            .iter()
            .any(|(processor, _, _)| {
                matches!(
                    processor,
                    Processor::Eq { .. }
                        | Processor::Limiter(_)
                        | Processor::Tempo(_)
                        | Processor::Resample(_)
                )
            })
        {
            return false;
        }
        for (old, new) in current.processors[..prefix]
            .iter_mut()
            .zip(&mut self.processors[..prefix])
        {
            std::mem::swap(&mut old.0, &mut new.0);
        }
        true
    }

    pub(crate) fn active_stages(&self) -> impl Iterator<Item = PcmStageKind> + '_ {
        self.processors.iter().map(|(stage, _, _)| match stage {
            Processor::Eq { .. } => PcmStageKind::GraphicEq,
            Processor::Peq(_) => PcmStageKind::ParametricEq,
            Processor::Bs2b(_) => PcmStageKind::Bs2b,
            Processor::Fir { .. } => PcmStageKind::Fir,
            Processor::Limiter(_) => PcmStageKind::Limiter,
            Processor::Matrix { .. } => PcmStageKind::ChannelMatrix,
            Processor::Tempo(_) => PcmStageKind::Tempo,
            Processor::Resample(_) => PcmStageKind::Resampler,
        })
    }

    pub(crate) fn has_stage(&self, kind: PcmStageKind) -> bool {
        self.active_stages().any(|active| active == kind)
    }

    pub(crate) fn has_graphic_eq(&self) -> bool {
        self.has_stage(PcmStageKind::GraphicEq)
    }

    pub(crate) fn set_graphic_eq(&mut self, preset: EqPreset) -> io::Result<()> {
        for (stage, _, _) in &mut self.processors {
            if let Processor::Eq { filter, .. } = stage {
                return filter.set_preset(preset);
            }
        }
        Ok(())
    }

    pub fn push(&mut self, samples: &[f32], output: &mut Vec<f32>) -> io::Result<()> {
        if self.finished || samples.len() % usize::from(self.input.channels) != 0 {
            return Err(invalid("invalid rack block or already finished"));
        }
        self.samples.clear();
        self.samples.extend_from_slice(samples);
        for (stage, channels, _) in &mut self.processors {
            stage.process(&mut self.samples, &mut self.scratch, *channels)?;
        }
        output.extend_from_slice(&self.samples);
        Ok(())
    }

    pub fn finish(&mut self, output: &mut Vec<f32>) -> io::Result<()> {
        if self.finished {
            return Ok(());
        }
        for index in 0..self.processors.len() {
            self.samples.clear();
            let (stage, channels, _) = &mut self.processors[index];
            stage.finish(&mut self.samples, *channels)?;
            for (stage, channels, _) in &mut self.processors[index + 1..] {
                stage.process(&mut self.samples, &mut self.scratch, *channels)?;
            }
            output.extend_from_slice(&self.samples);
        }
        self.finished = true;
        Ok(())
    }
}
