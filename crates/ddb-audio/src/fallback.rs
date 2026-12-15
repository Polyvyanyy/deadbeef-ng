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
        if let Some(i) = self.active.take() {
            self.outputs[i].1.stop()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_plugin_api::WireEncoding;

    struct Mock(bool);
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
            self.devices().map(|_| ())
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
    fn defaults_fall_back_but_explicit_devices_never_do() {
        let mut output = FallbackOutput::default();
        output.register("preferred", Box::new(Mock(false))).unwrap();
        output.register("alternate", Box::new(Mock(true))).unwrap();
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
}
