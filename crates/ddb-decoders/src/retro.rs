use crate::{err, PcmSourceCodec};
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format, Media};
use ddb_system_codecs::retro::{Game, Tracker, RATE};
use std::io::{self, ErrorKind, Read, SeekFrom};

const MAX_BYTES: usize = 64 * 1024 * 1024;
const BLOCK: usize = 8192;
#[derive(Clone, Copy)]
pub(super) enum Kind {
    Tracker,
    Game,
}

pub(super) fn kind(prefix: &[u8]) -> Option<Kind> {
    match prefix {
        [b'I', b'M', b'P', b'M', ..] | [b'E', b'x', b't', b'e', ..]
            if prefix.starts_with(b"IMPM") || prefix.starts_with(b"Extended Module: ") =>
        {
            Some(Kind::Tracker)
        }
        _ if prefix.get(44..48) == Some(b"SCRM") => Some(Kind::Tracker),
        _ if prefix.get(1080..1084).is_some_and(|tag| {
            matches!(
                tag,
                b"M.K." | b"M!K!" | b"M&K!" | b"N.T." | b"FLT4" | b"FLT8" | b"CD81" | b"OKTA"
            ) || tag[0].is_ascii_digit()
                && (&tag[1..] == b"CHN" || tag[1].is_ascii_digit() && &tag[2..] == b"CH")
        }) =>
        {
            Some(Kind::Tracker)
        }
        _ if [
            b"NESM".as_slice(),
            b"NSFE",
            b"SNES-SPC700 Sound File Data",
            b"Vgm ",
            b"GBS",
            b"SAP\r",
            b"SAP\n",
        ]
        .iter()
        .any(|sig| prefix.starts_with(sig)) =>
        {
            Some(Kind::Game)
        }
        _ => None,
    }
}

pub(super) fn inspect(source: &mut dyn Media) -> io::Result<Option<Kind>> {
    if !source.is_seekable() {
        return Ok(None);
    }
    let mut prefix = [0; 1084];
    let mut n = 0;
    while n < prefix.len() {
        let count = source.read(&mut prefix[n..])?;
        if count == 0 {
            break;
        }
        n += count;
    }
    source.seek(SeekFrom::Start(0))?;
    Ok(kind(&prefix[..n]))
}

fn payload(source: Box<dyn Media>) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    source.take(MAX_BYTES as u64 + 1).read_to_end(&mut data)?;
    if data.len() > MAX_BYTES {
        return Err(err(ErrorKind::Unsupported, "retro module exceeds 64 MiB"));
    }
    Ok(data)
}

/// Return the number of tracker/game subsongs without playing audio.
pub fn retro_subsongs(mut source: Box<dyn Media>) -> io::Result<u32> {
    let kind = inspect(source.as_mut())?
        .ok_or_else(|| err(ErrorKind::Unsupported, "not a retro audio source"))?;
    let data = payload(source)?;
    match kind {
        Kind::Tracker => Ok(Tracker::open(&data, 0)?.subsongs()),
        Kind::Game => Ok(Game::open(&data, 0)?.0.subsongs()),
    }
}

pub(super) fn open(
    source: Box<dyn Media>,
    kind: Kind,
    sub: Option<u32>,
) -> io::Result<Box<dyn Decoder>> {
    let data = payload(source)?;
    let subsong = sub.unwrap_or(0);
    let (synth, total) = match kind {
        Kind::Tracker => (
            Synth::Tracker(Tracker::open(&data, subsong)?, data, subsong),
            None,
        ),
        Kind::Game => {
            let (game, frames) = Game::open(&data, subsong)?;
            (Synth::Game(game), Some(frames))
        }
    };
    Ok(Box::new(Retro {
        synth,
        pos: 0,
        total,
        ints: Box::new([0; BLOCK]),
    }))
}
enum Synth {
    Tracker(Tracker, Vec<u8>, u32),
    Game(Game),
}
struct Retro {
    synth: Synth,
    pos: u64,
    total: Option<u64>,
    ints: Box<[i16; BLOCK]>,
}
impl Decoder for Retro {
    fn format(&self) -> Format {
        Format {
            rate: RATE as u32,
            channels: 2,
            channel_mask: 3,
            encoding: Encoding::F32,
        }
    }
    fn source_codec(&self) -> Option<PcmSourceCodec> {
        Some(match self.synth {
            Synth::Tracker(..) => PcmSourceCodec::Tracker,
            Synth::Game(_) => PcmSourceCodec::GameMusic,
        })
    }
    fn position(&self) -> u64 {
        self.pos
    }
    fn total_frames(&self) -> Option<u64> {
        self.total
    }
    fn seek(&mut self, absolute: u64) -> io::Result<()> {
        if self.total.is_some_and(|n| absolute > n) {
            return Err(err(ErrorKind::UnexpectedEof, "retro seek past end"));
        }
        match &mut self.synth {
            Synth::Tracker(tracker, data, subsong) => {
                if absolute < self.pos {
                    *tracker = Tracker::open(data, *subsong)?;
                    self.pos = 0;
                }
                let mut discard = [0.0; BLOCK];
                while self.pos < absolute {
                    let n = (absolute - self.pos).min((BLOCK / 2) as u64) as usize;
                    let actual = tracker.read(&mut discard[..n * 2]);
                    if actual == 0 {
                        return Err(err(ErrorKind::UnexpectedEof, "tracker seek past end"));
                    }
                    self.pos += actual as u64;
                }
            }
            Synth::Game(game) => {
                game.seek(absolute)?;
                self.pos = absolute;
            }
        }
        Ok(())
    }
    fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
        let AudioMut::F32(out) = dst else {
            return Err(err(
                ErrorKind::InvalidInput,
                "retro decoder requires float PCM",
            ));
        };
        if out.len() < 2 {
            return Err(err(
                ErrorKind::InvalidInput,
                "retro buffer cannot hold one frame",
            ));
        }
        let max = (out.len() / 2).min(BLOCK / 2) as u64;
        let max = self
            .total
            .map_or(max, |n| n.saturating_sub(self.pos).min(max)) as usize;
        if max == 0 {
            return Ok(0);
        }
        let written = match &mut self.synth {
            Synth::Tracker(tracker, ..) => tracker.read(&mut out[..max * 2]),
            Synth::Game(game) => {
                let n = game.read(&mut self.ints[..max * 2])?;
                for (o, i) in out.iter_mut().zip(&self.ints[..n * 2]) {
                    *o = f32::from(*i) / 32768.0;
                }
                n
            }
        };
        if written == 0 {
            self.total = Some(self.pos);
        }
        self.pos += written as u64;
        Ok(written)
    }
}
