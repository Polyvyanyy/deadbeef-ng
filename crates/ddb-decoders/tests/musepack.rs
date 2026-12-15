use ddb_decoders::PcmFactory;
use ddb_plugin_api::{AudioMut, Decoder, DecoderFactory, Encoding, Media};
use oxideav_musepack::{
    sv7_file_decode::decode_sv7_file,
    sv7_pcm_encode::{encode_sv7_from_pcm_s16, Sv7EncodedStream, Sv7EncoderSettings},
    sv8_decode::decode_sv8_stream,
    sv8_file_encode::{encode_sv8_from_pcm_s16, Sv8EncoderSettings},
    synthesis::SYNTHESIS_PRIME_SAMPLES,
};
use std::{
    fs,
    io::{self, Cursor, Read, Seek, SeekFrom, Write},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

struct Source {
    bytes: Cursor<Vec<u8>>,
    consumed: Arc<AtomicUsize>,
}
impl Read for Source {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        let n = self.bytes.read(data)?;
        self.consumed.fetch_add(n, Ordering::Relaxed);
        Ok(n)
    }
}
impl Seek for Source {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.bytes.seek(position)
    }
}
impl Media for Source {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        Some(self.bytes.get_ref().len() as u64)
    }
}

fn two_tones(frames: usize, channels: u8, rate: f64) -> Vec<i16> {
    (0..frames)
        .flat_map(|index| {
            (0..channels).map(move |channel| {
                let hertz = if channel == 0 { 311.0 } else { 977.0 };
                (11_001.0 * (std::f64::consts::TAU * hertz * index as f64 / rate).sin()).round()
                    as i16
            })
        })
        .collect()
}

fn encode(frames: usize, channels: u8) -> Vec<u8> {
    encode_sv8_from_pcm_s16(
        &two_tones(frames, channels, 44_100.0),
        channels,
        0,
        &Sv8EncoderSettings {
            block_power: 1,
            ..Default::default()
        },
    )
    .unwrap()
    .bytes
}

fn native(bytes: Vec<u8>) -> (Box<dyn Decoder>, Arc<AtomicUsize>) {
    let consumed = Arc::new(AtomicUsize::new(0));
    let source = Box::new(Source {
        bytes: Cursor::new(bytes),
        consumed: consumed.clone(),
    });
    (PcmFactory.open(source, None).unwrap(), consumed)
}

fn read_track(decoder: &mut dyn Decoder, frames: usize) -> Vec<f32> {
    let channels = usize::from(decoder.format().channels);
    let mut out = vec![0.0; frames * channels];
    let mut samples = 0;
    while samples < out.len() {
        let got = decoder.read(AudioMut::F32(&mut out[samples..])).unwrap();
        assert_ne!(got, 0);
        samples += got * channels;
    }
    out
}

#[test]
fn sv8_reads_one_packet_and_matches_linear_after_seek() {
    let frames = 38_117;
    let bytes = encode(frames, 2);
    assert_eq!(PcmFactory.probe(&bytes[..32], None), 100);
    let independent_api = decode_sv8_stream(&bytes).unwrap();
    assert!(independent_api.audio_packets > 5);
    let byte_len = bytes.len();
    let (mut decoder, consumed) = native(bytes);
    assert_eq!(decoder.format().rate, 44_100);
    assert_eq!(decoder.format().encoding, Encoding::F32);
    assert_eq!(decoder.format().channel_mask, 3);
    assert_eq!(decoder.total_frames(), Some(frames as u64));
    assert!(consumed.load(Ordering::Relaxed) < 256);
    let mut audio = read_track(decoder.as_mut(), 17);
    assert!(
        consumed.load(Ordering::Relaxed) < byte_len / 2,
        "first output buffered the whole file"
    );
    audio.extend(read_track(decoder.as_mut(), frames - 17));
    assert_eq!(decoder.read(AudioMut::F32(&mut [0.0; 8])).unwrap(), 0);
    assert_eq!(audio.len(), independent_api.pcm.len());
    for (&a, &b) in audio.iter().zip(&independent_api.pcm) {
        assert_eq!(a, (b / 32_768.0) as f32);
    }
    for start in [34_533, 8000, 0, 11_342, 37_108] {
        decoder.seek(start as u64).unwrap();
        assert_eq!(decoder.position(), start as u64);
        assert_eq!(
            read_track(decoder.as_mut(), 107),
            audio[start * 2..(start + 107) * 2]
        );
    }
}

#[test]
fn sv8_mono_trim_preserves_samples_with_leading_silence() {
    let frames = 4608;
    let bytes = encode(frames, 1);
    let comparison = decode_sv8_stream(&bytes).unwrap();
    assert!(comparison.header.beginning_silence > 0);
    let (mut decoder, _) = native(bytes);
    assert_eq!(decoder.format().channel_mask, 4);
    assert_eq!(decoder.total_frames(), Some(frames as u64));
    let pcm = read_track(decoder.as_mut(), frames);
    assert_eq!(pcm.len(), comparison.pcm.len());
    assert_eq!(decoder.read(AudioMut::F32(&mut [0.0; 8])).unwrap(), 0);
    for (&a, &b) in pcm.iter().zip(&comparison.pcm) {
        assert_eq!(a, (b / 32_768.0) as f32);
    }
}

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[test]
#[ignore = "independent SV8 reference decoder requires ffmpeg"]
fn sv8_matches_independent_ffmpeg_after_known_priming() {
    let frames = 38_117;
    let bytes = encode(frames, 2);
    let prime = decode_sv8_stream(&bytes).unwrap().header.beginning_silence as usize
        + SYNTHESIS_PRIME_SAMPLES;
    assert_ffmpeg_matches("sv8", bytes, prime, frames);
}

fn assert_ffmpeg_matches(version: &str, bytes: Vec<u8>, prime: usize, frames: usize) {
    let path =
        std::env::temp_dir().join(format!("ddb-{version}-oracle-{}.mpc", std::process::id()));
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    let file = Temp(path);
    output.write_all(&bytes).unwrap();
    drop(output);
    let decoded = Command::new("ffmpeg")
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(&file.0)
        .args(["-c:a", "pcm_s16le", "-f", "s16le", "pipe:1"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        decoded.status.success(),
        "FFmpeg decoder failed: {}",
        String::from_utf8_lossy(&decoded.stderr)
    );
    let (mut decoder, _) = native(bytes);
    let pcm = read_track(decoder.as_mut(), frames);
    let reference = decoded
        .stdout
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect::<Vec<_>>();
    assert!(reference.len() >= 2 * (prime + frames));
    let refs = &reference[2 * prime..2 * (prime + frames)];
    let (mut noise, mut signal) = (0.0, 0.0);
    let mut worst = 0i32;
    for (&a, &b) in pcm.iter().zip(refs) {
        let diff = (f64::from(a) * 32_768.0).round() as i32 - i32::from(b);
        worst = worst.max(diff.abs());
        noise += f64::from(diff).powi(2);
        signal += f64::from(b).powi(2);
    }
    let snr = 10.0 * (signal / noise).log10();
    println!("{version}: {frames} frames, maximum {worst} LSB, SNR {snr:.2} dB");
    assert!(worst <= 2, "deviation exceeds 2 LSB: {worst}");
    assert!(snr > 75.0, "deviation from FFmpeg: {snr:.2} dB");
}

fn encode_sv7(frames: usize) -> Sv7EncodedStream {
    encode_sv7_from_pcm_s16(
        &two_tones(frames, 2, 48_000.0),
        2,
        1,
        &Sv7EncoderSettings::default(),
    )
    .unwrap()
}

#[test]
fn sv7_stereo_word_stream_reads_and_seeks_with_coded_gapless_tail() {
    let frames = 32 * 1152;
    let encoded = encode_sv7(frames);
    assert!(encoded.flush_frame);
    assert_eq!(PcmFactory.probe(&encoded.bytes[..28], None), 100);
    let reference = decode_sv7_file(&encoded.bytes).unwrap();
    // A leading tag may end between physical word boundaries.
    let mut bytes = b"ID3\x04\0\0\0\0\0\x03ABC".to_vec();
    bytes.extend(encoded.bytes);
    let byte_len = bytes.len();
    let (mut decoder, consumed) = native(bytes);
    assert!(consumed.load(Ordering::Relaxed) < 100);
    assert_eq!(decoder.format().rate, 48_000);
    assert_eq!(decoder.format().encoding, Encoding::F32);
    assert_eq!(decoder.format().channel_mask, 3);
    assert_eq!(decoder.total_frames(), Some(frames as u64));
    let mut pcm = read_track(decoder.as_mut(), 23);
    assert!(consumed.load(Ordering::Relaxed) < byte_len / 2);
    pcm.extend(read_track(decoder.as_mut(), frames - 23));
    assert_eq!(decoder.read(AudioMut::F32(&mut [0.0; 8])).unwrap(), 0);
    assert_eq!(decoder.position(), frames as u64);
    assert_eq!(pcm.len(), reference.pcm.len());
    assert!(reference
        .pcm
        .iter()
        .zip(&pcm)
        .all(|(&a, &b)| (a / 32_768.0) as f32 == b));
    for start in [7 * 1152 - 482, frames - 43, 0, 701, 22_637] {
        let n = 100.min(frames - start);
        decoder.seek(start as u64).unwrap();
        assert_eq!(decoder.position(), start as u64);
        assert_eq!(
            read_track(decoder.as_mut(), n),
            pcm[start * 2..(start + n) * 2]
        );
    }
}

#[test]
fn sv7_classic_nongapless_window_excludes_the_synthesis_delay() {
    let sample_count = 8 * 1152 - 481;
    let mut encoded = encode_sv7(sample_count);
    assert!(!encoded.flush_frame);
    let reference = decode_sv7_file(&encoded.bytes).unwrap();
    // Clear only the gapless flag (bit 160, in the fifth little-endian word).
    encoded.bytes[23] &= 0x7f;
    let (mut decoder, _) = native(encoded.bytes);
    assert_eq!(decoder.total_frames(), Some(sample_count as u64));
    let pcm = read_track(decoder.as_mut(), sample_count);
    assert_eq!(decoder.read(AudioMut::F32(&mut [0.0; 8])).unwrap(), 0);
    assert_eq!(pcm.len(), reference.pcm.len());
    assert!(reference
        .pcm
        .iter()
        .zip(&pcm)
        .all(|(&a, &b)| (a / 32_768.0) as f32 == b));
}

#[test]
#[ignore = "independent SV7 reference decoder requires ffmpeg"]
fn sv7_matches_independent_ffmpeg_for_the_entire_gapless_window() {
    let frames = 23_488;
    let encoded = encode_sv7(frames);
    assert!(!encoded.flush_frame);
    assert_ffmpeg_matches("sv7", encoded.bytes, SYNTHESIS_PRIME_SAMPLES, frames);
}
