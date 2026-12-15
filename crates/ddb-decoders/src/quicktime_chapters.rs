//! Bounded QuickTime text chapter tables on verified MP4 timelines.

pub(super) mod aac;

use crate::{
    chapters::{validate, Chapter},
    err,
    mp4_trim::{children, get, Atom},
};
use ddb_plugin_api::Media;
use std::{
    collections::HashSet,
    io::{self, ErrorKind, SeekFrom},
    time::Duration,
};

const MAX_ENTRIES: usize = 1024;
const MAX_TEXT_SAMPLE_BYTES: u32 = 16 * 1024;

fn bad(message: &'static str) -> io::Error {
    err(ErrorKind::InvalidData, message)
}
fn unsupported(message: &'static str) -> io::Error {
    err(ErrorKind::Unsupported, message)
}

pub(super) fn bytes<const N: usize>(r: &mut dyn Media, a: Atom, at: u64) -> io::Result<[u8; N]> {
    if at > a.end - a.begin || N as u64 > a.end - a.begin - at {
        return Err(bad("short QuickTime chapter atom"));
    }
    get(r, a.begin + at)
}

pub(super) fn boxes(r: &mut dyn Media, a: Atom) -> io::Result<Vec<Atom>> {
    children(r, a.begin, a.end)
}

pub(super) fn find(atoms: &[Atom], id: &[u8; 4]) -> io::Result<Option<Atom>> {
    let mut found = atoms.iter().filter(|a| &a.id == id).copied();
    let one = found.next();
    if found.next().is_some() {
        return Err(bad("duplicate QuickTime chapter atom"));
    }
    Ok(one)
}

pub(super) fn require(atoms: &[Atom], id: &[u8; 4]) -> io::Result<Atom> {
    find(atoms, id)?.ok_or_else(|| unsupported("missing required QuickTime chapter atom"))
}

pub(super) fn read(
    r: &mut dyn Media,
    movie: Atom,
    file: &[Atom],
    stream: Option<u32>,
) -> io::Result<Vec<Chapter>> {
    if movie.end - movie.begin > 16 * 1024 * 1024 {
        return Err(unsupported(
            "QuickTime chapter movie atom exceeds the verification budget",
        ));
    }
    let tree = boxes(r, movie)?;
    let mut tracks = Vec::new();
    for &track in tree.iter().filter(|a| &a.id == b"trak") {
        if tracks.len() >= 64 {
            return Err(unsupported("too many QuickTime chapter tracks"));
        }
        tracks.push(boxes(r, track)?);
    }
    let mut association = None;
    for (index, track) in tracks.iter().enumerate() {
        if let Some(tref) = find(track, b"tref")? {
            if let Some(chap) = find(&boxes(r, tref)?, b"chap")? {
                if association.is_some() || chap.end - chap.begin != 4 {
                    return Err(unsupported("multiple QuickTime chapter associations"));
                }
                association = Some((index, u32::from_be_bytes(bytes(r, chap, 0)?)));
            }
        }
    }
    let Some((selected, target_id)) = association else {
        return Ok(Vec::new());
    };
    if target_id == 0
        || file.iter().any(|a| &a.id == b"moof")
        || find(file, b"moov")?.is_none()
        || find(&tree, b"mvex")?.is_some()
        || bytes::<4>(r, require(file, b"ftyp")?, 0)? == *b"qt  "
    {
        return Err(unsupported(
            "QuickTime text chapters require a local, non-fragmented MP4",
        ));
    }
    if stream.is_some_and(|id| id as usize != selected) {
        return Err(unsupported(
            "selected audio has no matching QuickTime chapter track",
        ));
    }
    let movie_rate = clock(r, require(&tree, b"mvhd")?)?.0;
    let (mut audio, mut text, mut sound_tracks) = (None, None, 0);
    let mut ids = HashSet::new();
    for (index, track) in tracks.iter().enumerate() {
        let tkhd = require(track, b"tkhd")?;
        let header = bytes::<4>(r, tkhd, 0)?;
        let id_at = match header[0] {
            0 => 12,
            1 => 20,
            _ => return Err(unsupported("QuickTime chapter track header version")),
        };
        let id = u32::from_be_bytes(bytes(r, tkhd, id_at)?);
        if id == 0 || !ids.insert(id) {
            return Err(bad("duplicate or missing QuickTime chapter track ID"));
        }
        let mdia = boxes(r, require(track, b"mdia")?)?;
        let handler = bytes::<4>(r, require(&mdia, b"hdlr")?, 8)?;
        if handler == *b"soun" {
            sound_tracks += 1;
        }
        if index == selected || id == target_id {
            let media = TrackMedia::read(r, track, &mdia, movie_rate)?;
            if index == selected {
                if handler != *b"soun" || header[3] & 1 == 0 || id == target_id {
                    return Err(unsupported(
                        "QuickTime chapters are not attached to enabled audio",
                    ));
                }
                if media.kind != *b"alac" {
                    return Err(unsupported(
                        "exact QuickTime chapter playback requires native ALAC",
                    ));
                }
                // Version-zero audio sample entry with its ALAC cookie in
                // a local child box. Cross-check both rates used by demux
                // and codec before converting text timestamps to PCM.
                if bytes::<2>(r, media.description, 8)? != [0, 0] {
                    return Err(unsupported(
                        "unknown QuickTime ALAC sample description version",
                    ));
                }
                let pcm_rate = u32::from_be_bytes(bytes(r, media.description, 24)?);
                let config = children(r, media.description.begin + 28, media.description.end)?;
                let config = require(&config, b"alac")?;
                let config_rate = match config.end - config.begin {
                    24 => u32::from_be_bytes(bytes(r, config, 20)?),
                    28 if bytes::<4>(r, config, 0)? == [0; 4] => {
                        u32::from_be_bytes(bytes(r, config, 24)?)
                    }
                    _ => return Err(unsupported("unknown QuickTime ALAC configuration")),
                };
                if pcm_rate & 0xffff != 0
                    || media.rate != pcm_rate >> 16
                    || media.rate != config_rate
                {
                    return Err(unsupported("QuickTime ALAC media clock differs from PCM"));
                }
                audio = Some(media);
            } else if id == target_id {
                if handler != *b"text" || media.kind != *b"text" {
                    return Err(unsupported(
                        "QuickTime chapter track is not plain timed text",
                    ));
                }
                text = Some(media);
            }
        }
    }
    if stream.is_none() && sound_tracks != 1 {
        return Err(unsupported(
            "choose the associated audio stream for QuickTime chapters",
        ));
    }
    let audio = audio.ok_or_else(|| unsupported("missing QuickTime chapter audio track"))?;
    let text =
        text.ok_or_else(|| unsupported("missing associated QuickTime chapter text track"))?;
    if u128::from(text.duration) * u128::from(audio.rate)
        > u128::from(audio.duration) * u128::from(text.rate)
    {
        return Err(unsupported(
            "QuickTime chapter timeline exceeds the audio track",
        ));
    }
    let media_data = file
        .iter()
        .filter(|a| &a.id == b"mdat")
        .copied()
        .collect::<Vec<_>>();
    text_chapters(r, &text, audio.rate, &media_data)
}

struct TrackMedia {
    table: Vec<Atom>,
    description: Atom,
    kind: [u8; 4],
    rate: u32,
    duration: u64,
}

impl TrackMedia {
    fn read(r: &mut dyn Media, track: &[Atom], mdia: &[Atom], movie_rate: u32) -> io::Result<Self> {
        let (rate, duration) = clock(r, require(mdia, b"mdhd")?)?;
        if let Some(edts) = find(track, b"edts")? {
            let edit = require(&boxes(r, edts)?, b"elst")?;
            let header = bytes::<8>(r, edit, 0)?;
            let length = match (header, edit.end - edit.begin) {
                ([0, 0, 0, 0, 0, 0, 0, 1], 20)
                    if bytes::<8>(r, edit, 12)? == [0, 0, 0, 0, 0, 1, 0, 0] =>
                {
                    u64::from(u32::from_be_bytes(bytes(r, edit, 8)?))
                }
                ([1, 0, 0, 0, 0, 0, 0, 1], 28)
                    if bytes::<12>(r, edit, 16)? == [0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0] =>
                {
                    u64::from_be_bytes(bytes(r, edit, 8)?)
                }
                _ => {
                    return Err(unsupported(
                        "QuickTime chapter edit list is not an identity edit",
                    ))
                }
            };
            let delta = (u128::from(length) * u128::from(rate))
                .abs_diff(u128::from(duration) * u128::from(movie_rate));
            if length == 0 || delta >= u128::from(rate) {
                return Err(unsupported(
                    "QuickTime chapter edit changes the media duration",
                ));
            }
        }
        let minf = boxes(r, require(mdia, b"minf")?)?;
        let dref = require(&boxes(r, require(&minf, b"dinf")?)?, b"dref")?;
        if bytes::<8>(r, dref, 0)? != [0, 0, 0, 0, 0, 0, 0, 1] {
            return Err(unsupported(
                "QuickTime chapter data reference is not self-contained",
            ));
        }
        let entries = children(r, dref.begin + 8, dref.end)?;
        if entries.len() != 1
            || entries[0].id != *b"url "
            || entries[0].end - entries[0].begin != 4
            || bytes::<4>(r, entries[0], 0)? != [0, 0, 0, 1]
        {
            return Err(unsupported(
                "external QuickTime chapter media is not supported",
            ));
        }
        let table = boxes(r, require(&minf, b"stbl")?)?;
        if find(&table, b"ctts")?.is_some() {
            return Err(unsupported(
                "QuickTime chapter composition offsets are not supported",
            ));
        }
        let stsd = require(&table, b"stsd")?;
        if bytes::<8>(r, stsd, 0)? != [0, 0, 0, 0, 0, 0, 0, 1] {
            return Err(unsupported(
                "multiple QuickTime chapter sample descriptions",
            ));
        }
        let entries = children(r, stsd.begin + 8, stsd.end)?;
        if entries.len() != 1 || bytes::<2>(r, entries[0], 6)? != [0, 1] {
            return Err(unsupported(
                "unknown QuickTime chapter sample data reference",
            ));
        }
        Ok(Self {
            table,
            description: entries[0],
            kind: entries[0].id,
            rate,
            duration,
        })
    }
}

pub(super) fn clock(r: &mut dyn Media, a: Atom) -> io::Result<(u32, u64)> {
    let (rate, duration) = match bytes::<1>(r, a, 0)?[0] {
        0 => (
            u32::from_be_bytes(bytes(r, a, 12)?),
            u64::from(u32::from_be_bytes(bytes(r, a, 16)?)),
        ),
        1 => (
            u32::from_be_bytes(bytes(r, a, 20)?),
            u64::from_be_bytes(bytes(r, a, 24)?),
        ),
        _ => return Err(unsupported("unknown QuickTime chapter media clock")),
    };
    if rate == 0 || duration == 0 || duration == u64::MAX || duration == u64::from(u32::MAX) {
        return Err(bad("invalid QuickTime chapter media clock"));
    }
    Ok((rate, duration))
}

fn table<const N: usize>(r: &mut dyn Media, a: Atom) -> io::Result<Vec<[u8; N]>> {
    let header = bytes::<8>(r, a, 0)?;
    let n = u32::from_be_bytes(header[4..].try_into().unwrap()) as usize;
    if header[..4] != [0; 4]
        || !(1..=MAX_ENTRIES).contains(&n)
        || a.end - a.begin != (8 + n * N) as u64
    {
        return Err(bad("invalid or oversized QuickTime chapter sample table"));
    }
    (0..n).map(|i| bytes(r, a, (8 + i * N) as u64)).collect()
}

fn sizes(r: &mut dyn Media, a: Atom, max: usize) -> io::Result<Vec<u32>> {
    let header = bytes::<12>(r, a, 0)?;
    let common = u32::from_be_bytes(header[4..8].try_into().unwrap());
    let n = u32::from_be_bytes(header[8..].try_into().unwrap()) as usize;
    if header[..4] != [0; 4] || !(1..=max).contains(&n) {
        return Err(bad("invalid or oversized QuickTime chapter size table"));
    }
    let length = if common == 0 { 12 + n * 4 } else { 12 };
    if a.end - a.begin != length as u64 {
        return Err(bad("invalid QuickTime chapter size table length"));
    }
    if common != 0 {
        return Ok(vec![common; n]);
    }
    (0..n)
        .map(|i| bytes(r, a, (12 + i * 4) as u64).map(u32::from_be_bytes))
        .collect()
}

fn text_chapters(
    r: &mut dyn Media,
    text: &TrackMedia,
    audio_rate: u32,
    mdat: &[Atom],
) -> io::Result<Vec<Chapter>> {
    let atoms = &text.table;
    let sizes = sizes(r, require(atoms, b"stsz")?, MAX_ENTRIES)?;
    let times = table::<8>(r, require(atoms, b"stts")?)?;
    let map = table::<12>(r, require(atoms, b"stsc")?)?
        .into_iter()
        .map(|b| {
            (
                u32::from_be_bytes(b[..4].try_into().unwrap()) as usize,
                u32::from_be_bytes(b[4..8].try_into().unwrap()) as usize,
                u32::from_be_bytes(b[8..].try_into().unwrap()),
            )
        })
        .collect::<Vec<_>>();
    let offsets = match (find(atoms, b"stco")?, find(atoms, b"co64")?) {
        (Some(a), None) => table::<4>(r, a)?
            .into_iter()
            .map(|b| u64::from(u32::from_be_bytes(b)))
            .collect::<Vec<_>>(),
        (None, Some(a)) => table::<8>(r, a)?
            .into_iter()
            .map(u64::from_be_bytes)
            .collect(),
        _ => return Err(bad("missing or ambiguous QuickTime chapter chunk offsets")),
    };
    if map[0].0 != 1
        || map.windows(2).any(|w| w[0].0 >= w[1].0)
        || map.iter().any(|&(first, count, desc)| {
            first > offsets.len() || count == 0 || count > sizes.len() || desc != 1
        })
    {
        return Err(bad("invalid QuickTime chapter sample-to-chunk table"));
    }
    let mut durations = Vec::with_capacity(sizes.len());
    for b in times {
        let count = u32::from_be_bytes(b[..4].try_into().unwrap()) as usize;
        let duration = u32::from_be_bytes(b[4..].try_into().unwrap());
        if count == 0 || count > sizes.len() - durations.len() || duration == 0 {
            return Err(bad("invalid QuickTime chapter sample duration"));
        }
        durations.resize(durations.len() + count, u64::from(duration));
    }
    if durations.len() != sizes.len() || durations.iter().sum::<u64>() != text.duration {
        return Err(bad(
            "QuickTime chapter time table does not match media duration",
        ));
    }

    let mut chapter = Vec::with_capacity(sizes.len());
    let mut spans = Vec::with_capacity(offsets.len());
    let (mut run, mut ticks) = (0, 0);
    for (i, pos) in offsets.into_iter().enumerate() {
        if map.get(run + 1).is_some_and(|next| next.0 == i + 1) {
            run += 1;
        }
        let mut at = pos;
        for _ in 0..map[run].1 {
            let index = chapter.len();
            let &n = sizes
                .get(index)
                .ok_or_else(|| bad("too many QuickTime chapter samples in chunks"))?;
            let stop = at
                .checked_add(u64::from(n))
                .filter(|&end| mdat.iter().any(|a| a.begin <= at && end <= a.end))
                .ok_or_else(|| bad("QuickTime chapter sample is outside media data"))?;
            let title = title(r, at, n)?;
            let start = time(ticks, text.rate, audio_rate)?;
            ticks += durations[index];
            chapter.push(Chapter {
                title,
                start,
                end: Some(time(ticks, text.rate, audio_rate)?),
            });
            at = stop;
        }
        spans.push((pos, at));
    }
    spans.sort_unstable();
    if chapter.len() != sizes.len() || spans.windows(2).any(|w| w[0].1 > w[1].0) {
        return Err(bad("incomplete or overlapping QuickTime chapter chunks"));
    }
    validate(&chapter)?;
    Ok(chapter)
}

fn time(ticks: u64, scale: u32, pcm_rate: u32) -> io::Result<Duration> {
    let scale = u128::from(scale);
    let tick = u128::from(ticks);
    let nanos = (tick * 1_000_000_000 + scale / 2) / scale;
    let rate = u128::from(pcm_rate);
    if (tick * rate + scale / 2) / scale != (nanos * rate + 500_000_000) / 1_000_000_000 {
        return Err(unsupported(
            "QuickTime chapter clock cannot represent the exact PCM boundary",
        ));
    }
    let secs =
        u64::try_from(nanos / 1_000_000_000).map_err(|_| bad("QuickTime chapter time overflow"))?;
    Ok(Duration::new(secs, (nanos % 1_000_000_000) as u32))
}

fn title(r: &mut dyn Media, at: u64, count: u32) -> io::Result<String> {
    if !(2..=MAX_TEXT_SAMPLE_BYTES).contains(&count) {
        return Err(bad("invalid QuickTime chapter text sample size"));
    }
    let mut data = vec![0; count as usize];
    r.seek(SeekFrom::Start(at))?;
    r.read_exact(&mut data)?;
    let count = usize::from(u16::from_be_bytes(data[..2].try_into().unwrap()));
    let (text, extension) = data[2..]
        .split_at_checked(count)
        .ok_or_else(|| bad("short QuickTime chapter title"))?;
    if !extension.is_empty() && extension != b"\x00\x00\x00\x0cencd\x00\x00\x01\x00" {
        return Err(unsupported("unsupported QuickTime chapter text extension"));
    }
    let title = std::str::from_utf8(text)
        .ok()
        .filter(|title| !title.contains('\0'))
        .ok_or_else(|| unsupported("QuickTime chapter title is not UTF-8"))?;
    Ok(title.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rational_clock_refuses_nanosecond_rounding_that_shifts_a_pcm_boundary() {
        assert_eq!(
            time(59_311, 48_000, 48_000).unwrap().as_nanos(),
            1_235_645_833
        );
        assert_eq!(time(5, 1000, 44_100).unwrap(), Duration::from_millis(5));
        // Exactly 2.5 PCM frames; the closest nanosecond is below the
        // half-frame, which changes the common round-to-nearest result.
        assert_eq!(
            time(5, 88_200, 44_100).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
    }
}
