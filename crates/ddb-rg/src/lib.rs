//! Track and album ReplayGain 2.0 measurements.
#![forbid(unsafe_code)]
use ddb_plugin_api::{AudioMut, Decoder, Encoding, TagMap, TrackKey};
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
pub struct Measurement {
    pub track: Gain,
    pub album: Option<Gain>,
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

fn scan_one(
    job: &ScanJob,
    open: &(impl Fn(&TrackKey) -> io::Result<Box<dyn Decoder>> + Sync),
    cancel: &AtomicBool,
) -> io::Result<(EbuR128, Measurement)> {
    if cancel.load(Ordering::Relaxed) {
        return Err(cancelled());
    }
    let mut decoder = open(&job.key)?;
    if job.key.range.start != 0 {
        decoder.seek(job.key.range.start)?;
    }
    let spec = decoder.format();
    spec.validate()?;
    let ch = usize::from(spec.channels);
    if ch > 32 {
        return Err(failure("ReplayGain channel count exceeds 32"));
    }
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
    let mut int = Vec::new();
    let mut float = Vec::new();
    match spec.encoding {
        Encoding::S32 { .. } => int.resize(4096 * ch, 0),
        Encoding::F32 => float.resize(4096 * ch, 0.0),
        Encoding::DsdMsb => {
            return Err(io::Error::new(
                ErrorKind::Unsupported,
                "decode DSD to PCM before ReplayGain scanning",
            ))
        }
    }
    let mut pos = job.key.range.start;
    let end = job.key.range.end;
    if end.is_some_and(|n| n < pos) {
        return Err(failure("reversed ReplayGain range"));
    }
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled());
        }
        let limit = end.map_or(4096, |x| (x - pos).min(4096) as usize);
        if limit == 0 {
            break;
        }
        let count = if int.is_empty() {
            let count = decoder.read(AudioMut::F32(&mut float[..limit * ch]))?;
            if count > limit || float[..count * ch].iter().any(|v| !v.is_finite()) {
                return Err(failure("invalid PCM from decoder"));
            }
            meter
                .add_frames_f32(&float[..count * ch])
                .map_err(io::Error::other)?;
            count
        } else {
            let count = decoder.read(AudioMut::S32(&mut int[..limit * ch]))?;
            if count > limit {
                return Err(failure("invalid PCM frame count"));
            }
            meter
                .add_frames_i32(&int[..count * ch])
                .map_err(io::Error::other)?;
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
    }
    let mut peak = 0.0f64;
    for c in 0..u32::from(spec.channels) {
        peak = peak.max(meter.sample_peak(c).map_err(io::Error::other)?);
    }
    let track = gain(meter.loudness_global().map_err(io::Error::other)?, peak);
    Ok((meter, Measurement { track, album: None }))
}

/// Scan jobs on a bounded pool; return per-item results in input order. Album
/// loudness is integrated from the tracks' energy histories, not averaged dB.
/// Incomplete albums have no album-level gain to write back.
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
                    done.push((i, scan_one(job, &open, cancel)));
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
        let integrated = EbuR128::loudness_global_multiple(
            group
                .iter()
                .filter_map(|&i| measured[i].1.as_ref().ok().map(|(meter, _)| meter)),
        )
        .map_err(io::Error::other)?;
        let peak = group
            .iter()
            .filter_map(|&i| measured[i].1.as_ref().ok().map(|(_, m)| m.track.peak))
            .fold(0.0, f64::max);
        for &i in group {
            if let Ok((_, m)) = &mut measured[i].1 {
                m.album = Some(gain(integrated, peak));
            }
        }
    }
    Ok(measured
        .into_iter()
        .map(|(_, scan)| scan.map(|(_, m)| m))
        .collect())
}
