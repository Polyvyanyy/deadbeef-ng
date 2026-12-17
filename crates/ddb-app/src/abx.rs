//! Own the comparison transport on the ordinary playback control thread.
use crate::abx_source::{self, Prepared};
use ddb_audio::{
    AbxAnswer, AbxListen, AbxPlayback, AbxPlaybackState, DsdMode, PeqPreset, Playback,
    PlaybackOptions,
};
use ddb_cli::Output;
use ddb_core::{Control, Player, Snapshot};
use ddb_gtk4::abx_control::{
    AbxAction, AbxCapabilities, AbxControl, AbxExcerptRequest, AbxLane, AbxScore, AbxSource,
    AbxState, AbxView,
};
use std::{
    io, mem,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
        Arc, Mutex, MutexGuard, OnceLock, TryLockError,
    },
    thread,
    time::Duration,
};

type ResultView = Result<AbxView, String>;
type Token = Arc<AtomicBool>;

struct Route {
    kind: Output,
    device: String,
    binding: crate::output_binding::OutputBinding,
    peq: Option<PeqPreset>,
}

impl Route {
    fn new(
        kind: Output,
        options: &PlaybackOptions,
        bit_perfect: bool,
        peq: Option<PeqPreset>,
    ) -> Result<Self, String> {
        if bit_perfect {
            return Err(
                "ABX level matching is not available in a bit-perfect output profile".into(),
            );
        }
        let device = match kind {
            Output::Null => "null",
            Output::PipeWire => options
                .device
                .as_deref()
                .filter(|name| crate::preferences::named_pipewire_sink(name))
                .ok_or("Choose an explicit PipeWire output before comparing")?,
            Output::Alsa => options
                .device
                .as_deref()
                .filter(|name| name.starts_with("hw:"))
                .ok_or("Choose an explicit ALSA hw: device before comparing")?,
        };
        let address = device.rsplit('/').next().unwrap_or_default();
        if address.is_empty()
            || device.trim() != device
            || address.trim() != address
            || address.starts_with('@')
            || device.len() > 512
            || device.chars().any(char::is_control)
            || ["default", "sysdefault", "auto"]
                .iter()
                .any(|alias| address.eq_ignore_ascii_case(alias))
        {
            return Err("ABX needs an explicit output endpoint".into());
        }
        if let Some(preset) = &peq {
            preset.validate().map_err(|error| error.to_string())?;
        }
        Ok(Self {
            kind,
            device: device.into(),
            binding: crate::output_binding::OutputBinding::Ordinary,
            peq: peq.filter(|preset| {
                preset.preamp_db != 0.0 || preset.bands.iter().any(|band| band.enabled)
            }),
        })
    }

    fn output(&self) -> io::Result<Box<dyn ddb_plugin_api::AudioOutput>> {
        let options = PlaybackOptions {
            device: Some(self.device.clone()),
            dsd_mode: DsdMode::Auto,
            ..PlaybackOptions::default()
        };
        // Never borrow the normal DoP opt-in. A direct ALSA request must
        // inspect the opened handle and must not go through a plug alias.
        crate::playback::output(
            self.kind,
            &options,
            self.kind == Output::Alsa,
            self.binding.clone(),
        )
    }
}

/// Unique for each prepared installation; equality is exact identity,
/// not a device label, wrapping counter, or a Core playback epoch.
#[derive(Clone)]
pub(crate) struct RouteRevision(Arc<()>);

impl PartialEq for RouteRevision {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for RouteRevision {}

/// Off the final commit path, validate and prepare playback parameters
/// without resolving or opening any backend. Unavailable routes remain
/// explicitly unavailable (e.g. a bit-perfect profile), never previous-route
/// or default fallback.
pub(crate) struct PreparedRoute {
    revision: RouteRevision,
    route: Result<Arc<Route>, String>,
}

impl PreparedRoute {
    pub(crate) fn prepare(
        kind: Output,
        options: &PlaybackOptions,
        binding: crate::output_binding::OutputBinding,
        bit_perfect: bool,
        peq: Option<PeqPreset>,
    ) -> Self {
        let route = if let Some(reason) = binding.refusal() {
            Err(reason.to_owned())
        } else {
            Route::new(kind, options, bit_perfect, peq).map(|mut route| {
                route.binding = binding;
                Arc::new(route)
            })
        };
        Self {
            revision: RouteRevision(Arc::new(())),
            route,
        }
    }
}

struct Published {
    route: PreparedRoute,
    owner: Option<Token>,
    result: Option<ResultView>,
}

impl Published {
    fn is_owner(&self, token: &Token) -> bool {
        self.owner
            .as_ref()
            .is_some_and(|owner| Arc::ptr_eq(owner, token))
    }

    fn current_route(&self, revision: &RouteRevision, token: &Token) -> Result<Arc<Route>, String> {
        if self.route.revision != *revision {
            return Err(route_changed());
        }
        if !self.is_owner(token) || token.load(Ordering::Acquire) {
            return Err(inactive());
        }
        self.route.route.clone()
    }
}

type Shared = Arc<Mutex<Published>>;

enum Request {
    Begin {
        prepared: Box<Prepared>,
        watch: Watch,
        revision: RouteRevision,
        token: Token,
        reply: SyncSender<ResultView>,
    },
    Act {
        action: AbxAction,
        revision: RouteRevision,
        token: Token,
        reply: SyncSender<ResultView>,
    },
}

pub struct Bridge {
    player: Arc<Player>,
    shutdown: Arc<AtomicBool>,
    tx: SyncSender<Request>,
    preferences: OnceLock<PathBuf>,
    published: Shared,
}

pub struct Worker {
    rx: Receiver<Request>,
    published: Shared,
    active: Option<Active>,
}

struct Active {
    playback: AbxPlayback,
    _watch: Watch,
    revision: RouteRevision,
    token: Token,
    epoch: u64,
    gain: f64,
}

/// The playback control worker is exclusively idle for the final swap.
/// Keep this lock only for the in-memory publication, not any I/O or wait.
#[must_use = "dropping an idle permit leaves the original ABX route selected"]
pub(crate) struct IdleRoute<'a>(MutexGuard<'a, Published>);

/// The prior route and dialog publication. Drop outside the final locks.
#[must_use = "drop the retired ABX route outside shared locks"]
pub(crate) struct RetiredRoute {
    _route: PreparedRoute,
    _owner: Option<Token>,
    _result: Option<ResultView>,
}

impl IdleRoute<'_> {
    /// Install last in the caller's final, memory-only output commit.
    /// Cancel old preparations only on successful publication, never
    /// while acquiring a permit or aborting a proposed switch.
    pub(crate) fn install(mut self, prepared: PreparedRoute) -> RetiredRoute {
        let owner = self.0.owner.take();
        if let Some(token) = &owner {
            token.store(true, Ordering::Release);
        }
        RetiredRoute {
            _route: mem::replace(&mut self.0.route, prepared),
            _owner: owner,
            _result: self.0.result.take(),
        }
    }
}

// Core changes can occur while the backend is blocking in open/start or
// reopen. Observe on a non-RT thread and gate any subsequent render block.
struct Watch(Arc<AtomicBool>);

impl Watch {
    fn start(
        player: Arc<Player>,
        token: Token,
        shutdown: Arc<AtomicBool>,
        epoch: u64,
        gain: f64,
    ) -> io::Result<Self> {
        let end = Arc::new(AtomicBool::new(false));
        let events = player.subscribe(16);
        let done = end.clone();
        thread::Builder::new()
            .name("abx-playback-watch".into())
            .spawn(move || {
                while !done.load(Ordering::Acquire) && !token.load(Ordering::Acquire) {
                    let now = player.snapshot();
                    if shutdown.load(Ordering::Acquire)
                        || !abx_source::stopped(&now)
                        || epoch != now.playhead.epoch
                        || gain != now.playhead.linear_gain
                    {
                        token.store(true, Ordering::Release);
                        break;
                    }
                    if let Err(mpsc::RecvTimeoutError::Disconnected) =
                        events.recv_timeout(Duration::from_millis(10))
                    {
                        token.store(true, Ordering::Release);
                        break;
                    }
                }
            })?;
        Ok(Self(end))
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

pub fn connect(
    player: Arc<Player>,
    shutdown: Arc<AtomicBool>,
    kind: Output,
    options: &PlaybackOptions,
    binding: crate::output_binding::OutputBinding,
    bit_perfect: bool,
    peq: Option<PeqPreset>,
) -> (Arc<Bridge>, Worker) {
    let route = PreparedRoute::prepare(kind, options, binding, bit_perfect, peq);
    let (tx, rx) = mpsc::sync_channel(4);
    let published = Arc::new(Mutex::new(Published {
        route,
        owner: None,
        result: None,
    }));
    (
        Arc::new(Bridge {
            player,
            shutdown,
            tx,
            preferences: OnceLock::new(),
            published: published.clone(),
        }),
        Worker {
            rx,
            published,
            active: None,
        },
    )
}

fn publish(published: &Shared, revision: &RouteRevision, token: &Token, result: ResultView) {
    if let Ok(mut state) = published.lock() {
        if state.route.revision == *revision && state.is_owner(token) {
            state.result = Some(result);
        }
    }
}

fn route_changed() -> String {
    "The ABX output changed. Start a new comparison on the selected output.".into()
}

fn inactive() -> String {
    "The ABX comparison is no longer active".into()
}

fn stopped() -> String {
    "The comparison ended. Normal playback or volume changed, or the dialog closed.".into()
}

impl Bridge {
    pub(crate) fn set_preset_preferences(&self, path: PathBuf) {
        let _ = self.preferences.set(path);
    }

    fn load_preset_preferences(&self) -> io::Result<Option<ddb_core::config::Preferences>> {
        self.preferences
            .get()
            .map(|path| ddb_core::config::Preferences::load(path))
            .transpose()
    }

    fn claim(&self, token: &Token) -> Result<(RouteRevision, Arc<Route>), String> {
        let mut state = self.published.lock().map_err(|_| inactive())?;
        if token.load(Ordering::Acquire) || state.is_owner(token) {
            return Err(inactive());
        }
        if state
            .owner
            .as_ref()
            .is_some_and(|owner| !owner.load(Ordering::Acquire))
        {
            return Err("Close the existing ABX comparison before starting another".into());
        }
        let route = state.route.route.clone()?;
        state.owner = Some(token.clone());
        state.result = None;
        Ok((state.route.revision.clone(), route))
    }

    fn route_is_current(&self, revision: &RouteRevision) -> bool {
        self.published
            .lock()
            .is_ok_and(|state| state.route.revision == *revision)
    }

    fn request(
        &self,
        token: &Token,
        make: impl FnOnce(SyncSender<ResultView>) -> Request,
    ) -> ResultView {
        let (tx, rx) = mpsc::sync_channel(1);
        self.tx.try_send(make(tx)).map_err(|_| {
            "The playback control is busy; close and start the comparison again".to_owned()
        })?;
        rx.recv_timeout(Duration::from_secs(6)).unwrap_or_else(|_| {
            token.store(true, Ordering::Release);
            Err("The output did not answer; the comparison was cancelled".into())
        })
    }
}

impl AbxControl for Bridge {
    fn capabilities(&self) -> Result<AbxCapabilities, String> {
        let route = self
            .published
            .lock()
            .map_err(|_| inactive())?
            .route
            .route
            .clone()?;
        Ok(AbxCapabilities {
            device_label: route.device.clone(),
            null_output: route.kind == Output::Null,
            peq_comparison: route.peq.is_some(),
        })
    }

    fn preset_names(&self) -> Result<(Vec<String>, Vec<String>), String> {
        let route = self
            .published
            .lock()
            .map_err(|_| inactive())?
            .route
            .route
            .clone()?;
        let preferences = self
            .load_preset_preferences()
            .map_err(|error| error.to_string())?
            .unwrap_or_default();
        let peq = abx_source::peq_presets(&preferences, route.peq.as_ref())
            .map_err(|error| error.to_string())?
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        let racks = crate::dsp_settings::rack_presets::list_rack_presets(&preferences)
            .map_err(|error| error.to_string())?
            .into_iter()
            .map(|preset| preset.name)
            .collect();
        Ok((peq, racks))
    }

    fn start(&self, source: AbxSource, excerpt: AbxExcerptRequest, cancel: Token) -> ResultView {
        let (revision, route) = self.claim(&cancel)?;
        let result = (|| {
            let preferences = if matches!(
                &source,
                AbxSource::PeqPresets { .. } | AbxSource::DspRacks { .. }
            ) {
                self.load_preset_preferences()
                    .map_err(|error| error.to_string())?
            } else {
                None
            };
            let prepared = abx_source::prepare(
                &self.player.snapshot(),
                source,
                excerpt,
                route.peq.as_ref(),
                preferences.as_ref(),
                &cancel,
            )
            .map_err(|error| error.to_string())?;
            if !self.route_is_current(&revision) {
                return Err(route_changed());
            }
            if !prepared.still_current(&self.player.snapshot()) || cancel.load(Ordering::Acquire) {
                return Err(stopped());
            }
            let watch = Watch::start(
                self.player.clone(),
                cancel.clone(),
                self.shutdown.clone(),
                prepared.epoch,
                prepared.gain,
            )
            .map_err(|error| error.to_string())?;
            self.request(&cancel, |reply| Request::Begin {
                prepared: Box::new(prepared),
                watch,
                revision: revision.clone(),
                token: cancel.clone(),
                reply,
            })
        })();
        let result = if self.route_is_current(&revision) {
            result
        } else {
            Err(route_changed())
        };
        if let Err(error) = &result {
            cancel.store(true, Ordering::Release);
            publish(&self.published, &revision, &cancel, Err(error.clone()));
        }
        result
    }

    fn act(&self, cancel: Token, action: AbxAction) -> ResultView {
        let revision = {
            let state = self.published.lock().map_err(|_| inactive())?;
            if !state.is_owner(&cancel) || cancel.load(Ordering::Acquire) {
                return Err(inactive());
            }
            state.route.revision.clone()
        };
        self.request(&cancel, |reply| Request::Act {
            action,
            revision,
            token: cancel.clone(),
            reply,
        })
    }

    fn latest(&self, cancel: &Token) -> Result<Option<AbxView>, String> {
        match self.published.try_lock() {
            Ok(state) if state.is_owner(cancel) => state.result.clone().transpose(),
            Ok(_) => Err(inactive()),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Poisoned(_)) => Err(inactive()),
        }
    }
}

fn view(playback: &AbxPlayback) -> ResultView {
    let state = match playback.state() {
        AbxPlaybackState::Playing => AbxState::Playing,
        AbxPlaybackState::Paused => AbxState::Paused,
        AbxPlaybackState::Exhausted => AbxState::Exhausted,
        AbxPlaybackState::Complete => AbxState::Complete,
        AbxPlaybackState::Stopped => return Err(inactive()),
    };
    let progress = playback.progress();
    Ok(AbxView {
        state,
        lane: match progress.listening {
            AbxListen::A => AbxLane::A,
            AbxListen::B => AbxLane::B,
            AbxListen::X => AbxLane::X,
            AbxListen::Y => AbxLane::Y,
        },
        position_frames: progress.position_frames,
        length_frames: progress.length_frames,
        rate_hz: playback.wire_format().rate,
        answered: progress.answered,
        trials: progress.trials,
        can_answer: playback.can_answer(),
        result: progress.result.map(|result| AbxScore {
            correct: result.correct,
            trials: result.trials,
            p_value: result.p_value,
        }),
    })
}

fn run_action(playback: &mut AbxPlayback, action: AbxAction) -> ResultView {
    match action {
        AbxAction::Listen(lane) => playback.select(match lane {
            AbxLane::A => AbxListen::A,
            AbxLane::B => AbxListen::B,
            AbxLane::X => AbxListen::X,
            AbxLane::Y => AbxListen::Y,
        }),
        AbxAction::Pause => playback.pause(),
        AbxAction::Resume => playback.resume(),
        AbxAction::Replay => playback.replay(),
        AbxAction::Seek(frame) => playback.seek_frame(frame),
        AbxAction::AnswerA => playback.answer(AbxAnswer::A),
        AbxAction::AnswerB => playback.answer(AbxAnswer::B),
    }
    .map_err(|error| error.to_string())?;
    view(playback)
}

impl Worker {
    pub(crate) fn route_revision(&self) -> Result<RouteRevision, String> {
        let state = self.published.lock().map_err(|_| inactive())?;
        Ok(state.route.revision.clone())
    }

    /// Refuse even a paused or exhausted comparison as long as the
    /// playback worker owns it. The exclusive worker borrow fences
    /// Begin/Act while the short publication permit is held.
    pub(crate) fn confirm_idle_route(
        &mut self,
        expected: &RouteRevision,
    ) -> Result<IdleRoute<'_>, String> {
        if self.active.is_some() {
            return Err("Close the active ABX comparison before changing the output.".into());
        }
        let state = self.published.lock().map_err(|_| inactive())?;
        if state.route.revision != *expected {
            return Err(route_changed());
        }
        Ok(IdleRoute(state))
    }

    fn route_for(&self, revision: &RouteRevision, token: &Token) -> Result<Arc<Route>, String> {
        self.published
            .lock()
            .map_err(|_| inactive())?
            .current_route(revision, token)
    }

    /// True means whole-player playback must remain idle this cycle. The
    /// previous handle must release successfully before we let the normal
    /// owner open any media, even after a terminal output or cancel error.
    pub fn pulse(&mut self, player: &Player, audio: &mut Playback) -> bool {
        if let Some(active) = &mut self.active {
            let snapshot = player.snapshot();
            if !abx_source::stopped(&snapshot)
                || active.epoch != snapshot.playhead.epoch
                || active.gain != snapshot.playhead.linear_gain
            {
                active.token.store(true, Ordering::Release);
            }
            let status = active.playback.poll();
            if active.token.load(Ordering::Acquire)
                || status.is_err()
                || matches!(status, Ok(AbxPlaybackState::Stopped))
            {
                let err = status
                    .err()
                    .map(|error| error.to_string())
                    .unwrap_or_else(stopped);
                if let Err(error) = active.playback.stop() {
                    publish(
                        &self.published,
                        &active.revision,
                        &active.token,
                        Err(error.to_string()),
                    );
                    return true;
                }
                publish(&self.published, &active.revision, &active.token, Err(err));
                active.token.store(true, Ordering::Release);
                self.active = None;
            } else {
                publish(
                    &self.published,
                    &active.revision,
                    &active.token,
                    view(&active.playback),
                );
            }
        }

        if let Ok(request) = self.rx.try_recv() {
            match request {
                Request::Begin {
                    prepared,
                    watch,
                    revision,
                    token,
                    reply,
                } => {
                    let result = self.begin(player, audio, *prepared, watch, &revision, &token);
                    publish(&self.published, &revision, &token, result.clone());
                    let _ = reply.send(result);
                }
                Request::Act {
                    action,
                    revision,
                    token,
                    reply,
                } => {
                    let result = self.route_for(&revision, &token).and_then(|_| {
                        self.active
                            .as_mut()
                            .filter(|active| {
                                active.revision == revision
                                    && Arc::ptr_eq(&active.token, &token)
                                    && !token.load(Ordering::Acquire)
                            })
                            .ok_or_else(inactive)
                            .and_then(|active| run_action(&mut active.playback, action))
                    });
                    if let Ok(value) = result {
                        publish(&self.published, &revision, &token, Ok(value));
                        if value.state == AbxState::Complete {
                            // Completion has already released the device. Keep
                            // only the blind score in the shared status.
                            self.active = None;
                        }
                    }
                    let _ = reply.send(result);
                }
            }
        }
        self.active.is_some()
    }

    fn begin(
        &mut self,
        player: &Player,
        audio: &mut Playback,
        prepared: Prepared,
        watch: Watch,
        revision: &RouteRevision,
        token: &Token,
    ) -> ResultView {
        // Reject stale work before touching the normal owner as well as
        // before constructing the ABX backend. Only this Worker can install
        // a route, so it cannot change while begin owns &mut self.
        let route = self.route_for(revision, token)?;
        if self.active.is_some() {
            return Err("Another ABX comparison still owns the output".into());
        }
        let check = |snapshot: &Snapshot| {
            if token.load(Ordering::Acquire) || !prepared.still_current(snapshot) {
                Err(stopped())
            } else {
                Ok(())
            }
        };
        check(&player.snapshot())?;
        audio.stop().map_err(|error| error.to_string())?;
        check(&player.snapshot())?;
        let output = route.output().map_err(|error| error.to_string())?;
        let playback =
            AbxPlayback::start_cancellable(prepared.session, output, &route.device, token.clone())
                .map_err(|error| error.to_string())?;
        let result = view(&playback);
        self.active = Some(Active {
            playback,
            _watch: watch,
            revision: revision.clone(),
            token: token.clone(),
            epoch: prepared.epoch,
            gain: prepared.gain,
        });
        result
    }
}

#[cfg(all(test, feature = "null-output"))]
mod tests {
    use super::*;
    use ddb_core::Command;
    use ddb_gtk4::files::TrackActionTarget;
    use ddb_plugin_api::TrackRange;
    use std::{fs, path::Path, time::Instant};

    fn wave(path: &Path, peak: f64, hz: u32) -> io::Result<()> {
        let rate = 48_000u32;
        let frames = 120_000u32;
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&(36 + frames * 4).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
        bytes.extend_from_slice(&rate.to_le_bytes());
        bytes.extend_from_slice(&(rate * 4).to_le_bytes());
        bytes.extend_from_slice(b"\x04\0\x10\0data");
        bytes.extend_from_slice(&(frames * 4).to_le_bytes());
        for frame in 0..frames {
            let cycle = f64::from(frame * hz % rate) / f64::from(rate) * std::f64::consts::TAU;
            let sample = (peak * cycle.sin() * f64::from(i16::MAX)) as i16;
            bytes.extend_from_slice(&sample.to_le_bytes());
            bytes.extend_from_slice(&(-sample / 2).to_le_bytes());
        }
        fs::write(path, bytes)
    }

    #[test]
    fn rejects_default_route_and_exact_profile() {
        let defaults = PlaybackOptions::default();
        assert!(Route::new(Output::PipeWire, &defaults, false, None).is_err());
        assert!(Route::new(Output::Alsa, &defaults, false, None).is_err());
        assert!(Route::new(Output::Null, &defaults, true, None).is_err());
        assert!(Route::new(Output::Null, &defaults, false, None).is_ok());
    }

    fn in_memory_session() -> io::Result<ddb_audio::AbxSession> {
        use ddb_audio::AbxExcerpt;
        use ddb_plugin_api::{Encoding, Format};
        let excerpt = |sample| AbxExcerpt {
            format: Format {
                rate: 48_000,
                channels: 1,
                channel_mask: 4,
                encoding: Encoding::F32,
            },
            samples: vec![sample; 512],
            integrated_lufs: -24.0,
        };
        ddb_audio::AbxSession::prepare(excerpt(0.1), excerpt(0.15), 1)
    }

    #[test]
    fn route_swap_rejects_stale_queued_begin_and_act_before_touching_the_output() -> io::Result<()>
    {
        use ddb_plugin_api::{AudioOutput, OutputDevice, OutputError, Render, WireFormat};

        struct NoIo;
        impl AudioOutput for NoIo {
            fn devices(&mut self) -> Result<Vec<OutputDevice>, OutputError> {
                panic!("stale ABX must not enumerate devices")
            }
            fn open(&mut self, _: Option<&str>, _: WireFormat) -> Result<(), OutputError> {
                panic!("stale ABX must not open the main output")
            }
            fn start(&mut self, _: Box<dyn Render>) -> Result<(), OutputError> {
                panic!("stale ABX must not start the main output")
            }
            fn set_active(&mut self, _: bool) -> Result<(), OutputError> {
                panic!("stale ABX must not change the main output")
            }
            fn delay_frames(&self) -> u64 {
                panic!("stale ABX must not inspect the main output")
            }
            fn drain(&mut self) -> Result<(), OutputError> {
                panic!("stale ABX must not drain the main output")
            }
            fn stop(&mut self) -> Result<(), OutputError> {
                panic!("stale Begin must be rejected even before stopping the main output")
            }
            fn poll_error(&mut self) -> Option<OutputError> {
                panic!("stale ABX must not poll the main output")
            }
        }

        let player = Arc::new(Player::new());
        let output = PlaybackOptions::default();
        let (bridge, mut worker) = connect(
            player.clone(),
            Arc::default(),
            Output::Null,
            &output,
            crate::output_binding::OutputBinding::Ordinary,
            false,
            None,
        );
        let old_token = Token::default();
        let (old_revision, old_route) = bridge.claim(&old_token).map_err(io::Error::other)?;
        let weak_old = Arc::downgrade(&old_route);
        drop(old_route);
        assert!(worker.route_revision().map_err(io::Error::other)? == old_revision);
        let view = player.snapshot();
        let (reply_begin, begin) = mpsc::sync_channel(1);
        let (reply_act, act) = mpsc::sync_channel(1);
        bridge
            .tx
            .try_send(Request::Begin {
                prepared: Box::new(Prepared::route_fixture(&view, in_memory_session()?)),
                watch: Watch(Arc::default()),
                revision: old_revision.clone(),
                token: old_token.clone(),
                reply: reply_begin,
            })
            .map_err(|_| io::Error::other("Begin fixture did not enter the queue"))?;
        bridge
            .tx
            .try_send(Request::Act {
                action: AbxAction::Replay,
                revision: old_revision.clone(),
                token: old_token.clone(),
                reply: reply_act,
            })
            .map_err(|_| io::Error::other("Act fixture did not enter the queue"))?;

        // Aborting the overall route transaction must not cancel the old
        // preparation or publish a change to the stable Bridge.
        {
            let _unused = worker
                .confirm_idle_route(&old_revision)
                .map_err(io::Error::other)?;
        }
        assert!(!old_token.load(Ordering::Acquire));
        assert!(bridge.capabilities().map_err(io::Error::other)?.null_output);
        let next = PreparedRoute::prepare(
            Output::PipeWire,
            &PlaybackOptions {
                device: Some("synthetic.sink".into()),
                ..Default::default()
            },
            crate::output_binding::OutputBinding::Ordinary,
            false,
            None,
        );
        let retired = worker
            .confirm_idle_route(&old_revision)
            .map_err(io::Error::other)?
            .install(next);
        assert!(weak_old.upgrade().is_some());
        drop(retired);
        assert!(weak_old.upgrade().is_none());
        assert!(old_token.load(Ordering::Acquire));
        assert!(worker.confirm_idle_route(&old_revision).is_err());

        let capabilities = bridge.capabilities().map_err(io::Error::other)?;
        assert_eq!(capabilities.device_label, "synthetic.sink");
        assert!(!capabilities.null_output);
        let mut audio = Playback::new(Box::new(NoIo), output);
        assert!(!worker.pulse(&player, &mut audio));
        assert!(matches!(begin.try_recv(), Ok(Err(error)) if error == route_changed()));
        assert!(!worker.pulse(&player, &mut audio));
        assert!(matches!(act.try_recv(), Ok(Err(error)) if error == route_changed()));
        assert_eq!(player.snapshot(), view);

        let new_token = Token::default();
        let (new_revision, new_route) = bridge.claim(&new_token).map_err(io::Error::other)?;
        assert!(new_revision != old_revision);
        assert_eq!(new_route.device, "synthetic.sink");
        // Even a result tagged with the new owner token cannot cross a
        // generation boundary.
        publish(
            &bridge.published,
            &old_revision,
            &new_token,
            Err("old outcome".into()),
        );
        assert!(bridge
            .latest(&new_token)
            .map_err(io::Error::other)?
            .is_none());

        let unavailable = PreparedRoute::prepare(
            Output::Null,
            &PlaybackOptions::default(),
            crate::output_binding::OutputBinding::Ordinary,
            true,
            None,
        );
        let retired = worker
            .confirm_idle_route(&new_revision)
            .map_err(io::Error::other)?
            .install(unavailable);
        drop(retired);
        assert!(new_token.load(Ordering::Acquire));
        assert!(matches!(
            bridge.capabilities(),
            Err(error) if error.contains("bit-perfect")
        ));
        Ok(())
    }

    #[test]
    fn route_switch_refuses_a_playing_or_paused_abx_without_cancelling_it() -> io::Result<()> {
        let player = Arc::new(Player::new());
        let (bridge, mut worker) = connect(
            player.clone(),
            Arc::default(),
            Output::Null,
            &PlaybackOptions::default(),
            crate::output_binding::OutputBinding::Ordinary,
            false,
            None,
        );
        let token = Token::default();
        let (revision, _) = bridge.claim(&token).map_err(io::Error::other)?;
        let before = player.snapshot();
        worker.active = Some(Active {
            playback: AbxPlayback::start_cancellable(
                in_memory_session()?,
                Box::new(ddb_output_null::NullOutput::default()),
                "null",
                token.clone(),
            )
            .map_err(io::Error::other)?,
            _watch: Watch(Arc::default()),
            revision: revision.clone(),
            token: token.clone(),
            epoch: before.playhead.epoch,
            gain: before.playhead.linear_gain,
        });
        assert!(worker.confirm_idle_route(&revision).is_err());
        assert_eq!(
            worker.active.as_ref().unwrap().playback.state(),
            AbxPlaybackState::Playing
        );
        worker
            .active
            .as_mut()
            .unwrap()
            .playback
            .pause()
            .map_err(io::Error::other)?;
        assert!(worker.confirm_idle_route(&revision).is_err());
        assert_eq!(
            worker.active.as_ref().unwrap().playback.state(),
            AbxPlaybackState::Paused
        );
        assert!(!token.load(Ordering::Acquire));
        assert!(bridge.capabilities().map_err(io::Error::other)?.null_output);
        assert_eq!(player.snapshot(), before);
        Ok(())
    }

    #[test]
    fn comparison_uses_exact_tokens_and_normal_volume_cancels_the_software_route() -> io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let first = dir.path().join("first.wav");
        let second = dir.path().join("second.wav");
        wave(&first, 0.18, 650)?;
        wave(&second, 0.32, 1000)?;
        let player = Arc::new(Player::new());
        let tab = player.snapshot().active.unwrap();
        let mut a = ddb_playlist::uri_track(first.to_str().unwrap());
        a.key.range = TrackRange::new(4800, Some(100_800))?;
        let mut b = ddb_playlist::uri_track(second.to_str().unwrap());
        b.key.range = TrackRange::new(2400, Some(104_400))?;
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![a, b],
        })?;
        player.apply(Command::SetGain(0.25))?;
        let snapshot = player.snapshot();
        let target = |i: usize| {
            let row = &snapshot.tabs[0].entries[i];
            TrackActionTarget {
                entry: row.id,
                key: row.track.key.clone(),
            }
        };
        let pair = AbxSource::Tracks([target(0), target(1)]);
        let request = AbxExcerptRequest {
            offset_ms: 200,
            length_ms: 2100,
            trials: 2,
        };
        let stop = Arc::new(AtomicBool::new(false));
        let options = PlaybackOptions::default();
        let (bridge, mut worker) = connect(
            player.clone(),
            stop.clone(),
            Output::Null,
            &options,
            crate::output_binding::OutputBinding::Ordinary,
            false,
            None,
        );
        assert!(bridge.capabilities().unwrap().null_output);
        let worker_player = player.clone();
        let shutdown = stop.clone();
        let mut audio = Playback::new(Box::new(ddb_output_null::NullOutput::clocked()), options);
        let wait = thread::spawn(move || {
            while !shutdown.load(Ordering::Acquire) {
                worker.pulse(&worker_player, &mut audio);
                thread::sleep(Duration::from_millis(2));
            }
        });
        struct JoinOnDrop(Arc<AtomicBool>, Option<thread::JoinHandle<()>>);
        impl Drop for JoinOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
                let _ = self.1.take().unwrap().join();
            }
        }
        let _join = JoinOnDrop(stop, Some(wait));
        let cancel = Token::default();
        let result = bridge
            .start(pair.clone(), request, cancel.clone())
            .map_err(io::Error::other)?;
        assert_eq!(result.length_frames, 86_400);
        assert_eq!(result.rate_hz, 48_000);
        assert_eq!(result.lane, AbxLane::A);
        assert!(result.result.is_none());
        assert!(!result.can_answer);
        assert!(bridge.act(Token::default(), AbxAction::Pause).is_err());
        assert!(bridge.act(cancel.clone(), AbxAction::AnswerA).is_err());
        bridge
            .act(cancel.clone(), AbxAction::Listen(AbxLane::X))
            .map_err(io::Error::other)?;
        let now = Instant::now();
        while !bridge
            .latest(&cancel)
            .map_err(io::Error::other)?
            .is_some_and(|state| state.can_answer)
        {
            assert!(now.elapsed() < Duration::from_secs(2), "X never rendered");
            thread::sleep(Duration::from_millis(5));
        }
        let first_answer = bridge
            .act(cancel.clone(), AbxAction::AnswerA)
            .map_err(io::Error::other)?;
        assert_eq!(first_answer.answered, 1);
        assert!(first_answer.result.is_none() && !first_answer.can_answer);
        let paused = bridge
            .act(cancel.clone(), AbxAction::Pause)
            .map_err(io::Error::other)?;
        assert_eq!(paused.state, AbxState::Paused);
        let parked = bridge
            .act(cancel.clone(), AbxAction::Seek(10_000))
            .map_err(io::Error::other)?;
        assert_eq!(parked.state, AbxState::Paused);
        assert_eq!(parked.position_frames, 10_000);
        player.apply(Command::SetGain(0.24))?;
        let now = Instant::now();
        while bridge.latest(&cancel).is_ok() {
            assert!(
                now.elapsed() < Duration::from_secs(2),
                "changed volume did not release output"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(bridge.act(cancel, AbxAction::Resume).is_err());
        let closed = Token::new(AtomicBool::new(true));
        assert!(bridge.start(pair.clone(), request, closed).is_err());

        let last = Token::default();
        let fresh = AbxExcerptRequest {
            trials: 1,
            ..request
        };
        bridge
            .start(pair, fresh, last.clone())
            .map_err(io::Error::other)?;
        bridge
            .act(last.clone(), AbxAction::Listen(AbxLane::X))
            .map_err(io::Error::other)?;
        let now = Instant::now();
        while !bridge
            .latest(&last)
            .map_err(io::Error::other)?
            .is_some_and(|state| state.can_answer)
        {
            assert!(
                now.elapsed() < Duration::from_secs(2),
                "X never rendered in the fresh session"
            );
            thread::sleep(Duration::from_millis(5));
        }
        let view = bridge
            .act(last.clone(), AbxAction::AnswerA)
            .map_err(io::Error::other)?;
        assert_eq!(view.state, AbxState::Complete);
        let result = view.result.unwrap();
        assert_eq!(result.trials, 1);
        assert_eq!(
            Some(result.p_value),
            ddb_audio::abx_binomial_p(result.correct, result.trials)
        );
        assert!(bridge.act(last, AbxAction::Resume).is_err());
        assert!(abx_source::stopped(&player.snapshot()));
        Ok(())
    }
}
