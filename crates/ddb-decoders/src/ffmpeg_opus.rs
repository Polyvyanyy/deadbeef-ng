//! Explicit local Opus playback with bounded, exact replay from BOS.

use crate::{
    err, ffmpeg_extra::OpusChapterLayout, ogg_chapters, opus_layout, resolve_chapter_ranges,
};
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format, TrackRange};
use std::{
    fs::{self, File, Metadata},
    io::{self, ErrorKind, Read},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const RATE: u32 = 48_000;
const FRAMES_PER_READ: usize = 4096;
const CHUNK_BYTES: usize = 16_384;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const SEEK_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum forward discard or backward replay for one explicit seek.
/// In-order playback does not use this limit.
pub const OPUS_SEEK_MAX_FRAMES: u64 = 30 * RATE as u64;

/// Play a structurally verified, single-link mono/stereo Ogg Opus file.
/// `serial` is the Ogg logical-stream serial, not an FFmpeg stream index.
/// Requires Linux procfs, FFmpeg's local native Opus decoder and ffprobe.
/// The helper pins the inspected file and verifies the sole audio stream.
/// It accepts a complete, contiguous, zero-origin link within a 32 MiB /
/// 131072-page scan; edited origins, chained links and multiplexing are refused.
/// The length excludes Opus pre-skip and EOS padding. Backward seeks replay
/// from BOS, not an estimated pre-roll. Over-budget seeks leave the decoder
/// unchanged.
pub fn open_local_opus(path: &Path, serial: Option<u32>) -> io::Result<Box<dyn Decoder>> {
    Ok(Box::new(
        CheckedOpus::read(path, serial, &AtomicBool::new(false))?.open()?,
    ))
}

/// Return all embedded chapters, only after exact cold decoding of the
/// selected single-link file. A usable layout covers every audible frame
/// from zero through EOS, and every boundary (including EOS) is within the
/// 30-second BOS seek budget. No partial list is returned. A valid source
/// without chapter tags returns `None`; refusal does not change whole-file
/// playback. This is a snapshot, not a persistent proof for a changed file.
/// Use [`open_local_opus_chapter`] with the returned serial and range
/// to revalidate a later open.
pub fn local_opus_chapters(
    path: &Path,
    serial: Option<u32>,
) -> io::Result<Option<OpusChapterLayout>> {
    local_opus_chapters_with_cancel(path, serial, &AtomicBool::new(false))
}

/// Verify automatic admission off the real-time thread, with cooperative
/// cancellation between Ogg pages and while waiting for either subprocess.
/// No partial result is returned.
pub fn local_opus_chapters_with_cancel(
    path: &Path,
    serial: Option<u32>,
    cancel: &AtomicBool,
) -> io::Result<Option<OpusChapterLayout>> {
    let checked = CheckedOpus::read(path, serial, cancel)?;
    let Some(layout) = checked.chapter_layout()? else {
        return Ok(None);
    };
    checked.snapshot(cancel)?;
    Ok(Some(layout))
}

/// Revalidate a selected chapter and open it on the same pinned source.
/// The current single-link chapter list must contain the exact requested
/// half-open range with this logical serial. The returned PCM decoder is
/// positioned at the start, uses original source coordinates, and does not
/// clip at the chapter end; the caller enforces the range during playback.
/// This checks the current timeline, not a previous file's audio hash.
pub fn open_local_opus_chapter(
    path: &Path,
    serial: u32,
    expected: TrackRange,
) -> io::Result<Box<dyn Decoder>> {
    open_local_opus_chapter_with_cancel(path, serial, expected, &AtomicBool::new(false))
}

/// Revalidate and decode a saved Opus chapter on a single checked local
/// descriptor. The resulting PCM snapshot seeks without spawning another
/// process or reopening the path. The caller enforces the exclusive end.
pub fn open_local_opus_chapter_with_cancel(
    path: &Path,
    serial: u32,
    expected: TrackRange,
    cancel: &AtomicBool,
) -> io::Result<Box<dyn Decoder>> {
    let checked = CheckedOpus::read(path, Some(serial), cancel)?;
    if !checked.chapter_layout()?.is_some_and(|layout| {
        layout
            .ranges
            .iter()
            .any(|chapter| chapter.range == expected)
    }) {
        return Err(err(
            ErrorKind::InvalidInput,
            "selected Opus chapter range is no longer present; refresh chapters",
        ));
    }
    let mut decoder = checked.snapshot(cancel)?;
    decoder.seek(expected.start)?;
    Ok(Box::new(decoder))
}

struct CheckedOpus {
    file: File,
    stamp: FileStamp,
    pinned: PathBuf,
    layout: opus_layout::OpusLayout,
    original_change_time: (i64, i64),
}

impl CheckedOpus {
    fn read(path: &Path, serial: Option<u32>, cancel: &AtomicBool) -> io::Result<Self> {
        checkpoint(cancel)?;
        if !fs::metadata(path)?.is_file() {
            return Err(err(
                ErrorKind::InvalidInput,
                "Opus helper requires a regular local file",
            ));
        }
        let mut file = File::open(path)?;
        let stamp = FileStamp::read(&file)?;
        let original_change_time = change_time(&file)?;
        let layout = opus_layout::scan(&mut file, stamp.length, serial, cancel)?;
        let pinned = PathBuf::from(format!(
            "/proc/{}/fd/{}",
            std::process::id(),
            file.as_raw_fd()
        ));
        stamp.check(&file)?;
        checkpoint(cancel)?;
        Ok(Self {
            file,
            stamp,
            pinned,
            layout,
            original_change_time,
        })
    }

    fn chapter_layout(&self) -> io::Result<Option<OpusChapterLayout>> {
        let chapters = ogg_chapters::opus_comments(&self.layout.comments)?;
        if chapters.is_empty() {
            return Ok(None);
        }
        let total_frames = self.layout.frames;
        let ranges = resolve_chapter_ranges(&chapters, RATE, Some(total_frames))?;
        if ranges.first().map(|chapter| chapter.range.start) != Some(0)
            || ranges.last().and_then(|chapter| chapter.range.end) != Some(total_frames)
            || ranges
                .windows(2)
                .any(|pair| pair[0].range.end != Some(pair[1].range.start))
        {
            return Err(err(
                ErrorKind::Unsupported,
                "Opus chapters do not cover the whole audible interval",
            ));
        }
        if total_frames > OPUS_SEEK_MAX_FRAMES {
            return Err(err(
                ErrorKind::Unsupported,
                "Opus chapters exceed the 30-second cold seek budget",
            ));
        }
        Ok(Some(OpusChapterLayout {
            serial: self.layout.serial,
            total_frames,
            ranges,
        }))
    }

    fn snapshot(self, cancel: &AtomicBool) -> io::Result<ChapterPcm> {
        checkpoint(cancel)?;
        if change_time(&self.file)? != self.original_change_time {
            return Err(err(ErrorKind::InvalidData, "local Opus source changed"));
        }
        let opus_layout::OpusLayout {
            channels,
            frames: total,
            ..
        } = self.layout;
        // No chapter cache may allocate beyond the verified whole-source
        // budget, including when this helper gains another caller.
        if total > OPUS_SEEK_MAX_FRAMES {
            return Err(err(
                ErrorKind::Unsupported,
                "Opus chapter cache exceeds 30 seconds",
            ));
        }
        let format = pcm_format(channels);
        let channels = usize::from(channels);
        let mut samples = Vec::new();
        samples
            .try_reserve_exact(total as usize * channels)
            .map_err(io::Error::other)?;
        check_stream(&self.pinned, format.channels, Some(cancel))?;
        self.stamp.check(&self.file)?;
        let mut process = decode(&self.pinned)?;
        let mut scratch = [0; FRAMES_PER_READ * 2 * 4];
        let deadline = Instant::now() + SEEK_TIMEOUT;
        let mut remaining = total;
        while remaining > 0 {
            let take = remaining.min(FRAMES_PER_READ as u64) as usize;
            let bytes = &mut scratch[..take * channels * 4];
            process.exact_with_cancel(bytes, deadline, Some(cancel))?;
            for raw in bytes.chunks_exact(4) {
                let sample = f32::from_le_bytes(raw.try_into().unwrap());
                if !sample.is_finite() {
                    return Err(err(ErrorKind::InvalidData, "invalid Opus PCM"));
                }
                samples.push(sample);
            }
            remaining -= take as u64;
        }
        if process.read_with_cancel(&mut [0; 1], deadline, Some(cancel))? != 0 {
            return Err(err(
                ErrorKind::InvalidData,
                "Opus PCM exceeds its validated granule",
            ));
        }
        self.stamp.check(&self.file)?;
        if change_time(&self.file)? != self.original_change_time {
            return Err(err(ErrorKind::InvalidData, "local Opus source changed"));
        }
        checkpoint(cancel)?;
        Ok(ChapterPcm {
            format,
            samples,
            total,
            pos: 0,
        })
    }

    fn open(self) -> io::Result<OpusLocal> {
        let Self {
            file,
            stamp,
            pinned,
            layout,
            ..
        } = self;
        check_stream(&pinned, layout.channels, None)?;
        stamp.check(&file)?;
        let decoder = OpusLocal {
            process: decode(&pinned)?,
            file,
            stamp,
            pinned,
            format: pcm_format(layout.channels),
            total: layout.frames,
            pos: 0,
            usable: true,
            scratch: [0; FRAMES_PER_READ * 2 * 4],
        };
        decoder.stamp.check(&decoder.file)?;
        Ok(decoder)
    }
}

pub(super) fn checkpoint(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Acquire) {
        Err(err(
            ErrorKind::Interrupted,
            "Opus chapter preparation cancelled",
        ))
    } else {
        Ok(())
    }
}

fn change_time(file: &File) -> io::Result<(i64, i64)> {
    let m = file.metadata()?;
    Ok((m.ctime(), m.ctime_nsec()))
}

fn pcm_format(channels: u16) -> Format {
    Format {
        rate: RATE,
        channels,
        channel_mask: if channels == 1 { 4 } else { 3 },
        encoding: Encoding::F32,
    }
}

struct ChapterPcm {
    format: Format,
    samples: Vec<f32>,
    total: u64,
    pos: u64,
}

impl Decoder for ChapterPcm {
    fn format(&self) -> Format {
        self.format
    }
    fn total_frames(&self) -> Option<u64> {
        Some(self.total)
    }
    fn position(&self) -> u64 {
        self.pos
    }

    fn seek(&mut self, absolute: u64) -> io::Result<()> {
        if absolute > self.total {
            return Err(err(ErrorKind::InvalidInput, "seek past verified Opus end"));
        }
        self.pos = absolute;
        Ok(())
    }

    fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
        let AudioMut::F32(out) = dst else {
            return Err(err(ErrorKind::InvalidInput, "expected F32 Opus buffer"));
        };
        let ch = usize::from(self.format.channels);
        if out.len() < ch {
            return Err(err(ErrorKind::InvalidInput, "no complete Opus frame fits"));
        }
        let start = self.pos as usize * ch;
        let take = (self.total - self.pos).min((out.len() / ch) as u64) as usize;
        out[..take * ch].copy_from_slice(&self.samples[start..start + take * ch]);
        self.pos += take as u64;
        Ok(take)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    device: u64,
    inode: u64,
    length: u64,
    modified: (i64, i64),
}

impl FileStamp {
    fn read(file: &File) -> io::Result<Self> {
        let m: Metadata = file.metadata()?;
        if !m.is_file() {
            return Err(err(
                ErrorKind::InvalidInput,
                "Opus helper requires a regular local file",
            ));
        }
        Ok(Self {
            device: m.dev(),
            inode: m.ino(),
            length: m.len(),
            modified: (m.mtime(), m.mtime_nsec()),
        })
    }

    fn check(self, file: &File) -> io::Result<()> {
        if Self::read(file)? != self {
            return Err(err(ErrorKind::InvalidData, "local Opus source changed"));
        }
        Ok(())
    }
}

fn command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    cmd
}

fn check_stream(path: &Path, channels: u16, cancel: Option<&AtomicBool>) -> io::Result<()> {
    let mut cmd = command("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-protocol_whitelist",
        "file,pipe",
        "-probesize",
        "1048576",
        "-analyzeduration",
        "2000000",
        "-f",
        "ogg",
        "-select_streams",
        "a",
        "-show_entries",
        "stream=index,codec_name,sample_rate,channels",
        "-of",
        "compact=p=0:nk=0",
        "-i",
    ])
    .arg(path);
    let mut process = TimedPipe::spawn(cmd)?;
    let deadline = Instant::now() + READ_TIMEOUT;
    let mut buf = [0; 256];
    let mut result = Vec::with_capacity(buf.len());
    loop {
        let n = process.read_with_cancel(&mut buf, deadline, cancel)?;
        if n == 0 {
            break;
        }
        result.extend_from_slice(&buf[..n]);
        if result.len() > 4096 {
            return Err(err(
                ErrorKind::InvalidData,
                "unexpected Opus stream probe size",
            ));
        }
    }
    let raw = std::str::from_utf8(&result)
        .map_err(|_| err(ErrorKind::InvalidData, "invalid Opus stream description"))?;
    let mut lines = raw.lines();
    let first = lines
        .next()
        .ok_or_else(|| err(ErrorKind::Unsupported, "ffprobe found no Opus audio"))?;
    let fields = first
        .split('|')
        .filter_map(|s| s.split_once('='))
        .collect::<Vec<_>>();
    let find = |key| fields.iter().find(|f| f.0 == key).map(|f| f.1);
    if lines.next().is_some()
        || find("index") != Some("0")
        || find("codec_name") != Some("opus")
        || find("sample_rate") != Some("48000")
        || find("channels").and_then(|s| s.parse().ok()) != Some(channels)
    {
        return Err(err(
            ErrorKind::Unsupported,
            "ffprobe audio stream does not match the validated Opus link",
        ));
    }
    Ok(())
}

fn decode(path: &Path) -> io::Result<TimedPipe> {
    let mut cmd = command("ffmpeg");
    cmd.args([
        "-v",
        "error",
        "-xerror",
        "-nostdin",
        "-protocol_whitelist",
        "file,pipe",
        "-threads",
        "1",
        "-c:a",
        "opus",
        "-f",
        "ogg",
        "-i",
    ])
    .arg(path)
    .args([
        "-map",
        "0:0",
        "-vn",
        "-sn",
        "-dn",
        "-threads",
        "1",
        "-c:a",
        "pcm_f32le",
        "-f",
        "f32le",
        "pipe:1",
    ]);
    TimedPipe::spawn(cmd)
}

// A bounded stdout pump allows the decode worker to impose deadlines
// without blocking on a child pipe. Dropping it closes the bounded channel,
// kills only its own child and reaps both the process and pump.
struct TimedPipe {
    child: Child,
    rx: Option<Receiver<io::Result<Vec<u8>>>>,
    thread: Option<JoinHandle<()>>,
    chunk: Vec<u8>,
    offset: usize,
    ended: bool,
}

impl TimedPipe {
    fn spawn(mut cmd: Command) -> io::Result<Self> {
        let mut result = Self {
            child: cmd.spawn()?,
            rx: None,
            thread: None,
            chunk: Vec::new(),
            offset: 0,
            ended: false,
        };
        let mut stdout = result
            .child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("Opus subprocess missing stdout"))?;
        let (tx, rx) = mpsc::sync_channel(2);
        result.rx = Some(rx);
        result.thread = Some(thread::Builder::new().spawn(move || {
            let mut chunk = [0; CHUNK_BYTES];
            loop {
                match stdout.read(&mut chunk) {
                    Ok(n) => {
                        if tx.send(Ok(chunk[..n].to_vec())).is_err() || n == 0 {
                            return;
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        return;
                    }
                }
            }
        })?);
        Ok(result)
    }

    fn read(&mut self, out: &mut [u8], deadline: Instant) -> io::Result<usize> {
        self.read_with_cancel(out, deadline, None)
    }

    fn read_with_cancel(
        &mut self,
        out: &mut [u8],
        deadline: Instant,
        cancel: Option<&AtomicBool>,
    ) -> io::Result<usize> {
        if let Some(cancel) = cancel {
            checkpoint(cancel)?;
        }
        if self.ended || out.is_empty() {
            return Ok(0);
        }
        if self.offset == self.chunk.len() {
            self.chunk = loop {
                if let Some(cancel) = cancel {
                    checkpoint(cancel)?;
                }
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    let _ = self.child.kill();
                    return Err(opus_timeout());
                };
                let wait = if cancel.is_some() {
                    left.min(Duration::from_millis(20))
                } else {
                    left
                };
                match self
                    .rx
                    .as_ref()
                    .ok_or_else(|| io::Error::other("Opus subprocess stdout is closed"))?
                    .recv_timeout(wait)
                {
                    Ok(next) => break next?,
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => {
                        return Err(io::Error::other("Opus subprocess stdout stopped"));
                    }
                }
            };
            self.offset = 0;
            if self.chunk.is_empty() {
                while Instant::now() < deadline {
                    if let Some(cancel) = cancel {
                        checkpoint(cancel)?;
                    }
                    if let Some(status) = self.child.try_wait()? {
                        if status.success() {
                            self.ended = true;
                            return Ok(0);
                        }
                        return Err(err(ErrorKind::InvalidData, "local Opus subprocess failed"));
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                let _ = self.child.kill();
                return Err(opus_timeout());
            }
        }
        if Instant::now() >= deadline {
            let _ = self.child.kill();
            return Err(opus_timeout());
        }
        let n = out.len().min(self.chunk.len() - self.offset);
        out[..n].copy_from_slice(&self.chunk[self.offset..self.offset + n]);
        self.offset += n;
        Ok(n)
    }

    fn exact(&mut self, out: &mut [u8], deadline: Instant) -> io::Result<()> {
        self.exact_with_cancel(out, deadline, None)
    }

    fn exact_with_cancel(
        &mut self,
        out: &mut [u8],
        deadline: Instant,
        cancel: Option<&AtomicBool>,
    ) -> io::Result<()> {
        let mut done = 0;
        while done < out.len() {
            let n = self.read_with_cancel(&mut out[done..], deadline, cancel)?;
            if n == 0 {
                return Err(err(
                    ErrorKind::UnexpectedEof,
                    "Opus PCM ended before its validated granule",
                ));
            }
            done += n;
        }
        Ok(())
    }
}

impl Drop for TimedPipe {
    fn drop(&mut self) {
        self.rx.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn opus_timeout() -> io::Error {
    err(ErrorKind::TimedOut, "local Opus subprocess timed out")
}

struct OpusLocal {
    process: TimedPipe,
    file: File,
    stamp: FileStamp,
    pinned: PathBuf,
    format: Format,
    total: u64,
    pos: u64,
    usable: bool,
    scratch: [u8; FRAMES_PER_READ * 2 * 4],
}

fn discard(
    process: &mut TimedPipe,
    buffer: &mut [u8],
    frame_bytes: usize,
    mut frames: u64,
    deadline: Instant,
) -> io::Result<()> {
    while frames != 0 {
        let n = frames.min((buffer.len() / frame_bytes) as u64) as usize;
        process.exact(&mut buffer[..n * frame_bytes], deadline)?;
        frames -= n as u64;
    }
    Ok(())
}

impl Decoder for OpusLocal {
    fn format(&self) -> Format {
        self.format
    }
    fn total_frames(&self) -> Option<u64> {
        Some(self.total)
    }
    fn position(&self) -> u64 {
        self.pos
    }

    fn seek(&mut self, target: u64) -> io::Result<()> {
        if target > self.total {
            return Err(err(ErrorKind::InvalidInput, "seek past verified Opus end"));
        }
        let from_start = !self.usable || target < self.pos;
        let skip = if from_start {
            target
        } else {
            target - self.pos
        };
        if skip > OPUS_SEEK_MAX_FRAMES {
            return Err(err(
                ErrorKind::Unsupported,
                "exact local Opus seek exceeds the 30-second replay budget",
            ));
        }
        self.stamp.check(&self.file)?;
        let frame_bytes = usize::from(self.format.channels) * 4;
        let deadline = Instant::now() + SEEK_TIMEOUT;
        if from_start {
            let mut restarted = decode(&self.pinned)?;
            discard(
                &mut restarted,
                &mut self.scratch,
                frame_bytes,
                skip,
                deadline,
            )?;
            self.stamp.check(&self.file)?;
            self.process = restarted;
        } else if let Err(e) = discard(
            &mut self.process,
            &mut self.scratch,
            frame_bytes,
            skip,
            deadline,
        ) {
            self.usable = false;
            return Err(e);
        }
        self.pos = target;
        self.usable = true;
        Ok(())
    }

    fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
        self.stamp.check(&self.file)?;
        if !self.usable {
            return Err(err(
                ErrorKind::InvalidInput,
                "reposition local Opus before reading",
            ));
        }
        let AudioMut::F32(out) = dst else {
            return Err(err(ErrorKind::InvalidInput, "expected F32 Opus buffer"));
        };
        let ch = usize::from(self.format.channels);
        if out.len() < ch {
            return Err(err(ErrorKind::InvalidInput, "no complete Opus frame fits"));
        }
        let deadline = Instant::now() + READ_TIMEOUT;
        if self.pos == self.total {
            let result = match self.process.read(&mut [0; 1], deadline) {
                Ok(0) => return Ok(0),
                Ok(_) => err(
                    ErrorKind::InvalidData,
                    "Opus PCM exceeds its validated granule",
                ),
                Err(e) => e,
            };
            self.usable = false;
            return Err(result);
        }
        let n = (self.total - self.pos).min((out.len() / ch).min(FRAMES_PER_READ) as u64) as usize;
        let raw = &mut self.scratch[..n * ch * 4];
        if let Err(e) = self.process.exact(raw, deadline) {
            self.usable = false;
            return Err(e);
        }
        if let Err(e) = self.stamp.check(&self.file) {
            self.usable = false;
            return Err(e);
        }
        for (dst, b) in out[..n * ch].iter_mut().zip(raw.chunks_exact(4)) {
            *dst = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        }
        self.pos += n as u64;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires the local sleep executable for a subprocess timeout check"]
    fn opus_subprocess_timed_out_read_kills_child() {
        let mut cmd = command("sleep");
        cmd.arg("2");
        let mut process = TimedPipe::spawn(cmd).unwrap();
        let deadline = Instant::now() + Duration::from_millis(20);
        assert_eq!(
            process.read(&mut [0; 1], deadline).unwrap_err().kind(),
            ErrorKind::TimedOut
        );
        assert!(!process.child.wait().unwrap().success());
    }
    #[test]
    #[ignore = "requires the local sleep executable for a subprocess cancellation check"]
    fn opus_subprocess_can_cancel_while_waiting_for_pcm() {
        use std::sync::Arc;

        let mut cmd = command("sleep");
        cmd.arg("3");
        let mut process = TimedPipe::spawn(cmd).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let update = cancel.clone();
        let setter = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            update.store(true, Ordering::Release);
        });
        let begin = Instant::now();
        let result = process.read_with_cancel(
            &mut [0; 1],
            begin + Duration::from_secs(5),
            Some(cancel.as_ref()),
        );
        assert_eq!(result.unwrap_err().kind(), ErrorKind::Interrupted);
        drop(process);
        setter.join().unwrap();
        assert!(begin.elapsed() < Duration::from_secs(2));
    }
}
