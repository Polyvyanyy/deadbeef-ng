//! Track and album ReplayGain 2.0 measurements and audio analysis.
#![forbid(unsafe_code)]

mod batch;
mod dynamic_range;

pub use batch::{
    preflight_scan, run_scan, PlannedScan, ScanInput, ScanMode, ScanOutcome, ScanPlan,
    ScanProgress, ScanReport, ScanRow, ScanState,
};

use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format, TagMap, TrackKey};
use dynamic_range::DynamicRange;
use ebur128::{Channel, EbuR128, Mode};
use std::{
    collections::BTreeMap,
    io::{self, ErrorKind},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    thread,
};

pub struct ScanJob {
    pub key: TrackKey,
    /// A stable group ID chosen by the caller. No album is inferred from paths.
    pub album: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Gain {
    /// Silence or media shorter than a gating block has no integrated gain.
    pub db: Option<f64>,
    pub peak: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AudioMetrics {
    /// BS.1770/EBU R128 integrated loudness, before any ReplayGain gain.
    /// Silence and signals below the loudness gate have no finite value.
    pub integrated_lufs: Option<f64>,
    /// Oversampled polyphase FIR peak in dBTP (4x below 96 kHz, 2x below
    /// 192 kHz); absent for silence or when oversampling is not available.
    /// At album level, the maximum across tracks with nonzero samples;
    /// absent if any such track lacks an oversampled measurement.
    pub true_peak_dbtp: Option<f64>,
    /// TT-style estimate, not EBU LRA or a certified DR rating. Uses 3-second
    /// windows (including a partial last window), the second-highest window
    /// peak (highest if there is only one), and the sine-normalized RMS of the
    /// loudest 20% of windows by mean-square power, rounded up. Measured
    /// channels are averaged in dB. Absent when no channel has both a usable
    /// peak and RMS, or for tracks longer than 24 hours. Album values average
    /// the available track estimates, rather than analyzing joined audio.
    pub dynamic_range_db: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Measurement {
    pub track: Gain,
    pub album: Option<Gain>,
    pub track_metrics: AudioMetrics,
    pub album_metrics: Option<AudioMetrics>,
}

impl Measurement {
    pub fn tags(self) -> TagMap {
        let mut result = TagMap::new();
        for (key, gain) in [("TRACK", Some(self.track)), ("ALBUM", self.album)] {
            if let Some(g) = gain {
                result.insert(
                    format!("REPLAYGAIN_{key}_PEAK"),
                    vec![format!("{:.8}", g.peak)],
                );
                if let Some(db) = g.db {
                    result.insert(
                        format!("REPLAYGAIN_{key}_GAIN"),
                        vec![format!("{db:+.2} dB")],
                    );
                }
            }
        }
        result
    }
}

fn failure(message: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}
fn cancelled() -> io::Error {
    io::Error::new(ErrorKind::Interrupted, "ReplayGain scan cancelled")
}
fn gain(lufs: f64, peak: f64) -> Gain {
    Gain {
        db: lufs.is_finite().then_some(-18.0 - lufs),
        peak,
    }
}

type Scanned = (EbuR128, Measurement);

fn check_format(spec: Format) -> io::Result<()> {
    spec.validate()?;
    if spec.channels > 32 {
        return Err(failure("ReplayGain channel count exceeds 32"));
    }
    if spec.encoding == Encoding::DsdMsb {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "decode DSD to PCM before ReplayGain scanning",
        ));
    }
    Ok(())
}

fn checkpoint(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Acquire) {
        Err(cancelled())
    } else {
        Ok(())
    }
}

fn loudness_meter(spec: Format) -> io::Result<EbuR128> {
    let mut meter = EbuR128::new(
        u32::from(spec.channels),
        spec.rate,
        Mode::I | Mode::SAMPLE_PEAK | Mode::HISTOGRAM,
    )
    .map_err(io::Error::other)?;
    if spec.channel_mask.count_ones() == u32::from(spec.channels) {
        let channels = (0..32)
            .filter(|&i| spec.channel_mask & (1u32 << i) != 0)
            .map(|i| match i {
                0 | 6 => Channel::Left,
                1 | 7 => Channel::Right,
                2 => Channel::Center,
                4 | 9 => Channel::LeftSurround,
                5 | 10 => Channel::RightSurround,
                8 => Channel::Mp180,
                11 => Channel::Tp000,
                12 => Channel::Up030,
                13 => Channel::Up000,
                14 => Channel::Um030,
                15 => Channel::Up135,
                16 => Channel::Up180,
                17 => Channel::Um135,
                _ => Channel::Unused,
            })
            .collect::<Vec<_>>();
        meter.set_channel_map(&channels).map_err(io::Error::other)?;
    }
    Ok(meter)
}

/// Maximum input bytes accepted by [`integrated_pcm`].
pub const MAX_INTEGRATED_PCM_BYTES: usize = 64 * 1024 * 1024;

/// Measure integrated BS.1770/EBU R128 loudness of an already prepared
/// interleaved float PCM clip, without gain, padding, file I/O or metadata.
/// `None` means silence, below-gate audio, or too few frames for a gating
/// block. Mono/stereo may use an unspecified mask; other layouts need
/// explicitly recognized speakers in standard mask order. The PCM is
/// borrowed and cancellation is checked between blocks of 4096 frames.
pub fn integrated_pcm(
    samples: &[f32],
    format: Format,
    cancel: &AtomicBool,
) -> io::Result<Option<f64>> {
    checkpoint(cancel)?;
    if format.encoding != Encoding::F32 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "integrated loudness requires F32 PCM",
        ));
    }
    check_format(format)?;
    if !(16..=768_000).contains(&format.rate) {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "PCM rate is outside the prepared loudness meter's range",
        ));
    }
    let ch = usize::from(format.channels);
    let mask = format.channel_mask;
    if (mask == 0 && ch > 2) || (mask != 0 && mask.count_ones() as usize != ch) || (mask >> 18 != 0)
    {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "integrated loudness requires a known speaker layout",
        ));
    }
    if samples.len() > MAX_INTEGRATED_PCM_BYTES / size_of::<f32>() {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "prepared loudness clip exceeds 64 MiB",
        ));
    }
    if samples.len() % ch != 0 {
        return Err(failure("partial interleaved frame in loudness clip"));
    }
    if samples.is_empty() {
        return Ok(None);
    }
    let mut meter = loudness_meter(format)?;
    for block in samples.chunks(4096 * ch) {
        checkpoint(cancel)?;
        if block.iter().any(|sample| !sample.is_finite()) {
            return Err(failure("non-finite PCM in loudness clip"));
        }
        meter.add_frames_f32(block).map_err(io::Error::other)?;
    }
    checkpoint(cancel)?;
    let loudness = meter.loudness_global().map_err(io::Error::other)?;
    checkpoint(cancel)?;
    Ok(loudness.is_finite().then_some(loudness))
}

fn scan_one(
    key: &TrackKey,
    prepared: Option<(Format, Option<u64>, u64)>,
    open: &(impl Fn(&TrackKey) -> io::Result<Box<dyn Decoder>> + Sync),
    cancel: &AtomicBool,
    mut add_progress: impl FnMut(u64),
) -> io::Result<Scanned> {
    checkpoint(cancel)?;
    let mut decoder = open(key)?;
    checkpoint(cancel)?;
    let spec = decoder.format();
    check_format(spec)?;
    let start = key.range.start;
    let end = if let Some((expected, declared, end)) = prepared {
        if spec != expected || decoder.total_frames() != declared {
            return Err(failure(
                "ReplayGain source format or length changed after planning",
            ));
        }
        Some(end)
    } else {
        key.range.end
    };
    if end.is_some_and(|end| end < start) {
        return Err(failure("reversed ReplayGain range"));
    }
    if decoder.position() != start {
        decoder.seek(start)?;
        if decoder.position() != start {
            return Err(failure(
                "ReplayGain decoder did not reach the exact start frame",
            ));
        }
    }
    checkpoint(cancel)?;
    let ch = usize::from(spec.channels);
    let mut meter = loudness_meter(spec)?;
    // The true-peak filter needs a zero-padded tail, which must not enter
    // the integrated loudness histogram or affect the ReplayGain peaks.
    let mut true_peak = (spec.rate < 192_000)
        .then(|| EbuR128::new(u32::from(spec.channels), spec.rate, Mode::TRUE_PEAK))
        .transpose()
        .map_err(io::Error::other)?;
    let mut dr = DynamicRange::new(ch, spec.rate);
    let mut int = Vec::new();
    let mut float = Vec::new();
    if spec.encoding == Encoding::F32 {
        float.resize(4096 * ch, 0.0);
    } else {
        int.resize(4096 * ch, 0);
    }
    let mut pos = start;
    loop {
        checkpoint(cancel)?;
        let limit = end.map_or(4096, |x| (x - pos).min(4096) as usize);
        if limit == 0 {
            break;
        }
        let count = if int.is_empty() {
            let count = decoder.read(AudioMut::F32(&mut float[..limit * ch]))?;
            checkpoint(cancel)?;
            if count > limit || float[..count * ch].iter().any(|v| !v.is_finite()) {
                return Err(failure("invalid PCM from decoder"));
            }
            let samples = &float[..count * ch];
            meter.add_frames_f32(samples).map_err(io::Error::other)?;
            if let Some(tp) = &mut true_peak {
                tp.add_frames_f32(samples).map_err(io::Error::other)?;
            }
            dr.add(samples, f64::from);
            count
        } else {
            let count = decoder.read(AudioMut::S32(&mut int[..limit * ch]))?;
            checkpoint(cancel)?;
            if count > limit {
                return Err(failure("invalid PCM frame count"));
            }
            let samples = &int[..count * ch];
            meter.add_frames_i32(samples).map_err(io::Error::other)?;
            if let Some(tp) = &mut true_peak {
                tp.add_frames_i32(samples).map_err(io::Error::other)?;
            }
            dr.add(samples, |x| f64::from(x) / 2_147_483_648.0);
            count
        };
        if count == 0 {
            if end.is_some_and(|n| pos < n) {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "ReplayGain range extends beyond source",
                ));
            }
            break;
        }
        pos = pos
            .checked_add(count as u64)
            .ok_or_else(|| failure("ReplayGain duration overflow"))?;
        add_progress(count as u64);
    }
    let mut peak = 0.0f64;
    for c in 0..u32::from(spec.channels) {
        peak = peak.max(meter.sample_peak(c).map_err(io::Error::other)?);
    }
    checkpoint(cancel)?;
    let loudness = meter.loudness_global().map_err(io::Error::other)?;
    let true_peak_dbtp = if let Some(tp) = &mut true_peak {
        // 32 input frames cover the polyphase FIR's tail at both ratios.
        tp.add_frames_f32(&[0.0; 32 * 32][..32 * ch])
            .map_err(io::Error::other)?;
        let mut value = peak;
        for c in 0..u32::from(spec.channels) {
            value = value.max(tp.true_peak(c).map_err(io::Error::other)?);
        }
        (value.is_finite() && value > 0.0).then(|| 20.0 * value.log10())
    } else {
        None
    };
    let dynamic_range_db = dr.finish();
    checkpoint(cancel)?;
    Ok((
        meter,
        Measurement {
            track: gain(loudness, peak),
            album: None,
            track_metrics: AudioMetrics {
                integrated_lufs: loudness.is_finite().then_some(loudness),
                true_peak_dbtp,
                dynamic_range_db,
            },
            album_metrics: None,
        },
    ))
}

/// Scan jobs on a bounded pool; return per-item results in input order. Album
/// loudness is integrated from the tracks' energy histories, not averaged dB.
/// Incomplete albums have no album-level measurements to display or write back.
pub fn scan(
    jobs: &[ScanJob],
    workers: Option<usize>,
    open: impl Fn(&TrackKey) -> io::Result<Box<dyn Decoder>> + Sync,
    cancel: &AtomicBool,
) -> io::Result<Vec<io::Result<Measurement>>> {
    let count = workers
        .unwrap_or_else(|| thread::available_parallelism().map_or(1, usize::from))
        .clamp(1, 64)
        .min(jobs.len());
    let next = AtomicUsize::new(0);
    let mut measured = thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 0..count {
            handles.push(thread::Builder::new().spawn_scoped(scope, || {
                let mut done = Vec::new();
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(job) = jobs.get(i) else {
                        break;
                    };
                    done.push((i, scan_one(&job.key, None, &open, cancel, |_| {})));
                }
                done
            })?);
        }
        let mut results = Vec::with_capacity(jobs.len());
        for handle in handles {
            results.extend(
                handle
                    .join()
                    .map_err(|_| io::Error::other("ReplayGain worker panicked"))?,
            );
        }
        Ok::<_, io::Error>(results)
    })?;
    measured.sort_unstable_by_key(|(i, _)| *i);
    let mut groups: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (i, job) in jobs.iter().enumerate() {
        if let Some(album) = &job.album {
            groups.entry(album).or_default().push(i);
        }
    }
    for group in groups.values() {
        if group.iter().any(|&i| measured[i].1.is_err()) {
            continue;
        }
        let (gain, metrics) =
            measure_album(group.iter().filter_map(|&i| measured[i].1.as_ref().ok()))?;
        for &i in group {
            if let Ok((_, m)) = &mut measured[i].1 {
                m.album = Some(gain);
                m.album_metrics = Some(metrics);
            }
        }
    }
    Ok(measured
        .into_iter()
        .map(|(_, scan)| scan.map(|(_, m)| m))
        .collect())
}

fn measure_album<'a>(
    tracks: impl Iterator<Item = &'a Scanned> + Clone,
) -> io::Result<(Gain, AudioMetrics)> {
    let integrated = EbuR128::loudness_global_multiple(tracks.clone().map(|(meter, _)| meter))
        .map_err(io::Error::other)?;
    let mut peak = 0.0_f64;
    let (mut dr_sum, mut dr_count) = (0.0, 0);
    let mut true_peak_dbtp = None::<f64>;
    let mut missing_true_peak = false;
    for (_, m) in tracks {
        peak = peak.max(m.track.peak);
        if let Some(v) = m.track_metrics.true_peak_dbtp {
            true_peak_dbtp = Some(true_peak_dbtp.map_or(v, |p| p.max(v)));
        } else if m.track.peak > 0.0 {
            missing_true_peak = true;
        }
        if let Some(v) = m.track_metrics.dynamic_range_db {
            dr_sum += v;
            dr_count += 1;
        }
    }
    Ok((
        gain(integrated, peak),
        AudioMetrics {
            integrated_lufs: integrated.is_finite().then_some(integrated),
            true_peak_dbtp: if missing_true_peak {
                None
            } else {
                true_peak_dbtp
            },
            dynamic_range_db: (dr_count > 0).then(|| dr_sum / f64::from(dr_count)),
        },
    ))
}
