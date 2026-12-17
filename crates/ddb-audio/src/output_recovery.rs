//! Opt-in recovery of an ordinary PCM route. A switch is requested by a real
//! backend loss, but the playback owner releases the old stream and rebuilds
//! its producer; a callback never carries a renderer to another backend.
use ddb_plugin_api::{
    AlsaRoute, AudioOutput, OutputDevice, OutputDiagnostics, OutputError, OutputRecoveryPolicy,
    Render, WireFormat,
};
use std::sync::{
    atomic::{AtomicBool, AtomicU8, Ordering},
    Arc,
};

#[derive(Clone)]
pub struct OutputPolicyControl {
    flags: Arc<AtomicU8>,
    alsa_resampling: Arc<AtomicBool>,
    resampling_override: Arc<AtomicU8>,
    resampling_applied: Arc<AtomicU8>,
    hardware_alsa_only: Arc<AtomicBool>,
}

impl Default for OutputPolicyControl {
    fn default() -> Self {
        Self::new(OutputRecoveryPolicy::default())
    }
}

impl OutputPolicyControl {
    pub fn new(policy: OutputRecoveryPolicy) -> Self {
        let out = Self {
            flags: Arc::new(AtomicU8::new(0)),
            alsa_resampling: Arc::new(AtomicBool::new(policy.alsa_resampling)),
            resampling_override: Arc::new(AtomicU8::new(0)),
            resampling_applied: Arc::new(AtomicU8::new(0)),
            hardware_alsa_only: Arc::new(AtomicBool::new(policy.hardware_alsa_only)),
        };
        out.publish(policy);
        out
    }

    pub fn publish(&self, policy: OutputRecoveryPolicy) {
        let flags =
            u8::from(policy.reopen_alsa_on_rate_change) | (u8::from(policy.auto_fallback) << 1);
        self.flags.store(flags, Ordering::Release);
        self.hardware_alsa_only
            .store(policy.hardware_alsa_only, Ordering::Release);
        self.alsa_resampling
            .store(policy.alsa_resampling, Ordering::Release);
    }

    pub fn policy(&self) -> OutputRecoveryPolicy {
        let flags = self.flags.load(Ordering::Acquire);
        OutputRecoveryPolicy {
            hardware_alsa_only: self.hardware_alsa_only.load(Ordering::Acquire),
            reopen_alsa_on_rate_change: flags & 1 != 0,
            alsa_resampling: self.alsa_resampling.load(Ordering::Acquire),
            auto_fallback: flags & 2 != 0,
        }
    }

    pub fn applied_resampling_flag(&self) -> Arc<AtomicU8> {
        self.resampling_applied.clone()
    }

    pub fn resampling_override_flag(&self) -> Arc<AtomicU8> {
        self.resampling_override.clone()
    }

    pub fn alsa_resampling_flag(&self) -> Arc<AtomicBool> {
        self.alsa_resampling.clone()
    }
    pub fn hardware_alsa_only_flag(&self) -> Arc<AtomicBool> {
        self.hardware_alsa_only.clone()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmBackend {
    PipeWire,
    Alsa,
}

#[derive(Clone)]
pub struct OutputRecoveryControl {
    policy: OutputPolicyControl,
    recovery: Arc<AtomicU8>,
    preferred: PcmBackend,
    exact_pcm: Arc<AtomicBool>,
}

impl OutputRecoveryControl {
    const ACTIVE: u8 = 1;
    const ALTERNATE: u8 = 2;
    const RETRY_ALTERNATE: u8 = 4;

    pub fn active_backend(&self) -> Option<PcmBackend> {
        let state = self.recovery.load(Ordering::Acquire);
        if state & Self::ACTIVE == 0 {
            return None;
        }
        Some(if state & Self::ALTERNATE == 0 {
            self.preferred
        } else {
            match self.preferred {
                PcmBackend::Alsa => PcmBackend::PipeWire,
                PcmBackend::PipeWire => PcmBackend::Alsa,
            }
        })
    }

    pub fn policy(&self) -> OutputRecoveryPolicy {
        self.policy.policy()
    }

    pub fn preferred_backend(&self) -> PcmBackend {
        self.preferred
    }

    pub(crate) fn set_exact_pcm(&self, exact: bool) {
        self.exact_pcm.store(exact, Ordering::Release);
    }

    pub(crate) fn observed_resampling(&self) -> Option<bool> {
        match self.policy.resampling_applied.load(Ordering::Acquire) {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        }
    }

    fn fallback_allowed(&self) -> bool {
        !self.exact_pcm.load(Ordering::Acquire) && self.policy().auto_fallback
    }

    pub(crate) fn override_resampling(&self, enabled: Option<bool>) {
        self.policy.resampling_override.store(
            enabled.map_or(0, |value| if value { 2 } else { 1 }),
            Ordering::Release,
        );
    }

    pub(crate) fn clear_retry(&self) {
        self.recovery
            .fetch_and(!Self::RETRY_ALTERNATE, Ordering::AcqRel);
    }

    pub(crate) fn accept_backend_retry(&self) -> bool {
        let state = self.recovery.load(Ordering::Acquire);
        state & Self::RETRY_ALTERNATE != 0 && self.fallback_allowed()
    }
}

/// This wrapper is only constructed for ordinary routes by the app. Its
/// format check is an independent guard so raw DSD never takes an alternate.
pub struct RecoveringOutput {
    primary: Box<dyn AudioOutput>,
    alternate: Option<Box<dyn AudioOutput>>,
    active: Option<bool>,
    control: OutputRecoveryControl,
    raw: bool,
}

impl RecoveringOutput {
    pub fn new(
        primary: Box<dyn AudioOutput>,
        alternate: Option<Box<dyn AudioOutput>>,
        preferred: PcmBackend,
        policy: OutputPolicyControl,
    ) -> (Self, OutputRecoveryControl) {
        let control = OutputRecoveryControl {
            policy,
            preferred,
            recovery: Arc::new(AtomicU8::new(0)),
            exact_pcm: Arc::new(AtomicBool::new(false)),
        };
        (
            Self {
                primary,
                alternate,
                active: None,
                control: control.clone(),
                raw: false,
            },
            control,
        )
    }

    fn active_mut(&mut self) -> Result<&mut dyn AudioOutput, OutputError> {
        match self.active {
            Some(false) => Ok(self.primary.as_mut()),
            Some(true) => match &mut self.alternate {
                Some(output) => Ok(output.as_mut()),
                None => Err(OutputError::Unavailable(
                    "alternate PCM output is missing".into(),
                )),
            },
            None => Err(OutputError::Unavailable("no PCM output is open".into())),
        }
    }

    fn active_ref(&self) -> Option<&dyn AudioOutput> {
        if self.active? {
            self.alternate.as_deref()
        } else {
            Some(self.primary.as_ref())
        }
    }

    fn note_fault(&self, fault: &OutputError) {
        if matches!(fault, OutputError::Unavailable(_))
            && self.active == Some(false)
            && !self.raw
            && self.alternate.is_some()
            && self.control.fallback_allowed()
        {
            self.control
                .recovery
                .fetch_or(OutputRecoveryControl::RETRY_ALTERNATE, Ordering::AcqRel);
        }
    }

    fn set_active_backend(&mut self, alternate: bool) {
        self.active = Some(alternate);
        self.control.recovery.store(
            OutputRecoveryControl::ACTIVE
                | if alternate {
                    OutputRecoveryControl::ALTERNATE
                } else {
                    0
                },
            Ordering::Release,
        );
    }
}

impl AudioOutput for RecoveringOutput {
    fn devices(&mut self) -> Result<Vec<OutputDevice>, OutputError> {
        self.primary.devices()
    }

    fn open(&mut self, device: Option<&str>, requested: WireFormat) -> Result<(), OutputError> {
        let retry = self.control.accept_backend_retry();
        self.stop()?;
        self.raw = requested.is_passthrough();
        if !self.raw && self.control.fallback_allowed() {
            if retry {
                let alternate = self.alternate.as_mut().ok_or_else(|| {
                    OutputError::Unavailable("alternate PCM output is missing".into())
                })?;
                alternate.open(None, requested)?;
                self.set_active_backend(true);
                return Ok(());
            }
            match self.primary.open(device, requested) {
                Ok(()) => {}
                // Busy and unsupported formats are not evidence of a dead
                // server. Preserve named-device/format semantics for them.
                Err(error @ OutputError::Unavailable(_)) => {
                    let Some(alternate) = &mut self.alternate else {
                        return Err(error);
                    };
                    self.primary.stop()?;
                    alternate.open(None, requested).map_err(|fallback| {
                        OutputError::Unavailable(format!(
                        "selected PCM output failed: {error}; alternate output failed: {fallback}"
                    ))
                    })?;
                    self.set_active_backend(true);
                    return Ok(());
                }
                Err(error) => return Err(error),
            }
        } else {
            self.primary.open(device, requested)?;
        }
        self.set_active_backend(false);
        Ok(())
    }

    fn start(&mut self, source: Box<dyn Render>) -> Result<(), OutputError> {
        self.active_mut()?.start(source)
    }
    fn set_active(&mut self, active: bool) -> Result<(), OutputError> {
        self.active_mut()?.set_active(active)
    }
    fn delay_frames(&self) -> u64 {
        self.active_ref().map_or(0, AudioOutput::delay_frames)
    }
    fn drain(&mut self) -> Result<(), OutputError> {
        let result = self.active_mut()?.drain();
        if let Err(fault) = &result {
            self.note_fault(fault);
        }
        result
    }

    fn stop(&mut self) -> Result<(), OutputError> {
        if self.active.is_some() {
            self.active_mut()?.stop()?;
            self.active = None;
            // Retain the one pending alternate request until the next open.
            self.control
                .recovery
                .fetch_and(OutputRecoveryControl::RETRY_ALTERNATE, Ordering::AcqRel);
        }
        Ok(())
    }

    fn poll_error(&mut self) -> Option<OutputError> {
        let fault = self.active_mut().ok()?.poll_error()?;
        self.note_fault(&fault);
        Some(fault)
    }

    fn diagnostics(&self) -> OutputDiagnostics {
        self.active_ref()
            .map_or_else(OutputDiagnostics::default, AudioOutput::diagnostics)
    }

    fn alsa_route(&self) -> Option<AlsaRoute> {
        self.active_ref().and_then(AudioOutput::alsa_route)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_plugin_api::WireEncoding;

    struct Probe {
        online: bool,
        opens: Arc<AtomicU8>,
    }

    impl AudioOutput for Probe {
        fn devices(&mut self) -> Result<Vec<OutputDevice>, OutputError> {
            Ok(Vec::new())
        }
        fn open(&mut self, _: Option<&str>, _: WireFormat) -> Result<(), OutputError> {
            self.opens.fetch_add(1, Ordering::Relaxed);
            if self.online {
                Ok(())
            } else {
                Err(OutputError::Unavailable("mock disconnect".into()))
            }
        }
        fn start(&mut self, _: Box<dyn Render>) -> Result<(), OutputError> {
            Ok(())
        }
        fn set_active(&mut self, _: bool) -> Result<(), OutputError> {
            Ok(())
        }
        fn delay_frames(&self) -> u64 {
            0
        }
        fn drain(&mut self) -> Result<(), OutputError> {
            Ok(())
        }
        fn stop(&mut self) -> Result<(), OutputError> {
            Ok(())
        }
        fn poll_error(&mut self) -> Option<OutputError> {
            None
        }
    }

    #[test]
    fn real_failure_enters_alternate_only_for_opted_in_ordinary_pcm() {
        let alternate = Arc::new(AtomicU8::new(0));
        let (mut output, control) = RecoveringOutput::new(
            Box::new(Probe {
                online: false,
                opens: Arc::new(AtomicU8::new(0)),
            }),
            Some(Box::new(Probe {
                online: true,
                opens: alternate.clone(),
            })),
            PcmBackend::PipeWire,
            OutputPolicyControl::default(),
        );
        let wire = WireFormat {
            rate: 176_400,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::S32Le,
        };
        assert!(output.open(Some("named"), wire).is_err());
        control.policy.publish(OutputRecoveryPolicy {
            auto_fallback: true,
            ..OutputRecoveryPolicy::default()
        });
        assert!(output
            .open(
                Some("named"),
                WireFormat {
                    encoding: WireEncoding::DopS32Le,
                    ..wire
                }
            )
            .is_err());
        control.set_exact_pcm(true);
        assert!(output.open(Some("named"), wire).is_err());
        assert_eq!(alternate.load(Ordering::Relaxed), 0);
        control.set_exact_pcm(false);
        output.open(Some("named"), wire).unwrap();
        assert_eq!(control.active_backend(), Some(PcmBackend::Alsa));
        assert_eq!(alternate.load(Ordering::Relaxed), 1);
    }
}
