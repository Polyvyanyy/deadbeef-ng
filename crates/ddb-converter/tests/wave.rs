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
