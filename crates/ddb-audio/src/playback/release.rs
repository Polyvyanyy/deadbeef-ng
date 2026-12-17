//! A linear, control-side handoff of a confirmed stopped output.

use super::{invalid, OutputError, Playback, PlaybackError, PlaybackOptions, PlaybackStatus};
use crate::{DitherMode, EqPreset, PcmDspChain, PcmPrecisionPolicy, PcmRatePolicy};
use ddb_plugin_api::AudioOutput;
use std::mem;

pub(super) fn explicit_endpoint(address: Option<&str>) -> bool {
    address.is_some_and(|id| {
        !id.trim().is_empty()
            && id.trim() == id
            && !id.starts_with('@')
            && !id.ends_with('/')
            && !["auto", "default", "sysdefault"]
                .iter()
                .any(|alias| id.eq_ignore_ascii_case(alias))
    })
}

/// Cold playback profile. Device capability and raw consent are not proven
/// by these values; the caller must authorize and construct the exact backend.
#[derive(Clone, Debug, Default)]
pub struct PreparedPlaybackSettings {
    pub pcm_rate: PcmRatePolicy,
    pub pcm_precision: PcmPrecisionPolicy,
    pub format_preroll_ms: u32,
    pub bit_perfect: bool,
    pub dither: DitherMode,
    pub pcm_dsp_chain: PcmDspChain,
    pub pcm_buffering: ddb_plugin_api::PcmBufferPreferences,
    pub graphic_equalizer: Option<EqPreset>,
}

/// A pristine playback owner with settings, but without an admitted session.
/// There is deliberately no conversion from a previously used Playback and
/// no provision for opening, probing or borrowing this owner before install.
pub struct PreparedPlayback(Playback);

impl PreparedPlayback {
    pub fn with_output_recovery(mut self, control: Option<crate::OutputRecoveryControl>) -> Self {
        if let Some(control) = control {
            self.0.attach_output_recovery(control);
        }
        self
    }

    /// The factory must construct a fresh backend which owns no open stream.
    /// The audio trait cannot attest to an opaque factory's hardware state.
    /// Preparation and install never call the backend's devices/open/start
    /// methods. The factory runs here, never inside the final handoff.
    pub fn prepare(
        options: PlaybackOptions,
        settings: PreparedPlaybackSettings,
        make_unopened_backend: impl FnOnce() -> Result<Box<dyn AudioOutput>, PlaybackError>,
    ) -> Result<Self, PlaybackError> {
        if !explicit_endpoint(options.device.as_deref()) {
            return Err(OutputError::Unavailable(
                "select an explicit output endpoint before replacing playback".into(),
            )
            .into());
        }
        settings.pcm_rate.validate()?;
        if settings.format_preroll_ms > 1_000 {
            return Err(invalid("format pre-roll must be between 0 and 1000 ms"));
        }

        let mut playback = Playback::new(make_unopened_backend()?, options);
        playback.configure_pcm_rate_policy(settings.pcm_rate)?;
        playback.configure_pcm_precision_policy(settings.pcm_precision)?;
        playback.set_format_preroll_ms(settings.format_preroll_ms)?;
        playback.set_bit_perfect(settings.bit_perfect)?;
        playback.set_dither_mode(settings.dither)?;
        playback.configure_pcm_dsp_chain(settings.pcm_dsp_chain)?;
        playback.set_pcm_buffer_preferences(settings.pcm_buffering)?;
        playback.configure_global_equalizer(settings.graphic_equalizer)?;
        Ok(Self(playback))
    }
}

/// A single-use proof that this particular stopped owner acknowledged release.
/// Its exclusive borrow prevents opening or replacing that owner in between.
#[must_use = "dropping this proof leaves the existing output selected"]
pub struct ReleasedPlayback<'a>(&'a mut Playback);

/// The old, confirmed released owner. Keep it until outside shared locks so
/// that a backend destructor cannot perform work inside the commit section.
#[must_use = "drop the retired owner outside shared locks"]
pub struct RetiredPlayback {
    _owner: Playback,
}

impl Playback {
    /// Confirm release on the control thread without mutating which owner is
    /// selected. A paused/corked session is still owned, even if its backend
    /// already released the PCM. Do not hold a Core/UI lock across this call.
    ///
    /// Unlike the ordinary transport stop, this needs the stopped state
    /// beforehand and must see an actual successful backend stop before a
    /// proof exists. This is an ownership receipt, not a drain or hardware ack.
    pub fn confirm_stopped_release(&mut self) -> Result<ReleasedPlayback<'_>, PlaybackError> {
        if self.current.status != PlaybackStatus::Stopped
            || self.session.is_some()
            || self.paused_at.is_some()
            || self.released
        {
            return Err(OutputError::Busy(
                "stop playback before replacing the selected output".into(),
            )
            .into());
        }
        self.output.stop()?;
        Ok(ReleasedPlayback(self))
    }
}

impl ReleasedPlayback<'_> {
    /// Pure owner replacement. The caller guards this against newer Core
    /// intent and saved route changes. No output operation or destructor
    /// runs here; the new owner opens only for a later playback request.
    pub fn install(self, prepared: PreparedPlayback) -> RetiredPlayback {
        let old = self.0;
        let mut next = prepared.0;
        next.current.epoch = old.current.epoch.wrapping_add(1);
        next.requested_gain = old.requested_gain;
        next.gain = old.requested_gain;
        next.visualization_enabled = old.visualization_enabled;
        RetiredPlayback {
            _owner: mem::replace(old, next),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PcmPrecision, PlaybackPosition};
    use ddb_plugin_api::{
        AudioMut, Decoder, Encoding, EntryId, Format, OutputDevice, Render, TrackRange,
        WireEncoding, WireFormat,
    };
    use std::{
        io,
        sync::{Arc, Mutex},
        time::Duration,
    };

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Call {
        Create(&'static str),
        Stop(&'static str),
        Open(&'static str, WireFormat),
        Start(&'static str),
        Active(&'static str, bool),
        Drop(&'static str),
    }

    #[derive(Default)]
    struct Trace {
        calls: Vec<Call>,
        open_handles: usize,
        maximum_handles: usize,
        refuse_stops: usize,
    }

    struct MockOutput {
        id: &'static str,
        trace: Arc<Mutex<Trace>>,
        opened: bool,
        source: Option<Box<dyn Render>>,
    }

    impl MockOutput {
        fn new(id: &'static str, trace: &Arc<Mutex<Trace>>) -> Self {
            trace.lock().unwrap().calls.push(Call::Create(id));
            Self {
                id,
                trace: trace.clone(),
                opened: false,
                source: None,
            }
        }
    }

    impl AudioOutput for MockOutput {
        fn devices(&mut self) -> Result<Vec<OutputDevice>, OutputError> {
            panic!("handoff must not enumerate any output");
        }

        fn open(&mut self, id: Option<&str>, wire: WireFormat) -> Result<(), OutputError> {
            assert_eq!(id, Some(self.id));
            assert!(!self.opened);
            self.opened = true;
            let mut trace = self.trace.lock().unwrap();
            trace.calls.push(Call::Open(self.id, wire));
            trace.open_handles += 1;
            trace.maximum_handles = trace.maximum_handles.max(trace.open_handles);
            Ok(())
        }

        fn start(&mut self, source: Box<dyn Render>) -> Result<(), OutputError> {
            assert!(self.opened);
            self.source = Some(source);
            self.trace.lock().unwrap().calls.push(Call::Start(self.id));
            Ok(())
        }

        fn set_active(&mut self, active: bool) -> Result<(), OutputError> {
            self.trace
                .lock()
                .unwrap()
                .calls
                .push(Call::Active(self.id, active));
            Ok(())
        }

        fn delay_frames(&self) -> u64 {
            0
        }

        fn drain(&mut self) -> Result<(), OutputError> {
            panic!("handoff must not drain");
        }

        fn stop(&mut self) -> Result<(), OutputError> {
            let mut trace = self.trace.lock().unwrap();
            trace.calls.push(Call::Stop(self.id));
            if self.opened && trace.refuse_stops != 0 {
                trace.refuse_stops -= 1;
                return Err(OutputError::Busy("mock handle still owned".into()));
            }
            if mem::take(&mut self.opened) {
                trace.open_handles -= 1;
            }
            self.source = None;
            Ok(())
        }

        fn poll_error(&mut self) -> Option<OutputError> {
            None
        }
    }

    impl Drop for MockOutput {
        fn drop(&mut self) {
            let mut trace = self
                .trace
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            trace.calls.push(Call::Drop(self.id));
            if self.opened {
                trace.open_handles -= 1;
            }
        }
    }

    struct Pcm(u64);

    impl Decoder for Pcm {
        fn format(&self) -> Format {
            Format {
                rate: 48_000,
                channels: 1,
                channel_mask: 0,
                encoding: Encoding::S32 { valid_bits: 16 },
            }
        }

        fn total_frames(&self) -> Option<u64> {
            Some(16)
        }

        fn position(&self) -> u64 {
            self.0
        }

        fn seek(&mut self, cursor: u64) -> io::Result<()> {
            self.0 = cursor;
            Ok(())
        }

        fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
            let AudioMut::S32(samples) = dst else {
                return Err(io::Error::other("invalid synthetic PCM destination"));
            };
            let n = samples.len().min(16u64.saturating_sub(self.0) as usize);
            samples[..n].fill(0x1234_0000);
            self.0 += n as u64;
            Ok(n)
        }
    }

    fn options(id: &str) -> PlaybackOptions {
        PlaybackOptions {
            device: Some(id.into()),
            pause_release: Duration::ZERO,
            ..PlaybackOptions::default()
        }
    }

    #[test]
    fn handoff_requires_old_release_and_moves_the_owner_without_capability_probes() {
        let trace = Arc::new(Mutex::new(Trace::default()));
        let mut owner = Playback::new(Box::new(MockOutput::new("old", &trace)), options("old"));
        let prepared = PreparedPlayback::prepare(
            options("new"),
            PreparedPlaybackSettings {
                pcm_rate: PcmRatePolicy::Fixed(96_000),
                pcm_precision: PcmPrecisionPolicy {
                    override_precision: Some(PcmPrecision::S32),
                    ..PcmPrecisionPolicy::default()
                },
                ..PreparedPlaybackSettings::default()
            },
            || Ok(Box::new(MockOutput::new("new", &trace))),
        )
        .unwrap();
        owner.set_gain(0.375).unwrap();
        owner.set_visualization_enabled(true);
        owner
            .play(EntryId(1), Box::new(Pcm(0)), TrackRange::default())
            .unwrap();
        owner.last_started_wire = owner.negotiated_format();
        trace.lock().unwrap().refuse_stops = 2;

        // A failed legacy stop has already cleared Session/current status
        // but the synthetic handle is deliberately still owned.
        assert!(matches!(
            owner.stop(),
            Err(PlaybackError::Output(OutputError::Busy(_)))
        ));
        let stopped = owner.current;
        assert_eq!(stopped.status, PlaybackStatus::Stopped);
        assert!(matches!(
            owner.confirm_stopped_release(),
            Err(PlaybackError::Output(OutputError::Busy(_)))
        ));
        assert_eq!(owner.current, stopped);
        assert_eq!(owner.options.device.as_deref(), Some("old"));
        assert_eq!(trace.lock().unwrap().open_handles, 1);

        let confirmed = owner.confirm_stopped_release().unwrap();
        let calls_released = trace.lock().unwrap().calls.clone();
        assert_eq!(calls_released.last(), Some(&Call::Stop("old")));
        assert_eq!(trace.lock().unwrap().open_handles, 0);

        let retired = confirmed.install(prepared);
        // No factories, opens, stops or destructors inside the swap.
        assert_eq!(trace.lock().unwrap().calls, calls_released);
        assert_eq!(
            owner.current,
            PlaybackPosition {
                epoch: stopped.epoch.wrapping_add(1),
                ..PlaybackPosition::default()
            }
        );
        assert_eq!(owner.options.device.as_deref(), Some("new"));
        assert_eq!(owner.last_started_wire, None);
        assert_eq!(owner.requested_gain, 0.375);
        assert_eq!(owner.gain, 0.375);
        assert!(owner.visualization_enabled);
        assert_eq!(owner.negotiated_format(), None);

        drop(retired);
        assert_eq!(trace.lock().unwrap().calls.last(), Some(&Call::Drop("old")));
        owner
            .play(EntryId(2), Box::new(Pcm(0)), TrackRange::default())
            .unwrap();
        let wire = owner.negotiated_format().unwrap();
        assert_eq!((wire.rate, wire.encoding), (96_000, WireEncoding::S32Le));
        let calls = trace.lock().unwrap();
        assert_eq!(calls.calls.last(), Some(&Call::Open("new", wire)));
        assert_eq!(calls.open_handles, 1);
        assert_eq!(calls.maximum_handles, 1);
    }

    #[test]
    fn handoff_refuses_buffering_playing_corked_and_released_pause_without_stopping() {
        let trace = Arc::new(Mutex::new(Trace::default()));
        let mut owner = Playback::new(Box::new(MockOutput::new("old", &trace)), options("old"));
        owner
            .play(EntryId(1), Box::new(Pcm(0)), TrackRange::default())
            .unwrap();
        let refused = |owner: &mut Playback, status| {
            assert_eq!(owner.current.status, status);
            let before = trace.lock().unwrap().calls.clone();
            assert!(matches!(
                owner.confirm_stopped_release(),
                Err(PlaybackError::Output(OutputError::Busy(_)))
            ));
            assert_eq!(trace.lock().unwrap().calls, before);
        };
        refused(&mut owner, PlaybackStatus::Buffering);
        for _ in 0..4 {
            if owner.poll().unwrap().status == PlaybackStatus::Playing {
                break;
            }
        }
        refused(&mut owner, PlaybackStatus::Playing);
        owner.pause().unwrap();
        assert_eq!(trace.lock().unwrap().open_handles, 1);
        refused(&mut owner, PlaybackStatus::Paused);
        owner.poll().unwrap();
        assert_eq!(trace.lock().unwrap().open_handles, 0);
        refused(&mut owner, PlaybackStatus::Paused);
    }

    #[test]
    fn invalid_candidate_has_no_factory_and_abandoning_release_keeps_old_owner() {
        for address in [None, Some("default"), Some("@DEFAULT_AUDIO_SINK@")] {
            let opts = PlaybackOptions {
                device: address.map(str::to_owned),
                ..PlaybackOptions::default()
            };
            assert!(matches!(
                PreparedPlayback::prepare(opts, PreparedPlaybackSettings::default(), || {
                    panic!("the candidate has no exact endpoint")
                }),
                Err(PlaybackError::Output(OutputError::Unavailable(_)))
            ));
        }

        assert!(matches!(
            PreparedPlayback::prepare(
                options("new"),
                PreparedPlaybackSettings {
                    pcm_rate: PcmRatePolicy::Fixed(7_999),
                    ..PreparedPlaybackSettings::default()
                },
                || panic!("validate malformed rates before calling the factory"),
            ),
            Err(PlaybackError::Decode(error)) if error.kind() == io::ErrorKind::InvalidInput
        ));

        let trace = Arc::new(Mutex::new(Trace::default()));
        let mut owner = Playback::new(Box::new(MockOutput::new("old", &trace)), options("old"));
        {
            let _confirmation = owner.confirm_stopped_release().unwrap();
            // A newer Core intent can abort the App handoff without consuming
            // a candidate or changing which backend is selected.
        }
        assert_eq!(owner.options.device.as_deref(), Some("old"));
        owner
            .play(EntryId(1), Box::new(Pcm(0)), TrackRange::default())
            .unwrap();
        let accepted = owner.negotiated_format().unwrap();
        assert_eq!(
            trace.lock().unwrap().calls.last(),
            Some(&Call::Open("old", accepted))
        );
    }
}

/// Independently prepared route for the same playback occurrence. Neither
/// commit nor the Core receipt starts a device or destroys a retained owner.
#[must_use = "install or explicitly roll back the staged output on the playback control worker"]
pub struct LivePlaybackSwap<'a> {
    owner: &'a mut Playback,
    candidate: Playback,
    cursor: u64,
}

impl Playback {
    /// Release the incumbent PCM handle only after validating a separately
    /// opened decoder for the same current occurrence. The old Session stays
    /// available for rollback until the prepared route commits. Call outside
    /// Core/route locks; opening and seeking are control-worker operations.
    pub fn stage_live_output(
        &mut self,
        prepared: PreparedPlayback,
        decoder: Box<dyn ddb_plugin_api::Decoder>,
        replaygain: Option<ddb_dsp::ReplayGainAdjustment>,
        graphic_eq: Option<EqPreset>,
    ) -> Result<LivePlaybackSwap<'_>, PlaybackError> {
        let mut candidate = prepared.0;
        let Some(session) = &self.session else {
            return Err(invalid("there is no active audio session to switch"));
        };
        if self.released
            || !matches!(
                self.current.status,
                PlaybackStatus::Playing | PlaybackStatus::Paused
            )
            || session.wire.is_passthrough()
            || session.source.encoding == ddb_plugin_api::Encoding::DsdMsb
            || candidate.options.dsd_mode != super::DsdMode::Auto
            || decoder.format() != session.source
            || session.segments.len() != 1
            || session.pregaps.iter().any(|&n| n != 0)
            || session.overlap.is_some()
            || session.crossfade_clock.is_some()
            || session.repeat_pcm.is_some()
            || session.outgoing_tail.is_some()
            || session.finalized
        {
            return Err(invalid(
                "this active source or boundary cannot safely switch output; stop first",
            ));
        }
        let (entry, range) = session.segments[0];
        if self.current.entry != Some(entry) {
            return Err(invalid(
                "the occurrence changed before the new output could prepare",
            ));
        }
        let cursor = self.current.absolute_frames;
        if decoder.total_frames().is_some_and(|total| cursor >= total) {
            return Err(invalid(
                "the new decoder no longer contains this playback cursor",
            ));
        }
        candidate.current.epoch = self.current.epoch;
        candidate.requested_gain = self.requested_gain;
        candidate.gain = if candidate.effects.bit_perfect {
            1.0
        } else {
            0.0
        };
        candidate.visualization_enabled = self.visualization_enabled;
        if let Some(adjustment) = replaygain {
            candidate.effects.replaygain.insert(entry, adjustment);
        }
        if let Some(eq) = graphic_eq {
            candidate.effects.eq_per_track.insert(entry, eq);
        }
        // A selected route must actually open its selected backend. Even a
        // general ordinary fallback opt-in isn't a successful validation of
        // this separately selected route.
        if let Some(control) = &candidate.output_recovery {
            control.set_exact_pcm(true);
        }
        self.output.stop()?;
        let same_track = [super::PlaybackSegment {
            entry,
            range,
            pregap_frames: 0,
        }];
        let opened = candidate.play_segments_from(decoder, &same_track, cursor);
        if let Some(control) = &candidate.output_recovery {
            control.set_exact_pcm(candidate.effects.bit_perfect);
        }
        if let Err(error) = opened {
            if let Err(stop) = candidate.stop() {
                let _ = self.stop();
                return Err(OutputError::Unavailable(format!(
                    "new output was rejected: {error}; it did not acknowledge release: {stop}"
                ))
                .into());
            }
            if let Err(rollback) = self.seek_inner(cursor, None, None) {
                let _ = self.stop();
                return Err(OutputError::Unavailable(format!("new output was rejected: {error}; previous output could not recover: {rollback}")).into());
            }
            return Err(error);
        }
        if self.paused_at.is_some() {
            candidate.paused_at = Some(std::time::Instant::now());
            candidate.current.status = PlaybackStatus::Paused;
        }
        Ok(LivePlaybackSwap {
            owner: self,
            candidate,
            cursor,
        })
    }
}

impl LivePlaybackSwap<'_> {
    /// Call under the current Core receipt. No file, callback, or device
    /// operations; the retired owner must be dropped outside the commit.
    pub fn install(self) -> RetiredPlayback {
        RetiredPlayback {
            _owner: mem::replace(self.owner, self.candidate),
        }
    }

    /// Call outside all route/Core locks after an invalidated receipt.
    pub fn rollback(mut self) -> Result<(), PlaybackError> {
        if let Err(error) = self.candidate.stop() {
            let _ = self.owner.stop();
            return Err(error);
        }
        self.owner.gain = 0.0;
        self.owner.seek_inner(self.cursor, None, None)
    }
}
