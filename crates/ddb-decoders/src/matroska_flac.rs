//! Exact packet positions for FLAC carried in a coarse Matroska timebase.

use super::{audio_error, err, flac, probe, Pcm, PcmBlock, Source};
use std::{
    io::{self, ErrorKind, Read, Seek, SeekFrom},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};
use symphonia::core::{
    errors::Error,
    formats::{SeekMode, SeekTo},
    io::MediaSource,
};

const MATROSKA_SEEK_READ_BYTES: usize = 8 * 1024 * 1024;

pub(super) fn capped_source(media: Source) -> (Box<dyn MediaSource>, Arc<AtomicUsize>) {
    let seek_bytes = Arc::new(AtomicUsize::new(usize::MAX));
    (
        Box::new(CappedSource {
            media,
            seek_bytes: seek_bytes.clone(),
        }),
        seek_bytes,
    )
}

struct CappedSource {
    media: Source,
    seek_bytes: Arc<AtomicUsize>,
}
impl Read for CappedSource {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let available = self.seek_bytes.load(Ordering::Relaxed);
        if available == usize::MAX || b.is_empty() {
            return self.media.read(b);
        }
        if available == 0 {
            return Err(err(
                ErrorKind::Unsupported,
                "Matroska FLAC seek read budget",
            ));
        }
        let max = available.min(b.len());
        let read = self.media.read(&mut b[..max])?;
        self.seek_bytes.fetch_sub(read, Ordering::Relaxed);
        Ok(read)
    }
}
impl Seek for CappedSource {
    fn seek(&mut self, offset: SeekFrom) -> io::Result<u64> {
        self.media.seek(offset)
    }
}
impl MediaSource for CappedSource {
    fn is_seekable(&self) -> bool {
        self.media.is_seekable()
    }
    fn byte_len(&self) -> Option<u64> {
        self.media.byte_len()
    }
}

struct SeekReadLimit(Arc<AtomicUsize>);
impl SeekReadLimit {
    fn new(budget: Arc<AtomicUsize>) -> Self {
        budget.store(MATROSKA_SEEK_READ_BYTES, Ordering::Relaxed);
        Self(budget)
    }
}
impl Drop for SeekReadLimit {
    fn drop(&mut self) {
        self.0.store(usize::MAX, Ordering::Relaxed);
    }
}

pub(super) struct MatroskaFlac {
    geometry: flac::PacketGeometry,
    seek_bytes: Arc<AtomicUsize>,
    first: Option<(u64, u64)>,
    block: Option<u64>,
    next: Option<u64>,
    positioned: bool,
}

impl MatroskaFlac {
    pub(super) fn new(info: &[u8], seek_bytes: Arc<AtomicUsize>) -> io::Result<Self> {
        Ok(Self {
            geometry: flac::PacketGeometry::from_streaminfo(info)?,
            seek_bytes,
            first: None,
            block: None,
            next: None,
            positioned: true,
        })
    }

    pub(super) fn positioned(&self) -> bool {
        self.positioned
    }

    pub(super) fn packet(
        &mut self,
        bytes: &[u8],
        timestamp: u64,
        decoded_frames: usize,
    ) -> io::Result<()> {
        let (sample, count) = self.geometry.frame(bytes)?;
        let (origin, _) = *self.first.get_or_insert((sample, timestamp));
        let start = sample.checked_sub(origin).ok_or_else(|| {
            err(
                ErrorKind::InvalidData,
                "FLAC packet precedes its Matroska track origin",
            )
        })?;
        if count != decoded_frames || self.next.is_some_and(|next| next != start) {
            return Err(err(
                ErrorKind::InvalidData,
                "noncontiguous Matroska FLAC frames",
            ));
        }
        self.block = Some(start);
        self.next = Some(start.checked_add(count as u64).ok_or_else(|| {
            err(
                ErrorKind::InvalidData,
                "Matroska FLAC frame position overflow",
            )
        })?);
        Ok(())
    }

    fn discard_budget(&self, rate: u32) -> u64 {
        // At most two seconds of PCM, larger only to cover at most four
        // exceptionally large FLAC blocks. Always keep a hard ceiling.
        (u64::from(rate) * 2)
            .max(self.geometry.largest_block() * 4)
            .min(384_000)
    }
}

impl Pcm {
    fn prepare_matroska_anchor(&mut self, timestamp: Option<u64>) -> io::Result<bool> {
        // Reopening clears any packets that the demuxer queued before
        // seeking. Seeking the same demuxer twice can keep those packets.
        let reader = self
            .reader
            .take()
            .ok_or_else(|| err(ErrorKind::InvalidData, "missing Matroska audio reader"))?;
        let mut stream = reader.into_inner();
        stream.seek(SeekFrom::Start(0))?;
        self.reader = Some(probe(stream)?);
        self.codec.reset();
        self.block = PcmBlock::Empty;
        self.offset = 0;
        let timeline = self.mkv_flac.as_mut().unwrap();
        timeline.block = None;
        timeline.next = None;
        if let Some(ts) = timestamp {
            let track_id = self.track_id;
            match self
                .reader()?
                .seek(SeekMode::Accurate, SeekTo::TimeStamp { ts, track_id })
            {
                Ok(_) => {}
                Err(Error::SeekError(_)) => return Ok(false),
                Err(e) => return Err(audio_error(e)),
            }
        }
        self.decode_packet()
    }

    pub(super) fn seek_matroska_flac(&mut self, absolute: u64) -> io::Result<()> {
        let timeline = self.mkv_flac.as_ref().unwrap();
        let ch = usize::from(self.format.channels);
        let (budget, block) = (
            timeline.discard_budget(self.format.rate),
            timeline.geometry.largest_block(),
        );
        if timeline.positioned {
            if self.pos == absolute {
                return Ok(());
            }
            if let Some(start) = timeline.block {
                let frames = (self.block.len() / ch) as u64;
                if absolute >= start && absolute - start < frames {
                    self.offset = (absolute - start) as usize * ch;
                    self.pos = absolute;
                    return Ok(());
                }
            }
        }
        if self.total == Some(absolute) {
            self.pos = absolute;
            self.block = PcmBlock::Empty;
            self.offset = 0;
            self.mkv_flac.as_mut().unwrap().positioned = true;
            return Ok(());
        }
        let (_, first_ts) = timeline.first.unwrap();
        let _read_limit = SeekReadLimit::new(timeline.seek_bytes.clone());
        let forward_in_place = timeline.positioned
            && absolute
                .checked_sub(self.pos)
                .is_some_and(|n| n <= block * 2)
            && self.block.len() != 0;
        let old = self.pos;
        self.mkv_flac.as_mut().unwrap().positioned = false;
        let result = (|| {
            if forward_in_place {
                return self.discard_until(absolute);
            }

            let mut anchor = None;
            // Matroska's coarse timestamps can select the following
            // packet. Ask it for an earlier hint, then use only the FLAC
            // header's exact sample coordinate, never the reported PTS.
            if let Some(tb) = self.time_base.filter(|tb| tb.numer != 0 && tb.denom != 0) {
                let sample = absolute.saturating_sub(block * 2);
                let ticks = u128::from(sample) * u128::from(tb.denom)
                    / (u128::from(self.format.rate) * u128::from(tb.numer));
                let timestamp = u64::try_from(ticks)
                    .ok()
                    .and_then(|n| first_ts.checked_add(n));
                if let Some(ts) = timestamp.filter(|&ts| ts > first_ts) {
                    if self.prepare_matroska_anchor(Some(ts))? {
                        anchor = self.mkv_flac.as_ref().unwrap().block.filter(|&p| {
                            absolute
                                .checked_sub(p)
                                .is_some_and(|distance| distance <= budget)
                        });
                    }
                }
            }
            if anchor.is_none() && absolute <= budget && self.prepare_matroska_anchor(None)? {
                anchor = self.mkv_flac.as_ref().unwrap().block.filter(|&p| p == 0);
            }
            self.pos = anchor.ok_or_else(|| {
                err(
                    ErrorKind::Unsupported,
                    "no exact Matroska FLAC seek anchor within budget",
                )
            })?;
            self.discard_until(absolute)
        })();

        self.mkv_flac.as_mut().unwrap().positioned = result.is_ok();
        if result.is_err() {
            self.pos = old;
        }
        result
    }
}
