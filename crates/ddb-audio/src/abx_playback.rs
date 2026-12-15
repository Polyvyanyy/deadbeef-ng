//! Control-side lifetime for one blind comparison output.

use crate::{AbxAnswer, AbxListen, AbxProgress, AbxRender, AbxSession};
use ddb_plugin_api::{AudioOutput, OutputError, Render, RenderReport, WireFormat};
use std::{
    error::Error,
    fmt, io,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AbxPlaybackState {
    Playing,
    Paused,
    /// The excerpt's tail drained successfully. Replay is explicit.
    Exhausted,
    Complete,
    Stopped,
}

#[derive(Debug)]
pub enum AbxPlaybackError {
    Session(io::Error),
    Output(OutputError),
}

impl fmt::Display for AbxPlaybackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Session(error) => error.fmt(f),
            Self::Output(error) => error.fmt(f),
        }
    }
}

impl Error for AbxPlaybackError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Session(error) => Some(error),
            Self::Output(error) => Some(error),
        }
    }
}

impl From<io::Error> for AbxPlaybackError {
    fn from(error: io::Error) -> Self {
        Self::Session(error)
    }
}

impl From<OutputError> for AbxPlaybackError {
    fn from(error: OutputError) -> Self {
        Self::Output(error)
    }
}

fn bad(reason: &'static str) -> AbxPlaybackError {
    io::Error::new(io::ErrorKind::InvalidInput, reason).into()
}

struct CancellableRender {
    source: AbxRender,
    cancel: Arc<AtomicBool>,
    frame_bytes: usize,
}

impl Render for CancellableRender {
    fn format(&self) -> WireFormat {
        self.source.format()
    }

    fn render(&mut self, dst: &mut [u8]) -> RenderReport {
        if !self.cancel.load(Ordering::Acquire) {
            return self.source.render(dst);
        }
        let frames = dst.len() / self.frame_bytes;
        dst[..frames * self.frame_bytes].fill(0);
        RenderReport {
            output_frames: frames,
            ..RenderReport::default()
        }
    }
}

/// Owns the only live comparison stream. Drive this on an output/control
/// worker, not GTK or the render callback. The caller supplies an exclusive
/// *instance* of an exact-format backend, not an instruction to acquire a
/// physical device exclusively. No player DSP or automatic fallback is used.
pub struct AbxPlayback {
    session: AbxSession,
    output: Box<dyn AudioOutput>,
    device: String,
    cancel: Option<Arc<AtomicBool>>,
    state: AbxPlaybackState,
    owned_stream: bool,
}

impl AbxPlayback {
    /// Start from the first frame, opening only the supplied endpoint and the
    /// prepared F32LE wire format. The caller should release ordinary playback
    /// before handing over an output. This comparison never resumes ordinary
    /// playback. Accepted wire format is not a claim about a downstream
    /// graph, mixer or DAC.
    pub fn start(
        session: AbxSession,
        output: Box<dyn AudioOutput>,
        device: &str,
    ) -> Result<Self, AbxPlaybackError> {
        Self::start_inner(session, output, device, None)
    }

    /// Like [Self::start], with a one-shot cancellation flag shared with the
    /// caller. Start with false, store true with Release to request cancellation,
    /// and never reset or reuse the flag for another comparison.
    ///
    /// A control call already in progress may need to return before cleanup.
    /// A render callback that observes cancellation supplies only PCM silence,
    /// without advancing the source. An in-flight callback or already queued
    /// samples cannot be recalled. Keep driving [Self::poll] or call [Self::stop]
    /// on the control worker to release the output. Acknowledged cancellation
    /// returns an Interrupted session error, or the backend error if stop fails.
    pub fn start_cancellable(
        session: AbxSession,
        output: Box<dyn AudioOutput>,
        device: &str,
        cancel: Arc<AtomicBool>,
    ) -> Result<Self, AbxPlaybackError> {
        Self::start_inner(session, output, device, Some(cancel))
    }

    fn start_inner(
        session: AbxSession,
        output: Box<dyn AudioOutput>,
        device: &str,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<Self, AbxPlaybackError> {
        let id = device.rsplit('/').next().unwrap_or_default();
        if id.is_empty()
            || device.trim() != device
            || id.trim() != id
            || id.starts_with('@')
            || device.len() > 512
            || device.chars().any(char::is_control)
            || ["default", "sysdefault", "auto"]
                .iter()
                .any(|alias| id.eq_ignore_ascii_case(alias))
        {
            return Err(bad("ABX needs an explicit output endpoint"));
        }
        let mut playback = Self {
            session,
            output,
            device: device.to_owned(),
            cancel,
            state: AbxPlaybackState::Stopped,
            owned_stream: false,
        };
        playback.connect_from(0)?;
        Ok(playback)
    }

    fn cancellation_requested(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|cancel| cancel.load(Ordering::Acquire))
    }

    fn stop_if_cancelled(&mut self) -> Result<(), AbxPlaybackError> {
        if self.cancellation_requested() {
            self.set_inactive_state(AbxPlaybackState::Stopped)?;
            return Err(
                io::Error::new(io::ErrorKind::Interrupted, "ABX playback cancelled").into(),
            );
        }
        Ok(())
    }

    fn connect_from(&mut self, frame: u64) -> Result<(), AbxPlaybackError> {
        self.stop_if_cancelled()?;
        if self.session.progress().result.is_some() {
            return Err(bad("ABX trials are complete"));
        }
        let render = self.session.renderer_from_frame(frame)?;
        let source: Box<dyn Render> = match &self.cancel {
            Some(cancel) => Box::new(CancellableRender {
                frame_bytes: render.format().frame_bytes(),
                source: render,
                cancel: cancel.clone(),
            }),
            None => Box::new(render),
        };

        // The supplied backend might partially open before reporting failure.
        // Own this attempt before entering the backend, including on cancellation.
        self.stop_if_cancelled()?;
        self.owned_stream = true;
        let opened = self
            .output
            .open(Some(&self.device), self.session.wire_format());
        self.stop_if_cancelled()?;
        if let Err(error) = opened {
            return Err(self.abort(error));
        }
        self.session.set_paused(false);
        self.stop_if_cancelled()?;
        let started = self.output.start(source);
        self.stop_if_cancelled()?;
        if let Err(error) = started {
            return Err(self.abort(error));
        }
        self.state = AbxPlaybackState::Playing;
        Ok(())
    }

    fn close(&mut self) -> Result<(), OutputError> {
        if self.owned_stream {
            self.output.stop()?;
            self.owned_stream = false;
        }
        Ok(())
    }

    fn abort(&mut self, error: OutputError) -> AbxPlaybackError {
        self.session.set_paused(true);
        self.state = AbxPlaybackState::Stopped;
        let _ = self.close();
        error.into()
    }

    fn set_inactive_state(&mut self, state: AbxPlaybackState) -> Result<(), AbxPlaybackError> {
        self.session.set_paused(true);
        self.state = AbxPlaybackState::Stopped;
        self.close()?;
        self.state = state;
        Ok(())
    }

    pub fn state(&self) -> AbxPlaybackState {
        self.state
    }

    pub fn progress(&self) -> AbxProgress {
        self.session.progress()
    }

    pub fn wire_format(&self) -> WireFormat {
        self.session.wire_format()
    }

    /// Whether a guess is currently eligible. An already rendered X remains
    /// eligible while paused or after EOF, until the trial advances. Nothing
    /// about the identity of X is exposed.
    pub fn can_answer(&self) -> bool {
        matches!(
            self.state,
            AbxPlaybackState::Playing | AbxPlaybackState::Paused | AbxPlaybackState::Exhausted
        ) && !self.cancellation_requested()
            && self.session.can_answer()
    }

    fn ensure_comparing(&mut self) -> Result<(), AbxPlaybackError> {
        match self.state {
            AbxPlaybackState::Complete => Err(bad("ABX trials are complete")),
            AbxPlaybackState::Stopped => Err(bad("ABX playback is stopped")),
            _ => self.stop_if_cancelled(),
        }
    }

    /// Change the reference/blind choice on the same cursor and device. The
    /// next render callback observes it; already queued sound is unaltered.
    pub fn select(&mut self, selection: AbxListen) -> Result<(), AbxPlaybackError> {
        self.ensure_comparing()?;
        Ok(self.session.select(selection)?)
    }

    pub fn pause(&mut self) -> Result<(), AbxPlaybackError> {
        self.ensure_comparing()?;
        if self.state != AbxPlaybackState::Playing {
            return Ok(());
        }
        self.session.set_paused(true);
        let result = self.output.set_active(false);
        self.stop_if_cancelled()?;
        if let Err(error) = result {
            return Err(self.abort(error));
        }
        self.state = AbxPlaybackState::Paused;
        Ok(())
    }

    pub fn resume(&mut self) -> Result<(), AbxPlaybackError> {
        self.ensure_comparing()?;
        if self.state == AbxPlaybackState::Exhausted {
            return Err(bad("replay the excerpt from its beginning after EOF"));
        }
        if self.state == AbxPlaybackState::Paused {
            if !self.owned_stream {
                return self.connect_from(self.session.progress().position_frames);
            }
            self.session.set_paused(false);
            self.stop_if_cancelled()?;
            let result = self.output.set_active(true);
            self.stop_if_cancelled()?;
            if let Err(error) = result {
                return Err(self.abort(error));
            }
            self.state = AbxPlaybackState::Playing;
        }
        Ok(())
    }

    /// Seek to an audible frame in the common excerpt (`0..length_frames`).
    /// Preserve the trial and A/B/X/Y selection, but discard queued sound.
    /// A playing stream reopens the same endpoint once, at the new frame.
    /// A paused or exhausted comparison stays silent at the new frame until
    /// explicit resume or replay. Choosing A/B/X/Y alone never reopens.
    pub fn seek_frame(&mut self, frame: u64) -> Result<(), AbxPlaybackError> {
        self.ensure_comparing()?;
        self.session.check_audible_frame(frame)?;
        let playing = self.state == AbxPlaybackState::Playing;
        self.set_inactive_state(AbxPlaybackState::Paused)?;
        if playing {
            self.connect_from(frame)
        } else {
            // No backend owns the cursor while parked. Claim the same lease
            // used by a live renderer before replacing its position.
            self.stop_if_cancelled()?;
            drop(self.session.renderer_from_frame(frame)?);
            Ok(())
        }
    }

    /// Explicitly discard queued sound and start again on the same endpoint
    /// and format. Choosing A/B/X/Y and an ordinary cork/resume do not reopen.
    /// The current trial and its blind assignment are unchanged.
    pub fn replay(&mut self) -> Result<(), AbxPlaybackError> {
        self.ensure_comparing()?;
        self.set_inactive_state(AbxPlaybackState::Exhausted)?;
        self.connect_from(0)
    }

    pub fn answer(&mut self, answer: AbxAnswer) -> Result<(), AbxPlaybackError> {
        self.ensure_comparing()?;
        self.session.answer(answer)?;
        self.stop_if_cancelled()?;
        if self.session.progress().result.is_some() {
            self.set_inactive_state(AbxPlaybackState::Complete)?;
        }
        Ok(())
    }

    /// Process backend failure and acknowledged EOF. Do not guess that
    /// the backend finished based only on a zero or fixed latency estimate.
    pub fn poll(&mut self) -> Result<AbxPlaybackState, AbxPlaybackError> {
        if matches!(
            self.state,
            AbxPlaybackState::Stopped | AbxPlaybackState::Complete
        ) {
            return Ok(self.state);
        }
        self.stop_if_cancelled()?;
        if self.state == AbxPlaybackState::Exhausted {
            return Ok(self.state);
        }
        let fault = self.output.poll_error();
        self.stop_if_cancelled()?;
        if let Some(error) = fault {
            return Err(self.abort(error));
        }
        let progress = self.session.progress();
        if self.state == AbxPlaybackState::Playing
            && progress.position_frames == progress.length_frames
        {
            let drained = self.output.drain();
            self.stop_if_cancelled()?;
            if let Err(error) = drained {
                return Err(self.abort(error));
            }
            self.set_inactive_state(AbxPlaybackState::Exhausted)?;
        }
        Ok(self.state)
    }

    /// Release the comparison output. Only success acknowledges closure. If
    /// the backend fails to stop, retry on this worker before reusing the
    /// endpoint; dropping the controller makes one best-effort attempt.
    pub fn stop(&mut self) -> Result<(), AbxPlaybackError> {
        let state = if self.state == AbxPlaybackState::Complete {
            AbxPlaybackState::Complete
        } else {
            AbxPlaybackState::Stopped
        };
        self.set_inactive_state(state)
    }
}

impl Drop for AbxPlayback {
    fn drop(&mut self) {
        self.session.set_paused(true);
        let _ = self.close();
    }
}
