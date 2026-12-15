//! Presentation trimming for the single-edit form common in gapless M4A.
use ddb_plugin_api::{AudioMut, Decoder, Format, Media};
use std::io::{self, ErrorKind, SeekFrom};

#[derive(Clone, Copy)]
pub(super) struct Atom {
    pub id: [u8; 4],
    pub begin: u64,
    pub end: u64,
}
fn bad(message: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}
pub(super) fn get<const N: usize>(r: &mut dyn Media, n: u64) -> io::Result<[u8; N]> {
    r.seek(SeekFrom::Start(n))?;
    let mut b = [0; N];
    r.read_exact(&mut b)?;
    Ok(b)
}
fn atom(r: &mut dyn Media, at: u64, limit: u64) -> io::Result<Atom> {
    let raw = get::<8>(r, at)?;
    let size = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
    let (size, skip) = match size {
        0 => (limit - at, 8),
        1 if limit - at >= 16 => (u64::from_be_bytes(get(r, at + 8)?), 16),
        1 => return Err(bad("short MP4 extended atom header")),
        _ => (u64::from(size), 8),
    };
    let end = at
        .checked_add(size)
        .filter(|&p| p <= limit && size >= skip)
        .ok_or_else(|| bad("invalid MP4 atom bounds"))?;
    Ok(Atom {
        id: [raw[4], raw[5], raw[6], raw[7]],
        begin: at + skip,
        end,
    })
}
pub(super) fn children(r: &mut dyn Media, mut at: u64, end: u64) -> io::Result<Vec<Atom>> {
    let mut output = Vec::new();
    while at < end {
        if end - at < 8 || output.len() >= 65_536 {
            return Err(bad("invalid MP4 atom count"));
        }
        let a = atom(r, at, end)?;
        at = a.end;
        output.push(a);
    }
    Ok(output)
}
pub(super) fn first(r: &mut dyn Media, parent: Atom, id: &[u8; 4]) -> io::Result<Option<Atom>> {
    Ok(children(r, parent.begin, parent.end)?
        .into_iter()
        .find(|a| &a.id == id))
}

#[derive(Clone, Copy)]
pub(crate) enum Trim {
    Edit {
        start: u64,
        length: u64,
        movie_rate: u32,
    },
    Samples {
        start: u64,
        length: u64,
    },
}

pub(crate) fn inspect(r: &mut dyn Media) -> io::Result<Vec<Option<Trim>>> {
    let Some(size) = r.byte_len().filter(|&n| n >= 8) else {
        return Ok(Vec::new());
    };
    if !r.is_seekable() {
        return Ok(Vec::new());
    }
    let result = (|| {
        let head = get::<8>(r, 0)?;
        if &head[4..] != b"ftyp" {
            return Ok(Vec::new());
        }
        let Some(movie) = children(r, 0, size)?.into_iter().find(|a| &a.id == b"moov") else {
            return Ok(Vec::new());
        };
        let Some(header) = first(r, movie, b"mvhd")? else {
            return Ok(Vec::new());
        };
        let at = match get::<1>(r, header.begin)?[0] {
            0 => 12,
            1 => 20,
            _ => return Ok(Vec::new()),
        };
        if header.end - header.begin < at + 4 {
            return Ok(Vec::new());
        }
        let movie_rate = u32::from_be_bytes(get(r, header.begin + at)?);
        let tracks = children(r, movie.begin, movie.end)?
            .into_iter()
            .filter(|a| &a.id == b"trak")
            .collect::<Vec<_>>();
        let single = if tracks.len() == 1 {
            smpb(r, movie)?
        } else {
            None
        };
        tracks
            .into_iter()
            .map(|a| {
                if single.is_some() {
                    return Ok(single);
                }
                let Some(edts) = first(r, a, b"edts")? else {
                    return Ok(None);
                };
                let Some(elst) = first(r, edts, b"elst")? else {
                    return Ok(None);
                };
                if elst.end - elst.begin < 20 || movie_rate == 0 {
                    return Ok(None);
                }
                let flags = get::<8>(r, elst.begin)?;
                if flags[4..] != [0, 0, 0, 1] {
                    return Ok(None);
                }
                let (length, start, speed) = match flags[0] {
                    0 => {
                        let b = get::<12>(r, elst.begin + 8)?;
                        (
                            u64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]])),
                            i64::from(i32::from_be_bytes([b[4], b[5], b[6], b[7]])),
                            [b[8], b[9], b[10], b[11]],
                        )
                    }
                    1 if elst.end - elst.begin >= 28 => (
                        u64::from_be_bytes(get(r, elst.begin + 8)?),
                        i64::from_be_bytes(get(r, elst.begin + 16)?),
                        get(r, elst.begin + 24)?,
                    ),
                    _ => return Ok(None),
                };
                Ok(
                    (start >= 0 && length != 0 && speed == [0, 1, 0, 0]).then_some(Trim::Edit {
                        start: start as u64,
                        length,
                        movie_rate,
                    }),
                )
            })
            .collect()
    })();
    r.seek(SeekFrom::Start(0))?;
    result
}

fn smpb(r: &mut dyn Media, movie: Atom) -> io::Result<Option<Trim>> {
    let meta = if let Some(udta) = first(r, movie, b"udta")? {
        first(r, udta, b"meta")?
    } else {
        None
    };
    let Some(meta) = meta.filter(|a| a.end - a.begin >= 4) else {
        return Ok(None);
    };
    let meta = Atom {
        begin: meta.begin + 4,
        ..meta
    };
    let Some(list) = first(r, meta, b"ilst")? else {
        return Ok(None);
    };
    for tag in children(r, list.begin, list.end)?
        .into_iter()
        .filter(|a| &a.id == b"----")
    {
        let Some(name) = first(r, tag, b"name")?.filter(|a| a.end - a.begin == 12) else {
            continue;
        };
        if get::<8>(r, name.begin + 4)? != *b"iTunSMPB" {
            continue;
        }
        let Some(data) = first(r, tag, b"data")?.filter(|a| (9..=512).contains(&(a.end - a.begin)))
        else {
            continue;
        };
        let mut b = vec![0; (data.end - data.begin - 8) as usize];
        r.seek(SeekFrom::Start(data.begin + 8))?;
        r.read_exact(&mut b)?;
        let Some((start, length)) = parse_smpb(&b) else {
            continue;
        };
        return Ok(Some(Trim::Samples { start, length }));
    }
    Ok(None)
}

fn parse_smpb(data: &[u8]) -> Option<(u64, u64)> {
    let text = std::str::from_utf8(data).ok()?.trim_end_matches('\0');
    let mut fields = text.split_ascii_whitespace().skip(1);
    let start = u64::from_str_radix(fields.next()?, 16).ok()?;
    let _padding = u64::from_str_radix(fields.next()?, 16).ok()?;
    let length = u64::from_str_radix(fields.next()?, 16).ok()?;
    if start > 48_000 || length == 0 {
        return None;
    }
    Some((start, length))
}

pub(crate) struct Trimmed {
    pub inner: Box<dyn Decoder>,
    pub start: u64,
    pub length: u64,
}
impl Decoder for Trimmed {
    fn format(&self) -> Format {
        self.inner.format()
    }
    fn total_frames(&self) -> Option<u64> {
        Some(self.length)
    }
    fn position(&self) -> u64 {
        self.inner.position().saturating_sub(self.start)
    }
    fn seek(&mut self, pos: u64) -> io::Result<()> {
        if pos > self.length {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "seek outside MP4 presentation interval",
            ));
        }
        self.inner.seek(self.start + pos)
    }
    fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
        let remaining = self.length.saturating_sub(self.position());
        if remaining == 0 {
            return Ok(0);
        }
        let ch = usize::from(self.format().channels);
        fn limit<T>(b: &mut [T], frames: u64, channels: usize) -> &mut [T] {
            let n = (frames.min((b.len() / channels) as u64) as usize) * channels;
            &mut b[..n]
        }
        let dst = match dst {
            AudioMut::F32(b) => AudioMut::F32(limit(b, remaining, ch)),
            AudioMut::S32(b) => AudioMut::S32(limit(b, remaining, ch)),
            AudioMut::Dsd(_) => {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "MP4 trimming requires PCM",
                ))
            }
        };
        self.inner.read(dst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn itunes_delay_and_audible_length_take_precedence_over_padding() {
        assert_eq!(
            parse_smpb(b" 00000000 00000840 00000210 000000000002AF10 00000000\0"),
            Some((2112, 175_888))
        );
        assert!(parse_smpb(b"00 ffffffffffffffff 00 00").is_none());
    }
}
