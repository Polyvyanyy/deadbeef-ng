use ddb_plugin_api::{AudioMut, Decoder, Encoding, Format, TrackKey, TrackRange};
use ddb_rg::{integrated_pcm, scan, ScanJob};
use std::{
    io::{self, ErrorKind},
    sync::{atomic::AtomicBool, Arc},
};

const RATE: u32 = 48_000;

fn format(channels: u16, channel_mask: u32) -> Format {
    Format {
        rate: RATE,
        channels,
        channel_mask,
        encoding: Encoding::F32,
    }
}

struct FloatSource {
    pcm: Arc<[f32]>,
    format: Format,
    pos: u64,
}
impl Decoder for FloatSource {
    fn format(&self) -> Format {
        self.format
    }
    fn total_frames(&self) -> Option<u64> {
        Some(self.pcm.len() as u64 / u64::from(self.format.channels))
    }
    fn position(&self) -> u64 {
        self.pos
    }
    fn seek(&mut self, pos: u64) -> io::Result<()> {
        self.pos = pos;
        Ok(())
    }
    fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
        let AudioMut::F32(dst) = dst else {
            panic!("expected F32");
        };
        let channels = usize::from(self.format.channels);
        let at = self.pos as usize * channels;
        let frames = (dst.len() / channels)
            .min((self.pcm.len() - at) / channels)
            .min(701);
        let samples = frames * channels;
        dst[..samples].copy_from_slice(&self.pcm[at..at + samples]);
        self.pos += frames as u64;
        Ok(frames)
    }
}

fn scanner(pcm: &[f32], format: Format) -> f64 {
    let ch = usize::from(format.channels);
    let lead = 53;
    let tail = 67;
    let mut source = vec![0.9; lead * ch];
    source.extend_from_slice(pcm);
    source.extend(std::iter::repeat_n(-0.85, tail * ch));
    let source: Arc<[f32]> = source.into();
    let job = ScanJob {
        key: TrackKey {
            uri: "pcm".into(),
            stream: None,
            range: TrackRange::new(lead as u64, Some((lead + pcm.len() / ch) as u64)).unwrap(),
        },
        album: None,
    };
    scan(
        &[job],
        Some(1),
        |_| {
            Ok(Box::new(FloatSource {
                pcm: source.clone(),
                format,
                pos: 0,
            }))
        },
        &AtomicBool::new(false),
    )
    .unwrap()
    .remove(0)
    .unwrap()
    .track_metrics
    .integrated_lufs
    .unwrap()
}

fn sine(frame: u32, hz: f64) -> f32 {
    (std::f64::consts::TAU * (f64::from(frame) * hz / f64::from(RATE))).sin() as f32
}

#[test]
fn two_calibrated_stereo_clips_match_scanner_and_the_known_level_difference() {
    let a = (0..2 * RATE)
        .flat_map(|frame| [0.45 * sine(frame, 1000.), 0.28 * sine(frame, 751.)])
        .collect::<Vec<_>>();
    let b = a.iter().map(|sample| sample * 0.5).collect::<Vec<_>>();
    let stereo = format(2, 3);
    let cancel = AtomicBool::new(false);
    let lufs_a = integrated_pcm(&a, stereo, &cancel).unwrap().unwrap();
    let lufs_b = integrated_pcm(&b, stereo, &cancel).unwrap().unwrap();
    assert_eq!(lufs_a, scanner(&a, stereo));
    assert_eq!(lufs_b, scanner(&b, stereo));
    assert!((lufs_a - lufs_b - 20.0 * 2f64.log10()).abs() < 0.12);
    assert_eq!(
        lufs_a,
        integrated_pcm(&a, format(2, 0), &cancel).unwrap().unwrap()
    );
}

#[test]
fn explicit_surround_layout_matches_scanner_and_excludes_lfe_energy() {
    let quiet_lfe = (0..RATE)
        .flat_map(|n| {
            [
                sine(n, 1000.) * 0.25,
                sine(n, 701.) * 0.1,
                0.0,
                0.0,
                sine(n, 173.) * 0.08,
                0.0,
            ]
        })
        .collect::<Vec<_>>();
    let mut loud_lfe = quiet_lfe.clone();
    for (n, frame) in loud_lfe.chunks_exact_mut(6).enumerate() {
        frame[3] = 0.95 * sine(n as u32, 100.0);
    }
    let surround = format(6, 0x3f);
    let cancel = AtomicBool::new(false);
    let quiet = integrated_pcm(&quiet_lfe, surround, &cancel)
        .unwrap()
        .unwrap();
    let loud = integrated_pcm(&loud_lfe, surround, &cancel)
        .unwrap()
        .unwrap();
    assert_eq!(quiet, loud);
    assert_eq!(quiet, scanner(&loud_lfe, surround));
}

#[test]
fn silence_unknown_invalid_and_cancelled_clips_do_not_return_a_lufs_number() {
    let cancel = AtomicBool::new(false);
    let stereo = format(2, 3);
    assert_eq!(integrated_pcm(&[], stereo, &cancel).unwrap(), None);
    assert_eq!(
        integrated_pcm(&vec![0.0; 96_000], stereo, &cancel).unwrap(),
        None
    );
    let short = (0..RATE / 10)
        .map(|i| sine(i, 1000.) * 0.95)
        .collect::<Vec<_>>();
    assert_eq!(integrated_pcm(&short, format(1, 4), &cancel).unwrap(), None);
    let below_gate = (0..RATE)
        .map(|i| sine(i, 1000.) * 0.000_001)
        .collect::<Vec<_>>();
    assert_eq!(
        integrated_pcm(&below_gate, format(1, 4), &cancel).unwrap(),
        None
    );

    assert_eq!(
        integrated_pcm(&[0.0], stereo, &cancel).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    let mut invalid = vec![0.125; 19_000];
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        invalid[18_999] = bad;
        assert_eq!(
            integrated_pcm(&invalid, stereo, &cancel)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );
    }
    for info in [
        format(6, 0),
        format(6, 3),
        format(2, 0x8000_0001),
        Format {
            rate: 768_001,
            ..stereo
        },
    ] {
        assert_eq!(
            integrated_pcm(&[0.0; 6], info, &cancel).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
    }
    let int = Format {
        encoding: Encoding::S32 { valid_bits: 32 },
        ..stereo
    };
    assert_eq!(
        integrated_pcm(&[0.0, 0.0], int, &cancel)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    let stopped = AtomicBool::new(true);
    assert_eq!(
        integrated_pcm(&invalid, stereo, &stopped)
            .unwrap_err()
            .kind(),
        ErrorKind::Interrupted
    );
}
