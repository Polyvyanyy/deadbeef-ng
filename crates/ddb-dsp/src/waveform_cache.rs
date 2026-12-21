//! Bounded on-disk LRU of exact local PCM peak envelopes for seek previews.
use crate::{analyze_waveform, WaveformColumn, WaveformOptions, WaveformOverview};
use ddb_plugin_api::{Decoder, Encoding, Format, TrackRange};
use std::{
    collections::hash_map::DefaultHasher,
    fs::{self, File, FileTimes, Metadata, OpenOptions},
    hash::{Hash, Hasher},
    io::{self, BufRead, BufReader, Write},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const MAX_FILES: usize = 128;
const MAX_BYTES: u64 = 32 * 1024 * 1024;
const MAX_ENTRY: u64 = 512 * 1024;
const MAGIC: &str = "ddb-waveform-v1";
static TEMPORARY: AtomicU64 = AtomicU64::new(0);

/// Descriptor identity supplied by the local source opener.
pub struct WaveformCacheSource<'a> {
    pub canonical_path: &'a Path,
    pub metadata: &'a Metadata,
    pub stream: Option<u32>,
}

/// A cache key describes the exact descriptor bytes, stream, PCM format,
/// range and scan budget. Only a caller that can supply a current descriptor
/// and verify the local identity should use the cache.
pub fn analyze_waveform_cached(
    directory: &Path,
    source: WaveformCacheSource<'_>,
    decoder: &mut dyn Decoder,
    range: TrackRange,
    options: WaveformOptions,
    mut cancelled: impl FnMut() -> bool,
) -> io::Result<WaveformOverview> {
    if cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "waveform scan cancelled",
        ));
    }
    let WaveformCacheSource {
        canonical_path: canonical_source,
        metadata,
        stream,
    } = source;
    let format = decoder.format();
    let end = range.end.or_else(|| decoder.total_frames());
    let Some(identity) = identity(canonical_source, metadata) else {
        return analyze_waveform(decoder, range, options, cancelled);
    };
    let key = format!(
        "{identity}|{stream:?}|{format:?}|{}|{end:?}|{}",
        range.start, options.max_columns
    );
    let mut hash = DefaultHasher::new();
    key.hash(&mut hash);
    let path = directory.join(format!("{:016x}.peaks", hash.finish()));
    let current = identical(canonical_source, &identity);
    if current
        && end.is_some_and(|last| last > range.start)
        && format.encoding != Encoding::DsdMsb
        && options.max_columns <= 8192
        && end.is_some_and(|last| {
            (last - range.start).saturating_mul(u64::from(format.channels)) <= options.max_samples
        })
    {
        if let Ok(overview) = read_cache(
            &path,
            &key,
            format,
            range.start,
            end.unwrap_or(range.start),
            options.max_columns,
        ) {
            return Ok(overview);
        }
    }
    let overview = analyze_waveform(decoder, range, options, &mut cancelled)?;
    if !cancelled() && identical(canonical_source, &identity) {
        let _ = write_cache(directory, &path, &key, &overview);
    }
    Ok(overview)
}

fn identity(path: &Path, metadata: &Metadata) -> Option<String> {
    if !path.is_absolute() || !metadata.is_file() {
        return None;
    }
    let modified = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    let path = path
        .to_str()
        .filter(|name| name.len() <= 4096 && !name.chars().any(char::is_control))?;
    #[cfg(unix)]
    let inode = {
        use std::os::unix::fs::MetadataExt;
        format!(
            "{}:{}:{}:{}",
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec()
        )
    };
    #[cfg(not(unix))]
    let inode = "";
    Some(format!(
        "{}:{inode}:{}:{path}",
        metadata.len(),
        modified.as_nanos()
    ))
}

fn identical(path: &Path, expected: &str) -> bool {
    fs::metadata(path)
        .ok()
        .and_then(|metadata| identity(path, &metadata))
        .as_deref()
        == Some(expected)
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "malformed waveform cache")
}

fn read_cache(
    path: &Path,
    key: &str,
    format: Format,
    start: u64,
    end: u64,
    requested_columns: usize,
) -> io::Result<WaveformOverview> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(invalid());
    }
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    if metadata.len() > MAX_ENTRY {
        return Err(invalid());
    }
    let mut reader = BufReader::new(&file).lines();
    if reader.next().transpose()?.as_deref() != Some(MAGIC)
        || reader.next().transpose()?.as_deref() != Some(key)
    {
        return Err(invalid());
    }
    let count = requested_columns.min(usize::try_from(end - start).unwrap_or(usize::MAX));
    if count == 0 || count > 8192 {
        return Err(invalid());
    }
    let mut peaks = Vec::with_capacity(count);
    for line in reader {
        let line = line?;
        let (a, b) = line.split_once(' ').ok_or_else(invalid)?;
        let min = a.parse::<f64>().map_err(|_| invalid())?;
        let max = b.parse::<f64>().map_err(|_| invalid())?;
        if peaks.len() == count || !min.is_finite() || !max.is_finite() || min > max {
            return Err(invalid());
        }
        peaks.push(WaveformColumn { min, max });
    }
    if peaks.len() != count {
        return Err(invalid());
    }
    let now = SystemTime::now();
    let stale = metadata
        .modified()
        .ok()
        .and_then(|mtime| now.duration_since(mtime).ok())
        .is_none_or(|age| age >= Duration::from_secs(3600));
    if stale {
        let _ = file.set_times(FileTimes::new().set_modified(now));
    }
    Ok(WaveformOverview::from_verified_cache(
        format,
        start,
        end - start,
        peaks,
    ))
}

fn write_cache(
    directory: &Path,
    path: &Path,
    key: &str,
    overview: &WaveformOverview,
) -> io::Result<()> {
    fs::create_dir_all(directory)?;
    let temp = directory.join(format!(
        ".peaks-{}-{}.tmp",
        std::process::id(),
        TEMPORARY.fetch_add(1, Ordering::Relaxed)
    ));
    let result: io::Result<()> = (|| {
        use std::io::BufWriter;
        let mut file = BufWriter::new(
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?,
        );
        writeln!(file, "{MAGIC}\n{key}")?;
        for peak in overview.columns() {
            writeln!(file, "{} {}", peak.min, peak.max)?;
        }
        file.flush()?;
        fs::rename(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result?;
    let mut entries: Vec<_> = fs::read_dir(directory)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension()?.to_str()? != "peaks" {
                return None;
            }
            let metadata = fs::symlink_metadata(&path).ok()?;
            metadata.is_file().then(|| {
                (
                    metadata.modified().unwrap_or(UNIX_EPOCH),
                    metadata.len(),
                    path,
                )
            })
        })
        .collect();
    entries.sort_unstable_by_key(|row| row.0);
    let mut remaining = entries.len();
    let mut bytes = entries
        .iter()
        .map(|row| row.1)
        .fold(0_u64, u64::saturating_add);
    for (_, len, path) in entries {
        if remaining <= MAX_FILES && bytes <= MAX_BYTES {
            break;
        }
        if fs::remove_file(path).is_ok() {
            remaining -= 1;
            bytes -= len;
        }
    }
    Ok(())
}
