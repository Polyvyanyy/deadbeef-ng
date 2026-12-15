use ddb_plugin_api::{WireEncoding, WireFormat};
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

const HEADER_BYTES: usize = 20;
const MAX_PACKET_FRAMES: usize = 1024;
const MAX_VISUAL_BYTES: usize = 2 * 1024 * 1024;

/// Metadata for interleaved PCM copied from the submitted transport stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VisualWindow {
    pub epoch: u64,
    pub format: WireFormat,
    /// Clock since this epoch started. Includes submitted pre-roll and
    /// underrun silence, not backend latency or a measured DAC clock.
    /// A discontinuity means visual frames were dropped, not that audio was.
    pub first_output_frame: u64,
    pub frames: usize,
}

/// State of the opt-in PCM visualization tap. Neither raw DSD nor DoP is PCM.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VisualRead {
    Disabled,
    NoStream,
    Unsupported { epoch: u64, format: WireFormat },
    Pending { epoch: u64, format: WireFormat },
    Pcm(VisualWindow),
}

struct Packet {
    first_frame: u64,
    frames: usize,
}

pub(crate) struct VisualReader {
    queue: Consumer<u8>,
    generation: Arc<AtomicU64>,
    pending: Option<Packet>,
    epoch: u64,
    format: WireFormat,
}

pub(crate) struct VisualWriter {
    queue: Producer<u8>,
    generation: Arc<AtomicU64>,
    frame_bytes: usize,
}

pub(crate) fn tap(format: WireFormat, epoch: u64) -> (VisualReader, VisualWriter) {
    let frame_bytes = format.frame_bytes();
    let capacity = if format.is_passthrough() {
        0
    } else {
        // About 125 ms plus packet metadata, bounded independently of audio.
        let frames = (format.rate as usize / 8)
            .max(1)
            .min((MAX_VISUAL_BYTES - HEADER_BYTES) / frame_bytes);
        (frames * frame_bytes + frames.div_ceil(MAX_PACKET_FRAMES) * HEADER_BYTES)
            .min(MAX_VISUAL_BYTES)
    };
    let (tx, rx) = RingBuffer::new(capacity);
    let generation = Arc::new(AtomicU64::new(0));
    (
        VisualReader {
            queue: rx,
            generation: generation.clone(),
            pending: None,
            epoch,
            format,
        },
        VisualWriter {
            queue: tx,
            generation,
            frame_bytes,
        },
    )
}

impl VisualWriter {
    pub(crate) fn copy(&mut self, pcm: &[u8], first_frame: u64) {
        let generation = self.generation.load(Ordering::Relaxed);
        if generation & 1 == 0 || pcm.is_empty() {
            return;
        }
        let width = self.frame_bytes;
        let mut copied = 0;
        // Every header and its complete frames are published in one commit.
        // Full tap queues drop only the remaining visual portion.
        while copied < pcm.len() {
            let frames = (self.queue.slots().saturating_sub(HEADER_BYTES) / width)
                .min((pcm.len() - copied) / width)
                .min(MAX_PACKET_FRAMES);
            if frames == 0 {
                break;
            }
            let bytes = frames * width;
            let start = first_frame.saturating_add((copied / width) as u64);
            let Ok(chunk) = self.queue.write_chunk_uninit(HEADER_BYTES + bytes) else {
                break;
            };
            chunk.fill_from_iter(
                generation
                    .to_le_bytes()
                    .into_iter()
                    .chain(start.to_le_bytes())
                    .chain((frames as u32).to_le_bytes())
                    .chain(pcm[copied..copied + bytes].iter().copied()),
            );
            copied += bytes;
        }
    }
}

impl VisualReader {
    pub(crate) fn set_enabled(&mut self, enabled: bool) {
        let enabled = enabled && !self.format.is_passthrough();
        let generation = self.generation.load(Ordering::Relaxed);
        if enabled != (generation & 1 != 0) {
            if !enabled {
                self.generation
                    .store(generation.wrapping_add(1), Ordering::Relaxed);
            }
            self.pending = None;
            // A callback that already loaded an older generation can publish
            // after this drain. The packet tag keeps it out of the new view.
            let slots = self.queue.slots();
            if let Ok(chunk) = self.queue.read_chunk(slots) {
                chunk.commit_all();
            }
            if enabled {
                self.generation
                    .store(generation.wrapping_add(1), Ordering::Relaxed);
            }
        }
    }

    pub(crate) fn read(&mut self, dst: &mut [f32]) -> Option<VisualWindow> {
        let generation = self.generation.load(Ordering::Relaxed);
        let channels = usize::from(self.format.channels);
        let room = dst.len() / channels;
        if generation & 1 == 0 || room == 0 {
            return None;
        }
        let width = self.format.frame_bytes();
        while self.pending.is_none() {
            let header = self.queue.read_chunk(HEADER_BYTES).ok()?;
            let (a, b) = header.as_slices();
            let mut bytes = [0; HEADER_BYTES];
            bytes[..a.len()].copy_from_slice(a);
            bytes[a.len()..].copy_from_slice(b);
            header.commit_all();
            let token = u64::from_le_bytes(bytes[0..8].try_into().ok()?);
            let first_frame = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
            let frames = u32::from_le_bytes(bytes[16..20].try_into().ok()?) as usize;
            if token == generation {
                self.pending = Some(Packet {
                    first_frame,
                    frames,
                });
            } else {
                self.queue.read_chunk(frames * width).ok()?.commit_all();
            }
        }
        let packet = self.pending.as_mut()?;
        let take = packet.frames.min(room);
        let chunk = self.queue.read_chunk(take * width).ok()?;
        let (a, b) = chunk.as_slices();
        let mut bytes = a.iter().chain(b).copied();
        let sample_width = width / channels;
        for sample in &mut dst[..take * channels] {
            let mut raw = [0; 4];
            for byte in &mut raw[..sample_width] {
                *byte = bytes.next()?;
            }
            *sample = pcm_sample(self.format.encoding, raw);
        }
        chunk.commit_all();
        let first_output_frame = packet.first_frame;
        packet.first_frame = packet.first_frame.saturating_add(take as u64);
        packet.frames -= take;
        if packet.frames == 0 {
            self.pending = None;
        }
        Some(VisualWindow {
            epoch: self.epoch,
            format: self.format,
            first_output_frame,
            frames: take,
        })
    }
}

// The sign bit for both 24-bit encodings is bit 23, not bit 31 of the
// four-byte container. The copy never feeds back into gain, dither or playback.
fn pcm_sample(encoding: WireEncoding, raw: [u8; 4]) -> f32 {
    match encoding {
        WireEncoding::S16Le => f32::from(i16::from_le_bytes([raw[0], raw[1]])) / 32_768.0,
        WireEncoding::S24Le | WireEncoding::S24PackedLe => {
            i32::from_le_bytes([0, raw[0], raw[1], raw[2]]) as f32 / 2_147_483_648.0
        }
        WireEncoding::S32Le => i32::from_le_bytes(raw) as f32 / 2_147_483_648.0,
        WireEncoding::F32Le => f32::from_le_bytes(raw),
        _ => unreachable!("raw DSD and DoP are never copied"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_signed_widths_and_interleaved_partial_reads() {
        for (encoding, bytes) in [
            (WireEncoding::S16Le, vec![0, 128, 0, 32]),
            (WireEncoding::S24PackedLe, vec![0, 0, 128, 0, 0, 32]),
            (WireEncoding::S24Le, vec![0, 0, 128, 0, 0, 0, 32, 255]),
            (WireEncoding::S32Le, vec![0, 0, 0, 128, 0, 0, 0, 32]),
            (
                WireEncoding::F32Le,
                [(-1.0_f32).to_le_bytes(), 0.25_f32.to_le_bytes()].concat(),
            ),
        ] {
            let format = WireFormat {
                rate: 96_000,
                channels: 2,
                channel_mask: 3,
                encoding,
            };
            let (mut reader, mut writer) = tap(format, 8);
            reader.set_enabled(true);
            writer.copy(&bytes.repeat(2), 73);
            let mut dst = [9.0; 3];
            for first_output_frame in 73..75 {
                assert_eq!(
                    reader.read(&mut dst),
                    Some(VisualWindow {
                        epoch: 8,
                        format,
                        frames: 1,
                        first_output_frame
                    }),
                );
                assert_eq!(dst, [-1.0, 0.25, 9.0]);
            }
            assert!(reader.read(&mut dst).is_none());
        }
    }

    #[test]
    fn stale_publication_after_enable_is_not_read_in_new_generation() {
        let format = WireFormat {
            rate: 8_000,
            channels: 1,
            channel_mask: 0,
            encoding: WireEncoding::S16Le,
        };
        let (mut reader, mut writer) = tap(format, 7);
        reader.set_enabled(true);
        let previous = writer.generation.load(Ordering::Relaxed);
        writer.copy(&[1, 2, 3, 4], 0);
        assert_eq!(reader.read(&mut [0.0]).unwrap().frames, 1);
        reader.set_enabled(false);
        reader.set_enabled(true);
        // Simulate an in-flight callback publishing a previous generation
        // right after the control side drained the queue.
        let old: Vec<_> = previous
            .to_le_bytes()
            .into_iter()
            .chain(1_u64.to_le_bytes())
            .chain(1_u32.to_le_bytes())
            .chain([9, 9])
            .collect();
        writer
            .queue
            .write_chunk_uninit(old.len())
            .unwrap()
            .fill_from_iter(old);
        writer.copy(&[0, 32], 2);
        let mut dst = [9.0; 1];
        assert_eq!(reader.read(&mut dst).unwrap().first_output_frame, 2);
        assert_eq!(dst, [0.25]);
        assert!(reader.read(&mut dst).is_none());
    }
}
