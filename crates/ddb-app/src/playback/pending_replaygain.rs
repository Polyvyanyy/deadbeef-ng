//! Latest durable global fallback for one ordinary playback owner.

use crate::preferences::ReplayPreferences;
use ddb_core::device_profiles::ResolvedProfile;
use std::{
    io,
    sync::{Arc, Mutex, MutexGuard},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Publication {
    Current,
    Deferred,
}

pub(super) struct Publisher(Arc<Mutex<State>>);
pub(super) struct Control(Arc<Mutex<State>>);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Completion {
    Committed,
    Superseded,
    CoreChanged,
    BaselineFailure,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Admission {
    setting: ReplayPreferences,
    revision: u64,
    attempt: u64,
    pending: bool,
}

impl Admission {
    pub(super) fn setting(self) -> ReplayPreferences {
        self.setting
    }

    pub(super) fn pending(self) -> bool {
        self.pending
    }
}

struct State {
    revision: u64,
    attempt: u64,
    desired: ReplayPreferences,
    admitted: ReplayPreferences,
    opening: Option<Admission>,
    last_live: Option<(
        u64,
        ddb_plugin_api::EntryId,
        ddb_core::ShuffleMode,
        ddb_audio::ReplayGainProtection,
        bool,
    )>,
}

pub(super) fn global_fallback(profile: &ResolvedProfile) -> (Option<Publisher>, Option<Control>) {
    if profile.is_exact_profile() {
        (None, None)
    } else {
        let (publisher, control) = channel(ReplayPreferences::from(profile.profile().replaygain));
        (Some(publisher), Some(control))
    }
}

pub(super) fn channel(initial: ReplayPreferences) -> (Publisher, Control) {
    let state = Arc::new(Mutex::new(State {
        revision: 0,
        attempt: 0,
        desired: initial,
        admitted: initial,
        opening: None,
        last_live: None,
    }));
    (Publisher(state.clone()), Control(state))
}

fn lock(state: &Mutex<State>) -> io::Result<MutexGuard<'_, State>> {
    state
        .lock()
        .map_err(|_| io::Error::other("The ReplayGain settings mailbox is unavailable."))
}

impl Publisher {
    /// An absent request withdraws pending work; a saved Disabled policy is
    /// an ordinary, distinct setting. Do not change the active audio plan.
    pub(super) fn publish(&self, target: Option<ReplayPreferences>) -> io::Result<Publication> {
        let mut state = lock(&self.0)?;
        let request = target.unwrap_or(state.admitted);
        if request != state.desired {
            state.revision = state.revision.checked_add(1).ok_or_else(|| {
                io::Error::other("The ReplayGain settings revision is exhausted.")
            })?;
            state.desired = request;
        }
        Ok(if request == state.admitted {
            Publication::Current
        } else {
            Publication::Deferred
        })
    }
}

impl Control {
    pub(super) fn apply_live(
        &self,
        audio: &mut ddb_audio::Playback,
        entry: ddb_plugin_api::EntryId,
        tags: &ddb_plugin_api::TagMap,
        shuffle: ddb_core::ShuffleMode,
    ) -> io::Result<Option<ReplayPreferences>> {
        let mut state = lock(&self.0)?;
        let epoch = audio.transport_epoch();
        let protection = state.desired.protection();
        let limiter = audio.pcm_extended_signal().is_some_and(|(prepared, _)| prepared.limiter);
        let stamp = (epoch, entry, shuffle, protection, limiter);
        if state.opening.is_some()
            || (state.desired == state.admitted && state.last_live == Some(stamp))
        {
            return Ok(None);
        }
        if !audio.set_live_replaygain(
            epoch,
            entry,
            state.desired.for_playback(shuffle),
            tags,
            protection,
        ) {
            return Ok(None);
        }
        state.admitted = state.desired;
        state.last_live = Some(stamp);
        Ok(Some(state.admitted))
    }

    pub(super) fn prepare(&self) -> io::Result<Admission> {
        let mut state = lock(&self.0)?;
        state.attempt = state
            .attempt
            .checked_add(1)
            .ok_or_else(|| io::Error::other("The ReplayGain playback attempts are exhausted."))?;
        let admission = Admission {
            setting: state.desired,
            revision: state.revision,
            attempt: state.attempt,
            pending: state.desired != state.admitted,
        };
        // Claim baseline too: a Save while a baseline output is opening
        // must not acknowledge stale gain before the first audio poll.
        state.opening = Some(admission);
        Ok(admission)
    }

    pub(super) fn accept(
        &self,
        admission: Admission,
        ready: impl FnOnce() -> bool,
    ) -> io::Result<Completion> {
        self.complete(admission, false, false, ready)
    }

    pub(super) fn reject(
        &self,
        admission: Admission,
        other_policy_changed: bool,
        fail: impl FnOnce() -> bool,
    ) -> io::Result<Completion> {
        self.complete(admission, true, other_policy_changed, fail)
    }

    /// The inner callback is the single short exact Core decision. Never
    /// open/stop/seek/poll audio or acquire the route lock under this lock.
    fn complete(
        &self,
        admission: Admission,
        failed: bool,
        other_policy_changed: bool,
        commit: impl FnOnce() -> bool,
    ) -> io::Result<Completion> {
        let mut state = lock(&self.0)?;
        if state.opening != Some(admission) {
            return Ok(Completion::Superseded);
        }
        state.opening = None;
        if state.revision != admission.revision {
            return Ok(Completion::Superseded);
        }
        if failed && !(admission.pending || other_policy_changed) {
            // With no unapplied RG change, preserve the standard open
            // error handling, including the existing ALSA busy behavior.
            return Ok(Completion::BaselineFailure);
        }
        if !commit() {
            return Ok(Completion::CoreChanged);
        }
        if !failed {
            state.admitted = admission.setting;
        }
        Ok(Completion::Committed)
    }

    pub(super) fn discard(&self, admission: Admission) {
        if let Ok(mut state) = lock(&self.0) {
            if state.opening == Some(admission) {
                state.opening = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_core::{config::Preferences, ShuffleMode};

    fn policy(source: &str, processing: &str, preamp: f64, missing: f64) -> ReplayPreferences {
        let mut prefs = Preferences::default();
        prefs.set(Some("replaygain"), "source", source.into());
        prefs.set(Some("replaygain"), "processing", processing.into());
        prefs.set(Some("replaygain"), "preamp_db", preamp.into());
        prefs.set(Some("replaygain"), "missing_preamp_db", missing.into());
        ReplayPreferences::load(&prefs)
    }

    #[test]
    fn save_revert_and_failed_save_do_not_acknowledge_the_wrong_replaygain() -> io::Result<()> {
        let baseline = policy("album", "gain", 1.0, 3.0);
        let changed = policy("track", "gain_and_prevent_clipping", -2.0, 4.0);
        let (publisher, control) = channel(baseline);
        let old = control.prepare()?;
        assert_eq!(old.setting(), baseline);
        assert_eq!(publisher.publish(Some(changed))?, Publication::Deferred);
        assert_eq!(
            control.accept(old, || panic!("baseline reached Core after Save"))?,
            Completion::Superseded
        );
        let attempt = control.prepare()?;
        assert_eq!(attempt.setting(), changed);
        assert_eq!(publisher.publish(None)?, Publication::Current);
        assert_eq!(publisher.publish(Some(changed))?, Publication::Deferred);
        assert_eq!(
            control.reject(attempt, false, || panic!(
                "old source could consume the row"
            ))?,
            Completion::Superseded
        );

        // Failed persistence never calls publish; an identical durable save
        // during an open must also leave this exact ticket intact.
        let next = control.prepare()?;
        assert_eq!(publisher.publish(Some(changed))?, Publication::Deferred);
        assert_eq!(control.accept(next, || true)?, Completion::Committed);
        let active = control
            .prepare()?
            .setting()
            .for_playback(ShuffleMode::Albums)
            .unwrap();
        assert_eq!(active.mode, ddb_audio::ReplayGainMode::Track);
        assert_eq!(
            active.processing,
            ddb_audio::ReplayGainProcessing::GainAndPreventClipping
        );
        assert_eq!(active.preamp_db, -2.0);
        assert_eq!(active.missing_preamp_db, 4.0);
        Ok(())
    }

    #[test]
    fn disabled_is_a_saved_choice_and_failure_keeps_the_explicit_retry() -> io::Result<()> {
        let original = policy("album", "gain", 0.0, 0.0);
        let disabled = policy("track", "disabled", 1.0, 2.0);
        let (publisher, control) = channel(original);
        let baseline = control.prepare()?;
        assert_eq!(
            control.reject(baseline, false, || panic!(
                "ordinary open error was changed"
            ))?,
            Completion::BaselineFailure
        );
        assert_eq!(publisher.publish(Some(disabled))?, Publication::Deferred);
        let first = control.prepare()?;
        assert_eq!(
            control.reject(first, false, || false)?,
            Completion::CoreChanged
        );
        let retry = control.prepare()?;
        assert_eq!(
            control.reject(retry, false, || true)?,
            Completion::Committed
        );
        let retry = control.prepare()?;
        assert_eq!(retry.setting(), disabled);
        assert!(retry.setting().for_playback(ShuffleMode::None).is_none());
        assert_eq!(control.accept(retry, || true)?, Completion::Committed);
        assert_eq!(publisher.publish(Some(disabled))?, Publication::Current);
        Ok(())
    }
}
