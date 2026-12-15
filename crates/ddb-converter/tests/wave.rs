use ddb_converter::{batch_wav, portable_component, wav, Existing, Outcome, WavJob};
use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format, TrackKey, TrackRange};
use std::{
    fs, io,
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

struct Pcm(u64);
impl Decoder for Pcm {
    fn format(&self) -> Format {
        Format {
            rate: 48_000,
            channels: 6,
            channel_mask: 0x3f,
            encoding: Encoding::S32 { valid_bits: 20 },
        }
    }
    fn position(&self) -> u64 {
        self.0
    }
    fn total_frames(&self) -> Option<u64> {
        Some(8)
    }
    fn seek(&mut self, n: u64) -> io::Result<()> {
        self.0 = n;
        Ok(())
    }
    fn read(&mut self, b: AudioMut<'_>) -> io::Result<usize> {
        let AudioMut::S32(b) = b else {
            panic!("wrong buffer");
        };
        let n = (b.len() / 6).min((8 - self.0) as usize);
        for (i, v) in b[..n * 6].iter_mut().enumerate() {
            *v = ((self.0 as i32 + i as i32 / 6) * 6 + i as i32 % 6) << 12;
        }
        self.0 += n as u64;
        Ok(n)
    }
}
fn open(_: &TrackKey) -> io::Result<Box<dyn Decoder>> {
    Ok(Box::new(Pcm(0)))
}
fn key(start: u64, end: u64) -> TrackKey {
    TrackKey {
        uri: "test".into(),
        stream: None,
        range: TrackRange::new(start, Some(end)).unwrap(),
    }
}
static SERIAL: AtomicUsize = AtomicUsize::new(0);
struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!(
                "wave-test-{}-{}",
                std::process::id(),
                SERIAL.fetch_add(1, Ordering::Relaxed)
            ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
#[test]
fn wav_extensible_stores_exact_pcm_and_concatenates_ranges() {
    let folder = Scratch::new();
    let target = folder.0.join("test.wav");
    let job = WavJob {
        sources: vec![key(1, 3), key(6, 7)],
        source_paths: Vec::new(),
        destination: target.clone(),
        existing: Existing::Error,
    };
    assert_eq!(
        wav(&job, &open, &AtomicBool::new(false), &|_| {}).unwrap(),
        Outcome::Written { frames: 3 }
    );
    let bytes = fs::read(target).unwrap();
    assert_eq!(&bytes[20..22], &0xfffeu16.to_le_bytes());
    assert_eq!(&bytes[34..42], &[24, 0, 22, 0, 20, 0, 0x3f, 0]);
    assert_eq!(&bytes[60..64], b"data");
    assert_eq!(bytes.len() - 68, 54);
    let expect = [1, 2, 6]
        .into_iter()
        .flat_map(|frame| {
            (0..6).flat_map(move |ch| {
                [
                    ((frame * 6 + ch) << 4) as u8,
                    ((frame * 6 + ch) >> 4) as u8,
                    0,
                ]
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(&bytes[68..], expect);
}
#[test]
fn cancellation_removes_staging_and_batch_rejects_duplicate_targets() {
    let folder = Scratch::new();
    let mk = || WavJob {
        sources: vec![key(0, 8)],
        source_paths: Vec::new(),
        destination: folder.0.join("same.wav"),
        existing: Existing::Replace,
    };
    let cancel = AtomicBool::new(false);
    let result = wav(&mk(), &open, &cancel, &|_| {
        cancel.store(true, Ordering::Relaxed)
    });
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
    assert_eq!(fs::read_dir(&folder.0).unwrap().count(), 0);
    assert!(batch_wav(
        &[mk(), mk()],
        Some(2),
        open,
        &AtomicBool::new(false),
        |_, _| {}
    )
    .is_err());
    assert_eq!(portable_component("CON.txt"), "_CON.txt");
    assert_eq!(portable_component("A/B: C."), "A_B_ C");
}

#[test]
fn metadata_write_must_finish_before_publishing_and_fails_atomically() {
    let scratch = Scratch::new();
    let destination = scratch.0.join("album.wav");
    fs::write(&destination, b"previous").unwrap();
    let job = WavJob {
        sources: vec![key(0, 1)],
        source_paths: Vec::new(),
        destination: destination.clone(),
        existing: Existing::Replace,
    };
    let cancel = AtomicBool::new(false);
    let failure = ddb_converter::wav_with_metadata(&job, &open, &cancel, &|_| {}, &|staging| {
        assert_ne!(staging, destination);
        assert_eq!(&fs::read(staging)?[..4], b"RIFF");
        assert_eq!(fs::read(&destination)?, b"previous");
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid attached artwork",
        ))
    });
    assert_eq!(failure.unwrap_err().kind(), io::ErrorKind::InvalidData);
    assert_eq!(fs::read(&destination).unwrap(), b"previous");
    assert_eq!(fs::read_dir(&scratch.0).unwrap().count(), 1);
    let successful = ddb_converter::wav_with_metadata(&job, &open, &cancel, &|_| {}, &|staging| {
        assert_eq!(&fs::read(staging)?[..4], b"RIFF");
        Ok(())
    });
    assert_eq!(successful.unwrap(), Outcome::Written { frames: 1 });
    assert_eq!(&fs::read(&destination).unwrap()[..4], b"RIFF");
}

#[derive(Clone)]
enum Samples {
    Int(u8, std::sync::Arc<[i32]>),
    Float(std::sync::Arc<[f32]>),
    Raw,
}

struct Fixture {
    data: Samples,
    at: usize,
    channels: u16,
    max_read: usize,
}

impl Decoder for Fixture {
    fn format(&self) -> Format {
        Format {
            rate: 48_000,
            channels: self.channels,
            channel_mask: if self.channels == 2 { 3 } else { 4 },
            encoding: match self.data {
                Samples::Int(valid_bits, _) => Encoding::S32 { valid_bits },
                Samples::Float(_) => Encoding::F32,
                Samples::Raw => Encoding::DsdMsb,
            },
        }
    }

    fn position(&self) -> u64 {
        self.at as u64
    }

    fn total_frames(&self) -> Option<u64> {
        let samples = match &self.data {
            Samples::Int(_, samples) => samples.len(),
            Samples::Float(samples) => samples.len(),
            Samples::Raw => return None,
        };
        Some((samples / usize::from(self.channels)) as u64)
    }

    fn seek(&mut self, position: u64) -> io::Result<()> {
        self.at = position as usize;
        Ok(())
    }

    fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
        let channels = usize::from(self.channels);
        let room = match &dst {
            AudioMut::S32(samples) => samples.len(),
            AudioMut::F32(samples) => samples.len(),
            AudioMut::Dsd(_) => panic!("raw input must be rejected before reading"),
        };
        let frames = (room / channels)
            .min(self.max_read)
            .min((self.total_frames().unwrap_or(0) as usize).saturating_sub(self.at));
        let range = self.at * channels..(self.at + frames) * channels;
        match (&self.data, dst) {
            (Samples::Int(_, source), AudioMut::S32(samples)) => {
                samples[..range.len()].copy_from_slice(&source[range])
            }
            (Samples::Float(source), AudioMut::F32(samples)) => {
                samples[..range.len()].copy_from_slice(&source[range])
            }
            _ => panic!("wrong fixture buffer"),
        }
        self.at += frames;
        Ok(frames)
    }
}

fn fixture(
    data: Samples,
    channels: u16,
    max_read: usize,
) -> impl Fn(&TrackKey) -> io::Result<Box<dyn Decoder>> + Sync {
    move |_| {
        Ok(Box::new(Fixture {
            data: data.clone(),
            at: 0,
            channels,
            max_read,
        }))
    }
}

fn wav_job(destination: PathBuf, frames: usize) -> WavJob {
    WavJob {
        sources: vec![key(0, frames as u64)],
        source_paths: Vec::new(),
        destination,
        existing: Existing::Replace,
    }
}

fn chunk<'a>(bytes: &'a [u8], kind: &[u8; 4]) -> &'a [u8] {
    assert_eq!(&bytes[..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WAVE");
    assert_eq!(
        u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize + 8,
        bytes.len()
    );
    let mut at = 12;
    loop {
        let len = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        if &bytes[at..at + 4] == kind {
            return &bytes[at + 8..at + 8 + len];
        }
        at += 8 + len + len % 2;
    }
}

fn render_fixture(
    scratch: &Scratch,
    name: &str,
    preset: ddb_converter::WavPreset,
    open: &(impl Fn(&TrackKey) -> io::Result<Box<dyn Decoder>> + Sync),
    frames: usize,
) -> Vec<u8> {
    let job = wav_job(scratch.0.join(name), frames);
    assert_eq!(
        ddb_converter::wav_with_preset(&job, preset, open, &AtomicBool::new(false), &|_| {})
            .unwrap(),
        Outcome::Written {
            frames: frames as u64
        }
    );
    fs::read(&job.destination).unwrap()
}

#[test]
fn unchanged_or_widened_precision_never_applies_dither_and_float_preserves_ieee_bytes() {
    use ddb_converter::{DitherMode, WavPreset};
    let scratch = Scratch::new();
    let source = [i16::MIN, -1, 0, 1, i16::MAX];
    let open = fixture(
        Samples::Int(16, source.map(|v| i32::from(v) << 16).to_vec().into()),
        1,
        2,
    );
    let preserved = render_fixture(
        &scratch,
        "preserve.wav",
        WavPreset::Preserve,
        &open,
        source.len(),
    );
    for mode in [DitherMode::Tpdf, DitherMode::NoiseShaped] {
        let same = render_fixture(
            &scratch,
            "same.wav",
            WavPreset::Pcm16(mode),
            &open,
            source.len(),
        );
        assert_eq!(same, preserved);
        let wider = render_fixture(
            &scratch,
            "wider.wav",
            WavPreset::Pcm24(mode),
            &open,
            source.len(),
        );
        let fmt = chunk(&wider, b"fmt ");
        assert_eq!(&fmt[..2], &0xfffeu16.to_le_bytes());
        assert_eq!(&fmt[14..20], &[24, 0, 22, 0, 24, 0]);
        let expected: Vec<_> = source
            .into_iter()
            .flat_map(|s| [0, s as u8, (s >> 8) as u8])
            .collect();
        assert_eq!(chunk(&wider, b"data"), expected);
        assert_eq!(wider.last(), Some(&0)); // Odd 15-byte data chunk has one RIFF pad.
    }

    let float_source = [-0.0_f32, 0.0625, 1.125, f32::from_bits(0x7fc0_1234)];
    let open = fixture(Samples::Float(float_source.to_vec().into()), 1, 2);
    let output = render_fixture(&scratch, "float.wav", WavPreset::Preserve, &open, 4);
    let fmt = chunk(&output, b"fmt ");
    assert_eq!(&fmt[14..20], &[32, 0, 22, 0, 32, 0]);
    assert_eq!(&fmt[24..28], &3u32.to_le_bytes()); // IEEE_FLOAT subformat.
    assert_eq!(chunk(&output, b"fact"), 4u32.to_le_bytes());
    assert_eq!(
        chunk(&output, b"data"),
        float_source
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect::<Vec<_>>()
    );
}

#[test]
fn explicit_16_bit_wav_has_unbiased_tpdf_and_noise_shaping_at_real_narrowing() {
    use ddb_converter::{DitherMode, WavPreset};
    let scratch = Scratch::new();
    let frames = 32_768;
    // One quarter of a 16-bit LSB, encoded as exact left-aligned 24-bit PCM.
    let data = Samples::Int(24, [16_384_i32, -16_384].repeat(frames).into());
    let short = fixture(data.clone(), 2, 19);
    let long = fixture(data, 2, 4096);
    let off = render_fixture(
        &scratch,
        "off.wav",
        WavPreset::Pcm16(DitherMode::Off),
        &long,
        frames,
    );
    assert!(chunk(&off, b"data").iter().all(|&b| b == 0));
    let tpdf = render_fixture(
        &scratch,
        "tpdf.wav",
        WavPreset::Pcm16(DitherMode::Tpdf),
        &short,
        frames,
    );
    let shaped = render_fixture(
        &scratch,
        "shaped.wav",
        WavPreset::Pcm16(DitherMode::NoiseShaped),
        &short,
        frames,
    );
    let repeated = render_fixture(
        &scratch,
        "repeat.wav",
        WavPreset::Pcm16(DitherMode::Tpdf),
        &long,
        frames,
    );
    assert_eq!(tpdf, repeated);
    let codes = |wav: &[u8]| {
        chunk(wav, b"data")
            .chunks_exact(2)
            .map(|bytes| i16::from_le_bytes(bytes.try_into().unwrap()))
            .collect::<Vec<_>>()
    };
    let tpdf = codes(&tpdf);
    let shaped = codes(&shaped);
    assert_eq!(tpdf.len(), frames * 2);
    assert!(tpdf.iter().all(|v| (-1..=1).contains(v)));
    for lane in 0..2 {
        let wanted = if lane == 0 { 0.25 } else { -0.25 };
        let average = tpdf
            .iter()
            .skip(lane)
            .step_by(2)
            .map(|&s| f64::from(s))
            .sum::<f64>()
            / frames as f64;
        assert!(
            (average - wanted).abs() < 0.025,
            "lane {lane}, mean {average}"
        );
    }
    let error = |codes: &[i16]| {
        codes
            .chunks_exact(64)
            .map(|block| {
                // The left lane should sum to 32 quarter-LSB samples per block.
                (block.iter().step_by(2).map(|&s| f64::from(s)).sum::<f64>() - 8.0).powi(2)
            })
            .sum::<f64>()
    };
    assert!(error(&shaped) < error(&tpdf) * 0.30);
}

#[test]
fn float_to_packed_24_bit_rounds_clips_and_keeps_frame_and_metadata_boundaries() {
    use ddb_converter::{DitherMode, WavPreset};
    let scratch = Scratch::new();
    let scale = 8_388_608.0_f32;
    let source = [-1.5, -0.75 / scale, 0.25 / scale, 0.75 / scale, 1.5];
    let open = fixture(Samples::Float(source.to_vec().into()), 1, 1);
    let output = render_fixture(
        &scratch,
        "narrow-24.wav",
        WavPreset::Pcm24(DitherMode::Off),
        &open,
        5,
    );
    let fmt = chunk(&output, b"fmt ");
    assert_eq!(&fmt[14..20], &[24, 0, 22, 0, 24, 0]);
    assert_eq!(&fmt[24..28], &1u32.to_le_bytes()); // PCM subformat.
    assert_eq!(
        chunk(&output, b"data"),
        [0, 0, 128, 255, 255, 255, 0, 0, 0, 1, 0, 0, 255, 255, 127]
    );
    let dithered = render_fixture(
        &scratch,
        "narrow-24-dither.wav",
        WavPreset::Pcm24(DitherMode::Tpdf),
        &fixture(Samples::Float(vec![0.0; 4097].into()), 1, 17),
        4097,
    );
    let samples: Vec<_> = chunk(&dithered, b"data")
        .chunks_exact(3)
        .map(|s| i32::from_le_bytes([0, s[0], s[1], s[2]]) >> 8)
        .collect();
    assert!(samples.contains(&1) && samples.contains(&-1));
    assert!(samples.iter().all(|s| (-1..=1).contains(s)));
    assert_eq!(samples.len(), 4097);
    assert_eq!(dithered.last(), Some(&0));

    let jobs = [wav_job(scratch.0.join("batch.wav"), 5)];
    let attached = AtomicBool::new(false);
    let outcomes = ddb_converter::batch_wav_with_preset_and_metadata(
        &jobs,
        WavPreset::Pcm24(DitherMode::Off),
        Some(1),
        open,
        &AtomicBool::new(false),
        |_, _| {},
        |i, staging| {
            assert_eq!(i, 0);
            assert_eq!(fs::read(staging)?, output);
            assert!(!jobs[i].destination.exists());
            attached.store(true, Ordering::Relaxed);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(
        outcomes.into_iter().next().unwrap().unwrap(),
        Outcome::Written { frames: 5 }
    );
    assert!(attached.load(Ordering::Relaxed));
    assert_eq!(fs::read(&jobs[0].destination).unwrap(), output);
}

#[test]
fn raw_dsd_nonfinite_data_cancel_and_early_eof_do_not_publish_a_narrowed_wave() {
    use ddb_converter::{DitherMode, WavPreset};
    let scratch = Scratch::new();
    let job = wav_job(scratch.0.join("previous.wav"), 5000);
    fs::write(&job.destination, b"previous").unwrap();
    let preset = WavPreset::Pcm16(DitherMode::NoiseShaped);
    let cancel = AtomicBool::new(false);
    let attempt = |data, cancel_after_write| {
        ddb_converter::wav_with_preset_and_metadata(
            &job,
            preset,
            &fixture(data, 1, 250),
            &cancel,
            &|_| {
                if cancel_after_write {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            &|_| panic!("metadata must not run after conversion failure"),
        )
        .unwrap_err()
        .kind()
    };
    assert_eq!(attempt(Samples::Raw, false), io::ErrorKind::InvalidInput);
    assert_eq!(
        attempt(Samples::Float(vec![0.0, f32::INFINITY].into()), false),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        attempt(Samples::Float(vec![0.25; 250].into()), false),
        io::ErrorKind::UnexpectedEof
    );
    assert_eq!(
        attempt(Samples::Float(vec![0.25; 5000].into()), true),
        io::ErrorKind::Interrupted
    );
    assert_eq!(fs::read(&job.destination).unwrap(), b"previous");
    assert_eq!(fs::read_dir(&scratch.0).unwrap().count(), 1);
}

#[test]
fn explicit_pcm32_and_float32_preserve_or_round_only_as_requested() {
    use ddb_converter::{DitherMode, WavPreset};
    let dir = Scratch::new();
    let source = [i32::MIN, -131_071, -1, 0, 1, 1_073_741_825, i32::MAX];
    let open = fixture(Samples::Int(32, source.to_vec().into()), 1, 3);
    let pcm = DitherMode::NoiseShaped;
    let target = WavPreset::Pcm32(pcm)
        .inspect(open(&key(0, 7)).unwrap().format())
        .unwrap();
    assert!(!target.quantizes_to_integer);
    assert_eq!(target.dither, DitherMode::Off);
    let bytes = render_fixture(&dir, "pcm.wav", WavPreset::Pcm32(pcm), &open, 7);
    assert_eq!(
        chunk(&bytes, b"data"),
        source.map(i32::to_le_bytes).concat()
    );

    let output = render_fixture(&dir, "float.wav", WavPreset::Float32, &open, 7);
    let expected = [
        -1.,
        -131_071.0 / 2_147_483_648.0,
        -4.656613e-10,
        0.,
        4.656613e-10,
        0.5,
        1.,
    ];
    let actual = chunk(&output, b"data")
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
        .collect::<Vec<_>>();
    assert_eq!(actual, expected);
    assert_eq!(chunk(&output, b"fact"), 7u32.to_le_bytes());
    assert_eq!(&chunk(&output, b"fmt ")[24..28], &3u32.to_le_bytes());

    let f = fixture(Samples::Float(vec![-1.5, -0.75, 0.25, 1.125].into()), 1, 3);
    let inspected = WavPreset::Pcm32(DitherMode::Tpdf)
        .inspect(f(&key(0, 4)).unwrap().format())
        .unwrap();
    assert!(inspected.quantizes_to_integer);
    assert_eq!(inspected.dither, DitherMode::Tpdf);
    let output = render_fixture(&dir, "int.wav", WavPreset::Pcm32(DitherMode::Off), &f, 4);
    let expected = [i32::MIN, -1_610_612_736, 536_870_912, i32::MAX];
    assert_eq!(
        chunk(&output, b"data"),
        expected.map(i32::to_le_bytes).concat()
    );
}

#[cfg(unix)]
#[test]
fn wav_preflight_is_read_only_and_rejects_collisions_across_the_batch() {
    use ddb_converter::{preflight_wav, DitherMode, WavOutputPlan, WavPreset};
    use std::os::unix::fs::symlink;

    let dir = Scratch::new();
    let source = dir.0.join("source.flac");
    fs::write(&source, b"source witness").unwrap();
    let root = dir.0.join("real");
    fs::create_dir(&root).unwrap();
    let link = dir.0.join("root-link");
    symlink(&root, &link).unwrap();

    let new_output = |dest: PathBuf| WavJob {
        sources: vec![key(1, 3), key(6, 7)],
        source_paths: vec![source.clone()],
        destination: dest,
        existing: Existing::Error,
    };
    let want = root.join("missing/out.wav");
    let chosen = WavPreset::Pcm24(DitherMode::Tpdf);
    let job = new_output(want.clone());
    let plan = preflight_wav(&[job], chosen, &open).unwrap();
    let WavOutputPlan::Ready {
        destination,
        target,
        frames,
        pcm_bytes,
    } = &plan[0]
    else {
        panic!("expected ready output");
    };
    assert_eq!(destination, &want);
    assert_eq!((*frames, *pcm_bytes), (3, 54));
    assert_eq!(target.dither, DitherMode::Off);
    assert!(!target.quantizes_to_integer);
    assert_eq!(target.format.encoding, Encoding::S32 { valid_bits: 24 });
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);

    let never_open = |_: &TrackKey| -> io::Result<Box<dyn Decoder>> {
        panic!("must fail before opening any input")
    };
    let err = preflight_wav(
        &[new_output(want), new_output(link.join("missing/out.wav"))],
        WavPreset::Preserve,
        &never_open,
    )
    .unwrap_err();
    assert!(err.to_string().contains("duplicate"));

    let alias = root.join("hardlinked.wav");
    fs::hard_link(&source, &alias).unwrap();
    let mut other = new_output(alias);
    other.source_paths.clear();
    let jobs = [new_output(root.join("another.wav")), other];
    assert!(preflight_wav(&jobs, WavPreset::Preserve, &never_open)
        .unwrap_err()
        .to_string()
        .contains("aliases a source"));
    assert!(batch_wav(
        &jobs,
        Some(1),
        never_open,
        &AtomicBool::new(false),
        |_, _| {}
    )
    .unwrap_err()
    .to_string()
    .contains("aliases a source"));
    assert_eq!(fs::read(&source).unwrap(), b"source witness");

    let occupied = root.join("occupied.wav");
    fs::write(&occupied, b"previous").unwrap();
    assert_eq!(
        preflight_wav(
            &[new_output(occupied.clone())],
            WavPreset::Preserve,
            &never_open
        )
        .unwrap_err()
        .kind(),
        io::ErrorKind::AlreadyExists
    );
    let mut skip = new_output(occupied.clone());
    skip.existing = Existing::Skip;
    assert_eq!(
        preflight_wav(&[skip], WavPreset::Preserve, &never_open).unwrap(),
        [WavOutputPlan::Skipped {
            destination: occupied.clone()
        }]
    );
    assert_eq!(fs::read(&occupied).unwrap(), b"previous");
}

#[test]
fn wav_preflight_checks_exact_source_clock_seek_and_riff_limit_without_reading_pcm() {
    use ddb_converter::{preflight_wav, WavOutputPlan, WavPreset};

    struct Header {
        format: Format,
        length: Option<u64>,
        pos: u64,
        seekable: bool,
    }
    impl Decoder for Header {
        fn format(&self) -> Format {
            self.format
        }
        fn total_frames(&self) -> Option<u64> {
            self.length
        }
        fn position(&self) -> u64 {
            self.pos
        }
        fn seek(&mut self, pos: u64) -> io::Result<()> {
            if !self.seekable {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "source does not seek",
                ));
            }
            self.pos = pos;
            Ok(())
        }
        fn read(&mut self, _: AudioMut<'_>) -> io::Result<usize> {
            panic!("preflight must not read PCM")
        }
    }

    let dir = Scratch::new();
    let make = |start, end| {
        let mut job = wav_job(dir.0.join("missing/output.wav"), 0);
        job.existing = Existing::Error;
        job.sources[0].range = TrackRange { start, end };
        job
    };
    let pcm = Format {
        rate: 48_000,
        channels: 1,
        channel_mask: 4,
        encoding: Encoding::S32 { valid_bits: 8 },
    };
    let header = |format, length, seekable| {
        move |_: &TrackKey| -> io::Result<Box<dyn Decoder>> {
            Ok(Box::new(Header {
                format,
                length,
                pos: 0,
                seekable,
            }))
        }
    };
    let check = |start, end, total, seekable| {
        preflight_wav(
            &[make(start, end)],
            WavPreset::Preserve,
            &header(pcm, total, seekable),
        )
    };
    let unknown = check(0, None, None, true).unwrap_err();
    assert_eq!(unknown.kind(), io::ErrorKind::Unsupported);
    assert!(unknown.to_string().contains("finite frame range"));

    let plan = check(41, Some(48), None, true).unwrap();
    assert!(matches!(
        plan.as_slice(),
        [WavOutputPlan::Ready {
            frames: 7,
            pcm_bytes: 7,
            ..
        }]
    ));
    let plan = check(41, None, Some(48), true).unwrap();
    assert!(matches!(
        plan.as_slice(),
        [WavOutputPlan::Ready {
            frames: 7,
            pcm_bytes: 7,
            ..
        }]
    ));
    assert_eq!(
        check(41, Some(48), None, false).unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    for range in [(48, Some(41)), (0, Some(49)), (49, None), (48, Some(48))] {
        assert_eq!(
            check(range.0, range.1, Some(48), true).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    // Mono 8-bit, plain 44-byte header. RIFF size excludes its first 8 bytes;
    // an odd payload needs one pad byte. The fixture advertises only a size.
    let largest = u64::from(u32::MAX) - 37;
    assert!(check(0, None, Some(largest), true).is_ok());
    for size in [largest + 1, u64::MAX] {
        assert_eq!(
            check(0, None, Some(size), true).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
    }
    let raw = Format {
        encoding: Encoding::DsdMsb,
        ..pcm
    };
    assert!(preflight_wav(
        &[make(0, Some(3))],
        WavPreset::Float32,
        &header(raw, Some(3), true)
    )
    .unwrap_err()
    .to_string()
    .contains("convert DSD to PCM"));

    let later = dir.0.join("not-yet-present.wav");
    fs::write(&later, b"sample").unwrap();
    let mut replacing = make(0, Some(1));
    replacing.existing = Existing::Replace;
    assert!(preflight_wav(&[replacing], WavPreset::Preserve, &open)
        .unwrap_err()
        .to_string()
        .contains("no-overwrite"));
    assert!(!dir.0.join("missing").exists());
}

#[test]
#[ignore = "independent WAVE probe and PCM decode require local ffprobe and ffmpeg"]
fn explicit_wave_outputs_match_independent_probe_and_pcm() {
    use ddb_converter::{DitherMode, WavPreset};
    use std::process::Command;

    let scratch = Scratch::new();
    let source = [
        i32::MIN,
        i32::MAX - 0xffff,
        -0x0100_0000,
        0x0240_0000,
        0x0001_0000,
        -0x0001_0000,
        0x4000_0000,
        -0x4000_0000,
    ];
    let presets = [
        (WavPreset::Preserve, "pcm_s32le", "s32le"),
        (WavPreset::Pcm16(DitherMode::Off), "pcm_s16le", "s32le"),
        (WavPreset::Pcm24(DitherMode::Off), "pcm_s24le", "s32le"),
        (WavPreset::Pcm32(DitherMode::Off), "pcm_s32le", "s32le"),
        (WavPreset::Float32, "pcm_f32le", "f32le"),
    ];
    let pcm = fixture(Samples::Int(32, source.to_vec().into()), 2, 2);
    for (i, (preset, codec, raw)) in presets.into_iter().enumerate() {
        let file = format!("oracle-{i}.wav");
        render_fixture(&scratch, &file, preset, &pcm, 4);
        let path = scratch.0.join(file);
        let probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_name,sample_rate,channels",
            ])
            .arg(&path)
            .output()
            .unwrap();
        assert!(probe.status.success());
        let meta = String::from_utf8(probe.stdout).unwrap();
        assert!(meta.contains(&format!("codec_name={codec}\n")));
        assert!(meta.contains("sample_rate=48000\n") && meta.contains("channels=2\n"));
        let decoded = Command::new("ffmpeg")
            .args(["-v", "error", "-nostdin", "-i"])
            .arg(&path)
            .args(["-c:a", &format!("pcm_{raw}"), "-f", raw, "pipe:1"])
            .output()
            .unwrap();
        assert!(decoded.status.success());
        let expected = if raw == "f32le" {
            [
                -1.0_f32,
                0.999_969_5,
                -0.007_812_5,
                0.017_578_125,
                0.000_030_517_578,
                -0.000_030_517_578,
                0.5,
                -0.5,
            ]
            .map(f32::to_le_bytes)
            .concat()
        } else {
            source.map(i32::to_le_bytes).concat()
        };
        assert_eq!(decoded.stdout, expected, "{codec} payload differs");
    }
}
