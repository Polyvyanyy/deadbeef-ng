use ddb_audio::{
    AbxAnswer, AbxExcerpt, AbxListen, AbxPlayback, AbxPlaybackError, AbxPlaybackState, AbxResult,
    AbxSession,
};
use ddb_plugin_api::{
    AudioOutput, Encoding, Format, OutputDevice, OutputError, Render, RenderReport, WireEncoding,
    WireFormat,
};
use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

const A: [f32; 8] = [0.125, 0.25, 0.375, 0.5, 0.625, 0.75, 0.875, 0.9375];
const B: [f32; 8] = [-0.125, -0.25, -0.375, -0.5, -0.625, -0.75, -0.875, -0.9375];
const DEVICE: &str = "fixture.speaker";
const WIRE: WireFormat = WireFormat {
    rate: 48_000,
    channels: 1,
    channel_mask: 4,
    encoding: WireEncoding::F32Le,
};

fn session(trials: u16) -> AbxSession {
    let excerpt = |samples: &[f32]| AbxExcerpt {
        format: Format {
            rate: WIRE.rate,
            channels: WIRE.channels,
            channel_mask: WIRE.channel_mask,
            encoding: Encoding::F32,
        },
        samples: samples.to_vec(),
        integrated_lufs: -20.0,
    };
    AbxSession::prepare(excerpt(&A), excerpt(&B), trials).unwrap()
}

struct Gate {
    entered: SyncSender<()>,
    release: Receiver<()>,
}

impl Gate {
    fn wait(self) {
        self.entered.send(()).unwrap();
        self.release.recv_timeout(Duration::from_secs(3)).unwrap();
    }
}

fn gate() -> (Gate, Receiver<()>, SyncSender<()>) {
    let (entered, ready) = mpsc::sync_channel(0);
    let (resume, release) = mpsc::sync_channel(0);
    (Gate { entered, release }, ready, resume)
}

#[derive(Default)]
struct Probe {
    requests: Vec<(Option<String>, WireFormat)>,
    active: bool,
    source: Option<Box<dyn Render>>,
    eof: bool,
    started: usize,
    activity: Vec<bool>,
    drains: usize,
    stops: usize,
    fail_open: Option<OutputError>,
    fail_start: Option<OutputError>,
    fail_poll: Option<OutputError>,
    fail_drain: Option<OutputError>,
    fail_stop: Option<OutputError>,
    gate_open: Option<(usize, Gate)>,
    gate_start: Option<(usize, Gate)>,
}

impl Probe {
    fn pump(&mut self, capacity: usize) -> (RenderReport, Vec<f32>) {
        if !self.active {
            return (RenderReport::default(), Vec::new());
        }
        let mut bytes = vec![0xf5; capacity * WIRE.frame_bytes()];
        let report = self.source.as_mut().unwrap().render(&mut bytes);
        self.eof = report.eof;
        let samples = bytes[..report.output_frames * WIRE.frame_bytes()]
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        (report, samples)
    }
}

struct Device(Arc<Mutex<Probe>>);
impl AudioOutput for Device {
    fn devices(&mut self) -> Result<Vec<OutputDevice>, OutputError> {
        panic!("ABX must not discover a fallback endpoint");
    }

    fn open(&mut self, named: Option<&str>, format: WireFormat) -> Result<(), OutputError> {
        let mut state = self.0.lock().unwrap();
        assert!(state.source.is_none());
        state.requests.push((named.map(str::to_owned), format));
        if let Some(error) = state.fail_open.clone() {
            return Err(error);
        }
        assert_eq!(format, WIRE);
        let gate = state
            .gate_open
            .as_ref()
            .filter(|(nth, _)| *nth == state.requests.len())
            .map(|_| ());
        let gate = gate.and_then(|()| state.gate_open.take());
        drop(state);
        if let Some((_, gate)) = gate {
            gate.wait();
        }
        Ok(())
    }

    fn start(&mut self, render: Box<dyn Render>) -> Result<(), OutputError> {
        let mut state = self.0.lock().unwrap();
        if let Some(error) = state.fail_start.clone() {
            return Err(error);
        }
        assert_eq!(render.format(), WIRE);
        state.source = Some(render);
        state.active = true;
        state.eof = false;
        state.started += 1;
        let gate = state
            .gate_start
            .as_ref()
            .filter(|(nth, _)| *nth == state.started)
            .map(|_| ());
        let gate = gate.and_then(|()| state.gate_start.take());
        drop(state);
        if let Some((_, gate)) = gate {
            gate.wait();
        }
        Ok(())
    }

    fn set_active(&mut self, active: bool) -> Result<(), OutputError> {
        let mut state = self.0.lock().unwrap();
        state.activity.push(active);
        state.active = active;
        Ok(())
    }

    fn delay_frames(&self) -> u64 {
        5 // Nonzero even at EOF; the backend acknowledges its drain.
    }

    fn drain(&mut self) -> Result<(), OutputError> {
        let mut state = self.0.lock().unwrap();
        assert!(
            state.eof,
            "drain before the final render is not a completion acknowledgment"
        );
        state.drains += 1;
        if let Some(error) = state.fail_drain.clone() {
            return Err(error);
        }
        Ok(())
    }

    fn stop(&mut self) -> Result<(), OutputError> {
        let mut state = self.0.lock().unwrap();
        state.stops += 1;
        if let Some(failure) = state.fail_stop.take() {
            return Err(failure);
        }
        state.active = false;
        state.source = None;
        Ok(())
    }

    fn poll_error(&mut self) -> Option<OutputError> {
        self.0.lock().unwrap().fail_poll.take()
    }
}

fn sink(probe: &Arc<Mutex<Probe>>) -> Box<dyn AudioOutput> {
    Box::new(Device(probe.clone()))
}

fn assert_cancelled<T>(result: Result<T, AbxPlaybackError>) {
    assert!(matches!(
        result,
        Err(AbxPlaybackError::Session(error)) if error.kind() == io::ErrorKind::Interrupted
    ));
}

#[test]
fn pre_cancelled_abx_never_opens_the_output() {
    let probe: Arc<Mutex<Probe>> = Arc::default();
    let cancel = Arc::new(AtomicBool::new(true));
    assert_cancelled(AbxPlayback::start_cancellable(
        session(2),
        sink(&probe),
        DEVICE,
        cancel,
    ));
    let state = probe.lock().unwrap();
    assert!(state.requests.is_empty());
    assert_eq!((state.started, state.stops), (0, 0));
}

#[test]
fn cancel_during_abx_open_closes_without_a_late_start() {
    let probe: Arc<Mutex<Probe>> = Arc::default();
    let cancel = Arc::new(AtomicBool::new(false));
    let (blocked_open, entered, release) = gate();
    probe.lock().unwrap().gate_open = Some((1, blocked_open));
    let backend = sink(&probe);
    let token = cancel.clone();
    let worker =
        thread::spawn(move || AbxPlayback::start_cancellable(session(2), backend, DEVICE, token));
    entered.recv_timeout(Duration::from_secs(3)).unwrap();
    cancel.store(true, Ordering::Release);
    release.send(()).unwrap();
    assert_cancelled(worker.join().unwrap());
    let state = probe.lock().unwrap();
    assert_eq!(state.requests, [(Some(DEVICE.to_owned()), WIRE)]);
    assert_eq!((state.started, state.stops), (0, 1));
    assert!(state.source.is_none());
}

#[test]
fn cancel_during_in_flight_abx_start_fences_pcm_without_advancing() {
    let probe: Arc<Mutex<Probe>> = Arc::default();
    let cancel = Arc::new(AtomicBool::new(false));
    let (blocked_start, entered, release) = gate();
    probe.lock().unwrap().gate_start = Some((1, blocked_start));
    let backend = sink(&probe);
    let token = cancel.clone();
    let worker =
        thread::spawn(move || AbxPlayback::start_cancellable(session(2), backend, DEVICE, token));
    entered.recv_timeout(Duration::from_secs(3)).unwrap();
    cancel.store(true, Ordering::Release);
    {
        let mut state = probe.lock().unwrap();
        let mut bytes = [0xff; 17];
        assert_eq!(
            state.source.as_mut().unwrap().render(&mut bytes),
            RenderReport {
                output_frames: 4,
                ..RenderReport::default()
            }
        );
        assert_eq!(&bytes[..16], &[0; 16]);
        assert_eq!(bytes[16], 0xff);
    }
    release.send(()).unwrap();
    assert_cancelled(worker.join().unwrap());
    let state = probe.lock().unwrap();
    assert_eq!((state.started, state.stops), (1, 1));
    assert!(state.source.is_none());
}

#[test]
fn cancelled_abx_seek_or_replay_never_starts_the_reopened_output() {
    for seek in [true, false] {
        let probe: Arc<Mutex<Probe>> = Arc::default();
        let cancel = Arc::new(AtomicBool::new(false));
        let (blocked_reopen, entered, release) = gate();
        probe.lock().unwrap().gate_open = Some((2, blocked_reopen));
        let backend = sink(&probe);
        let token = cancel.clone();
        let worker = thread::spawn(move || {
            let mut output =
                AbxPlayback::start_cancellable(session(2), backend, DEVICE, token).unwrap();
            let result = if seek {
                output.seek_frame(2)
            } else {
                output.replay()
            };
            (result, output.state(), output.progress().result)
        });
        entered.recv_timeout(Duration::from_secs(3)).unwrap();
        cancel.store(true, Ordering::Release);
        release.send(()).unwrap();
        let (result, state, score) = worker.join().unwrap();
        assert_cancelled(result);
        assert_eq!(state, AbxPlaybackState::Stopped);
        assert_eq!(score, None);
        let state = probe.lock().unwrap();
        assert_eq!(state.requests, vec![(Some(DEVICE.to_owned()), WIRE); 2]);
        assert_eq!((state.started, state.stops), (1, 2));
        assert!(state.source.is_none());
    }
}

#[test]
fn requested_cancel_can_be_fenced_before_poll_and_cleanup_failure_is_retryable() {
    let probe: Arc<Mutex<Probe>> = Arc::default();
    let cancel = Arc::new(AtomicBool::new(false));
    let mut output =
        AbxPlayback::start_cancellable(session(2), sink(&probe), DEVICE, cancel.clone()).unwrap();
    output.select(AbxListen::X).unwrap();
    assert_eq!(probe.lock().unwrap().pump(1).0.media_frames, 1);
    assert!(output.can_answer());
    cancel.store(true, Ordering::Release);
    assert!(!output.can_answer());
    let (report, samples) = probe.lock().unwrap().pump(3);
    assert_eq!(
        report,
        RenderReport {
            output_frames: 3,
            ..RenderReport::default()
        }
    );
    assert_eq!(samples, [0.0; 3]);
    assert_eq!(output.progress().position_frames, 1);

    probe.lock().unwrap().fail_stop = Some(OutputError::Backend("stop not acknowledged".into()));
    assert!(matches!(
        output.poll(),
        Err(AbxPlaybackError::Output(OutputError::Backend(message))) if message == "stop not acknowledged"
    ));
    assert_eq!(output.state(), AbxPlaybackState::Stopped);
    assert!(output.resume().is_err());
    assert!(probe.lock().unwrap().source.is_some());
    output.stop().unwrap();
    assert_eq!(output.progress().result, None);
    assert!(probe.lock().unwrap().source.is_none());
    assert_eq!(probe.lock().unwrap().stops, 2);
}

#[test]
fn abxy_share_one_clock_and_cork_without_reopening_until_explicit_replay() {
    let probe: Arc<Mutex<Probe>> = Arc::default();
    let mut output = AbxPlayback::start(session(2), sink(&probe), DEVICE).unwrap();
    assert_eq!(output.wire_format(), WIRE);
    assert_eq!(output.progress().result, None);
    assert_eq!(probe.lock().unwrap().pump(2).1, A[..2]);
    output.select(AbxListen::B).unwrap();
    assert_eq!(probe.lock().unwrap().pump(1).1, B[2..3]);
    output.select(AbxListen::Y).unwrap();
    let y = probe.lock().unwrap().pump(1).1[0];
    assert_eq!(output.progress().listening, AbxListen::Y);
    assert!(!output.can_answer());
    assert!(output.answer(AbxAnswer::A).is_err());
    assert_eq!(output.progress().answered, 0);

    output.pause().unwrap();
    assert_eq!(output.state(), AbxPlaybackState::Paused);
    assert!(output.progress().paused);
    assert_eq!(
        probe.lock().unwrap().pump(4),
        (RenderReport::default(), Vec::new())
    );
    assert_eq!(output.progress().position_frames, 4);
    output.resume().unwrap();
    output.select(AbxListen::X).unwrap();
    assert!(!output.can_answer());
    let x_is_a = y.is_sign_negative();
    let x = if x_is_a { &A } else { &B };
    assert_eq!(probe.lock().unwrap().pump(2).1, x[4..6]);
    assert!(output.can_answer());
    assert_eq!(output.progress().position_frames, 6);
    assert_eq!(output.poll().unwrap(), AbxPlaybackState::Playing);
    assert_eq!(probe.lock().unwrap().drains, 0);

    let (tail, audio) = probe.lock().unwrap().pump(4);
    assert_eq!(
        tail,
        RenderReport {
            media_frames: 2,
            output_frames: 2,
            eof: true
        }
    );
    assert_eq!(audio, x[6..]);
    assert_eq!(output.poll().unwrap(), AbxPlaybackState::Exhausted);
    assert_eq!(output.progress().position_frames, 8);
    assert!(output.can_answer());
    assert!(output.resume().is_err());
    assert_eq!(
        probe.lock().unwrap().requests,
        [(Some(DEVICE.to_owned()), WIRE)]
    );
    assert_eq!(probe.lock().unwrap().activity, [false, true]);
    assert_eq!(probe.lock().unwrap().drains, 1);
    assert_eq!(probe.lock().unwrap().stops, 1);

    output
        .answer(if x_is_a { AbxAnswer::A } else { AbxAnswer::B })
        .unwrap();
    assert_eq!(output.progress().answered, 1);
    assert_eq!(output.progress().result, None);
    assert!(!output.can_answer());
    output.replay().unwrap();
    assert_eq!(output.progress().position_frames, 0);
    assert_eq!(output.progress().listening, AbxListen::A);
    assert_eq!(probe.lock().unwrap().started, 2);
    assert_eq!(probe.lock().unwrap().pump(1).1, A[..1]);
    output.select(AbxListen::X).unwrap();
    let next = probe.lock().unwrap().pump(1).1[0];
    // Answer the opposite of the actual second sample: 1/2, p=0.75.
    output
        .answer(if next.is_sign_positive() {
            AbxAnswer::B
        } else {
            AbxAnswer::A
        })
        .unwrap();
    assert_eq!(output.state(), AbxPlaybackState::Complete);
    assert!(!output.can_answer());
    assert_eq!(
        output.progress().result,
        Some(AbxResult {
            correct: 1,
            trials: 2,
            p_value: 0.75
        })
    );
    assert!(probe.lock().unwrap().source.is_none());
    assert!(output.replay().is_err());
    assert!(output.select(AbxListen::A).is_err());
}

#[test]
fn reaching_eof_on_y_cannot_enable_a_guess_without_rendering_x() {
    let probe: Arc<Mutex<Probe>> = Arc::default();
    let mut output = AbxPlayback::start(session(1), sink(&probe), DEVICE).unwrap();
    output.select(AbxListen::Y).unwrap();
    assert!(probe.lock().unwrap().pump(A.len()).0.eof);
    assert_eq!(output.poll().unwrap(), AbxPlaybackState::Exhausted);
    assert!(!output.can_answer());
    output.select(AbxListen::X).unwrap();
    assert!(!output.can_answer());
    assert!(output.answer(AbxAnswer::A).is_err());
    output.replay().unwrap();
    assert!(!output.can_answer());
    assert_eq!(probe.lock().unwrap().pump(1).0.media_frames, 1);
    assert!(output.can_answer());
    output.pause().unwrap();
    assert!(output.can_answer());
    output.stop().unwrap();
    assert!(!output.can_answer());
}

#[test]
fn impossible_exact_wire_or_default_ep_fails_without_fallback_and_releases_output() {
    let probe: Arc<Mutex<Probe>> = Arc::default();
    for endpoint in [
        "",
        "default",
        "pipewire/auto",
        "@DEFAULT_AUDIO_SINK@",
        "test/",
    ] {
        assert!(matches!(
            AbxPlayback::start(session(1), sink(&probe), endpoint),
            Err(AbxPlaybackError::Session(_))
        ));
    }
    assert!(probe.lock().unwrap().requests.is_empty());
    probe.lock().unwrap().fail_open = Some(OutputError::Unsupported(WIRE));
    assert!(matches!(
        AbxPlayback::start(session(1), sink(&probe), DEVICE),
        Err(AbxPlaybackError::Output(OutputError::Unsupported(wire))) if wire == WIRE
    ));
    assert_eq!(
        probe.lock().unwrap().requests,
        [(Some(DEVICE.to_owned()), WIRE)]
    );
    assert_eq!(probe.lock().unwrap().stops, 1);
    let probe: Arc<Mutex<Probe>> = Arc::default();
    probe.lock().unwrap().fail_start = Some(OutputError::Backend("test device start error".into()));
    assert!(matches!(
        AbxPlayback::start(session(1), sink(&probe), DEVICE),
        Err(AbxPlaybackError::Output(OutputError::Backend(message))) if message == "test device start error"
    ));
    assert_eq!(probe.lock().unwrap().stops, 1);
}

#[test]
fn explicit_stop_drop_and_failed_eof_release_the_one_renderer_without_reporting_a_score() {
    for requested in [true, false] {
        let probe: Arc<Mutex<Probe>> = Arc::default();
        let mut output = AbxPlayback::start(session(1), sink(&probe), DEVICE).unwrap();
        assert_eq!(probe.lock().unwrap().pump(1).1, A[..1]);
        if requested {
            output.stop().unwrap();
            assert_eq!(output.state(), AbxPlaybackState::Stopped);
        }
        drop(output);
        let mut trace = probe.lock().unwrap();
        assert!(trace.source.is_none());
        assert_eq!(trace.stops, 1);
        assert_eq!(trace.drains, 0);
        assert_eq!(trace.pump(10).0, RenderReport::default());
    }

    let probe: Arc<Mutex<Probe>> = Arc::default();
    probe.lock().unwrap().fail_drain = Some(OutputError::Backend("missing EOF ACK".into()));
    let mut output = AbxPlayback::start(session(1), sink(&probe), DEVICE).unwrap();
    output.select(AbxListen::X).unwrap();
    let (tail, _) = probe.lock().unwrap().pump(10);
    assert!(tail.eof);
    assert!(
        matches!(output.poll(), Err(AbxPlaybackError::Output(OutputError::Backend(message))) if message == "missing EOF ACK")
    );
    assert_eq!(output.state(), AbxPlaybackState::Stopped);
    assert_eq!(output.progress().result, None);
    assert!(output.answer(AbxAnswer::A).is_err());
    assert_eq!(probe.lock().unwrap().drains, 1);
    assert_eq!(probe.lock().unwrap().stops, 1);
}

#[test]
fn excerpt_seek_keeps_one_blind_cursor_and_waits_for_explicit_resume() {
    let probe: Arc<Mutex<Probe>> = Arc::default();
    let mut output = AbxPlayback::start(session(2), sink(&probe), DEVICE).unwrap();
    output.select(AbxListen::Y).unwrap();
    assert!(output.seek_frame(WIRE.rate.into()).is_err());
    assert!(output.seek_frame(A.len() as u64).is_err());
    assert_eq!(output.progress().position_frames, 0);
    assert_eq!(probe.lock().unwrap().requests.len(), 1);

    output.seek_frame(4).unwrap();
    assert_eq!(output.state(), AbxPlaybackState::Playing);
    assert_eq!(output.progress().position_frames, 4);
    assert_eq!(output.progress().listening, AbxListen::Y);
    let y = probe.lock().unwrap().pump(1).1[0];
    assert_eq!(y.abs(), A[4]);
    assert!(output.answer(AbxAnswer::A).is_err());
    output.select(AbxListen::X).unwrap();
    assert_eq!(probe.lock().unwrap().pump(1).1, [-y.signum() * A[5]]);
    assert_eq!(probe.lock().unwrap().requests.len(), 2);

    output.pause().unwrap();
    output.seek_frame(2).unwrap();
    output.seek_frame(3).unwrap();
    assert_eq!(output.state(), AbxPlaybackState::Paused);
    assert!(output.progress().paused);
    assert_eq!(output.progress().position_frames, 3);
    assert_eq!(output.progress().listening, AbxListen::X);
    assert_eq!(output.poll().unwrap(), AbxPlaybackState::Paused);
    {
        let mut state = probe.lock().unwrap();
        assert_eq!(state.requests.len(), 2);
        assert_eq!(state.stops, 2);
        assert!(state.source.is_none());
        assert_eq!(state.pump(8).0, RenderReport::default());
    }
    // Listening to X earlier in this trial is not undone by seeking.
    output.answer(AbxAnswer::A).unwrap();
    assert_eq!(output.progress().answered, 1);
    assert_eq!(output.progress().result, None);
    assert_eq!(output.progress().listening, AbxListen::A);

    output.select(AbxListen::B).unwrap();
    output.resume().unwrap();
    assert_eq!(probe.lock().unwrap().pump(1).1, B[3..4]);
    output.select(AbxListen::A).unwrap();
    assert_eq!(probe.lock().unwrap().pump(8).1, A[4..]);
    assert_eq!(output.poll().unwrap(), AbxPlaybackState::Exhausted);
    output.seek_frame(1).unwrap();
    assert_eq!(output.state(), AbxPlaybackState::Paused);
    assert_eq!(output.progress().position_frames, 1);
    assert_eq!(probe.lock().unwrap().requests.len(), 3);
    assert!(probe.lock().unwrap().source.is_none());
    output.stop().unwrap();
    assert!(output.seek_frame(0).is_err());
    assert!(output.resume().is_err());
}

#[test]
fn failed_abx_seek_reopen_is_terminal_without_using_another_endpoint() {
    let probe: Arc<Mutex<Probe>> = Arc::default();
    let mut output = AbxPlayback::start(session(1), sink(&probe), DEVICE).unwrap();
    probe.lock().unwrap().fail_open = Some(OutputError::Unavailable("endpoint gone".into()));
    assert!(matches!(
        output.seek_frame(1),
        Err(AbxPlaybackError::Output(OutputError::Unavailable(_)))
    ));
    assert_eq!(output.state(), AbxPlaybackState::Stopped);
    assert_eq!(output.progress().result, None);
    assert!(output.resume().is_err());
    let state = probe.lock().unwrap();
    assert_eq!(state.requests, vec![(Some(DEVICE.to_owned()), WIRE); 2]);
    assert_eq!(state.started, 1);
    assert_eq!(state.stops, 2);
    assert!(state.source.is_none());
}

#[test]
fn a_session_with_an_existing_render_lease_is_refused_without_opening() {
    let probe: Arc<Mutex<Probe>> = Arc::default();
    let session = session(1);
    let render = session.renderer().unwrap();
    assert!(matches!(
        AbxPlayback::start(session, sink(&probe), DEVICE),
        Err(AbxPlaybackError::Session(_))
    ));
    assert!(probe.lock().unwrap().requests.is_empty());
    drop(render);
}
