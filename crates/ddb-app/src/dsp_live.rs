//! Best-effort live delivery of an already-saved PCM rack. No preferences,
//! paths or device operations belong on this channel.
use crate::dsp_settings::{Rack, RackStage};
use ddb_audio::{
    Bs2bPreset, FirImpulse, LivePcmDspPreparation, LivePcmDspUpdate, PcmDspChain, PcmStageSpec,
    PeqPreset, Playback, PreparedLivePcmDspChange,
};
use ddb_core::{Control, PlaybackStatus, Player};
use ddb_plugin_api::{EntryId, Format, PcmBufferPreferences, WireFormat};
use std::{
    io,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, Mutex, MutexGuard, Weak,
    },
    thread::{self, JoinHandle},
};

pub(crate) struct Replacement {
    pub rack: Option<Rack>,
    pub fir: Option<FirImpulse>,
    pub bs2b: Option<Bs2bPreset>,
}

impl Replacement {
    pub(crate) fn chain(self, active_peq: Option<&PeqPreset>) -> io::Result<PcmDspChain> {
        use RackStage as Stage;
        let mut peq = active_peq.cloned();
        let mut stages = Vec::with_capacity(4);
        let Self {
            rack,
            mut fir,
            mut bs2b,
        } = self;
        if let Some(rack) = rack {
            for stage in rack.stages() {
                match stage {
                    Stage::GraphicEq => stages.push(PcmStageSpec::GraphicEq),
                    // Same optional slots as startup: no device PEQ or
                    // BS2B preset means no active processor. Keep a supplied
                    // flat PEQ's typed slot for the same startup ordering.
                    Stage::ParametricEq => {
                        stages.extend(peq.take().map(PcmStageSpec::ParametricEq))
                    }
                    Stage::Bs2b => stages.extend(bs2b.take().map(PcmStageSpec::Bs2b)),
                    Stage::Fir => {
                        let impulse = fir.take().ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::InvalidInput,
                                "No verified WAV impulse for FIR",
                            )
                        })?;
                        stages.push(PcmStageSpec::Fir(impulse));
                    }
                }
            }
        } else {
            // The same automatic order as the startup compatibility setters.
            stages.push(PcmStageSpec::GraphicEq);
            stages.extend(
                peq.filter(|preset| !preset.is_bypass())
                    .map(PcmStageSpec::ParametricEq),
            );
            stages.extend(fir.map(PcmStageSpec::Fir));
            stages.extend(bs2b.map(PcmStageSpec::Bs2b));
        }
        PcmDspChain::new(stages)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// The playback owner scheduled the first new media frame. It has not
    /// necessarily been submitted yet. This is not a DAC/playhead position.
    Queued {
        first_output_frame: u64,
    },
    Unchanged,
    Bypassed,
    /// Save is independent. The current playback has not adopted this rack.
    RestartRequired,
    Superseded,
    PreparationFailed(String),
    Unavailable,
}

impl From<LivePcmDspUpdate> for Delivery {
    fn from(update: LivePcmDspUpdate) -> Self {
        match update {
            LivePcmDspUpdate::Staged { first_output_frame } => Self::Queued { first_output_frame },
            LivePcmDspUpdate::Unchanged => Self::Unchanged,
            LivePcmDspUpdate::Bypassed => Self::Bypassed,
            LivePcmDspUpdate::StaleEpoch
            | LivePcmDspUpdate::FormatMismatch
            | LivePcmDspUpdate::NeedsNewPlan => Self::RestartRequired,
        }
    }
}

/// Captured by the normal playback owner only after processing controls and
/// polling this exact entry. ABX, stop, EOF and a changed entry have no token.
#[derive(Clone, Copy)]
pub(crate) struct Runtime {
    pub epoch: u64,
    pub entry: EntryId,
    pub applied_seek: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Scope {
    epoch: u64,
    entry: EntryId,
    seek: Option<u64>,
}

impl Scope {
    fn allows(
        self,
        runtime: Runtime,
        head_epoch: u64,
        head_entry: Option<EntryId>,
        status: PlaybackStatus,
        latest_seek: Option<u64>,
    ) -> bool {
        self.epoch == runtime.epoch
            && self.epoch == head_epoch
            && self.entry == runtime.entry
            && Some(self.entry) == head_entry
            && status == PlaybackStatus::Playing
            && self.seek == runtime.applied_seek
            && self.seek == latest_seek
    }

    fn transport(
        self,
        player: &Player,
        audio: &Playback,
        runtime: Option<Runtime>,
    ) -> Option<Transport> {
        let runtime = runtime?;
        // The Core and audio epochs are different. Compare the authoritative
        // Core seek before and after its snapshot and also check the seek
        // that was actually applied by the playback owner this iteration.
        let latest = player.latest_seek(self.epoch).map(|(sequence, _)| sequence);
        if latest != self.seek || runtime.applied_seek != self.seek {
            return None;
        }
        let head = player.snapshot().playhead;
        let latest = player.latest_seek(self.epoch).map(|(sequence, _)| sequence);
        if !self.allows(runtime, head.epoch, head.entry, head.status, latest) {
            return None;
        }
        audio.live_pcm_dsp_target()
    }
}

type Transport = (u64, Format, WireFormat);
type Reply = mpsc::SyncSender<Delivery>;

enum RackEdit {
    Legacy(Replacement),
    Full(PcmDspChain, Option<PcmBufferPreferences>),
}

struct Edit {
    revision: u64,
    scope: Option<Scope>,
    replacement: RackEdit,
    reply: Reply,
}

#[derive(Default)]
struct Pending {
    edit: Option<Edit>,
    closed: bool,
}

#[derive(Default)]
struct Mailbox {
    pending: Mutex<Pending>,
    latest: AtomicU64,
}

#[derive(Clone)]
pub(crate) struct Sender {
    mailbox: Arc<Mailbox>,
    player: Weak<Player>,
}

impl Sender {
    /// Invalidate old live attempts after a newer preference transaction
    /// that must not touch the running engine. No new job is scheduled.
    pub(crate) fn invalidate(&self) {
        let Ok(mut pending) = self.mailbox.pending.lock() else {
            return;
        };
        if pending.closed {
            return;
        }
        // Also supersede any request already taken by the playback owner.
        // Its completion is compared to this revision before application.
        self.mailbox.latest.fetch_add(1, Ordering::AcqRel);
        if let Some(edit) = pending.edit.take() {
            let _ = edit.reply.try_send(Delivery::Superseded);
        }
    }

    /// Publish only after the independent preference transaction succeeds.
    /// The caller may nonblockingly poll the returned one-shot receiver.
    pub(crate) fn submit(
        &self,
        core_epoch: u64,
        entry: Option<EntryId>,
        replacement: Replacement,
    ) -> mpsc::Receiver<Delivery> {
        self.submit_edit(core_epoch, entry, RackEdit::Legacy(replacement))
    }

    pub(crate) fn submit_pcm_rack(
        &self,
        core_epoch: u64,
        entry: Option<EntryId>,
        chain: PcmDspChain,
    ) -> mpsc::Receiver<Delivery> {
        self.submit_edit(core_epoch, entry, RackEdit::Full(chain, None))
    }

    pub(crate) fn submit_pcm_rack_with_buffering(
        &self,
        core_epoch: u64,
        entry: Option<EntryId>,
        chain: PcmDspChain,
        buffering: PcmBufferPreferences,
    ) -> mpsc::Receiver<Delivery> {
        self.submit_edit(core_epoch, entry, RackEdit::Full(chain, Some(buffering)))
    }

    fn submit_edit(
        &self,
        core_epoch: u64,
        entry: Option<EntryId>,
        replacement: RackEdit,
    ) -> mpsc::Receiver<Delivery> {
        let (reply, received) = mpsc::sync_channel(1);
        let Some(player) = self.player.upgrade() else {
            let _ = reply.try_send(Delivery::Unavailable);
            return received;
        };
        let scope = entry.map(|entry| Scope {
            epoch: core_epoch,
            entry,
            seek: player.latest_seek(core_epoch).map(|(sequence, _)| sequence),
        });
        let Ok(mut pending) = self.mailbox.pending.lock() else {
            let _ = reply.try_send(Delivery::Unavailable);
            return received;
        };
        if pending.closed {
            let _ = reply.try_send(Delivery::Unavailable);
            return received;
        }
        let revision = self
            .mailbox
            .latest
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        if let Some(old) = pending.edit.replace(Edit {
            revision,
            scope,
            replacement,
            reply,
        }) {
            let _ = old.reply.try_send(Delivery::Superseded);
        }
        received
    }
}

struct Job {
    revision: u64,
    preparation: LivePcmDspPreparation,
}

struct Prepared {
    revision: u64,
    // None means the save was already superseded and preparation was skipped.
    result: Option<io::Result<PreparedLivePcmDspChange>>,
}

struct Flight {
    revision: u64,
    scope: Scope,
    transport: Transport,
    reply: Option<Reply>,
}

pub(crate) struct Worker {
    mailbox: Arc<Mailbox>,
    request: Option<mpsc::SyncSender<Job>>,
    completed: mpsc::Receiver<Prepared>,
    thread: Option<JoinHandle<()>>,
    flight: Option<Flight>,
    peq: Option<PeqPreset>,
    bit_perfect: bool,
}

/// The stopped output transaction holds this only for the pure final swap.
pub(crate) struct RouteEdit<'a> {
    pending: MutexGuard<'a, Pending>,
    latest: &'a AtomicU64,
    peq: &'a mut Option<PeqPreset>,
    bit_perfect: &'a mut bool,
}

#[must_use = "finish the retired rack outside the route and Core locks"]
pub(crate) struct RetiredRoute {
    _peq: Option<PeqPreset>,
    pending: Option<Edit>,
}

impl RouteEdit<'_> {
    pub(crate) fn install(mut self, peq: Option<PeqPreset>, bit_perfect: bool) -> RetiredRoute {
        self.latest.fetch_add(1, Ordering::AcqRel);
        *self.bit_perfect = bit_perfect;
        RetiredRoute {
            _peq: std::mem::replace(self.peq, peq),
            pending: self.pending.edit.take(),
        }
    }
}

impl Drop for RetiredRoute {
    fn drop(&mut self) {
        if let Some(pending) = self.pending.take() {
            let _ = pending.reply.try_send(Delivery::Superseded);
        }
    }
}

pub(crate) fn channel(
    player: &Arc<Player>,
    peq: Option<PeqPreset>,
    bit_perfect: bool,
) -> io::Result<(Sender, Worker)> {
    let mailbox = Arc::new(Mailbox::default());
    let (request, queue) = mpsc::sync_channel::<Job>(1);
    let (answer, completed) = mpsc::sync_channel(1);
    let control = mailbox.clone();
    let thread = thread::Builder::new()
        .name("pcm-rack-prepare".into())
        .spawn(move || {
            while let Ok(job) = queue.recv() {
                let result = (control.latest.load(Ordering::Acquire) == job.revision)
                    .then(|| job.preparation.prepare());
                if answer
                    .send(Prepared {
                        revision: job.revision,
                        result,
                    })
                    .is_err()
                {
                    break;
                }
            }
        })?;
    Ok((
        Sender {
            mailbox: mailbox.clone(),
            player: Arc::downgrade(player),
        },
        Worker {
            mailbox,
            request: Some(request),
            completed,
            thread: Some(thread),
            flight: None,
            peq,
            bit_perfect,
        },
    ))
}

impl Worker {
    pub(crate) fn lock_route_edit(&mut self) -> io::Result<RouteEdit<'_>> {
        let pending = self
            .mailbox
            .pending
            .lock()
            .map_err(|_| io::Error::other("the live DSP rack is unavailable"))?;
        if pending.closed {
            return Err(io::Error::other("the live DSP rack is closed"));
        }
        Ok(RouteEdit {
            pending,
            latest: &self.mailbox.latest,
            peq: &mut self.peq,
            bit_perfect: &mut self.bit_perfect,
        })
    }

    pub(crate) fn pulse(
        &mut self,
        player: &Player,
        audio: &mut Playback,
        runtime: Option<Runtime>,
    ) {
        // The playback poll thread never waits on the mailbox. An idle rack
        // takes no Core snapshot and doesn't touch the engine.
        let mailbox = self.mailbox.clone();
        let Ok(mut pending) = mailbox.pending.try_lock() else {
            return;
        };
        let newest = mailbox.latest.load(Ordering::Acquire);

        if let Some(flight) = &mut self.flight {
            // Can't cancel a FIR kernel already preparing synchronously.
            // Invalidate its receipt immediately, and keep at most one job in flight.
            if flight.reply.is_some() {
                let rejection = if flight.revision != newest {
                    Some(Delivery::Superseded)
                } else if flight.scope.transport(player, audio, runtime) != Some(flight.transport) {
                    Some(Delivery::RestartRequired)
                } else {
                    None
                };
                if let (Some(reply), Some(rejection)) = (&flight.reply, rejection) {
                    let _ = reply.try_send(rejection);
                    flight.reply = None;
                }
            }

            match self.completed.try_recv() {
                Ok(completed) => {
                    if let Some((flight, reply)) = self
                        .flight
                        .take()
                        .and_then(|mut flight| flight.reply.take().map(|reply| (flight, reply)))
                    {
                        // The mailbox mutex serializes accepted apply against newer
                        // sends. Revalidate Core+audio immediately before staging.
                        let result = if completed.revision != flight.revision
                            || completed.revision != newest
                        {
                            Delivery::Superseded
                        } else if flight.scope.transport(player, audio, runtime)
                            != Some(flight.transport)
                        {
                            Delivery::RestartRequired
                        } else {
                            match completed.result {
                                Some(Ok(prepared)) => {
                                    audio.apply_live_pcm_dsp_change(prepared).into()
                                }
                                Some(Err(error)) => Delivery::PreparationFailed(error.to_string()),
                                None => Delivery::Superseded,
                            }
                        };
                        let _ = reply.try_send(result);
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    if let Some(reply) = self.flight.take().and_then(|flight| flight.reply) {
                        let _ = reply.try_send(Delivery::Unavailable);
                    }
                    self.request = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        if self.flight.is_some() {
            if let Some(edit) = pending.edit.take_if(|edit| {
                !matches!(&edit.replacement, RackEdit::Full(..))
                    && edit
                        .scope
                        .and_then(|scope| scope.transport(player, audio, runtime))
                        .is_none()
            }) {
                let _ = edit.reply.try_send(Delivery::RestartRequired);
            }
            return;
        }
        let Some(edit) = pending.edit.take() else {
            return;
        };
        if let RackEdit::Full(chain, buffering) = &edit.replacement {
            if let Some(buffering) = buffering {
                if let Err(error) = audio.stage_pcm_rack_with_buffering(chain.clone(), *buffering) {
                    let _ = edit
                        .reply
                        .try_send(Delivery::PreparationFailed(error.to_string()));
                    return;
                }
            } else {
                audio.stage_pcm_rack_for_next_track(chain.clone());
            }
        }
        match self.start(
            player,
            audio,
            runtime,
            edit.scope,
            edit.revision,
            edit.replacement,
        ) {
            Ok((scope, transport)) => {
                self.flight = Some(Flight {
                    revision: edit.revision,
                    scope,
                    transport,
                    reply: Some(edit.reply),
                })
            }
            Err(result) => {
                let _ = edit.reply.try_send(result);
            }
        }
    }

    fn start(
        &self,
        player: &Player,
        audio: &Playback,
        runtime: Option<Runtime>,
        scope: Option<Scope>,
        revision: u64,
        replacement: RackEdit,
    ) -> Result<(Scope, Transport), Delivery> {
        let scope = scope.ok_or(Delivery::RestartRequired)?;
        let transport = scope
            .transport(player, audio, runtime)
            .ok_or(Delivery::RestartRequired)?;
        let (epoch, source, wire) = transport;
        if self.bit_perfect || wire.is_passthrough() {
            return Err(Delivery::Bypassed);
        }
        let chain = match replacement {
            RackEdit::Legacy(replacement) => replacement
                .chain(self.peq.as_ref())
                .map_err(|error| Delivery::PreparationFailed(error.to_string()))?,
            RackEdit::Full(chain, _) => chain,
        };
        let preparation = audio
            .plan_live_pcm_dsp_change(epoch, source, wire, chain)
            .map_err(Delivery::from)?;
        self.request
            .as_ref()
            .ok_or(Delivery::Unavailable)?
            .try_send(Job {
                revision,
                preparation,
            })
            .map_err(|_| Delivery::Unavailable)?;
        Ok((scope, transport))
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.mailbox.pending.lock() {
            pending.closed = true;
            if let Some(edit) = pending.edit.take() {
                let _ = edit.reply.try_send(Delivery::Unavailable);
            }
        }
        self.mailbox.latest.fetch_add(1, Ordering::AcqRel);
        if let Some(reply) = self.flight.take().and_then(|flight| flight.reply) {
            let _ = reply.try_send(Delivery::Unavailable);
        }
        drop(self.request.take());
        // Shutdown is after the owner stops audio. At most one result can
        // remain in the one-slot completion channel, so join cannot wait on send.
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_audio::PcmStageKind;

    fn automatic() -> Replacement {
        Replacement {
            rack: None,
            fir: None,
            bs2b: None,
        }
    }

    #[test]
    fn old_mailbox_edit_is_superseded_and_close_does_not_leave_a_waiting_caller() {
        let player = Arc::new(Player::new());
        let (sender, worker) = channel(&player, None, false).unwrap();
        let first = sender.submit(1, Some(EntryId(9)), automatic());
        assert!(matches!(first.try_recv(), Err(mpsc::TryRecvError::Empty)));
        let latest = sender.submit(1, Some(EntryId(9)), automatic());
        assert_eq!(first.try_recv(), Ok(Delivery::Superseded));
        assert!(matches!(latest.try_recv(), Err(mpsc::TryRecvError::Empty)));
        drop(worker);
        assert_eq!(latest.try_recv(), Ok(Delivery::Unavailable));
        let closed = sender.submit(1, Some(EntryId(9)), automatic());
        assert_eq!(closed.try_recv(), Ok(Delivery::Unavailable));
    }

    #[test]
    fn stopped_route_rebind_supersedes_old_rack_after_the_commit() -> io::Result<()> {
        let player = Arc::new(Player::new());
        let (sender, mut worker) = channel(&player, None, false)?;
        let waiting = sender.submit(1, Some(EntryId(9)), automatic());
        let previous_revision = worker.mailbox.latest.load(Ordering::Acquire);
        let enabler = PeqPreset {
            preamp_db: -2.0,
            bands: Vec::new(),
        };

        {
            let _abandoned = worker.lock_route_edit()?;
        }
        assert_eq!(
            worker.mailbox.latest.load(Ordering::Acquire),
            previous_revision
        );
        assert!(matches!(waiting.try_recv(), Err(mpsc::TryRecvError::Empty)));
        let retired = worker
            .lock_route_edit()?
            .install(Some(enabler.clone()), false);
        assert!(matches!(waiting.try_recv(), Err(mpsc::TryRecvError::Empty)));
        assert_eq!(worker.peq.as_ref(), Some(&enabler));
        assert_ne!(
            worker.mailbox.latest.load(Ordering::Acquire),
            previous_revision
        );
        drop(retired);
        assert_eq!(waiting.try_recv(), Ok(Delivery::Superseded));
        let new_pending = sender.submit(2, Some(EntryId(10)), automatic());
        assert!(matches!(
            new_pending.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        Ok(())
    }

    #[test]
    fn newer_restart_only_save_invalidates_pending_and_taken_requests_without_a_job() {
        let player = Arc::new(Player::new());
        let (sender, worker) = channel(&player, None, false).unwrap();
        let waiting = sender.submit(1, Some(EntryId(9)), automatic());
        sender.invalidate();
        assert_eq!(waiting.try_recv(), Ok(Delivery::Superseded));
        assert!(worker.mailbox.pending.lock().unwrap().edit.is_none());

        let in_flight = sender.submit(1, Some(EntryId(9)), automatic());
        let taken = worker.mailbox.pending.lock().unwrap().edit.take().unwrap();
        assert_eq!(
            worker.mailbox.latest.load(Ordering::Acquire),
            taken.revision
        );
        sender.invalidate();
        assert!(worker.mailbox.pending.lock().unwrap().edit.is_none());
        assert_ne!(
            worker.mailbox.latest.load(Ordering::Acquire),
            taken.revision
        );
        // Only the playback owner can finish a taken request.
        assert!(matches!(
            in_flight.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }

    #[test]
    fn exact_authority_rejects_pause_seek_or_a_different_occurrence() {
        let scope = Scope {
            epoch: 11,
            entry: EntryId(9),
            seek: Some(2),
        };
        let live = Runtime {
            epoch: 11,
            entry: scope.entry,
            applied_seek: scope.seek,
        };
        let yes = |runtime, epoch, entry, status, latest| {
            scope.allows(runtime, epoch, entry, status, latest)
        };
        assert!(yes(
            live,
            11,
            Some(scope.entry),
            PlaybackStatus::Playing,
            Some(2)
        ));
        assert!(!yes(
            live,
            11,
            Some(scope.entry),
            PlaybackStatus::Paused,
            Some(2)
        ));
        assert!(!yes(
            live,
            11,
            Some(scope.entry),
            PlaybackStatus::Stopped,
            Some(2)
        ));
        assert!(!yes(
            live,
            12,
            Some(scope.entry),
            PlaybackStatus::Playing,
            Some(2)
        ));
        assert!(!yes(
            live,
            11,
            Some(EntryId(10)),
            PlaybackStatus::Playing,
            Some(2)
        ));
        assert!(!yes(
            live,
            11,
            Some(scope.entry),
            PlaybackStatus::Playing,
            Some(3)
        ));
        assert!(!yes(
            Runtime {
                applied_seek: None,
                ..live
            },
            11,
            Some(scope.entry),
            PlaybackStatus::Playing,
            Some(2),
        ));
        assert_eq!(
            Delivery::from(LivePcmDspUpdate::Staged {
                first_output_frame: 123
            }),
            Delivery::Queued {
                first_output_frame: 123
            },
        );
    }

    #[test]
    fn explicit_rack_sources_are_typed_and_bound_to_the_active_profile() {
        let fir = FirImpulse::from_samples(48_000, 1, vec![0.5]).unwrap();
        let peq = PeqPreset::parse_apo("Preamp: -3 dB").unwrap();
        let make = |rack| Replacement {
            rack,
            fir: Some(fir.clone()),
            bs2b: Some(Bs2bPreset::Default),
        };
        let custom = Rack::new(vec![RackStage::Fir, RackStage::ParametricEq]).unwrap();
        let dormant_peq = make(Some(custom.clone())).chain(None).unwrap();
        assert_eq!(dormant_peq.stages(), &[PcmStageSpec::Fir(fir.clone())]);
        let chain = make(Some(custom)).chain(Some(&peq)).unwrap();
        assert_eq!(
            chain.stages(),
            &[
                PcmStageSpec::Fir(fir.clone()),
                PcmStageSpec::ParametricEq(peq.clone())
            ]
        );
        let chain = make(None).chain(Some(&peq)).unwrap();
        assert_eq!(
            chain
                .stages()
                .iter()
                .map(PcmStageSpec::kind)
                .collect::<Vec<_>>(),
            [
                PcmStageKind::GraphicEq,
                PcmStageKind::ParametricEq,
                PcmStageKind::Fir,
                PcmStageKind::Bs2b
            ],
        );
        let explicit_off = make(Some(Rack::new(vec![]).unwrap()))
            .chain(Some(&peq))
            .unwrap();
        assert!(explicit_off.stages().is_empty());

        let dormant_bs2b = Replacement {
            rack: Some(Rack::new(vec![RackStage::Bs2b, RackStage::GraphicEq]).unwrap()),
            fir: None,
            bs2b: None,
        };
        assert_eq!(
            dormant_bs2b.chain(Some(&peq)).unwrap().stages(),
            &[PcmStageSpec::GraphicEq],
        );

        let flat = PeqPreset::default();
        let flat_slot = make(Some(
            Rack::new(vec![RackStage::ParametricEq, RackStage::GraphicEq]).unwrap(),
        ))
        .chain(Some(&flat))
        .unwrap();
        assert_eq!(
            flat_slot.stages(),
            &[PcmStageSpec::ParametricEq(flat), PcmStageSpec::GraphicEq],
        );

        let missing_fir = Replacement {
            rack: Some(Rack::new(vec![RackStage::Fir]).unwrap()),
            fir: None,
            bs2b: None,
        };
        let error = missing_fir.chain(Some(&peq)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("WAV impulse"));
    }
}
