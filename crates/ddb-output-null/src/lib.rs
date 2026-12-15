//! Device-free output with a deterministic manual clock and bounded capture.
#![forbid(unsafe_code)]

use std::time::Instant;

use ddb_plugin_api::{AudioOutput, OutputDevice, OutputError, Render, RenderReport, WireFormat};

#[derive(Default)]
pub struct NullOutput {
    format: Option<WireFormat>,
    source: Option<Box<dyn Render>>,
    active: bool,
    capture: Vec<u8>,
    capture_limit: usize,
    frames: u64,
    buffer: Vec<u8>,
    clocked: bool,
    anchor: Option<(Instant, u64)>,
}

impl NullOutput {
    /// A paced device-free output. Calling poll_error drives its clock on the
    /// control side, while a manually constructed output needs pump().
    pub fn clocked() -> Self {
        Self {
            clocked: true,
            ..Self::default()
        }
    }

    pub fn with_capture(capacity_bytes: usize) -> Self {
        let capacity_bytes = capacity_bytes.min(64 * 1024 * 1024);
        Self {
            capture: Vec::with_capacity(capacity_bytes),
            capture_limit: capacity_bytes,
            ..Self::default()
        }
    }

    pub fn captured(&self) -> &[u8] {
        &self.capture
    }

    pub fn total_frames(&self) -> u64 {
        self.frames
    }

    pub fn pump(&mut self, frames: usize) -> Result<RenderReport, OutputError> {
        if !self.active {
            return Ok(RenderReport::default());
        }
        let format = self
            .format
            .ok_or_else(|| OutputError::Unavailable("null output is closed".into()))?;
        let frame_bytes = format.frame_bytes();
        let size = frames
            .checked_mul(frame_bytes)
            .filter(|n| *n <= 32 * 1024 * 1024)
            .ok_or_else(|| OutputError::Backend("null output quantum too large".into()))?;
        self.buffer.resize(size, 0);
        let report = self
            .source
            .as_mut()
            .map_or(RenderReport::default(), |source| {
                source.render(&mut self.buffer)
            });
        if report.media_frames > report.output_frames || report.output_frames > frames {
            return Err(OutputError::Backend("invalid render report".into()));
        }
        self.frames = self.frames.saturating_add(report.output_frames as u64);
        let room = self.capture_limit.saturating_sub(self.capture.len()) / frame_bytes;
        self.capture
            .extend_from_slice(&self.buffer[..room.min(report.output_frames) * frame_bytes]);
        Ok(report)
    }
}

impl AudioOutput for NullOutput {
    fn devices(&mut self) -> Result<Vec<OutputDevice>, OutputError> {
        Ok(vec![OutputDevice {
            id: "null".into(),
            name: "Null output".into(),
            hardware: false,
        }])
    }

    fn open(&mut self, device: Option<&str>, requested: WireFormat) -> Result<(), OutputError> {
        if device.is_some_and(|d| d != "null") {
            return Err(OutputError::Unavailable("unknown null device".into()));
        }
        if requested.rate == 0 || requested.frame_bytes() == 0 {
            return Err(OutputError::Unsupported(requested));
        }
        self.stop()?;
        self.capture.clear();
        self.frames = 0;
        self.format = Some(requested);
        Ok(())
    }

    fn start(&mut self, source: Box<dyn Render>) -> Result<(), OutputError> {
        if self.format != Some(source.format()) {
            return Err(OutputError::Unsupported(source.format()));
        }
        self.source = Some(source);
        self.active = true;
        self.anchor = Some((Instant::now(), self.frames));
        Ok(())
    }

    fn set_active(&mut self, active: bool) -> Result<(), OutputError> {
        let next = active && self.source.is_some();
        if next != self.active {
            self.anchor = next.then(|| (Instant::now(), self.frames));
        }
        self.active = next;
        Ok(())
    }

    fn delay_frames(&self) -> u64 {
        0
    }

    fn drain(&mut self) -> Result<(), OutputError> {
        // Manual rendering transfers each accepted frame immediately.
        Ok(())
    }

    fn stop(&mut self) -> Result<(), OutputError> {
        self.active = false;
        self.source = None;
        self.format = None;
        self.anchor = None;
        Ok(())
    }

    fn poll_error(&mut self) -> Option<OutputError> {
        if !self.clocked || !self.active {
            return None;
        }
        let (started, origin) = self.anchor?;
        let rate = u128::from(self.format?.rate);
        let since_start = started.elapsed().as_nanos().saturating_mul(rate) / 1_000_000_000;
        let due = origin.saturating_add(u64::try_from(since_start).unwrap_or(u64::MAX));
        let frames = due.saturating_sub(self.frames).min(16_384) as usize;
        if frames == 0 {
            return None;
        }
        match self.pump(frames) {
            Ok(report) => {
                if report.eof {
                    self.active = false;
                }
                None
            }
            Err(error) => Some(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_plugin_api::WireEncoding;

    struct Tail(WireFormat);

    impl Render for Tail {
        fn format(&self) -> WireFormat {
            self.0
        }

        fn render(&mut self, dst: &mut [u8]) -> RenderReport {
            dst[..4].copy_from_slice(&[1, 2, 3, 4]);
            RenderReport {
                media_frames: 1,
                output_frames: 1,
                eof: true,
            }
        }
    }

    #[test]
    fn capture_only_contains_submitted_eof_tail() {
        let format = WireFormat {
            rate: 48_000,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::S16Le,
        };
        let mut output = NullOutput::with_capture(7);
        output.open(None, format).unwrap();
        output.start(Box::new(Tail(format))).unwrap();
        assert_eq!(output.pump(15).unwrap().output_frames, 1);
        assert_eq!(output.captured(), &[1, 2, 3, 4]);
        output.set_active(false).unwrap();
        assert_eq!(output.pump(15).unwrap().output_frames, 0);
    }
}
