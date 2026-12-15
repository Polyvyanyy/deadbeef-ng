#![cfg(feature = "ffmpeg-extra")]
use ddb_decoders::{ffmpeg_extra::open_local, PcmFactory};
use ddb_plugin_api::{AudioMut, DecoderFactory, Encoding, Media};
use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

struct Local(File);
impl Read for Local {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.0.read(b)
    }
}
impl Seek for Local {
    fn seek(&mut self, s: SeekFrom) -> io::Result<u64> {
        self.0.seek(s)
    }
}
impl Media for Local {
    fn byte_len(&self) -> Option<u64> {
        self.0.metadata().ok().map(|m| m.len())
    }
    fn is_seekable(&self) -> bool {
        true
    }
}
struct Scratch(PathBuf);
impl Scratch {
    fn new(label: &str) -> Self {
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("native-{label}-{}", std::process::id()));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn wav(path: &Path, count: u32) {
    wave(path, count, 1);
}

fn wave(path: &Path, count: u32, channels: u16) {
    let block = 2 * channels;
    let bytes = count * u32::from(block);
    let mut b = b"RIFF".to_vec();
    b.extend((36 + bytes).to_le_bytes());
    b.extend(b"WAVEfmt ");
    b.extend(16u32.to_le_bytes());
    b.extend(1u16.to_le_bytes());
    b.extend(channels.to_le_bytes());
    b.extend(48_000u32.to_le_bytes());
    b.extend((48_000 * u32::from(block)).to_le_bytes());
    b.extend(block.to_le_bytes());
    b.extend(16u16.to_le_bytes());
    b.extend(b"data");
    b.extend(bytes.to_le_bytes());
    for i in 0..count {
        let left = (((i % 137) as i32 - 68) * 400) as i16;
        b.extend(left.to_le_bytes());
        if channels == 2 {
            let right = (((i % 151) as i32 - 75) * 270) as i16;
            b.extend(right.to_le_bytes());
        }
    }
    fs::write(path, b).unwrap();
}

fn encode(input: &Path, out: &Path, codec: &str) {
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-nostdin", "-y", "-i"])
        .arg(input)
        .args(["-c:a", codec])
        .arg(out)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "FFmpeg test encoder {codec} failed");
}

#[test]
#[ignore = "requires the optional ffmpeg and ffprobe executables"]
fn ffmpeg_extra_opus_local_decode_exact_count_and_rewind() {
    let dir = Scratch::new("opus");
    let original = dir.0.join("source.wav");
    wav(&original, 5041);
    let encoded = dir.0.join("track.opus");
    encode(&original, &encoded, "libopus");
    let mut d = open_local(&encoded, None).unwrap();
    assert_eq!(d.format().encoding, Encoding::F32);
    assert_eq!(d.format().rate, 48_000);
    let mut expected = Vec::new();
    let mut buffer = [0.0; 1536];
    loop {
        let n = d.read(AudioMut::F32(&mut buffer)).unwrap();
        if n == 0 {
            break;
        }
        expected.extend_from_slice(&buffer[..n]);
    }
    assert_eq!(expected.len(), 5041);
    d.seek(1011).unwrap();
    assert_eq!(d.read(AudioMut::F32(&mut buffer[..19])).unwrap(), 19);
    assert_eq!(buffer[..19], expected[1011..1030]);
}

#[test]
#[ignore = "requires the optional ffmpeg executable for the independent M4A fixture"]
fn aac_native_edit_list_removes_priming_and_padding() {
    let dir = Scratch::new("aac");
    let original = dir.0.join("source.wav");
    wav(&original, 14400);
    let encoded = dir.0.join("track.m4a");
    encode(&original, &encoded, "aac");
    let mut d = PcmFactory
        .open(Box::new(Local(File::open(&encoded).unwrap())), None)
        .unwrap();
    assert_eq!(d.total_frames(), Some(14400));
    let mut buffer = [0.0; 333];
    let mut count = 0;
    loop {
        let n = d.read(AudioMut::F32(&mut buffer)).unwrap();
        if n == 0 {
            break;
        }
        count += n;
    }
    assert_eq!(count, 14_400);
    d.seek(13_990).unwrap();
    assert_eq!(d.position(), 13_990);
    assert_eq!(d.read(AudioMut::F32(&mut buffer)).unwrap(), 333);
}

#[test]
#[ignore = "requires a local APE reference asset and ffmpeg comparator"]
fn ape_reference_matches_independent_ffmpeg() {
    let path =
        std::env::var_os("DDB_APE_FIXTURE").expect("set DDB_APE_FIXTURE to a local test file");
    let path = Path::new(&path);
    let mut other = open_local(path, None).unwrap();
    let mut native = PcmFactory
        .open(Box::new(Local(File::open(path).unwrap())), None)
        .unwrap();
    assert_eq!(other.format().channels, native.format().channels);
    let ch = usize::from(native.format().channels);
    native.seek(2048).unwrap();
    other.seek(2048).unwrap();
    let mut a = vec![0; 512 * ch];
    let mut b = vec![0; 512 * ch];
    assert_eq!(native.read(AudioMut::S32(&mut a)).unwrap(), 512);
    assert_eq!(other.read(AudioMut::S32(&mut b)).unwrap(), 512);
    assert_eq!(a, b);
}

#[cfg(target_os = "linux")]
fn read_opus_bits(d: &mut dyn ddb_plugin_api::Decoder, frames: usize) -> Vec<u32> {
    let channels = usize::from(d.format().channels);
    let mut remaining = frames;
    let mut out = Vec::with_capacity(frames * channels);
    let mut block = [0.0; 5191];
    while remaining != 0 {
        let capacity = remaining.min(block.len() / channels) * channels;
        let n = d.read(AudioMut::F32(&mut block[..capacity])).unwrap();
        if n == 0 {
            break;
        }
        out.extend(block[..n * channels].iter().map(|v| v.to_bits()));
        remaining -= n;
    }
    out
}

#[cfg(target_os = "linux")]
fn opus_reference(path: &Path, samples: usize) -> Vec<u32> {
    let reference = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-c:a", "opus", "-i"])
        .arg(path)
        .args([
            "-map",
            "0:a:0",
            "-c:a",
            "pcm_f32le",
            "-f",
            "f32le",
            "pipe:1",
        ])
        .output()
        .unwrap();
    assert!(reference.status.success());
    assert_eq!(reference.stdout.len(), samples * 4);
    reference
        .stdout
        .chunks_exact(4)
        .map(|p| u32::from_le_bytes(p.try_into().unwrap()))
        .collect()
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires local ffmpeg and ffprobe with their Opus encoder/decoder"]
fn ffmpeg_exact_opus_matches_bos_seek_and_preserves_state_on_refusal() {
    use ddb_decoders::ffmpeg_extra::{open_local_opus, OPUS_SEEK_MAX_FRAMES};
    let dir = Scratch::new("opus-bos");
    let source = dir.0.join("source.wav");
    let encoded = dir.0.join("sound.opus");
    let total = 31 * 48_000 + 117;
    wav(&source, total as u32);
    encode(&source, &encoded, "libopus");
    let bytes = fs::read(&encoded).unwrap();
    let serial = u32::from_le_bytes(bytes[14..18].try_into().unwrap());
    let bad = open_local_opus(&encoded, Some(serial.wrapping_add(1)))
        .err()
        .unwrap();
    assert_eq!(bad.kind(), io::ErrorKind::InvalidInput);

    let expected = opus_reference(&encoded, total);

    let mut d = open_local_opus(&encoded, Some(serial)).unwrap();
    assert_eq!(d.total_frames(), Some(total as u64));
    assert_eq!(d.format().rate, 48_000);
    assert_eq!(d.format().channels, 1);
    assert_eq!(d.format().encoding, Encoding::F32);

    // This is the verified inode even on a later rewind. A different file
    // recreated at its old path cannot change the decoder's stream.
    fs::rename(&encoded, dir.0.join("moved.opus")).unwrap();
    fs::write(&encoded, b"replacement").unwrap();
    let limit = OPUS_SEEK_MAX_FRAMES as usize;

    d.seek(47).unwrap();
    assert_eq!(
        d.seek((limit + 500) as u64).unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    assert_eq!(d.position(), 47);
    assert_eq!(read_opus_bits(d.as_mut(), 519), expected[47..566]);
    for at in [197_925, 96_006, 319_491, 0, 47] {
        d.seek(at as u64).unwrap();
        assert_eq!(d.position(), at as u64);
        assert_eq!(read_opus_bits(d.as_mut(), 2049), expected[at..at + 2049]);
    }

    d.seek(100_000).unwrap();
    d.seek((total - 273) as u64).unwrap();
    assert_eq!(
        d.seek((limit + 500) as u64).unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    assert_eq!(
        d.seek(total as u64 + 1).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(d.position(), (total - 273) as u64);
    assert_eq!(read_opus_bits(d.as_mut(), 1000), expected[total - 273..]);
    assert_eq!(d.position(), total as u64);
    d.seek(0).unwrap();
    assert_eq!(read_opus_bits(d.as_mut(), total + 1), expected);

    let chained = dir.0.join("chained.opus");
    fs::write(&chained, [bytes.as_slice(), bytes.as_slice()].concat()).unwrap();
    let e = open_local_opus(&chained, None).err().unwrap();
    assert_eq!(e.kind(), io::ErrorKind::Unsupported);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires local ffmpeg and ffprobe with their Opus encoder/decoder"]
fn ffmpeg_exact_opus_lowdelay_stereo_preskip_and_tail() {
    use ddb_decoders::ffmpeg_extra::open_local_opus;

    let dir = Scratch::new("opus-stereo");
    let source = dir.0.join("source.wav");
    let encoded = dir.0.join("lowdelay.opus");
    let total = 48_117;
    wave(&source, total as u32, 2);
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-nostdin", "-y", "-i"])
        .arg(&source)
        .args([
            "-c:a",
            "libopus",
            "-application",
            "lowdelay",
            "-frame_duration",
            "10",
        ])
        .arg(&encoded)
        .status()
        .unwrap();
    assert!(status.success());
    let expected = opus_reference(&encoded, total * 2);
    assert!(expected.chunks_exact(2).any(|p| p[0] != p[1]));

    let mut d = open_local_opus(&encoded, None).unwrap();
    assert_eq!(d.total_frames(), Some(total as u64));
    assert_eq!(d.format().channels, 2);
    assert_eq!(d.format().channel_mask, 3);
    for offset in [0, 887, total - 500, 500, total - 273, total, 119] {
        d.seek(offset as u64).unwrap();
        assert_eq!(
            read_opus_bits(d.as_mut(), 721),
            expected[2 * offset..2 * (offset + 721).min(total)]
        );
    }
}

#[cfg(target_os = "linux")]
fn encode_opus_chapters(input: &Path, out: &Path, fields: &[&str]) {
    let mut ffmpeg = Command::new("ffmpeg");
    ffmpeg
        .args(["-v", "error", "-nostdin", "-y", "-i"])
        .arg(input)
        .args(["-c:a", "libopus"]);
    for field in fields {
        ffmpeg.args(["-metadata:s:a:0", field]);
    }
    assert!(ffmpeg.arg(out).status().unwrap().success());
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires local ffmpeg and ffprobe with their Opus encoder/decoder"]
fn ffmpeg_opus_chapter_proof_matches_all_cold_ranges_and_full_decoded_audio() {
    use ddb_decoders::ffmpeg_extra::{
        local_opus_chapters, local_opus_chapters_with_cancel, open_local_opus,
        open_local_opus_chapter_with_cancel,
    };
    use std::sync::atomic::AtomicBool;

    let dir = Scratch::new("opus-chapters");
    let source = dir.0.join("cold.wav");
    let encoded = dir.0.join("cold.opus");
    let total = 5 * 48_000 + 89;
    wave(&source, total as u32, 2);
    encode_opus_chapters(
        &source,
        &encoded,
        &[
            "CHAPTER001=00:00:00.000",
            "CHAPTER001NAME=Beginning",
            "CHAPTER002=00:00:00.123456789",
            "CHAPTER002NAME=Off-grid",
            "CHAPTER003=00:00:04.123456",
            "CHAPTER003NAME=Finale",
        ],
    );

    let bytes = fs::read(&encoded).unwrap();
    let serial = u32::from_le_bytes(bytes[14..18].try_into().unwrap());
    let header = 27 + usize::from(bytes[26]);
    assert_eq!(&bytes[header..header + 8], b"OpusHead");
    let pre_skip = u16::from_le_bytes(bytes[header + 10..header + 12].try_into().unwrap());
    assert!(pre_skip > 0);
    let mut at = 0;
    let mut eos = None;
    while at < bytes.len() {
        assert_eq!(&bytes[at..at + 4], b"OggS");
        let next = at + 27 + usize::from(bytes[at + 26]);
        let size = bytes[at + 27..next]
            .iter()
            .map(|&v| usize::from(v))
            .sum::<usize>();
        if bytes[at + 5] & 4 != 0 {
            assert_eq!(next + size, bytes.len());
            eos = Some(u64::from_le_bytes(
                bytes[at + 6..at + 14].try_into().unwrap(),
            ));
        }
        at = next + size;
    }
    let eos = eos.unwrap();
    assert_eq!(eos, total as u64 + u64::from(pre_skip));
    // The ordinary libopus encoder uses 960-sample packets here. EOS is
    // intentionally not on that grid, so padding must not reach the cache.
    assert_ne!(eos % 960, 0);
    let run = AtomicBool::new(false);
    let cancelled = AtomicBool::new(true);
    assert_eq!(
        local_opus_chapters_with_cancel(&encoded, None, &cancelled)
            .unwrap_err()
            .kind(),
        io::ErrorKind::Interrupted
    );

    let found = local_opus_chapters(&encoded, Some(serial))
        .unwrap()
        .unwrap();
    assert_eq!((found.serial, found.total_frames), (serial, total as u64));
    assert_eq!(local_opus_chapters(&encoded, None).unwrap().unwrap(), found);
    assert_eq!(
        local_opus_chapters(&encoded, Some(serial.wrapping_add(1)))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    let mut meta = Local(File::open(&encoded).unwrap());
    let raw = ddb_decoders::read_chapters(&mut meta, Some(serial)).unwrap();
    assert_eq!(raw[1].start, std::time::Duration::from_nanos(123_456_789));
    assert_eq!(raw[2].start, std::time::Duration::from_nanos(4_123_456_000));

    let expected = opus_reference(&encoded, total * 2);
    let mut joined = Vec::new();
    let want = [
        ("Beginning", 0, 5926),
        ("Off-grid", 5926, 197_926),
        ("Finale", 197_926, total),
    ];
    assert_eq!(found.ranges.len(), want.len());
    for (chapter, (name, start, end)) in found.ranges.iter().zip(want) {
        assert_eq!(chapter.title, name);
        assert_eq!(chapter.range.start, start as u64);
        assert_eq!(chapter.range.end, Some(end as u64));
        let mut reader =
            open_local_opus_chapter_with_cancel(&encoded, found.serial, chapter.range, &run)
                .unwrap();
        assert_eq!(reader.position(), start as u64);
        for at in [start + 7, end - 173, start + 1] {
            reader.seek(at as u64).unwrap();
            assert_eq!(
                read_opus_bits(reader.as_mut(), 129),
                expected[2 * at..2 * (at + 129)]
            );
        }
        assert_eq!(
            open_local_opus_chapter_with_cancel(&encoded, found.serial, chapter.range, &cancelled)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::Interrupted
        );
        reader.seek(start as u64).unwrap();
        let slice = read_opus_bits(reader.as_mut(), end - start);
        assert_eq!(slice, expected[start * 2..end * 2]);
        joined.extend(slice);

        let mut cold_end = open_local_opus(&encoded, Some(found.serial)).unwrap();
        cold_end.seek(end as u64).unwrap();
        assert_eq!(
            read_opus_bits(cold_end.as_mut(), 1),
            expected[2 * end..2 * (end + 1).min(total)]
        );
    }
    assert_eq!(joined, expected);
    let chained = dir.0.join("chapter-chain.opus");
    fs::write(&chained, [bytes.as_slice(), bytes.as_slice()].concat()).unwrap();
    assert_eq!(
        local_opus_chapters(&chained, Some(serial))
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );
    // A non-verified chapter source can still open via the ordinary
    // optional fallback; this is not a claim that all chain links play.
    let mut whole = open_local(&chained, None).unwrap();
    assert_eq!(read_opus_bits(whole.as_mut(), 256).len(), 512);
    assert_eq!(
        PcmFactory
            .open(Box::new(Local(File::open(&encoded).unwrap())), None)
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::Unsupported
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires local ffmpeg and ffprobe with their Opus encoder/decoder"]
fn ffmpeg_opus_chapter_proof_refuses_hidden_audio_or_any_boundary_beyond_budget() {
    use ddb_decoders::ffmpeg_extra::{local_opus_chapters, open_local_opus, OPUS_SEEK_MAX_FRAMES};

    let dir = Scratch::new("opus-chapter-refusal");
    let source = dir.0.join("short.wav");
    wav(&source, 48_011);
    let path = dir.0.join("short.opus");
    encode_opus_chapters(&source, &path, &[]);
    assert!(local_opus_chapters(&path, None).unwrap().is_none());
    encode_opus_chapters(
        &source,
        &path,
        &[
            "CHAPTER001=00:00:00.1234",
            "CHAPTER001NAME=Would drop lead-in",
        ],
    );
    let e = local_opus_chapters(&path, None).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Unsupported);
    assert!(e.to_string().contains("whole audible interval"));
    assert_eq!(
        open_local_opus(&path, None).unwrap().total_frames(),
        Some(48_011)
    );

    encode_opus_chapters(
        &source,
        &path,
        &["CHAPTER001=00:00:00.0", "CHAPTER002=00:00:01.003"],
    );
    assert_eq!(
        local_opus_chapters(&path, None).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        open_local_opus(&path, None).unwrap().total_frames(),
        Some(48_011)
    );

    let limit = OPUS_SEEK_MAX_FRAMES;
    let w = dir.0.join("budget.wav");
    let encoded = dir.0.join("budget.opus");
    let fields = ["CHAPTER001=00:00:00.0", "CHAPTER002=00:00:12.345678"];
    for n in [limit, limit + 1] {
        wav(&w, n as u32);
        encode_opus_chapters(&w, &encoded, &fields);
        let result = local_opus_chapters(&encoded, None);
        if n == limit {
            let accepted = result.unwrap().unwrap();
            assert_eq!(accepted.total_frames, limit);
            assert_eq!(accepted.ranges[1].range.end, Some(limit));
        } else {
            let refusal = result.unwrap_err();
            assert_eq!(refusal.kind(), io::ErrorKind::Unsupported);
            assert!(refusal.to_string().contains("30-second cold seek budget"));
            let mut whole = open_local_opus(&encoded, None).unwrap();
            assert_eq!(whole.total_frames(), Some(n));
            assert_eq!(whole.position(), 0);
            assert_eq!(read_opus_bits(whole.as_mut(), 9).len(), 9);
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires local ffmpeg and ffprobe with their Opus encoder/decoder"]
fn ffmpeg_opus_selected_chapter_validates_current_range_and_keeps_the_checked_fd() {
    use ddb_decoders::ffmpeg_extra::{local_opus_chapters, open_local_opus_chapter};
    use ddb_plugin_api::TrackRange;

    let dir = Scratch::new("opus-chapter-fd");
    let source = dir.0.join("source.wav");
    let encoded = dir.0.join("story.opus");
    let total = 96_113;
    wav(&source, total as u32);
    encode_opus_chapters(
        &source,
        &encoded,
        &["CHAPTER001=00:00:00.0", "CHAPTER002=00:00:00.500000"],
    );
    let layout = local_opus_chapters(&encoded, None).unwrap().unwrap();
    let selected = layout.ranges[1].range;
    assert_eq!(
        selected,
        TrackRange {
            start: 24_000,
            end: Some(total as u64)
        }
    );
    let serial = layout.serial;
    let expected = opus_reference(&encoded, total);
    let wrong = TrackRange {
        start: selected.start + 1,
        end: selected.end,
    };
    let e = open_local_opus_chapter(&encoded, serial, wrong)
        .err()
        .unwrap();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(
        open_local_opus_chapter(&encoded, serial.wrapping_add(1), selected)
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    let mut pinned = open_local_opus_chapter(&encoded, serial, selected).unwrap();
    assert_eq!(pinned.position(), selected.start);
    assert_eq!(pinned.total_frames(), Some(total as u64));
    assert_eq!(
        read_opus_bits(pinned.as_mut(), 513),
        expected[24_000..24_513]
    );

    // A metadata-only edit of the synthetic file changes one chapter but
    // deliberately retains the serial, exact audible length and audio.
    let mut bytes = fs::read(&encoded).unwrap();
    let old = b"CHAPTER002=00:00:00.500000";
    let new = b"CHAPTER002=00:00:00.750000";
    let mut page_at = 0;
    loop {
        let body = page_at + 27 + usize::from(bytes[page_at + 26]);
        let end = body
            + bytes[page_at + 27..body]
                .iter()
                .map(|&v| usize::from(v))
                .sum::<usize>();
        if let Some(i) = bytes[body..end]
            .windows(old.len())
            .position(|w| w.eq_ignore_ascii_case(old))
        {
            bytes[body + i..body + i + new.len()].copy_from_slice(new);
            bytes[page_at + 22..page_at + 26].fill(0);
            let crc = bytes[page_at..end].iter().fold(0u32, |mut crc, &byte| {
                crc ^= u32::from(byte) << 24;
                for _ in 0..8 {
                    crc = (crc << 1) ^ if crc >> 31 != 0 { 0x04c1_1db7 } else { 0 };
                }
                crc
            });
            bytes[page_at + 22..page_at + 26].copy_from_slice(&crc.to_le_bytes());
            break;
        }
        page_at = end;
        assert!(
            page_at < bytes.len(),
            "encoder did not retain the chapter tag"
        );
    }
    fs::rename(&encoded, dir.0.join("old-source.opus")).unwrap();
    fs::write(&encoded, bytes).unwrap();
    let updated = local_opus_chapters(&encoded, Some(serial))
        .unwrap()
        .unwrap();
    assert_eq!(updated.total_frames, layout.total_frames);
    assert_eq!(updated.ranges[1].range.start, 36_000);
    let err = open_local_opus_chapter(&encoded, serial, selected)
        .err()
        .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(err.to_string().contains("refresh chapters"));
    let mut reopened = open_local_opus_chapter(&encoded, serial, updated.ranges[1].range).unwrap();
    assert_eq!(reopened.position(), 36_000);
    assert_eq!(
        read_opus_bits(reopened.as_mut(), 19),
        expected[36_000..36_019]
    );

    // The prepared stream can still seek after both the replacement and
    // the original (now renamed) synthetic file cease to be playable.
    fs::write(&encoded, b"not Ogg audio").unwrap();
    fs::write(dir.0.join("old-source.opus"), b"not Ogg audio").unwrap();
    pinned.seek(selected.start).unwrap();
    assert_eq!(
        read_opus_bits(pinned.as_mut(), 1751),
        expected[24_000..25_751]
    );
}
