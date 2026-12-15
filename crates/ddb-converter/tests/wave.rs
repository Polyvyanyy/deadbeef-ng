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
