//! Exact finite ReplayGain selection and worker progress for the scanner.

use crate::{check_format, checkpoint, failure, measure_album, scan_one, Measurement, Scanned};
use ddb_plugin_api::{Decoder, EntryId, Format, TrackKey};
use std::{
    collections::{BTreeMap, HashSet},
    io::{self, ErrorKind},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

const MAX_ROWS: usize = 1024;
const MAX_WORKERS: usize = 4;
const MAX_METER_BYTES: u64 = 192 * 1024 * 1024;
const MAX_TRACK_SECONDS: u64 = 24 * 60 * 60;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScanMode {
    Track,
    Album,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScanInput {
    pub entry: EntryId,
    pub key: TrackKey,
    /// A stable, explicitly chosen group identifier, not a displayed album title.
    /// Required in album mode, ignored in track mode.
    pub album: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlannedScan {
    pub input: ScanInput,
    pub format: Format,
    /// Resolved exclusive end in native PCM frames; `input.key` is unchanged.
    pub end: u64,
    declared: Option<u64>,
}

impl PlannedScan {
    pub fn frames(&self) -> u64 {
        self.end - self.input.key.range.start
    }
}

#[derive(Clone, Debug)]
pub struct ScanPlan {
    rows: Vec<PlannedScan>,
    mode: ScanMode,
    frames: u64,
}

impl ScanPlan {
    pub fn rows(&self) -> &[PlannedScan] {
        &self.rows
    }

    pub fn mode(&self) -> ScanMode {
        self.mode
    }

    /// Sum of source frames for progress, not a duration across different rates.
    pub fn frames(&self) -> u64 {
        self.frames
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message)
}

fn unsupported(message: &str) -> io::Error {
    io::Error::new(ErrorKind::Unsupported, message)
}

/// Snapshot exact playlist rows and finite PCM boundaries without decoding
/// samples or writing tags. The opener returns the entire source decoder.
/// Run on a background worker; openings and seeks can do I/O. Cancellation
/// is checked around each decoder call, not inside a blocking decoder.
/// This verifies the reported format/length, not a content fingerprint.
pub fn preflight_scan(
    selection: &[ScanInput],
    mode: ScanMode,
    open: &impl Fn(&TrackKey) -> io::Result<Box<dyn Decoder>>,
    cancel: &AtomicBool,
) -> io::Result<ScanPlan> {
    checkpoint(cancel)?;
    if selection.is_empty() || selection.len() > MAX_ROWS {
        return Err(invalid(
            "ReplayGain requires between 1 and 1024 selected rows",
        ));
    }
    let mut entries = HashSet::new();
    for input in selection {
        if !entries.insert(input.entry) {
            return Err(invalid("duplicate playlist entry in ReplayGain selection"));
        }
        if input.key.uri.is_empty() || input.key.uri.len() > 8192 {
            return Err(invalid("missing or oversized ReplayGain source URI"));
        }
        if mode == ScanMode::Album
            && input
                .album
                .as_ref()
                .is_none_or(|id| id.trim().is_empty() || id.len() > 256)
        {
            return Err(invalid(
                "assign each selected row to an explicit album group",
            ));
        }
        if input
            .key
            .range
            .end
            .is_some_and(|end| end <= input.key.range.start)
        {
            return Err(invalid("ReplayGain source range is empty or reversed"));
        }
    }

    let mut rows = Vec::with_capacity(selection.len());
    let mut frames = 0u64;
    let mut meter_bytes = 0u64;
    for input in selection {
        checkpoint(cancel)?;
        let context = |error: io::Error| {
            io::Error::new(
                error.kind(),
                format!("ReplayGain entry {}: {error}", input.entry.0),
            )
        };
        let mut decoder = open(&input.key).map_err(context)?;
        checkpoint(cancel)?;
        let format = decoder.format();
        check_format(format).map_err(context)?;
        if !(16..=768_000).contains(&format.rate) {
            return Err(context(unsupported(
                "PCM rate is outside this ReplayGain scanner's range",
            )));
        }
        let declared = decoder.total_frames();
        let end = input.key.range.end.or(declared).ok_or_else(|| {
            context(unsupported(
                "unknown source length; select a finite source range",
            ))
        })?;
        let start = input.key.range.start;
        if end <= start || declared.is_some_and(|total| end > total) {
            return Err(context(invalid(
                "ReplayGain source range is outside the decoded frames",
            )));
        }
        let length = end - start;
        if length > MAX_TRACK_SECONDS * u64::from(format.rate) {
            return Err(context(unsupported(
                "ReplayGain range exceeds 24 hours; split the selection",
            )));
        }
        frames = frames
            .checked_add(length)
            .ok_or_else(|| invalid("ReplayGain frame count overflow"))?;
        // The pinned meter retains a 400-ms window, rounded to its 100-ms
        // blocks, as well as two small histograms. Cap the sum before any
        // worker allocates meters. Active PCM/DR/true-peak work is additionally
        // limited by the number of workers.
        meter_bytes +=
            u64::from(format.rate).div_ceil(2) * u64::from(format.channels) * 8 + 64 * 1024;
        if meter_bytes > MAX_METER_BYTES {
            return Err(unsupported(
                "ReplayGain selection exceeds the measurement budget; split the batch",
            ));
        }
        if decoder.position() != start {
            decoder.seek(start).map_err(context)?;
            if decoder.position() != start {
                return Err(context(failure(
                    "decoder did not reach the exact start frame",
                )));
            }
        }
        checkpoint(cancel)?;
        rows.push(PlannedScan {
            input: input.clone(),
            format,
            end,
            declared,
        });
    }

    let plan = ScanPlan { rows, mode, frames };
    if mode == ScanMode::Album {
        check_overlap(&plan)?;
    }
    checkpoint(cancel)?;
    Ok(plan)
}

fn check_overlap(plan: &ScanPlan) -> io::Result<()> {
    // A repeated or overlapping CUE range in one explicit group would
    // count its energy twice. Distinct, adjacent slices are fine.
    let mut sources = BTreeMap::<_, Vec<_>>::new();
    for row in &plan.rows {
        let key = &row.input.key;
        sources
            .entry((row.input.album.as_deref(), key.uri.as_str(), key.stream))
            .or_default()
            .push((key.range.start, row.end));
    }
    for ranges in sources.values_mut() {
        ranges.sort_unstable();
        if ranges.windows(2).any(|w| w[0].1 > w[1].0) {
            return Err(invalid(
                "overlapping ranges of one source in the same ReplayGain album",
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScanProgress {
    /// Rows whose worker has returned, including decode failures.
    pub finished_rows: usize,
    pub total_rows: usize,
    /// Frames actually analyzed, including any processed prefix of a failed row.
    pub frames_done: u64,
    pub total_frames: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScanState {
    Complete,
    Partial,
    Cancelled,
    Failed,
}

#[derive(Debug)]
pub enum ScanOutcome {
    Measured(Measurement),
    Failed(io::Error),
    Cancelled,
}

#[derive(Debug)]
pub struct ScanRow {
    pub planned: PlannedScan,
    pub outcome: ScanOutcome,
}

#[derive(Debug)]
pub struct ScanReport {
    pub state: ScanState,
    /// A partial report may have tracked cancellation or decode failures.
    pub cancelled: bool,
    pub rows: Vec<ScanRow>,
}

/// Scan a prepared selection on at most four decode workers. Report progress
/// from the calling background thread (initial, at most 10 periodic updates
/// per second, and final). The callback must not block; use a bounded/coalesced
/// UI channel. A cancelled report retains finished track measurements but no
/// album gain. No output here is authorized to write tags.
pub fn run_scan(
    plan: &ScanPlan,
    workers: Option<usize>,
    open: impl Fn(&TrackKey) -> io::Result<Box<dyn Decoder>> + Sync,
    cancel: &AtomicBool,
    mut progress: impl FnMut(ScanProgress),
) -> io::Result<ScanReport> {
    let count = workers
        .unwrap_or_else(|| thread::available_parallelism().map_or(1, usize::from))
        .clamp(1, MAX_WORKERS)
        .min(plan.rows.len());
    let next = AtomicUsize::new(0);
    let frames_done = AtomicU64::new(0);
    let mut slots = Vec::<Option<io::Result<Scanned>>>::with_capacity(plan.rows.len());
    slots.resize_with(plan.rows.len(), || None);
    let report = |finished_rows| ScanProgress {
        finished_rows,
        total_rows: plan.rows.len(),
        frames_done: frames_done.load(Ordering::Relaxed),
        total_frames: plan.frames,
    };
    progress(report(0));

    thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel(count);
        let mut handles = Vec::with_capacity(count);
        for _ in 0..count {
            let tx = tx.clone();
            let (next, open, frames_done) = (&next, &open, &frames_done);
            handles.push(thread::Builder::new().spawn_scoped(scope, move || {
                while !cancel.load(Ordering::Acquire) {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(row) = plan.rows.get(i) else { break };
                    let result = scan_one(
                        &row.input.key,
                        Some((row.format, row.declared, row.end)),
                        open,
                        cancel,
                        |n| {
                            frames_done.fetch_add(n, Ordering::Relaxed);
                        },
                    );
                    if tx.send((i, result)).is_err() {
                        break;
                    }
                }
            })?);
        }
        drop(tx);
        let mut finished = 0;
        let mut when = Instant::now() + PROGRESS_INTERVAL;
        loop {
            match rx.recv_timeout(when.saturating_duration_since(Instant::now())) {
                Ok((i, result)) => {
                    slots[i] = Some(result);
                    finished += 1;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            if Instant::now() >= when {
                progress(report(finished));
                when = Instant::now() + PROGRESS_INTERVAL;
            }
        }
        for handle in handles {
            handle
                .join()
                .map_err(|_| io::Error::other("ReplayGain worker panicked"))?;
        }
        progress(report(finished));
        Ok::<_, io::Error>(())
    })?;

    if plan.mode == ScanMode::Album && !cancel.load(Ordering::Acquire) {
        let mut groups = BTreeMap::<_, Vec<_>>::new();
        for (i, row) in plan.rows.iter().enumerate() {
            groups
                .entry(row.input.album.as_deref())
                .or_default()
                .push(i);
        }
        for indices in groups.values() {
            if cancel.load(Ordering::Acquire) {
                break;
            }
            let found = |&i: &usize| slots[i].as_ref().and_then(|r| r.as_ref().ok());
            if indices.iter().any(|i| found(i).is_none()) {
                continue;
            }
            let (gain, metrics) = measure_album(indices.iter().filter_map(found))?;
            for &i in indices {
                if let Some(Ok((_, m))) = &mut slots[i] {
                    m.album = Some(gain);
                    m.album_metrics = Some(metrics);
                }
            }
        }
    }

    let cancelled = cancel.load(Ordering::Acquire);
    let mut measured = 0;
    let rows = plan
        .rows
        .iter()
        .cloned()
        .zip(slots)
        .map(|(planned, result)| {
            let outcome = match result {
                Some(Ok((_, mut value))) => {
                    measured += 1;
                    if cancelled {
                        value.album = None;
                        value.album_metrics = None;
                    }
                    ScanOutcome::Measured(value)
                }
                Some(Err(e)) if !cancelled || e.kind() != ErrorKind::Interrupted => {
                    ScanOutcome::Failed(e)
                }
                _ => ScanOutcome::Cancelled,
            };
            ScanRow { planned, outcome }
        })
        .collect();
    let state = match (measured, cancelled) {
        (0, true) => ScanState::Cancelled,
        (0, false) => ScanState::Failed,
        (n, false) if n == plan.rows.len() => ScanState::Complete,
        _ => ScanState::Partial,
    };
    Ok(ScanReport {
        state,
        cancelled,
        rows,
    })
}
