//! Tie the existing Sound controls to a single exact saved output proposal.
//! Preparation is done by FileControl on a non-UI worker, never on the RT path.

use crate::{
    dsp_settings,
    output_binding::OutputBinding,
    playback::route::{CurrentRoute, Facts, PreparedRoute, Publisher, SavedRevision},
    preferences::{self, DspApplyEffect, SavedSoundTarget},
};
use ddb_cli::Output;
use ddb_core::{
    config::Preferences, device_profiles::ResolvedProfile, Control, PlaybackStatus, Player,
};
use ddb_gtk4::files::{AudioBackend, DeviceProfileSaveEffect, OutputApplyStatus, SavedOutputOffer};
use std::{
    io,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
};

fn unavailable(reason: &'static str) -> io::Error {
    io::Error::other(reason)
}

fn model(backend: Output) -> AudioBackend {
    match backend {
        Output::PipeWire => AudioBackend::PipeWire,
        Output::Alsa => AudioBackend::Alsa,
        Output::Null => AudioBackend::Null,
    }
}

fn logical_device(backend: Output, device: Option<&str>) -> Option<&str> {
    if backend == Output::Null && device.is_none() {
        Some("null")
    } else {
        device
    }
}

fn same_endpoint(current: &CurrentRoute, target: &SavedSoundTarget) -> bool {
    current.backend == target.backend
        && logical_device(current.backend, current.device.as_deref())
            == Some(target.device.as_str())
}

fn exact_profile_changed(current: &CurrentRoute, target: &SavedSoundTarget) -> bool {
    (current.profile.is_exact_profile() || target.profile.is_exact_profile())
        && current.profile != target.profile
}

fn recipe_uses_external_impulse(prefs: &Preferences) -> bool {
    use dsp_settings::{Rack, RackStage, Settings};
    Settings::load(prefs).fir_wav.is_some()
        && !Rack::load(prefs)
            .is_ok_and(|rack| rack.is_some_and(|rack| !rack.stages().contains(&RackStage::Fir)))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OfferKind {
    Output,
    NamedDsp,
}

struct Pending {
    offer: SavedOutputOffer,
    revision: SavedRevision,
    profile: ResolvedProfile,
    preferences: Arc<Preferences>,
    kind: OfferKind,
}

struct Applied {
    owner: Arc<CurrentRoute>,
    preferences: Arc<Preferences>,
    // A later relevant write may change live DSP or invalidate the exact
    // saved recipe, without changing which audio owner is installed.
    dsp_receipt_current: bool,
}

#[derive(Default)]
struct Offers {
    ticket: u64,
    pending: Option<Arc<Pending>>,
    applied: Option<Applied>,
}

pub(crate) struct OutputHandoff {
    publisher: Publisher,
    initial: Arc<CurrentRoute>,
    offers: Mutex<Offers>,
}

impl OutputHandoff {
    pub(crate) fn new(publisher: Publisher) -> io::Result<Self> {
        Ok(Self {
            initial: publisher.current()?,
            publisher,
            offers: Mutex::default(),
        })
    }

    fn offers(&self) -> io::Result<MutexGuard<'_, Offers>> {
        self.offers
            .lock()
            .map_err(|_| unavailable("Saved output control is unavailable."))
    }

    pub(crate) fn is_initial(&self) -> bool {
        self.publisher
            .current()
            .is_ok_and(|current| Arc::ptr_eq(&current, &self.initial))
    }

    pub(crate) fn live_selection(
        &self,
    ) -> io::Result<(Arc<CurrentRoute>, Option<Arc<Preferences>>)> {
        let current = self.publisher.current()?;
        let prefs = self
            .offers()?
            .applied
            .as_ref()
            .filter(|applied| Arc::ptr_eq(&applied.owner, &current))
            .map(|applied| applied.preferences.clone());
        Ok((current, prefs))
    }

    pub(crate) fn publish_replaygain(
        &self,
        owner: &Arc<CurrentRoute>,
        target: Option<preferences::ReplayPreferences>,
    ) -> io::Result<crate::playback::pending_replaygain::Publication> {
        self.publisher.publish_replaygain(owner, target)
    }

    pub(crate) fn publish_dither(
        &self,
        owner: &Arc<CurrentRoute>,
        target: Option<ddb_audio::DitherMode>,
    ) -> io::Result<crate::playback::pending_dither::Publication> {
        self.publisher.publish_dither(owner, target)
    }

    /// Run before a potentially relevant preferences commit. Neither an
    /// in-flight old preparation nor an old saved ticket may cross the write.
    pub(crate) fn invalidate(&self) -> io::Result<()> {
        self.publisher.invalidate_saved()?;
        let mut state = self.offers()?;
        let stale = state.pending.take();
        if let Some(applied) = &mut state.applied {
            applied.dsp_receipt_current = false;
        }
        drop(state);
        drop(stale);
        Ok(())
    }

    /// Publish only a documented, already-saved selection. Existing options
    /// on the same selected route are handled by their own live consumers.
    pub(crate) fn offer_saved(&self, prefs: &Preferences) -> io::Result<bool> {
        let Some(target) = preferences::saved_sound_target(prefs)? else {
            return Ok(false);
        };
        let current = self.publisher.current()?;
        if same_endpoint(&current, &target) && !exact_profile_changed(&current, &target) {
            return Ok(false);
        }
        self.offer(prefs, target, &current, OfferKind::Output)
            .map(|effect| effect == DspApplyEffect::ApplyAfterStop)
    }

    /// A named preset may offer the already selected endpoint, but never
    /// selects or substitutes a different device for that preset.
    pub(crate) fn offer_saved_dsp(
        &self,
        prefs: &Preferences,
        owner: &Arc<CurrentRoute>,
    ) -> io::Result<DspApplyEffect> {
        let Some(target) = preferences::saved_sound_target(prefs)? else {
            return Ok(DspApplyEffect::StoredOnly);
        };
        if !same_endpoint(owner, &target) || exact_profile_changed(owner, &target) {
            // Preserve a separate durable Sound selection/profile offer with
            // its original destination. It is not a live DSP receipt.
            if Arc::ptr_eq(&self.publisher.current()?, owner) {
                let _ = self.offer(prefs, target, owner, OfferKind::Output)?;
            }
            return Ok(DspApplyEffect::StoredOnly);
        }
        self.offer(prefs, target, owner, OfferKind::NamedDsp)
    }

    fn offer(
        &self,
        prefs: &Preferences,
        target: SavedSoundTarget,
        owner: &Arc<CurrentRoute>,
        kind: OfferKind,
    ) -> io::Result<DspApplyEffect> {
        // The document pins a FIR path, not the bytes that may now occupy it.
        // A repeated preset Apply with an active external impulse can offer
        // a fresh cold compilation instead of claiming those bytes are live.
        let may_reuse_dsp_receipt =
            kind == OfferKind::NamedDsp && !recipe_uses_external_impulse(prefs);
        let mut state = self.offers()?;
        if !Arc::ptr_eq(&self.publisher.current()?, owner) {
            return Ok(DspApplyEffect::StoredOnly);
        }
        // Re-saving the same durable document must not cancel an existing
        // exact request or mint a new ticket.
        if state
            .pending
            .as_ref()
            .is_some_and(|old| old.kind == kind && *old.preferences == *prefs)
        {
            return Ok(DspApplyEffect::ApplyAfterStop);
        }
        if may_reuse_dsp_receipt
            && state.pending.is_none()
            && state.applied.as_ref().is_some_and(|applied| {
                applied.dsp_receipt_current
                    && Arc::ptr_eq(&applied.owner, owner)
                    && *applied.preferences == *prefs
            })
        {
            return Ok(DspApplyEffect::CurrentUnchanged);
        }
        let ticket = state
            .ticket
            .checked_add(1)
            .ok_or_else(|| unavailable("Saved output request limit exhausted."))?;
        let revision = self.publisher.mark_saved()?;
        // mark_saved fences older Apply work. If an old handoff had already
        // installed a new owner, it cannot inherit this same-endpoint offer.
        if !Arc::ptr_eq(&self.publisher.current()?, owner) {
            return Ok(DspApplyEffect::StoredOnly);
        }
        let offer = SavedOutputOffer {
            ticket,
            backend: model(target.backend),
            device: target.device,
            // A present offer doesn't itself certify transport release.
            can_apply: false,
        };
        state.ticket = ticket;
        let old = state.pending.replace(Arc::new(Pending {
            offer,
            revision,
            profile: target.profile,
            preferences: Arc::new(prefs.clone()),
            kind,
        }));
        drop(state);
        drop(old);
        Ok(DspApplyEffect::ApplyAfterStop)
    }

    /// Changing an inactive profile never switches the current device. A
    /// changed active ordinary profile can be prepared on that same endpoint
    /// only if it is also the explicitly saved selection.
    pub(crate) fn offer_profile(
        &self,
        prefs: &Preferences,
        backend: AudioBackend,
        device: &str,
    ) -> io::Result<DeviceProfileSaveEffect> {
        let current = self.publisher.current()?;
        if model(current.backend) != backend
            || logical_device(current.backend, current.device.as_deref()) != Some(device)
        {
            let _ = self.offer_saved(prefs)?;
            return Ok(DeviceProfileSaveEffect::WhenSelected);
        }
        let Some(target) = preferences::saved_sound_target(prefs)? else {
            return Ok(DeviceProfileSaveEffect::StoredOnly);
        };
        if target.backend != current.backend || target.device != device {
            // Preserve, but never replace, a separately saved selection.
            let _ = self.offer_saved(prefs)?;
            return Ok(DeviceProfileSaveEffect::StoredOnly);
        }
        if target.profile == current.profile {
            return Ok(DeviceProfileSaveEffect::CurrentUnchanged);
        }
        Ok(if self.offer_saved(prefs)? {
            DeviceProfileSaveEffect::ApplyAfterStop
        } else {
            DeviceProfileSaveEffect::StoredOnly
        })
    }

    pub(crate) fn status(&self, stopped: bool) -> io::Result<OutputApplyStatus> {
        let current = self.publisher.current()?;
        let pending = self.offers()?.pending.as_ref().and_then(|pending| {
            let mut offer = pending.offer.clone();
            if pending.kind == OfferKind::Output
                && model(current.backend) == offer.backend
                && logical_device(current.backend, current.device.as_deref())
                    == Some(offer.device.as_str())
                && current.profile == pending.profile
            {
                return None;
            }
            offer.can_apply = stopped;
            Some(offer)
        });
        Ok(OutputApplyStatus {
            current_backend: model(current.backend),
            current_device: logical_device(current.backend, current.device.as_deref())
                .map(str::to_owned),
            pending,
        })
    }

    /// Route a freshly saved Sound selection in-process when the playback
    /// owner is idle. Calling code must be on the file/control worker and
    /// must not hold the preferences writer lock while waiting for the owner.
    pub(crate) fn apply_saved_when_stopped(
        &self,
        player: &Player,
        path: &Path,
        prefs: &Preferences,
    ) -> io::Result<bool> {
        if !self.offer_saved(prefs)? {
            return Ok(false);
        }
        let head = player.snapshot().playhead;
        if head.status != PlaybackStatus::Stopped || head.entry.is_some() {
            return Ok(false);
        }
        let Some(ticket) = self.status(true)?.pending.map(|offer| offer.ticket) else {
            return Ok(false);
        };
        self.apply(player, path, ticket)?;
        Ok(true)
    }

    /// A CLI selector can use the same exact-device/DoP policy and stopped
    /// route receipt without overwriting the saved desktop selection.
    pub(crate) fn select_explicit_when_stopped(
        &self,
        player: &Player,
        prefs: &Preferences,
        backend: Output,
        device: &str,
    ) -> io::Result<()> {
        let head = player.snapshot().playhead;
        if head.status != PlaybackStatus::Stopped || head.entry.is_some() {
            return Err(unavailable(
                "Stop playback before changing the output device.",
            ));
        }
        let (backend, options, profile, binding) =
            preferences::runtime_audio_setup(Some(backend), Some(device), prefs)?;
        let dsp = dsp_settings::prepare_output_route(prefs, &profile)?;
        let revision = self.publisher.mark_saved()?;
        let prepared = PreparedRoute::prepare(
            &revision,
            Facts {
                explicit_backend: Some(backend),
                options,
                binding,
                profile,
                dither: preferences::dither_mode(prefs),
                pcm_rate: preferences::pcm_rate_policy(prefs)?,
                pcm_precision: preferences::pcm_precision_policy(prefs)?,
                chain: dsp.chain,
                global_eq: dsp.global_eq,
                track_eq: dsp.track_eq,
                buffering: dsp.buffering,
                #[cfg(feature = "dsd")]
                dsd_pcm_fir: preferences::dsd_pcm_fir(prefs)?,
            },
        )?;
        let current = self
            .publisher
            .request(&revision, head.epoch, prepared)?
            .recv()
            .map_err(|_| unavailable("The player did not confirm the selected output."))?
            .map_err(io::Error::other)?;
        let mut state = self.offers()?;
        if !Arc::ptr_eq(&current, &self.publisher.current()?) {
            return Err(unavailable(
                "The output changed before this request was confirmed.",
            ));
        }
        // A later Save could have published a new offer while this request
        // was in flight. Only retire the offer displaced by this CLI route.
        if state
            .pending
            .as_ref()
            .is_some_and(|pending| !self.publisher.is_current_saved(&pending.revision))
        {
            state.pending = None;
        }
        state.applied = Some(Applied {
            owner: current,
            preferences: Arc::new(prefs.clone()),
            dsp_receipt_current: false,
        });
        Ok(())
    }

    pub(crate) fn apply(
        &self,
        player: &Player,
        path: &Path,
        ticket: u64,
    ) -> io::Result<OutputApplyStatus> {
        let head = player.snapshot().playhead;
        if head.status != PlaybackStatus::Stopped || head.entry.is_some() {
            return Err(unavailable(
                "Stop playback before applying the saved output.",
            ));
        }
        let pending = self
            .offers()?
            .pending
            .as_ref()
            .filter(|pending| pending.offer.ticket == ticket)
            .cloned()
            .ok_or_else(|| unavailable("The saved output selection changed. Reopen Sound."))?;
        let prefs = &pending.preferences;
        let target = preferences::saved_sound_target(prefs)?.ok_or_else(|| {
            unavailable("The saved output no longer has an exact named endpoint.")
        })?;
        let dsp = dsp_settings::prepare_output_route(prefs, &target.profile)?;
        let prepared = PreparedRoute::prepare(
            &pending.revision,
            Facts {
                explicit_backend: Some(target.backend),
                options: target.options,
                binding: OutputBinding::Ordinary,
                profile: target.profile,
                dither: preferences::dither_mode(prefs),
                pcm_rate: preferences::pcm_rate_policy(prefs)?,
                pcm_precision: preferences::pcm_precision_policy(prefs)?,
                chain: dsp.chain,
                global_eq: dsp.global_eq,
                track_eq: dsp.track_eq,
                buffering: dsp.buffering,
                #[cfg(feature = "dsd")]
                dsd_pcm_fir: preferences::dsd_pcm_fir(prefs)?,
            },
        )?;
        // A user or another process may have edited the file since the offer.
        // This is an optimistic read, not an external filesystem transaction.
        // The running owner separately checks its revision after backend release.
        if Preferences::load(path)? != **prefs {
            let mut state = self.offers()?;
            if state
                .pending
                .as_ref()
                .is_some_and(|latest| Arc::ptr_eq(latest, &pending))
            {
                self.publisher.invalidate_saved()?;
                state.pending = None;
            }
            return Err(unavailable(
                "Preferences changed after this output was offered. Save the selection again.",
            ));
        }
        let reply = self
            .publisher
            .request(&pending.revision, head.epoch, prepared)?;
        // FileControl invokes this route without holding its preferences mutex.
        let current = reply
            .recv()
            .map_err(|_| unavailable("The player did not confirm the selected output."))?
            .map_err(io::Error::other)?;
        {
            let mut state = self.offers()?;
            if !Arc::ptr_eq(&current, &self.publisher.current()?) {
                return Err(unavailable(
                    "The output changed before this request was confirmed.",
                ));
            }
            let receipt_current = state
                .pending
                .as_ref()
                .is_some_and(|latest| Arc::ptr_eq(latest, &pending));
            state.applied = Some(Applied {
                owner: current,
                preferences: prefs.clone(),
                dsp_receipt_current: receipt_current,
            });
            if receipt_current {
                state.pending = None;
            }
        }
        let stopped = player.snapshot().playhead;
        self.status(stopped.status == PlaybackStatus::Stopped && stopped.entry.is_none())
    }
}
