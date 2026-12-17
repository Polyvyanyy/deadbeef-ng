//! Replace the explicitly selected ordinary output at an exact stopped epoch.
//! Preference persistence, endpoint discovery and UI presentation stay outside.

#[cfg(feature = "dsd")]
use super::pending_dsd_fir;
use super::{
    next_pcm_route_is_pinned, pending_dither, pending_pcm_plan, pending_replaygain, peq_preset,
    SignalReporter,
};
use crate::{
    abx, dsp_live,
    output_binding::{controlled_playback_output, OutputBinding},
    preferences::ReplayPreferences,
};
use ddb_audio::{
    DitherMode, DsdMode, EqPreset, LivePlaybackSwap, PcmDspChain, PcmPrecisionPolicy,
    PcmRatePolicy, PcmStageSpec, PeqPreset, Playback, PlaybackOptions, PreparedPlayback,
    PreparedPlaybackSettings, ReleasedPlayback,
};
use ddb_cli::Output;
use ddb_core::Control;
use ddb_core::{
    device_profiles::{DsdOutputMode, ResolvedProfile},
    track_eq::TrackEqOverrides,
    CueSourceStamp, LiveRouteIntent, Player,
};
use std::{
    io, mem,
    sync::{mpsc, Arc, Mutex},
};

fn error(reason: &'static str) -> io::Error {
    io::Error::other(reason)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum InitialOwner {
    Pinned,
    OrdinaryDefault,
}

/// Which already selected output may acknowledge release for a handoff.
/// A platform default is a valid old owner, not a permissible new target.
pub(super) fn initial_owner(
    backend: Output,
    options: &PlaybackOptions,
    binding: &OutputBinding,
    profile: &ResolvedProfile,
) -> Option<InitialOwner> {
    if !matches!(binding, OutputBinding::Ordinary) {
        return None;
    }
    if next_pcm_route_is_pinned(backend, options.device.as_deref()) {
        Some(InitialOwner::Pinned)
    } else if options.dsd_mode == DsdMode::Auto
        && !profile.profile().bit_perfect
        && matches!(backend, Output::PipeWire | Output::Alsa)
        && options.device.is_none()
    {
        Some(InitialOwner::OrdinaryDefault)
    } else {
        None
    }
}

/// The selection committed by the playback owner, not proof of an open stream.
/// Future preference saves must use its publishers, not the retired ones.
pub(crate) struct CurrentRoute {
    pub backend: Output,
    pub device: Option<String>,
    pub profile: ResolvedProfile,
    pub pcm: Option<pending_pcm_plan::NextPcmPlan>,
    pub(super) replaygain: Option<pending_replaygain::Publisher>,
    pub(super) dither: Option<pending_dither::Publisher>,
    #[cfg(feature = "dsd")]
    pub dsd_fir: Option<pending_dsd_fir::NextDsdFir>,
}

impl CurrentRoute {
    pub(crate) fn accepts_global_replaygain(&self) -> bool {
        self.replaygain.is_some()
    }

    pub(crate) fn accepts_dither(&self) -> bool {
        self.dither.is_some()
    }
}

/// Capture immediately after the caller durably saves a relevant settings
/// revision. A later Save supersedes it even during a slow backend release.
pub(crate) struct SavedRevision {
    revision: Arc<()>,
    owner: Arc<CurrentRoute>,
}

pub(crate) struct Facts {
    /// The explicitly saved backend; do not substitute the resolution of Auto.
    pub explicit_backend: Option<Output>,
    pub options: PlaybackOptions,
    pub binding: OutputBinding,
    pub profile: ResolvedProfile,
    pub dither: DitherMode,
    pub pcm_rate: PcmRatePolicy,
    pub pcm_precision: PcmPrecisionPolicy,
    pub chain: PcmDspChain,
    pub global_eq: Option<EqPreset>,
    pub track_eq: TrackEqOverrides,
    pub buffering: ddb_plugin_api::PcmBufferPreferences,
    #[cfg(feature = "dsd")]
    pub dsd_pcm_fir: Option<ddb_dsd::PcmPlaybackOptions>,
}

/// A validated unopened library owner and its matching App resources.
pub(crate) struct PreparedRoute {
    saved_revision: Arc<()>,
    audio: Option<PreparedPlayback>,
    abx: abx::PreparedRoute,
    dsp_peq: Option<PeqPreset>,
    signal: SignalReporter,
    profile: ResolvedProfile,
    graphic_eq: TrackEqOverrides,
    global_eq: Option<EqPreset>,
    pcm_control: Option<pending_pcm_plan::Control>,
    replaygain_control: Option<pending_replaygain::Control>,
    dither_control: Option<pending_dither::Control>,
    #[cfg(feature = "dsd")]
    fir_setting: Option<ddb_dsd::PcmPlaybackOptions>,
    #[cfg(feature = "dsd")]
    fir_control: Option<pending_dsd_fir::Control>,
    view: Arc<CurrentRoute>,
}

impl PreparedRoute {
    /// All settings and the canonical logical selection have already been
    /// validated by the caller. No files, registry queries or streams are
    /// opened here; the factory creates only the unopened backend object.
    pub(crate) fn prepare(saved: &SavedRevision, facts: Facts) -> io::Result<Self> {
        let Facts {
            explicit_backend,
            mut options,
            binding,
            profile,
            dither,
            pcm_rate,
            pcm_precision,
            chain,
            global_eq,
            track_eq,
            buffering,
            #[cfg(feature = "dsd")]
            dsd_pcm_fir,
        } = facts;
        let backend = explicit_backend
            .ok_or_else(|| error("Choose a specific output backend before applying it."))?;
        if !matches!(&binding, OutputBinding::Ordinary)
            || !next_pcm_route_is_pinned(backend, options.device.as_deref())
        {
            return Err(error(
                "Choose an exact named output, not a default or an ALSA alias.",
            ));
        }
        let device_profile = profile.profile();
        device_profile.validate()?;
        let expected_dsd = match device_profile.dsd_mode {
            DsdOutputMode::Auto | DsdOutputMode::Pcm => DsdMode::Auto,
            DsdOutputMode::Native => DsdMode::Native,
            DsdOutputMode::Dop => DsdMode::Dop,
        };
        if options.dsd_mode != expected_dsd
            || (expected_dsd == DsdMode::Dop && !profile.dop_allowed())
            || (expected_dsd == DsdMode::Native && backend != Output::Alsa)
            || (backend == Output::Alsa
                && (device_profile.bit_perfect || expected_dsd != DsdMode::Auto)
                && !options
                    .device
                    .as_deref()
                    .is_some_and(|id| id.starts_with("hw:")))
        {
            return Err(error("This exact output or raw DSD mode is not authorized by the selected device profile."));
        }
        let bit_perfect = device_profile.bit_perfect;
        let ordinary = !bit_perfect && options.dsd_mode == DsdMode::Auto;
        #[cfg(feature = "dsd")]
        if dsd_pcm_fir.is_some_and(|fir| {
            !matches!(fir.divisor, 8 | 16 | 32)
                || !(24_000..=50_000).contains(&fir.cutoff_hz)
                || !(0.0..=6.0).contains(&fir.gain_db)
        }) {
            return Err(error("The saved DSD-to-PCM filter is invalid."));
        }
        let peq = device_profile.peq.as_ref().map(peq_preset);
        if let Some(preset) = &peq {
            preset.validate()?;
        }
        if chain.stages().iter().any(|stage| {
            matches!(stage, PcmStageSpec::ParametricEq(preset) if Some(preset) != peq.as_ref())
        }) {
            return Err(error("The prepared PCM rack does not match the selected device profile."));
        }
        if backend == Output::Null {
            options.device = Some("null".into());
        }
        let settings = PreparedPlaybackSettings {
            pcm_rate,
            pcm_precision,
            format_preroll_ms: u32::from(device_profile.pre_roll_ms),
            bit_perfect,
            dither,
            pcm_dsp_chain: chain,
            pcm_buffering: buffering,
            graphic_equalizer: global_eq,
        };
        let (output, recovery) =
            controlled_playback_output(backend, &options, bit_perfect, binding.clone())?;
        let audio = PreparedPlayback::prepare(options.clone(), settings, || Ok(output))
            .map_err(io::Error::other)?
            .with_output_recovery(recovery);
        let abx = abx::PreparedRoute::prepare(backend, &options, binding, bit_perfect, peq.clone());
        let signal = SignalReporter::new(backend, options.dsd_mode, options.device.clone());
        let (pcm, pcm_control) = if ordinary {
            let (publisher, control) =
                pending_pcm_plan::channel(pending_pcm_plan::PcmFormatRequest {
                    rate: pcm_rate,
                    precision: pcm_precision,
                });
            (Some(publisher), Some(control))
        } else {
            (None, None)
        };
        #[cfg(feature = "dsd")]
        let (dsd_fir, fir_control) = if ordinary {
            let (publisher, control) = pending_dsd_fir::channel(&Ok(dsd_pcm_fir));
            (Some(publisher), Some(control))
        } else {
            (None, None)
        };
        let (replaygain, replaygain_control) = if ordinary {
            pending_replaygain::global_fallback(&profile)
        } else {
            (None, None)
        };
        let (dither, dither_control) = if ordinary {
            let (publisher, control) = pending_dither::channel(dither);
            (Some(publisher), Some(control))
        } else {
            (None, None)
        };
        let current_profile = profile.clone();
        Ok(Self {
            saved_revision: saved.revision.clone(),
            audio: Some(audio),
            abx,
            dsp_peq: peq,
            signal,
            profile,
            graphic_eq: track_eq,
            global_eq,
            pcm_control,
            replaygain_control,
            dither_control,
            #[cfg(feature = "dsd")]
            fir_setting: dsd_pcm_fir,
            #[cfg(feature = "dsd")]
            fir_control,
            view: Arc::new(CurrentRoute {
                backend,
                device: options.device,
                profile: current_profile,
                pcm,
                replaygain,
                dither,
                #[cfg(feature = "dsd")]
                dsd_fir,
            }),
        })
    }
}

pub(crate) type ApplyReply = Result<Arc<CurrentRoute>, String>;

enum ApplyIntent {
    Stopped(u64),
    Live(Box<LiveIntent>),
}

struct LiveIntent {
    receipt: LiveRouteIntent,
    decoder: Box<dyn ddb_plugin_api::Decoder>,
    stamp: CueSourceStamp,
    replaygain: Option<ddb_dsp::ReplayGainAdjustment>,
    graphic_eq: Option<EqPreset>,
}

enum StagedOwner<'a> {
    Stopped(ReleasedPlayback<'a>),
    Live(Box<LivePlaybackSwap<'a>>),
}

struct Proposal {
    saved: Arc<()>,
    owner: Arc<CurrentRoute>,
    attempt: Arc<()>,
    intent: ApplyIntent,
    prepared: PreparedRoute,
}

struct Request {
    proposal: Proposal,
    reply: mpsc::SyncSender<ApplyReply>,
}

struct Shared {
    saved: Arc<()>,
    owner: Arc<CurrentRoute>,
    latest_attempt: Option<Arc<()>>,
    pending: Option<Request>,
    closed: bool,
}

impl Shared {
    fn allows(&self, saved: &Arc<()>, owner: &Arc<CurrentRoute>, attempt: &Arc<()>) -> bool {
        !self.closed
            && Arc::ptr_eq(&self.saved, saved)
            && Arc::ptr_eq(&self.owner, owner)
            && self
                .latest_attempt
                .as_ref()
                .is_some_and(|latest| Arc::ptr_eq(latest, attempt))
    }
}

#[derive(Clone)]
pub(crate) struct Publisher(Arc<Mutex<Shared>>);

pub(super) struct Worker(Arc<Mutex<Shared>>);

pub(super) fn channel(initial: CurrentRoute) -> (Publisher, Worker) {
    let shared = Arc::new(Mutex::new(Shared {
        saved: Arc::new(()),
        owner: Arc::new(initial),
        latest_attempt: None,
        pending: None,
        closed: false,
    }));
    (Publisher(shared.clone()), Worker(shared))
}

fn reject(request: Option<Request>, why: &'static str) {
    if let Some(request) = request {
        let _ = request.reply.try_send(Err(why.into()));
    }
}

impl Publisher {
    pub(crate) fn current(&self) -> io::Result<Arc<CurrentRoute>> {
        let shared = self
            .0
            .lock()
            .map_err(|_| error("Audio route state is unavailable."))?;
        Ok(shared.owner.clone())
    }

    /// Only the serialized, successful Preferences Save may publish here.
    /// Capture the running owner before Save; an intervening handoff, even
    /// back to the same backend/name, cannot target the new owner.
    pub(crate) fn publish_replaygain(
        &self,
        owner: &Arc<CurrentRoute>,
        target: Option<ReplayPreferences>,
    ) -> io::Result<pending_replaygain::Publication> {
        let shared = self
            .0
            .lock()
            .map_err(|_| error("Audio route state is unavailable."))?;
        if shared.closed || !Arc::ptr_eq(&shared.owner, owner) {
            return Err(error(
                "The running output changed; the saved global ReplayGain was not queued.",
            ));
        }
        let publisher = shared.owner.replaygain.as_ref().ok_or_else(|| {
            if shared.owner.profile.is_exact_profile() {
                error("The exact device profile owns ReplayGain for this output.")
            } else {
                error("Global ReplayGain requires an applied named ordinary output.")
            }
        })?;
        // Route -> ReplayGain. No Core call or audio operation here.
        publisher.publish(target)
    }

    /// Only a saved setting for this actual owner may enter its mailbox.
    /// None cancels a pending proposal, while Some(Off) requests no dither.
    pub(crate) fn publish_dither(
        &self,
        owner: &Arc<CurrentRoute>,
        target: Option<DitherMode>,
    ) -> io::Result<pending_dither::Publication> {
        let shared = self
            .0
            .lock()
            .map_err(|_| error("Audio route state is unavailable."))?;
        if shared.closed || !Arc::ptr_eq(&shared.owner, owner) {
            return Err(error(
                "The running output changed; saved dither was not queued.",
            ));
        }
        let publisher = shared.owner.dither.as_ref().ok_or_else(|| {
            error("Live dither settings require an applied named ordinary output.")
        })?;
        // Route -> Dither. Neither side calls audio, Core or settings I/O.
        publisher.publish(target)
    }

    /// Revoke the current offer BEFORE any potentially relevant disk write.
    /// An already claimed revision also fails the worker's final gate.
    /// A failed save does not re-enable old work or change the live owner.
    pub(crate) fn invalidate_saved(&self) -> io::Result<()> {
        let pending = {
            let mut shared = self
                .0
                .lock()
                .map_err(|_| error("Audio route state is unavailable."))?;
            if shared.closed {
                return Err(error("The playback worker is closed."));
            }
            shared.saved = Arc::new(());
            shared.latest_attempt = None;
            shared.pending.take()
        };
        reject(
            pending,
            "The output settings are being changed; apply the saved settings again.",
        );
        Ok(())
    }

    /// After revoking the old offer, mint a new offer only after durable
    /// Save (or explicitly recovering the still-current saved document).
    /// Does not change the actual live route identity.
    pub(crate) fn is_current_saved(&self, saved: &SavedRevision) -> bool {
        self.0
            .lock()
            .is_ok_and(|shared| Arc::ptr_eq(&shared.saved, &saved.revision))
    }

    pub(crate) fn mark_saved(&self) -> io::Result<SavedRevision> {
        let (saved, pending) = {
            let mut shared = self
                .0
                .lock()
                .map_err(|_| error("Audio route state is unavailable."))?;
            if shared.closed {
                return Err(error("The playback worker is closed."));
            }
            shared.saved = Arc::new(());
            shared.latest_attempt = None;
            let saved = SavedRevision {
                revision: shared.saved.clone(),
                owner: shared.owner.clone(),
            };
            (saved, shared.pending.take())
        };
        reject(
            pending,
            "The saved output settings changed; apply the latest settings instead.",
        );
        Ok(saved)
    }

    /// Explicit Apply on a background file worker. Pass the Core stopped
    /// epoch sampled for this Apply, not the earlier Save epoch.
    /// Do not synchronously wait while holding the Files or Settings writer lock.
    pub(crate) fn request(
        &self,
        saved: &SavedRevision,
        stopped_epoch: u64,
        prepared: PreparedRoute,
    ) -> io::Result<mpsc::Receiver<ApplyReply>> {
        self.request_with_intent(saved, ApplyIntent::Stopped(stopped_epoch), prepared)
    }

    /// Capture and open the held occurrence on the file/control worker, not
    /// on the audio producer. The route worker validates against its exact
    /// currently opened file descriptor before relinquishing the sink.
    pub(crate) fn request_current(
        &self,
        saved: &SavedRevision,
        player: &Player,
        prepared: PreparedRoute,
    ) -> io::Result<mpsc::Receiver<ApplyReply>> {
        let snapshot = player.snapshot();
        if snapshot.playing.is_none() {
            return self.request(saved, snapshot.playhead.epoch, prepared);
        }
        let receipt = player
            .capture_live_route_intent()
            .ok_or_else(|| error("This playback state cannot switch outputs safely."))?;
        let track = snapshot
            .playing
            .as_ref()
            .filter(|track| {
                snapshot.playhead.epoch == receipt.epoch()
                    && snapshot.playhead.entry == Some(receipt.entry())
                    && &track.key == receipt.key()
            })
            .ok_or_else(|| error("The playing occurrence changed before route preparation."))?;
        let (decoder, seekable, metadata) = super::open_with_metadata(track, true)?;
        let metadata = metadata
            .filter(|metadata| seekable && metadata.is_file())
            .ok_or_else(|| error("Active output switching requires a seekable local file."))?;
        let stamp = CueSourceStamp::from_open_metadata(&metadata)?;
        let limiter = prepared.audio.as_ref().is_some_and(PreparedPlayback::configured_pcm_limiter);
        let replaygain = ReplayPreferences::from(prepared.profile.profile().replaygain)
            .for_plan(snapshot.shuffle, limiter)
            .map(|setting| setting.resolve(&track.tags));
        let graphic_eq = prepared.graphic_eq.get(&track.key).map(|over| match over {
            ddb_core::track_eq::TrackEqOverride::Off => EqPreset::default(),
            ddb_core::track_eq::TrackEqOverride::Preset(preset) => {
                crate::dsp_settings::eq_preset(preset)
            }
        });
        if !player.validate_live_route_intent(&receipt) {
            return Err(error("Playback changed while preparing the new output."));
        }
        self.request_with_intent(
            saved,
            ApplyIntent::Live(Box::new(LiveIntent {
                receipt,
                decoder,
                stamp,
                replaygain,
                graphic_eq,
            })),
            prepared,
        )
    }

    fn request_with_intent(
        &self,
        saved: &SavedRevision,
        intent: ApplyIntent,
        prepared: PreparedRoute,
    ) -> io::Result<mpsc::Receiver<ApplyReply>> {
        let (reply, received) = mpsc::sync_channel(1);
        let replaced = {
            let mut shared = self
                .0
                .lock()
                .map_err(|_| error("Audio route state is unavailable."))?;
            if shared.closed {
                return Err(error("The playback worker is closed."));
            }
            if !Arc::ptr_eq(&shared.saved, &saved.revision)
                || !Arc::ptr_eq(&shared.owner, &saved.owner)
                || !Arc::ptr_eq(&prepared.saved_revision, &saved.revision)
            {
                return Err(error(
                    "The saved or current output changed; review Sound and apply again.",
                ));
            }
            let attempt = Arc::new(());
            shared.latest_attempt = Some(attempt.clone());
            shared.pending.replace(Request {
                proposal: Proposal {
                    saved: saved.revision.clone(),
                    owner: saved.owner.clone(),
                    attempt,
                    intent,
                    prepared,
                },
                reply,
            })
        };
        reject(replaced, "A newer Apply replaced this output request.");
        Ok(received)
    }
}

pub(super) struct Running<'a> {
    pub audio: &'a mut Playback,
    pub source_metadata: Option<&'a std::fs::Metadata>,
    pub signal: &'a mut SignalReporter,
    pub profile: &'a mut ResolvedProfile,
    pub replaygain: &'a mut ReplayPreferences,
    pub replaygain_control: &'a mut Option<pending_replaygain::Control>,
    pub dither_control: &'a mut Option<pending_dither::Control>,
    pub graphic_eq: &'a mut TrackEqOverrides,
    pub global_eq: &'a mut Option<EqPreset>,
    pub pcm_error: &'a mut Option<String>,
    pub dsp_error: &'a mut Option<String>,
    pub legacy_width: &'a mut Option<crate::preferences::NextPcmWidening>,
    pub pcm_control: &'a mut Option<pending_pcm_plan::Control>,
    #[cfg(feature = "dsd")]
    pub fir_setting: &'a mut io::Result<Option<ddb_dsd::PcmPlaybackOptions>>,
    #[cfg(feature = "dsd")]
    pub fir_control: &'a mut Option<pending_dsd_fir::Control>,
    pub abx: &'a mut Option<abx::Worker>,
    pub dsp: &'a mut Option<dsp_live::Worker>,
}

impl Worker {
    fn take(&self) -> Option<Request> {
        self.0.try_lock().ok()?.pending.take()
    }

    pub(super) fn reject_pending(&self, reason: &'static str) {
        reject(self.take(), reason);
    }

    pub(super) fn pulse(&self, player: &Player, running: Running<'_>) {
        let Some(request) = self.take() else { return };
        let Request { proposal, reply } = request;
        let result = self.apply(player, running, proposal);
        let _ = reply.try_send(result.map_err(|e| e.to_string()));
    }

    fn apply(
        &self,
        player: &Player,
        running: Running<'_>,
        proposal: Proposal,
    ) -> io::Result<Arc<CurrentRoute>> {
        let Proposal {
            saved,
            owner,
            attempt,
            intent,
            mut prepared,
        } = proposal;
        {
            let shared = self
                .0
                .lock()
                .map_err(|_| error("Audio route state is unavailable."))?;
            if !shared.allows(&saved, &owner, &attempt) {
                return Err(error("A newer output request superseded this Apply."));
            }
        }
        // This preflight cannot cancel an ABX comparison or any queued work.
        let (abx, abx_revision) = match running.abx.as_mut() {
            Some(worker) => {
                let revision = worker.route_revision().map_err(io::Error::other)?;
                {
                    let _idle_check = worker
                        .confirm_idle_route(&revision)
                        .map_err(io::Error::other)?;
                }
                (worker, revision)
            }
            None => {
                return Err(error(
                    "The ABX route owner is unavailable; no output was changed.",
                ))
            }
        };
        let mut stopped_intent = None;
        let mut live_intent = None;
        let mut staged = Some(match intent {
            ApplyIntent::Stopped(epoch) => {
                stopped_intent = Some(player.capture_stopped_output_intent(epoch)?);
                StagedOwner::Stopped(
                    running
                        .audio
                        .confirm_stopped_release()
                        .map_err(io::Error::other)?,
                )
            }
            ApplyIntent::Live(intent) => {
                let LiveIntent { receipt, decoder, stamp, replaygain, graphic_eq } = *intent;
                if !player.validate_live_route_intent(&receipt)
                    || running
                        .source_metadata
                        .and_then(|value| CueSourceStamp::from_open_metadata(value).ok())
                        .as_ref()
                        != Some(&stamp)
                {
                    return Err(error(
                        "The active source or playback intent changed before the output switch.",
                    ));
                }
                let candidate = prepared
                    .audio
                    .take()
                    .ok_or_else(|| error("Missing prepared output."))?;
                let live = running
                    .audio
                    .stage_live_output(candidate, decoder, replaygain, graphic_eq)
                    .map_err(io::Error::other)?;
                live_intent = Some(receipt);
                StagedOwner::Live(Box::new(live))
            }
        });
        let mut prepared = Some(prepared);
        // Locks are acquired only after staging; if any receipt fails, drop
        // them before rolling the old device back at its retained cursor.
        let result = (|| {
            let mut shared = self
                .0
                .lock()
                .map_err(|_| error("Audio route state is unavailable."))?;
            if !shared.allows(&saved, &owner, &attempt) {
                return Err(error("A newer output request superseded this Apply."));
            }
            let abx_edit = abx
                .confirm_idle_route(&abx_revision)
                .map_err(io::Error::other)?;
            let dsp_edit = running
                .dsp
                .as_mut()
                .map(dsp_live::Worker::lock_route_edit)
                .transpose()?;
            let install = || {
                let mut next = prepared.take()?;
                let audio = match staged.take()? {
                    StagedOwner::Stopped(released) => released.install(next.audio.take()?),
                    StagedOwner::Live(live) => live.install(),
                };
                let replaygain = ReplayPreferences::from(next.profile.profile().replaygain);
                *running.replaygain = replaygain;
                *running.global_eq = next.global_eq;
                let view = next.view.clone();
                let prior_view = mem::replace(&mut shared.owner, next.view);
                let (dsp, unused_peq) = match dsp_edit {
                    Some(permit) => (
                        Some(permit.install(
                            next.dsp_peq,
                            next.profile.profile().bit_perfect || next.signal.mode != DsdMode::Auto,
                        )),
                        None,
                    ),
                    None => (None, next.dsp_peq),
                };
                #[cfg(feature = "dsd")]
                let fir = (
                    mem::replace(running.fir_setting, Ok(next.fir_setting)),
                    mem::replace(running.fir_control, next.fir_control),
                );
                #[cfg(not(feature = "dsd"))]
                let fir = ();
                let retired = (
                    audio,
                    next.saved_revision,
                    prior_view,
                    mem::replace(running.signal, next.signal),
                    mem::replace(running.profile, next.profile),
                    mem::replace(running.graphic_eq, next.graphic_eq),
                    running.pcm_error.take(),
                    running.dsp_error.take(),
                    running.legacy_width.take(),
                    mem::replace(running.pcm_control, next.pcm_control),
                    fir,
                    unused_peq,
                    dsp,
                    // A new route owns new desired/admitted state, even when
                    // its logical backend and device name match the old route.
                    mem::replace(running.replaygain_control, next.replaygain_control),
                    mem::replace(running.dither_control, next.dither_control),
                    // ABX capabilities update last; its previous slot is moved out.
                    abx_edit.install(next.abx),
                );
                Some((view, retired))
            };
            if let Some(intent) = stopped_intent {
                intent.commit(install)
            } else if let Some(intent) = &live_intent {
                Ok(player.with_live_route_intent(intent, install).flatten())
            } else {
                Err(error(
                    "The output switch was not authorized by the current playback intent.",
                ))
            }
        })();
        if let Some(StagedOwner::Live(swap)) = staged.take() {
            swap.rollback().map_err(io::Error::other)?;
        }
        let (view, retired) =
            result?.ok_or_else(|| error("The prepared output is unavailable."))?;
        drop(retired);
        Ok(view)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let pending = self.0.lock().ok().and_then(|mut shared| {
            shared.closed = true;
            shared.pending.take()
        });
        reject(
            pending,
            "The playback worker closed before applying the output.",
        );
    }
}

#[cfg(all(test, feature = "null-output"))]
mod tests {
    use super::*;
    use ddb_core::{
        config::Preferences,
        device_profiles::{DeviceProfiles, OutputBackend},
        Command, Control,
    };
    use ddb_gtk4::abx_control::AbxControl;
    use ddb_plugin_api::{AudioOutput, OutputDevice, OutputError, Render, WireFormat};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct OldOutput {
        player: Arc<Player>,
        stops: Arc<AtomicUsize>,
        race: Arc<AtomicBool>,
        fail_stop: AtomicBool,
    }

    impl AudioOutput for OldOutput {
        fn devices(&mut self) -> Result<Vec<OutputDevice>, OutputError> {
            panic!("route Apply must not enumerate devices");
        }
        fn open(&mut self, _: Option<&str>, _: WireFormat) -> Result<(), OutputError> {
            panic!("route Apply must not open the old endpoint");
        }
        fn start(&mut self, _: Box<dyn Render>) -> Result<(), OutputError> {
            panic!("route Apply must not start playback");
        }
        fn set_active(&mut self, _: bool) -> Result<(), OutputError> {
            panic!("route Apply must not activate playback");
        }
        fn delay_frames(&self) -> u64 {
            0
        }
        fn drain(&mut self) -> Result<(), OutputError> {
            panic!("route Apply is not a playback drain");
        }
        fn stop(&mut self) -> Result<(), OutputError> {
            self.stops.fetch_add(1, Ordering::Relaxed);
            if self.fail_stop.swap(false, Ordering::AcqRel) {
                return Err(OutputError::Busy(
                    "synthetic default did not release".into(),
                ));
            }
            if self.race.swap(false, Ordering::AcqRel) {
                assert!(
                    self.player.try_command(Command::Stop).is_ok(),
                    "output stop must happen outside Core's lock"
                );
            }
            Ok(())
        }
        fn poll_error(&mut self) -> Option<OutputError> {
            None
        }
    }

    fn profile() -> io::Result<ResolvedProfile> {
        DeviceProfiles::default()
            .resolve(OutputBackend::Null, None, &Preferences::default())
            .map_err(io::Error::other)
    }

    fn null_route(saved: &SavedRevision) -> io::Result<PreparedRoute> {
        PreparedRoute::prepare(
            saved,
            Facts {
                explicit_backend: Some(Output::Null),
                options: PlaybackOptions::default(),
                binding: OutputBinding::Ordinary,
                profile: profile()?,
                dither: DitherMode::Tpdf,
                pcm_rate: PcmRatePolicy::Fixed(96_000),
                pcm_precision: Default::default(),
                chain: PcmDspChain::default(),
                global_eq: None,
                track_eq: TrackEqOverrides::default(),
                buffering: ddb_plugin_api::PcmBufferPreferences::default(),
                #[cfg(feature = "dsd")]
                dsd_pcm_fir: Some(ddb_dsd::PcmPlaybackOptions {
                    divisor: 32,
                    cutoff_hz: 24_000,
                    gain_db: 1.0,
                }),
            },
        )
    }

    #[test]
    fn system_default_is_only_an_old_ordinary_owner() -> io::Result<()> {
        let profile = profile()?;
        for backend in [Output::PipeWire, Output::Alsa] {
            let mut options = PlaybackOptions::default();
            assert_eq!(
                initial_owner(backend, &options, &OutputBinding::Ordinary, &profile),
                Some(InitialOwner::OrdinaryDefault)
            );
            assert!(!next_pcm_route_is_pinned(backend, None));
            for id in ["default", "sysdefault", "auto", "hw:0,0"] {
                options.device = Some(id.into());
                assert_eq!(
                    initial_owner(backend, &options, &OutputBinding::Ordinary, &profile),
                    None
                );
            }
            options.device = None;
            options.dsd_mode = DsdMode::Native;
            assert_eq!(
                initial_owner(backend, &options, &OutputBinding::Ordinary, &profile),
                None
            );
        }
        Ok(())
    }

    #[test]
    fn default_output_must_release_at_the_exact_stop_before_switching() -> io::Result<()> {
        let player = Arc::new(Player::new());
        let tab = player.snapshot().active.unwrap();
        let track = ddb_playlist::uri_track("/synthetic/exact.flac");
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![track.clone(), track],
        })?;
        let rows = player.snapshot().tabs[0].entries.clone();
        player.apply(Command::Select {
            tab,
            entries: vec![rows[1].id],
        })?;
        player.enqueue(&[rows[0].id, rows[1].id])?;
        player.apply(Command::Stop)?;

        let stops = Arc::new(AtomicUsize::new(0));
        let race = Arc::new(AtomicBool::new(true));
        let options = PlaybackOptions::default();
        let mut audio = Playback::new(
            Box::new(OldOutput {
                player: player.clone(),
                stops: stops.clone(),
                race,
                fail_stop: AtomicBool::new(true),
            }),
            options.clone(),
        );
        let mut signal = SignalReporter::new(Output::Alsa, DsdMode::Auto, None);
        let (bridge, abx) = abx::connect(
            player.clone(),
            Arc::default(),
            Output::Alsa,
            &options,
            OutputBinding::Ordinary,
            false,
            None,
        );
        let mut abx = Some(abx);
        let mut dsp = None;
        let mut resolved = profile()?;
        let mut replaygain = ReplayPreferences::from(resolved.profile().replaygain);
        let mut graphic_eq = TrackEqOverrides::default();
        let mut global_eq = None;
        let mut pcm_error = None;
        let mut dsp_error = None;
        let mut legacy_width = None;
        let mut pcm_control = None;
        #[cfg(feature = "dsd")]
        let mut fir_setting = Ok(None);
        #[cfg(feature = "dsd")]
        let mut fir_control = None;
        let mut replaygain_control = None;
        let mut dither_control = None;
        let (publisher, worker) = channel(CurrentRoute {
            backend: Output::Alsa,
            device: None,
            profile: resolved.clone(),
            pcm: None,
            replaygain: None,
            dither: None,
            #[cfg(feature = "dsd")]
            dsd_fir: None,
        });
        let initial = publisher.current()?;
        assert!(initial.device.is_none());
        assert!(initial.pcm.is_none());
        #[cfg(feature = "dsd")]
        assert!(initial.dsd_fir.is_none());
        assert!(!initial.accepts_global_replaygain());
        assert!(publisher.publish_replaygain(&initial, None).is_err());
        assert!(!initial.accepts_dither());
        assert!(publisher
            .publish_dither(&initial, Some(DitherMode::Tpdf))
            .is_err());
        let saved = publisher.mark_saved()?;
        let mut pulse = || {
            worker.pulse(
                &player,
                Running {
                    audio: &mut audio,
                    source_metadata: None,
                    signal: &mut signal,
                    profile: &mut resolved,
                    replaygain: &mut replaygain,
                    replaygain_control: &mut replaygain_control,
                    dither_control: &mut dither_control,
                    graphic_eq: &mut graphic_eq,
                    global_eq: &mut global_eq,
                    pcm_error: &mut pcm_error,
                    dsp_error: &mut dsp_error,
                    legacy_width: &mut legacy_width,
                    pcm_control: &mut pcm_control,
                    #[cfg(feature = "dsd")]
                    fir_setting: &mut fir_setting,
                    #[cfg(feature = "dsd")]
                    fir_control: &mut fir_control,
                    abx: &mut abx,
                    dsp: &mut dsp,
                },
            )
        };

        let paused = publisher.request(
            &saved,
            player.snapshot().playhead.epoch,
            null_route(&saved)?,
        )?;
        player.apply(Command::PlayEntry(rows[1].id))?;
        player.apply(Command::Pause)?;
        pulse();
        assert!(paused.try_recv().map_err(io::Error::other)?.is_err());
        assert_eq!(stops.load(Ordering::Relaxed), 0);
        assert!(Arc::ptr_eq(&publisher.current()?, &initial));
        player.apply(Command::Stop)?;

        let refused = publisher.request(
            &saved,
            player.snapshot().playhead.epoch,
            null_route(&saved)?,
        )?;
        pulse();
        assert!(refused.try_recv().map_err(io::Error::other)?.is_err());
        assert_eq!(stops.load(Ordering::Relaxed), 1);
        assert!(Arc::ptr_eq(&publisher.current()?, &initial));

        let queued = publisher.request(
            &saved,
            player.snapshot().playhead.epoch,
            null_route(&saved)?,
        )?;
        pulse();
        assert!(queued.try_recv().map_err(io::Error::other)?.is_err());
        assert_eq!(stops.load(Ordering::Relaxed), 2);
        assert!(Arc::ptr_eq(&publisher.current()?, &initial));
        assert!(matches!(
            bridge.capabilities(),
            Err(reason) if reason == "Choose an explicit ALSA hw: device before comparing"
        ));

        let latest = publisher.mark_saved()?;
        let pending = publisher.request(
            &latest,
            player.snapshot().playhead.epoch,
            null_route(&latest)?,
        )?;
        publisher.invalidate_saved()?;
        assert!(pending.try_recv().map_err(io::Error::other)?.is_err());
        assert!(publisher
            .request(
                &latest,
                player.snapshot().playhead.epoch,
                null_route(&latest)?
            )
            .is_err());
        assert!(Arc::ptr_eq(&publisher.current()?, &initial));
        let stale_recipe = null_route(&latest)?;
        let latest = publisher.mark_saved()?;
        assert!(publisher
            .request(&latest, player.snapshot().playhead.epoch, stale_recipe)
            .is_err());
        assert_eq!(stops.load(Ordering::Relaxed), 2);
        let before = player.snapshot();
        let applied = publisher.request(&latest, before.playhead.epoch, null_route(&latest)?)?;
        pulse();
        let active = applied
            .try_recv()
            .map_err(io::Error::other)?
            .map_err(io::Error::other)?;
        assert!(Arc::ptr_eq(&publisher.current()?, &active));
        assert_eq!(active.backend, Output::Null);
        assert_eq!(active.device.as_deref(), Some("null"));
        assert!(active.pcm.is_some());
        assert!(active.accepts_global_replaygain());
        assert!(publisher.publish_replaygain(&initial, None).is_err());
        assert_eq!(
            publisher.publish_replaygain(&active, None)?,
            pending_replaygain::Publication::Current
        );
        #[cfg(feature = "dsd")]
        assert!(active.dsd_fir.is_some());
        assert!(bridge.capabilities().map_err(io::Error::other)?.null_output);
        assert_eq!(stops.load(Ordering::Relaxed), 3);
        assert_eq!(player.snapshot(), before);
        assert_eq!(audio.negotiated_format(), None);
        assert!(active.accepts_dither());
        assert!(publisher.publish_dither(&initial, None).is_err());
        assert_eq!(
            publisher.publish_dither(&active, Some(DitherMode::NoiseShaped))?,
            pending_dither::Publication::Deferred
        );
        assert_eq!(
            audio.dither_mode(),
            DitherMode::Tpdf,
            "publication alone is not activation"
        );
        assert_eq!(
            publisher.publish_dither(&active, None)?,
            pending_dither::Publication::Current
        );
        assert_eq!(signal.backend, Output::Null);
        assert!(signal.last.is_none());
        assert_eq!(resolved, active.profile);
        #[cfg(feature = "dsd")]
        assert_eq!(fir_setting?.unwrap().gain_db, 1.0);
        Ok(())
    }
}
