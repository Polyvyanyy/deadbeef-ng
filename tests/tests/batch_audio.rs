mod support;

use ddb_converter::{batch_wav, portable_component, Existing, Outcome, WavJob};
use ddb_decoders::PcmFactory;
use ddb_integration::fixtures::{flac, PCM_FRAMES};
use ddb_plugin_api::{AudioMut, DecoderFactory, Encoding, TrackKey, TrackRange};
use ddb_rg::{scan, ScanJob};
use std::{
    fs, io,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Mutex,
    },
};
use support::MemoryMedia;

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        for _ in 0..32 {
            let number = NEXT.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("ddb-batch-{}-{number}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no test directory available",
        ))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn key(uri: &str, start: usize, end: usize) -> TrackKey {
    TrackKey {
        uri: uri.to_owned(),
        stream: None,
        range: TrackRange::new(start as u64, Some(end as u64)).unwrap(),
    }
}

#[test]
fn converter_preserves_32_bit_ranges_in_parallel_wav_outputs() {
    let scratch = Scratch::new().unwrap();
    let fixture = flac(44100, 32, true);
    let jobs = [
        WavJob {
            sources: vec![key("image.flac", 383, 728), key("image.flac", 1201, 2049)],
            source_paths: vec![],
            destination: scratch
                .0
                .join(format!("{}.wav", portable_component("Joined: 01"))),
            existing: Existing::Error,
        },
        WavJob {
            sources: vec![key("image.flac", 3572, PCM_FRAMES)],
            source_paths: vec![],
            destination: scratch.0.join("Track 2.wav"),
            existing: Existing::Error,
        },
    ];
    let progress = Mutex::new([0; 2]);
    let results = batch_wav(
        &jobs,
        Some(2),
        |_| PcmFactory.open(Box::new(MemoryMedia::new(fixture.bytes.clone())), None),
        &AtomicBool::new(false),
        |i, frames| progress.lock().unwrap()[i] = frames,
    )
    .unwrap();
    let expected = [
        [
            &fixture.pcm[383 * 2..728 * 2],
            &fixture.pcm[1201 * 2..2049 * 2],
        ]
        .concat(),
        fixture.pcm[3572 * 2..].to_vec(),
    ];
    for (index, result) in results.into_iter().enumerate() {
        let frames = (expected[index].len() / 2) as u64;
        assert_eq!(result.unwrap(), Outcome::Written { frames });
        assert_eq!(progress.lock().unwrap()[index], frames);
        let bytes = fs::read(&jobs[index].destination).unwrap();
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(u16::from_le_bytes([bytes[20], bytes[21]]), 0xfffe); // extensible
        let mut decoder = PcmFactory
            .open(Box::new(MemoryMedia::new(bytes)), None)
            .unwrap();
        assert_eq!(decoder.format().encoding, Encoding::S32 { valid_bits: 32 });
        let mut actual = vec![0; expected[index].len()];
        let mut read_frames = 0;
        while read_frames < frames as usize {
            let got = decoder
                .read(AudioMut::S32(&mut actual[read_frames * 2..]))
                .unwrap();
            assert_ne!(got, 0);
            read_frames += got;
        }
        assert_eq!(actual, expected[index]);
    }
}

fn tone(amplitude: f64) -> Vec<u8> {
    const RATE: u32 = 48_000;
    const TOTAL: usize = RATE as usize * 2;
    let data_len = (TOTAL * 4) as u32;
    let mut bytes = b"RIFF".to_vec();
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes()); // signed integer PCM
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&RATE.to_le_bytes());
    bytes.extend_from_slice(&(RATE * 4).to_le_bytes());
    bytes.extend_from_slice(&4u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for frame in 0..TOTAL {
        let angle = std::f64::consts::TAU * frame as f64 / 48.0;
        let level = if frame < 4800 { 32_000.0 } else { amplitude };
        let sample = (level * angle.sin()).round() as i16;
        bytes.extend_from_slice(&sample.to_le_bytes());
        bytes.extend_from_slice(&(-sample).to_le_bytes());
    }
    bytes
}

#[test]
fn replaygain_batch_keeps_order_and_measures_only_selected_ranges() {
    let jobs = [
        ScanJob {
            key: key("quiet.wav", 4800, 96000),
            album: Some("Album".to_owned()),
        },
        ScanJob {
            key: key("loud.wav", 4800, 96000),
            album: Some("Album".to_owned()),
        },
    ];
    let quiet = tone(4096.0);
    let loud = tone(8192.0);
    let mut results = scan(
        &jobs,
        Some(2),
        |key| {
            let bytes = if key.uri == "quiet.wav" {
                quiet.clone()
            } else {
                loud.clone()
            };
            PcmFactory.open(Box::new(MemoryMedia::new(bytes)), None)
        },
        &AtomicBool::new(false),
    )
    .unwrap()
    .into_iter();
    let quiet = results.next().unwrap().unwrap();
    let loud = results.next().unwrap().unwrap();
    assert!(results.next().is_none());
    assert!((quiet.track.peak - 0.125).abs() < 1.0 / 32_768.0);
    assert!((loud.track.peak - 0.25).abs() < 1.0 / 32_768.0);
    let q = quiet.track.db.unwrap();
    let l = loud.track.db.unwrap();
    assert!((q - l - 20.0 * 2.0_f64.log10()).abs() < 0.05);
    assert_eq!(quiet.album, loud.album);
    let album = quiet.album.unwrap();
    assert_eq!(album.peak, loud.track.peak);
    assert!(l < album.db.unwrap() && album.db.unwrap() < q);
}
