//! Stop-to-new-plan dither publication for one applied ordinary output.

use ddb_audio::{DitherMode, Playback};
use std::{
    io,
    sync::{Arc, Mutex, MutexGuard},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Publication {
    Current,
    Deferred,
}

pub(super) struct Publisher(Arc<Mutex<Policy>>);
pub(super) struct Control(Arc<Mutex<Policy>>);

struct Policy {
    generation: u64,
    desired: DitherMode,
    accepted: DitherMode,
}

pub(super) struct Admission {
    prior: DitherMode,
    mode: DitherMode,
    generation: u64,
    pending: bool,
}

pub(super) fn channel(initial: DitherMode) -> (Publisher, Control) {
    let shared = Arc::new(Mutex::new(Policy {
        generation: 0,
        desired: initial,
        accepted: initial,
    }));
    (Publisher(shared.clone()), Control(shared))
}

fn lock(policy: &Mutex<Policy>) -> io::Result<MutexGuard<'_, Policy>> {
    policy
        .lock()
        .map_err(|_| io::Error::other("The dither settings mailbox is unavailable."))
}

impl Publisher {
    pub(super) fn publish(&self, choice: Option<DitherMode>) -> io::Result<Publication> {
        let mut policy = lock(&self.0)?;
        let next = choice.unwrap_or(policy.accepted);
        if next != policy.desired {
            policy.generation = policy
                .generation
                .checked_add(1)
                .ok_or_else(|| io::Error::other("The dither settings revision is exhausted."))?;
            policy.desired = next;
        }
        Ok(if next == policy.accepted {
            Publication::Current
        } else {
            Publication::Deferred
        })
    }
}

impl Control {
    pub(super) fn prepare(&self, audio: &mut Playback) -> io::Result<Admission> {
        let prior = audio.dither_mode();
        let admission = {
            let policy = lock(&self.0)?;
            Admission {
                prior,
                mode: policy.desired,
                generation: policy.generation,
                pending: policy.accepted != policy.desired,
            }
        };
        audio.configure_dither_for_next_stream(admission.mode)?;
        Ok(admission)
    }

    /// Run the single ready decision, or failed-fresh-plan bookkeeping, while
    /// this exact revision is current. The callback may check ReplayGain and
    /// Core, never do route or audio operations. A failed plan records false.
    pub(super) fn complete<T>(
        &self,
        admission: &Admission,
        finish: impl FnOnce() -> io::Result<(bool, T)>,
    ) -> io::Result<Option<T>> {
        let mut policy = lock(&self.0)?;
        if policy.generation != admission.generation {
            return Ok(None);
        }
        let (accepted, result) = finish()?;
        if accepted {
            policy.accepted = admission.mode;
        }
        Ok(Some(result))
    }
}

impl Admission {
    pub(super) fn pending(&self) -> bool {
        self.pending
    }

    pub(super) fn rollback(self, audio: &mut Playback) -> io::Result<()> {
        audio.configure_dither_for_next_stream(self.prior)
    }
}

#[cfg(all(test, feature = "null-output"))]
mod tests {
    use super::*;
    use ddb_audio::PlaybackOptions;
    use std::cell::Cell;

    #[test]
    fn stale_replaygain_cannot_partially_admit_dither_or_reach_core() -> io::Result<()> {
        use super::super::pending_replaygain;
        use crate::preferences::ReplayPreferences;
        use ddb_core::config::Preferences;
        use pending_replaygain::Completion;

        let mut prefs = Preferences::default();
        let (rg_pub, rg) = pending_replaygain::channel(ReplayPreferences::load(&prefs));
        let (dither_pub, dither) = channel(DitherMode::Off);
        let mut audio = Playback::new(
            Box::new(ddb_output_null::NullOutput::clocked()),
            PlaybackOptions::default(),
        );
        dither_pub.publish(Some(DitherMode::Tpdf))?;
        let candidate = dither.prepare(&mut audio)?;
        let rg_candidate = rg.prepare()?;
        prefs.set(Some("replaygain"), "processing", "gain".into());
        rg_pub.publish(Some(ReplayPreferences::load(&prefs)))?;
        assert_eq!(
            dither.complete(&candidate, || {
                let ready = rg.accept(rg_candidate, || panic!("obsolete gain reached Core"))?;
                Ok((ready == Completion::Committed, ready))
            })?,
            Some(Completion::Superseded)
        );
        candidate.rollback(&mut audio)?;
        assert_eq!(audio.dither_mode(), DitherMode::Off);
        assert_eq!(
            dither_pub.publish(Some(DitherMode::Tpdf))?,
            Publication::Deferred
        );

        let dither_candidate = dither.prepare(&mut audio)?;
        let rg_candidate = rg.prepare()?;
        let calls = Cell::new(0);
        assert_eq!(
            dither.complete(&dither_candidate, || {
                let ready = rg.accept(rg_candidate, || {
                    calls.set(calls.get() + 1);
                    true
                })?;
                Ok((ready == Completion::Committed, ready))
            })?,
            Some(Completion::Committed)
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(
            dither_pub.publish(Some(DitherMode::Tpdf))?,
            Publication::Current
        );
        Ok(())
    }

    #[test]
    fn stale_save_and_rejected_core_do_not_consume_dither() -> io::Result<()> {
        let (publisher, owner) = channel(DitherMode::Off);
        let mut audio = Playback::new(
            Box::new(ddb_output_null::NullOutput::clocked()),
            PlaybackOptions::default(),
        );
        assert_eq!(
            publisher.publish(Some(DitherMode::Tpdf))?,
            Publication::Deferred
        );
        let obsolete = owner.prepare(&mut audio)?;
        assert_eq!(audio.dither_mode(), DitherMode::Tpdf);
        assert_eq!(
            publisher.publish(Some(DitherMode::NoiseShaped))?,
            Publication::Deferred
        );
        assert_eq!(
            owner.complete(&obsolete, || -> io::Result<(bool, ())> {
                panic!("a superseded plan reached Core")
            })?,
            None
        );
        obsolete.rollback(&mut audio)?;
        let rejected = owner.prepare(&mut audio)?;
        assert_eq!(
            owner.complete(&rejected, || Ok((false, false)))?,
            Some(false)
        );
        rejected.rollback(&mut audio)?;
        assert_eq!(audio.dither_mode(), DitherMode::Off);
        assert_eq!(
            publisher.publish(Some(DitherMode::NoiseShaped))?,
            Publication::Deferred
        );

        let accepted = owner.prepare(&mut audio)?;
        let core_calls = Cell::new(0);
        assert_eq!(
            owner.complete(&accepted, || {
                core_calls.set(core_calls.get() + 1);
                Ok((true, true))
            })?,
            Some(true)
        );
        assert_eq!(core_calls.get(), 1);
        assert_eq!(audio.dither_mode(), DitherMode::NoiseShaped);
        assert_eq!(publisher.publish(None)?, Publication::Current);
        assert_eq!(
            publisher.publish(Some(DitherMode::Off))?,
            Publication::Deferred
        );
        Ok(())
    }
}
