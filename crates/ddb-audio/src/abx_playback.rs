//! Control-side lifetime for one blind comparison output.

use crate::{AbxAnswer, AbxListen, AbxProgress, AbxSession};
use ddb_plugin_api::{AudioOutput, OutputError, WireFormat};
use std::{error::Error, fmt, io};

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

/// Owns the only live comparison stream. Drive this on an output/control
/// worker, not GTK or the render callback. The caller supplies an exclusive
/// *instance* of an exact-format backend, not an instruction to acquire a
/// physical device exclusively. No player DSP or automatic fallback is used.
pub struct AbxPlayback {
    session: AbxSession,
    output: Box<dyn AudioOutput>,
    device: String,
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
            state: AbxPlaybackState::Stopped,
            owned_stream: false,
        };
        playback.connect_from(0)?;
        Ok(playback)
    }

    fn connect_from(&mut self, frame: u64) -> Result<(), AbxPlaybackError> {
        if self.session.progress().result.is_some() {
            return Err(bad("ABX trials are complete"));
        }
        let render = self.session.renderer_from_frame(frame)?;
        // The supplied backend might partially open before it reports a
        // failure. Cleanup owns this attempt from here onward.
        self.owned_stream = true;
        let result = self
            .output
            .open(Some(&self.device), self.session.wire_format())
            .and_then(|()| {
                self.session.set_paused(false);
                self.output.start(Box::new(render))
            });
        if let Err(error) = result {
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

    fn ensure_comparing(&self) -> Result<(), AbxPlaybackError> {
        match self.state {
            AbxPlaybackState::Complete => Err(bad("ABX trials are complete")),
            AbxPlaybackState::Stopped => Err(bad("ABX playback is stopped")),
            _ => Ok(()),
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
        if let Err(error) = self.output.set_active(false) {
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
            if let Err(error) = self.output.set_active(true) {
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
        if self.session.progress().result.is_some() {
            self.set_inactive_state(AbxPlaybackState::Complete)?;
        }
        Ok(())
    }

    /// Process backend failure and acknowledged EOF. Do not guess that
    /// the backend finished based only on a zero or fixed latency estimate.
    pub fn poll(&mut self) -> Result<AbxPlaybackState, AbxPlaybackError> {
        if !matches!(
            self.state,
            AbxPlaybackState::Playing | AbxPlaybackState::Paused
        ) {
            return Ok(self.state);
        }
        if let Some(error) = self.output.poll_error() {
            return Err(self.abort(error));
        }
        let progress = self.session.progress();
        if self.state == AbxPlaybackState::Playing
            && progress.position_frames == progress.length_frames
        {
            if let Err(error) = self.output.drain() {
                return Err(self.abort(error));
            }
            self.set_inactive_state(AbxPlaybackState::Exhausted)?;
        }
        Ok(self.state)
    }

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
