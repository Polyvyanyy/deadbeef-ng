//! Decoder-side A–B and retag controls. Render receives only ordinary PCM
//! bytes through the pre-existing FIFO; it never sees these objects.
use ddb_plugin_api::{AudioMut, Decoder, Encoding, EntryId, Format, TrackRange};
use std::io;

const CACHE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmBoundaryKind {
    RepeatAb { start: u64, end: u64 },
    Crossfade { next: EntryId },
}

enum PcmCache {
    Float(Vec<f32>),
    Integer(Vec<i32>),
}

/// Worker-owned PCM cache. Installing it on the producer takes no I/O.
pub struct PreparedPcmRepeat {
    pub(super) format: Format,
    pub(super) repeat: RepeatPcm,
}

impl PreparedPcmRepeat {
    pub fn prepare(decoder: &mut dyn Decoder, start: u64, end: u64) -> io::Result<Option<Self>> {
        let format = decoder.format();
        Ok(RepeatPcm::prepare(decoder, format, start, end)?.map(|repeat| Self { format, repeat }))
    }
}

pub(super) struct RepeatPcm {
    pub start: u64,
    pub end: u64,
    pub first_wrap: Option<u64>,
    pub exit: Option<u64>,
    pub cancelled: bool,
    channels: usize,
    cache: PcmCache,
}

impl RepeatPcm {
    pub fn prepare(
        decoder: &mut dyn Decoder,
        format: Format,
        start: u64,
        end: u64,
    ) -> io::Result<Option<Self>> {
        let channels = usize::from(format.channels);
        let Some(count) = end
            .checked_sub(start)
            .and_then(|frames| usize::try_from(frames).ok())
            .and_then(|frames| frames.checked_mul(channels))
            .filter(|&n| n != 0 && n <= CACHE_BYTES / 4)
        else {
            return Ok(None);
        };
        if decoder.format() != format || format.encoding == Encoding::DsdMsb {
            return Ok(None);
        }
        decoder.seek(start)?;
        if decoder.position() != start {
            return Ok(None);
        }
        let mut cache = match format.encoding {
            Encoding::S32 { .. } => PcmCache::Integer(vec![0; count]),
            Encoding::F32 => PcmCache::Float(vec![0.0; count]),
            Encoding::DsdMsb => return Ok(None),
        };
        let mut at = 0;
        while at < count {
            let len = (count - at).min(4096 * channels);
            let read = match &mut cache {
                PcmCache::Float(buffer) => {
                    decoder.read(AudioMut::F32(&mut buffer[at..at + len]))?
                }
                PcmCache::Integer(buffer) => {
                    decoder.read(AudioMut::S32(&mut buffer[at..at + len]))?
                }
            };
            if read == 0 || read > len / channels {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "cannot predecode the exact A–B region",
                ));
            }
            at += read * channels;
            if decoder.position() != start + (at / channels) as u64 || decoder.format() != format {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "A–B decoder changed format or cursor",
                ));
            }
        }
        Ok(Some(Self {
            start,
            end,
            first_wrap: None,
            exit: None,
            cancelled: false,
            channels,
            cache,
        }))
    }

    pub fn fill(&self, at: u64, integer: &mut [i32], float: &mut [f32], frames: usize) -> usize {
        let offset = (at - self.start) as usize * self.channels;
        let end = offset + frames * self.channels;
        match &self.cache {
            PcmCache::Integer(data) => integer[..end - offset].copy_from_slice(&data[offset..end]),
            PcmCache::Float(data) => float[..end - offset].copy_from_slice(&data[offset..end]),
        }
        frames
    }

    pub fn audible(&self, heard: u64) -> Option<(u64, u64)> {
        let first = self.first_wrap?;
        let duration = self.end - self.start;
        if let Some(exit) = self.exit.filter(|exit| heard >= *exit) {
            let count = (exit - first).div_ceil(duration);
            return Some((self.end.saturating_add(heard - exit), count));
        }
        let offset = heard.checked_sub(first)?;
        Some((self.start + offset % duration, 1 + offset / duration))
    }
}

pub(super) struct CrossfadeClock {
    pub previous_entry: EntryId,
    pub previous_range: TrackRange,
    pub previous_base: u64,
    pub previous_media: u64,
    pub at: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_ab_markers_exclude_b_and_exit_without_a_duplicate_wrap() {
        let mut loop_pcm = RepeatPcm {
            start: 12,
            end: 15,
            first_wrap: Some(8),
            exit: None,
            cancelled: false,
            channels: 1,
            cache: PcmCache::Integer(vec![2, 3, 4]),
        };
        assert_eq!(loop_pcm.audible(7), None);
        assert_eq!(loop_pcm.audible(8), Some((12, 1)));
        assert_eq!(loop_pcm.audible(10), Some((14, 1)));
        assert_eq!(loop_pcm.audible(11), Some((12, 2)));
        loop_pcm.exit = Some(14);
        assert_eq!(loop_pcm.audible(13), Some((14, 2)));
        assert_eq!(loop_pcm.audible(14), Some((15, 2)));
    }
}
