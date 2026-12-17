use super::parse_impulse;
#[cfg(feature = "gtk4")]
use super::{Rack, RackStage, Settings};
use ddb_audio::{PcmDspChain, PcmStageSpec, PeqPreset};
use ddb_core::config::Preferences;
use ddb_plugin_api::{
    CrossfadeCurve, PcmBufferPreferences, PcmRackDither, PcmRackPreferences, PcmRackStage,
};
#[cfg(feature = "gtk4")]
use serde_json::{json, Value};
use std::{io, path::PathBuf};

const KEY: &str = "full_rack";
fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid saved PCM rack settings",
    )
}

pub(crate) fn load_pcm_rack(prefs: &Preferences) -> io::Result<Option<PcmRackPreferences>> {
    let Some(value) = prefs.components.get("dsp").and_then(|dsp| dsp.get(KEY)) else {
        return Ok(None);
    };
    let rows = value["stages"]
        .as_array()
        .filter(|rows| rows.len() <= 10)
        .ok_or_else(invalid)?;
    let mut stages = Vec::with_capacity(rows.len());
    for row in rows {
        let number = |key: &str| {
            row[key]
                .as_f64()
                .map(|n| n as f32)
                .filter(|n| n.is_finite())
                .ok_or_else(invalid)
        };
        let int = |key: &str| {
            row[key]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(invalid)
        };
        let stage = match row["kind"].as_str().ok_or_else(invalid)? {
            "graphic_eq" => PcmRackStage::GraphicEq,
            "parametric_eq" => PcmRackStage::ParametricEq,
            "bs2b" => PcmRackStage::Bs2b {
                cutoff_hz: number("cutoff_hz")?,
                feed_db: number("feed_db")?,
            },
            "fir" => PcmRackStage::Fir {
                impulse_wav: PathBuf::from(row["impulse_wav"].as_str().ok_or_else(invalid)?),
                wet: number("wet")?,
            },
            "limiter" => PcmRackStage::Limiter {
                threshold_dbfs: number("threshold_dbfs")?,
                release_ms: number("release_ms")?,
            },
            "channel_matrix" => PcmRackStage::ChannelMatrix {
                input_channels: u16::try_from(int("input_channels")?).map_err(|_| invalid())?,
                output_channels: u16::try_from(int("output_channels")?).map_err(|_| invalid())?,
                coefficients: row["coefficients"]
                    .as_array()
                    .filter(|c| c.len() <= 1024)
                    .ok_or_else(invalid)?
                    .iter()
                    .map(|c| {
                        c.as_f64()
                            .map(|n| n as f32)
                            .filter(|n| n.is_finite())
                            .ok_or_else(invalid)
                    })
                    .collect::<io::Result<_>>()?,
            },
            "tempo" => PcmRackStage::Tempo {
                tempo_percent: number("tempo_percent")?,
                pitch_semitones: number("pitch_semitones")?,
                rate_percent: number("rate_percent")?,
            },
            "resampler" => PcmRackStage::Resampler {
                rate_hz: int("rate_hz")?,
            },
            "dither_tpdf" => PcmRackStage::Dither(PcmRackDither::Tpdf),
            "dither_noise_shaped" => PcmRackStage::Dither(PcmRackDither::NoiseShaped),
            "crossfade" => PcmRackStage::Crossfade {
                duration_ms: int("duration_ms")?,
                curve: match row["curve"].as_str() {
                    Some("linear") => CrossfadeCurve::Linear,
                    Some("equal_power") => CrossfadeCurve::EqualPower,
                    _ => return Err(invalid()),
                },
            },
            _ => return Err(invalid()),
        };
        if stages
            .iter()
            .any(|prior: &PcmRackStage| prior.kind() == stage.kind())
        {
            return Err(invalid());
        }
        stages.push(stage);
    }
    let buffering = &value["buffering"];
    let ms = |key: &str| {
        if buffering[key].is_null() {
            Ok(None)
        } else {
            buffering[key]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .map(Some)
                .ok_or_else(invalid)
        }
    };
    Ok(Some(PcmRackPreferences {
        revision: value["revision"].as_u64().ok_or_else(invalid)?,
        stages,
        buffering: PcmBufferPreferences {
            buffer_ms: ms("buffer_ms")?,
            prebuffer_ms: ms("prebuffer_ms")?,
            force_f32_before_soft_volume: buffering["force_f32_before_soft_volume"]
                .as_bool()
                .ok_or_else(invalid)?,
        },
    }))
}

#[cfg(feature = "gtk4")]
pub(crate) fn resolved_pcm_rack(prefs: &Preferences) -> io::Result<PcmRackPreferences> {
    if let Some(rack) = load_pcm_rack(prefs)? {
        return Ok(rack);
    }
    let legacy = Rack::load(prefs)?;
    let settings = Settings::load(prefs);
    let mut stages = Vec::new();
    let order = [
        RackStage::GraphicEq,
        RackStage::ParametricEq,
        RackStage::Fir,
        RackStage::Bs2b,
    ];
    for stage in legacy.as_ref().map_or(order.as_slice(), Rack::stages) {
        match stage {
            RackStage::GraphicEq => stages.push(PcmRackStage::GraphicEq),
            RackStage::ParametricEq => stages.push(PcmRackStage::ParametricEq),
            RackStage::Fir => {
                stages.extend(
                    settings
                        .fir_wav
                        .clone()
                        .map(|impulse_wav| PcmRackStage::Fir {
                            impulse_wav,
                            wet: 1.0,
                        }),
                )
            }
            RackStage::Bs2b => stages.extend(settings.bs2b.map(|preset| {
                let (cutoff, feed) = preset.parameters();
                PcmRackStage::Bs2b {
                    cutoff_hz: cutoff as f32,
                    feed_db: feed as f32,
                }
            })),
        }
    }
    Ok(PcmRackPreferences {
        revision: 0,
        stages,
        buffering: PcmBufferPreferences::default(),
    })
}

pub(crate) fn prepare_pcm_rack(
    rack: &PcmRackPreferences,
    peq: Option<&PeqPreset>,
) -> io::Result<PcmDspChain> {
    let mut stages = Vec::new();
    for stage in &rack.stages {
        let stage = match stage {
            PcmRackStage::GraphicEq => PcmStageSpec::GraphicEq,
            PcmRackStage::ParametricEq => match peq {
                Some(preset) => PcmStageSpec::ParametricEq(preset.clone()),
                None => continue,
            },
            PcmRackStage::Bs2b { cutoff_hz, feed_db } => PcmStageSpec::Bs2bCustom {
                cutoff_hz: *cutoff_hz,
                feed_db: *feed_db,
            },
            PcmRackStage::Fir { impulse_wav, wet } => PcmStageSpec::FirMix {
                impulse: parse_impulse(impulse_wav)?,
                wet: *wet,
            },
            PcmRackStage::Limiter {
                threshold_dbfs,
                release_ms,
            } => PcmStageSpec::Limiter {
                threshold_dbfs: *threshold_dbfs,
                release_ms: *release_ms,
            },
            PcmRackStage::ChannelMatrix {
                input_channels,
                output_channels,
                coefficients,
            } => PcmStageSpec::ChannelMatrix {
                input_channels: *input_channels,
                output_channels: *output_channels,
                coefficients: coefficients.clone(),
            },
            PcmRackStage::Tempo {
                tempo_percent,
                pitch_semitones,
                rate_percent,
            } => PcmStageSpec::Tempo {
                tempo_percent: *tempo_percent,
                pitch_semitones: *pitch_semitones,
                rate_percent: *rate_percent,
            },
            PcmRackStage::Resampler { rate_hz } => PcmStageSpec::Resampler { rate_hz: *rate_hz },
            PcmRackStage::Dither(mode) => PcmStageSpec::Dither(*mode),
            PcmRackStage::Crossfade { duration_ms, curve } => PcmStageSpec::Crossfade {
                duration_ms: *duration_ms,
                curve: *curve,
            },
        };
        stages.push(stage);
    }
    PcmDspChain::new_full(stages)
}

#[cfg(feature = "gtk4")]
pub(crate) fn store_pcm_rack(prefs: &mut Preferences, rack: &PcmRackPreferences) -> io::Result<()> {
    let mut seen = Vec::new();
    let stages = rack.stages.iter().map(|stage| {
        if seen.contains(&stage.kind()) { return Err(invalid()); }
        seen.push(stage.kind());
        Ok(match stage {
            PcmRackStage::GraphicEq => json!({"kind":"graphic_eq"}),
            PcmRackStage::ParametricEq => json!({"kind":"parametric_eq"}),
            PcmRackStage::Bs2b { cutoff_hz, feed_db } => json!({"kind":"bs2b","cutoff_hz":cutoff_hz,"feed_db":feed_db}),
            PcmRackStage::Fir { impulse_wav, wet } => json!({"kind":"fir","impulse_wav":impulse_wav.to_str().ok_or_else(invalid)?,"wet":wet}),
            PcmRackStage::Limiter { threshold_dbfs, release_ms } => json!({"kind":"limiter","threshold_dbfs":threshold_dbfs,"release_ms":release_ms}),
            PcmRackStage::ChannelMatrix { input_channels, output_channels, coefficients } => json!({"kind":"channel_matrix","input_channels":input_channels,"output_channels":output_channels,"coefficients":coefficients}),
            PcmRackStage::Tempo { tempo_percent, pitch_semitones, rate_percent } => json!({"kind":"tempo","tempo_percent":tempo_percent,"pitch_semitones":pitch_semitones,"rate_percent":rate_percent}),
            PcmRackStage::Resampler { rate_hz } => json!({"kind":"resampler","rate_hz":rate_hz}),
            PcmRackStage::Dither(PcmRackDither::Tpdf) => json!({"kind":"dither_tpdf"}),
            PcmRackStage::Dither(PcmRackDither::NoiseShaped) => json!({"kind":"dither_noise_shaped"}),
            PcmRackStage::Crossfade { duration_ms, curve } => json!({"kind":"crossfade","duration_ms":duration_ms,"curve":match curve { CrossfadeCurve::Linear => "linear", CrossfadeCurve::EqualPower => "equal_power" }}),
        })
    }).collect::<io::Result<Vec<Value>>>()?;
    let buffering = rack.buffering;
    let value = json!({
        "revision": rack.revision, "stages": stages, "buffering": {
            "buffer_ms": buffering.buffer_ms, "prebuffer_ms": buffering.prebuffer_ms,
            "force_f32_before_soft_volume": buffering.force_f32_before_soft_volume,
        }
    });
    prefs.set(Some("dsp"), KEY, value);
    Ok(())
}
