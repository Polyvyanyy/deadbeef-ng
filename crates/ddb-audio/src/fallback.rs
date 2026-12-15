use ddb_plugin_api::{
    AlsaRoute, AudioOutput, OutputDevice, OutputDiagnostics, OutputError, Render, WireFormat,
};

/// Preference-ordered output routing. An explicitly selected backend/device
/// never silently falls back; automatic routing tries only registered outputs.
#[derive(Default)]
pub struct FallbackOutput {
    outputs: Vec<(String, Box<dyn AudioOutput>)>,
    active: Option<usize>,
}

impl FallbackOutput {
    pub fn register(
        &mut self,
        name: impl Into<String>,
        backend: Box<dyn AudioOutput>,
    ) -> Result<(), OutputError> {
        let name = name.into();
        if name.is_empty() || name.contains('/') || self.outputs.iter().any(|(id, _)| *id == name) {
            return Err(OutputError::Unavailable(
                "invalid or duplicate output backend identifier".into(),
            ));
        }
        self.outputs.push((name, backend));
        Ok(())
    }

    /// Backend that still owns the stream, including after a failed stop.
    /// Ownership alone does not imply that audio is currently running.
    pub fn active_backend(&self) -> Option<&str> {
        self.active
            .and_then(|i| self.outputs.get(i))
            .map(|(name, _)| name.as_str())
    }

    fn control(&mut self) -> Result<&mut (dyn AudioOutput + 'static), OutputError> {
        self.active
            .and_then(|i| self.outputs.get_mut(i))
            .map(|(_, output)| output.as_mut())
            .ok_or_else(|| OutputError::Unavailable("no output backend is open".into()))
    }
}

impl AudioOutput for FallbackOutput {
    fn devices(&mut self) -> Result<Vec<OutputDevice>, OutputError> {
        let mut devices = Vec::new();
        let mut last_error = None;
        for (backend, output) in &mut self.outputs {
            match output.devices() {
                Ok(list) => devices.extend(list.into_iter().map(|d| OutputDevice {
                    id: format!("{backend}/{}", d.id),
                    name: format!("{} ({backend})", d.name),
                    hardware: d.hardware,
                })),
                Err(e) => last_error = Some(e),
            }
        }
        if devices.is_empty() {
            if let Some(error) = last_error {
                return Err(error);
            }
        }
        Ok(devices)
    }

    fn open(&mut self, device: Option<&str>, requested: WireFormat) -> Result<(), OutputError> {
        self.stop()?;
        if let Some(device) = device {
            let Some((backend, id)) = device.split_once('/') else {
                return Err(OutputError::Unavailable(
                    "explicit device must use backend/device syntax".into(),
                ));
            };
            let Some((i, (_, output))) = self
                .outputs
                .iter_mut()
                .enumerate()
                .find(|(_, (name, _))| name == backend)
            else {
                return Err(OutputError::Unavailable(
                    "selected output backend is not installed".into(),
                ));
            };
            output.open((!id.is_empty()).then_some(id), requested)?;
            self.active = Some(i);
            return Ok(());
        }

        let mut last_error = None;
        let mut unsupported = false;
        for (i, (_, output)) in self.outputs.iter_mut().enumerate() {
            match output.open(None, requested) {
                Ok(()) => {
                    self.active = Some(i);
                    return Ok(());
                }
                Err(OutputError::Unsupported(_)) => unsupported = true,
                Err(e @ (OutputError::Busy(_) | OutputError::Unavailable(_))) => {
                    last_error = Some(e)
                }
                Err(e) => return Err(e),
            }
        }
        if unsupported {
            Err(OutputError::Unsupported(requested))
        } else {
            Err(last_error
                .unwrap_or_else(|| OutputError::Unavailable("no audio outputs registered".into())))
        }
    }

    fn start(&mut self, source: Box<dyn Render>) -> Result<(), OutputError> {
        self.control()?.start(source)
    }
    fn set_active(&mut self, active: bool) -> Result<(), OutputError> {
        self.control()?.set_active(active)
    }
    fn delay_frames(&self) -> u64 {
        self.active
            .and_then(|i| self.outputs.get(i))
            .map_or(0, |(_, output)| output.delay_frames())
    }
    fn drain(&mut self) -> Result<(), OutputError> {
        self.control()?.drain()
    }
    fn poll_error(&mut self) -> Option<OutputError> {
        self.control().ok()?.poll_error()
    }
    fn diagnostics(&self) -> OutputDiagnostics {
        self.active
            .and_then(|i| self.outputs.get(i))
            .map_or_else(OutputDiagnostics::default, |(_, output)| {
                output.diagnostics()
            })
    }
    fn alsa_route(&self) -> Option<AlsaRoute> {
        self.active
            .and_then(|i| self.outputs.get(i))
            .and_then(|(_, output)| output.alsa_route())
    }
    fn stop(&mut self) -> Result<(), OutputError> {
        if let Some(i) = self.active {
            self.outputs[i].1.stop()?;
            self.active = None;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_plugin_api::WireEncoding;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Ownership {
        opened: bool,
        open_calls: usize,
        stop_calls: usize,
        refuse_stops: usize,
    }

    struct Mock(bool, Option<Arc<Mutex<Ownership>>>);
    impl AudioOutput for Mock {
        fn devices(&mut self) -> Result<Vec<OutputDevice>, OutputError> {
            if self.0 {
                Ok(vec![OutputDevice {
                    id: "default".into(),
                    name: "Test default".into(),
                    hardware: false,
                }])
            } else {
                Err(OutputError::Unavailable("test disconnected".into()))
            }
        }
        fn open(&mut self, _: Option<&str>, _: WireFormat) -> Result<(), OutputError> {
            self.devices()?;
            if let Some(ownership) = &self.1 {
                let mut state = ownership.lock().unwrap();
                state.open_calls += 1;
                state.opened = true;
            }
            Ok(())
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
            if let Some(ownership) = &self.1 {
                let mut state = ownership.lock().unwrap();
                state.stop_calls += 1;
                if state.refuse_stops > 0 {
                    state.refuse_stops -= 1;
                    return Err(OutputError::Busy("test handle is still owned".into()));
                }
                state.opened = false;
            }
            Ok(())
        }
        fn poll_error(&mut self) -> Option<OutputError> {
            None
        }
    }

    #[test]
    fn defaults_fall_back_but_explicit_devices_never_do() {
        let mut output = FallbackOutput::default();
        output
            .register("preferred", Box::new(Mock(false, None)))
            .unwrap();
        output
            .register("alternate", Box::new(Mock(true, None)))
            .unwrap();
        let format = WireFormat {
            rate: 48_000,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::S32Le,
        };
        assert_eq!(output.devices().unwrap()[0].id, "alternate/default");
        output.open(None, format).unwrap();
        assert_eq!(output.active_backend(), Some("alternate"));
        assert!(output.open(Some("preferred/default"), format).is_err());
        assert_eq!(output.active_backend(), None);
    }

    #[test]
    fn failed_release_preserves_backend_until_a_successful_stop() {
        let old = Arc::new(Mutex::new(Ownership {
            refuse_stops: 3,
            ..Ownership::default()
        }));
        let next = Arc::new(Mutex::new(Ownership::default()));
        let mut output = FallbackOutput::default();
        output
            .register("old", Box::new(Mock(true, Some(old.clone()))))
            .unwrap();
        output
            .register("next", Box::new(Mock(true, Some(next.clone()))))
            .unwrap();
        let format = WireFormat {
            rate: 48_000,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::S32Le,
        };

        output.open(Some("old/named"), format).unwrap();
        assert!(matches!(output.stop(), Err(OutputError::Busy(_))));
        assert_eq!(output.active_backend(), Some("old"));

        // Neither a different exact endpoint nor automatic routing may open
        // while the previous backend has not acknowledged release.
        assert!(matches!(
            output.open(Some("next/named"), format),
            Err(OutputError::Busy(_))
        ));
        assert!(matches!(
            output.open(None, format),
            Err(OutputError::Busy(_))
        ));
        {
            let current = old.lock().unwrap();
            let target = next.lock().unwrap();
            assert_eq!(
                (current.opened, current.open_calls, current.stop_calls),
                (true, 1, 3)
            );
            assert_eq!((target.opened, target.open_calls), (false, 0));
        }

        output.stop().unwrap();
        assert_eq!(output.active_backend(), None);
        assert!(!old.lock().unwrap().opened);
        output.open(Some("next/named"), format).unwrap();
        assert_eq!(output.active_backend(), Some("next"));
        assert_eq!(old.lock().unwrap().stop_calls, 4);
        assert_eq!(next.lock().unwrap().open_calls, 1);
    }
}
