//! Keep an explicitly selected ALSA identity bound to the resolved PipeWire node.
use ddb_cli::Output;
use std::io;

#[derive(Clone, Debug, Default)]
pub(crate) enum OutputBinding {
    #[default]
    Ordinary,
    #[cfg(feature = "pipewire")]
    PipeWireAlsa(ddb_output_pipewire::ResolvedAlsaSink),
    #[cfg(feature = "pipewire")]
    RefusedAlsa(String),
}

#[cfg(feature = "pipewire")]
fn is_pipewire_alsa(backend: Output, device: &str) -> bool {
    backend == Output::PipeWire && device.starts_with("hw:")
}

#[cfg(feature = "pipewire")]
fn resolve_alias(device: &str) -> io::Result<ddb_output_pipewire::ResolvedAlsaSink> {
    ddb_output_pipewire::resolve_alsa_sink(device).map_err(io::Error::other)
}

/// Resolve the name used to store or look up endpoint-scoped preferences.
/// Never accept a failed alias as a PipeWire node name or transfer DoP consent.
#[cfg(feature = "gtk4")]
pub(crate) fn preference_endpoint(backend: Output, device: &str) -> io::Result<String> {
    #[cfg(feature = "pipewire")]
    if is_pipewire_alsa(backend, device) {
        return resolve_alias(device).map(|sink| sink.node_name().to_owned());
    }
    let _ = backend;
    Ok(device.to_owned())
}

impl OutputBinding {
    pub(crate) fn resolve(backend: Output, device: Option<&str>) -> Self {
        #[cfg(feature = "pipewire")]
        if let Some(alias) = device.filter(|device| is_pipewire_alsa(backend, device)) {
            return match resolve_alias(alias) {
                Ok(sink) => Self::PipeWireAlsa(sink),
                Err(reason) => Self::RefusedAlsa(format!(
                    "No exact PipeWire sink for {alias}: {reason}. Select the device in Sound preferences or reconnect it and restart. No other output was selected.",
                )),
            };
        }
        let _ = (backend, device);
        Self::Ordinary
    }

    #[cfg(feature = "pipewire")]
    pub(crate) fn node_name(&self) -> Option<&str> {
        match self {
            Self::PipeWireAlsa(sink) => Some(sink.node_name()),
            _ => None,
        }
    }

    pub(crate) fn is_alias(&self) -> bool {
        !matches!(self, Self::Ordinary)
    }

    pub(crate) fn refusal(&self) -> Option<&str> {
        match self {
            #[cfg(feature = "pipewire")]
            Self::RefusedAlsa(reason) => Some(reason),
            _ => None,
        }
    }

    #[cfg(feature = "pipewire")]
    pub(crate) fn refuse(&mut self, reason: &str) {
        *self = Self::RefusedAlsa(format!(
            "{reason}. Change the output in Sound preferences. No other output was selected."
        ));
    }
}

#[cfg(feature = "pipewire")]
pub(crate) struct UnavailableAlias(pub String);

#[cfg(feature = "pipewire")]
impl UnavailableAlias {
    fn refusal(&self) -> ddb_plugin_api::OutputError {
        ddb_plugin_api::OutputError::Unavailable(self.0.clone())
    }
}

#[cfg(feature = "pipewire")]
impl ddb_plugin_api::AudioOutput for UnavailableAlias {
    fn devices(
        &mut self,
    ) -> Result<Vec<ddb_plugin_api::OutputDevice>, ddb_plugin_api::OutputError> {
        Err(self.refusal())
    }
    fn open(
        &mut self,
        _device: Option<&str>,
        _requested: ddb_plugin_api::WireFormat,
    ) -> Result<(), ddb_plugin_api::OutputError> {
        Err(self.refusal())
    }
    fn start(
        &mut self,
        _source: Box<dyn ddb_plugin_api::Render>,
    ) -> Result<(), ddb_plugin_api::OutputError> {
        Err(self.refusal())
    }
    fn set_active(&mut self, _active: bool) -> Result<(), ddb_plugin_api::OutputError> {
        Err(self.refusal())
    }
    fn delay_frames(&self) -> u64 {
        0
    }
    fn drain(&mut self) -> Result<(), ddb_plugin_api::OutputError> {
        Err(self.refusal())
    }
    fn stop(&mut self) -> Result<(), ddb_plugin_api::OutputError> {
        Ok(())
    }
    fn poll_error(&mut self) -> Option<ddb_plugin_api::OutputError> {
        None
    }
}
