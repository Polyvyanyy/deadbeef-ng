use ddb_audio::{Playback, PlaybackError, PlaybackOptions, PlaybackStatus};
use ddb_plugin_api::{
    AudioMut, AudioOutput, Decoder, Encoding, EntryId, Format, OutputDevice, OutputError, Render,
    RenderReport, TrackRange, WireFormat,
};
use std::{
    io,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
};

const QUANTUM: usize = 7;
const DELAY: u64 = 3;

struct Pcm {
    len: usize,
    next: usize,
}

impl Decoder for Pcm {
    fn format(&self) -> Format {
        Format {
            rate: 48_000,
            channels: 1,
            channel_mask: 0,
            encoding: Encoding::F32,
        }
    }
    fn total_frames(&self) -> Option<u64> {
        Some(self.len as u64)
    }
    fn position(&self) -> u64 {
        self.next as u64
    }
    fn seek(&mut self, n: u64) -> io::Result<()> {
        self.next = n as usize;
        Ok(())
    }
    fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
        let AudioMut::F32(dst) = dst else {
            unreachable!()
        };
        let count = dst.len().min(self.len - self.next);
        for (i, sample) in dst[..count].iter_mut().enumerate() {
            *sample = (self.next + i + 1) as f32 / 32.0;
        }
        self.next += count;
        Ok(count)
    }
}

#[derive(Default)]
struct Signals {
    submitted: AtomicUsize,
    callbacks: AtomicUsize,
    eof_rendered: AtomicBool,
    eof_queued: AtomicBool,
    drains: AtomicUsize,
}

struct Delayed {
    len: usize,
    acknowledge_tail: bool,
    signal: Arc<Signals>,
    render: Option<Box<dyn Render>>,
    awaiting: Option<RenderReport>,
    buffer: [u8; QUANTUM * 4],
}

impl Delayed {
    // Represents the device's queue acknowledgment, not just Render::eof.
    fn queue(&mut self, report: RenderReport) {
        let first = self.signal.submitted.load(Ordering::Acquire);
        for (i, bytes) in self.buffer[..report.media_frames * 4]
            .chunks_exact(4)
            .enumerate()
        {
            assert_eq!(
                f32::from_le_bytes(bytes.try_into().unwrap()),
                (first + i + 1) as f32 / 32.0
            );
        }
        self.signal
            .submitted
            .fetch_add(report.media_frames, Ordering::Release);
        self.signal.eof_queued.store(report.eof, Ordering::Release);
    }
}

impl AudioOutput for Delayed {
    fn devices(&mut self) -> Result<Vec<OutputDevice>, OutputError> {
        Ok(Vec::new())
    }
    fn open(&mut self, _: Option<&str>, _: WireFormat) -> Result<(), OutputError> {
        Ok(())
    }
    fn start(&mut self, render: Box<dyn Render>) -> Result<(), OutputError> {
        self.render = Some(render);
        Ok(())
    }
    fn set_active(&mut self, _: bool) -> Result<(), OutputError> {
        Ok(())
    }
    fn delay_frames(&self) -> u64 {
        DELAY
    }
    fn drain(&mut self) -> Result<(), OutputError> {
        self.signal.drains.fetch_add(1, Ordering::Release);
        assert!(self.signal.eof_rendered.load(Ordering::Acquire));
        assert!(!self.signal.eof_queued.load(Ordering::Acquire));
        let pending = self
            .awaiting
            .take()
            .expect("last callback left a tail awaiting queue");
        if self.acknowledge_tail {
            self.queue(pending);
        }
        if !self.signal.eof_queued.load(Ordering::Acquire) {
            return Err(OutputError::Backend(
                "device did not acknowledge the final buffer".into(),
            ));
        }
        assert_eq!(self.signal.submitted.load(Ordering::Acquire), self.len);
        Ok(())
    }
    fn stop(&mut self) -> Result<(), OutputError> {
        self.render = None;
        self.awaiting = None;
        Ok(())
    }
    fn poll_error(&mut self) -> Option<OutputError> {
        let Some(render) = &mut self.render else {
            return None;
        };
        if self.signal.eof_rendered.load(Ordering::Acquire) {
            return None;
        }
        let report = render.render(&mut self.buffer);
        self.signal.callbacks.fetch_add(1, Ordering::Release);
        if report.eof {
            self.signal.eof_rendered.store(true, Ordering::Release);
            self.awaiting = Some(report);
        } else {
            self.queue(report);
        }
        None
    }
}

fn engine(len: usize, acknowledge_tail: bool) -> (Playback, Arc<Signals>) {
    let signal = Arc::new(Signals::default());
    let mut playback = Playback::new(
        Box::new(Delayed {
            len,
            acknowledge_tail,
            signal: signal.clone(),
            render: None,
            awaiting: None,
            buffer: [0; QUANTUM * 4],
        }),
        PlaybackOptions::default(),
    );
    playback
        .play(
            EntryId(1),
            Box::new(Pcm { len, next: 0 }),
            TrackRange::default(),
        )
        .unwrap();
    (playback, signal)
}

#[test]
fn fixed_graph_latency_does_not_keep_playing_after_a_verified_tail() {
    for len in [0, 23] {
        let (mut playback, signal) = engine(len, true);
        let ended = (0..24)
            .find_map(|_| {
                let position = playback.poll().unwrap();
                position.ended.then_some(position)
            })
            .expect("the output drain, not a zero-valued delay, confirms EOF");
        assert_eq!(ended.position_frames, len as u64);
        assert_eq!(ended.underrun_frames, 0);
        assert_eq!(ended.status, PlaybackStatus::Stopped);
        assert_eq!(
            signal.callbacks.load(Ordering::Acquire),
            len.div_ceil(QUANTUM).max(1)
        );
        assert_eq!(signal.submitted.load(Ordering::Acquire), len);
        assert_eq!(signal.drains.load(Ordering::Acquire), 1);
    }
}

#[test]
fn a_missing_queue_acknowledgment_fails_without_a_successful_eof() {
    let (mut playback, signal) = engine(23, false);
    let error = (0..24)
        .find_map(|_| match playback.poll() {
            Ok(position) => {
                assert!(!position.ended);
                None
            }
            Err(error) => Some(error),
        })
        .expect("a missing tail must be reported as an output failure");
    assert!(matches!(
        error,
        PlaybackError::Output(OutputError::Backend(message))
            if message == "device did not acknowledge the final buffer"
    ));
    assert_eq!(signal.submitted.load(Ordering::Acquire), 21);
    assert_eq!(signal.drains.load(Ordering::Acquire), 1);
    assert!(!playback.poll().unwrap().ended);
}
