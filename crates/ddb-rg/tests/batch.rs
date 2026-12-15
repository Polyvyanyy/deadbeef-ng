use ddb_plugin_api::{AudioMut, Decoder, Encoding, EntryId, Format, TrackKey, TrackRange};
use ddb_rg::{
    preflight_scan, run_scan, scan, Measurement, ScanInput, ScanJob, ScanMode, ScanOutcome,
    ScanReport, ScanState,
};
use std::{
    io::{self, ErrorKind},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

const RATE: u32 = 48_000;

fn row(id: u64, uri: &str, start: u64, end: Option<u64>, album: Option<&str>) -> ScanInput {
    ScanInput {
        entry: EntryId(id),
        key: TrackKey {
            uri: uri.into(),
            stream: Some(7),
            range: TrackRange { start, end },
        },
        album: album.map(str::to_owned),
    }
}

struct Tone {
    position: u64,
    signal_end: u64,
    declared: Option<u64>,
    format: Format,
    amplitude: f32,
    max_read: usize,
    exact_seek: bool,
    taper: Option<(u64, u64)>,
}

impl Tone {
    fn from_key(key: &TrackKey) -> Self {
        Self {
            position: 0,
            signal_end: 96_000,
            declared: Some(96_000),
            format: Format {
                rate: RATE,
                channels: 1,
                channel_mask: 4,
                encoding: Encoding::F32,
            },
            amplitude: key.uri.parse().unwrap_or(0.5),
            max_read: 1019,
            exact_seek: true,
            taper: None,
        }
    }
}

fn sample(frame: u64, amplitude: f32, taper: Option<(u64, u64)>) -> f32 {
    let envelope = taper.map_or(1.0, |(start, end)| {
        let edge = frame
            .saturating_sub(start)
            .min(end.saturating_sub(frame + 1));
        (std::f64::consts::FRAC_PI_2 * edge.min(480) as f64 / 480.0)
            .sin()
            .powi(2) as f32
    });
    amplitude * envelope * (std::f64::consts::TAU * (frame % 48) as f64 / 48.0).sin() as f32
}

impl Decoder for Tone {
    fn format(&self) -> Format {
        self.format
    }
    fn total_frames(&self) -> Option<u64> {
        self.declared
    }
    fn position(&self) -> u64 {
        self.position
    }
    fn seek(&mut self, frame: u64) -> io::Result<()> {
        self.position = if self.exact_seek { frame } else { frame + 1 };
        Ok(())
    }
    fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
        let AudioMut::F32(dst) = dst else {
            panic!("expected F32");
        };
        let n = ((self.signal_end.saturating_sub(self.position)) as usize)
            .min(dst.len())
            .min(self.max_read);
        for (offset, value) in dst[..n].iter_mut().enumerate() {
            *value = sample(self.position + offset as u64, self.amplitude, self.taper);
        }
        self.position += n as u64;
        Ok(n)
    }
}

fn open(key: &TrackKey) -> io::Result<Box<dyn Decoder>> {
    Ok(Box::new(Tone::from_key(key)))
}

fn measurements(report: &ScanReport) -> Vec<Measurement> {
    report
        .rows
        .iter()
        .filter_map(|row| match row.outcome {
            ScanOutcome::Measured(m) => Some(m),
            _ => None,
        })
        .collect()
}

#[test]
fn immutable_cue_ranges_match_existing_metrics_with_explicit_groups() {
    let cancel = AtomicBool::new(false);
    let mut inputs = [
        row(42, "0.25", 731, Some(41_303), Some("album1")),
        row(12, "0.25", 41_303, Some(78_813), Some("album1")),
        row(71, "0.5", 505, Some(43_827), Some("album1")),
        row(99, "0.9", 1001, None, Some("album2")),
    ];
    let snapshot = inputs.clone();
    let plan = preflight_scan(&inputs, ScanMode::Album, &open, &cancel).unwrap();
    assert_eq!(plan.mode(), ScanMode::Album);
    assert_eq!(plan.rows()[3].input.key.range.end, None);
    assert_eq!(plan.rows()[3].end, 96_000);
    inputs[0].key.range.start = 9717;

    let mut progress = Vec::new();
    let report = run_scan(&plan, Some(8), open, &cancel, |p| progress.push(p)).unwrap();
    assert_eq!(report.state, ScanState::Complete);
    assert!(!report.cancelled);
    let got = measurements(&report);
    assert_eq!(got.len(), snapshot.len());
    for (out, original) in report.rows.iter().zip(&snapshot) {
        assert_eq!(&out.planned.input, original);
    }
    assert_eq!(progress.first().unwrap().frames_done, 0);
    assert_eq!(progress.last().unwrap().finished_rows, snapshot.len());
    assert_eq!(progress.last().unwrap().frames_done, plan.frames());
    assert!(progress
        .windows(2)
        .all(|w| w[0].frames_done <= w[1].frames_done && w[0].finished_rows <= w[1].finished_rows));

    let legacy_jobs = snapshot
        .iter()
        .map(|s| ScanJob {
            key: s.key.clone(),
            album: s.album.clone(),
        })
        .collect::<Vec<_>>();
    let legacy = scan(&legacy_jobs, Some(1), open, &cancel)
        .unwrap()
        .into_iter()
        .map(Result::unwrap)
        .collect::<Vec<_>>();
    assert_eq!(got, legacy);
    assert_eq!(got[0].album, got[1].album);
    assert_eq!(got[1].album, got[2].album);
    assert_eq!(got[0].album.unwrap().peak, 0.5);
    assert_eq!(got[3].album.unwrap().peak, f64::from(0.9_f32));

    let track_plan = preflight_scan(&snapshot, ScanMode::Track, &open, &cancel).unwrap();
    let report = run_scan(&track_plan, Some(2), open, &cancel, |_| {}).unwrap();
    assert!(measurements(&report).iter().all(|m| m.album.is_none()));
}

#[test]
fn preflight_rejects_missing_album_unknown_length_bounds_and_nonexact_seek() {
    let cancel = AtomicBool::new(false);
    let never =
        |_: &TrackKey| -> io::Result<Box<dyn Decoder>> { panic!("invalid selection opened media") };
    let a = row(1, "source", 113, Some(2000), Some("group"));
    for selection in [
        vec![row(1, "source", 113, None, None)],
        vec![a.clone(), a.clone()],
        vec![row(2, "source", 900, Some(900), Some("group"))],
    ] {
        assert_eq!(
            preflight_scan(&selection, ScanMode::Album, &never, &cancel)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
    }
    assert!(preflight_scan(
        &[
            a.clone(),
            row(2, "source", 900, Some(13_000), Some("group"))
        ],
        ScanMode::Album,
        &open,
        &cancel
    )
    .unwrap_err()
    .to_string()
    .contains("overlapping"));
    assert!(preflight_scan(
        &[
            a.clone(),
            row(2, "source", 900, Some(13_000), Some("other"))
        ],
        ScanMode::Album,
        &open,
        &cancel
    )
    .is_ok());
    let unknown = |key: &TrackKey| -> io::Result<Box<dyn Decoder>> {
        Ok(Box::new(Tone {
            declared: None,
            ..Tone::from_key(key)
        }))
    };
    assert!(preflight_scan(std::slice::from_ref(&a), ScanMode::Track, &unknown, &cancel).is_ok());
    assert_eq!(
        preflight_scan(
            &[row(1, "source", 0, None, None)],
            ScanMode::Track,
            &unknown,
            &cancel
        )
        .unwrap_err()
        .kind(),
        ErrorKind::Unsupported
    );
    assert_eq!(
        preflight_scan(
            &[row(1, "source", 19, Some(96_001), None)],
            ScanMode::Track,
            &open,
            &cancel
        )
        .unwrap_err()
        .kind(),
        ErrorKind::InvalidInput
    );

    let imprecise = |key: &TrackKey| -> io::Result<Box<dyn Decoder>> {
        Ok(Box::new(Tone {
            exact_seek: false,
            ..Tone::from_key(key)
        }))
    };
    assert!(preflight_scan(
        std::slice::from_ref(&a),
        ScanMode::Track,
        &imprecise,
        &cancel
    )
    .unwrap_err()
    .to_string()
    .contains("exact start"));

    let expensive = |key: &TrackKey| -> io::Result<Box<dyn Decoder>> {
        let mut tone = Tone::from_key(key);
        tone.format.rate = 768_000;
        tone.format.channels = 32;
        Ok(Box::new(tone))
    };
    let heavy = (1..=3)
        .map(|i| row(i, "wide", 0, Some(100), None))
        .collect::<Vec<_>>();
    assert!(preflight_scan(&heavy, ScanMode::Track, &expensive, &cancel)
        .unwrap_err()
        .to_string()
        .contains("measurement budget"));
}

#[test]
fn early_and_late_cancellation_keep_only_completed_track_results() {
    let cancel = AtomicBool::new(false);
    let selection = (1..=3)
        .map(|id| row(id, &id.to_string(), 31, Some(30_152), Some("a")))
        .collect::<Vec<_>>();
    let plan = preflight_scan(&selection, ScanMode::Album, &open, &cancel).unwrap();
    let opened = AtomicUsize::new(0);
    let stopped = run_scan(
        &plan,
        Some(1),
        |key| {
            if opened.fetch_add(1, Ordering::Relaxed) == 1 {
                cancel.store(true, Ordering::Release);
            }
            open(key)
        },
        &cancel,
        |_| {},
    )
    .unwrap();
    assert_eq!(opened.load(Ordering::Relaxed), 2);
    assert_eq!(stopped.state, ScanState::Partial);
    assert!(stopped.cancelled);
    assert_eq!(measurements(&stopped).len(), 1);
    assert!(measurements(&stopped)[0].album.is_none());
    assert!(matches!(stopped.rows[1].outcome, ScanOutcome::Cancelled));
    assert!(matches!(stopped.rows[2].outcome, ScanOutcome::Cancelled));

    let never =
        |_: &TrackKey| -> io::Result<Box<dyn Decoder>> { panic!("cancelled scan opened media") };
    let result = run_scan(&plan, Some(4), never, &cancel, |_| {}).unwrap();
    assert_eq!(result.state, ScanState::Cancelled);
    assert!(measurements(&result).is_empty());

    cancel.store(false, Ordering::Release);
    let report = run_scan(&plan, Some(4), open, &cancel, |p| {
        if p.finished_rows == selection.len() {
            cancel.store(true, Ordering::Release);
        }
    })
    .unwrap();
    assert_eq!(report.state, ScanState::Partial);
    let values = measurements(&report);
    assert_eq!(values.len(), selection.len());
    assert!(values.iter().all(|m| m.album.is_none()));
}

#[test]
fn partial_album_failure_never_sets_that_album_or_scans_a_replaced_format() {
    let cancel = AtomicBool::new(false);
    let selected = [
        row(1, "first", 111, Some(30_143), Some("a")),
        row(2, "short", 119, Some(30_445), Some("a")),
        row(3, "other", 121, Some(31_451), Some("b")),
        row(4, "changed", 123, Some(31_455), Some("c")),
    ];
    let plan = preflight_scan(&selected, ScanMode::Album, &open, &cancel).unwrap();
    let report = run_scan(
        &plan,
        Some(2),
        |key| {
            let mut source = Tone::from_key(key);
            if key.uri == "short" {
                source.signal_end = 212;
            }
            if key.uri == "changed" {
                source.format.rate = 44_100;
            }
            Ok(Box::new(source))
        },
        &cancel,
        |_| {},
    )
    .unwrap();
    assert_eq!(report.state, ScanState::Partial);
    assert!(!report.cancelled);
    let ScanOutcome::Measured(first) = report.rows[0].outcome else {
        panic!("missing first");
    };
    assert!(first.album.is_none());
    let ScanOutcome::Failed(short) = &report.rows[1].outcome else {
        panic!("missing EOF");
    };
    assert_eq!(short.kind(), ErrorKind::UnexpectedEof);
    let ScanOutcome::Measured(other) = report.rows[2].outcome else {
        panic!("missing other");
    };
    assert!(other.album.is_some());
    let ScanOutcome::Failed(changed) = &report.rows[3].outcome else {
        panic!("missing changed");
    };
    assert!(changed.to_string().contains("changed after planning"));
}

#[test]
#[ignore = "independent loudness and true-peak reference requires local ffmpeg"]
fn planned_range_matches_independent_ebur128_oracle() {
    use std::{
        fs,
        path::PathBuf,
        process::{Command, Stdio},
    };

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let dir = Scratch(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("replaygain-oracle-{}", std::process::id())),
    );
    fs::create_dir_all(&dir.0).unwrap();

    let mut tone = Tone::from_key(&row(9, "0.5", 0, None, None).key);
    tone.signal_end = 3 * u64::from(RATE) + 7999;
    tone.declared = Some(tone.signal_end);
    let start = 6119;
    let end = tone.signal_end - 711;
    assert_eq!(tone.amplitude, 0.5);
    // Match the external meter on a smoothly tapered selection without
    // conflating the independent meters' handling of abrupt end transients.
    let taper = Some((start, end));
    let data = (start..end)
        .flat_map(|f| sample(f, 0.5, taper).to_le_bytes())
        .collect::<Vec<_>>();
    let path = dir.0.join("selected.f32le");
    fs::write(&path, data).unwrap();

    let output = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-hide_banner",
            "-f",
            "f32le",
            "-ar",
            "48000",
            "-ac",
            "1",
            "-i",
        ])
        .arg(&path)
        .args(["-af", "ebur128=peak=true", "-f", "null", "-"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success());
    let raw = String::from_utf8(output.stderr).unwrap();
    let summary = raw.rsplit_once("Summary:").unwrap().1;
    let read_metric = |key: &str| -> f64 {
        summary
            .lines()
            .find_map(|line| {
                line.trim()
                    .strip_prefix(key)?
                    .split_whitespace()
                    .next()?
                    .parse()
                    .ok()
            })
            .unwrap()
    };

    let create = |key: &TrackKey| -> io::Result<Box<dyn Decoder>> {
        Ok(Box::new(Tone {
            signal_end: tone.signal_end,
            declared: tone.declared,
            taper,
            ..Tone::from_key(key)
        }))
    };
    let cancel = AtomicBool::new(false);
    let selection = [row(9, "0.5", start, Some(end), None)];
    let plan = preflight_scan(&selection, ScanMode::Track, &create, &cancel).unwrap();
    let report = run_scan(&plan, Some(1), create, &cancel, |p| {
        assert!(p.frames_done <= p.total_frames)
    })
    .unwrap();
    assert_eq!(report.state, ScanState::Complete);
    assert_eq!(plan.frames(), end - start);
    let actual = measurements(&report)[0];
    let lufs = actual.track_metrics.integrated_lufs.unwrap();
    let dtp = actual.track_metrics.true_peak_dbtp.unwrap();
    assert!(
        (lufs - read_metric("I:")).abs() <= 0.15,
        "{lufs} LUFS vs {summary}"
    );
    assert!(
        (dtp - read_metric("Peak:")).abs() <= 0.15,
        "{dtp} dBTP vs {summary}"
    );
    assert_eq!(actual.track.peak, 0.5);
    assert_eq!(actual.track.db.unwrap(), -18.0 - lufs);
}
