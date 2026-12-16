//! Saved FIR settings for the next eligible local DSD-to-PCM converter.

use ddb_dsd::PcmPlaybackOptions;
use std::{
    io,
    sync::{Arc, Mutex, MutexGuard},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Publication {
    Current,
    Deferred,
}

#[derive(Clone)]
pub(crate) struct NextDsdFir(Arc<Mutex<State>>);

pub(super) struct Control(NextDsdFir);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Completion {
    Committed,
    Superseded,
    CoreChanged,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Setting(Option<PcmPlaybackOptions>);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Admission {
    revision: u64,
    setting: Setting,
}

impl Admission {
    pub(super) fn options(self) -> Option<PcmPlaybackOptions> {
        self.setting.0
    }
}

struct State {
    startup: Option<Setting>,
    desired: Option<Setting>,
    accepted: Option<Setting>,
    revision: u64,
    opening: Option<Admission>,
}

impl State {
    fn set_desired(&mut self, desired: Option<Setting>) -> io::Result<()> {
        if self.desired != desired {
            self.revision = self.revision.checked_add(1).ok_or_else(|| {
                io::Error::other("the DSD-to-PCM FIR settings revision exhausted")
            })?;
            self.desired = desired;
        }
        Ok(())
    }
}

pub(super) fn channel(initial: &io::Result<Option<PcmPlaybackOptions>>) -> (NextDsdFir, Control) {
    let startup = initial.as_ref().ok().copied().map(Setting);
    let publisher = NextDsdFir(Arc::new(Mutex::new(State {
        startup,
        desired: startup,
        accepted: startup,
        revision: 0,
        opening: None,
    })));
    (publisher.clone(), Control(publisher))
}

impl NextDsdFir {
    fn lock(&self) -> io::Result<MutexGuard<'_, State>> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("the DSD-to-PCM FIR settings mailbox is unavailable"))
    }

    /// Publish only after durable Save for the exact running output. None
    /// requests the built-in Auto converter, not cancellation.
    pub(crate) fn publish(&self, options: Option<PcmPlaybackOptions>) -> io::Result<Publication> {
        let mut state = self.lock()?;
        let request = Setting(options);
        state.set_desired(Some(request))?;
        Ok(
            if state.accepted == Some(request)
                && state
                    .opening
                    .is_none_or(|opening| opening.setting == request)
            {
                Publication::Current
            } else {
                Publication::Deferred
            },
        )
    }

    /// An incompatible Save must not apply a still-pending setting to this
    /// output. It does not change the playback or revoke an accepted choice.
    pub(crate) fn cancel_pending(&self) -> io::Result<()> {
        let mut state = self.lock()?;
        let accepted = state.accepted;
        state.set_desired(accepted)
    }
}

impl Control {
    /// The lock is released before FIR construction or any media/output work.
    pub(super) fn prepare(&self) -> io::Result<Option<Admission>> {
        let mut state = self.0.lock()?;
        let Some(request) = state.desired else {
            return Ok(None);
        };
        if state.desired == state.startup && state.desired == state.accepted {
            return Ok(None);
        }
        let admission = Admission {
            revision: state.revision,
            setting: request,
        };
        state.opening = Some(admission);
        Ok(Some(admission))
    }

    pub(super) fn accept(
        &self,
        admission: Admission,
        ready: impl FnOnce() -> bool,
    ) -> io::Result<Completion> {
        self.complete(admission, true, ready)
    }

    pub(super) fn reject(
        &self,
        admission: Admission,
        fail: impl FnOnce() -> bool,
    ) -> io::Result<Completion> {
        // A current failure is terminal for transport, not for the saved
        // policy. A later explicit retry still sees the desired settings.
        self.complete(admission, false, fail)
    }

    /// The callback must commit either ready or guarded terminal state in
    /// Core, without I/O. Serialize that decision against Save/cancellation
    /// racing with source validation or output negotiation.
    fn complete(
        &self,
        admission: Admission,
        accept_setting: bool,
        commit: impl FnOnce() -> bool,
    ) -> io::Result<Completion> {
        let mut state = self.0.lock()?;
        if state.opening != Some(admission) {
            return Ok(Completion::Superseded);
        }
        state.opening = None;
        if state.revision != admission.revision {
            return Ok(Completion::Superseded);
        }
        if !commit() {
            return Ok(Completion::CoreChanged);
        }
        if accept_setting {
            state.accepted = Some(admission.setting);
        }
        Ok(Completion::Committed)
    }

    pub(super) fn discard(&self, admission: Admission) {
        if let Ok(mut state) = self.0.lock() {
            if state.opening == Some(admission) {
                state.opening = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn withdrawing_and_resaving_the_same_fir_does_not_reuse_an_old_open() -> io::Result<()> {
        let (publisher, control) = channel(&Ok(None));
        let setting = PcmPlaybackOptions {
            divisor: 16,
            cutoff_hz: 24_000,
            gain_db: 2.0,
        };
        publisher.publish(Some(setting))?;
        let stale = control.prepare()?.unwrap();
        publisher.cancel_pending()?;
        publisher.publish(Some(setting))?;
        assert_eq!(
            control.accept(stale, || panic!("old revision reached Core"))?,
            Completion::Superseded
        );

        let fresh = control.prepare()?.unwrap();
        assert_eq!(fresh.options(), stale.options());
        assert_ne!(fresh.revision, stale.revision);
        publisher.publish(Some(setting))?; // identical publication does not invalidate
        assert_eq!(control.accept(fresh, || true)?, Completion::Committed);
        assert_eq!(publisher.publish(Some(setting))?, Publication::Current);
        Ok(())
    }

    #[test]
    fn saved_auto_is_distinct_from_cancel_and_old_open_cannot_commit() -> io::Result<()> {
        let (publisher, control) = channel(&Ok(None));
        let first = PcmPlaybackOptions {
            divisor: 16,
            cutoff_hz: 24_000,
            gain_db: 2.0,
        };
        let later = PcmPlaybackOptions {
            divisor: 8,
            cutoff_hz: 40_000,
            gain_db: 4.0,
        };
        assert!(control.prepare()?.is_none());
        assert_eq!(publisher.publish(Some(first))?, Publication::Deferred);
        let pending = control.prepare()?.unwrap();
        assert_eq!(pending.options(), Some(first));
        publisher.cancel_pending()?;
        assert_eq!(
            control.accept(pending, || panic!("cancelled open reached Core"))?,
            Completion::Superseded
        );
        assert!(control.prepare()?.is_none());

        assert_eq!(publisher.publish(Some(first))?, Publication::Deferred);
        let pending = control.prepare()?.unwrap();
        assert_eq!(publisher.publish(Some(later))?, Publication::Deferred);
        assert_eq!(
            control.accept(pending, || panic!("superseded open reached Core"))?,
            Completion::Superseded
        );
        let pending = control.prepare()?.unwrap();
        assert_eq!(pending.options(), Some(later));
        assert_eq!(control.accept(pending, || false)?, Completion::CoreChanged); // Core became stale.
        let pending = control.prepare()?.unwrap();
        assert_eq!(control.accept(pending, || true)?, Completion::Committed);
        assert_eq!(publisher.publish(Some(later))?, Publication::Current);

        assert_eq!(publisher.publish(None)?, Publication::Deferred);
        let pending = control.prepare()?.unwrap();
        assert_eq!(pending.options(), None);
        assert_eq!(control.accept(pending, || true)?, Completion::Committed);
        assert!(control.prepare()?.is_none());
        assert_eq!(publisher.publish(None)?, Publication::Current);
        Ok(())
    }
}
