//! MIDI rendering using a selected or system-installed General MIDI SF2.
use crate::{err, PcmSourceCodec};
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format, Media};
use rustysynth::{MidiFile, MidiFileSequencer, SoundFont, Synthesizer, SynthesizerSettings};
use std::{
    fs::{self, File},
    io::{self, ErrorKind, Read},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const RATE: u32 = 48_000;
const BLOCK: usize = 1024;
const MAX_MIDI: usize = 8 * 1024 * 1024;
const MAX_SF2: usize = 256 * 1024 * 1024;
const MAX_SECONDS: f64 = 6.0 * 3600.0;
type Font = (PathBuf, Arc<SoundFont>);
static SELECTED: Mutex<Option<Font>> = Mutex::new(None);
static DISCOVERED: Mutex<Option<Font>> = Mutex::new(None);

fn malformed(what: &str) -> io::Error {
    err(ErrorKind::InvalidData, what)
}
fn guarded<T>(f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .map_err(|_| malformed("invalid MIDI or SoundFont data"))?
}

/// Set a session-local SoundFont override; None selects the system default.
/// Validation and loading are blocking operations, not for the audio callback.
pub fn set_midi_soundfont(path: Option<PathBuf>) -> io::Result<()> {
    let font = path
        .map(|path| load(&path).map(|font| (path, font)))
        .transpose()?;
    *SELECTED
        .lock()
        .map_err(|_| io::Error::other("MIDI SoundFont lock poisoned"))? = font;
    Ok(())
}

/// Return the selected override or the currently discoverable system SF2.
pub fn midi_soundfont_path() -> Option<PathBuf> {
    SELECTED
        .lock()
        .ok()
        .and_then(|font| font.as_ref().map(|(p, _)| p.clone()))
        .or_else(|| discover().into_iter().next())
}

fn discover() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    #[cfg(target_os = "linux")]
    for directory in ["/usr/share/soundfonts", "/usr/share/sounds/sf2"] {
        if let Ok(entries) = fs::read_dir(directory) {
            candidates.extend(entries.flatten().take(1024).map(|e| e.path()).filter(|p| {
                p.extension().is_some_and(|x| x.eq_ignore_ascii_case("sf2")) && p.is_file()
            }));
        }
    }
    candidates.sort();
    candidates.dedup();
    candidates
}

fn system_font() -> io::Result<Arc<SoundFont>> {
    if let Some((_, font)) = SELECTED
        .lock()
        .map_err(|_| io::Error::other("MIDI SoundFont lock poisoned"))?
        .as_ref()
    {
        return Ok(Arc::clone(font));
    }
    let mut cache = DISCOVERED
        .lock()
        .map_err(|_| io::Error::other("MIDI SoundFont lock poisoned"))?;
    if let Some((_, font)) = cache.as_ref() {
        return Ok(Arc::clone(font));
    }
    for p in discover() {
        if let Ok(font) = load(&p) {
            *cache = Some((p, Arc::clone(&font)));
            return Ok(font);
        }
    }
    Err(err(
        ErrorKind::NotFound,
        "MIDI needs a readable .sf2 SoundFont; select one in Preferences",
    ))
}

fn load(path: &Path) -> io::Result<Arc<SoundFont>> {
    if !path.metadata()?.is_file() {
        return Err(err(
            ErrorKind::InvalidInput,
            "SoundFont must be a regular file",
        ));
    }
    let file = File::open(path)?;
    if file.metadata()?.len() > MAX_SF2 as u64 {
        return Err(err(ErrorKind::Unsupported, "SoundFont exceeds 256 MiB"));
    }
    let mut data = Vec::new();
    file.take(MAX_SF2 as u64 + 1).read_to_end(&mut data)?;
    if data.len() > MAX_SF2
        || data.get(..4) != Some(b"RIFF")
        || data.get(8..12) != Some(b"sfbk")
        || le32(&data[4..8]) != data.len() - 8
    {
        return Err(malformed("invalid or oversized SF2 RIFF container"));
    }
    // RustySynth allocates from declared lengths, so validate every RIFF
    // child before handing it the bytes, including nested SoundFont lists.
    fn check(mut bytes: &[u8], depth: usize) -> io::Result<()> {
        while !bytes.is_empty() {
            let (head, body) = bytes
                .split_at_checked(8)
                .ok_or_else(|| malformed("short SF2 chunk"))?;
            let n = le32(&head[4..8]);
            let item = body
                .get(..n)
                .ok_or_else(|| malformed("SF2 chunk exceeds its container"))?;
            if &head[..4] == b"LIST" {
                if depth != 0 || n < 4 {
                    return Err(malformed("invalid SF2 LIST"));
                }
                check(&item[4..], depth + 1)?;
            }
            bytes = body
                .get(n + n % 2..)
                .ok_or_else(|| malformed("missing SF2 chunk padding"))?;
        }
        Ok(())
    }
    check(&data[12..], 0)?;
    guarded(|| {
        SoundFont::new(&mut data.as_slice())
            .map(Arc::new)
            .map_err(io::Error::other)
    })
}

fn le32(bytes: &[u8]) -> usize {
    u32::from_le_bytes(bytes.try_into().unwrap()) as usize
}
fn be32(bytes: &[u8]) -> usize {
    u32::from_be_bytes(bytes.try_into().unwrap()) as usize
}

fn validate_midi(data: &[u8]) -> io::Result<()> {
    let (head, mut rest) = data
        .split_at_checked(14)
        .ok_or_else(|| malformed("short MIDI header"))?;
    let tracks = usize::from(u16::from_be_bytes([head[10], head[11]]));
    let resolution = u16::from_be_bytes([head[12], head[13]]);
    if head[..4] != *b"MThd"
        || be32(&head[4..8]) != 6
        || !matches!(head[8..10], [0, 0 | 1])
        || !(1..=64).contains(&tracks)
        || resolution == 0
        || resolution & 0x8000 != 0
    {
        return Err(malformed("unsupported MIDI header, track count, or timing"));
    }
    fn byte(data: &mut &[u8]) -> io::Result<u8> {
        let (&b, rest) = data
            .split_first()
            .ok_or_else(|| malformed("truncated MIDI event"))?;
        *data = rest;
        Ok(b)
    }
    fn var(data: &mut &[u8]) -> io::Result<usize> {
        let mut n = 0;
        for _ in 0..4 {
            let b = byte(data)?;
            n = n * 128 + usize::from(b & 127);
            if b & 128 == 0 {
                return Ok(n);
            }
        }
        Err(malformed("invalid MIDI variable integer"))
    }
    let mut budget = 250_000usize;
    for _ in 0..tracks {
        let (hdr, body) = rest
            .split_at_checked(8)
            .ok_or_else(|| malformed("short MIDI track header"))?;
        if hdr[..4] != *b"MTrk" {
            return Err(malformed("missing MIDI track"));
        }
        let (mut track, remaining) = body
            .split_at_checked(be32(&hdr[4..8]))
            .ok_or_else(|| malformed("MIDI track exceeds file"))?;
        rest = remaining;
        let (mut running, mut ticks) = (0u8, 0i32);
        loop {
            budget = budget
                .checked_sub(1)
                .ok_or_else(|| malformed("too many MIDI events"))?;
            ticks = ticks
                .checked_add(var(&mut track)? as i32)
                .ok_or_else(|| malformed("MIDI clock overflow"))?;
            let status = *track
                .first()
                .ok_or_else(|| malformed("MIDI track lacks end event"))?;
            let status = if status & 128 != 0 {
                byte(&mut track)?
            } else {
                running
            };
            let n = match status {
                0xff => {
                    running = 0;
                    let kind = byte(&mut track)?;
                    let size = var(&mut track)?;
                    if kind == 0x2f {
                        if size != 0 {
                            return Err(malformed("invalid MIDI end event"));
                        }
                        break;
                    }
                    if kind == 0x51 && (size != 3 || track.get(..3) == Some(&[0, 0, 0])) {
                        return Err(malformed("invalid MIDI tempo"));
                    }
                    size
                }
                0xf0 | 0xf7 => {
                    running = 0;
                    var(&mut track)?
                }
                0x80..=0xef => {
                    running = status;
                    let n = if matches!(status & 0xf0, 0xc0 | 0xd0) {
                        1
                    } else {
                        2
                    };
                    if track
                        .get(..n)
                        .is_none_or(|bytes| bytes.iter().any(|b| b & 128 != 0))
                    {
                        return Err(malformed("invalid MIDI channel data"));
                    }
                    n
                }
                _ => return Err(malformed("invalid MIDI status")),
            };
            track = track
                .get(n..)
                .ok_or_else(|| malformed("MIDI event exceeds track"))?;
        }
    }
    Ok(())
}

pub(super) fn open(source: Box<dyn Media>) -> io::Result<Box<dyn Decoder>> {
    let mut data = Vec::new();
    source.take(MAX_MIDI as u64 + 1).read_to_end(&mut data)?;
    if data.len() > MAX_MIDI {
        return Err(err(ErrorKind::Unsupported, "MIDI exceeds 8 MiB"));
    }
    validate_midi(&data)?;
    let (file, duration) = guarded(|| {
        let file = MidiFile::new(&mut data.as_slice()).map_err(io::Error::other)?;
        let length = file.get_length();
        Ok((Arc::new(file), length))
    })?;
    if !duration.is_finite() || !(0.0..=MAX_SECONDS).contains(&duration) {
        return Err(malformed("invalid or unsupported MIDI duration"));
    }
    let font = system_font()?;
    let player = guarded(|| {
        Synthesizer::new(&font, &SynthesizerSettings::new(RATE as i32))
            .map(MidiFileSequencer::new)
            .map_err(io::Error::other)
    })?;
    let mut decoder = Midi {
        file,
        player,
        frames: ((duration + 1.5) * f64::from(RATE)).ceil() as u64,
        position: 0,
        left: [0.0; BLOCK],
        right: [0.0; BLOCK],
    };
    guarded(|| {
        decoder.player.play(&decoder.file, false);
        Ok(())
    })?;
    Ok(Box::new(decoder))
}

struct Midi {
    file: Arc<MidiFile>,
    player: MidiFileSequencer,
    frames: u64,
    position: u64,
    left: [f32; BLOCK],
    right: [f32; BLOCK],
}
impl Midi {
    fn step(&mut self, n: usize) -> io::Result<()> {
        guarded(|| {
            self.player
                .render(&mut self.left[..n], &mut self.right[..n]);
            self.position += n as u64;
            Ok(())
        })
    }
}
impl Decoder for Midi {
    fn format(&self) -> Format {
        Format {
            rate: RATE,
            channels: 2,
            channel_mask: 3,
            encoding: Encoding::F32,
        }
    }
    fn source_codec(&self) -> Option<PcmSourceCodec> {
        Some(PcmSourceCodec::Midi)
    }
    fn position(&self) -> u64 {
        self.position
    }
    fn total_frames(&self) -> Option<u64> {
        Some(self.frames)
    }
    fn seek(&mut self, absolute: u64) -> io::Result<()> {
        if absolute > self.frames {
            return Err(err(ErrorKind::UnexpectedEof, "MIDI seek past end"));
        }
        if absolute < self.position {
            guarded(|| {
                self.player.play(&self.file, false);
                Ok(())
            })?;
            self.position = 0;
        }
        while absolute > self.position {
            self.step((absolute - self.position).min(BLOCK as u64) as usize)?;
        }
        Ok(())
    }
    fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
        let AudioMut::F32(out) = dst else {
            return Err(err(ErrorKind::InvalidInput, "MIDI requires float PCM"));
        };
        if out.len() < 2 {
            return Err(err(
                ErrorKind::InvalidInput,
                "MIDI buffer cannot hold one frame",
            ));
        }
        let n = (out.len() / 2)
            .min(BLOCK)
            .min((self.frames - self.position) as usize);
        self.step(n)?;
        for (i, frame) in out[..n * 2].chunks_exact_mut(2).enumerate() {
            frame.copy_from_slice(&[self.left[i], self.right[i]]);
        }
        Ok(n)
    }
}
