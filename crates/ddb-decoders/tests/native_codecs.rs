use ddb_decoders::PcmFactory;
use ddb_plugin_api::{AudioMut, Decoder, DecoderFactory, Encoding, Media};
use std::{
    fs,
    io::{self, Cursor, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

struct Bytes {
    data: Cursor<Vec<u8>>,
    dropped: Option<Arc<AtomicUsize>>,
}

impl Read for Bytes {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.data.read(out)
    }
}
impl Seek for Bytes {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.data.seek(to)
    }
}
impl Media for Bytes {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        Some(self.data.get_ref().len() as u64)
    }
}
impl Drop for Bytes {
    fn drop(&mut self) {
        if let Some(dropped) = &self.dropped {
            dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn native(b: Vec<u8>) -> Box<dyn Decoder> {
    PcmFactory
        .open(
            Box::new(Bytes {
                data: Cursor::new(b),
                dropped: None,
            }),
            None,
        )
        .unwrap()
}

struct Scratch(PathBuf);
impl Scratch {
    fn new(label: &str) -> Self {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("codec-test-{label}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn ffi_oracle(input: &Path, extra: &[&str], output: &Path) -> Output {
    let result = Command::new("ffmpeg")
        .args(["-v", "error", "-nostdin", "-y", "-i"])
        .arg(input)
        .args(extra)
        .arg(output)
        .stdin(Stdio::null())
        .output()
        .expect("FFmpeg is only required for the independent codec tests");
    assert!(
        result.status.success(),
        "FFmpeg oracle failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    result
}

fn waveform(rate: u32, frames: u32, channels: u16) -> Vec<i32> {
    let tau = std::f64::consts::TAU;
    (0..frames)
        .flat_map(|i| {
            (0..channels).map(move |c| {
                let time = f64::from(i) / f64::from(rate);
                let primary = f64::from(if c == 0 { 137 } else { 911 });
                ((0.5 * (tau * primary * time).sin() + 0.2 * (tau * 983.0 * time).sin())
                    * 8_388_000.0)
                    .round() as i32
            })
        })
        .collect()
}

fn wav24(path: &Path, pcm: &[i32], rate: u32, channels: u16) {
    let size = pcm.len() as u32 * 3;
    let align = channels * 3;
    let mut b = b"RIFF".to_vec();
    b.extend((36 + size + size % 2).to_le_bytes());
    b.extend(b"WAVEfmt ");
    b.extend(16u32.to_le_bytes());
    b.extend(1u16.to_le_bytes());
    b.extend(channels.to_le_bytes());
    b.extend(rate.to_le_bytes());
    b.extend((rate * u32::from(align)).to_le_bytes());
    b.extend(align.to_le_bytes());
    b.extend(24u16.to_le_bytes());
    b.extend(b"data");
    b.extend(size.to_le_bytes());
    for s in pcm {
        b.extend(&s.to_le_bytes()[..3]);
    }
    if size % 2 != 0 {
        b.push(0);
    }
    fs::write(path, b).unwrap();
}

fn read_f32(d: &mut dyn Decoder, maximum_frames: usize) -> Vec<f32> {
    assert_eq!(d.format().channels, 1);
    let mut data = Vec::new();
    let mut buffer = [0.0; 733];
    loop {
        let count = d.read(AudioMut::F32(&mut buffer)).unwrap();
        if count == 0 {
            break;
        }
        data.extend_from_slice(&buffer[..count]);
        assert!(data.len() <= maximum_frames, "unexpectedly long stream");
    }
    data
}

fn assert_close(actual: &[f32], reference: &[f32], min_snr_db: f64) {
    assert_eq!(actual.len(), reference.len());
    let (mut signal, mut noise) = (0.0, 0.0);
    for (&a, &b) in actual.iter().zip(reference) {
        let (a, b) = (f64::from(a), f64::from(b));
        assert!(a.is_finite() && b.is_finite());
        signal += b * b;
        noise += (a - b) * (a - b);
    }
    assert!(signal > 0.001, "expected a non-silent reference");
    let snr = 10.0 * (signal / noise).log10();
    assert!(
        snr > min_snr_db,
        "SNR {snr:.2} dB, expected > {min_snr_db} dB"
    );
}

fn assert_float_seek(d: &mut dyn Decoder, linear: &[f32], points: &[usize]) {
    let mut buffer = [0.0; 67];
    for &start in points {
        d.seek(start as u64).unwrap();
        assert_eq!(d.position(), start as u64);
        let mut done = 0;
        while done < buffer.len() {
            let count = d.read(AudioMut::F32(&mut buffer[done..])).unwrap();
            assert_ne!(count, 0);
            done += count;
        }
        assert_close(&buffer, &linear[start..start + buffer.len()], 52.0);
    }
}

#[test]
#[ignore = "independent encode and PCM oracle require ffmpeg with libmp3lame"]
fn mp3_mono_11025_preserves_length_and_tone_with_gapless_trim() {
    let dir = Scratch::new("mp3");
    let source = dir.0.join("source.wav");
    let encoded = dir.0.join("mono.mp3");
    let rate = 11_025;
    let frames = 19_703;
    wav24(&source, &waveform(rate, frames, 1), rate, 1);
    ffi_oracle(
        &source,
        &["-c:a", "libmp3lame", "-b:a", "32k", "-write_xing", "1"],
        &encoded,
    );
    let mut d = native(fs::read(&encoded).unwrap());
    assert_eq!(d.format().encoding, Encoding::F32);
    assert_eq!(d.format().rate, rate);
    assert_eq!(d.total_frames(), Some(u64::from(frames)));
    let linear = read_f32(d.as_mut(), frames as usize);
    assert_eq!(linear.len(), frames as usize);
    let output = ffi_oracle(
        &encoded,
        &["-c:a", "pcm_f32le", "-f", "f32le"],
        Path::new("pipe:1"),
    );
    let reference = output
        .stdout
        .chunks_exact(4)
        .map(|v| f32::from_le_bytes(v.try_into().unwrap()))
        .collect::<Vec<_>>();
    assert_close(&linear, &reference, 55.0);
    assert_float_seek(d.as_mut(), &linear, &[13_304, 4000, 0, 18_913]);
}

#[test]
#[ignore = "independent Ogg Vorbis encode requires ffmpeg with libvorbis"]
fn vorbis_oga_or_extensionless_keeps_pcm_granule_length_and_seek() {
    let dir = Scratch::new("vorbis");
    let source = dir.0.join("source.wav");
    let encoded = dir.0.join("song.oga");
    let rate = 48_000;
    let frames = 71_333;
    wav24(&source, &waveform(rate, frames, 1), rate, 1);
    ffi_oracle(&source, &["-c:a", "libvorbis", "-q:a", "5"], &encoded);
    let bytes = fs::read(&encoded).unwrap();
    assert_eq!(PcmFactory.probe(&bytes[..32], Some("oga")), 100);
    assert_eq!(PcmFactory.probe(&bytes[..32], None), 100);
    let mut d = native(bytes);
    assert_eq!(d.format().encoding, Encoding::F32);
    assert_eq!(d.format().rate, rate);
    let linear = read_f32(d.as_mut(), frames as usize);
    assert_eq!(linear.len(), frames as usize);
    assert_float_seek(d.as_mut(), &linear, &[63_447, 4_088, 0, 70_943]);
}

#[test]
#[ignore = "independent ALAC fixture encoder requires ffmpeg"]
fn alac_24bit_is_exact_across_packets_and_releases_media() {
    let dir = Scratch::new("alac");
    let source = dir.0.join("source.wav");
    let encoded = dir.0.join("song.m4a");
    let rate = 48_000;
    let frames = 12_111;
    let samples = waveform(rate, frames, 2);
    wav24(&source, &samples, rate, 2);
    ffi_oracle(
        &source,
        &[
            "-c:a",
            "alac",
            "-sample_fmt",
            "s32p",
            "-bits_per_raw_sample",
            "24",
        ],
        &encoded,
    );
    let dropped = Arc::new(AtomicUsize::new(0));
    let bytes = fs::read(&encoded).unwrap();
    let mut d = PcmFactory
        .open(
            Box::new(Bytes {
                data: Cursor::new(bytes),
                dropped: Some(dropped.clone()),
            }),
            None,
        )
        .unwrap();
    assert_eq!(d.format().encoding, Encoding::S32 { valid_bits: 24 });
    assert_eq!(d.format().rate, rate);
    assert_eq!(d.format().channels, 2);
    assert_eq!(d.total_frames(), Some(u64::from(frames)));
    let mut buffer = [0; 258];
    let expected = samples.into_iter().map(|x| x << 8).collect::<Vec<_>>();
    let mut all = Vec::new();
    loop {
        let n = d.read(AudioMut::S32(&mut buffer)).unwrap();
        if n == 0 {
            break;
        }
        all.extend_from_slice(&buffer[..n * 2]);
    }
    assert_eq!(all, expected);
    for start in [4095, 254, 8911, 0] {
        d.seek(start as u64).unwrap();
        let mut done = 0;
        while done < buffer.len() {
            let count = d.read(AudioMut::S32(&mut buffer[done..])).unwrap();
            assert_ne!(count, 0);
            done += count * 2;
        }
        assert_eq!(buffer, expected[start * 2..start * 2 + buffer.len()]);
    }
    assert_eq!(dropped.load(Ordering::Relaxed), 0);
    drop(d);
    assert_eq!(dropped.load(Ordering::Relaxed), 1);
}

#[test]
fn aiff_big_endian_24bit_respects_sound_offset_and_trailing_chunks() {
    let pcm: [i32; 8] = [
        0x7ffffa, -0x7ffff9, 0x345678, -0x000001, -0x800000, 0x7fffff, 0, -0x7f0080,
    ];
    let mut data = b"FORM".to_vec();
    data.extend((46 + 4 + 12 + (pcm.len() * 3) as u32).to_be_bytes());
    data.extend(b"AIFFCOMM");
    data.extend(18u32.to_be_bytes());
    data.extend(2u16.to_be_bytes());
    data.extend(4u32.to_be_bytes());
    data.extend(24u16.to_be_bytes());
    data.extend([0x40, 0x0e, 0xac, 0x44, 0, 0, 0, 0, 0, 0]); // 44.1 kHz extended float.
    data.extend(b"SSND");
    data.extend((12 + (pcm.len() * 3) as u32).to_be_bytes());
    data.extend(4u32.to_be_bytes()); // Number of leading alignment bytes.
    data.extend(0u32.to_be_bytes()); // No block-size requirement.
    data.extend([0xaa; 4]);
    for s in pcm {
        data.extend(&s.to_be_bytes()[1..]);
    }
    data.extend(b"NAME");
    data.extend(3u32.to_be_bytes());
    data.extend(b"tag\0");
    let mut d = native(data);
    assert_eq!(d.format().encoding, Encoding::S32 { valid_bits: 24 });
    assert_eq!(d.format().rate, 44_100);
    assert_eq!(d.total_frames(), Some(4));
    let mut out = [0; 8];
    assert_eq!(d.read(AudioMut::S32(&mut out)).unwrap(), 4);
    assert_eq!(out, pcm.map(|s| s << 8));
    assert_eq!(d.read(AudioMut::S32(&mut out)).unwrap(), 0);
    d.seek(2).unwrap();
    assert_eq!(d.read(AudioMut::S32(&mut out[..4])).unwrap(), 2);
    assert_eq!(
        out[..4],
        pcm[4..].iter().map(|&s| s << 8).collect::<Vec<_>>()
    );
}

#[test]
fn failed_open_releases_media() {
    let dropped = Arc::new(AtomicUsize::new(0));
    let failure = PcmFactory.open(
        Box::new(Bytes {
            data: Cursor::new(b"not a recognized audio container".to_vec()),
            dropped: Some(dropped.clone()),
        }),
        None,
    );
    assert!(failure.is_err());
    assert_eq!(dropped.load(Ordering::Relaxed), 1);
}
