//! Latest saved ordinary PCM format for this already selected playback owner.

use ddb_audio::{PcmPlanFormat, PcmPrecisionPolicy, PcmRatePolicy, Playback, PlaybackError};
use ddb_plugin_api::Encoding;
use std::{
    io,
    sync::{Arc, Mutex},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PcmFormatRequest {
    pub rate: PcmRatePolicy,
    pub precision: PcmPrecisionPolicy,
}

impl PcmFormatRequest {
    fn pair_differs(self, other: Self) -> bool {
        self.rate != other.rate
            || self.precision.override_precision != other.precision.override_precision
    }

    fn plan_format(self) -> io::Result<PcmPlanFormat> {
        PcmPlanFormat::new(self.rate, self.precision.override_precision)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Publication {
    Current,
    Deferred,
}

#[derive(Clone)]
pub(crate) struct NextPcmPlan(Arc<Mutex<State>>);

pub(super) struct Control {
    inner: Arc<Mutex<State>>,
    initial: PcmFormatRequest,
    installed_width: PcmPrecisionPolicy,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Choice {
    generation: u64,
    request: PcmFormatRequest,
    format_change: bool,
}

struct State {
    adopted: bool,
    generation: u64,
    target: PcmFormatRequest,
    admitted: PcmFormatRequest,
    in_flight: Option<Choice>,
}

impl State {
    fn select(&self, initial: PcmFormatRequest, encoding: Encoding) -> Option<Choice> {
        if !self.adopted {
            return None;
        }
        // Keep an already accepted rate/depth on later eligible opens while a
        // widening-only edit waits for an original 8/16-bit integer source.
        let request = if self.target.pair_differs(self.admitted)
            || matches!(encoding, Encoding::S32 { valid_bits: 8 | 16 })
        {
            self.target
        } else {
            self.admitted
        };
        let format_change = request.pair_differs(initial) || request.pair_differs(self.admitted);
        (request != self.admitted || format_change).then_some(Choice {
            generation: self.generation,
            request,
            format_change,
        })
    }

    fn clear_flight(&mut self, choice: Choice) {
        if self.in_flight == Some(choice) {
            self.in_flight = None;
        }
    }

    fn record_admission(&mut self, choice: Choice) -> bool {
        self.clear_flight(choice);
        // This becomes the actual accepted plan; a newer Save remains the
        // desired target, even if the old endpoint was blocking in open.
        self.admitted = choice.request;
        self.generation == choice.generation && self.target == choice.request
    }
}

pub(super) fn channel(initial: PcmFormatRequest) -> (NextPcmPlan, Control) {
    let shared = Arc::new(Mutex::new(State {
        adopted: false,
        generation: 0,
        target: initial,
        admitted: initial,
        in_flight: None,
    }));
    (
        NextPcmPlan(shared.clone()),
        Control {
            inner: shared,
            initial,
            installed_width: initial.precision,
        },
    )
}

impl NextPcmPlan {
    /// Call only after durable Save, and only for the exact running route
    /// and unchanged non-PCM context. None cancels pending changes for this
    /// owner but does not revoke a format the owner already admitted.
    pub(crate) fn publish(&self, target: Option<PcmFormatRequest>) -> io::Result<Publication> {
        if let Some(target) = target {
            target.plan_format()?;
        }
        let mut state = self
            .0
            .lock()
            .map_err(|_| io::Error::other("the PCM settings mailbox is unavailable"))?;
        let request = target.unwrap_or(state.admitted);
        if state.target != request {
            state.generation = state
                .generation
                .checked_add(1)
                .ok_or_else(|| io::Error::other("PCM settings revision exhausted"))?;
            state.target = request;
        }
        state.adopted = true;
        Ok(
            if request == state.admitted
                && state
                    .in_flight
                    .is_none_or(|opening| opening.request == request)
            {
                Publication::Current
            } else {
                Publication::Deferred
            },
        )
    }
}

#[derive(Debug)]
pub(super) struct Admission {
    choice: Choice,
    previous_width: PcmPrecisionPolicy,
    plan_format: Option<PcmPlanFormat>,
}

impl Admission {
    pub(super) fn plan_format(&self) -> Option<PcmPlanFormat> {
        self.plan_format
    }

    pub(super) fn owns_explicit_format(&self) -> bool {
        self.choice.format_change
    }
}

impl Control {
    pub(super) fn adopted(&self) -> bool {
        self.inner.lock().map_or(true, |state| state.adopted)
    }

    pub(super) fn prepare(
        &mut self,
        audio: &mut Playback,
        encoding: Encoding,
    ) -> Result<Option<Admission>, PlaybackError> {
        let (choice, plan_format) = {
            let mut state = self
                .inner
                .lock()
                .map_err(|_| io::Error::other("the PCM settings mailbox is unavailable"))?;
            let Some(choice) = state.select(self.initial, encoding) else {
                return Ok(None);
            };
            let plan_format = if choice.request.pair_differs(self.initial) {
                Some(choice.request.plan_format()?)
            } else {
                None
            };
            // This non-I/O claim is the new plan's format boundary. A
            // newer Save doesn't wait for or rewrite the pending open.
            state.in_flight = Some(choice);
            (choice, plan_format)
        };
        // Keep the independent legacy widening baseline for subsequent
        // pipelines, but never copy the plan-only forced depth into it.
        let width = PcmPrecisionPolicy {
            override_precision: self.initial.precision.override_precision,
            ..choice.request.precision
        };
        let previous_width = self.installed_width;
        if width != previous_width {
            if let Err(error) = audio.configure_pcm_precision_policy(width) {
                self.clear_flight(choice);
                return Err(error);
            }
            self.installed_width = width;
        }
        Ok(Some(Admission {
            choice,
            previous_width,
            plan_format,
        }))
    }

    /// An admission is not an audible receipt. This happens only after a
    /// successful exact open and Core accepts the same playback start.
    pub(super) fn accept(&self, admission: Admission) {
        if let Ok(mut state) = self.inner.lock() {
            state.record_admission(admission.choice);
        }
    }

    fn clear_flight(&self, choice: Choice) {
        if let Ok(mut state) = self.inner.lock() {
            state.clear_flight(choice);
        }
    }

    /// Call after dropping/stopping the failed or stale plan. Do not consume
    /// the desired generation and do not leak its widening into later opens.
    pub(super) fn rollback(
        &mut self,
        audio: &mut Playback,
        admission: Admission,
    ) -> Result<(), PlaybackError> {
        self.clear_flight(admission.choice);
        let prior = admission.previous_width;
        if prior != self.installed_width {
            audio.configure_pcm_precision_policy(prior)?;
            self.installed_width = prior;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "null-output")]
    #[test]
    fn saved_format_pair_is_published_only_for_the_exact_running_context() -> io::Result<()> {
        use crate::preferences::Settings;
        use ddb_cli::Output;
        use ddb_core::config::Preferences;
        use ddb_gtk4::files::{DitherSetting, PcmPrecisionOverride, PcmRateSetting};

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("preferences.json");
        let mut startup = Preferences::default();
        startup.set(Some("output"), "backend", "null".into());
        startup.save(&path)?;
        let initial = PcmFormatRequest {
            rate: PcmRatePolicy::Original,
            precision: PcmPrecisionPolicy::default(),
        };
        let (sender, _) = channel(initial);
        let settings = Settings::new(path.clone(), Output::Null)
            .with_dsp_startup_context(&startup, true)
            .with_next_pcm_plan(Some(sender.clone()), true);

        let mut draft = settings.load()?.values;
        draft.pcm_rate = PcmRateSetting::Fixed(96_000);
        draft.pcm_precision.override_precision = Some(PcmPrecisionOverride::S24);
        let saved = settings.save_report(draft.clone(), false)?;
        assert!(saved
            .effects
            .footer(None)
            .contains("next eligible new PCM stream"));
        let target = sender.0.lock().unwrap().target;
        assert_eq!(target.rate, PcmRatePolicy::Fixed(96_000));
        assert_eq!(
            target.precision.override_precision,
            Some(ddb_audio::PcmPrecision::S24)
        );

        let mut invalid = draft.clone();
        invalid.pcm_rate = PcmRateSetting::Fixed(0);
        assert!(settings.save_report(invalid, false).is_err());
        assert_eq!(sender.0.lock().unwrap().target, target);

        // An intervening non-PCM intent cannot forward a staged format
        // to a different context. The exact startup context can requeue it.
        let mut foreign_context = draft.clone();
        foreign_context.dsp.dither = DitherSetting::Tpdf;
        let foreign = settings.save_report(foreign_context, false)?;
        assert!(!foreign
            .effects
            .footer(None)
            .contains("next eligible new PCM stream"));
        assert_eq!(sender.0.lock().unwrap().target, initial);
        let restored = settings.save_report(draft.clone(), false)?;
        assert!(restored
            .effects
            .footer(None)
            .contains("next eligible new PCM stream"));
        assert_eq!(sender.0.lock().unwrap().target, target);

        let (restricted, _) = channel(initial);
        let cli_settings = Settings::new(path, Output::Null)
            .with_dsp_startup_context(&startup, false)
            .with_next_pcm_plan(Some(restricted.clone()), false);
        draft.pcm_rate = PcmRateSetting::Fixed(48_000);
        assert!(!cli_settings
            .save_report(draft, false)?
            .effects
            .footer(None)
            .contains("next eligible new PCM stream"));
        assert_eq!(restricted.0.lock().unwrap().target, initial);
        Ok(())
    }

    fn original() -> PcmFormatRequest {
        PcmFormatRequest {
            rate: PcmRatePolicy::Original,
            precision: PcmPrecisionPolicy::default(),
        }
    }

    fn request(hz: u32) -> PcmFormatRequest {
        PcmFormatRequest {
            rate: PcmRatePolicy::Fixed(hz),
            ..original()
        }
    }

    #[test]
    fn an_old_ack_cannot_consume_a_newer_saved_pair_or_undo_a_revert() {
        let initial = original();
        let (tx, rx) = channel(initial);
        assert!(!rx.adopted());
        assert_eq!(
            tx.publish(Some(request(48_000))).unwrap(),
            Publication::Deferred
        );
        let offer = || {
            rx.inner
                .lock()
                .unwrap()
                .select(initial, Encoding::F32)
                .unwrap()
        };
        let old = offer();
        assert_eq!(
            tx.publish(Some(request(96_000))).unwrap(),
            Publication::Deferred
        );
        let current = offer();
        assert_ne!(old.generation, current.generation);
        assert_eq!(
            tx.publish(Some(current.request)).unwrap(),
            Publication::Deferred
        );
        assert_eq!(offer().generation, current.generation);
        assert!(!rx.inner.lock().unwrap().record_admission(old));
        assert_eq!(offer().request, current.request);
        assert!(tx.publish(Some(request(7_999))).is_err());
        assert_eq!(offer().generation, current.generation);
        assert_eq!(tx.publish(Some(initial)).unwrap(), Publication::Deferred);
        assert!(!rx.inner.lock().unwrap().record_admission(current));
        assert_eq!(offer().request, initial);
        let reverted = offer();
        assert!(rx.inner.lock().unwrap().record_admission(reverted));
    }

    #[test]
    fn revert_during_open_is_not_reported_current_and_old_open_cannot_drop_it() {
        let initial = original();
        let (tx, rx) = channel(initial);
        tx.publish(Some(request(96_000))).unwrap();
        let opening = {
            let mut state = rx.inner.lock().unwrap();
            let choice = state.select(initial, Encoding::F32).unwrap();
            state.in_flight = Some(choice);
            choice
        };
        assert_eq!(tx.publish(Some(initial)).unwrap(), Publication::Deferred);
        let mut state = rx.inner.lock().unwrap();
        assert!(!state.record_admission(opening));
        assert_eq!(state.in_flight, None);
        assert_eq!(state.admitted, opening.request);
        assert_eq!(
            state.select(initial, Encoding::F32).unwrap().request,
            initial
        );
    }

    #[cfg(feature = "null-output")]
    #[test]
    fn failed_new_pair_restores_width_without_consuming_the_saved_request() {
        let initial = original();
        let (tx, mut owner) = channel(initial);
        let mut desired = request(96_000);
        desired.precision.widen_16_to_24 = true;
        desired.precision.override_precision = Some(ddb_audio::PcmPrecision::S32);
        tx.publish(Some(desired)).unwrap();
        let mut audio = Playback::new(
            Box::new(ddb_output_null::NullOutput::default()),
            ddb_audio::PlaybackOptions {
                device: Some("null".into()),
                ..Default::default()
            },
        );
        let source = Encoding::S32 { valid_bits: 16 };
        let admission = owner.prepare(&mut audio, source).unwrap().unwrap();
        assert!(admission.plan_format().is_some());
        assert!(owner.installed_width.widen_16_to_24);
        assert_eq!(owner.installed_width.override_precision, None);
        assert_eq!(audio.negotiated_format(), None);
        owner.rollback(&mut audio, admission).unwrap();
        assert_eq!(owner.installed_width, initial.precision);
        assert_eq!(audio.negotiated_format(), None);
        let state = owner.inner.lock().unwrap();
        assert_eq!(state.in_flight, None);
        assert_eq!(state.admitted, initial);
        assert_eq!(state.select(initial, source).unwrap().request, desired);
    }

    #[test]
    fn widening_only_waits_for_eight_or_sixteen_bits_and_cancel_keeps_admitted_pair() {
        let initial = original();
        let (tx, rx) = channel(initial);
        let pair = request(96_000);
        tx.publish(Some(pair)).unwrap();
        {
            let mut state = rx.inner.lock().unwrap();
            let choice = state.select(initial, Encoding::F32).unwrap();
            assert!(state.record_admission(choice));
        }
        let mut together = pair;
        together.precision.widen_16_to_24 = true;
        tx.publish(Some(together)).unwrap();
        {
            let state = rx.inner.lock().unwrap();
            assert_eq!(state.select(initial, Encoding::F32).unwrap().request, pair);
            assert_eq!(
                state
                    .select(initial, Encoding::S32 { valid_bits: 16 })
                    .unwrap()
                    .request,
                together
            );
        }
        assert_eq!(tx.publish(None).unwrap(), Publication::Current);
        let state = rx.inner.lock().unwrap();
        assert_eq!(
            state
                .select(initial, Encoding::S32 { valid_bits: 16 })
                .unwrap()
                .request,
            pair
        );
    }
}
