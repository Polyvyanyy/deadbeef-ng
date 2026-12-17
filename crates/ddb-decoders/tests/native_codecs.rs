use ddb_decoders::{PcmFactory, PcmSourceCodec};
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

fn memory_media(b: Vec<u8>) -> Box<dyn Media> {
    Box::new(Bytes {
        data: Cursor::new(b),
        dropped: None,
    })
}

fn native(b: Vec<u8>) -> Box<dyn Decoder> {
    PcmFactory.open(memory_media(b), None).unwrap()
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
    let misnamed = dir.0.join("song.flac");
    fs::rename(encoded, &misnamed).unwrap();
    let bytes = fs::read(misnamed).unwrap();
    assert_eq!(PcmFactory.probe(&bytes[..32], Some("oga")), 100);
    assert_eq!(PcmFactory.probe(&bytes[..32], None), 100);
    let identified = PcmFactory
        .open_with_source_codec(memory_media(bytes.clone()), None)
        .unwrap();
    assert_eq!(identified.source_codec, Some(PcmSourceCodec::Vorbis));
    assert_eq!(PcmSourceCodec::Vorbis.label(), "Vorbis");
    let mut d = native(bytes.clone());
    assert_eq!(d.format().encoding, Encoding::F32);
    assert_eq!(d.format().rate, rate);
    let linear = read_f32(d.as_mut(), frames as usize);
    assert_eq!(linear.len(), frames as usize);
    let mut identified = identified.decoder;
    assert_eq!(read_f32(identified.as_mut(), frames as usize), linear);
    assert_float_seek(identified.as_mut(), &linear, &[63_447, 4_088, 0, 70_943]);
    assert!(PcmFactory
        .open_with_source_codec(memory_media(bytes[..58].to_vec()), None)
        .is_err());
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

#[test]
#[ignore = "independent Ogg Vorbis encode and PCM oracle require ffmpeg with libvorbis"]
fn vorbis_chapter_boundaries_are_cold_backward_and_warm_sample_exact() {
    use ddb_decoders::{read_chapters, resolve_chapter_ranges};
    fn read_stereo(d: &mut dyn Decoder, limit: usize) -> Vec<f32> {
        let mut samples = Vec::new();
        let mut buffer = [0.0; 1241];
        while samples.len() / 2 < limit {
            let avail = (2 * limit - samples.len()).min(buffer.len());
            let n = d.read(AudioMut::F32(&mut buffer[..avail])).unwrap();
            if n == 0 {
                break;
            }
            samples.extend_from_slice(&buffer[..2 * n]);
        }
        samples
    }
    fn exact(a: &[f32], b: &[f32], frame: usize) {
        assert_eq!(a.len(), b.len(), "length at {frame}");
        if let Some(i) = a
            .iter()
            .zip(b)
            .position(|(x, y)| x.to_bits() != y.to_bits())
        {
            panic!(
                "frame {}, channel {} differs: got {:08x} ({:?}), want {:08x} ({:?})",
                frame + i / 2,
                i % 2,
                a[i].to_bits(),
                a[i],
                b[i].to_bits(),
                b[i]
            );
        }
    }

    let dir = Scratch::new("vorbis-chapters");
    let source = dir.0.join("source.wav");
    let encoded = dir.0.join("chapters.oga");
    let rate = 48_000;
    let frames = 432_317;
    let mut pcm = waveform(rate, frames, 2);
    let mut state = 0x7b21_a63f_u32;
    for sample in &mut pcm {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *sample += ((state >> 16) as i32 - 32_768) * 11;
    }
    wav24(&source, &pcm, rate, 2);
    ffi_oracle(
        &source,
        &[
            "-c:a",
            "libvorbis",
            "-q:a",
            "5",
            "-metadata:s:a:0",
            "CHAPTER001=00:00:00.000000000",
            "-metadata:s:a:0",
            "CHAPTER001NAME=Start",
            "-metadata:s:a:0",
            "CHAPTER002=00:00:00.081235111",
            "-metadata:s:a:0",
            "CHAPTER002NAME=Early",
            "-metadata:s:a:0",
            "CHAPTER003=00:00:04.123456000",
            "-metadata:s:a:0",
            "CHAPTER003NAME=Middle",
            "-metadata:s:a:0",
            "CHAPTER004=00:00:08.776543210",
            "-metadata:s:a:0",
            "CHAPTER004NAME=Tail",
        ],
        &encoded,
    );
    let bytes = fs::read(&encoded).unwrap();
    let serial = u32::from_le_bytes(bytes[14..18].try_into().unwrap());
    let new_source = || {
        Box::new(Bytes {
            data: Cursor::new(bytes.clone()),
            dropped: None,
        })
    };
    let mut tags = new_source();
    tags.seek(SeekFrom::Start(17)).unwrap();
    let chapters = read_chapters(tags.as_mut(), Some(serial)).unwrap();
    assert_eq!(tags.stream_position().unwrap(), 17);
    assert_eq!(
        chapters
            .iter()
            .map(|c| c.title.as_str())
            .collect::<Vec<_>>(),
        ["Start", "Early", "Middle", "Tail"]
    );
    let open = || {
        PcmFactory
            .open_for_chapters(new_source(), Some(serial))
            .unwrap()
    };
    let mut linear = open();
    assert_eq!(linear.format().channels, 2);
    assert_eq!(linear.format().rate, rate);
    assert_eq!(linear.total_frames(), Some(u64::from(frames)));
    let ranges = resolve_chapter_ranges(&chapters, rate, linear.total_frames()).unwrap();
    let native = read_stereo(linear.as_mut(), frames as usize + 1);
    assert_eq!(native.len(), 2 * frames as usize);
    let mut joined = Vec::new();
    for (chapter, (start, end)) in ranges.iter().zip([
        (0, 3899),
        (3899, 197_926),
        (197_926, 421_274),
        (421_274, frames as usize),
    ]) {
        assert_eq!(
            (chapter.range.start, chapter.range.end),
            (start as u64, Some(end as u64))
        );
        let mut cold = open();
        cold.seek(start as u64)
            .unwrap_or_else(|e| panic!("cold seek {start}: {e}"));
        assert_eq!(cold.position(), start as u64);
        let here = read_stereo(cold.as_mut(), end - start);
        exact(&here, &native[2 * start..2 * end], start);
        joined.extend(here);

        let mut cold_end = open();
        cold_end
            .seek(end as u64)
            .unwrap_or_else(|e| panic!("cold seek end {end}: {e}"));
        let cap = (frames as usize - end).min(1067);
        exact(
            &read_stereo(cold_end.as_mut(), cap.max(1)),
            &native[2 * end..2 * (end + cap)],
            end,
        );
    }
    exact(&joined, &native, 0);
    for start in [
        421_274, 887, 0, 8191, 8192, 197_926, 47_999, 48_001, 3, 432_310,
    ] {
        linear
            .seek(start as u64)
            .unwrap_or_else(|e| panic!("warm/back seek {start}: {e}"));
        let end = (start + 2839).min(frames as usize);
        exact(
            &read_stereo(linear.as_mut(), end - start),
            &native[start * 2..end * 2],
            start,
        );
    }

    let ff_pcm = dir.0.join("reference.f32le");
    ffi_oracle(&encoded, &["-c:a", "pcm_f32le", "-f", "f32le"], &ff_pcm);
    let reference = fs::read(ff_pcm).unwrap();
    assert_eq!(reference.len(), native.len() * 4);
    let ff_samples = reference
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
        .collect::<Vec<_>>();
    assert_close(&native, &ff_samples, 35.0);
    for chapter in ranges {
        let from = chapter.range.start as usize;
        assert_close(
            &native[2 * from..2 * (from + 4096)],
            &ff_samples[2 * from..2 * (from + 4096)],
            35.0,
        );
    }
}

#[test]
#[ignore = "independent chained Ogg fixture requires ffmpeg with libvorbis"]
fn vorbis_chapters_never_hide_a_second_logical_link() {
    let dir = Scratch::new("vorbis-chained");
    let mut links = Vec::new();
    for (number, frames) in [(1, 81_531), (2, 96_337)] {
        let source = dir.0.join(format!("source-{number}.wav"));
        let encoded = dir.0.join(format!("link-{number}.ogg"));
        wav24(&source, &waveform(48_000, frames, 2), 48_000, 2);
        ffi_oracle(
            &source,
            &[
                "-c:a",
                "libvorbis",
                "-q:a",
                "5",
                "-metadata:s:a:0",
                "CHAPTER001=00:00:00.000",
                "-metadata:s:a:0",
                "CHAPTER002=00:00:01.000",
            ],
            &encoded,
        );
        links.push(fs::read(&encoded).unwrap());
    }
    assert_ne!(&links[0][14..18], &links[1][14..18]);
    let combined = links.concat();
    let open = |bytes| {
        Box::new(Bytes {
            data: Cursor::new(bytes),
            dropped: None,
        })
    };
    let mut media = open(combined.clone());
    // Header inspection may still describe the first link; that is not
    // evidence that its native chapter ranges cover the entire Ogg file.
    assert_eq!(
        ddb_decoders::read_chapters(media.as_mut(), None)
            .unwrap()
            .len(),
        2
    );
    let mut whole = PcmFactory.open(open(combined.clone()), None).unwrap();
    let first = &mut [0.0; 146];
    assert_eq!(whole.read(AudioMut::F32(first)).unwrap(), 73);
    let mut first_link = PcmFactory.open(open(links[0].clone()), None).unwrap();
    let expected = &mut [0.0; 146];
    assert_eq!(first_link.read(AudioMut::F32(expected)).unwrap(), 73);
    assert_eq!(first.map(f32::to_bits), expected.map(f32::to_bits));
    let error = match PcmFactory.open_for_chapters(open(combined), None) {
        Ok(d) => panic!(
            "chained synopsis incorrectly permits chapters at total {:?}",
            d.total_frames()
        ),
        Err(e) => e,
    };
    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    assert!(!error.to_string().is_empty());
}

#[test]
#[ignore = "independent QuickTime chapter fixture and reference require ffmpeg/ffprobe"]
fn quicktime_only_alac_chapters_match_probe_and_native_cold_seek() {
    use ddb_decoders::{read_chapters, resolve_chapter_ranges};

    let dir = Scratch::new("quicktime-chapters");
    let source = dir.0.join("source.wav");
    let metadata = dir.0.join("chapters.ffmeta");
    let encoded = dir.0.join("quicktime-only.m4b");
    let aac = dir.0.join("quicktime-only-aac.m4b");
    let rate = 48_000;
    let frames = 300_317;
    let samples = waveform(rate, frames, 2);
    wav24(&source, &samples, rate, 2);
    fs::write(
        &metadata,
        concat!(
            ";FFMETADATA1\n",
            "[CHAPTER]\nTIMEBASE=1/48000\nSTART=0\nEND=59311\ntitle=Вступление\n",
            "[CHAPTER]\nTIMEBASE=1/48000\nSTART=59311\nEND=190619\ntitle=Middle\n",
            "[CHAPTER]\nTIMEBASE=1/48000\nSTART=190619\nEND=300317\ntitle=End\n",
        ),
    )
    .unwrap();

    for (codec, dest) in [("alac", &encoded), ("aac", &aac)] {
        let mut ffmpeg = Command::new("ffmpeg");
        ffmpeg
            .args(["-v", "error", "-nostdin", "-y", "-i"])
            .arg(&source)
            .arg("-i")
            .arg(&metadata)
            .args(["-map", "0:a:0", "-map_chapters", "1", "-c:a", codec]);
        if codec == "alac" {
            ffmpeg.args(["-sample_fmt", "s32p", "-bits_per_raw_sample", "24"]);
        }
        let output = ffmpeg
            .args([
                "-movie_timescale",
                "48000",
                "-movflags",
                "disable_chpl",
                "-f",
                "mp4",
            ])
            .arg(dest)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "chapter=start,end:chapter_tags=title",
            "-of",
            "csv=p=0",
        ])
        .arg(&encoded)
        .output()
        .unwrap();
    assert!(probe.status.success());
    let lines = String::from_utf8(probe.stdout).unwrap();
    assert_eq!(
        lines.lines().collect::<Vec<_>>(),
        [
            "0,59311,Вступление",
            "59311,190619,Middle",
            "190619,300317,End"
        ]
    );

    let bytes = fs::read(&encoded).unwrap();
    let media = |bytes| {
        Box::new(Bytes {
            data: Cursor::new(bytes),
            dropped: None,
        })
    };
    let source = || media(bytes.clone());
    let mut reader = source();
    reader.seek(SeekFrom::Start(11)).unwrap();
    let chapters = read_chapters(reader.as_mut(), Some(0)).unwrap();
    assert_eq!(reader.stream_position().unwrap(), 11);
    assert_eq!(read_chapters(reader.as_mut(), None).unwrap(), chapters);
    // Symphonia's stream ID is the zero-based track ordinal, not tkhd ID.
    assert_eq!(
        read_chapters(reader.as_mut(), Some(1)).unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );

    let open = || PcmFactory.open_for_chapters(source(), Some(0)).unwrap();
    let mut d = open();
    assert_eq!(d.total_frames(), Some(u64::from(frames)));
    assert_eq!(d.format().encoding, Encoding::S32 { valid_bits: 24 });
    assert_eq!(d.format().rate, rate);
    let ranges = resolve_chapter_ranges(&chapters, rate, d.total_frames()).unwrap();
    let mut buffer = [0; 1601];
    let mut joined = Vec::new();
    for (chapter, (start, end, title)) in ranges.iter().zip([
        (0usize, 59_311usize, "Вступление"),
        (59_311, 190_619, "Middle"),
        (190_619, 300_317, "End"),
    ]) {
        assert_eq!(
            (
                chapter.range.start,
                chapter.range.end,
                chapter.title.as_str()
            ),
            (start as u64, Some(end as u64), title)
        );
        let mut cold = open();
        cold.seek(start as u64).unwrap();
        assert_eq!(cold.position(), start as u64);
        let mut at = start;
        while at < end {
            let count = (2 * (end - at)).min(buffer.len());
            let n = cold.read(AudioMut::S32(&mut buffer[..count])).unwrap();
            assert!(n > 0);
            joined.extend_from_slice(&buffer[..n * 2]);
            at += n;
        }
        assert_eq!(cold.position(), end as u64);
        d.seek(end as u64).unwrap();
        let want = (frames as usize - end).min(99);
        let mut next = Vec::new();
        while next.len() / 2 < want {
            let capacity = 2 * want - next.len();
            let n = d.read(AudioMut::S32(&mut buffer[..capacity])).unwrap();
            assert!(n > 0);
            next.extend_from_slice(&buffer[..n * 2]);
        }
        assert_eq!(
            next,
            samples[end * 2..(end + want) * 2]
                .iter()
                .map(|&v| v << 8)
                .collect::<Vec<_>>()
        );
    }
    assert_eq!(joined, samples.iter().map(|&v| v << 8).collect::<Vec<_>>());
    assert_eq!(d.read(AudioMut::S32(&mut buffer)).unwrap(), 0);

    let aac_source = || media(fs::read(&aac).unwrap());
    assert_eq!(
        read_chapters(aac_source().as_mut(), None)
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );
    assert!(PcmFactory.open(aac_source(), None).is_ok());
    let mut dangling = bytes.clone();
    let reference = b"\0\0\0\x0cchap\0\0\0\x02";
    let at = dangling
        .windows(reference.len())
        .position(|v| v == reference)
        .unwrap();
    dangling[at + 11] = 17;
    assert_eq!(
        read_chapters(media(dangling).as_mut(), Some(0))
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );
}

#[test]
#[ignore = "independent Nero AAC and ALAC chapter fixtures require ffmpeg"]
fn nero_metadata_does_not_authorize_an_ordinary_aac_chapter_seek() {
    use ddb_decoders::{read_chapters, resolve_chapter_ranges};

    let dir = Scratch::new("nero-aac");
    let source = dir.0.join("source.wav");
    let chapters = dir.0.join("chapters.ffmeta");
    let frames = 96_000;
    let pcm = waveform(48_000, frames, 2);
    wav24(&source, &pcm, 48_000, 2);
    fs::write(
        &chapters,
        concat!(
            ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/48000\nSTART=0\nEND=59311\ntitle=First\n",
            "[CHAPTER]\nTIMEBASE=1/48000\nSTART=59311\nEND=96000\ntitle=Second\n",
        ),
    )
    .unwrap();
    for codec in ["alac", "aac"] {
        let encoded = dir.0.join(format!("{codec}.m4b"));
        ffi_oracle(
            &source,
            &[
                "-i",
                chapters.to_str().unwrap(),
                "-map",
                "0:a:0",
                "-map_chapters",
                "1",
                "-c:a",
                codec,
                "-movie_timescale",
                "48000",
                "-f",
                "mp4",
            ],
            &encoded,
        );
        let bytes = fs::read(encoded).unwrap();
        assert!(bytes.windows(4).any(|tag| tag == b"chpl"));
        let media = || memory_media(bytes.clone());
        let definitions = read_chapters(media().as_mut(), None).unwrap();
        assert_eq!(definitions.len(), 2);
        assert_eq!(definitions[1].title, "Second");
        let mut whole = PcmFactory.open(media(), Some(0)).unwrap();
        assert_eq!(whole.total_frames(), Some(u64::from(frames)));
        let ranges =
            resolve_chapter_ranges(&definitions, whole.format().rate, whole.total_frames())
                .unwrap();
        assert_eq!(ranges[1].range.start, 59_311);

        if codec == "aac" {
            let mut buffer = [0.0; 2048];
            assert_eq!(whole.read(AudioMut::F32(&mut buffer)).unwrap(), 1024);
            assert!(buffer.iter().any(|v| v.abs() > 0.01));
            for stream in [None, Some(0)] {
                assert!(matches!(
                    PcmFactory.open_for_chapters(media(), stream),
                    Err(e) if e.kind() == io::ErrorKind::Unsupported
                ));
            }
        } else {
            let mut exact = PcmFactory.open_for_chapters(media(), None).unwrap();
            exact.seek(ranges[1].range.start).unwrap();
            let mut buffer = [0; 128];
            assert_eq!(exact.read(AudioMut::S32(&mut buffer)).unwrap(), 64);
            assert!(buffer
                .iter()
                .copied()
                .eq(pcm[2 * 59_311..].iter().take(buffer.len()).map(|v| v << 8)));
        }
    }
}

#[test]
#[ignore = "independent AAC PNS and QuickTime-only chapter fixture requires ffmpeg"]
fn explicit_aac_range_preserves_native_pns_and_refuses_a_rounded_presentation() {
    use ddb_decoders::{prepare_exact_aac_range, read_chapters};
    use ddb_plugin_api::TrackRange;
    use std::sync::atomic::AtomicBool;

    fn read_bits(d: &mut dyn Decoder, frames: usize) -> Vec<u32> {
        let ch = usize::from(d.format().channels);
        let mut out = Vec::with_capacity(frames * ch);
        let mut pcm = [0.0_f32; 2031];
        while out.len() < frames * ch {
            let cap = (frames * ch - out.len()).min(pcm.len());
            let n = d.read(AudioMut::F32(&mut pcm[..cap])).unwrap();
            if n == 0 {
                break;
            }
            out.extend(pcm[..n * ch].iter().map(|v| v.to_bits()));
        }
        out
    }
    let dir = Scratch::new("explicit-aac");
    let source = dir.0.join("source.wav");
    let chapters = dir.0.join("chapters.ffmeta");
    let exact = dir.0.join("exact-clock.m4b");
    let coarse = dir.0.join("coarse-clock.m4b");
    let frames = 300_317;
    let mut pcm = waveform(48_000, frames, 2);
    let mut state = 17u32;
    for lane in &mut pcm {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *lane += ((state >> 20) as i32 - 2048) * 256;
    }
    wav24(&source, &pcm, 48_000, 2);
    fs::write(
        &chapters,
        concat!(
            ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/48000\nSTART=0\nEND=59311\ntitle=Intro\n",
            "[CHAPTER]\nTIMEBASE=1/48000\nSTART=59311\nEND=190619\ntitle=Middle\n",
            "[CHAPTER]\nTIMEBASE=1/48000\nSTART=190619\nEND=300317\ntitle=End\n",
        ),
    )
    .unwrap();
    for (clock, out) in [("48000", &exact), ("1000", &coarse)] {
        let r = Command::new("ffmpeg")
            .args(["-v", "error", "-nostdin", "-y", "-i"])
            .arg(&source)
            .arg("-i")
            .arg(&chapters)
            .args([
                "-map",
                "0:a:0",
                "-map_chapters",
                "1",
                "-c:a",
                "aac",
                "-aac_pns",
                "1",
                "-movie_timescale",
                clock,
                "-movflags",
                "disable_chpl",
                "-f",
                "mp4",
            ])
            .arg(out)
            .output()
            .unwrap();
        assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    }
    let encoded = fs::read(&exact).unwrap();
    assert!(encoded
        .windows(12)
        .any(|b| b == b"\0\0\0\x0cchap\0\0\0\x02"));
    let make = |bytes| {
        Box::new(Bytes {
            data: Cursor::new(bytes),
            dropped: None,
        })
    };
    let media = || make(encoded.clone());
    let mut d = PcmFactory.open(media(), Some(0)).unwrap();
    assert_eq!(d.total_frames(), Some(u64::from(frames)));
    let reference = read_bits(d.as_mut(), frames as usize + 1);
    assert_eq!(reference.len(), 2 * frames as usize);
    // Optional reading of an explicitly selected range must not authorize
    // the ordinary chapter-discovery route for this AAC file.
    assert_eq!(
        read_chapters(media().as_mut(), Some(0)).unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );

    let cancel = AtomicBool::new(false);
    for (from, to) in [(1, 1025), (59_311, 190_619), (190_619, frames as usize)] {
        let range = TrackRange::new(from as u64, Some(to as u64)).unwrap();
        let mut cached = prepare_exact_aac_range(media(), Some(0), range, &cancel).unwrap();
        assert_eq!(cached.format(), d.format());
        assert_eq!(cached.source_range(), range);
        assert_eq!(cached.source_total_frames(), u64::from(frames));
        assert_eq!(cached.total_frames(), Some((to - from) as u64));
        assert_eq!(cached.position(), 0);
        let expected = &reference[2 * from..2 * to];
        assert!(cached
            .pcm()
            .iter()
            .map(|v| v.to_bits())
            .eq(expected.iter().copied()));
        assert_eq!(read_bits(&mut cached, to - from + 1), expected);
        assert_eq!(
            cached.seek((to - from + 1) as u64).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(cached.position(), (to - from) as u64);
        for at in [351, 0, to - from - 317, 17] {
            cached.seek(at as u64).unwrap();
            assert_eq!(
                read_bits(&mut cached, 193),
                expected[at * 2..(at + 193) * 2]
            );
        }
    }

    let selected = TrackRange::new(0, Some(480)).unwrap();
    let coarse = fs::read(coarse).unwrap();
    let refusal =
        prepare_exact_aac_range(make(coarse.clone()), Some(0), selected, &cancel).unwrap_err();
    assert_eq!(refusal.kind(), io::ErrorKind::Unsupported);
    assert!(refusal.to_string().contains("not exact after priming"));
    let ordinary = PcmFactory.open(make(coarse), Some(0)).unwrap();
    assert_eq!(ordinary.total_frames(), Some(300_288));
    assert_eq!(
        prepare_exact_aac_range(media(), Some(1), selected, &cancel)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    let no_end = TrackRange::new(0, None).unwrap();
    assert_eq!(
        prepare_exact_aac_range(media(), None, no_end, &cancel)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    let stopped = AtomicBool::new(true);
    assert_eq!(
        prepare_exact_aac_range(media(), None, selected, &stopped)
            .unwrap_err()
            .kind(),
        io::ErrorKind::Interrupted
    );
}

#[test]
#[ignore = "independent QuickTime AAC chapter and PCM references require ffmpeg"]
fn quicktime_aac_snapshots_match_linear_pcm_across_cold_and_repeated_seeks() {
    use ddb_decoders::{prepare_exact_aac_chapters, read_chapters};
    use ddb_plugin_api::TrackRange;
    use std::sync::atomic::AtomicBool;

    let dir = Scratch::new("quicktime-aac-snapshot");
    let source = dir.0.join("source.wav");
    let chapters = dir.0.join("chapters.ffmeta");
    let encoded = dir.0.join("exact.m4b");
    let reference = dir.0.join("reference.f32le");
    let cancel = AtomicBool::new(false);

    for (rate, channels) in [(48_000, 2), (44_100, 1)] {
        let frames = 101_317;
        let mut pcm = waveform(rate, frames, channels);
        let mut state = 17u32;
        for sample in &mut pcm {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *sample += ((state >> 20) as i32 - 2048) * 256;
        }
        wav24(&source, &pcm, rate, channels);
        fs::write(
            &chapters,
            format!(
                ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/{rate}\nSTART=0\nEND=19311\ntitle=First\n\
            [CHAPTER]\nTIMEBASE=1/{rate}\nSTART=19311\nEND=80619\ntitle=Middle\n\
            [CHAPTER]\nTIMEBASE=1/{rate}\nSTART=80619\nEND={frames}\ntitle=End\n",
            ),
        )
        .unwrap();
        let encode = |clock: u32, flags: &str| {
            ffi_oracle(
                &source,
                &[
                    "-i",
                    chapters.to_str().unwrap(),
                    "-map",
                    "0:a:0",
                    "-map_chapters",
                    "1",
                    "-c:a",
                    "aac",
                    "-aac_pns",
                    "1",
                    "-movie_timescale",
                    &clock.to_string(),
                    "-movflags",
                    flags,
                    "-f",
                    "mp4",
                ],
                &encoded,
            );
            fs::read(&encoded).unwrap()
        };
        let bytes = encode(rate, "disable_chpl");
        let snapshot = |data| prepare_exact_aac_chapters(memory_media(data), Some(0), &cancel);
        let verified =
            prepare_exact_aac_chapters(memory_media(bytes.clone()), None, &cancel).unwrap();
        assert_eq!(verified.stream(), 0);
        assert_eq!(verified.total_frames(), u64::from(frames));
        assert_eq!(
            (verified.format().rate, verified.format().channels),
            (rate, channels)
        );
        let ranges = verified.ranges().to_vec();
        assert_eq!(
            ranges
                .iter()
                .map(|r| (r.title.as_str(), r.range.start, r.range.end))
                .collect::<Vec<_>>(),
            [
                ("First", 0, Some(19_311)),
                ("Middle", 19_311, Some(80_619)),
                ("End", 80_619, Some(101_317))
            ]
        );
        assert_eq!(
            verified
                .into_decoder(TrackRange::new(19_310, Some(80_619)).unwrap())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(read_chapters(memory_media(bytes.clone()).as_mut(), None).is_err());

        let mut whole = native(bytes.clone());
        let ch = usize::from(channels);
        let mut linear = vec![0.0f32; frames as usize * ch];
        let mut pos = 0;
        while pos < linear.len() {
            let got = whole.read(AudioMut::F32(&mut linear[pos..])).unwrap();
            assert_ne!(got, 0);
            pos += got * ch;
        }
        ffi_oracle(
            &encoded,
            &["-map", "0:a:0", "-c:a", "pcm_f32le", "-f", "f32le"],
            &reference,
        );
        let independent = fs::read(&reference)
            .unwrap()
            .chunks_exact(4)
            .map(|value| f32::from_le_bytes(value.try_into().unwrap()))
            .collect::<Vec<_>>();
        assert_close(&linear, &independent, 65.0);

        for entry in &ranges {
            let mut decoder = snapshot(bytes.clone())
                .unwrap()
                .into_decoder(entry.range)
                .unwrap();
            assert_eq!(decoder.position(), entry.range.start);
            assert_eq!(decoder.total_frames(), Some(u64::from(frames)));
            assert!(decoder
                .pcm()
                .iter()
                .map(|v| v.to_bits())
                .eq(linear.iter().map(|v| v.to_bits())));
            for frame in [
                entry.range.start,
                80_620,
                0,
                19_310,
                19_311,
                101_316,
                101_317,
            ] {
                decoder.seek(frame).unwrap();
                let mut dst = [0.0; 377];
                let got = decoder.read(AudioMut::F32(&mut dst)).unwrap();
                let at = frame as usize * ch;
                assert_eq!(got, ((linear.len() - at) / ch).min(dst.len() / ch));
                assert!(dst[..got * ch]
                    .iter()
                    .map(|v| v.to_bits())
                    .eq(linear[at..at + got * ch].iter().map(|v| v.to_bits())));
            }
        }
        assert_eq!(
            prepare_exact_aac_chapters(memory_media(bytes.clone()), Some(1), &cancel)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            prepare_exact_aac_chapters(memory_media(bytes.clone()), None, &AtomicBool::new(true))
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
        for (name, occurrence, offset) in [
            (b"chap", 0, 3),
            (b"elst", 0, 15),
            (b"elst", 1, 15),
            (b"stco", 0, 11),
            (b"stco", 1, 11),
            (b"sgpd", 0, 17),
            (b"sbgp", 0, 15),
            (b"mdhd", 1, 15),
            (b"esds", 0, 35),
            (b"stsz", 0, 15),
            (b"stsc", 1, 19),
            (b"tkhd", 1, 23),
        ] {
            let mut mutated = bytes.clone();
            let start = mutated
                .windows(4)
                .enumerate()
                .filter(|(_, b)| *b == name)
                .nth(occurrence)
                .unwrap()
                .0
                + 4;
            mutated[start + offset] ^= 1;
            assert!(
                snapshot(mutated).is_err(),
                "accepted altered {name:?} #{occurrence}"
            );
        }
        assert!(snapshot(encode(1000, "disable_chpl")).is_err());
        assert!(snapshot(encode(rate, "faststart")).is_err());
    }
}

#[test]
#[ignore = "independent AAC thirty-second boundary fixture requires ffmpeg"]
fn explicit_aac_range_checks_whole_presentation_budget_not_the_selected_clip() {
    use ddb_decoders::{prepare_exact_aac_chapters, prepare_exact_aac_range};
    use ddb_plugin_api::TrackRange;
    use std::sync::atomic::AtomicBool;

    let dir = Scratch::new("aac-bos-budget");
    let source = dir.0.join("source.wav");
    let dest = dir.0.join("budget.m4b");
    let chapters = dir.0.join("chapters.ffmeta");
    let limit = 30 * 48_000;
    let range = TrackRange::new(2, Some(10)).unwrap();
    let cancel = AtomicBool::new(false);

    for n in [limit, limit + 1] {
        wav24(&source, &vec![0; n], 48_000, 1);
        fs::write(
            &chapters,
            format!(";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/48000\nSTART=0\nEND={n}\ntitle=Only\n"),
        )
        .unwrap();
        ffi_oracle(
            &source,
            &[
                "-i",
                chapters.to_str().unwrap(),
                "-map",
                "0:a:0",
                "-map_chapters",
                "1",
                "-c:a",
                "aac",
                "-movie_timescale",
                "48000",
                "-movflags",
                "disable_chpl",
                "-f",
                "mp4",
            ],
            &dest,
        );
        let media = || memory_media(fs::read(&dest).unwrap());
        let snapshot = prepare_exact_aac_chapters(media(), None, &cancel);
        // Preserve the independent single-track, no-chapter control.
        ffi_oracle(
            &source,
            &["-c:a", "aac", "-movie_timescale", "48000", "-f", "mp4"],
            &dest,
        );
        let result = prepare_exact_aac_range(media(), None, range, &cancel);
        if n == limit {
            assert_eq!(snapshot.unwrap().total_frames(), limit as u64);
            let clip = result.unwrap();
            assert_eq!(clip.source_total_frames(), limit as u64);
            assert_eq!(clip.total_frames(), Some(8));
            assert_eq!(clip.format().channels, 1);
            assert_eq!(clip.pcm().len(), 8);
        } else {
            assert_eq!(snapshot.unwrap_err().kind(), io::ErrorKind::Unsupported);
            let e = result.unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::Unsupported);
            assert!(e.to_string().contains("30 seconds"));
        }
    }
}

#[test]
#[ignore = "requires local Xiph FLAC and FFmpeg command-line oracles"]
fn xiph_ogg_flac_chapters_are_exact_at_cold_seek_and_eof() {
    use ddb_decoders::{read_chapters, resolve_chapter_ranges};

    let dir = Scratch::new("ogg-flac-chapters");
    let source = dir.0.join("source.wav");
    let input16 = dir.0.join("source16.wav");
    let encoded = dir.0.join("chapters.oga");
    let oracle = dir.0.join("reference.s32le");
    for (bits, rate, total) in [(16, 44_100, 107_119), (24, 96_000, 229_117)] {
        let input = if bits == 16 { &input16 } else { &source };
        wav24(&source, &waveform(rate, total, 2), rate, 2);
        if bits == 16 {
            ffi_oracle(&source, &["-c:a", "pcm_s16le"], &input16);
        }
        let starts = [0, 4095, u64::from(rate + 17), u64::from(total - 137)];
        let titles = ["Start", "Frame edge", "Глава", "Tail"];
        let mut encoder = Command::new("flac");
        encoder.args([
            "--silent",
            "--force",
            "--verify",
            "--ogg",
            "--no-padding",
            "--no-seektable",
            "--blocksize=4096",
            "--serial-number=270544960",
        ]);
        for (i, (frame, title)) in starts.into_iter().zip(titles).enumerate() {
            let ns = frame * 1_000_000_000 / u64::from(rate);
            encoder.arg(format!(
                "--tag=CHAPTER{:03}=00:00:{:02}.{:09}",
                i + 1,
                ns / 1_000_000_000,
                ns % 1_000_000_000,
            ));
            encoder.arg(format!("--tag=CHAPTER{:03}NAME={title}", i + 1));
        }
        let status = encoder.arg("-o").arg(&encoded).arg(input).status().unwrap();
        assert!(status.success());
        ffi_oracle(&encoded, &["-c:a", "pcm_s32le", "-f", "s32le"], &oracle);
        let expected: Vec<_> = fs::read(&oracle)
            .unwrap()
            .chunks_exact(4)
            .map(|b| i32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        assert_eq!(expected.len(), total as usize * 2);

        let serial = Some(270_544_960);
        let bytes = fs::read(&encoded).unwrap();
        let source = |b| {
            Box::new(Bytes {
                data: Cursor::new(b),
                dropped: None,
            })
        };
        let mut metadata = source(bytes.clone());
        metadata.seek(SeekFrom::Start(19)).unwrap();
        let chapters = read_chapters(metadata.as_mut(), serial).unwrap();
        assert_eq!(metadata.stream_position().unwrap(), 19);
        assert_eq!(
            chapters
                .iter()
                .map(|c| c.title.as_str())
                .collect::<Vec<_>>(),
            titles
        );
        let open = || {
            PcmFactory
                .open_for_chapters(source(bytes.clone()), serial)
                .unwrap()
        };
        let check = |d: &mut dyn Decoder, start: u64, end: u64| {
            d.seek(start).unwrap();
            assert_eq!(d.position(), start);
            let mut got = [0; 522];
            while d.position() < end {
                let pos = d.position() as usize;
                let want = ((end as usize - pos) * 2).min(got.len());
                let n = d.read(AudioMut::S32(&mut got[..want])).unwrap();
                assert!(n > 0);
                assert_eq!(&got[..n * 2], &expected[pos * 2..(pos + n) * 2]);
            }
            if end == u64::from(total) {
                assert_eq!(d.read(AudioMut::S32(&mut got)).unwrap(), 0);
            }
        };

        let identified = PcmFactory
            .open_with_source_codec(source(bytes.clone()), serial)
            .unwrap();
        assert_eq!(identified.source_codec, Some(PcmSourceCodec::Flac));
        let mut identified = identified.decoder;
        check(identified.as_mut(), starts[2], u64::from(total));
        let mut linear = open();
        assert_eq!(linear.format().encoding, Encoding::S32 { valid_bits: bits });
        assert_eq!((linear.format().rate, linear.format().channels), (rate, 2));
        assert_eq!(linear.total_frames(), Some(u64::from(total)));
        check(linear.as_mut(), 0, u64::from(total));
        let ranges = resolve_chapter_ranges(&chapters, rate, linear.total_frames()).unwrap();
        for (i, (actual, start)) in ranges.iter().zip(starts).enumerate() {
            let end = starts.get(i + 1).copied().unwrap_or(u64::from(total));
            assert_eq!((actual.range.start, actual.range.end), (start, Some(end)));
            check(open().as_mut(), start, end);
            check(open().as_mut(), end, (end + 19).min(u64::from(total)));
        }
        for start in [starts[2], 4097, 1, starts[3], 4096] {
            check(linear.as_mut(), start, (start + 2019).min(u64::from(total)));
        }

        let chained = [bytes.as_slice(), bytes.as_slice()].concat();
        let error = PcmFactory
            .open_for_chapters(source(chained.clone()), serial)
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(PcmFactory.open(source(chained), serial).is_ok());
    }
}

#[test]
#[ignore = "independent FLAC and multitrack Matroska encoding require ffmpeg"]
fn flac_source_codec_reports_selected_audio_not_a_filename_or_another_track() {
    let dir = Scratch::new("flac-source-identity");
    let input = dir.0.join("input.wav");
    let misleading_wav = dir.0.join("actually-flac.wav");
    let misleading_flac = dir.0.join("actually-pcm.flac");
    let container = dir.0.join("two-audio.mka");
    let frames = 96_317;
    let samples = waveform(48_000, frames, 2);
    wav24(&input, &samples, 48_000, 2);
    ffi_oracle(&input, &["-c:a", "flac", "-f", "flac"], &misleading_wav);
    fs::copy(&input, &misleading_flac).unwrap();
    ffi_oracle(
        &input,
        &[
            "-map",
            "0:a:0",
            "-map",
            "0:a:0",
            "-c:a:0",
            "pcm_s24le",
            "-c:a:1",
            "flac",
        ],
        &container,
    );

    let open = |path: &Path, stream| {
        PcmFactory
            .open_with_source_codec(memory_media(fs::read(path).unwrap()), stream)
            .unwrap()
    };
    assert_eq!(open(&misleading_flac, None).source_codec, Some(PcmSourceCodec::Wav));
    assert_eq!(open(&container, None).source_codec, None);
    assert_eq!(open(&container, Some(1)).source_codec, None);
    for (path, stream) in [(&misleading_wav, None), (&container, Some(2))] {
        let identified = open(path, stream);
        assert_eq!(identified.source_codec, Some(PcmSourceCodec::Flac));
        let mut d = identified.decoder;
        assert_eq!((d.format().rate, d.format().channels), (48_000, 2));
        assert_eq!(d.format().encoding, Encoding::S32 { valid_bits: 24 });
        for at in [16_001, 79_317, 23, 96_201] {
            d.seek(at).unwrap();
            let mut buffer = [0; 2];
            assert_eq!(d.read(AudioMut::S32(&mut buffer)).unwrap(), 1);
            assert_eq!(
                buffer,
                [
                    samples[at as usize * 2] << 8,
                    samples[at as usize * 2 + 1] << 8
                ]
            );
        }
    }
}

#[test]
fn tta_source_identity_uses_the_open_decoder_not_the_filename() {
    use std::fs::File;

    #[derive(Default)]
    struct ReadStats {
        bytes: AtomicUsize,
        highest: AtomicUsize,
    }

    impl ReadStats {
        fn snapshot(&self) -> (usize, usize) {
            (
                self.bytes.load(Ordering::Relaxed),
                self.highest.load(Ordering::Relaxed),
            )
        }
    }

    struct CountedFile {
        file: File,
        len: u64,
        at: u64,
        stats: Arc<ReadStats>,
    }

    impl Read for CountedFile {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let n = self.file.read(out)?;
            self.at += n as u64;
            self.stats.bytes.fetch_add(n, Ordering::Relaxed);
            self.stats
                .highest
                .fetch_max(self.at as usize, Ordering::Relaxed);
            Ok(n)
        }
    }

    impl Seek for CountedFile {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.at = self.file.seek(to)?;
            Ok(self.at)
        }
    }

    impl Media for CountedFile {
        fn is_seekable(&self) -> bool {
            true
        }

        fn byte_len(&self) -> Option<u64> {
            Some(self.len)
        }
    }

    let dir = Scratch::new("tta-source-identity");
    let misleading_tta = dir.0.join("actually-wave.tta");
    let misleading_wav = dir.0.join("actually-true-audio.wav");
    let misleading_magic = dir.0.join("bad-header.tta");
    let rate = 96_000;
    let frames = 100_391;
    let pcm = waveform(rate, frames, 2);

    wav24(&misleading_tta, &pcm, rate, 2);
    let mut compressed = oxideav_tta::encode(&pcm, 2, 24, rate).unwrap();
    fs::write(&misleading_wav, &compressed).unwrap();
    compressed[18] ^= 1; // Leave TTA1 intact, but invalidate the header's checksum.
    fs::write(&misleading_magic, &compressed).unwrap();

    let source = |path: &Path| {
        let file = File::open(path).unwrap();
        let len = file.metadata().unwrap().len();
        let stats = Arc::new(ReadStats::default());
        let media = CountedFile {
            file,
            len,
            at: 0,
            stats: stats.clone(),
        };
        (Box::new(media), stats)
    };

    let (media, _) = source(&misleading_tta);
    let wav = PcmFactory.open_with_source_codec(media, None).unwrap();
    assert_eq!(wav.source_codec, Some(PcmSourceCodec::Wav));

    let (media, stats) = source(&misleading_wav);
    let identified = PcmFactory.open_with_source_codec(media, None).unwrap();
    assert_eq!(identified.source_codec, Some(PcmSourceCodec::Tta));
    assert_eq!(identified.source_codec.unwrap().label(), "TTA");
    assert_eq!(identified.decoder.format().rate, rate);
    assert_eq!(identified.decoder.format().channels, 2);
    assert_eq!(
        identified.decoder.format().encoding,
        Encoding::S32 { valid_bits: 24 }
    );
    assert_eq!(identified.decoder.format(), wav.decoder.format());
    assert_eq!(identified.decoder.total_frames(), Some(u64::from(frames)));

    let (media, old_stats) = source(&misleading_wav);
    let old = PcmFactory.open(media, None).unwrap();
    let (bytes, highest) = stats.snapshot();
    assert_eq!((bytes, highest), old_stats.snapshot());
    // Opening may reread the header, but must stop at the two-frame seek
    // table for both opens. The first compressed packet starts at byte 34.
    assert!(bytes <= 128 && highest <= 34);

    let check = |mut d: Box<dyn Decoder>| {
        assert_eq!(d.position(), 0);
        let mut out = [0; 644];
        for start in [0, 100_306, 3, 100_390] {
            d.seek(start).unwrap();
            assert_eq!(d.position(), start);
            let end = u64::from(frames).min(start + 103);
            while d.position() < end {
                let at = d.position() as usize;
                let got = d
                    .read(AudioMut::S32(&mut out[..(end as usize - at) * 2]))
                    .unwrap();
                assert!(got > 0);
                for (&s, &native) in out[..got * 2].iter().zip(&pcm[at * 2..]) {
                    assert_eq!(s, native << 8);
                }
            }
            if end == u64::from(frames) {
                assert_eq!(d.read(AudioMut::S32(&mut out)).unwrap(), 0);
            }
        }
    };
    check(identified.decoder);
    check(old);
    check(wav.decoder);

    let (media, _) = source(&misleading_magic);
    let failure = PcmFactory
        .open_with_source_codec(media, None)
        .err()
        .unwrap();
    assert_eq!(failure.kind(), io::ErrorKind::InvalidData);
    assert!(failure.to_string().contains("TTA header checksum"));
}

#[test]
#[ignore = "requires local FFmpeg for embedded Matroska PCM chapter oracles"]
fn ffmpeg_matroska_signed_pcm_chapter_body_and_cold_seeks_are_exact() {
    use ddb_decoders::{read_chapters, resolve_chapter_ranges};

    let dir = Scratch::new("mka-pcm-chapters");
    let tags = dir.0.join("chapters.ffmeta");
    let encoded = dir.0.join("chaptered.mka");
    let reference = dir.0.join("reference.s32le");
    let total = 384_317u64;
    let rate = 48_000u32;
    let windows = [
        (37u64, 96_721),
        (96_721, 181_317),
        (181_700, 310_731),
        (310_731, total),
    ];
    let titles = ["First PCM chapter", "Boundary", "Глава", "Partial tail"];
    let mut metadata = ";FFMETADATA1\n".to_owned();
    for ((start, end), title) in windows.into_iter().zip(titles) {
        let nanos = |frame| frame * 1_000_000_000u64 / u64::from(rate);
        metadata.push_str(&format!(
            "[CHAPTER]\nTIMEBASE=1/1000000000\nSTART={}\nEND={}\ntitle={title}\n",
            nanos(start),
            nanos(end)
        ));
    }
    fs::write(&tags, metadata).unwrap();
    for bits in [16u8, 24, 32] {
        let width = usize::from(bits / 8);
        let raw_format = format!("s{bits}le");
        let codec = format!("pcm_{raw_format}");
        let raw = dir.0.join(&raw_format);
        let mut state = 0xeebb_7674u32;
        let mut expected = Vec::new();
        let mut bytes = Vec::new();
        for _ in 0..total * 2 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let value = ((state as i32) >> (32 - bits)) << (32 - bits);
            expected.push(value);
            bytes.extend_from_slice(&value.to_le_bytes()[4 - width..]);
        }
        fs::write(&raw, &bytes).unwrap();

        let out = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-nostdin",
                "-y",
                "-threads",
                "1",
                "-f",
                &raw_format,
                "-ar",
                "48000",
                "-ac",
                "2",
                "-i",
            ])
            .arg(&raw)
            .args(["-f", "ffmetadata", "-i"])
            .arg(&tags)
            .args([
                "-map",
                "0:a:0",
                "-map_chapters",
                "1",
                "-threads",
                "1",
                "-c:a",
                &codec,
                "-f",
                "matroska",
            ])
            .arg(&encoded)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        ffi_oracle(&encoded, &["-c:a", "pcm_s32le", "-f", "s32le"], &reference);
        let decoded = fs::read(&reference).unwrap();
        assert_eq!(decoded.len(), expected.len() * 4);
        for (raw, &sample) in decoded.chunks_exact(4).zip(&expected) {
            assert_eq!(i32::from_le_bytes(raw.try_into().unwrap()), sample);
        }

        let bytes = fs::read(&encoded).unwrap();
        let source = || {
            Box::new(Bytes {
                data: Cursor::new(bytes.clone()),
                dropped: None,
            })
        };
        let chapters = read_chapters(source().as_mut(), None).unwrap();
        assert_eq!(
            chapters
                .iter()
                .map(|c| c.title.as_str())
                .collect::<Vec<_>>(),
            titles
        );
        let open = || PcmFactory.open_for_chapters(source(), None).unwrap();
        let mut linear = open();
        assert_eq!(linear.format().encoding, Encoding::S32 { valid_bits: bits });
        assert_eq!((linear.format().rate, linear.format().channels), (rate, 2));
        assert_eq!(linear.total_frames(), Some(total));
        let ranges = resolve_chapter_ranges(&chapters, rate, linear.total_frames()).unwrap();

        let match_range = |d: &mut dyn Decoder, start: u64, end: u64| {
            d.seek(start).unwrap();
            assert_eq!(d.position(), start);
            let mut samples = [0; 1138];
            while d.position() < end {
                let pos = d.position() as usize;
                let requested = ((end as usize - pos) * 2).min(samples.len());
                let n = d.read(AudioMut::S32(&mut samples[..requested])).unwrap();
                assert!(n > 0 && n * 2 <= requested);
                assert_eq!(&samples[..n * 2], &expected[pos * 2..(pos + n) * 2]);
            }
            if end == total {
                assert_eq!(d.read(AudioMut::S32(&mut samples)).unwrap(), 0);
            }
        };
        match_range(linear.as_mut(), 0, total);
        for (range, (start, end)) in ranges.iter().zip(windows) {
            assert_eq!((range.range.start, range.range.end), (start, Some(end)));
            match_range(open().as_mut(), start, end);
            match_range(open().as_mut(), end, (end + 2347).min(total));
        }
        let mut normal = PcmFactory.open(source(), None).unwrap();
        for point in [310731, 181700, 383993, 96721, 37, 181317] {
            match_range(normal.as_mut(), point, (point + 3023).min(total));
        }
    }
}
