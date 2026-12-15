use crate::{visual, VisualWindow};
use ddb_plugin_api::{BitOrder, Render, RenderReport, WireEncoding, WireFormat};
use rtrb::{Consumer, Producer, RingBuffer};
use std::{
    collections::VecDeque,
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

const HISTORY_CAPACITY: usize = 8192;
const BUFFER_LIMIT: usize = 256 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RenderStats {
    pub epoch: u64,
    pub media_frames: u64,
    pub output_frames: u64,
    pub underrun_frames: u64,
    pub complete: bool,
}

#[derive(Clone, Copy)]
struct RenderSpan {
    before: RenderStats,
    after: RenderStats,
    preroll: u64,
}

#[derive(Default)]
struct Shared {
    finished: AtomicBool,
    lost_history: AtomicBool,
}

/// Producer and control-side playhead. A seek replaces the entire pair after
/// stopping the previous sink, so queued data cannot survive a new epoch.
pub struct AudioProducer {
    audio: Producer<u8>,
    frame_bytes: usize,
    shared: Arc<Shared>,
    history: Consumer<RenderSpan>,
    visual: visual::VisualReader,
    spans: VecDeque<RenderSpan>,
    stats: RenderStats,
    written: u64,
}

/// Fixed-format, lock-free pull source. Only the backend borrows its output.
pub struct AudioRender {
    audio: Consumer<u8>,
    shared: Arc<Shared>,
    history: Producer<RenderSpan>,
    visual: visual::VisualWriter,
    format: WireFormat,
    stats: RenderStats,
    next_marker: u8,
    preroll_remaining: u64,
}

pub fn timeline(
    format: WireFormat,
    capacity_frames: usize,
    epoch: u64,
) -> io::Result<(AudioProducer, AudioRender)> {
    let frame_bytes = format.frame_bytes();
    let capacity = capacity_frames.checked_mul(frame_bytes);
    if format.rate == 0 || frame_bytes == 0 || !matches!(capacity, Some(1..=BUFFER_LIMIT)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid audio buffer geometry",
        ));
    }
    let (audio_tx, audio_rx) = RingBuffer::new(capacity.unwrap_or_default());
    let (history_tx, history_rx) = RingBuffer::new(HISTORY_CAPACITY);
    let (visual_rx, visual_tx) = visual::tap(format, epoch);
    let shared = Arc::new(Shared::default());
    let stats = RenderStats {
        epoch,
        ..RenderStats::default()
    };
    Ok((
        AudioProducer {
            audio: audio_tx,
            frame_bytes,
            shared: shared.clone(),
            history: history_rx,
            visual: visual_rx,
            spans: VecDeque::new(),
            stats,
            written: 0,
        },
        AudioRender {
            audio: audio_rx,
            shared,
            history: history_tx,
            visual: visual_tx,
            format,
            stats,
            next_marker: 0x05,
            preroll_remaining: 0,
        },
    ))
}

impl AudioProducer {
    pub fn free_frames(&self) -> usize {
        self.audio.slots() / self.frame_bytes
    }

    pub fn written_frames(&self) -> u64 {
        self.written
    }

    /// Publishes a whole number of frames atomically. Returns frames accepted.
    pub fn write(&mut self, bytes: &[u8]) -> usize {
        if self.shared.finished.load(Ordering::Relaxed) {
            return 0;
        }
        let frames = self.free_frames().min(bytes.len() / self.frame_bytes);
        if frames == 0 {
            return 0;
        }
        let count = frames * self.frame_bytes;
        if let Ok(chunk) = self.audio.write_chunk_uninit(count) {
            chunk.fill_from_iter(bytes.iter().take(count).copied());
            self.written = self.written.saturating_add(frames as u64);
            frames
        } else {
            0
        }
    }

    /// Enable or disable the best-effort visualization copy. Disabled by default.
    pub fn set_visualization_enabled(&mut self, enabled: bool) {
        self.visual.set_enabled(enabled);
    }

    /// Nonblocking read of one contiguous visual span. Writes complete
    /// interleaved frames only. Does not implicitly enable the tap.
    pub fn read_visual(&mut self, samples: &mut [f32]) -> Option<VisualWindow> {
        self.visual.read(samples)
    }

    pub fn finish(&self) {
        self.shared.finished.store(true, Ordering::Release);
    }

    /// Reconciles the number of media frames heard after excluding dropped-in
    /// silence and device delay, in transport units. It is monotonic as long as
    /// the backend's reported played cursor is monotonic.
    pub fn position(&mut self, delay_frames: u64) -> io::Result<(RenderStats, u64)> {
        if self.shared.lost_history.load(Ordering::Acquire) {
            return Err(io::Error::other("audio position consumer fell behind"));
        }
        while let Ok(span) = self.history.pop() {
            self.stats = span.after;
            if self.spans.len() == HISTORY_CAPACITY {
                return Err(io::Error::other(
                    "output delay exceeds audio history capacity",
                ));
            }
            self.spans.push_back(span);
        }
        let clock = self.stats.output_frames.saturating_sub(delay_frames);
        while self.spans.len() > 1
            && self
                .spans
                .get(1)
                .is_some_and(|s| s.before.output_frames <= clock)
        {
            self.spans.pop_front();
        }
        let heard = self.spans.front().map_or(self.stats.media_frames, |span| {
            span.before.media_frames.saturating_add(
                clock
                    .saturating_sub(span.before.output_frames)
                    .saturating_sub(span.preroll)
                    .min(
                        span.after
                            .media_frames
                            .saturating_sub(span.before.media_frames),
                    ),
            )
        });
        Ok((self.stats, heard))
    }
}

impl Drop for AudioProducer {
    fn drop(&mut self) {
        self.finish();
    }
}

impl AudioRender {
    pub fn stats(&self) -> RenderStats {
        self.stats
    }

    // Configure before giving the renderer to the backend. No buffer space is
    // reserved for the prefix; each callback writes only the frames it emits.
    pub(crate) fn prepend_silence(&mut self, frames: u64) {
        self.preroll_remaining = frames;
    }

    fn fill_transport(&mut self, dst: &mut [u8], prefix_bytes: usize, media_bytes: usize) {
        let pattern = match self.format.encoding {
            WireEncoding::NativeDsd {
                order: BitOrder::MsbFirst,
                ..
            } => 0x69,
            WireEncoding::NativeDsd {
                order: BitOrder::LsbFirst,
                ..
            } => 0x96,
            WireEncoding::Dop24PackedLe | WireEncoding::DopS32Le => 0x69,
            _ => 0,
        };
        dst[..prefix_bytes].fill(pattern);
        dst[prefix_bytes + media_bytes..].fill(pattern);
        let sample_bytes = match self.format.encoding {
            WireEncoding::Dop24PackedLe => 3,
            WireEncoding::DopS32Le => 4,
            _ => return,
        };
        let frame_bytes = self.format.frame_bytes();
        for frame in dst.chunks_exact_mut(frame_bytes) {
            for sample in frame.chunks_exact_mut(sample_bytes) {
                if let Some(marker) = sample.last_mut() {
                    *marker = self.next_marker;
                }
                if sample_bytes == 4 {
                    if let Some(pad) = sample.first_mut() {
                        *pad = 0;
                    }
                }
            }
            self.next_marker = !self.next_marker;
        }
    }
}

impl Render for AudioRender {
    fn format(&self) -> WireFormat {
        self.format
    }

    fn render(&mut self, dst: &mut [u8]) -> RenderReport {
        let frame_bytes = self.format.frame_bytes();
        let Some(room) = dst.len().checked_div(frame_bytes) else {
            return RenderReport::default();
        };
        // Acquire EOF before counting slots, so a producer's final publication
        // is visible even when the last write races this callback.
        let finalized = self.shared.finished.load(Ordering::Acquire);
        let available = self.audio.slots() / frame_bytes;
        if finalized && available == 0 && self.stats.media_frames == 0 {
            self.preroll_remaining = 0;
        }
        let preroll = self.preroll_remaining.min(room as u64) as usize;
        self.preroll_remaining -= preroll as u64;
        let prefix_bytes = preroll * frame_bytes;
        let media = (room - preroll).min(available);
        let count = media * frame_bytes;
        if count != 0 {
            if let Ok(chunk) = self.audio.read_chunk(count) {
                let (a, b) = chunk.as_slices();
                if let Some(out) = dst.get_mut(prefix_bytes..prefix_bytes + count) {
                    let (left, right) = out.split_at_mut(a.len());
                    left.copy_from_slice(a);
                    right.copy_from_slice(b);
                }
                chunk.commit_all();
            }
        }
        let eof = finalized && media == available && self.preroll_remaining == 0;
        let output = if eof { preroll + media } else { room };
        if let Some(out) = dst.get_mut(..output * frame_bytes) {
            self.fill_transport(out, prefix_bytes, count);
            self.visual.copy(out, self.stats.output_frames);
        }
        let before = self.stats;
        self.stats.media_frames = before.media_frames.saturating_add(media as u64);
        self.stats.output_frames = before.output_frames.saturating_add(output as u64);
        self.stats.underrun_frames = before
            .underrun_frames
            .saturating_add((output - preroll - media) as u64);
        self.stats.complete = eof;
        if before != self.stats
            && self
                .history
                .push(RenderSpan {
                    before,
                    after: self.stats,
                    preroll: preroll as u64,
                })
                .is_err()
        {
            self.shared.lost_history.store(true, Ordering::Release);
        }
        RenderReport {
            media_frames: media,
            output_frames: output,
            eof,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(encoding: WireEncoding) -> WireFormat {
        WireFormat {
            rate: 176_400,
            channels: 2,
            channel_mask: 3,
            encoding,
        }
    }

    #[test]
    fn whole_frames_wrap_and_leave_partial_output_tail_untouched() {
        let (mut w, mut r) = timeline(fmt(WireEncoding::S16Le), 3, 1).unwrap();
        assert_eq!(w.write(&[1; 14]), 3);
        let mut out = [9; 9];
        assert_eq!(r.render(&mut out).media_frames, 2);
        assert_eq!(out, [1, 1, 1, 1, 1, 1, 1, 1, 9]);
        assert_eq!(w.write(&[2; 8]), 2);
        w.finish();
        let mut last = [9; 16];
        assert_eq!(
            r.render(&mut last),
            RenderReport {
                media_frames: 3,
                output_frames: 3,
                eof: true
            }
        );
        assert_eq!(last, [1, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 9, 9, 9, 9]);
    }

    #[test]
    fn dop_markers_remain_continuous_through_odd_underrun() {
        let (mut w, mut r) = timeline(fmt(WireEncoding::DopS32Le), 3, 3).unwrap();
        w.write(&[0, 1, 2, 0, 0, 3, 4, 0]);
        let mut before = [0; 16];
        r.render(&mut before);
        assert_eq!(
            before,
            [0, 1, 2, 5, 0, 3, 4, 5, 0, 0x69, 0x69, 0xfa, 0, 0x69, 0x69, 0xfa]
        );
        w.write(&[0, 9, 8, 0xfa, 0, 7, 6, 0xfa]);
        w.finish();
        let mut after = [0; 8];
        r.render(&mut after);
        assert_eq!(after, [0, 9, 8, 5, 0, 7, 6, 5]);
        assert_eq!(r.stats().underrun_frames, 1);
        assert_eq!(w.position(2).unwrap().1, 1);
        assert_eq!(w.position(1).unwrap().1, 1);
        assert_eq!(w.position(0).unwrap().1, 2);
    }

    #[test]
    fn deliberate_prefix_does_not_count_as_media_or_underrun_with_device_delay() {
        let (mut producer, mut render) = timeline(fmt(WireEncoding::S16Le), 2, 1).unwrap();
        render.prepend_silence(3);
        assert_eq!(producer.write(&[7; 8]), 2);
        producer.finish();

        let mut first = [9; 8];
        let report = render.render(&mut first);
        assert_eq!(
            report,
            RenderReport {
                media_frames: 0,
                output_frames: 2,
                eof: false
            }
        );
        assert_eq!(first, [0; 8]);
        assert_eq!(producer.position(0).unwrap().1, 0);

        let mut second = [9; 16];
        let report = render.render(&mut second);
        assert_eq!(
            report,
            RenderReport {
                media_frames: 2,
                output_frames: 3,
                eof: true
            }
        );
        assert_eq!(&second[..4], &[0; 4]);
        assert_eq!(&second[4..12], &[7; 8]);
        assert_eq!(&second[12..], &[9; 4]);
        assert_eq!(producer.position(3).unwrap().1, 0);
        assert_eq!(producer.position(2).unwrap().1, 0);
        assert_eq!(producer.position(1).unwrap().1, 1);
        assert_eq!(producer.position(0).unwrap().1, 2);
        assert_eq!(render.stats().underrun_frames, 0);
    }

    #[test]
    fn dsd_prefix_uses_idle_octets_and_keeps_dop_marker_phase() {
        use ddb_plugin_api::DsdWord;
        for (order, idle) in [(BitOrder::MsbFirst, 0x69), (BitOrder::LsbFirst, 0x96)] {
            let (mut producer, mut render) = timeline(
                fmt(WireEncoding::NativeDsd {
                    word: DsdWord::U32Be,
                    order,
                }),
                1,
                1,
            )
            .unwrap();
            render.prepend_silence(1);
            producer.write(&[0x23; 8]);
            producer.finish();
            let mut bytes = [9; 16];
            assert_eq!(render.render(&mut bytes).media_frames, 1);
            assert_eq!(&bytes[..8], &[idle; 8]);
            assert_eq!(&bytes[8..], &[0x23; 8]);
        }

        let (mut producer, mut render) = timeline(fmt(WireEncoding::DopS32Le), 2, 1).unwrap();
        render.prepend_silence(3);
        producer.write(&[0, 0x21, 0x32, 0, 0, 0x43, 0x54, 0]);
        let mut before = [0; 16];
        assert_eq!(render.render(&mut before).media_frames, 0);
        assert_eq!(
            before,
            [0, 0x69, 0x69, 0x05, 0, 0x69, 0x69, 0x05, 0, 0x69, 0x69, 0xfa, 0, 0x69, 0x69, 0xfa,]
        );
        let mut after = [0; 24];
        assert_eq!(render.render(&mut after).media_frames, 1);
        assert_eq!(
            after,
            [
                0, 0x69, 0x69, 0x05, 0, 0x69, 0x69, 0x05, 0, 0x21, 0x32, 0xfa, 0, 0x43, 0x54, 0xfa,
                0, 0x69, 0x69, 0x05, 0, 0x69, 0x69, 0x05,
            ]
        );
        producer.write(&[0; 8]);
        producer.finish();
        let mut last = [9; 8];
        assert!(render.render(&mut last).eof);
        assert_eq!(last, [0, 0, 0, 0xfa, 0, 0, 0, 0xfa]);
        assert_eq!(render.stats().underrun_frames, 1);
    }

    #[test]
    fn empty_decoder_does_not_emit_a_prefix() {
        let (producer, mut render) = timeline(fmt(WireEncoding::S16Le), 2, 1).unwrap();
        render.prepend_silence(5);
        producer.finish();
        let mut out = [7; 16];
        assert_eq!(
            render.render(&mut out),
            RenderReport {
                media_frames: 0,
                output_frames: 0,
                eof: true
            }
        );
        assert_eq!(out, [7; 16]);
    }

    #[test]
    fn visual_overflow_drops_no_audio_and_reports_discontinuous_output_clock() {
        let format = WireFormat {
            rate: 8_000,
            ..fmt(WireEncoding::S16Le)
        };
        let (mut producer, mut render) = timeline(format, 2_000, 13).unwrap();
        let mut byte_out = [0; 6_400];
        let mut view = [9.0; 41];
        assert_eq!(producer.write(&[42; 6_400]), 1_600);
        assert_eq!(render.render(&mut byte_out).media_frames, 1_600);
        assert_eq!(byte_out, [42; 6_400]);
        assert!(producer.read_visual(&mut view).is_none());

        producer.set_visualization_enabled(true);
        assert_eq!(producer.write(&[32; 6_400]), 1_600);
        assert_eq!(render.render(&mut byte_out).media_frames, 1_600);
        assert_eq!(byte_out, [32; 6_400]);
        let mut read = 0_u64;
        while let Some(window) = producer.read_visual(&mut view) {
            assert_eq!(window.epoch, 13);
            assert_eq!(window.first_output_frame, 1_600 + read);
            assert!(view[..window.frames * 2]
                .iter()
                .all(|&f| f == 8_224.0 / 32_768.0));
            read += window.frames as u64;
        }
        assert_eq!(read, 1_000); // The slow consumer missed the last 600 frames.
        assert_eq!(render.stats().underrun_frames, 0);
        assert_eq!(producer.write(&[0, 32, 0, 128]), 1);
        assert_eq!(render.render(&mut byte_out[..4]).media_frames, 1);
        assert_eq!(
            producer.read_visual(&mut view).unwrap().first_output_frame,
            3_200
        );
        assert_eq!(&view[..2], &[0.25, -1.0]);
        assert_eq!(producer.position(0).unwrap().1, 3_201);
    }

    #[test]
    fn visual_clock_contains_submitted_preroll_and_underrun_only_inside_output() {
        let format = fmt(WireEncoding::S16Le);
        let (mut producer, mut render) = timeline(format, 1, 2).unwrap();
        producer.set_visualization_enabled(true);
        render.prepend_silence(1);
        assert_eq!(producer.write(&[0, 32, 0, 128]), 1);
        let mut out = [7; 13];
        assert_eq!(render.render(&mut out).media_frames, 1);
        let mut view = [9.0; 8];
        let window = producer.read_visual(&mut view).unwrap();
        assert_eq!((window.first_output_frame, window.frames), (0, 3));
        assert_eq!(view, [0.0, 0.0, 0.25, -1.0, 0.0, 0.0, 9.0, 9.0]);
        assert_eq!(out[12], 7);
        assert_eq!(producer.position(0).unwrap().1, 1);
        assert_eq!(render.stats().underrun_frames, 1);
    }

    #[test]
    fn replacing_epoch_never_reuses_buffers() {
        let format = fmt(WireEncoding::S16Le);
        let (mut old, mut stale) = timeline(format, 1, 6).unwrap();
        old.write(&[9; 4]);
        let (mut new, mut fresh) = timeline(format, 1, 7).unwrap();
        new.write(&[2; 4]);
        let mut out = [0; 4];
        stale.render(&mut out);
        assert_eq!(out, [9; 4]);
        fresh.render(&mut out);
        assert_eq!(out, [2; 4]);
        assert_eq!(fresh.stats().epoch, 7);
    }
}
