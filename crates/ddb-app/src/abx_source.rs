//! Prepare exact local PCM excerpts without touching the playback transport.
use ddb_audio::{AbxPcmPair, AbxSession, PeqPreset, MAX_ABX_PEQ_WARMUP_SECONDS, MAX_ABX_SECONDS};
use ddb_core::{CueSourceStamp, PlaybackStatus, Snapshot};
use ddb_gtk4::{
    abx_control::{AbxExcerptRequest, AbxSource},
    files::TrackActionTarget,
};
use ddb_plugin_api::{Decoder, Entry, TrackRange};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::{
    fs,
    io::{self, ErrorKind},
    ops::Range,
    path::PathBuf,
};

pub struct Prepared {
    pub epoch: u64,
    pub gain: f64,
    pub session: AbxSession,
    entries: Vec<Entry>,
}

pub fn stopped(snapshot: &Snapshot) -> bool {
    snapshot.playhead.status == PlaybackStatus::Stopped && snapshot.playing.is_none()
}

fn bound_to(snapshot: &Snapshot, epoch: u64, gain: f64, entries: &[Entry]) -> bool {
    stopped(snapshot)
        && snapshot.playhead.epoch == epoch
        && snapshot.playhead.linear_gain == gain
        && entries.iter().all(|expected| {
            snapshot.tabs.iter().any(|tab| {
                tab.entries
                    .iter()
                    .any(|row| row.id == expected.id && Arc::ptr_eq(&row.track, &expected.track))
            })
        })
}

impl Prepared {
    pub fn still_current(&self, snapshot: &Snapshot) -> bool {
        bound_to(snapshot, self.epoch, self.gain, &self.entries)
    }

    #[cfg(all(test, feature = "null-output"))]
    pub(crate) fn route_fixture(snapshot: &Snapshot, session: AbxSession) -> Self {
        Self {
            epoch: snapshot.playhead.epoch,
            gain: snapshot.playhead.linear_gain,
            session,
            entries: Vec::new(),
        }
    }
}

struct Source {
    entry: Entry,
    original: PathBuf,
    canonical: PathBuf,
    stamp: CueSourceStamp,
    decoder: Box<dyn Decoder>,
}

fn changed() -> io::Error {
    io::Error::other("An ABX playlist entry or local source changed; start again")
}

fn check_cancel(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Acquire) {
        Err(io::Error::new(
            ErrorKind::Interrupted,
            "ABX comparison cancelled",
        ))
    } else {
        Ok(())
    }
}

impl Source {
    fn open(
        snapshot: &Snapshot,
        target: TrackActionTarget,
        cancel: &AtomicBool,
    ) -> io::Result<Self> {
        check_cancel(cancel)?;
        let entry = snapshot
            .tabs
            .iter()
            .flat_map(|tab| tab.entries.iter())
            .find(|entry| entry.id == target.entry && entry.track.key == target.key)
            .cloned()
            .ok_or_else(changed)?;
        let original = crate::audio_analysis::local_media(&entry.track.key)?;
        let canonical = original.canonicalize()?;
        let stamp = CueSourceStamp::from_open_metadata(&fs::metadata(&canonical)?)?;
        let mut source = entry.track.as_ref().clone();
        source.key.uri = canonical
            .to_str()
            .ok_or_else(|| io::Error::other("ABX source path is not valid UTF-8"))?
            .into();
        let (decoder, seekable, metadata) = crate::playback::open_with_metadata(&source, true)?;
        let actual = metadata
            .filter(|_| seekable)
            .ok_or_else(|| io::Error::other("ABX needs an identity-checked local PCM decoder"))?;
        if CueSourceStamp::from_open_metadata(&actual)? != stamp {
            return Err(changed());
        }
        check_cancel(cancel)?;
        Ok(Self {
            entry,
            original,
            canonical,
            stamp,
            decoder,
        })
    }

    fn range(&self, request: &AbxExcerptRequest) -> io::Result<Range<u64>> {
        let format = self.decoder.format();
        if format.encoding == ddb_plugin_api::Encoding::DsdMsb
            || !(8_000..=192_000).contains(&format.rate)
        {
            return Err(io::Error::other(
                "ABX requires PCM at 8–192 kHz, not DSD or DoP",
            ));
        }
        let rate = u64::from(format.rate);
        let track = self.entry.track.key.range;
        let end = track
            .end
            .or_else(|| self.decoder.total_frames())
            .ok_or_else(|| io::Error::other("ABX requires an exact finite source range"))?;
        let start = track
            .start
            .checked_add(u64::from(request.offset_ms) * rate / 1000)
            .filter(|start| *start < end)
            .ok_or_else(|| io::Error::other("ABX start lies outside the selected track"))?;
        let end = end.min(start.saturating_add(u64::from(request.length_ms) * rate / 1000));
        Ok(start..end)
    }

    fn verify(&self, cancel: &AtomicBool) -> io::Result<()> {
        check_cancel(cancel)?;
        if self.original.canonicalize()? != self.canonical
            || CueSourceStamp::from_open_metadata(&fs::metadata(&self.canonical)?)? != self.stamp
        {
            return Err(changed());
        }
        Ok(())
    }
}

pub(crate) fn peq_presets(
    prefs: &ddb_core::config::Preferences,
    active: Option<&PeqPreset>,
) -> io::Result<Vec<(String, PeqPreset)>> {
    use ddb_core::device_profiles::DeviceProfiles;
    let mut rows = vec![("Bypass".into(), PeqPreset::default())];
    if let Some(active) = active {
        rows.push(("Active output".into(), active.clone()));
    }
    rows.extend(
        DeviceProfiles::from_preferences(prefs)?
            .iter()
            .filter_map(|(key, profile)| {
                profile.peq.as_ref().map(|filter| {
                    (
                        format!("{:?}: {}", key.backend(), key.id()),
                        crate::playback::peq_preset(filter),
                    )
                })
            }),
    );
    Ok(rows)
}

pub fn prepare(
    snapshot: &Snapshot,
    comparison: AbxSource,
    request: AbxExcerptRequest,
    current_peq: Option<&PeqPreset>,
    preferences: Option<&ddb_core::config::Preferences>,
    cancel: &AtomicBool,
) -> io::Result<Prepared> {
    if !stopped(snapshot) {
        return Err(io::Error::other("Stop normal playback before comparing"));
    }
    let gain = snapshot.playhead.linear_gain;
    if !gain.is_finite() || gain <= 0.0 || gain > 1.0 {
        return Err(io::Error::other(
            "Set a nonzero normal playback volume before comparing",
        ));
    }
    if !(1000..=1000 * MAX_ABX_SECONDS).contains(&request.length_ms)
        || !(1..=ddb_audio::MAX_ABX_TRIALS).contains(&request.trials)
    {
        return Err(io::Error::other(
            "Choose an ABX excerpt from 1–30 seconds and 1–256 trials",
        ));
    }
    let cancelled = || cancel.load(Ordering::Acquire);
    let (pair, entries) = match comparison {
        AbxSource::Tracks([first, second]) => {
            if first.entry == second.entry {
                return Err(io::Error::other("Select two distinct playlist occurrences"));
            }
            let mut a = Source::open(snapshot, first, cancel)?;
            let mut b = Source::open(snapshot, second, cancel)?;
            let a_rate = a.decoder.format().rate;
            if a_rate != b.decoder.format().rate {
                return Err(io::Error::other(
                    "ABX sources must have the same sample rate",
                ));
            }
            let a_range = a.range(&request)?;
            let b_range = b.range(&request)?;
            let frames = (a_range.end - a_range.start).min(b_range.end - b_range.start);
            if frames < u64::from(a_rate) {
                return Err(io::Error::other(
                    "The shared ABX excerpt must contain at least one second",
                ));
            }
            let pair = AbxPcmPair::from_decoder_ranges(
                (
                    &mut *a.decoder,
                    TrackRange::new(a_range.start, Some(a_range.start + frames))?,
                ),
                (
                    &mut *b.decoder,
                    TrackRange::new(b_range.start, Some(b_range.start + frames))?,
                ),
                cancelled,
            )?;
            a.verify(cancel)?;
            b.verify(cancel)?;
            (pair, vec![a.entry, b.entry])
        }
        AbxSource::PeqPresets { target, presets } => {
            if presets[0] == presets[1] {
                return Err(io::Error::other("Choose two different PEQ presets"));
            }
            let empty = ddb_core::config::Preferences::default();
            let choices = peq_presets(preferences.unwrap_or(&empty), current_peq)?;
            let lookup = |name: &str| {
                choices
                    .iter()
                    .find(|(label, _)| label == name)
                    .map(|(_, filters)| filters)
                    .ok_or_else(|| io::Error::other("The selected PEQ preset no longer exists"))
            };
            let mut source = Source::open(snapshot, target, cancel)?;
            let range = source.range(&request)?;
            let rate = u64::from(source.decoder.format().rate);
            if range.end - range.start < rate {
                return Err(io::Error::other(
                    "The ABX excerpt must contain at least one second",
                ));
            }
            let warmup = (range.start - source.entry.track.key.range.start)
                .min(rate * u64::from(MAX_ABX_PEQ_WARMUP_SECONDS));
            let pair = AbxPcmPair::from_peq_range(
                &mut *source.decoder,
                TrackRange::new(range.start, Some(range.end))?,
                warmup as u32,
                lookup(&presets[0])?,
                lookup(&presets[1])?,
                cancelled,
            )?;
            source.verify(cancel)?;
            (pair, vec![source.entry])
        }
        AbxSource::DspRacks { target, presets } => {
            use crate::dsp_settings::{prepare_pcm_rack, rack_presets::load_rack_preset};
            if presets[0] == presets[1] {
                return Err(io::Error::other("Choose two different DSP rack presets"));
            }
            let prefs = preferences
                .ok_or_else(|| io::Error::other("No saved DSP preset catalog is available"))?;
            let a = prepare_pcm_rack(&load_rack_preset(prefs, &presets[0])?.rack, current_peq)?;
            let b = prepare_pcm_rack(&load_rack_preset(prefs, &presets[1])?.rack, current_peq)?;
            let mut source = Source::open(snapshot, target, cancel)?;
            let range = source.range(&request)?;
            let eq = ddb_core::track_eq::GlobalSuperEq::from_preferences(prefs)?
                .active_preset()
                .map(crate::dsp_settings::eq_preset);
            let pair = AbxPcmPair::from_rack_range(
                &mut *source.decoder,
                TrackRange::new(range.start, Some(range.end))?,
                [&a, &b],
                eq,
                cancelled,
            )?;
            source.verify(cancel)?;
            (pair, vec![source.entry])
        }
        AbxSource::Peq(target) => {
            let preset = current_peq
                .filter(|preset| {
                    preset.preamp_db != 0.0 || preset.bands.iter().any(|band| band.enabled)
                })
                .ok_or_else(|| {
                    io::Error::other("The active output profile has no enabled parametric EQ")
                })?;
            let mut source = Source::open(snapshot, target, cancel)?;
            let range = source.range(&request)?;
            let rate = source.decoder.format().rate;
            if range.end - range.start < u64::from(rate) {
                return Err(io::Error::other(
                    "The ABX excerpt must contain at least one second",
                ));
            }
            // Never precondition a selection with samples from the preceding
            // CUE track/chapter. Both presets see the same explicit history.
            let available = range.start - source.entry.track.key.range.start;
            let warmup = available.min(u64::from(rate) * u64::from(MAX_ABX_PEQ_WARMUP_SECONDS));
            let pair = AbxPcmPair::from_peq_range(
                &mut *source.decoder,
                TrackRange::new(range.start, Some(range.end))?,
                warmup as u32,
                &PeqPreset::default(),
                preset,
                cancelled,
            )?;
            source.verify(cancel)?;
            (pair, vec![source.entry])
        }
    };
    let [a, b] = pair.samples();
    let measure = |samples: &[f32]| {
        ddb_rg::integrated_pcm(samples, pair.format(), cancel)?.ok_or_else(|| {
            io::Error::other("Both ABX excerpts need measurable integrated loudness")
        })
    };
    let lufs = [measure(a)?, measure(b)?];
    let peak = a
        .iter()
        .chain(b.iter())
        .fold(1.0_f32, |peak, sample| peak.max(sample.abs()));
    let [mut a, mut b] = pair.into_excerpts(lufs);
    // One shared attenuation preserves measured relative loudness and never
    // exceeds the normal playback volume captured when the user pressed Start.
    let multiplier = gain as f32 / peak;
    for lane in [&mut a.samples, &mut b.samples] {
        for block in lane.chunks_mut(4096) {
            check_cancel(cancel)?;
            for sample in block {
                *sample *= multiplier;
            }
        }
    }
    let session = AbxSession::prepare(a, b, request.trials)?;
    check_cancel(cancel)?;
    Ok(Prepared {
        session,
        epoch: snapshot.playhead.epoch,
        gain,
        entries,
    })
}
