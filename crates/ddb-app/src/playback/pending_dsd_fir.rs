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

#[derive(Clone, Copy, Debug, PartialEq)]
struct Setting(Option<PcmPlaybackOptions>);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Admission {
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
    opening: Option<Setting>,
}

pub(super) fn channel(initial: &io::Result<Option<PcmPlaybackOptions>>) -> (NextDsdFir, Control) {
    let startup = initial.as_ref().ok().copied().map(Setting);
    let publisher = NextDsdFir(Arc::new(Mutex::new(State {
        startup,
        desired: startup,
        accepted: startup,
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
        state.desired = Some(request);
        Ok(
            if state.accepted == Some(request)
                && state.opening.is_none_or(|opening| opening == request)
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
        state.desired = state.accepted;
        Ok(())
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
        state.opening = Some(request);
        Ok(Some(Admission { setting: request }))
    }

    /// The callback must only commit ready state in Core, without I/O.
    /// Serialize the ready point against a Save or cancellation racing with
    /// source validation or output negotiation.
    pub(super) fn accept(
        &self,
        admission: Admission,
        ready: impl FnOnce() -> bool,
    ) -> io::Result<bool> {
        let mut state = self.0.lock()?;
        if state.opening != Some(admission.setting) {
            return Ok(false);
        }
        state.opening = None;
        let accepted = state.desired == Some(admission.setting) && ready();
        if accepted {
            state.accepted = Some(admission.setting);
        }
        Ok(accepted)
    }

    pub(super) fn discard(&self, admission: Admission) {
        if let Ok(mut state) = self.0.lock() {
            if state.opening == Some(admission.setting) {
                state.opening = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(!control.accept(pending, || panic!("cancelled open reached Core"))?);
        assert!(control.prepare()?.is_none());

        assert_eq!(publisher.publish(Some(first))?, Publication::Deferred);
        let pending = control.prepare()?.unwrap();
        assert_eq!(publisher.publish(Some(later))?, Publication::Deferred);
        assert!(!control.accept(pending, || panic!("superseded open reached Core"))?);
        let pending = control.prepare()?.unwrap();
        assert_eq!(pending.options(), Some(later));
        assert!(!control.accept(pending, || false)?); // Core became stale.
        let pending = control.prepare()?.unwrap();
        assert!(control.accept(pending, || true)?);
        assert_eq!(publisher.publish(Some(later))?, Publication::Current);

        assert_eq!(publisher.publish(None)?, Publication::Deferred);
        let pending = control.prepare()?.unwrap();
        assert_eq!(pending.options(), None);
        assert!(control.accept(pending, || true)?);
        assert!(control.prepare()?.is_none());
        assert_eq!(publisher.publish(None)?, Publication::Current);
        Ok(())
    }
}
