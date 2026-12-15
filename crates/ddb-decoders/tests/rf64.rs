use ddb_decoders::PcmFactory;
use ddb_plugin_api::{AudioMut, Decoder, DecoderFactory, Encoding, Format, Media};
use std::{
    fs::{self, File},
    io::{self, Cursor, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

struct Source<T>(T, u64);
impl<T: Read> Read for Source<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}
impl<T: Seek> Seek for Source<T> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.0.seek(to)
    }
}
impl<T: Read + Seek + Send + Sync> Media for Source<T> {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        Some(self.1)
    }
}

fn open(bytes: Vec<u8>) -> io::Result<Box<dyn Decoder>> {
    let len = bytes.len() as u64;
    PcmFactory.open(Box::new(Source(Cursor::new(bytes), len)), None)
}

fn file(path: &Path) -> Box<dyn Decoder> {
    let file = File::open(path).unwrap();
    let len = file.metadata().unwrap().len();
    PcmFactory.open(Box::new(Source(file, len)), None).unwrap()
}

struct Scratch(PathBuf);
impl Scratch {
    fn new(label: &str) -> Self {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("rf64-{label}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(tool: &str, args: &[&str]) -> Vec<u8> {
    let out = Command::new(tool)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("independent RF64 test needs local FFmpeg/FFprobe");
    assert!(
        out.status.success(),
        "{}: {}",
        tool,
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

#[test]
#[ignore = "requires local FFmpeg/FFprobe"]
fn ffmpeg_forced_rf64_and_ordinary_riff_share_exact_pcm_and_clock() {
    let scratch = Scratch::new("forced");
    for (codec, wire_codec, wire, encoding) in [
        (
            "pcm_s16le",
            "pcm_s32le",
            "s32le",
            Encoding::S32 { valid_bits: 16 },
        ),
        (
            "pcm_s24le",
            "pcm_s32le",
            "s32le",
            Encoding::S32 { valid_bits: 24 },
        ),
        (
            "pcm_s32le",
            "pcm_s32le",
            "s32le",
            Encoding::S32 { valid_bits: 32 },
        ),
        ("pcm_f32le", "pcm_f32le", "f32le", Encoding::F32),
    ] {
        let mut expected = Vec::new();
        for (mode, signature) in [("never", b"RIFF"), ("always", b"RF64")] {
            let path = scratch.0.join(format!("{codec}-{mode}.wav"));
            let path_arg = path.to_str().unwrap();
            let _ = run(
                "ffmpeg",
                &[
                    "-v",
                    "error",
                    "-nostdin",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "aevalsrc=0.65*sin(2*PI*997*t)|0.35*cos(2*PI*223*t):s=192000:c=stereo",
                    "-af",
                    "atrim=end_sample=6157",
                    "-c:a",
                    codec,
                    "-rf64",
                    mode,
                    path_arg,
                ],
            );
            let bytes = fs::read(&path).unwrap();
            assert_eq!(&bytes[..4], signature);
            assert_eq!(PcmFactory.probe(&bytes[..12], Some(".wav")), 100, "{mode}");
            let clock = run(
                "ffprobe",
                &[
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=sample_rate,duration_ts",
                    "-of",
                    "default=nw=1",
                    path_arg,
                ],
            );
            assert_eq!(&clock, b"sample_rate=192000\nduration_ts=6157\n");
            let reference = run(
                "ffmpeg",
                &[
                    "-v", "error", "-nostdin", "-i", path_arg, "-c:a", wire_codec, "-f", wire,
                    "pipe:1",
                ],
            );
            assert_eq!(reference.len(), 6157 * 8);
            if mode == "never" {
                expected = reference.clone();
            } else {
                assert_eq!(reference, expected);
            }
            let mut d = file(&path);
            assert_eq!(
                d.format(),
                Format {
                    rate: 192_000,
                    channels: 2,
                    channel_mask: 3,
                    encoding,
                }
            );
            assert_eq!(d.total_frames(), Some(6157));
            for at in [0, 4097, 31, 6153, 6157] {
                d.seek(at).unwrap();
                let mut samples = vec![0; 777 * 2];
                let mut floats = vec![0.0; 777 * 2];
                let mut actual = Vec::new();
                loop {
                    let n = match encoding {
                        Encoding::F32 => d.read(AudioMut::F32(&mut floats)).unwrap(),
                        _ => d.read(AudioMut::S32(&mut samples)).unwrap(),
                    };
                    if n == 0 {
                        break;
                    }
                    for i in 0..n * 2 {
                        let word = match encoding {
                            Encoding::F32 => floats[i].to_bits(),
                            _ => samples[i] as u32,
                        };
                        actual.extend(word.to_le_bytes());
                    }
                }
                assert_eq!(actual, reference[at as usize * 8..], "{mode} {codec} {at}");
                assert_eq!(d.position(), 6157);
            }
        }
    }
}

fn header(data: u64, channels: u16, bits: u16, valid_bits: u16, mask: u32) -> Vec<u8> {
    let align = channels * (bits / 8);
    let mut out = b"RF64".to_vec();
    out.extend(u32::MAX.to_le_bytes());
    out.extend(b"WAVEds64");
    out.extend(28u32.to_le_bytes());
    out.extend(0u64.to_le_bytes());
    out.extend(data.to_le_bytes());
    out.extend((data / u64::from(align)).to_le_bytes());
    out.extend(0u32.to_le_bytes());
    out.extend(b"fmt ");
    out.extend(40u32.to_le_bytes());
    out.extend(0xfffeu16.to_le_bytes());
    out.extend(channels.to_le_bytes());
    out.extend(192_000u32.to_le_bytes());
    out.extend((192_000u32 * u32::from(align)).to_le_bytes());
    out.extend(align.to_le_bytes());
    out.extend(bits.to_le_bytes());
    out.extend(22u16.to_le_bytes());
    out.extend(valid_bits.to_le_bytes());
    out.extend(mask.to_le_bytes());
    out.extend([
        1, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
    ]);
    out.extend(b"data");
    out.extend(u32::MAX.to_le_bytes());
    let size = out.len() as u64 + data + data % 2 - 8;
    out[20..28].copy_from_slice(&size.to_le_bytes());
    out
}

#[test]
fn exact_non_byte_precision_and_odd_final_padding() {
    let mut bytes = header(9, 1, 24, 20, 4);
    let samples = [i32::MIN, 0x4050_1000, -4096];
    for sample in samples {
        bytes.extend(&sample.to_le_bytes()[1..]);
    }
    bytes.push(0);
    let mut d = open(bytes).unwrap();
    assert_eq!(d.format().encoding, Encoding::S32 { valid_bits: 20 });
    assert_eq!(d.total_frames(), Some(3));
    let mut samples_out = [0; 5];
    assert_eq!(d.read(AudioMut::S32(&mut samples_out)).unwrap(), 3);
    assert_eq!(samples_out[..3], samples);
    assert_eq!(d.read(AudioMut::S32(&mut samples_out)).unwrap(), 0);
    d.seek(1).unwrap();
    assert!(d.seek(4).is_err());
    assert_eq!(d.position(), 1);
    assert_eq!(d.read(AudioMut::S32(&mut samples_out)).unwrap(), 2);
    assert_eq!(samples_out[..2], samples[1..]);
}

#[test]
fn inline_sizes_and_odd_metadata_do_not_change_pcm_coordinates() {
    let mut bytes = header(4, 1, 16, 16, 4);
    let first = bytes.len() - 8;
    bytes[first + 4..first + 8].copy_from_slice(&4u32.to_le_bytes());
    bytes.splice(first..first, b"JUNK\x01\0\0\0x\0".iter().copied());
    bytes.extend([0x01, 0x80, 0x03, 0x40]);
    let inline = bytes.len() as u32 - 8;
    bytes[4..8].copy_from_slice(&inline.to_le_bytes());
    // Inline RIFF/data lengths take precedence over the ds64 replacements.
    bytes[20..36].copy_from_slice(&[0; 16]);
    let mut decoder = open(bytes).unwrap();
    assert_eq!(decoder.total_frames(), Some(2));
    let mut actual = [0; 3];
    assert_eq!(decoder.read(AudioMut::S32(&mut actual)).unwrap(), 2);
    assert_eq!(actual, [i32::MIN + 65536, 0x4003_0000, 0]);
}

#[test]
fn rejects_truncation_contradictory_counts_and_unsupported_subformats() {
    let mut small = header(16, 2, 32, 32, 3);
    small.extend([0; 16]);
    let mut cases = Vec::new();
    cases.push((
        small[..small.len() - 1].to_vec(),
        io::ErrorKind::InvalidData,
    ));
    for (offset, replacement, kind) in [
        (12, b"JUNK".to_vec(), io::ErrorKind::InvalidData),
        (16, 29u32.to_le_bytes().to_vec(), io::ErrorKind::InvalidData),
        (
            20,
            u64::MAX.to_le_bytes().to_vec(),
            io::ErrorKind::InvalidData,
        ),
        (28, 15u64.to_le_bytes().to_vec(), io::ErrorKind::InvalidData),
        (36, 3u64.to_le_bytes().to_vec(), io::ErrorKind::InvalidData),
        (68, 33u16.to_le_bytes().to_vec(), io::ErrorKind::InvalidData),
        (76, 7u32.to_le_bytes().to_vec(), io::ErrorKind::InvalidData),
        (80, 2u32.to_le_bytes().to_vec(), io::ErrorKind::Unsupported),
    ] {
        let mut malformed = small.clone();
        malformed[offset..offset + replacement.len()].copy_from_slice(&replacement);
        cases.push((malformed, kind));
    }
    let mut extended = small;
    extended[16..20].copy_from_slice(&40u32.to_le_bytes());
    extended[44..48].copy_from_slice(&1u32.to_le_bytes());
    extended.splice(48..48, b"JUNK\x04\0\0\0\0\0\0\0".iter().copied());
    let riff_len = extended.len() as u64 - 8;
    extended[20..28].copy_from_slice(&riff_len.to_le_bytes());
    cases.push((extended, io::ErrorKind::Unsupported));
    for (bytes, kind) in cases {
        match open(bytes) {
            Ok(_) => panic!("invalid or unsupported RF64 accepted"),
            Err(error) => assert_eq!(error.kind(), kind, "{error}"),
        }
    }
}

#[test]
#[ignore = "requires local FFmpeg/FFprobe and a filesystem with sparse files"]
fn independently_seeks_beyond_four_gib_in_sparse_rf64() {
    let scratch = Scratch::new("sparse");
    let path = scratch.0.join("wide.wav");
    let far = 536_870_928u64; // byte offset exceeds u32 and time is 2796.202750 s at 192k
    let frames = far + 4;
    let start = header(frames * 8, 2, 32, 32, 3);
    let marker = [
        0x6700_0001,
        -2,
        i32::MIN + 1,
        5,
        -0x4090_9099,
        19,
        128,
        i32::MAX,
    ];
    let marker_bytes: Vec<_> = marker.into_iter().flat_map(i32::to_le_bytes).collect();
    let mut w = File::create(&path).unwrap();
    w.write_all(&start).unwrap();
    w.seek(SeekFrom::Start(start.len() as u64 + far * 8))
        .unwrap();
    w.write_all(&marker_bytes).unwrap();
    drop(w);

    let path_arg = path.to_str().unwrap();
    let count = run(
        "ffprobe",
        &[
            "-v",
            "error",
            "-show_entries",
            "stream=duration_ts",
            "-of",
            "default=nw=1:nk=1",
            path_arg,
        ],
    );
    assert_eq!(count, format!("{frames}\n").as_bytes());
    let suffix = run(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-nostdin",
            "-ss",
            "2796.202750",
            "-i",
            path_arg,
            "-c:a",
            "pcm_s32le",
            "-f",
            "s32le",
            "pipe:1",
        ],
    );
    assert_eq!(suffix, marker_bytes);

    let mut d = file(&path);
    assert_eq!(d.total_frames(), Some(frames));
    let mut out = [0x1234; 12];
    d.seek(far).unwrap();
    assert_eq!(d.read(AudioMut::S32(&mut out)).unwrap(), 4);
    assert_eq!(out[..8], marker);
    assert_eq!(d.read(AudioMut::S32(&mut out)).unwrap(), 0);
    d.seek(far - 1).unwrap();
    assert_eq!(d.read(AudioMut::S32(&mut out)).unwrap(), 5);
    assert_eq!(&out[..2], &[0, 0]);
    assert_eq!(out[2..10], marker);
    d.seek(frames).unwrap();
    assert_eq!(d.read(AudioMut::S32(&mut out)).unwrap(), 0);
}
