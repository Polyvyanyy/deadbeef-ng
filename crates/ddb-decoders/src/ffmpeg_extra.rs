//! Optional local-file fallback using the distribution's ffmpeg and ffprobe
//! executables. This backend does not provide native DSD or network input.
use crate::err;
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format};
use std::{
    fs::File,
    io::{self, ErrorKind, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

#[cfg(target_os = "linux")]
pub use crate::ffmpeg_opus::{
    local_opus_chapters, local_opus_chapters_with_cancel, open_local_opus, open_local_opus_chapter,
    open_local_opus_chapter_with_cancel, OPUS_SEEK_MAX_FRAMES,
};

#[cfg(not(target_os = "linux"))]
pub const OPUS_SEEK_MAX_FRAMES: u64 = 30 * 48_000;

/// The verified descriptor-pinned helper is available only on Linux.
#[cfg(not(target_os = "linux"))]
pub fn open_local_opus(_path: &Path, _serial: Option<u32>) -> io::Result<Box<dyn Decoder>> {
    Err(err(
        ErrorKind::Unsupported,
        "verified local Opus requires Linux",
    ))
}

/// Chapters verified against the complete local Ogg Opus link and an actual
/// cold decode. The frame clock is 48 kHz after pre-skip and EOS trim.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpusChapterLayout {
    pub serial: u32,
    pub total_frames: u64,
    pub ranges: Vec<crate::ChapterRange>,
}

/// The verified descriptor-pinned helper is available only on Linux.
#[cfg(not(target_os = "linux"))]
pub fn local_opus_chapters(
    _path: &Path,
    _serial: Option<u32>,
) -> io::Result<Option<OpusChapterLayout>> {
    Err(err(
        ErrorKind::Unsupported,
        "verified local Opus requires Linux",
    ))
}

/// The verified descriptor-pinned helper is available only on Linux.
#[cfg(not(target_os = "linux"))]
pub fn open_local_opus_chapter(
    _path: &Path,
    _serial: u32,
    _expected: ddb_plugin_api::TrackRange,
) -> io::Result<Box<dyn Decoder>> {
    Err(err(
        ErrorKind::Unsupported,
        "verified local Opus requires Linux",
    ))
}

/// The verified descriptor-pinned helper is available only on Linux.
#[cfg(not(target_os = "linux"))]
pub fn local_opus_chapters_with_cancel(
    path: &Path,
    serial: Option<u32>,
    _cancel: &std::sync::atomic::AtomicBool,
) -> io::Result<Option<OpusChapterLayout>> {
    local_opus_chapters(path, serial)
}

/// The verified descriptor-pinned helper is available only on Linux.
#[cfg(not(target_os = "linux"))]
pub fn open_local_opus_chapter_with_cancel(
    path: &Path,
    serial: u32,
    expected: ddb_plugin_api::TrackRange,
    _cancel: &std::sync::atomic::AtomicBool,
) -> io::Result<Box<dyn Decoder>> {
    open_local_opus_chapter(path, serial, expected)
}

fn local_demuxer(path: &Path) -> io::Result<&'static str> {
    let mut b = [0; 16];
    File::open(path)?.read_exact(&mut b)?;
    let kind = match &b {
        [b'w', b'v', b'p', b'k', ..] => "wv",
        [b'O', b'g', b'g', b'S', ..] => "ogg",
        [b'M', b'P', b'+', ..] => "mpc",
        [b'M', b'P', b'C', b'K', ..] => "mpc8",
        [b'M', b'A', b'C', b' ', ..] => "ape",
        [b'T', b'T', b'A', b'1', ..] => "tta",
        [0x1a, 0x45, 0xdf, 0xa3, ..] => "matroska",
        [0x30, 0x26, 0xb2, 0x75, 0x8e, 0x66, 0xcf, 0x11, ..] => "asf",
        [_, _, _, _, b'f', b't', b'y', b'p', ..] => "mov",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'A', b'V', b'E', ..] => "wav",
        _ => {
            return Err(err(
                ErrorKind::Unsupported,
                "not a supported local FFmpeg container",
            ))
        }
    };
    Ok(kind)
}

fn child(bin: &str) -> Command {
    let mut cmd = Command::new(bin);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    cmd
}

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn required_stdio(process: &mut Process) -> io::Result<&mut std::process::ChildStdout> {
    process
        .0
        .stdout
        .as_mut()
        .ok_or_else(|| io::Error::other("audio subprocess has no output pipe"))
}

fn probe(path: &Path, demux: &str, stream: Option<u32>) -> io::Result<(u32, Format)> {
    let mut proc = Process(
        child("ffprobe")
            .args([
                "-v",
                "error",
                "-protocol_whitelist",
                "file,pipe",
                "-probesize",
                "1048576",
                "-analyzeduration",
                "2000000",
                "-f",
                demux,
                "-select_streams",
                "a",
                "-show_entries",
                "stream=index,codec_name,sample_rate,channels,channel_layout,bits_per_raw_sample",
                "-of",
                "compact=p=0:nk=0",
                "-i",
            ])
            .arg(path)
            .spawn()?,
    );
    let mut bytes = Vec::new();
    required_stdio(&mut proc)?
        .take(65_537)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 65_536 {
        return Err(err(
            ErrorKind::InvalidData,
            "FFmpeg audio description is too large",
        ));
    }
    if !proc.0.wait()?.success() {
        return Err(err(
            ErrorKind::Unsupported,
            "ffprobe could not read this audio container",
        ));
    }
    let data = std::str::from_utf8(&bytes)
        .map_err(|_| err(ErrorKind::InvalidData, "invalid ffprobe output"))?;
    for line in data.lines() {
        let (mut id, mut rate, mut channels, mut layout, mut codec, mut bits) =
            (None, None, None, "", "", None);
        for item in line.split('|') {
            if let Some((key, value)) = item.split_once('=') {
                match key {
                    "index" => id = value.parse::<u32>().ok(),
                    "sample_rate" => rate = value.parse::<u32>().ok(),
                    "channels" => channels = value.parse::<u16>().ok(),
                    "channel_layout" => layout = value,
                    "codec_name" => codec = value,
                    "bits_per_raw_sample" => bits = value.parse::<u8>().ok(),
                    _ => {}
                }
            }
        }
        let (Some(id), Some(rate), Some(channels)) = (id, rate, channels) else {
            continue;
        };
        if stream.is_some_and(|wanted| wanted != id) {
            continue;
        }
        if !(1..=32).contains(&channels) || !(1..=1_536_000).contains(&rate) {
            return Err(err(
                ErrorKind::Unsupported,
                "FFmpeg stream has unsupported dimensions",
            ));
        }
        let channel_mask = match (layout, channels) {
            ("mono", 1) => 4,
            ("stereo", 2) => 3,
            ("5.1", 6) => 0x3f,
            ("5.1(side)", 6) => 0x60f,
            ("7.1", 8) => 0x63f,
            _ => 0,
        };
        let int = matches!(
            codec,
            "flac" | "alac" | "ape" | "tta" | "wavpack" | "wmalossless"
        ) || codec.starts_with("pcm_s");
        let encoding = if int {
            Encoding::S32 {
                valid_bits: bits.filter(|&n| (1..=32).contains(&n)).unwrap_or(32),
            }
        } else {
            Encoding::F32
        };
        return Ok((
            id,
            Format {
                rate,
                channels,
                channel_mask,
                encoding,
            },
        ));
    }
    Err(err(
        ErrorKind::Unsupported,
        "ffprobe did not find the requested audio stream",
    ))
}

/// Use after the native registry fails. Input must be a regular local file of
/// a known binary container. Output is PCM and seeking replays from the start.
pub fn open_local(path: &Path, stream: Option<u32>) -> io::Result<Box<dyn Decoder>> {
    let path = path.canonicalize()?;
    if !path.metadata()?.is_file() {
        return Err(err(
            ErrorKind::InvalidInput,
            "FFmpeg fallback requires a regular file",
        ));
    }
    let demux = local_demuxer(&path)?;
    let (id, format) = probe(&path, demux, stream)?;
    let proc = decode(&path, demux, id, format.encoding)?;
    Ok(Box::new(Ffmpeg {
        path,
        demux,
        id,
        format,
        proc,
        pos: 0,
        eof: false,
        buf: Vec::new(),
    }))
}

fn decode(path: &Path, demux: &str, id: u32, encoding: Encoding) -> io::Result<Process> {
    let (fmt, codec) = if encoding == Encoding::F32 {
        ("f32le", "pcm_f32le")
    } else {
        ("s32le", "pcm_s32le")
    };
    Ok(Process(
        child("ffmpeg")
            .args([
                "-v",
                "error",
                "-nostdin",
                "-protocol_whitelist",
                "file,pipe",
                "-probesize",
                "1048576",
                "-analyzeduration",
                "2000000",
                "-f",
                demux,
                "-i",
            ])
            .arg(path)
            .arg("-map")
            .arg(format!("0:{id}"))
            .args([
                "-vn", "-sn", "-dn", "-threads", "1", "-c:a", codec, "-f", fmt, "pipe:1",
            ])
            .spawn()?,
    ))
}

struct Ffmpeg {
    path: PathBuf,
    demux: &'static str,
    id: u32,
    format: Format,
    proc: Process,
    pos: u64,
    eof: bool,
    buf: Vec<u8>,
}
impl Ffmpeg {
    fn pull(&mut self, frames: usize) -> io::Result<usize> {
        if self.eof {
            return Ok(0);
        }
        let frame = usize::from(self.format.channels) * 4;
        self.buf.resize(frames.min(4096) * frame, 0);
        let mut n = 0;
        while n < self.buf.len() {
            let got = required_stdio(&mut self.proc)?.read(&mut self.buf[n..])?;
            if got == 0 {
                self.eof = true;
                if !self.proc.0.wait()?.success() {
                    return Err(err(ErrorKind::InvalidData, "FFmpeg audio decoding failed"));
                }
                break;
            }
            n += got;
        }
        if n % frame != 0 {
            return Err(err(ErrorKind::UnexpectedEof, "partial FFmpeg PCM frame"));
        }
        let frames = n / frame;
        self.pos = self
            .pos
            .checked_add(frames as u64)
            .ok_or_else(|| io::Error::other("PCM position overflow"))?;
        Ok(frames)
    }
}
impl Decoder for Ffmpeg {
    fn format(&self) -> Format {
        self.format
    }
    fn position(&self) -> u64 {
        self.pos
    }
    fn total_frames(&self) -> Option<u64> {
        self.eof.then_some(self.pos)
    }
    fn seek(&mut self, position: u64) -> io::Result<()> {
        if position < self.pos {
            self.proc = decode(&self.path, self.demux, self.id, self.format.encoding)?;
            self.pos = 0;
            self.eof = false;
        }
        while self.pos < position {
            if self.pull((position - self.pos).min(4096) as usize)? == 0 {
                return Err(err(ErrorKind::UnexpectedEof, "FFmpeg seek past source"));
            }
        }
        Ok(())
    }
    fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
        let ch = usize::from(self.format.channels);
        let n = match (&dst, self.format.encoding) {
            (AudioMut::S32(b), Encoding::S32 { .. }) => b.len() / ch,
            (AudioMut::F32(b), Encoding::F32) => b.len() / ch,
            _ => return Err(err(ErrorKind::InvalidInput, "wrong FFmpeg PCM buffer type")),
        };
        if n == 0 {
            return Err(err(
                ErrorKind::InvalidInput,
                "no full FFmpeg PCM frame fits",
            ));
        }
        let frames = self.pull(n)?;
        let data = self.buf[..frames * ch * 4].chunks_exact(4);
        match dst {
            AudioMut::F32(out) => {
                for (b, s) in out.iter_mut().zip(data) {
                    *b = f32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                }
            }
            AudioMut::S32(out) => {
                for (b, s) in out.iter_mut().zip(data) {
                    *b = i32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                }
            }
            AudioMut::Dsd(_) => {
                return Err(err(ErrorKind::InvalidInput, "FFmpeg fallback emits PCM"))
            }
        }
        Ok(frames)
    }
}
