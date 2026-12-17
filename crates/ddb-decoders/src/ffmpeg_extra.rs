//! Optional local-file fallback using the distribution's ffmpeg and ffprobe
//! executables. This backend does not provide native DSD or network input.
use crate::err;
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format, SourceCodec};
use std::{
    io::{self, ErrorKind, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::OnceLock,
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

// Let libavformat sniff the bytes, not the filename. Keep script/playlist,
// image-sequence, device, and network formats outside this local-file backend.
const INPUT_FORMATS: &str = concat!(
    "aac,ac3,eac3,adts,aiff,amr,ape,asf,au,avi,caf,dts,flac,flv,matroska,webm,",
    "mov,mp4,m4a,3gp,3g2,mj2,mp3,mpc,mpc8,mpeg,mpegts,ogg,oma,rm,shn,",
    "tak,tta,w64,wav,wv"
);

/// Probe the system tools once per process. Call from a non-audio thread.
pub fn available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        ["ffmpeg", "ffprobe"].into_iter().all(|bin| {
            child(bin)
                .stdout(Stdio::null())
                .arg("-version")
                .status()
                .is_ok_and(|s| s.success())
        })
    })
}

/// The absolute container stream index understood by `open_local`, not
/// its ordinal among audio streams and not a Symphonia track ID.
#[derive(Clone, Copy, Debug)]
pub struct AudioStream {
    pub index: u32,
    pub format: Format,
    pub source_codec: Option<SourceCodec>,
    pub bitrate: Option<u64>,
    clock: Option<StreamClock>,
}

#[derive(Clone, Copy, Debug)]
struct StreamClock { start_pts: i64, numer: u32, denom: u32 }

fn input_clock(time_base: &str) -> Option<(u32, u32)> {
    let (n, d) = time_base.split_once('/')?;
    let n = n.parse().ok()?;
    let d = d.parse().ok()?;
    (n != 0 && d != 0).then_some((n, d))
}

fn nearest(value: i128, denominator: i128) -> i128 {
    let absolute = value.abs();
    (absolute + denominator / 2) / denominator * value.signum()
}

struct SeekPlan { input_seconds: String, filter: String }
fn plan_seek(stream: AudioStream, frame: u64) -> io::Result<Option<SeekPlan>> {
    let rate = u64::from(stream.format.rate);
    if frame < 8 * rate { return Ok(None); }
    let unavailable = || err(ErrorKind::Unsupported, "FFmpeg stream has no reliable timestamp clock for a distant seek");
    // Without a time base the accelerated position cannot be verified.
    // Let the caller trim from the beginning by counting actual samples.
    let Some(clock) = stream.clock else { return Ok(None); };
    let source_start = i128::from(clock.start_pts) * i128::from(clock.numer);
    let clock_den = i128::from(clock.denom);
    let origin_us = nearest(source_start * 1_000_000, clock_den);
    let coarse_seconds = frame / rate - 5;
    let seek_us = origin_us + i128::from(coarse_seconds) * 1_000_000;
    if seek_us < 0 || seek_us > i128::from(i64::MAX) { return Err(unavailable()); }
    let start_sample = nearest(source_start * i128::from(rate), clock_den);
    let target_sample = i64::try_from(start_sample + i128::from(frame)).map_err(|_| unavailable())?;
    Ok(Some(SeekPlan {
        input_seconds: format!("{}.{:06}", seek_us / 1_000_000, seek_us % 1_000_000),
        filter: format!("asettb=1/{rate},atrim=start_pts={target_sample}"),
    }))
}

fn input_path(path: &Path) -> io::Result<PathBuf> {
    let path = path.canonicalize()?;
    if !path.metadata()?.is_file() {
        return Err(err(
            ErrorKind::InvalidInput,
            "FFmpeg fallback requires a regular file",
        ));
    }
    Ok(path)
}

fn codec_identity(codec: &str) -> Option<SourceCodec> {
    use SourceCodec::*;
    Some(match codec {
        "aac" | "aac_latm" => Aac,
        "ac3" => Ac3,
        "alac" => Alac,
        "ape" => Ape,
        "amr_nb" | "amr_wb" => Amr,
        "atrac1" | "atrac3" | "atrac3al" | "atrac3p" | "atrac3pal" | "atrac9" => Atrac,
        "dts" => Dts,
        "eac3" => Eac3,
        "flac" => Flac,
        "mp3" => Mp3,
        "musepack7" | "musepack8" => Musepack,
        "opus" => Opus,
        "cook" | "ralf" | "ra_144" | "ra_288" | "sipr" => RealAudio,
        "shorten" => Shorten,
        "speex" => Speex,
        "tak" => Tak,
        "tta" => Tta,
        "vorbis" => Vorbis,
        "wmav1" | "wmav2" | "wmapro" | "wmavoice" => Wma,
        "wmalossless" => WmaLossless,
        _ => return None,
    })
}

fn container_identity(probe: &str) -> Option<SourceCodec> {
    Some(match probe {
        "aiff" => SourceCodec::Aiff,
        "au" => SourceCodec::Au,
        "caf" => SourceCodec::Caf,
        "w64" => SourceCodec::Wave64,
        "wav" => SourceCodec::Wav,
        _ => return None,
    })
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

/// Enumerate playable audio stream descriptors via ffprobe, off the audio thread.
pub fn audio_streams(path: &Path) -> io::Result<Vec<AudioStream>> {
    let path = input_path(path)?;
    probe(&path)
}

fn probe(path: &Path) -> io::Result<Vec<AudioStream>> {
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
                "-format_whitelist",
                INPUT_FORMATS,
                "-select_streams",
                "a",
                "-show_entries",
                "stream=index,codec_name,sample_rate,channels,channel_layout,bits_per_sample,bits_per_raw_sample,bit_rate,time_base,start_pts:format=format_name",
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
    let container = data
        .lines()
        .find_map(|line| line.strip_prefix("format_name="))
        .and_then(container_identity);
    let mut streams = Vec::new();
    for line in data.lines() {
        let (mut time_base, mut start_pts) = (None, None);
        let (
            mut id,
            mut rate,
            mut channels,
            mut layout,
            mut codec,
            mut bits,
            mut raw_bits,
            mut bitrate,
        ) = (None, None, None, "", "", None, None, None);
        for item in line.split('|') {
            if let Some((key, value)) = item.split_once('=') {
                match key {
                    "index" => id = value.parse::<u32>().ok(),
                    "sample_rate" => rate = value.parse::<u32>().ok(),
                    "channels" => channels = value.parse::<u16>().ok(),
                    "channel_layout" => layout = value,
                    "codec_name" => codec = value,
                    "bits_per_sample" => bits = value.parse::<u8>().ok().filter(|&b| b > 0),
                    "bits_per_raw_sample" => raw_bits = value.parse::<u8>().ok().filter(|&b| b > 0),
                    "bit_rate" => bitrate = value.parse::<u64>().ok().filter(|&b| b > 0),
                    "time_base" => time_base = input_clock(value),
                    "start_pts" => start_pts = value.parse::<i64>().ok(),
                    _ => {}
                }
            }
        }
        let (Some(id), Some(rate), Some(channels)) = (id, rate, channels) else {
            continue;
        };
        if !(1..=32).contains(&channels) || !(1..=1_536_000).contains(&rate) {
            continue;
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
            "flac" | "alac" | "ape" | "tta" | "wmalossless" | "tak" | "shorten" | "ralf"
        ) || codec.starts_with("pcm_s")
            || codec.starts_with("pcm_u");
        let encoding = if int {
            Encoding::S32 {
                valid_bits: raw_bits.or(bits).filter(|&n| n <= 32).unwrap_or(32),
            }
        } else {
            Encoding::F32
        };
        streams.push(AudioStream {
            index: id,
            format: Format {
                rate,
                channels,
                channel_mask,
                encoding,
            },
            source_codec: codec_identity(codec).or(container),
            bitrate,
            clock: time_base.map(|(numer, denom)| StreamClock { start_pts: start_pts.unwrap_or(0), numer, denom }),
        });
    }
    Ok(streams)
}

/// Use after the native registry fails. Open a whole stream so application
/// playback can apply CUE ranges once, in absolute PCM frame coordinates.
pub fn open_local(path: &Path, stream: Option<u32>) -> io::Result<Box<dyn Decoder>> {
    let path = input_path(path)?;
    let metadata = probe(&path)?
        .into_iter()
        .find(|s| stream.is_none_or(|id| id == s.index))
        .ok_or_else(|| {
            err(
                ErrorKind::Unsupported,
                "ffprobe did not find the requested audio stream",
            )
        })?;
    let proc = decode(&path, metadata, 0)?;
    Ok(Box::new(Ffmpeg {
        path,
        metadata,
        proc,
        pos: 0,
        total: None,
        eof: false,
        buf: Vec::new(),
        prefetched: Vec::new(),
    }))
}

fn decode(path: &Path, stream: AudioStream, start: u64) -> io::Result<Process> {
    let (fmt, codec) = if stream.format.encoding == Encoding::F32 {
        ("f32le", "pcm_f32le")
    } else {
        ("s32le", "pcm_s32le")
    };
    let plan = plan_seek(stream, start)?;
    let mut command = child("ffmpeg");
    command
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
            "-format_whitelist",
            INPUT_FORMATS,
        ]);
    if let Some(plan) = &plan {
        command.args(["-copyts", "-seek_timestamp", "1", "-ss"]).arg(&plan.input_seconds);
    }
    command.arg("-i").arg(path).arg("-map").arg(format!("0:{}", stream.index));
    if let Some(plan) = plan {
        command.arg("-af").arg(plan.filter);
    } else if start != 0 {
        command.arg("-af").arg(format!("atrim=start_sample={start}"));
    }
    command.args([
        "-vn", "-sn", "-dn", "-threads", "1", "-c:a", codec, "-f", fmt, "pipe:1",
    ]);
    Ok(Process(command.spawn()?))
}

struct Ffmpeg {
    path: PathBuf,
    metadata: AudioStream,
    proc: Process,
    pos: u64,
    total: Option<u64>,
    eof: bool,
    buf: Vec<u8>,
    prefetched: Vec<u8>,
}
impl Ffmpeg {
    fn pull(&mut self, frames: usize) -> io::Result<usize> {
        if self.eof {
            return Ok(0);
        }
        let frame = usize::from(self.metadata.format.channels) * 4;
        self.buf.resize(frames.min(4096) * frame, 0);
        let mut n = self.prefetched.len();
        self.buf[..n].copy_from_slice(&self.prefetched);
        self.prefetched.clear();
        while n < self.buf.len() {
            let got = match required_stdio(&mut self.proc)?.read(&mut self.buf[n..]) {
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                result => result?,
            };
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
        if self.eof {
            self.total = Some(self.pos);
        }
        Ok(frames)
    }
}
impl Decoder for Ffmpeg {
    fn format(&self) -> Format {
        self.metadata.format
    }
    fn position(&self) -> u64 {
        self.pos
    }
    fn total_frames(&self) -> Option<u64> {
        self.total
    }
    fn source_codec(&self) -> Option<SourceCodec> {
        self.metadata.source_codec
    }
    fn seek(&mut self, position: u64) -> io::Result<()> {
        if position == self.pos {
            return Ok(());
        }
        if self.total.is_some_and(|n| position > n) {
            return Err(err(ErrorKind::UnexpectedEof, "FFmpeg seek past source"));
        }
        let distant = position.abs_diff(self.pos) >= u64::from(self.metadata.format.rate) * 8;
        if self.total.is_some() || distant || position < self.pos {
            let mut process = decode(&self.path, self.metadata, position)?;
            let eof = self.total == Some(position);
            let mut first = Vec::new();
            if !eof {
                first.resize(usize::from(self.metadata.format.channels) * 4, 0);
                if let Err(error) = required_stdio(&mut process)?.read_exact(&mut first) {
                    return Err(if error.kind() == ErrorKind::UnexpectedEof {
                        err(ErrorKind::UnexpectedEof, "FFmpeg seek past source or no indexed audio at target")
                    } else { error });
                }
            }
            self.proc = process;
            self.pos = position;
            self.eof = eof;
            self.prefetched = first;
            return Ok(());
        }
        while self.pos < position {
            if self.pull((position - self.pos).min(4096) as usize)? == 0 {
                return Err(err(ErrorKind::UnexpectedEof, "FFmpeg seek past source"));
            }
        }
        Ok(())
    }
    fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
        let ch = usize::from(self.metadata.format.channels);
        let n = match (&dst, self.metadata.format.encoding) {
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

#[cfg(test)]
mod fast_seek_tests {
    use super::*;

    #[test]
    fn distant_seek_without_time_base_uses_exact_sample_trim() -> io::Result<()> {
        let stream = AudioStream {
            index: 0,
            format: Format { rate: 48_000, channels: 1, channel_mask: 4, encoding: Encoding::S32 { valid_bits: 16 } },
            source_codec: Some(SourceCodec::Wav),
            bitrate: None,
            clock: None,
        };
        assert!(plan_seek(stream, u64::from(stream.format.rate) * 8)?.is_none());
        assert!(plan_seek(stream, u64::from(stream.format.rate) * 200 + 37)?.is_none());
        Ok(())
    }

    #[test]
    fn distant_ffmpeg_seek_keeps_the_exact_unrounded_sample_window() -> io::Result<()> {
        if !available() { return Ok(()); }
        let path = std::env::temp_dir().join(format!("ddb-ffmpeg-seek-{}.wav", std::process::id()));
        struct Cleanup(PathBuf);
        impl Drop for Cleanup { fn drop(&mut self) { let _ = std::fs::remove_file(&self.0); } }
        let _cleanup = Cleanup(path.clone());
        let rate = 44_100u32;
        let frames = rate * 36;
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + frames * 2).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend([1,0,1,0]);
        wav.extend(rate.to_le_bytes());
        wav.extend((rate * 2).to_le_bytes());
        wav.extend([2,0,16,0]);
        wav.extend(b"data");
        wav.extend((frames * 2).to_le_bytes());
        for i in 0..frames { wav.extend(((i.wrapping_mul(7919) as i16) ^ 0x5132).to_le_bytes()); }
        std::fs::write(&path, wav)?;
        let target = u64::from(rate) * 33 + 37;
        let meta = audio_streams(&path)?[0];
        let plan = plan_seek(meta, target)?.unwrap();
        assert_eq!(plan.input_seconds, "28.000000");
        let fallback = AudioStream { clock: None, ..meta };
        let mut sought = Ffmpeg {
            path: path.clone(),
            metadata: fallback,
            proc: decode(&path, fallback, 0)?,
            pos: 0,
            total: None,
            eof: false,
            buf: Vec::new(),
            prefetched: Vec::new(),
        };
        for decoder in [&mut *open_local(&path, None)?, &mut sought as &mut dyn Decoder] {
            decoder.seek(target)?;
            let mut actual = [0; 257];
            assert_eq!(decoder.read(AudioMut::S32(&mut actual))?, actual.len());
            for (i, actual) in actual.into_iter().enumerate() {
                let frame = target as u32 + i as u32;
                let expected = (frame.wrapping_mul(7919) as i16) ^ 0x5132;
                assert_eq!(actual, i32::from(expected) << 16);
            }
        }
        Ok(())
    }
}
