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
    let mut b = b"RIFF".to_vec();
    b.extend((36 + count * 2).to_le_bytes());
    b.extend(b"WAVEfmt ");
    b.extend(16u32.to_le_bytes());
    b.extend(1u16.to_le_bytes());
    b.extend(1u16.to_le_bytes());
    b.extend(48_000u32.to_le_bytes());
    b.extend(96_000u32.to_le_bytes());
    b.extend(2u16.to_le_bytes());
    b.extend(16u16.to_le_bytes());
    b.extend(b"data");
    b.extend((count * 2).to_le_bytes());
    for i in 0..count {
        let v = (((i % 137) as i32 - 68) * 400) as i16;
        b.extend(v.to_le_bytes());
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
