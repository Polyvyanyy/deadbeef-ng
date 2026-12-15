use ddb_audio::{
    FallbackOutput, OutgoingPcmTail, Playback, PlaybackError, PlaybackOptions, PlaybackPosition,
    PlaybackSegment, PlaybackStatus,
};
use ddb_plugin_api::{
    AudioMut, AudioOutput, Decoder, Encoding, EntryId, Format, OutputDevice, OutputError, Render,
    RenderReport, TrackRange, WireFormat,
};
use std::{
    io,
    sync::{Arc, Mutex},
    time::Duration,
};

const A: EntryId = EntryId(17);
const A_RATE: u32 = 44_100;
const PROGRAM_END: u64 = 42_924;
const SOURCE_END: u64 = 88_200;
const GAP: u64 = 1_764;
const PROGRAM: TrackRange = TrackRange {
    start: 0,
    end: Some(PROGRAM_END),
};
const PLAN: OutgoingPcmTail = OutgoingPcmTail {
    range: TrackRange {
        start: PROGRAM_END,
        end: Some(SOURCE_END),
    },
    authored_silence_frames: GAP,
};

#[derive(Default)]
struct Record {
    events: Vec<&'static str>,
    decoded: u64,
    seeks: Vec<u64>,
    captured: Vec<u8>,
    final_buffer: Option<Vec<u8>>,
    refuse_drain: bool,
}

struct FileA {
    next: u64,
    actual_end: u64,
    advertised_end: Option<u64>,
    encoding: Encoding,
    trace: Arc<Mutex<Record>>,
}

fn word(index: u64, channel: u64) -> i16 {
    let magnitude = 1 + ((index * 331 + channel * 173) % 31_943) as i16;
    if channel % 2 == 0 {
        magnitude
    } else {
        -magnitude
    }
}

impl Decoder for FileA {
    fn format(&self) -> Format {
        Format {
            rate: if self.encoding == Encoding::DsdMsb {
                2_822_400
            } else {
                A_RATE
            },
            channels: 2,
            channel_mask: 3,
            encoding: self.encoding,
        }
    }
    fn total_frames(&self) -> Option<u64> {
        self.advertised_end
    }
    fn position(&self) -> u64 {
        self.next
    }
    fn seek(&mut self, target: u64) -> io::Result<()> {
        if target > self.actual_end {
            return Err(io::Error::other("seek beyond fixture"));
        }
        self.trace.lock().unwrap().seeks.push(target);
        self.next = target;
        Ok(())
    }
    fn read(&mut self, output: AudioMut<'_>) -> io::Result<usize> {
        let AudioMut::S32(output) = output else {
            panic!("fixture expects signed PCM")
        };
        let count = (self.actual_end - self.next).min((output.len() / 2) as u64);
        for (i, frame) in output.chunks_exact_mut(2).take(count as usize).enumerate() {
            for (ch, item) in frame.iter_mut().enumerate() {
                *item = i32::from(word(self.next + i as u64, ch as u64)) << 16;
            }
        }
        self.next += count;
        self.trace.lock().unwrap().decoded += count;
        Ok(count as usize)
    }
}

#[derive(Default)]
struct ManualState {
    trace: Arc<Mutex<Record>>,
    wire: Option<WireFormat>,
    render: Option<Box<dyn Render>>,
    active: bool,
    refuse_releases: usize,
}

impl ManualState {
    fn pump(&mut self, room: usize) -> RenderReport {
        if !self.active {
            return RenderReport::default();
        }
        let render = self.render.as_mut().unwrap();
        let frame_bytes = render.format().frame_bytes();
        let mut bytes = vec![0x77; room * frame_bytes];
        let result = render.render(&mut bytes);
        bytes.truncate(result.output_frames * frame_bytes);
        let mut trace = self.trace.lock().unwrap();
        if result.eof {
            self.active = false;
            trace.events.push("render-eof");
            let prior = trace.final_buffer.replace(bytes);
            assert!(prior.is_none());
        } else {
            trace.captured.extend(bytes);
        }
        result
    }
}

struct Manual(Arc<Mutex<ManualState>>);
impl AudioOutput for Manual {
    fn devices(&mut self) -> Result<Vec<OutputDevice>, OutputError> {
        Ok(Vec::new())
    }
    fn open(&mut self, endpoint: Option<&str>, format: WireFormat) -> Result<(), OutputError> {
        assert_eq!(endpoint, Some("manual-a"));
        let mut out = self.0.lock().unwrap();
        assert!(out.wire.replace(format).is_none());
        out.trace.lock().unwrap().events.push("open");
        Ok(())
    }
    fn start(&mut self, render: Box<dyn Render>) -> Result<(), OutputError> {
        let mut out = self.0.lock().unwrap();
        assert_eq!(out.wire, Some(render.format()));
        assert!(out.render.replace(render).is_none());
        out.active = true;
        out.trace.lock().unwrap().events.push("start");
        Ok(())
    }
    fn set_active(&mut self, active: bool) -> Result<(), OutputError> {
        self.0.lock().unwrap().active = active;
        Ok(())
    }
    fn delay_frames(&self) -> u64 {
        0
    }
    fn drain(&mut self) -> Result<(), OutputError> {
        let out = self.0.lock().unwrap();
        assert!(out.wire.is_some());
        let mut trace = out.trace.lock().unwrap();
        assert!(trace.final_buffer.is_some());
        trace.events.push("drain");
        if trace.refuse_drain {
            return Err(OutputError::Backend(
                "final queue acknowledgment refused".into(),
            ));
        }
        let final_buffer = trace.final_buffer.take().unwrap();
        trace.captured.extend(final_buffer);
        Ok(())
    }
    fn stop(&mut self) -> Result<(), OutputError> {
        let mut out = self.0.lock().unwrap();
        if out.wire.is_some() && out.refuse_releases > 0 {
            out.refuse_releases -= 1;
            out.trace.lock().unwrap().events.push("release-busy");
            return Err(OutputError::Busy("test stream still owned".into()));
        }
        if out.wire.take().is_some() {
            let mut trace = out.trace.lock().unwrap();
            trace.events.push("release");
            trace.final_buffer = None;
        }
        out.render = None;
        out.active = false;
        Ok(())
    }
    fn poll_error(&mut self) -> Option<OutputError> {
        None
    }
}

struct Case {
    playback: Playback,
    out: Arc<Mutex<ManualState>>,
    trace: Arc<Mutex<Record>>,
}

fn case(release: bool) -> Case {
    let out = Arc::new(Mutex::new(ManualState::default()));
    let trace = out.lock().unwrap().trace.clone();
    let playback = Playback::new(
        Box::new(Manual(out.clone())),
        PlaybackOptions {
            device: Some("manual-a".into()),
            buffer_ms: 10,
            pause_release: if release {
                Duration::ZERO
            } else {
                Duration::from_secs(60)
            },
            ..PlaybackOptions::default()
        },
    );
    Case {
        playback,
        out,
        trace,
    }
}

impl Case {
    fn begin(
        &mut self,
        program: TrackRange,
        actual_end: u64,
        advertised_end: Option<u64>,
        encoding: Encoding,
    ) -> u64 {
        self.playback
            .play(
                A,
                Box::new(FileA {
                    next: 0,
                    actual_end,
                    advertised_end,
                    encoding,
                    trace: self.trace.clone(),
                }),
                program,
            )
            .unwrap();
        self.playback.pcm_processing().unwrap().epoch
    }
    fn arm(&mut self) -> u64 {
        let epoch = self.begin(
            PROGRAM,
            SOURCE_END,
            Some(SOURCE_END),
            Encoding::S32 { valid_bits: 16 },
        );
        self.playback.arm_outgoing_pcm_tail(epoch, PLAN).unwrap();
        epoch
    }
    fn pump(&mut self, room: usize) -> RenderReport {
        self.out.lock().unwrap().pump(room)
    }
    fn until_frames(
        &mut self,
        absolute_capture_len: u64,
        gate: &mut impl FnMut(u64, OutgoingPcmTail) -> bool,
    ) {
        loop {
            let written = self.trace.lock().unwrap().captured.len() as u64 / 4;
            if written == absolute_capture_len {
                return;
            }
            assert!(written < absolute_capture_len);
            let position = self
                .playback
                .poll_with_outgoing_pcm_tail(&mut *gate)
                .unwrap();
            assert!(position.epoch > 0);
            check_visible(position);
            assert!(!position.ended);
            let requested = (absolute_capture_len - written).min(139) as usize;
            let report = self.pump(requested);
            assert_eq!(report.media_frames, requested);
            assert!(!report.eof);
        }
    }
    fn finish(
        &mut self,
        gate: &mut impl FnMut(u64, OutgoingPcmTail) -> bool,
    ) -> Result<PlaybackPosition, PlaybackError> {
        for n in 0..2048 {
            let p = self.playback.poll_with_outgoing_pcm_tail(&mut *gate)?;
            check_visible(p);
            if p.ended {
                return Ok(p);
            }
            let q = [71, 227, 83, 149][n % 4];
            let report = self.pump(q);
            assert_eq!(report.media_frames, report.output_frames);
        }
        panic!("manual output did not finish");
    }
}

fn check_visible(p: PlaybackPosition) {
    assert_eq!(p.entry, Some(A));
    assert_eq!(p.rate_hz, A_RATE);
    assert_eq!(p.length_frames, Some(PROGRAM_END));
    assert_eq!(p.absolute_frames, p.position_frames);
    assert!(p.position_frames <= PROGRAM_END);
    assert_eq!(p.underrun_frames, 0);
}

fn expected(start: u64, end: u64, prelude: bool) -> Vec<u8> {
    let mut bytes = Vec::new();
    for n in start..end {
        if prelude && n == PROGRAM_END {
            bytes.resize(bytes.len() + GAP as usize * 4, 0);
        }
        for ch in 0..2 {
            bytes.extend(word(n, ch).to_le_bytes());
        }
    }
    bytes
}

#[test]
fn retains_one_clock_decoder_and_visible_a_until_exact_tail_drain() {
    let mut case = case(false);
    let epoch = case.arm();
    let mut grants = 0;
    let mut gate = |seen, tail| {
        assert_eq!(seen, epoch);
        assert_eq!(tail, PLAN);
        grants += 1;
        true
    };
    case.until_frames(PROGRAM_END + 100, &mut gate);
    let p = case
        .playback
        .poll_with_outgoing_pcm_tail(&mut gate)
        .unwrap();
    assert_eq!(p.position_frames, PROGRAM_END);
    assert!(!case.playback.outgoing_pcm_tail_drained(epoch));
    let ended = case.finish(&mut gate).unwrap();
    assert_eq!((ended.epoch, ended.position_frames), (epoch, PROGRAM_END));
    assert_eq!(grants, 1);
    assert!(case.playback.outgoing_pcm_tail_drained(epoch));
    assert!(!case
        .playback
        .outgoing_pcm_tail_drained(epoch.wrapping_add(1)));
    let trace = case.trace.lock().unwrap();
    assert_eq!(trace.decoded, SOURCE_END);
    assert!(trace.seeks.is_empty());
    assert_eq!(trace.captured, expected(0, SOURCE_END, true));
    assert_eq!(
        trace.events,
        ["open", "start", "render-eof", "drain", "release"]
    );
}

#[test]
fn denied_or_stale_gate_leaves_exact_program_and_never_writes_tail() {
    for ordinary_poll in [false, true] {
        let mut case = case(false);
        let epoch = case.arm();
        assert!(case
            .playback
            .arm_outgoing_pcm_tail(epoch + 1, PLAN)
            .is_err());
        assert!(case
            .playback
            .queue_adjacent(EntryId(19), PLAN.range)
            .is_err());
        // The caller's successor/intent changes before the decoder reaches
        // the boundary. The audio epoch alone does not authorize playback.
        let mut grant_count = 0;
        let mut gate = |actual, plan| {
            assert_eq!((actual, plan), (epoch, PLAN));
            grant_count += 1;
            false
        };
        case.until_frames(1_249, &mut gate);
        if ordinary_poll {
            for _ in 0..512 {
                let p = case.playback.poll().unwrap();
                check_visible(p);
                if p.ended {
                    break;
                }
                case.pump(227);
            }
            assert!(case.playback.poll().unwrap().ended);
            assert_eq!(grant_count, 0);
        } else {
            assert!(case.finish(&mut gate).unwrap().ended);
            assert_eq!(grant_count, 1);
        }
        assert!(!case.playback.outgoing_pcm_tail_drained(epoch));
        let trace = case.trace.lock().unwrap();
        assert_eq!(trace.decoded, PROGRAM_END);
        assert_eq!(trace.captured, expected(0, PROGRAM_END, false));
        assert_eq!(
            trace.events,
            ["open", "start", "render-eof", "drain", "release"]
        );
    }
}

#[test]
fn pause_preserves_private_authoring_and_source_cursor() {
    for (release, stop_at) in [
        (false, PROGRAM_END + 100),
        (true, 0),
        (true, PROGRAM_END - 11),
        (true, PROGRAM_END + 100),
        (true, PROGRAM_END + GAP + 313),
    ] {
        let mut case = case(release);
        let initial = case.arm();
        let mut epochs = Vec::new();
        let mut gate = |epoch, plan| {
            assert_eq!(plan, PLAN);
            epochs.push(epoch);
            true
        };
        case.until_frames(stop_at, &mut gate);
        case.playback.pause().unwrap();
        let paused = case
            .playback
            .poll_with_outgoing_pcm_tail(&mut gate)
            .unwrap();
        assert_eq!(paused.status, PlaybackStatus::Paused);
        assert_eq!(case.pump(33), RenderReport::default());
        let old_released = stop_at == 0 || release;
        assert_eq!(case.playback.negotiated_format().is_none(), old_released);

        case.playback.resume().unwrap();
        let ended = case.finish(&mut gate).unwrap();
        assert_eq!(ended.epoch != initial, old_released);
        assert!(case.playback.outgoing_pcm_tail_drained(ended.epoch));
        let trace = case.trace.lock().unwrap();
        assert_eq!(
            trace.captured,
            expected(0, SOURCE_END, true),
            "stop_at={stop_at}"
        );
        assert_eq!(
            trace.events.iter().filter(|&&ev| ev == "open").count(),
            if old_released { 2 } else { 1 }
        );
        assert_eq!(*epochs.last().unwrap(), ended.epoch);
        if old_released && stop_at > 0 {
            let physical = if stop_at < PROGRAM_END {
                stop_at
            } else {
                stop_at.saturating_sub(GAP).max(PROGRAM_END)
            };
            if stop_at == PROGRAM_END + 100 {
                // During authored silence the decoder need not have read
                // ahead. An already-correct source cursor needs no seek.
                assert!(trace.seeks.is_empty() || trace.seeks == [physical]);
            } else {
                assert_eq!(trace.seeks, [physical]);
            }
        } else {
            assert!(trace.seeks.is_empty());
        }
    }
}

#[test]
fn seek_cancels_phase_and_cannot_target_hidden_tail() {
    let mut case = case(false);
    let old = case.arm();
    case.until_frames(PROGRAM_END + 100, &mut |_, _| true);
    assert!(case.playback.arm_outgoing_pcm_tail(old, PLAN).is_err());
    assert!(case.playback.seek(PROGRAM_END + 1).is_err());
    case.playback.seek(PROGRAM_END - 11).unwrap();
    assert!(
        case.finish(&mut |_, _| panic!("seek must invalidate tail admission"))
            .unwrap()
            .ended
    );
    assert!(!case.playback.outgoing_pcm_tail_drained(old));
    let trace = case.trace.lock().unwrap();
    assert_eq!(trace.seeks, [PROGRAM_END - 11]);
    assert_eq!(trace.captured.len() as u64 / 4, PROGRAM_END + 100 + 11);
    assert_eq!(
        &trace.captured[(PROGRAM_END as usize + 100) * 4..],
        &expected(PROGRAM_END - 11, PROGRAM_END, false)
    );
}

#[test]
fn refuses_wrong_extent_unverified_clock_raw_or_late_attachment() {
    let pcm = Encoding::S32 { valid_bits: 16 };
    for (advertised, plan) in [
        (None, PLAN),
        (
            Some(SOURCE_END),
            OutgoingPcmTail {
                range: TrackRange {
                    start: PROGRAM_END + 1,
                    end: Some(SOURCE_END),
                },
                ..PLAN
            },
        ),
        (
            Some(SOURCE_END),
            OutgoingPcmTail {
                range: TrackRange {
                    start: PROGRAM_END,
                    end: Some(SOURCE_END - 1),
                },
                ..PLAN
            },
        ),
        (
            Some(SOURCE_END),
            OutgoingPcmTail {
                range: TrackRange {
                    start: PROGRAM_END,
                    end: None,
                },
                ..PLAN
            },
        ),
    ] {
        let mut case = case(false);
        let epoch = case.begin(PROGRAM, SOURCE_END, advertised, pcm);
        assert!(case.playback.arm_outgoing_pcm_tail(epoch, plan).is_err());
        assert_eq!(case.trace.lock().unwrap().decoded, 0);
    }
    let mut converted = case(false);
    converted.playback.set_rate_override(Some(48_000)).unwrap();
    let epoch = converted.begin(PROGRAM, SOURCE_END, Some(SOURCE_END), pcm);
    assert!(converted
        .playback
        .arm_outgoing_pcm_tail(epoch, PLAN)
        .is_err());
    let mut raw = case(false);
    let epoch = raw.begin(PROGRAM, SOURCE_END, Some(SOURCE_END), Encoding::DsdMsb);
    assert!(raw.playback.arm_outgoing_pcm_tail(epoch, PLAN).is_err());
    let mut late = case(false);
    let epoch = late.begin(PROGRAM, SOURCE_END, Some(SOURCE_END), pcm);
    late.finish(&mut |_, _| false).unwrap();
    assert!(late.playback.arm_outgoing_pcm_tail(epoch, PLAN).is_err());
}

#[test]
fn short_source_or_missing_drain_receipt_cannot_complete_tail() {
    for short in [false, true] {
        let mut case = case(false);
        let epoch = case.begin(
            PROGRAM,
            if short { SOURCE_END - 17 } else { SOURCE_END },
            Some(SOURCE_END),
            Encoding::S32 { valid_bits: 16 },
        );
        case.trace.lock().unwrap().refuse_drain = !short;
        case.playback.arm_outgoing_pcm_tail(epoch, PLAN).unwrap();
        let result = case.finish(&mut |_, _| true).unwrap_err();
        if short {
            assert!(
                matches!(result, PlaybackError::Decode(e) if e.kind() == io::ErrorKind::UnexpectedEof)
            );
            assert!(!case.trace.lock().unwrap().events.contains(&"drain"));
        } else {
            assert!(matches!(
                result,
                PlaybackError::Output(OutputError::Backend(_))
            ));
            assert!(case.trace.lock().unwrap().events.ends_with(&[
                "render-eof",
                "drain",
                "release"
            ]));
        }
        assert!(!case.playback.outgoing_pcm_tail_drained(epoch));
    }
}

#[test]
fn acknowledged_drain_without_release_never_authorizes_a_handoff() {
    for refusals in [1, 4] {
        let out = Arc::new(Mutex::new(ManualState {
            refuse_releases: refusals,
            ..ManualState::default()
        }));
        let trace = out.lock().unwrap().trace.clone();
        let next = Arc::new(Mutex::new(ManualState::default()));
        let next_trace = next.lock().unwrap().trace.clone();
        let mut routes = FallbackOutput::default();
        // Automatic routing would try the alternate first.
        routes.register("new", Box::new(Manual(next))).unwrap();
        routes
            .register("old", Box::new(Manual(out.clone())))
            .unwrap();
        let playback = Playback::new(
            Box::new(routes),
            PlaybackOptions {
                device: Some("old/manual-a".into()),
                buffer_ms: 10,
                ..PlaybackOptions::default()
            },
        );
        let mut case = Case {
            playback,
            out,
            trace,
        };
        let epoch = case.arm();
        let busy = |err| assert!(matches!(err, PlaybackError::Output(OutputError::Busy(_))));
        busy(case.finish(&mut |_, _| true).unwrap_err());
        assert!(!case.playback.outgoing_pcm_tail_drained(epoch));
        assert!(!case.playback.poll().unwrap().ended);
        let released = case.out.lock().unwrap().wire.is_none();
        {
            let trace = case.trace.lock().unwrap();
            assert_eq!(trace.captured, expected(0, SOURCE_END, true));
            assert_eq!(
                &trace.events[..5],
                ["open", "start", "render-eof", "drain", "release-busy"]
            );
            // Error cleanup retries stop, but even success here cannot turn
            // the failed completion into a receipt for the incoming program.
            if refusals == 1 {
                assert_eq!(&trace.events[5..], ["release"]);
                assert!(released);
                continue;
            }
            assert_eq!(&trace.events[5..], ["release-busy"]);
        }

        let plan = [PlaybackSegment {
            entry: EntryId(18),
            range: PROGRAM,
            pregap_frames: 0,
        }];
        let decoder = || {
            Box::new(FileA {
                next: 0,
                actual_end: PROGRAM_END,
                advertised_end: Some(PROGRAM_END),
                encoding: Encoding::S32 { valid_bits: 16 },
                trace: next_trace.clone(),
            })
        };
        for route in [None, Some("new/manual-a".into())] {
            case.playback.change_device(route).unwrap();
            busy(case.playback.play_segments(decoder(), &plan).unwrap_err());
            assert!(!case.playback.outgoing_pcm_tail_drained(epoch));
            let old = case.out.lock().unwrap();
            assert!(old.wire.is_some() && old.render.is_some());
            assert!(next_trace.lock().unwrap().events.is_empty());
        }
        case.playback.stop().unwrap();
        assert!(case.out.lock().unwrap().wire.is_none());
        assert_eq!(
            &case.trace.lock().unwrap().events[4..],
            [
                "release-busy",
                "release-busy",
                "release-busy",
                "release-busy",
                "release"
            ]
        );
        assert!(!case.playback.outgoing_pcm_tail_drained(epoch));
        case.playback.play_segments(decoder(), &plan).unwrap();
        assert_eq!(next_trace.lock().unwrap().events, ["open"]);
        case.playback.stop().unwrap();
    }
}
