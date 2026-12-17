use crate::{TagMap, TrackKey};
use std::{
    io::{self, Read, Seek},
    path::Path,
};

/// A source owns its resources. Live sources implement seek by returning Unsupported.
pub trait Media: Read + Seek + Send + Sync {
    fn is_seekable(&self) -> bool;
    fn byte_len(&self) -> Option<u64>;
    /// Filesystem identity for a regular local source. Virtual or archive
    /// members, live streams and in-memory media must leave this unset.
    fn local_path(&self) -> Option<&Path> {
        None
    }
    /// Optional related WavPack correction in the input's validated VFS
    /// scope. Never look up arbitrary paths or cross archive/origin bounds.
    fn wavpack_correction(&self) -> io::Result<Option<Box<dyn Media>>> {
        Ok(None)
    }
}

pub trait VfsProvider: Send + Sync {
    fn supports(&self, uri: &str) -> bool;
    fn open(&self, uri: &str) -> io::Result<Box<dyn Media>>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Encoding {
    /// Signed samples aligned to the high bits of the i32, with unused low bits zero.
    S32 {
        valid_bits: u8,
    },
    F32,
    /// Each byte contains eight samples, oldest in the high bit.
    DsdMsb,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Format {
    /// PCM frames per second or native DSD bits per second, per channel.
    pub rate: u32,
    pub channels: u16,
    /// Speaker mask; zero denotes an unspecified layout.
    pub channel_mask: u32,
    pub encoding: Encoding,
}

impl Format {
    pub fn validate(self) -> io::Result<()> {
        if self.rate == 0 || self.channels == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "zero rate or channel count",
            ));
        }
        if matches!(
            self.encoding,
            Encoding::S32 {
                valid_bits: 0 | 33..=u8::MAX
            }
        ) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid PCM precision",
            ));
        }
        Ok(())
    }
}

/// Source identity established by a validated decoder, never by a name or tag.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum SourceCodec {
    Tta,
    Flac,
    Vorbis,
    Mp3,
    Opus,
    Aac,
    Alac,
    WavPackLossless,
    WavPackHybridLossy,
    WavPackHybridLossless,
    Ape,
    Musepack,
    Wav,
    Aiff,
    Au,
    Caf,
    Wave64,
    Wma,
    WmaLossless,
    Dts,
    Ac3,
    Eac3,
    Tak,
    Shorten,
    Speex,
    Amr,
    Atrac,
    RealAudio,
    Midi,
    Tracker,
    GameMusic,
    Dsd,
}

impl SourceCodec {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Tta => "TTA",
            Self::Flac => "FLAC",
            Self::Vorbis => "Vorbis",
            Self::Mp3 => "MP3",
            Self::Opus => "Opus",
            Self::Aac => "AAC",
            Self::Alac => "ALAC",
            Self::WavPackLossless => "WavPack Lossless",
            Self::WavPackHybridLossy => "WavPack Hybrid Lossy",
            Self::WavPackHybridLossless => "WavPack Hybrid Lossless",
            Self::Ape => "APE",
            Self::Musepack => "Musepack",
            Self::Wav => "WAV",
            Self::Aiff => "AIFF",
            Self::Au => "AU",
            Self::Caf => "CAF",
            Self::Wave64 => "Wave64",
            Self::Wma => "WMA",
            Self::WmaLossless => "WMA Lossless",
            Self::Dts => "DTS",
            Self::Ac3 => "AC-3",
            Self::Eac3 => "E-AC-3",
            Self::Tak => "TAK",
            Self::Shorten => "Shorten",
            Self::Speex => "Speex",
            Self::Amr => "AMR",
            Self::Atrac => "ATRAC",
            Self::RealAudio => "RealAudio",
            Self::Midi => "MIDI",
            Self::Tracker => "Tracker",
            Self::GameMusic => "Game Music",
            Self::Dsd => "DSD",
        }
    }
}

/// Channel-interleaved PCM samples or channel-interleaved groups of DSD bytes.
pub enum AudioMut<'a> {
    S32(&'a mut [i32]),
    F32(&'a mut [f32]),
    Dsd(&'a mut [u8]),
}

pub trait Decoder: Send {
    fn format(&self) -> Format;
    /// A positively identified source codec, if reported by this decoder.
    fn source_codec(&self) -> Option<SourceCodec> {
        None
    }
    /// Source frames per channel: one PCM sample or one DSD bit per channel.
    fn total_frames(&self) -> Option<u64>;
    fn position(&self) -> u64;
    /// On success the next sample is precisely at the requested absolute position.
    fn seek(&mut self, absolute: u64) -> io::Result<()>;
    /// Returns valid source frames per channel. Short reads are allowed. Zero is EOF.
    /// For DSD, pad a final partial byte without counting its padding as source frames.
    fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize>;
}

pub trait DecoderFactory: Send + Sync {
    /// Score 0 means unsupported. Hints must not override container validation.
    fn probe(&self, prefix: &[u8], hint: Option<&str>) -> u8;
    fn open(&self, source: Box<dyn Media>, stream: Option<u32>) -> io::Result<Box<dyn Decoder>>;
}

pub trait MetadataProvider: Send + Sync {
    fn read_tags(&self, key: &TrackKey, source: Box<dyn Media>) -> io::Result<TagMap>;
}
