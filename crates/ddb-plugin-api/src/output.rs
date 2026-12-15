use crate::Format;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WireEncoding {
    S16Le,
    S24PackedLe,
    S24Le,
    S32Le,
    F32Le,
    Dop24PackedLe,
    DopS32Le,
    NativeDsd { word: DsdWord, order: BitOrder },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DsdWord {
    U8,
    U16Be,
    U16Le,
    U32Be,
    U32Le,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BitOrder {
    MsbFirst,
    LsbFirst,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WireFormat {
    /// Transport frames per second, which differ from source frames for DSD.
    pub rate: u32,
    pub channels: u16,
    pub channel_mask: u32,
    pub encoding: WireEncoding,
}

impl WireFormat {
    pub const fn frame_bytes(self) -> usize {
        use WireEncoding::*;
        let bytes = match self.encoding {
            S16Le => 2,
            S24PackedLe | Dop24PackedLe => 3,
            S24Le | S32Le | F32Le | DopS32Le => 4,
            NativeDsd { word, .. } => match word {
                DsdWord::U8 => 1,
                DsdWord::U16Be | DsdWord::U16Le => 2,
                DsdWord::U32Be | DsdWord::U32Le => 4,
            },
        };
        bytes * self.channels as usize
    }

    pub const fn is_passthrough(self) -> bool {
        use WireEncoding::*;
        matches!(self.encoding, Dop24PackedLe | DopS32Le | NativeDsd { .. })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RenderReport {
    pub media_frames: usize,
    pub output_frames: usize,
    pub eof: bool,
}

/// The output owns this object and calls it on the audio thread. The sink borrows
/// a whole-frame buffer for one callback. No allocation, locks, I/O or unwinding.
pub trait Render: Send + 'static {
    fn format(&self) -> WireFormat;
    /// Output frames include format-correct underrun silence. A final tail may be
    /// short; bytes beyond output_frames are not valid. Media frames exclude silence
    /// inserted by the output and never advance during an underrun.
    fn render(&mut self, dst: &mut [u8]) -> RenderReport;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OutputDevice {
    pub id: String,
    pub name: String,
    pub hardware: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OutputError {
    Busy(String),
    Unavailable(String),
    Unsupported(WireFormat),
    Backend(String),
}

impl std::fmt::Display for OutputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(message) => write!(f, "output busy: {message}"),
            Self::Unavailable(message) => write!(f, "output unavailable: {message}"),
            Self::Unsupported(format) => write!(f, "unsupported output format: {format:?}"),
            Self::Backend(message) => write!(f, "output error: {message}"),
        }
    }
}

impl std::error::Error for OutputError {}

/// Facts observed by the output backend. `None` means not known or not checked.
///
/// These observations do not establish the physical DAC's format or behavior.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutputDiagnostics {
    /// Observed graph rate, not the transport format requested from the backend.
    pub graph_rate_hz: Option<u32>,
    /// Whether the observed sink volume is exactly unity.
    pub sink_volume_unity: Option<bool>,
    /// Whether the backend verified a raw link along the path it can observe.
    pub raw_link_verified: Option<bool>,
}

/// Type observed on the opened ALSA PCM handle, not a physical DAC claim.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AlsaRoute {
    KernelPcm,
    SoftwarePlugin,
}

/// Control-side operations: no method is called from a render callback.
pub trait AudioOutput: Send {
    fn devices(&mut self) -> Result<Vec<OutputDevice>, OutputError>;
    /// Open exactly the given format or report Unsupported. Never silently convert.
    fn open(&mut self, device: Option<&str>, requested: WireFormat) -> Result<(), OutputError>;
    fn start(&mut self, source: Box<dyn Render>) -> Result<(), OutputError>;
    fn set_active(&mut self, active: bool) -> Result<(), OutputError>;
    fn delay_frames(&self) -> u64;
    fn drain(&mut self) -> Result<(), OutputError>;
    fn stop(&mut self) -> Result<(), OutputError>;
    fn poll_error(&mut self) -> Option<OutputError>;
    /// Latest control-side observations; backends may leave any field unknown.
    fn diagnostics(&self) -> OutputDiagnostics {
        OutputDiagnostics::default()
    }
    /// The accepted ALSA handle type; None when not observed or not open.
    fn alsa_route(&self) -> Option<AlsaRoute> {
        None
    }
}

/// An in-place, length-preserving PCM stage. Resampling is a separate stage.
pub trait Dsp: Send {
    fn prepare(&mut self, format: Format) -> std::io::Result<()>;
    fn process(&mut self, samples: &mut [f32]);
    fn reset(&mut self);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_width_is_per_channel_and_dop_stays_passthrough() {
        let base = WireFormat {
            rate: 176_400,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::Dop24PackedLe,
        };
        assert_eq!(base.frame_bytes(), 6);
        assert!(base.is_passthrough());
        let wide = WireFormat {
            encoding: WireEncoding::DopS32Le,
            ..base
        };
        assert_eq!(wide.frame_bytes(), 8);
        assert!(wide.is_passthrough());
        assert!(!WireFormat {
            encoding: WireEncoding::S32Le,
            ..wide
        }
        .is_passthrough());
    }
}
