use crate::db_to_linear;
use ddb_plugin_api::{Dsp, Encoding, Format};
use std::{f64::consts::TAU, fmt, io};

pub const MAX_PEQ_BANDS: usize = 32;
const MAX_TEXT_BYTES: usize = 64 * 1024;
const MAX_LINE_BYTES: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeqKind {
    Peaking,
    LowShelf,
    HighShelf,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PeqBand {
    pub kind: PeqKind,
    pub enabled: bool,
    pub frequency_hz: f64,
    pub gain_db: f64,
    /// Q, including for centered `LSC` and `HSC` shelves.
    pub q: f64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PeqPreset {
    pub preamp_db: f64,
    pub bands: Vec<PeqBand>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeqParseError {
    /// One-based line number. Zero means the whole profile.
    pub line: usize,
    pub reason: &'static str,
}

impl fmt::Display for PeqParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line == 0 {
            f.write_str(self.reason)
        } else {
            write!(f, "line {}: {}", self.line, self.reason)
        }
    }
}

impl std::error::Error for PeqParseError {}

const PREAMP_RANGE: std::ops::RangeInclusive<f64> = -60.0..=24.0;
const BAND_GAIN_RANGE: std::ops::RangeInclusive<f64> = -36.0..=36.0;
const FREQUENCY_RANGE: std::ops::RangeInclusive<f64> = 1.0..=384_000.0;
const Q_RANGE: std::ops::RangeInclusive<f64> = 0.01..=100.0;

fn invalid(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason.into())
}

impl PeqBand {
    fn validate(self) -> Result<(), &'static str> {
        if !FREQUENCY_RANGE.contains(&self.frequency_hz) {
            return Err("frequency must be between 1 and 384000 Hz");
        }
        if !BAND_GAIN_RANGE.contains(&self.gain_db) {
            return Err("filter gain must be between -36 and 36 dB");
        }
        if !Q_RANGE.contains(&self.q) {
            return Err("filter Q must be between 0.01 and 100");
        }
        Ok(())
    }
}

impl PeqPreset {
    pub fn validate(&self) -> io::Result<()> {
        if !PREAMP_RANGE.contains(&self.preamp_db) {
            return Err(invalid("preamp must be between -60 and 24 dB"));
        }
        if self.bands.len() > MAX_PEQ_BANDS {
            return Err(invalid("too many parametric filters"));
        }
        for band in &self.bands {
            band.validate().map_err(invalid)?;
        }
        Ok(())
    }

    pub fn is_bypass(&self) -> bool {
        self.preamp_db == 0.0
            && self
                .bands
                .iter()
                .all(|band| !band.enabled || band.gain_db == 0.0)
    }

    /// Parse the AutoEq/Equalizer APO parametric text subset: one optional
    /// `Preamp` and up to 32 `PK`, `LSC`, or `HSC` filters. Non-centered
    /// shelves, other filter types, and APO commands are not silently ignored.
    pub fn parse_apo(input: &str) -> Result<Self, PeqParseError> {
        if input.len() > MAX_TEXT_BYTES {
            return Err(PeqParseError {
                line: 0,
                reason: "profile exceeds 64 KiB",
            });
        }
        let mut preset = Self::default();
        let mut preamp_seen = false;
        let mut numbered = Vec::with_capacity(MAX_PEQ_BANDS);
        for (index, full_line) in input.trim_start_matches('\u{feff}').lines().enumerate() {
            let bad = |reason| PeqParseError {
                line: index + 1,
                reason,
            };
            if full_line.len() > MAX_LINE_BYTES {
                return Err(bad("line exceeds 1024 bytes"));
            }
            let line = full_line
                .split_once('#')
                .map_or(full_line, |(before, _)| before)
                .trim();
            if line.is_empty() {
                continue;
            }
            let (command, parameters) = line.split_once(':').ok_or_else(|| bad("expected ':'"))?;
            let mut command = command.split_ascii_whitespace();
            let mut tokens = parameters.split_ascii_whitespace();
            match command.next() {
                Some("Preamp") => {
                    if command.next().is_some() || preamp_seen {
                        return Err(bad("expected one 'Preamp:' setting"));
                    }
                    let gain =
                        parse_finite(tokens.next()).ok_or_else(|| bad("invalid preamp gain"))?;
                    if tokens.next() != Some("dB") || tokens.next().is_some() {
                        return Err(bad("expected a preamp gain in dB"));
                    }
                    if !PREAMP_RANGE.contains(&gain) {
                        return Err(bad("preamp must be between -60 and 24 dB"));
                    }
                    preset.preamp_db = gain;
                    preamp_seen = true;
                }
                Some("Filter") => {
                    if preset.bands.len() == MAX_PEQ_BANDS {
                        return Err(bad("too many parametric filters"));
                    }
                    if let Some(number) = command.next() {
                        let number = number
                            .parse::<u16>()
                            .ok()
                            .filter(|&n| n != 0)
                            .ok_or_else(|| bad("invalid filter number"))?;
                        if command.next().is_some() || numbered.contains(&number) {
                            return Err(bad("duplicate or malformed filter number"));
                        }
                        numbered.push(number);
                    }
                    let enabled = match tokens.next() {
                        Some("ON") => true,
                        Some("OFF") => false,
                        _ => return Err(bad("expected ON or OFF")),
                    };
                    let kind = match tokens.next() {
                        Some("PK") => PeqKind::Peaking,
                        Some("LSC") => PeqKind::LowShelf,
                        Some("HSC") => PeqKind::HighShelf,
                        _ => return Err(bad("unsupported filter type; use PK, LSC, or HSC")),
                    };
                    if tokens.next() != Some("Fc") {
                        return Err(bad("expected Fc"));
                    }
                    let frequency_hz =
                        parse_finite(tokens.next()).ok_or_else(|| bad("invalid Fc"))?;
                    if tokens.next() != Some("Hz") || tokens.next() != Some("Gain") {
                        return Err(bad("expected 'Fc … Hz Gain …'"));
                    }
                    let gain_db = parse_finite(tokens.next()).ok_or_else(|| bad("invalid gain"))?;
                    if tokens.next() != Some("dB") || tokens.next() != Some("Q") {
                        return Err(bad("expected 'Gain … dB Q …'"));
                    }
                    let q = parse_finite(tokens.next()).ok_or_else(|| bad("invalid Q"))?;
                    if tokens.next().is_some() {
                        return Err(bad("unexpected filter parameters"));
                    }
                    let band = PeqBand {
                        kind,
                        enabled,
                        frequency_hz,
                        gain_db,
                        q,
                    };
                    band.validate().map_err(bad)?;
                    preset.bands.push(band);
                }
                _ => return Err(bad("unsupported Equalizer APO command")),
            }
        }
        if !preamp_seen && preset.bands.is_empty() {
            return Err(PeqParseError {
                line: 0,
                reason: "no preamp or parametric filters",
            });
        }
        Ok(preset)
    }
}

fn parse_finite(token: Option<&str>) -> Option<f64> {
    token?.parse::<f64>().ok().filter(|value| value.is_finite())
}

#[derive(Clone, Copy)]
struct Coefficients {
    numerator: [f64; 3],
    denominator: [f64; 2],
}

impl Coefficients {
    // Audio EQ Cookbook biquads. Centered shelves use a direct Q coefficient,
    // as in the AutoEq parametric export, not the non-centered APO LS/HS form.
    fn for_band(band: PeqBand, rate: u32) -> io::Result<Self> {
        if band.frequency_hz >= f64::from(rate) / 2.0 {
            return Err(invalid(format!(
                "parametric filter at {} Hz is at or above Nyquist",
                band.frequency_hz
            )));
        }
        let (sine, cosine) = (TAU * band.frequency_hz / f64::from(rate)).sin_cos();
        let alpha = sine / (2.0 * band.q);
        let a = db_to_linear(band.gain_db / 2.0);
        let plus = a + 1.0;
        let minus = a - 1.0;
        let shelf = 2.0 * a.sqrt() * alpha;
        let (mut b, [a0, a1, a2]) = match band.kind {
            PeqKind::Peaking => (
                [1.0 + alpha * a, -2.0 * cosine, 1.0 - alpha * a],
                [1.0 + alpha / a, -2.0 * cosine, 1.0 - alpha / a],
            ),
            PeqKind::LowShelf => (
                [
                    a * (plus - minus * cosine + shelf),
                    2.0 * a * (minus - plus * cosine),
                    a * (plus - minus * cosine - shelf),
                ],
                [
                    plus + minus * cosine + shelf,
                    -2.0 * (minus + plus * cosine),
                    plus + minus * cosine - shelf,
                ],
            ),
            PeqKind::HighShelf => (
                [
                    a * (plus + minus * cosine + shelf),
                    -2.0 * a * (minus + plus * cosine),
                    a * (plus + minus * cosine - shelf),
                ],
                [
                    plus - minus * cosine + shelf,
                    2.0 * (minus - plus * cosine),
                    plus - minus * cosine - shelf,
                ],
            ),
        };
        for value in &mut b {
            *value /= a0;
        }
        let a1 = a1 / a0;
        let a2 = a2 / a0;
        if !(b.iter().all(|x| x.is_finite())
            && a2.abs() < 1.0
            && 1.0 + a1 + a2 > 0.0
            && 1.0 - a1 + a2 > 0.0)
        {
            return Err(invalid("unstable parametric filter coefficients"));
        }
        Ok(Self {
            numerator: b,
            denominator: [a1, a2],
        })
    }
}

#[derive(Clone, Copy, Default)]
struct Delay {
    z1: f64,
    z2: f64,
}

struct Section {
    coefficients: Coefficients,
    channels: Vec<Delay>,
}

/// A cascade of prepared biquads. Coefficients, preamp and delay lines are
/// allocated on the control side; processing an interleaved block allocates
/// nothing and does not share delay state across channels.
pub struct ParametricEq {
    preset: PeqPreset,
    sections: Vec<Section>,
    channels: usize,
    gain: f64,
}

impl ParametricEq {
    pub fn new(preset: PeqPreset) -> io::Result<Self> {
        preset.validate()?;
        let gain = db_to_linear(preset.preamp_db);
        Ok(Self {
            preset,
            sections: Vec::new(),
            channels: 0,
            gain,
        })
    }
}

impl Dsp for ParametricEq {
    fn prepare(&mut self, format: Format) -> io::Result<()> {
        format.validate()?;
        if format.encoding == Encoding::DsdMsb || format.channels > 32 {
            return Err(invalid("parametric EQ requires PCM with 1 to 32 channels"));
        }
        let channels = usize::from(format.channels);
        let sections = self
            .preset
            .bands
            .iter()
            .filter(|band| band.enabled && band.gain_db != 0.0)
            .map(|&band| {
                Ok(Section {
                    coefficients: Coefficients::for_band(band, format.rate)?,
                    channels: vec![Delay::default(); channels],
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        self.sections = sections;
        self.channels = channels;
        Ok(())
    }

    fn process(&mut self, interleaved: &mut [f32]) {
        if self.channels == 0 || (self.sections.is_empty() && self.gain == 1.0) {
            return;
        }
        for frame in interleaved.chunks_exact_mut(self.channels) {
            for (channel, sample) in frame.iter_mut().enumerate() {
                if !sample.is_finite() {
                    for section in &mut self.sections {
                        section.channels[channel] = Delay::default();
                    }
                    *sample = 0.0;
                    continue;
                }
                let mut x = f64::from(*sample) * self.gain;
                for section in &mut self.sections {
                    let [b0, b1, b2] = section.coefficients.numerator;
                    let [a1, a2] = section.coefficients.denominator;
                    let state = &mut section.channels[channel];
                    let y = b0 * x + state.z1;
                    state.z1 = b1 * x - a1 * y + state.z2;
                    state.z2 = b2 * x - a2 * y;
                    x = y;
                }
                *sample = x.clamp(f64::from(f32::MIN), f64::from(f32::MAX)) as f32;
            }
        }
    }

    fn reset(&mut self) {
        for section in &mut self.sections {
            section.channels.fill(Delay::default());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stereo() -> Format {
        Format {
            rate: 48_000,
            channels: 2,
            channel_mask: 3,
            encoding: Encoding::F32,
        }
    }

    #[test]
    fn imports_the_centered_autoeq_subset_and_preserves_disabled_bands() {
        let input = "\u{feff}# custom calibration\r\nPreamp: -3.0 dB\r\n\
            Filter 1: ON PK Fc 900 Hz Gain 4.0 dB Q 1.25\r\n\
            Filter 2: OFF LSC Fc 125 Hz Gain 5.0 dB Q 0.7\r\n\
            Filter: ON HSC Fc 9000 Hz Gain -2.5 dB Q 0.6  # bright room\r\n";
        let result = PeqPreset::parse_apo(input).unwrap();
        assert_eq!(result.preamp_db, -3.0);
        assert_eq!(result.bands.len(), 3);
        assert_eq!(result.bands[0].kind, PeqKind::Peaking);
        assert_eq!(result.bands[1].kind, PeqKind::LowShelf);
        assert!(!result.bands[1].enabled);
        assert_eq!(result.bands[2].kind, PeqKind::HighShelf);
        assert_eq!(result.bands[2].gain_db, -2.5);
    }

    #[test]
    fn rejects_unimplemented_commands_and_bad_numbers_without_partial_import() {
        for line in [
            "Include: defaults.txt",
            "Channel: L",
            "GraphicEQ: 40 -2; 1000 0",
            "Filter: ON LS Fc 100 Hz Gain 2 dB Q 0.7",
            "Filter: ON PK Fc NaN Hz Gain 2 dB Q 0.7",
            "Filter: ON PK Fc 100 Hz Gain 2 dB Q 0",
            "Filter: ON PK Fc 100 Hz Gain 2 dB Q 0.7 extra",
            "Preamp: 60 dB",
        ] {
            let broken = format!("# opening line\n{line}\n");
            assert_eq!(PeqPreset::parse_apo(&broken).unwrap_err().line, 2, "{line}");
        }
        assert!(PeqPreset::parse_apo("Preamp: 0 dB\nPreamp: -1 dB").is_err());
        assert!(PeqPreset::parse_apo(&" ".repeat(MAX_TEXT_BYTES + 1)).is_err());
        assert!(PeqPreset::parse_apo("# no profile").is_err());
        let too_many = "Filter: ON PK Fc 500 Hz Gain 2 dB Q 1\n".repeat(MAX_PEQ_BANDS + 1);
        assert_eq!(
            PeqPreset::parse_apo(&too_many).unwrap_err().line,
            MAX_PEQ_BANDS + 1
        );
    }

    #[test]
    fn peaks_at_center_frequency_without_crosstalk_and_is_chunk_independent() {
        let preset =
            PeqPreset::parse_apo("Preamp: -2 dB\nFilter: ON PK Fc 1000 Hz Gain 6 dB Q 1").unwrap();
        let mut eq = ParametricEq::new(preset).unwrap();
        eq.prepare(stereo()).unwrap();
        let reference: Vec<_> = (0..4_800)
            .flat_map(|n| [(TAU * f64::from(n) / 48.0).sin() as f32 * 0.1, 0.0])
            .collect();
        let mut all = reference.clone();
        eq.process(&mut all);
        let power = |samples: &[f32]| {
            samples
                .chunks_exact(2)
                .map(|frame| f64::from(frame[0]).powi(2))
                .sum::<f64>()
        };
        let measured = 10.0 * (power(&all[4800..]) / power(&reference[4800..])).log10();
        assert!((measured - 4.0).abs() < 0.01, "{measured}");
        assert!(all.chunks_exact(2).all(|frame| frame[1] == 0.0));
        eq.reset();
        let mut split = reference;
        for quantum in split.chunks_mut(74) {
            eq.process(quantum);
        }
        assert_eq!(all, split);
    }

    #[test]
    fn shelves_preserve_the_opposite_band_and_reject_nyquist_or_dsd() {
        for (kind, expected_low, expected_high) in [
            (PeqKind::LowShelf, db_to_linear(6.0), 1.0),
            (PeqKind::HighShelf, 1.0, db_to_linear(6.0)),
        ] {
            let band = PeqBand {
                kind,
                enabled: true,
                frequency_hz: 2_000.0,
                gain_db: 6.0,
                q: 0.7,
            };
            let mut eq = ParametricEq::new(PeqPreset {
                preamp_db: 0.0,
                bands: vec![band],
            })
            .unwrap();
            eq.prepare(stereo()).unwrap();
            let mut signal: Vec<_> = (0..2048)
                .flat_map(|i| [0.1, if i % 2 == 0 { 0.1 } else { -0.1 }])
                .collect();
            eq.process(&mut signal);
            assert!((f64::from(signal[4094]) - 0.1 * expected_low).abs() < 1e-6);
            assert!((f64::from(signal[4095]) + 0.1 * expected_high).abs() < 1e-6);
            assert!(eq
                .prepare(Format {
                    rate: 4000,
                    ..stereo()
                })
                .is_err());
            assert!(eq
                .prepare(Format {
                    rate: 2_822_400,
                    encoding: Encoding::DsdMsb,
                    ..stereo()
                })
                .is_err());
        }
    }
}
