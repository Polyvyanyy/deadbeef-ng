//! Packet-based PCM decoders.
#![forbid(unsafe_code)]

mod aiff;
mod chapters;
mod exact_aac;
pub use chapters::{read_chapters, resolve_chapter_ranges, Chapter, ChapterRange};
pub use exact_aac::{prepare_exact_aac_range, ExactAacRange};
mod flac;
mod header_probe;
pub use header_probe::{inspect_pcm_headers, PcmHeaderInfo};
pub use flac::{
    inspect_native_flac_source, native_flac as is_native_flac, verify_flac_md5, FlacMd5,
    FlacSourceInfo,
};
mod lossless;
mod matroska_chapters;
mod matroska_flac;
mod matroska_pcm;
mod midi;
pub use midi::{midi_soundfont_path, set_midi_soundfont};
mod mp4_trim;
mod musepack;
mod musepack_sv7;
#[cfg(all(feature = "native-codecs", target_os = "linux"))]
mod native_opus;
mod ogg_chapters;
mod quicktime_chapters;
#[cfg(all(feature = "native-codecs", target_os = "linux"))]
mod wavpack;
pub use quicktime_chapters::aac::{prepare_exact_aac_chapters, ExactAacChapters};
mod rf64;
mod riff_mp3;
pub use riff_mp3::mp3_header_bitrate;
#[cfg(all(feature = "retro-codecs", target_os = "linux"))]
mod retro;
#[cfg(all(feature = "retro-codecs", target_os = "linux"))]
pub use retro::retro_subsongs;

use ddb_plugin_api::{AudioMut, Decoder, DecoderFactory, Encoding, Format, Media};
use matroska_flac::MatroskaFlac;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use symphonia::core::{
    audio::{AudioBufferRef, SampleBuffer},
    codecs::{
        Decoder as Codec, DecoderOptions, CODEC_TYPE_AAC, CODEC_TYPE_ALAC, CODEC_TYPE_FLAC,
        CODEC_TYPE_MP3, CODEC_TYPE_NULL, CODEC_TYPE_VORBIS,
    },
    errors::Error,
    formats::{FormatOptions, FormatReader, SeekMode, SeekTo},
    io::{MediaSource, MediaSourceStream},
    meta::MetadataOptions,
    probe::Hint,
    units::TimeBase,
};

fn err(kind: ErrorKind, message: &str) -> io::Error {
    io::Error::new(kind, message)
}

fn audio_error(e: Error) -> io::Error {
    match e {
        Error::IoError(e) => e,
        Error::Unsupported(reason) => err(ErrorKind::Unsupported, reason),
        _ => io::Error::new(ErrorKind::InvalidData, e),
    }
}

struct Source(Box<dyn Media>);
impl Read for Source {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.0.read(b)
    }
}
impl Seek for Source {
    fn seek(&mut self, offset: SeekFrom) -> io::Result<u64> {
        self.0.seek(offset)
    }
}
impl MediaSource for Source {
    fn is_seekable(&self) -> bool {
        self.0.is_seekable()
    }
    fn byte_len(&self) -> Option<u64> {
        self.0.byte_len()
    }
}

fn probe(mss: MediaSourceStream) -> io::Result<Box<dyn FormatReader>> {
    symphonia::default::get_probe()
        .format(
            &Hint::new(),
            mss,
            &FormatOptions {
                enable_gapless: true,
                ..Default::default()
            },
            &MetadataOptions::default(),
        )
        .map(|probed| probed.format)
        .map_err(audio_error)
}

/// Compatibility name for the codec identity shared by decoder, core and UI.
pub use ddb_plugin_api::SourceCodec as PcmSourceCodec;

/// A PCM decoder and its source identity, when this factory reports it.
#[non_exhaustive]
pub struct OpenedPcm {
    pub decoder: Box<dyn Decoder>,
    /// Not a tag, file extension, decoded PCM format or output format.
    /// None means not reported; it does not imply a codec is unknown.
    pub source_codec: Option<PcmSourceCodec>,
}

impl OpenedPcm {
    fn unreported(decoder: Box<dyn Decoder>) -> Self {
        Self {
            decoder,
            source_codec: None,
        }
    }
}

struct ReportedDecoder {
    inner: Box<dyn Decoder>,
    codec: PcmSourceCodec,
}
impl Decoder for ReportedDecoder {
    fn source_codec(&self) -> Option<PcmSourceCodec> { Some(self.codec) }
    fn format(&self) -> Format { self.inner.format() }
    fn total_frames(&self) -> Option<u64> { self.inner.total_frames() }
    fn position(&self) -> u64 { self.inner.position() }
    fn seek(&mut self, absolute: u64) -> io::Result<()> { self.inner.seek(absolute) }
    fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> { self.inner.read(dst) }
}
impl OpenedPcm {
    fn with_reported_identity(mut self) -> Self {
        if let Some(codec) = self.source_codec {
            if self.decoder.source_codec() != self.source_codec {
                self.decoder = Box::new(ReportedDecoder { inner: self.decoder, codec });
            }
        }
        self
    }
}

/// Built-in decoder factory for supported PCM formats.
pub struct PcmFactory;

impl DecoderFactory for PcmFactory {
    fn probe(&self, prefix: &[u8], _hint: Option<&str>) -> u8 {
        match prefix {
            #[cfg(all(feature = "retro-codecs", target_os = "linux"))]
            _ if retro::kind(prefix).is_some() => 100,
            _ if musepack_sv7::is_signature(prefix) || rf64::signature(prefix) => 100,
            [b'f', b'L', b'a', b'C', ..]
            | [b'O', b'g', b'g', b'S', ..]
            | [b'w', b'v', b'p', b'k', ..]
            | [b'M', b'T', b'h', b'd', ..]
            | [b'c', b'a', b'f', b'f', ..]
            | [b'.', b's', b'n', b'd', ..]
            | [b'r', b'i', b'f', b'f', 0x2e, 0x91, 0xcf, 0x11, ..]
            | [b'T', b'T', b'A', b'1', ..]
            | [b'M', b'A', b'C', b' ', ..]
            | [b'M', b'P', b'C', b'K', ..] => 100,
            [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'A', b'V', b'E', ..]
            | [b'F', b'O', b'R', b'M', _, _, _, _, b'A', b'I', b'F', b'F' | b'C', ..] => 100,
            [_, _, _, _, b'f', b't', b'y', b'p', ..] | [0x1a, 0x45, 0xdf, 0xa3, ..] => 90,
            [b'I', b'D', b'3', ..] | [255, 0xe0..=255, ..] => 35,
            _ => 0,
        }
    }

    fn open(&self, source: Box<dyn Media>, stream: Option<u32>) -> io::Result<Box<dyn Decoder>> {
        self.open_with_source_codec(source, stream)
            .map(|opened| opened.decoder)
    }
}

impl PcmFactory {
    /// Open the same native PCM decoder as `DecoderFactory::open` while
    /// retaining the identity of a supported, successfully selected
    /// codec. This does not perform additional reads, seeks or decoding.
    /// Native FLAC opens after validating its metadata, without reading
    /// an audio frame for this label. The label makes no audio integrity,
    /// container or bitrate claim.
    pub fn open_with_source_codec(
        &self,
        source: Box<dyn Media>,
        stream: Option<u32>,
    ) -> io::Result<OpenedPcm> {
        self.open_pcm(source, stream, false).map(OpenedPcm::with_reported_identity)
    }

    /// Require an exact chapter-capable timeline for supported Matroska
    /// and Ogg codecs. Matroska signed PCM needs verified physical layout,
    /// length and sample clock. Ordinary AAC packet seeks are not exact,
    /// even with Nero chapter timestamps. Whole-file opens keep their
    /// separate policy.
    pub fn open_for_chapters(
        &self,
        source: Box<dyn Media>,
        stream: Option<u32>,
    ) -> io::Result<Box<dyn Decoder>> {
        self.open_pcm(source, stream, true)
            .map(|opened| opened.with_reported_identity().decoder)
    }

    fn open_pcm(
        &self,
        mut source: Box<dyn Media>,
        stream: Option<u32>,
        require_verified_chapter_seek: bool,
    ) -> io::Result<OpenedPcm> {
        #[cfg(all(feature = "native-codecs", target_os = "linux"))]
        {
            let (recovered, hybrid) = wavpack::sniff(source)?;
            source = recovered;
            if let Some(hybrid) = hybrid {
                if stream.is_some_and(|id| id != 0) {
                    return Err(err(ErrorKind::InvalidInput, "unknown WavPack stream"));
                }
                let decoder = wavpack::WavPackPcm::open(source, hybrid)?;
                return Ok(OpenedPcm { source_codec: decoder.source_codec(), decoder: Box::new(decoder) });
            }
        }
        if source.is_seekable() {
            source.seek(SeekFrom::Start(0))?;
        }
        if source.is_seekable()
            && mp4_trim::get::<4>(source.as_mut(), 0).is_ok_and(|m| m == *b"MThd")
        {
            if stream.is_some_and(|id| id != 0) {
                return Err(err(ErrorKind::InvalidInput, "unknown MIDI stream"));
            }
            source.seek(SeekFrom::Start(0))?;
            return Ok(OpenedPcm {
                decoder: midi::open(source)?,
                source_codec: Some(PcmSourceCodec::Midi),
            });
        }
        if source.is_seekable() {
            source.seek(SeekFrom::Start(0))?;
        }
        #[cfg(all(feature = "retro-codecs", target_os = "linux"))]
        if let Some(kind) = retro::inspect(source.as_mut())? {
            let decoder = retro::open(source, kind, stream)?;
            return Ok(OpenedPcm {
                source_codec: decoder.source_codec(),
                decoder,
            });
        }
        if flac::native_flac(source.as_mut())? {
            if stream.is_some_and(|id| id != 0) {
                return Err(err(ErrorKind::InvalidInput, "unknown FLAC stream"));
            }
            return Ok(OpenedPcm {
                decoder: Box::new(flac::Flac::open(source)?),
                source_codec: Some(PcmSourceCodec::Flac),
            });
        }
        if let Some(kind) = lossless::open(&mut source)? {
            if stream.is_some_and(|id| id != 0) {
                return Err(err(
                    ErrorKind::InvalidInput,
                    "unknown standalone audio stream",
                ));
            }
            let source_codec = Some(match kind {
                lossless::Kind::Tta(_) => PcmSourceCodec::Tta,
                lossless::Kind::Ape => PcmSourceCodec::Ape,
                _ => PcmSourceCodec::Musepack,
            });
            #[cfg(feature = "ffmpeg-extra")]
            let fallback = matches!(kind, lossless::Kind::Ape)
                .then(|| source.local_path().map(std::path::Path::to_path_buf))
                .flatten();
            let decoder = lossless::decoder(kind, source);
            #[cfg(feature = "ffmpeg-extra")]
            let decoder = decoder.or_else(|native_error| {
                fallback.map_or(Err(native_error), |path| {
                    ffmpeg_extra::open_local(&path, stream)
                })
            });
            return Ok(OpenedPcm {
                decoder: decoder?,
                source_codec,
            });
        }
        if let Some(parts) = aiff::inspect_au(source.as_mut())? {
            if stream.is_some_and(|id| id != 0) {
                return Err(err(ErrorKind::InvalidInput, "unknown AU stream"));
            }
            return Ok(OpenedPcm {
                decoder: aiff::decoder(source, parts),
                source_codec: Some(PcmSourceCodec::Au),
            });
        }
        if let Some(parts) = rf64::inspect_wave64(source.as_mut())? {
            if stream.is_some_and(|id| id != 0) {
                return Err(err(ErrorKind::InvalidInput, "unknown Wave64 stream"));
            }
            return Ok(OpenedPcm {
                decoder: rf64::decoder(source, parts),
                source_codec: Some(PcmSourceCodec::Wave64),
            });
        }
        if let Some(parts) = aiff::inspect(source.as_mut())? {
            if stream.is_some_and(|id| id != 0) {
                return Err(err(ErrorKind::InvalidInput, "unknown AIFF stream"));
            }
            return Ok(OpenedPcm {
                decoder: aiff::decoder(source, parts),
                source_codec: Some(PcmSourceCodec::Aiff),
            });
        }
        if let Some(parts) = rf64::inspect(source.as_mut())? {
            if stream.is_some_and(|id| id != 0) {
                return Err(err(ErrorKind::InvalidInput, "unknown RF64 stream"));
            }
            return Ok(OpenedPcm {
                decoder: rf64::decoder(source, parts),
                source_codec: Some(PcmSourceCodec::Wav),
            });
        }
        if let Some((start, length)) = riff_mp3::inspect(source.as_mut())? {
            source = riff_mp3::section(source, start, length)?;
        }
        let seekable = source.is_seekable();
        let source_bytes = source.byte_len();
        let magic = if seekable {
            match mp4_trim::get::<4>(source.as_mut(), 0) {
                Ok(magic) => Some(magic),
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => None,
                Err(e) => return Err(e),
            }
        } else {
            None
        };
        let matroska = magic == Some([0x1a, 0x45, 0xdf, 0xa3]);
        let iso_mp4 = seekable && mp4_trim::get::<8>(source.as_mut(), 0).is_ok_and(|head| &head[4..] == b"ftyp");
        let ogg_link = if require_verified_chapter_seek && magic == Some(*b"OggS") {
            #[cfg(all(feature = "native-codecs", target_os = "linux"))]
            let opus = source_bytes
                .filter(|_| {
                    mp4_trim::get::<8>(source.as_mut(), 28).is_ok_and(|p| p == *b"OpusHead")
                })
                .map(|len| {
                    source.seek(SeekFrom::Start(0))?;
                    opus_layout::scan(
                        &mut source,
                        len,
                        stream,
                        &std::sync::atomic::AtomicBool::new(false),
                    )
                    .map(|layout| (ogg_chapters::Codec::Opus, layout.frames))
                })
                .transpose()?;
            #[cfg(not(all(feature = "native-codecs", target_os = "linux")))]
            let opus = None;
            match opus {
                Some(opus) => Some(opus),
                None => Some(ogg_chapters::verify_chapter_link(source.as_mut(), stream)?),
            }
        } else {
            None
        };
        let complete_pcm_bytes = source_bytes.filter(|&bytes| {
            matroska
                && bytes <= matroska_pcm::MAX_CENSUS_FILE_BYTES
                && matroska_chapters::complete_segment(source.as_mut(), bytes)
        });
        let pcm_chapter_layout = if require_verified_chapter_seek {
            complete_pcm_bytes
                .map(|bytes| matroska_chapters::simple_pcm_layout(source.as_mut(), bytes))
                .transpose()?
                .unwrap_or(false)
        } else {
            false
        };
        let edits = if seekable {
            let edits = if matroska {
                Vec::new()
            } else {
                mp4_trim::inspect(source.as_mut()).unwrap_or_default()
            };
            source.seek(SeekFrom::Start(0))?;
            edits
        } else {
            Vec::new()
        };
        #[cfg(all(feature = "native-codecs", target_os = "linux"))]
        let matroska_padding = if matroska {
            let padding = source_bytes
                .and_then(|len| matroska_chapters::opus_discard_padding(source.as_mut(), len).ok());
            source.seek(SeekFrom::Start(0))?;
            padding
        } else {
            None
        };
        #[cfg(all(feature = "native-codecs", target_os = "linux"))]
        let opus_granules =
            if magic == Some(*b"OggS") && ogg_opus_serial(source.as_mut())?.is_some() {
                let tail = source_bytes
                    .and_then(|size| opus_layout::tail_granules(source.as_mut(), size).ok());
                source.seek(SeekFrom::Start(0))?;
                tail
            } else {
                None
            };
        let source = Source(source);
        let (media, seek_bytes): (Box<dyn MediaSource>, _) = if matroska || magic == Some(*b"OggS") {
            let (source, budget) = matroska_flac::capped_source(source);
            (source, Some(budget))
        } else {
            (Box::new(source), None)
        };
        let mss = MediaSourceStream::new(media, Default::default());
        let reader = probe(mss)?;
        let track = match stream {
            Some(id) => reader.tracks().iter().find(|t| t.id == id),
            None => reader
                .tracks()
                .iter()
                .find(|t| t.codec_params.codec != CODEC_TYPE_NULL),
        }
        .ok_or_else(|| err(ErrorKind::InvalidData, "no audio track"))?;
        let params = track.codec_params.clone();
        let track_id = track.id;
        #[cfg(all(feature = "native-codecs", target_os = "linux"))]
        if params.codec == symphonia::core::codecs::CODEC_TYPE_OPUS {
            let mut padding: Vec<_> = matroska_padding
                .unwrap_or_default()
                .into_iter()
                .filter(|entry| entry.0 == track_id)
                .map(|entry| (entry.1, entry.2))
                .collect();
            padding.sort_by_key(|entry| entry.0);
            let verified_total = ogg_link
                .filter(|(codec, _)| *codec == ogg_chapters::Codec::Opus)
                .map(|(_, n)| n)
                .or_else(|| {
                    let (_, granule) = opus_granules?
                        .into_iter()
                        .find(|(serial, _)| *serial == track_id)?;
                    let head = params.extra_data.as_deref()?.get(10..12)?;
                    let skip = u64::from(u16::from_le_bytes(head.try_into().ok()?));
                    granule.checked_sub(skip)
                });
            let decoder = native_opus::OpusPcm::open(
                reader,
                track_id,
                params,
                native_opus::OpenOptions {
                    matroska,
                    matroska_padding: padding,
                    seekable,
                    verified_total,
                    seek_bytes,
                },
            )?;
            return Ok(OpenedPcm {
                decoder: Box::new(decoder),
                source_codec: Some(PcmSourceCodec::Opus),
            });
        }
        // Metadata alone cannot restore the decoder's perceptual noise
        // substitution state at a cold AAC packet boundary.
        if require_verified_chapter_seek && params.codec == CODEC_TYPE_AAC && !(matroska || iso_mp4) {
            return Err(err(
                ErrorKind::Unsupported,
                "AAC chapters require a verified PCM timeline from the beginning",
            ));
        }
        if ogg_link.is_some_and(|(kind, _)| kind == ogg_chapters::Codec::Flac)
            && !matches!(params.bits_per_sample, Some(16 | 24))
        {
            return Err(err(
                ErrorKind::Unsupported,
                "exact Ogg FLAC chapter seek requires 16- or 24-bit PCM",
            ));
        }
        if matroska {
            if let Some(format) = matroska_pcm::format(&params)? {
                if require_verified_chapter_seek && !pcm_chapter_layout {
                    return Err(err(
                        ErrorKind::Unsupported,
                        "Matroska PCM chapters need a bounded, simple single-track Segment",
                    ));
                }
                let pcm = matroska_pcm::MatroskaPcm::open(
                    reader,
                    track_id,
                    format,
                    complete_pcm_bytes,
                    seek_bytes.expect("Matroska input has a read budget"),
                )?;
                if require_verified_chapter_seek {
                    pcm.verify_chapter_clock(params.time_base)?;
                }
                return Ok(OpenedPcm::unreported(Box::new(pcm)));
            }
            if require_verified_chapter_seek
                && !matches!(
                    params.codec,
                    CODEC_TYPE_FLAC | CODEC_TYPE_AAC | CODEC_TYPE_VORBIS
                )
            {
                return Err(err(
                    ErrorKind::Unsupported,
                    "codec has no verified Matroska chapter timeline",
                ));
            }
        }
        let valid_bits = if params.codec == CODEC_TYPE_ALAC {
            Some(alac_precision(params.extra_data.as_deref())?)
        } else {
            params.bits_per_sample.and_then(|b| u8::try_from(b).ok())
        };
        let codec = symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .map_err(audio_error)?;
        let mkv_flac = seek_bytes
            .filter(|_| matroska && params.codec == CODEC_TYPE_FLAC)
            .map(|budget| {
                MatroskaFlac::new(params.extra_data.as_deref().unwrap_or_default(), budget)
            })
            .transpose()?;
        let replay_seek = matroska && matches!(params.codec, CODEC_TYPE_AAC | CODEC_TYPE_VORBIS)
            || iso_mp4 && params.codec == CODEC_TYPE_AAC;
        let mut result = Pcm {
            reader: Some(reader),
            replay_seek,
            mkv_flac,
            codec,
            track_id,
            seekable,
            time_base: params.time_base,
            start_ts: params.start_ts,
            total: None,
            valid_bits,
            format: Format {
                rate: params.sample_rate.unwrap_or(0),
                channels: 0,
                channel_mask: 0,
                encoding: Encoding::F32,
            },
            block: PcmBlock::Empty,
            block_ts: 0,
            offset: 0,
            pos: 0,
        };
        if !result.decode_packet()? {
            return Err(err(ErrorKind::UnexpectedEof, "no audio packets"));
        }
        let source_rate = result.format.rate;
        if !matroska || !replay_seek {
            result.total = params
                .n_frames
                .filter(|&n| n != 0)
                .map(|n| timestamp_to_frame(params.time_base, n, source_rate))
                .transpose()?;
        }
        if let Some((kind, end)) = ogg_link {
            let matching_codec = match kind {
                ogg_chapters::Codec::Vorbis => params.codec == CODEC_TYPE_VORBIS,
                ogg_chapters::Codec::Flac => params.codec == CODEC_TYPE_FLAC,
                ogg_chapters::Codec::Opus => false,
            };
            if !matching_codec || params.start_ts != 0 || result.total != Some(end) {
                return Err(err(
                    ErrorKind::Unsupported,
                    "Ogg playback timeline does not match the verified chapter link",
                ));
            }
        }
        if matches!(params.codec, CODEC_TYPE_AAC | CODEC_TYPE_ALAC) {
            if let Some(edit) = edits.get(track_id as usize).copied().flatten() {
                let (start, length) = match edit {
                    mp4_trim::Trim::Samples { start, length } => (start, length),
                    mp4_trim::Trim::Edit {
                        start,
                        length,
                        movie_rate,
                    } => {
                        let start = timestamp_to_frame(params.time_base, start, source_rate)?;
                        let length = u64::try_from(
                            (u128::from(length) * u128::from(source_rate)
                                + u128::from(movie_rate) / 2)
                                / u128::from(movie_rate),
                        )
                        .map_err(|_| {
                            err(
                                ErrorKind::InvalidData,
                                "MP4 presentation interval exceeds position limits",
                            )
                        })?;
                        // A movie timescale may represent duration only to the
                        // nearest millisecond. An uncut ALAC track can use its
                        // exact media duration instead of that rounding.
                        let length = if params.codec == CODEC_TYPE_ALAC && start == 0 {
                            result
                                .total
                                .filter(|&n| {
                                    n.abs_diff(length)
                                        < u64::from(source_rate).div_ceil(u64::from(movie_rate))
                                })
                                .unwrap_or(length)
                        } else {
                            length
                        };
                        (start, length)
                    }
                };
                let length = result
                    .total
                    .map_or(length, |n| length.min(n.saturating_sub(start)));
                if length > 0 && start.checked_add(length).is_some() {
                    result.discard_until(start)?;
                    return Ok(OpenedPcm {
                        decoder: Box::new(mp4_trim::Trimmed { inner: Box::new(result), start, length }),
                        source_codec: Some(if params.codec == CODEC_TYPE_AAC { PcmSourceCodec::Aac } else { PcmSourceCodec::Alac }),
                    });
                }
            }
        }
        // The selected track has already produced a valid decoded packet;
        // another track or the container itself is not evidence of a codec.
        let source_codec = match params.codec {
            CODEC_TYPE_FLAC => Some(PcmSourceCodec::Flac),
            CODEC_TYPE_VORBIS => Some(PcmSourceCodec::Vorbis),
            CODEC_TYPE_MP3 => Some(PcmSourceCodec::Mp3),
            CODEC_TYPE_AAC => Some(PcmSourceCodec::Aac),
            CODEC_TYPE_ALAC => Some(PcmSourceCodec::Alac),
            _ if magic == Some(*b"caff") => Some(PcmSourceCodec::Caf),
            _ if magic == Some(*b"RIFF") => Some(PcmSourceCodec::Wav),
            _ => None,
        };
        Ok(OpenedPcm {
            decoder: Box::new(result),
            source_codec,
        })
    }
}

/// Identify canonical Ogg Opus beginning-of-stream headers from media bytes
/// without changing the reader position.
pub fn ogg_opus_serial(source: &mut dyn Media) -> io::Result<Option<u32>> {
    if !source.is_seekable() {
        return Ok(None);
    }
    let position = source.stream_position()?;
    let header = mp4_trim::get::<36>(source, 0);
    source.seek(SeekFrom::Start(position))?;
    match header {
        Ok(h)
            if h.starts_with(b"OggS")
                && h[5] & 2 != 0
                && h[26] == 1
                && h[28..36] == *b"OpusHead" =>
        {
            Ok(Some(u32::from_le_bytes(h[14..18].try_into().unwrap())))
        }
        Ok(_) => Ok(None),
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => Ok(None),
        Err(e) => Err(e),
    }
}

/// Open and validate a saved native Opus chapter or gap. The resulting
/// decoder uses absolute presentation frames and starts at the range's
/// beginning. Playback is responsible for its exclusive end.
pub fn open_verified_opus_chapter(
    mut source: Box<dyn Media>,
    stream: Option<u32>,
    expected: ddb_plugin_api::TrackRange,
) -> io::Result<Box<dyn Decoder>> {
    let serial = ogg_opus_serial(source.as_mut())?
        .ok_or_else(|| err(ErrorKind::Unsupported, "not an Ogg Opus link"))?;
    if stream.is_some_and(|id| id != serial) {
        return Err(err(ErrorKind::InvalidInput, "unknown Ogg Opus stream"));
    }
    let definitions = read_chapters(source.as_mut(), Some(serial))?;
    let mut decoder = PcmFactory.open_for_chapters(source, Some(serial))?;
    let rate = decoder.format().rate;
    let total = decoder.total_frames();
    let ranges = resolve_chapter_ranges(&definitions, rate, total)?;
    let mut cursor = 0;
    let mut matches = false;
    for chapter in &ranges {
        let range = chapter.range;
        matches |= expected == range
            || cursor < range.start
                && expected
                    == (ddb_plugin_api::TrackRange {
                        start: cursor,
                        end: Some(range.start),
                    });
        cursor = range.end.unwrap_or(range.start);
    }
    if let Some(total) = total {
        matches |= !ranges.is_empty()
            && cursor < total
            && expected
                == (ddb_plugin_api::TrackRange {
                    start: cursor,
                    end: Some(total),
                });
    }
    if !matches {
        return Err(err(
            ErrorKind::InvalidInput,
            "selected Opus chapter range is no longer present; refresh chapters",
        ));
    }
    decoder.seek(expected.start)?;
    Ok(decoder)
}

enum PcmBlock {
    Empty,
    Int(SampleBuffer<i32>),
    Float(SampleBuffer<f32>),
}

impl PcmBlock {
    fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Int(b) => b.len(),
            Self::Float(b) => b.len(),
        }
    }
}

struct Pcm {
    reader: Option<Box<dyn FormatReader>>,
    replay_seek: bool,
    mkv_flac: Option<MatroskaFlac>,
    codec: Box<dyn Codec>,
    track_id: u32,
    seekable: bool,
    time_base: Option<TimeBase>,
    start_ts: u64,
    total: Option<u64>,
    valid_bits: Option<u8>,
    format: Format,
    block: PcmBlock,
    block_ts: u64,
    offset: usize,
    pos: u64,
}

fn alac_precision(cookie: Option<&[u8]>) -> io::Result<u8> {
    let data = cookie
        .filter(|v| matches!(v.len(), 24 | 48))
        .ok_or_else(|| err(ErrorKind::InvalidData, "missing ALAC configuration"))?;
    let frames = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    if !(1..=65_536).contains(&frames) || !matches!(data[5], 16 | 20 | 24 | 32) {
        return Err(err(
            ErrorKind::Unsupported,
            "unsupported ALAC frame geometry",
        ));
    }
    Ok(data[5])
}

fn timestamp_to_frame(tb: Option<TimeBase>, ts: u64, rate: u32) -> io::Result<u64> {
    if let Some(tb) = tb {
        if tb.numer == 0 || tb.denom == 0 {
            return Err(err(ErrorKind::InvalidData, "invalid timestamp time base"));
        }
        let frame = u128::from(ts) * u128::from(rate) * u128::from(tb.numer) / u128::from(tb.denom);
        u64::try_from(frame).map_err(|_| err(ErrorKind::InvalidData, "timestamp too large"))
    } else {
        Ok(ts)
    }
}

impl Pcm {
    fn reader(&mut self) -> io::Result<&mut Box<dyn FormatReader>> {
        self.reader
            .as_mut()
            .ok_or_else(|| err(ErrorKind::InvalidData, "audio reader could not be reopened"))
    }

    fn decode_packet(&mut self) -> io::Result<bool> {
        loop {
            let packet = match self.reader()?.next_packet() {
                Ok(packet) => packet,
                Err(Error::IoError(e)) if e.kind() == ErrorKind::UnexpectedEof => return Ok(false),
                Err(e) => return Err(audio_error(e)),
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            let decoded = self.codec.decode(&packet).map_err(audio_error)?;
            if let Some(timeline) = &mut self.mkv_flac {
                timeline.packet(packet.buf(), packet.ts(), decoded.frames())?;
            }
            let spec = *decoded.spec();
            let channels = u16::try_from(spec.channels.count())
                .map_err(|_| err(ErrorKind::InvalidData, "invalid channel count"))?;
            let encoding = match &decoded {
                AudioBufferRef::F32(_) | AudioBufferRef::F64(_) => Encoding::F32,
                _ => Encoding::S32 {
                    valid_bits: self.valid_bits.unwrap_or(match &decoded {
                        AudioBufferRef::U8(_) | AudioBufferRef::S8(_) => 8,
                        AudioBufferRef::U16(_) | AudioBufferRef::S16(_) => 16,
                        AudioBufferRef::U24(_) | AudioBufferRef::S24(_) => 24,
                        _ => 32,
                    }),
                },
            };
            let format = Format {
                rate: spec.rate,
                channels,
                channel_mask: spec.channels.bits(),
                encoding,
            };
            format.validate()?;
            if self.format.channels != 0 && format != self.format {
                return Err(err(
                    ErrorKind::Unsupported,
                    "midstream PCM format change requires reopening",
                ));
            }
            self.format = format;
            match encoding {
                Encoding::S32 { .. } => {
                    if !matches!(&self.block, PcmBlock::Int(b) if b.capacity() >= decoded.capacity() * usize::from(channels))
                    {
                        self.block =
                            PcmBlock::Int(SampleBuffer::new(decoded.capacity() as u64, spec));
                    }
                    if let PcmBlock::Int(b) = &mut self.block {
                        b.copy_interleaved_ref(decoded);
                    }
                }
                Encoding::F32 => {
                    if !matches!(&self.block, PcmBlock::Float(b) if b.capacity() >= decoded.capacity() * usize::from(channels))
                    {
                        self.block =
                            PcmBlock::Float(SampleBuffer::new(decoded.capacity() as u64, spec));
                    }
                    if let PcmBlock::Float(b) = &mut self.block {
                        b.copy_interleaved_ref(decoded);
                    }
                }
                Encoding::DsdMsb => return Err(err(ErrorKind::InvalidData, "unexpected DSD")),
            }
            self.offset = 0;
            if self.block.len() != 0 {
                self.block_ts = packet.ts();
                return Ok(true);
            }
        }
    }

    fn ensure_block(&mut self) -> io::Result<bool> {
        if self.offset < self.block.len() {
            Ok(true)
        } else {
            self.decode_packet()
        }
    }

    fn reset_replay_state(&mut self) -> io::Result<()> {
        let reader = self
            .reader
            .take()
            .ok_or_else(|| err(ErrorKind::InvalidData, "missing reader for chapter seek"))?;
        let mut media = reader.into_inner();
        media.seek(SeekFrom::Start(0))?;
        let reader = probe(media)?;
        let track = reader
            .tracks()
            .iter()
            .find(|track| track.id == self.track_id)
            .ok_or_else(|| {
                err(
                    ErrorKind::InvalidData,
                    "chapter stream disappeared during seek",
                )
            })?;
        self.codec = symphonia::default::get_codecs()
            .make(&track.codec_params, &DecoderOptions::default())
            .map_err(audio_error)?;
        self.reader = Some(reader);
        self.block = PcmBlock::Empty;
        self.offset = 0;
        self.pos = 0;
        Ok(())
    }

    fn discard_until(&mut self, at: u64) -> io::Result<()> {
        let ch = usize::from(self.format.channels);
        while self.pos < at {
            if !self.ensure_block()? {
                return Err(err(ErrorKind::UnexpectedEof, "seek past available PCM"));
            }
            let n = (at - self.pos).min(((self.block.len() - self.offset) / ch) as u64);
            self.offset += n as usize * ch;
            self.pos += n;
        }
        Ok(())
    }
}

impl Decoder for Pcm {
    fn format(&self) -> Format {
        self.format
    }
    fn total_frames(&self) -> Option<u64> {
        self.total
    }
    fn position(&self) -> u64 {
        self.pos
    }

    fn seek(&mut self, absolute: u64) -> io::Result<()> {
        if absolute == self.pos && self.mkv_flac.is_none() {
            return Ok(());
        }
        if self.total.is_some_and(|n| absolute > n) {
            return Err(err(ErrorKind::InvalidInput, "seek beyond known PCM length"));
        }
        if !self.seekable {
            return Err(err(ErrorKind::Unsupported, "source is not seekable"));
        }
        if self.mkv_flac.is_some() {
            return self.seek_matroska_flac(absolute);
        }
        // Matroska packet clock ticks may round PCM sample positions, and
        // Vorbis overlap/AAC PNS state can't be recreated at a cold packet.
        if self.replay_seek {
            if absolute < self.pos {
                self.reset_replay_state()?;
            }
            return self.discard_until(absolute);
        }
        if self.total == Some(absolute) {
            self.pos = absolute;
            self.block = PcmBlock::Empty;
            self.offset = 0;
            return Ok(());
        }
        let codec = self.codec.codec_params().codec;
        // Synthesis overlap and the MP3 bit reservoir carry state across
        // packets. Decode and discard input before the requested sample.
        let preroll = match codec {
            CODEC_TYPE_AAC => 2048,
            CODEC_TYPE_MP3 => u64::from(self.format.rate),
            CODEC_TYPE_VORBIS => 8192,
            _ => 0,
        };
        let anchor = absolute.saturating_sub(preroll);
        let ts = if let Some(tb) = self.time_base {
            if tb.numer == 0 || tb.denom == 0 {
                return Err(err(ErrorKind::InvalidData, "invalid timestamp time base"));
            }
            let ticks = u128::from(anchor) * u128::from(tb.denom)
                / (u128::from(self.format.rate) * u128::from(tb.numer));
            u64::try_from(ticks).map_err(|_| err(ErrorKind::InvalidInput, "timestamp overflow"))?
        } else {
            anchor
        };
        let ts = ts
            .checked_add(self.start_ts)
            .ok_or_else(|| err(ErrorKind::InvalidInput, "timestamp overflow"))?;
        let track_id = self.track_id;
        let mut seek = self
            .reader()?
            .seek(SeekMode::Accurate, SeekTo::TimeStamp { ts, track_id })
            .map_err(audio_error)?;
        let mut found = timestamp_to_frame(
            self.time_base,
            seek.actual_ts.saturating_sub(self.start_ts),
            self.format.rate,
        )?;
        if found > absolute {
            let start_ts = self.start_ts;
            seek = self
                .reader()?
                .seek(
                    SeekMode::Accurate,
                    SeekTo::TimeStamp {
                        ts: start_ts,
                        track_id,
                    },
                )
                .map_err(audio_error)?;
            found = timestamp_to_frame(
                self.time_base,
                seek.actual_ts.saturating_sub(self.start_ts),
                self.format.rate,
            )?;
            if found > absolute {
                return Err(err(ErrorKind::InvalidData, "decoder seek overshot target"));
            }
        }
        self.codec.reset();
        self.block = PcmBlock::Empty;
        self.offset = 0;
        self.pos = found;
        // The Vorbis decoder uses its first packet after reset only to
        // establish overlap. Its first nonempty output may start later
        // than the demuxer seek anchor, so use the packet timestamp.
        if codec == CODEC_TYPE_VORBIS {
            if !self.ensure_block()? {
                return Err(err(
                    ErrorKind::UnexpectedEof,
                    "no Vorbis packet at seek target",
                ));
            }
            self.pos = timestamp_to_frame(
                self.time_base,
                self.block_ts.saturating_sub(self.start_ts),
                self.format.rate,
            )?;
            if self.pos > absolute {
                return Err(err(ErrorKind::InvalidData, "Vorbis seek overshot target"));
            }
        }
        self.discard_until(absolute)
    }

    fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
        if self
            .mkv_flac
            .as_ref()
            .is_some_and(|track| !track.positioned())
        {
            return Err(err(
                ErrorKind::InvalidInput,
                "Matroska FLAC must be repositioned before reading",
            ));
        }
        if self.total == Some(self.pos) {
            return Ok(0);
        }
        let capacity = match (&dst, self.format.encoding) {
            (AudioMut::S32(b), Encoding::S32 { .. }) => b.len(),
            (AudioMut::F32(b), Encoding::F32) => b.len(),
            _ => return Err(err(ErrorKind::InvalidInput, "wrong PCM buffer type")),
        };
        let channels = usize::from(self.format.channels);
        if capacity < channels {
            return Err(err(ErrorKind::InvalidInput, "no PCM frame fits"));
        }
        if !self.ensure_block()? {
            return Ok(0);
        }
        let frames = ((self.block.len() - self.offset) / channels).min(capacity / channels);
        let frames = self.total.map_or(frames, |n| {
            (frames as u64).min(n.saturating_sub(self.pos)) as usize
        });
        let count = frames * channels;
        let span = self.offset..self.offset + count;
        match (&self.block, dst) {
            (PcmBlock::Int(b), AudioMut::S32(out)) => {
                out[..count].copy_from_slice(&b.samples()[span])
            }
            (PcmBlock::Float(b), AudioMut::F32(out)) => {
                out[..count].copy_from_slice(&b.samples()[span])
            }
            _ => return Err(err(ErrorKind::InvalidData, "PCM buffer format changed")),
        }
        self.offset += count;
        self.pos += frames as u64;
        Ok(frames)
    }
}

#[cfg(feature = "ffmpeg-extra")]
pub mod ffmpeg_extra;
#[cfg(all(feature = "ffmpeg-extra", target_os = "linux"))]
mod ffmpeg_opus;
#[cfg(all(
    any(feature = "ffmpeg-extra", feature = "native-codecs"),
    target_os = "linux"
))]
mod opus_layout;
