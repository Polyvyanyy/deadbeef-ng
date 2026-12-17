//! Decoder-free source description. Normal playback still verifies actual
//! packets. Unknown or estimated lengths are never promoted to CUE endpoints.
use crate::{mp4_trim::{self, Atom}, PcmSourceCodec};
use ddb_plugin_api::{Encoding, Format, Media};
use std::io::{self, Cursor, Read, SeekFrom};
use symphonia::core::{
    codecs::{CODEC_TYPE_AAC, CODEC_TYPE_ALAC, CODEC_TYPE_FLAC, CODEC_TYPE_MP3, CODEC_TYPE_NULL, CODEC_TYPE_OPUS, CODEC_TYPE_VORBIS},
    io::MediaSourceStream,
};

#[derive(Clone, Copy, Debug)]
pub struct PcmHeaderInfo {
    pub format: Format,
    pub source_codec: Option<PcmSourceCodec>,
    pub source_bits: Option<u8>,
    pub total_frames: Option<u64>,
    /// Optional average or nominal rate in bits per second. Does not include
    /// an auxiliary correction file unless reported by a live decoder.
    pub bitrate: Option<u64>,
}

fn bitrate(bytes: Option<u64>, frames: Option<u64>, rate: u32) -> Option<u64> {
    let frames = u128::from(frames.filter(|&n| n != 0)?);
    let bits = u128::from(bytes?) * 8 * u128::from(rate);
    u64::try_from((bits + frames / 2) / frames).ok()
}
fn frames(ticks: u64, rate: u32, numerator: u32, denominator: u32) -> Option<u64> {
    if denominator == 0 { return None; }
    let numerator = u128::from(ticks) * u128::from(rate) * u128::from(numerator);
    u64::try_from((numerator + u128::from(denominator) / 2) / u128::from(denominator)).ok()
}
fn info(format: Format, codec: PcmSourceCodec, total_frames: Option<u64>, bytes: Option<u64>) -> PcmHeaderInfo {
    PcmHeaderInfo {
        bitrate: bitrate(bytes, total_frames, format.rate),
        format,
        source_codec: Some(codec),
        source_bits: match format.encoding { Encoding::S32 { valid_bits } => Some(valid_bits), _ => None },
        total_frames,
    }
}

/// Read native headers, limited packet metadata, and short container tails
/// without instantiating any audio codec. The VFS cursor is always restored.
pub fn inspect_pcm_headers(source: &mut dyn Media, stream: Option<u32>) -> io::Result<Option<PcmHeaderInfo>> {
    if !source.is_seekable() { return Ok(None); }
    let at = source.stream_position()?;
    let result = inspect(source, stream);
    source.seek(SeekFrom::Start(at))?;
    result
}

fn inspect(source: &mut dyn Media, stream: Option<u32>) -> io::Result<Option<PcmHeaderInfo>> {
    let size = source.byte_len();
    let Ok(prefix) = mp4_trim::get::<12>(source, 0) else { return Ok(None); };
    let single = stream.is_none_or(|n| n == 0);
    if prefix.starts_with(b"fLaC") {
        if !single { return Ok(None); }
        return Ok(crate::inspect_native_flac_source(source)?.map(|h| info(h.format, PcmSourceCodec::Flac, h.total_frames, size)));
    }
    if &prefix[4..8] == b"ftyp" {
        return if let Some(size) = size { mp4(source, size, stream) } else { Ok(None) };
    }
    if single {
        let native = match &prefix[..4] {
            b"RIFF" => crate::rf64::inspect_riff_pcm(source).ok().flatten().map(|p| (PcmSourceCodec::Wav, p.header())),
            b"RF64" => crate::rf64::inspect(source)?.map(|p| (PcmSourceCodec::Wav, p.header())),
            b"riff" => crate::rf64::inspect_wave64(source)?.map(|p| (PcmSourceCodec::Wave64, p.header())),
            b"FORM" => crate::aiff::inspect(source)?.map(|p| (PcmSourceCodec::Aiff, p.header())),
            b".snd" => crate::aiff::inspect_au(source)?.map(|p| (PcmSourceCodec::Au, p.header())),
            _ => None,
        };
        if let Some((codec, (format, total))) = native {
            return Ok(Some(info(format, codec, Some(total), size)));
        }
    }
    // The generic demuxer may need setup packets, but no decoded sample.
    // Sampling is strictly bounded; the copied prefix's length is not the
    // original media length and cannot establish a derived duration.
    let mut prefix_data = Vec::new();
    source.seek(SeekFrom::Start(0))?;
    source.take(64 * 1024).read_to_end(&mut prefix_data)?;
    let complete = size == Some(prefix_data.len() as u64);
    let reader = match crate::probe(MediaSourceStream::new(Box::new(Cursor::new(prefix_data)), Default::default())) {
        Ok(reader) => reader,
        Err(_) => return Ok(None),
    };
    let Some(track) = reader.tracks().iter().find(|tr| {
        stream.is_none_or(|id| id == tr.id) && tr.codec_params.codec != CODEC_TYPE_NULL
    }) else { return Ok(None); };
    let params = &track.codec_params;
    let (Some(rate), Some(channels)) = (params.sample_rate, params.channels.or_else(|| params.channel_layout.map(|c| c.into_channels()))) else { return Ok(None); };
    let bits = params.bits_per_sample.and_then(|bits| u8::try_from(bits).ok()).filter(|&bits| (1..=32).contains(&bits));
    let format = Format { rate, channels: channels.count() as u16, channel_mask: channels.bits(),
        encoding: bits.map_or(Encoding::F32, |valid_bits| Encoding::S32 { valid_bits }) };
    format.validate()?;
    let codec = match params.codec {
        CODEC_TYPE_MP3 => PcmSourceCodec::Mp3,
        CODEC_TYPE_FLAC => PcmSourceCodec::Flac,
        CODEC_TYPE_VORBIS => PcmSourceCodec::Vorbis,
        CODEC_TYPE_OPUS => PcmSourceCodec::Opus,
        CODEC_TYPE_AAC => PcmSourceCodec::Aac,
        CODEC_TYPE_ALAC => PcmSourceCodec::Alac,
        _ if prefix.starts_with(b"caff") => PcmSourceCodec::Caf,
        _ => return Ok(None),
    };
    let mut output = info(format, codec, None, size);
    #[cfg(all(feature = "native-codecs", target_os = "linux"))]
    if prefix.starts_with(b"OggS") && matches!(codec, PcmSourceCodec::Opus | PcmSourceCodec::Vorbis) {
        if let Some((_, granule)) = size
            .and_then(|n| crate::opus_layout::tail_granules(source, n).ok())
            .and_then(|values| values.into_iter().find(|(id, _)| *id == track.id))
        {
            let delay = if codec == PcmSourceCodec::Opus {
                params.extra_data.as_deref().and_then(|d| d.get(10..12))
                    .map_or(0, |bytes| u64::from(u16::from_le_bytes(bytes.try_into().unwrap())))
            } else { 0 };
            output.total_frames = granule.checked_sub(delay);
        }
    }
    if output.total_frames.is_none() && (complete || codec == PcmSourceCodec::Mp3 && params.delay.is_some() && params.padding.is_some()) {
        output.total_frames = params.n_frames.and_then(|n| {
            let clock = params.time_base.unwrap_or(symphonia::core::units::TimeBase::new(1, rate));
            frames(n, rate, clock.numer, clock.denom)
        });
    }
    output.bitrate = if codec == PcmSourceCodec::Mp3 {
        crate::mp3_header_bitrate(source)?.map(|kbps| u64::from(kbps) * 1000)
            .or_else(|| bitrate(size, output.total_frames, rate))
    } else { bitrate(size, output.total_frames, rate) };
    Ok(Some(output))
}

fn find(r: &mut dyn Media, a: Atom, kind: &[u8; 4]) -> io::Result<Option<Atom>> {
    mp4_trim::first(r, a, kind)
}

fn mp4(r: &mut dyn Media, len: u64, stream: Option<u32>) -> io::Result<Option<PcmHeaderInfo>> {
    let Some(movie) = mp4_trim::children(r, 0, len)?.into_iter().find(|a| &a.id == b"moov") else { return Ok(None); };
    if movie.end - movie.begin > 16 * 1024 * 1024 { return Ok(None); }
    let trims = mp4_trim::inspect(r).unwrap_or_default();
    for (ordinal, track) in mp4_trim::children(r, movie.begin, movie.end)?
        .into_iter().filter(|a| &a.id == b"trak").enumerate()
    {
        let id = ordinal as u32; // the atom reader bounds this list to 65,536 entries
        if stream.is_some_and(|wanted| wanted != id) { continue; }
        let Some(mdia) = find(r, track, b"mdia")? else { continue; };
        let Some(hdlr) = find(r, mdia, b"hdlr")? else { continue; };
        if hdlr.end - hdlr.begin < 12 || mp4_trim::get::<4>(r, hdlr.begin + 8)? != *b"soun" { continue; }
        let Some(minf) = find(r, mdia, b"minf")? else { continue; };
        let Some(stbl) = find(r, minf, b"stbl")? else { continue; };
        let Some(stsd) = find(r, stbl, b"stsd")? else { continue; };
        if stsd.end - stsd.begin < 44 { continue; }
        let entry = mp4_trim::get::<36>(r, stsd.begin + 8)?;
        let desc_len = u32::from_be_bytes(entry[..4].try_into().unwrap()) as u64;
        if !(36..=stsd.end - stsd.begin - 8).contains(&desc_len) { continue; }
        let codec = match &entry[4..8] {
            b"mp4a" => PcmSourceCodec::Aac,
            b"alac" => PcmSourceCodec::Alac,
            b"Opus" => PcmSourceCodec::Opus,
            b"ac-3" => PcmSourceCodec::Ac3,
            b"ec-3" => PcmSourceCodec::Eac3,
            _ => continue,
        };
        let channels = u16::from_be_bytes(entry[24..26].try_into().unwrap());
        let rate = u32::from(u16::from_be_bytes(entry[32..34].try_into().unwrap()));
        if !(1..=32).contains(&channels) || rate == 0 { continue; }
        let bits = entry[27];
        let precision = (codec == PcmSourceCodec::Alac && (1..=32).contains(&bits)).then_some(bits);
        let mask = match channels { 1 => 4, 2 => 3, _ => 0 };
        let mut duration = None;
        if let Some(mdhd) = find(r, mdia, b"mdhd")? {
            let count = mdhd.end - mdhd.begin;
            if count >= 20 && mp4_trim::get::<1>(r, mdhd.begin)?[0] == 0 {
                let ticks = u32::from_be_bytes(mp4_trim::get(r, mdhd.begin + 16)?);
                let scale = u32::from_be_bytes(mp4_trim::get(r, mdhd.begin + 12)?);
                if ticks != u32::MAX { duration = frames(ticks.into(), rate, 1, scale); }
            } else if count >= 32 && mp4_trim::get::<1>(r, mdhd.begin)?[0] == 1 {
                let ticks = u64::from_be_bytes(mp4_trim::get(r, mdhd.begin + 24)?);
                let scale = u32::from_be_bytes(mp4_trim::get(r, mdhd.begin + 20)?);
                if ticks != u64::MAX { duration = frames(ticks, rate, 1, scale); }
            }
        }
        let total = match trims.get(id as usize).copied().flatten() {
            Some(mp4_trim::Trim::Samples { length, .. }) => Some(length),
            Some(mp4_trim::Trim::Edit { length, movie_rate, .. }) => frames(length, rate, 1, movie_rate),
            None => duration,
        }.filter(|&n| n != 0);
        let format = Format { rate, channels, channel_mask: mask,
            encoding: precision.map_or(Encoding::F32, |valid_bits| Encoding::S32 { valid_bits }) };
        // A movie can contain unrelated audio/video/cover data, so do not
        // mislabel whole-file bytes divided by duration as a stream bitrate.
        return Ok(Some(info(format, codec, total, None)));
    }
    Ok(None)
}
