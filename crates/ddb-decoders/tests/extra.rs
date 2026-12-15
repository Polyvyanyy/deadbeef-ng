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
