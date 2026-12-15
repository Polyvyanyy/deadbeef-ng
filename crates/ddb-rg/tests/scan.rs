use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format, TrackKey, TrackRange};
use ddb_rg::{scan, ScanJob};
use std::{io, sync::atomic::AtomicBool};

struct Tone {
    pos: u64,
    amplitude: f32,
}
impl Decoder for Tone {
    fn format(&self) -> Format {
        Format {
            rate: 48_000,
            channels: 1,
            channel_mask: 4,
            encoding: Encoding::F32,
        }
    }
    fn position(&self) -> u64 {
        self.pos
    }
    fn total_frames(&self) -> Option<u64> {
        Some(48_000)
    }
    fn seek(&mut self, pos: u64) -> io::Result<()> {
        self.pos = pos;
        Ok(())
    }
    fn read(&mut self, out: AudioMut<'_>) -> io::Result<usize> {
        let AudioMut::F32(b) = out else {
            panic!("expected float")
        };
        let n = b.len().min((48_000 - self.pos) as usize);
        for (i, value) in b[..n].iter_mut().enumerate() {
            *value = self.amplitude
                * ((self.pos + i as u64) as f32 * std::f32::consts::TAU / 48.0).sin();
        }
        self.pos += n as u64;
        Ok(n)
    }
}

#[test]
fn parallel_album_cue_ranges_equal_serial() {
    let jobs = (1..=8)
        .map(|a| ScanJob {
            key: TrackKey {
                uri: a.to_string(),
                stream: None,
                range: TrackRange::new(4800, Some(43_200)).unwrap(),
            },
            album: Some("album".into()),
        })
        .collect::<Vec<_>>();
    let open = |key: &TrackKey| -> io::Result<Box<dyn Decoder>> {
        Ok(Box::new(Tone {
            pos: 0,
            amplitude: key.uri.parse::<f32>().unwrap() * 0.08,
        }))
    };
    let cancel = AtomicBool::new(false);
    let run = |n| {
        scan(&jobs, Some(n), open, &cancel)
            .unwrap()
            .into_iter()
            .map(Result::unwrap)
            .collect::<Vec<_>>()
    };
    let serial = run(1);
    let parallel = run(8);
    assert_eq!(parallel, serial);
    let album = parallel[0].album.unwrap();
    assert!((album.peak - 0.64).abs() < 0.000_1);
    assert!(parallel[0].track.db.unwrap() > album.db.unwrap());
    assert!(parallel[7].track.db.unwrap() < album.db.unwrap());
    assert!(parallel[7].tags().contains_key("REPLAYGAIN_ALBUM_GAIN"));
}

#[test]
fn cancelled_jobs_do_not_write_gain() {
    let jobs = [ScanJob {
        key: TrackKey {
            uri: "one".into(),
            stream: None,
            range: TrackRange::default(),
        },
        album: None,
    }];
    let out = scan(
        &jobs,
        Some(2),
        |_| panic!("cancelled jobs must not open media"),
        &AtomicBool::new(true),
    )
    .unwrap();
    assert_eq!(
        out[0].as_ref().unwrap_err().kind(),
        io::ErrorKind::Interrupted
    );
}
