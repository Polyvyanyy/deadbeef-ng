#![forbid(unsafe_code)]
use ddb_plugin_api::{Media, VfsProvider};
use std::{
    fs::{File, Metadata, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use url::Url;

mod deadline;
mod paths;
pub use paths::{normalize_windows_playlist_path, resolve_portable_directory};

const LOCAL_TIMEOUT: Duration = Duration::from_secs(3);

#[cfg(target_os = "linux")]
mod guarded_file;
#[cfg(target_os = "linux")]
pub use guarded_file::{GuardedLocalDirectory, GuardedLocalFile};

const ARCHIVE_MAX: u64 = 1024 * 1024 * 1024;
const ARCHIVE_ENTRIES: usize = 100_000;
const MAX_USER_AGENT_BYTES: usize = 256;

fn invalid(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.into())
}
fn unsupported(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, reason)
}

pub fn local_path(uri: &str) -> io::Result<PathBuf> {
    match Url::parse(uri) {
        Ok(url) if url.scheme() == "file" => url
            .to_file_path()
            .map_err(|()| invalid("not a local file URI")),
        Ok(_) => Err(unsupported("not a local source")),
        Err(_) => Ok(uri.into()),
    }
}

/// Open local media and obtain metadata from the very same open descriptor.
/// URL schemes other than file are rejected before any network or archive I/O.
pub fn open_local_with_metadata(uri: &str) -> io::Result<(Box<dyn Media>, Metadata)> {
    let path = local_path(uri)?;
    open_local_deadline(path, LOCAL_TIMEOUT)
}

fn path_error(path: &Path, error: io::Error) -> io::Error {
    let label = match error.kind() {
        io::ErrorKind::NotFound => "File not found on disk",
        io::ErrorKind::PermissionDenied => "Permission denied reading media file",
        io::ErrorKind::TimedOut => "Timed out waiting for media file",
        _ => return error,
    };
    io::Error::new(error.kind(), format!("{label}: {}", path.display()))
}

fn open_local_deadline(path: PathBuf, timeout: Duration) -> io::Result<(Box<dyn Media>, Metadata)> {
    let diagnostic = path.clone();
    let (media, metadata) = deadline::file(timeout, move || Local::open_with_metadata(&path))
        .map_err(|error| path_error(&diagnostic, error))?;
    Ok((Box::new(media), metadata))
}

/// Deadline-bounded stat for callers that need metadata without opening media.
pub fn local_metadata(path: &Path) -> io::Result<Metadata> {
    let owned = path.to_owned();
    deadline::file(LOCAL_TIMEOUT, move || std::fs::metadata(owned))
        .map_err(|error| path_error(path, error))
}

/// Deadline-bounded canonicalization of imported local paths.
pub fn canonicalize_local_path(path: &Path) -> io::Result<PathBuf> {
    let owned = path.to_owned();
    deadline::file(LOCAL_TIMEOUT, move || std::fs::canonicalize(owned))
        .map_err(|error| path_error(path, error))
}

#[derive(Debug)]
pub struct LocalDirectoryEntry {
    pub path: PathBuf,
    pub name: std::ffi::OsString,
    pub file_type: std::fs::FileType,
}

/// Read up to `limit` entries with descriptor-side file types. This never
/// follows a directory entry symlink and never runs an unbounded dir scan
/// on the caller. Ordering and presentation are the caller's responsibility.
pub fn read_local_directory(path: &Path, limit: usize) -> io::Result<Vec<LocalDirectoryEntry>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let directory = path.to_path_buf();
    deadline::file(LOCAL_TIMEOUT, move || {
        std::fs::read_dir(directory)?
            .take(limit.min(100_000))
            .map(|entry| {
                let entry = entry?;
                Ok(LocalDirectoryEntry {
                    path: entry.path(),
                    name: entry.file_name(),
                    file_type: entry.file_type()?,
                })
            })
            .collect()
    })
    .map_err(|error| path_error(path, error))
}

fn open_zip_with_deadline(uri: &str, timeout: Duration) -> io::Result<Box<dyn Media>> {
    let (path, name) = zip_parts(uri)?;
    let diagnostic = path.clone();
    deadline::file(timeout, move || open_zip(&path, &name))
        .map_err(|error| path_error(&diagnostic, error))
}

/// Distinguishes an inadmissible source from an error opening a local one.
#[derive(Debug)]
pub enum LocalMediaError {
    NotLocal,
    Open(io::Error),
}

/// Open only a filesystem path, file URI, or member of a local ZIP archive.
/// This entry point has no HTTP-capable VFS instance or fallback.
pub fn open_local_or_zip(uri: &str) -> Result<Box<dyn Media>, LocalMediaError> {
    let result = match Url::parse(uri).as_ref().map(Url::scheme) {
        Ok("zip") => open_zip_with_deadline(uri, LOCAL_TIMEOUT),
        Ok("file") | Err(url::ParseError::RelativeUrlWithoutBase) => {
            open_local_with_metadata(uri).map(|(media, _)| media)
        }
        _ => return Err(LocalMediaError::NotLocal),
    };
    result.map_err(LocalMediaError::Open)
}

fn open_regular(path: &Path) -> io::Result<File> {
    open_regular_with_metadata(path).map(|(file, _)| file)
}

fn open_regular_with_metadata(path: &Path) -> io::Result<(File, Metadata)> {
    if !path.metadata()?.is_file() {
        return Err(unsupported("not a regular media file"));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(unsupported("not a regular media file"));
    }
    Ok((file, metadata))
}

struct Local {
    file: File,
    path: PathBuf,
    len: u64,
}
impl Local {
    fn open_with_metadata(path: &Path) -> io::Result<(Self, Metadata)> {
        let (file, metadata) = open_regular_with_metadata(path)?;
        Ok((
            Self {
                file,
                path: path.to_path_buf(),
                len: metadata.len(),
            },
            metadata,
        ))
    }
}
impl Read for Local {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        self.file.read(dst)
    }
}
impl Seek for Local {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}
fn wv_extension(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("wv"))
}
// Look only for exact sibling names, never a case-insensitive directory
// scan. Prefer the source's extension case and keep accepting the historic
// trailing lowercase "c" spelling when present.
fn open_wvc_sibling<T>(
    path: &Path,
    mut open: impl FnMut(PathBuf) -> io::Result<T>,
) -> io::Result<T> {
    let extensions: &[&str] = match path.extension().and_then(std::ffi::OsStr::to_str) {
        Some("WV") => &["WVC", "WVc", "wvc"],
        Some("Wv") => &["Wvc", "WVC", "wvc"],
        Some("wV") => &["wVc", "WVC", "wvc"],
        Some("wv") => &["wvc", "WVC"],
        _ => return Err(unsupported("WavPack correction requires a .wv source")),
    };
    let mut missing = io::Error::from(io::ErrorKind::NotFound);
    for extension in extensions {
        match open(path.with_extension(extension)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => missing = error,
            result => return result,
        }
    }
    Err(missing)
}

fn optional_correction(opened: io::Result<Box<dyn Media>>) -> io::Result<Option<Box<dyn Media>>> {
    match opened {
        Ok(media) => Ok(Some(media)),
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::Unsupported) => Ok(None),
        Err(e) => Err(e),
    }
}

impl Media for Local {
    fn local_path(&self) -> Option<&Path> {
        Some(&self.path)
    }
    #[cfg(target_os = "linux")]
    fn wavpack_correction(&self) -> io::Result<Option<Box<dyn Media>>> {
        if !wv_extension(&self.path) { return Ok(None); }
        let path = self.path.clone();
        optional_correction(deadline::file(LOCAL_TIMEOUT, move || {
            let path = if path.is_absolute() { path } else { std::env::current_dir()?.join(path) };
            let parent = path.parent().ok_or_else(|| invalid("missing WavPack parent directory"))?;
            let directory = GuardedLocalDirectory::open_absolute(parent)?;
            let name = path.file_name().ok_or_else(|| invalid("missing WavPack filename"))?;
            open_wvc_sibling(Path::new(name), |candidate| {
                let correction = directory.open_regular(candidate.as_os_str())?;
                let len = correction.metadata()?.len();
                Ok(Box::new(Local { file: correction, path: parent.join(candidate), len }) as Box<dyn Media>)
            })
        }))
    }
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

struct Section {
    file: File,
    at: u64,
    start: u64,
    len: u64,
    archive: PathBuf,
    entry: String,
}
impl Read for Section {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        let limit = dst
            .len()
            .min(usize::try_from(self.len - self.at).unwrap_or(usize::MAX));
        let got = self.file.read(&mut dst[..limit])?;
        self.at += got as u64;
        Ok(got)
    }
}
impl Seek for Section {
    fn seek(&mut self, seek: SeekFrom) -> io::Result<u64> {
        let at = position(self.at, Some(self.len), seek)?;
        if at == self.at {
            return Ok(at);
        }
        let byte = self
            .start
            .checked_add(at)
            .ok_or_else(|| invalid("ZIP offset out of range"))?;
        self.file.seek(SeekFrom::Start(byte))?;
        self.at = at;
        Ok(at)
    }
}
impl Media for Section {
    fn wavpack_correction(&self) -> io::Result<Option<Box<dyn Media>>> {
        if !wv_extension(Path::new(&self.entry)) { return Ok(None); }
        let path = self.archive.clone();
        let entry = self.entry.clone();
        optional_correction(deadline::file(LOCAL_TIMEOUT, move || {
            open_wvc_sibling(Path::new(&entry), |candidate| {
                let name = candidate.to_str().ok_or_else(|| invalid("non-UTF-8 ZIP correction name"))?;
                open_zip(&path, name)
            })
        }))
    }
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

fn position(at: u64, len: Option<u64>, seek: SeekFrom) -> io::Result<u64> {
    let candidate = match seek {
        SeekFrom::Start(n) => Some(n),
        SeekFrom::Current(n) => at.checked_add_signed(n),
        SeekFrom::End(n) => len.and_then(|len| len.checked_add_signed(n)),
    };
    candidate
        .filter(|x| len.is_none_or(|last| *x <= last))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek out of bounds"))
}

fn valid_entry(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['\\', '\0', ':'])
        && !name.split('/').any(|segment| segment == "..")
        && Path::new(name)
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn zip_err(e: zip::result::ZipError) -> io::Error {
    if let zip::result::ZipError::Io(e) = e {
        e
    } else if matches!(e, zip::result::ZipError::FileNotFound) {
        io::Error::new(io::ErrorKind::NotFound, e)
    } else {
        invalid(format!("ZIP: {e}"))
    }
}

pub fn zip_uri(archive: &Path, entry: &str) -> io::Result<String> {
    if !valid_entry(entry) {
        return Err(invalid("invalid ZIP entry path"));
    }
    let file = Url::from_file_path(std::path::absolute(archive)?)
        .map_err(|()| invalid("invalid ZIP file path"))?;
    let mut url = Url::parse("zip://local/").map_err(io::Error::other)?;
    url.query_pairs_mut()
        .append_pair("file", file.as_str())
        .append_pair("entry", entry);
    Ok(url.into())
}

pub fn zip_parts(uri: &str) -> io::Result<(PathBuf, String)> {
    let url = Url::parse(uri).map_err(io::Error::other)?;
    if url.scheme() != "zip" || url.host_str() != Some("local") {
        return Err(invalid("invalid ZIP URI"));
    }
    let mut pairs = url.query_pairs();
    let path = pairs
        .find(|(name, _)| name == "file")
        .map(|(_, value)| value)
        .ok_or_else(|| invalid("missing ZIP file"))?;
    let entry = url
        .query_pairs()
        .find(|(name, _)| name == "entry")
        .map(|(_, value)| value.into_owned())
        .ok_or_else(|| invalid("missing ZIP entry"))?;
    if !valid_entry(&entry) {
        return Err(invalid("invalid ZIP entry path"));
    }
    Ok((local_path(&path)?, entry))
}

fn regular_zip_file(entry: &zip::read::ZipFile<'_>) -> bool {
    let file_type = entry.unix_mode().unwrap_or(0) & 0o170000;
    entry.is_file() && matches!(file_type, 0 | 0o100000) && valid_entry(entry.name())
}

pub fn list_zip(path: &Path) -> io::Result<Vec<String>> {
    let diagnostic = path.to_owned();
    let path = path.to_owned();
    deadline::file(LOCAL_TIMEOUT, move || list_zip_raw(&path))
        .map_err(|error| path_error(&diagnostic, error))
}
fn list_zip_raw(path: &Path) -> io::Result<Vec<String>> {
    let mut zip = zip::ZipArchive::new(open_regular(path)?).map_err(zip_err)?;
    if zip.len() > ARCHIVE_ENTRIES {
        return Err(invalid("ZIP entry count exceeds limit"));
    }
    let mut names = Vec::new();
    for index in 0..zip.len() {
        let Ok(entry) = zip.by_index(index) else {
            continue;
        };
        if regular_zip_file(&entry) {
            names.push(entry.name().into());
        }
    }
    names.sort_unstable();
    Ok(names)
}

fn open_zip(path: &Path, name: &str) -> io::Result<Box<dyn Media>> {
    let file = open_regular(path)?;
    let file_len = file.metadata()?.len();
    let mut archive = zip::ZipArchive::new(file).map_err(zip_err)?;
    if archive.len() > ARCHIVE_ENTRIES {
        return Err(invalid("ZIP entry count exceeds limit"));
    }
    let mut entry = archive.by_name(name).map_err(zip_err)?;
    if !regular_zip_file(&entry) {
        return Err(unsupported("ZIP entry is not a regular file"));
    }
    let len = entry.size();
    if entry.compression() == zip::CompressionMethod::Stored {
        let start = entry.data_start();
        if entry.compressed_size() != len || start.checked_add(len).is_none_or(|end| end > file_len)
        {
            return Err(invalid("invalid stored ZIP bounds"));
        }
        drop(entry);
        let mut file = archive.into_inner();
        file.seek(SeekFrom::Start(start))?;
        return Ok(Box::new(Section {
            file,
            at: 0,
            start,
            len,
            archive: path.to_owned(),
            entry: name.to_owned(),
        }));
    }
    if entry.compression() != zip::CompressionMethod::Deflated {
        return Err(unsupported("unsupported ZIP compression"));
    }
    if len > ARCHIVE_MAX
        || len
            > entry
                .compressed_size()
                .saturating_mul(1024)
                .saturating_add(1024 * 1024)
    {
        return Err(invalid("deflated ZIP entry exceeds decompression budget"));
    }
    // An anonymous temporary file gives deterministic seeking without retaining the full entry in RAM.
    let mut file = tempfile::tempfile()?;
    if io::copy(&mut entry.by_ref().take(len + 1), &mut file)? != len {
        return Err(invalid("incorrect ZIP entry length"));
    }
    file.rewind()?;
    Ok(Box::new(Section {
        file,
        at: 0,
        start: 0,
        len,
        archive: path.to_owned(),
        entry: name.to_owned(),
    }))
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StreamMetadata {
    pub station: Option<String>,
    pub url: Option<String>,
    pub stream_title: Option<String>,
    /// Distinguish an explicit empty StreamTitle from a stream that has not
    /// delivered an in-band metadata packet yet.
    pub title_received: bool,
}

#[derive(Clone, Default)]
pub struct StreamInfo(Arc<Mutex<StreamMetadata>>);
impl StreamInfo {
    pub fn media_is_open(&self) -> bool {
        Arc::strong_count(&self.0) > 1
    }

    pub fn snapshot(&self) -> StreamMetadata {
        self.0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }
}

struct Icy {
    input: Box<dyn Read + Send + Sync>,
    interval: usize,
    left: usize,
    info: StreamInfo,
}
impl Read for Icy {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        if dst.is_empty() {
            return Ok(0);
        }
        if self.left == 0 {
            let mut size = [0];
            if self.input.read(&mut size)? == 0 {
                return Ok(0);
            }
            let mut metadata = vec![0; usize::from(size[0]) * 16];
            self.input.read_exact(&mut metadata)?;
            let text = icy_text(&metadata);
            if let Some((_, rest)) = text.split_once("StreamTitle='") {
                if let Some((title, _)) = rest.split_once("';") {
                    let mut info = self
                        .info
                        .0
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner());
                    info.stream_title = clean_stream_text(title);
                    info.title_received = true;
                }
            }
            self.left = self.interval;
        }
        let limit = dst.len().min(self.left);
        let count = self.input.read(&mut dst[..limit])?;
        self.left -= count;
        Ok(count)
    }
}

struct Http {
    client: ureq::Agent,
    url: String,
    input: Box<dyn Read + Send + Sync>,
    info: StreamInfo,
    position: u64,
    length: Option<u64>,
    seekable: bool,
    validator: Option<String>,
    metadata_interval: Option<usize>,
    timeout: Duration,
    reconnect_budget: u8,
}

fn icy_text(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
    if let Ok(text) = std::str::from_utf8(bytes) { return text.into(); }
    const UPPER: [char; 64] = [
        'Ђ','Ѓ','‚','ѓ','„','…','†','‡','€','‰','Љ','‹','Њ','Ќ','Ћ','Џ',
        'ђ','‘','’','“','”','•','–','—','�','™','љ','›','њ','ќ','ћ','џ',
        '\u{a0}','Ў','ў','Ј','¤','Ґ','¦','§','Ё','©','Є','«','¬','\u{ad}','®','Ї',
        '°','±','І','і','ґ','µ','¶','·','ё','№','є','»','ј','Ѕ','ѕ','ї',
    ];
    let decoded: String = bytes.iter().map(|&b| match b {
        0..=127 => char::from(b),
        128..=191 => UPPER[usize::from(b - 128)],
        _ => char::from_u32(0x410 + u32::from(b - 192)).unwrap_or('�'),
    }).collect();
    decoded.into()
}

fn clean_stream_text(value: &str) -> Option<String> {
    let text: String = value
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(512)
        .collect();
    (!text.is_empty()).then_some(text)
}

fn response_err(e: ureq::Error) -> io::Error {
    match e {
        ureq::Error::Status(404, _) => {
            io::Error::new(io::ErrorKind::NotFound, "media URL not found")
        }
        ureq::Error::Status(401 | 403, _) => {
            io::Error::new(io::ErrorKind::PermissionDenied, "media URL denied access")
        }
        ureq::Error::Status(status, _) => {
            io::Error::other(format!("media server returned HTTP {status}"))
        }
        ureq::Error::Transport(_) => io::Error::other("media connection failed"),
    }
}

fn validate_http_target(url: &Url) -> io::Result<()> {
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(unsupported("unsupported stream protocol"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid("credentials in media URL are unsupported"));
    }
    Ok(())
}

fn parse_http_proxy(endpoint: &str) -> io::Result<ureq::Proxy> {
    let bad_proxy = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "proxy must be http://host[:port] using a DNS name or IPv4 address",
        )
    };
    let authority = endpoint.strip_prefix("http://").ok_or_else(bad_proxy)?;
    if authority.is_empty()
        || authority.len() > 260
        || authority.ends_with(':')
        || !authority
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'))
    {
        return Err(bad_proxy());
    }
    let url = Url::parse(endpoint).map_err(|_| bad_proxy())?;
    let host = url.host_str().ok_or_else(bad_proxy)?;
    let name = host.strip_suffix('.').unwrap_or(host);
    if url.port() == Some(0)
        || name.len() > 253
        || name.split('.').any(|label| {
            let bytes = label.as_bytes();
            bytes.len() > 63
                || !bytes.first().is_some_and(u8::is_ascii_alphanumeric)
                || !bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        })
    {
        return Err(bad_proxy());
    }
    ureq::Proxy::new(url.as_str()).map_err(|_| bad_proxy())
}

fn initial_response(
    client: &ureq::Agent,
    mut url: Url,
    proxied: bool,
) -> io::Result<(Url, ureq::Response)> {
    for _ in 0..=5 {
        validate_http_target(&url)?;
        if proxied && url.scheme() != "http" {
            return Err(unsupported("the HTTP proxy cannot open HTTPS media"));
        }
        let response = client
            .get(url.as_str())
            .set("Icy-MetaData", "1")
            .set("Accept-Encoding", "identity")
            .call()
            .map_err(response_err)?;
        if response.status() == 200 {
            return Ok((url, response));
        }
        if !matches!(response.status(), 301 | 302 | 303 | 307 | 308) {
            return Err(invalid(format!(
                "unexpected HTTP status {}",
                response.status()
            )));
        }
        let location = response
            .header("Location")
            .ok_or_else(|| invalid("media redirect without a location"))?;
        let next = url.join(location).map_err(io::Error::other)?;
        if url.scheme() == "https" && next.scheme() != "https" {
            return Err(invalid("media redirect would downgrade HTTPS"));
        }
        url = next;
    }
    Err(invalid("too many media redirects"))
}

impl Http {
    fn connect(url: &str, options: &Vfs) -> io::Result<Self> {
        let parsed = Url::parse(url).map_err(io::Error::other)?;
        let mut builder = ureq::AgentBuilder::new()
            .timeout_connect(options.timeout)
            .timeout_read(options.timeout)
            .try_proxy_from_env(false)
            .redirects(0);
        if let Some(value) = &options.user_agent {
            builder = builder.user_agent(value);
        }
        if let Some(proxy) = &options.http_proxy {
            builder = builder.proxy(proxy.clone());
        }
        let client = builder.build();
        let (url, response) = initial_response(&client, parsed, options.http_proxy.is_some())?;
        Ok(Self::from_response(client, url, response, options.timeout, None))
    }

    fn from_response(client: ureq::Agent, url: Url, response: ureq::Response, timeout: Duration, previous: Option<StreamInfo>) -> Self {
        let length = response
            .header("Content-Length")
            .and_then(|s| s.parse().ok());
        let interval = response
            .header("icy-metaint")
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|x| *x > 0);
        let seekable = interval.is_none()
            && length.is_some()
            && response
                .header("Accept-Ranges")
                .is_some_and(|s| s.eq_ignore_ascii_case("bytes"));
        let validator = response
            .header("ETag")
            .filter(|s| !s.starts_with("W/"))
            .or_else(|| response.header("Last-Modified"))
            .map(str::to_owned);
        let metadata = StreamMetadata {
            station: response.header("icy-name").and_then(clean_stream_text),
            url: response.header("icy-url").and_then(clean_stream_text),
            stream_title: None,
            title_received: false,
        };
        let radio = length.is_none() && (interval.is_some() || metadata.station.is_some());
        let info = if let Some(info) = previous {
            let mut state = info.0.lock().unwrap_or_else(|p| p.into_inner());
            if state.station.is_none() { state.station = metadata.station; }
            state.stream_title = None;
            state.title_received = true;
            drop(state);
            info
        } else { StreamInfo(Arc::new(Mutex::new(metadata))) };
        let input = response.into_reader();
        let (input, length): (Box<dyn Read + Send + Sync>, _) = if let Some(interval) = interval {
            (
                Box::new(Icy {
                    input,
                    interval,
                    left: interval,
                    info: info.clone(),
                }),
                None,
            )
        } else {
            (input, length)
        };
        Self {
            client,
            url: url.into(),
            input,
            info,
            position: 0,
            length,
            seekable,
            validator,
            metadata_interval: interval,
            timeout,
            reconnect_budget: u8::from(radio),
        }
    }

    fn request_exact(client: &ureq::Agent, url: &Url, icy: bool) -> io::Result<ureq::Response> {
        let mut request = client.get(url.as_str()).set("Accept-Encoding", "identity");
        if icy { request = request.set("Icy-MetaData", "1"); }
        let response = request.call().map_err(response_err)?;
        if response.status() != 200 {
            return Err(unsupported("related media or radio reconnect would redirect"));
        }
        Ok(response)
    }

    fn reconnect(&mut self) -> io::Result<()> {
        let url = Url::parse(&self.url).map_err(io::Error::other)?;
        let client = self.client.clone();
        let timeout = self.timeout;
        let info = self.info.clone();
        let mut next = deadline::network(timeout, move || {
            std::thread::sleep(Duration::from_millis(125));
            let response = Self::request_exact(&client, &url, true)?;
            Ok(Self::from_response(client, url, response, timeout, Some(info)))
        })?;
        if next.length.is_some() || next.seekable { return Err(invalid("radio reconnect returned non-live media")); }
        next.reconnect_budget = 0;
        next.position = self.position;
        *self = next;
        Ok(())
    }
}
impl Read for Http {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        if self.length == Some(self.position) {
            return Ok(0);
        }
        let limit = self.length.map_or(dst.len(), |end| {
            dst.len()
                .min(usize::try_from(end - self.position).unwrap_or(usize::MAX))
        });
        if limit == 0 { return Ok(0); }
        let result = self.input.read(&mut dst[..limit]);
        let retry = match &result {
            Ok(n) => *n == 0,
            Err(e) => matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::ConnectionReset | io::ErrorKind::UnexpectedEof),
        };
        let count = if retry && self.reconnect_budget != 0 {
            self.reconnect_budget = 0;
            self.reconnect()?;
            self.input.read(&mut dst[..limit])?
        } else { result? };
        self.position += count as u64;
        Ok(count)
    }
}
impl Seek for Http {
    fn seek(&mut self, seek: SeekFrom) -> io::Result<u64> {
        if !self.seekable {
            return Err(unsupported("stream is not seekable"));
        }
        let offset = position(self.position, self.length, seek)?;
        if offset == self.position || self.length == Some(offset) {
            self.position = offset;
            return Ok(offset);
        }
        let mut request = self
            .client
            .get(&self.url)
            .set("Range", &format!("bytes={offset}-"))
            .set("Accept-Encoding", "identity");
        if let Some(value) = &self.validator {
            request = request.set("If-Range", value);
        }
        let response = request.call().map_err(response_err)?;
        if response
            .header("Content-Encoding")
            .is_some_and(|v| !v.eq_ignore_ascii_case("identity"))
        {
            return Err(invalid("encoded HTTP range response"));
        }
        let expected = response
            .header("Content-Range")
            .and_then(|s| s.strip_prefix("bytes "))
            .and_then(|s| s.split_once('/'));
        let verified = expected.is_some_and(|(range, length)| {
            range.split_once('-').is_some_and(|(first, last)| {
                first.parse::<u64>().ok() == Some(offset)
                    && last.parse::<u64>().ok().and_then(|x| x.checked_add(1)) == self.length
            }) && length.parse().ok() == self.length
        });
        if response.status() != 206 || !verified {
            return Err(invalid("media server did not honor byte range"));
        }
        self.input = response.into_reader();
        self.position = offset;
        Ok(offset)
    }
}
impl Media for Http {
    fn wavpack_correction(&self) -> io::Result<Option<Box<dyn Media>>> {
        if !self.seekable { return Ok(None); }
        let mut url = Url::parse(&self.url).map_err(io::Error::other)?;
        if !wv_extension(Path::new(url.path())) { return Ok(None); }
        let path = format!("{}c", url.path());
        url.set_path(&path);
        url.set_query(None);
        url.set_fragment(None);
        let client = self.client.clone();
        let timeout = self.timeout;
        optional_correction(deadline::network(timeout, move || {
            let response = Self::request_exact(&client, &url, false)?;
            let mut correction = Self::from_response(client, url, response, timeout, None);
            correction.reconnect_budget = 0;
            if !correction.seekable { return Err(unsupported("WavPack correction has no verified HTTP range support")); }
            Ok(Box::new(correction) as Box<dyn Media>)
        }))
    }
    fn is_seekable(&self) -> bool {
        self.seekable
    }
    fn byte_len(&self) -> Option<u64> {
        self.length
    }
}

#[derive(Clone)]
pub struct Vfs {
    timeout: Duration,
    user_agent: Option<String>,
    http_proxy: Option<ureq::Proxy>,
}
impl Default for Vfs {
    fn default() -> Self {
        Self::new(Duration::from_secs(12))
    }
}
impl Vfs {
    pub fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            user_agent: None,
            http_proxy: None,
        }
    }

    /// Set the User-Agent for HTTP and HTTPS sources, including ICY and seeks.
    ///
    /// Use `None` for the default. A custom value must be at most 256 bytes of
    /// printable ASCII with at least one non-space character. Local and ZIP
    /// sources are unaffected.
    pub fn with_user_agent(mut self, user_agent: Option<&str>) -> io::Result<Self> {
        if let Some(value) = user_agent {
            if value.len() > MAX_USER_AGENT_BYTES
                || value.trim().is_empty()
                || value.bytes().any(|b| !(b' '..=b'~').contains(&b))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "User-Agent must contain 1–256 printable ASCII bytes and not be blank",
                ));
            }
        }
        self.user_agent = user_agent.map(str::to_owned);
        Ok(self)
    }

    /// Use an explicitly configured forward proxy for plain HTTP only.
    ///
    /// Accepts `http://host[:port]` with a DNS name or IPv4 address. Credentials,
    /// paths, queries, fragments and other proxy protocols are not supported.
    /// While enabled, HTTPS and HTTPS redirects fail rather than bypassing the
    /// proxy. `None` disables it; environment and system proxy settings are ignored.
    pub fn with_http_proxy(mut self, endpoint: Option<&str>) -> io::Result<Self> {
        self.http_proxy = endpoint.map(parse_http_proxy).transpose()?;
        Ok(self)
    }

    pub fn open(&self, uri: &str) -> io::Result<Box<dyn Media>> {
        <Self as VfsProvider>::open(self, uri)
    }
    /// Open a separate bounded metadata-only sample without interrupting
    /// current playback. Read at most the first ICY interval and its header.
    pub fn refresh_stream_metadata(&self, uri: &str) -> io::Result<StreamMetadata> {
        let options = self.clone();
        let uri = uri.to_owned();
        deadline::network(self.timeout, move || {
            let mut http = Http::connect(&uri, &options)?;
            http.reconnect_budget = 0;
            if let Some(interval) = http.metadata_interval.filter(|n| *n <= 65_536) {
                let mut scratch = [0; 4096];
                let mut left = interval + 1;
                while left > 0 {
                    let limit = left.min(scratch.len());
                    let n = http.read(&mut scratch[..limit])?;
                    if n == 0 {
                        break;
                    }
                    left -= n;
                }
            }
            Ok(http.info.snapshot())
        })
    }

    /// Open an explicitly requested network source and report its validated
    /// effective HTTP(S) URL for resolving relative playlist entries.
    pub fn open_http_with_origin(&self, uri: &str) -> io::Result<(Box<dyn Media>, String)> {
        let http = self.connect_http(uri)?;
        let origin = http.url.clone();
        Ok((Box::new(http), origin))
    }

    /// Apply the same target rules used by HTTP source opens and redirects.
    pub fn validate_http_uri(uri: &str) -> io::Result<()> {
        let url = Url::parse(uri).map_err(io::Error::other)?;
        validate_http_target(&url)
    }

    fn connect_http(&self, uri: &str) -> io::Result<Http> {
        let options = self.clone();
        let uri = uri.to_owned();
        deadline::network(self.timeout, move || Http::connect(&uri, &options))
    }

    pub fn stream(&self, uri: &str) -> io::Result<(Box<dyn Media>, StreamInfo)> {
        let http = self.connect_http(uri)?;
        let info = http.info.clone();
        Ok((Box::new(http), info))
    }
}
impl VfsProvider for Vfs {
    fn supports(&self, uri: &str) -> bool {
        Url::parse(uri).map_or(true, |u| {
            matches!(u.scheme(), "file" | "zip" | "http")
                || (u.scheme() == "https" && self.http_proxy.is_none())
        })
    }
    fn open(&self, uri: &str) -> io::Result<Box<dyn Media>> {
        let url = Url::parse(uri).ok();
        match url.as_ref().map(Url::scheme) {
            Some("zip") => open_zip_with_deadline(uri, self.timeout),
            Some("http" | "https") => self.stream(uri).map(|(media, _)| media),
            Some("file") | None => {
                open_local_deadline(local_path(uri)?, self.timeout).map(|(source, _)| source)
            }
            _ => Err(unsupported("unsupported media scheme")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_metadata_belongs_to_the_open_descriptor() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("source.flac");
        std::fs::write(&path, b"original bytes")?;
        let uri = Url::from_file_path(&path).map_err(|()| invalid("test path not local"))?;
        let (mut media, metadata) = open_local_with_metadata(uri.as_str())?;
        let replacement = dir.path().join("new");
        std::fs::write(&replacement, b"replacement with another size")?;
        std::fs::rename(replacement, &path)?;
        let mut bytes = Vec::new();
        media.read_to_end(&mut bytes)?;
        assert_eq!(bytes, b"original bytes");
        assert_eq!(media.byte_len(), Some(metadata.len()));
        assert_eq!(metadata.len(), bytes.len() as u64);
        assert_ne!(std::fs::metadata(&path)?.len(), metadata.len());
        assert_eq!(
            open_local_with_metadata("https://example.invalid/audio.flac")
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::Unsupported,
        );
        Ok(())
    }
    use std::{
        io::{BufRead, BufReader, Write},
        net::{TcpListener, TcpStream},
        thread,
    };

    fn read_request(socket: &TcpStream) -> Vec<String> {
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        BufReader::new(socket)
            .lines()
            .map(Result::unwrap)
            .take_while(|line| !line.is_empty())
            .collect()
    }

    fn header<'a>(request: &'a [String], name: &str) -> Option<&'a str> {
        request[1..]
            .iter()
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim())
    }

    #[test]
    fn local_only_media_opens_regular_files_and_zip_but_rejects_remote_schemes() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("local.media");
        std::fs::write(&path, b"local media")?;
        let file_uri = Url::from_file_path(&path).map_err(|()| invalid("test path not local"))?;
        for source in [path.to_str().unwrap(), file_uri.as_str()] {
            let mut data = Vec::new();
            open_local_or_zip(source).unwrap().read_to_end(&mut data)?;
            assert_eq!(data, b"local media");
        }

        let archive = tempfile::NamedTempFile::new_in(temp.path())?;
        let mut zip = zip::ZipWriter::new(archive.reopen()?);
        zip.start_file("track.media", zip::write::FileOptions::default())
            .map_err(zip_err)?;
        zip.write_all(b"archived media")?;
        zip.finish().map_err(zip_err)?;
        let mut data = Vec::new();
        open_local_or_zip(&zip_uri(archive.path(), "track.media")?)
            .unwrap()
            .read_to_end(&mut data)?;
        assert_eq!(data, b"archived media");

        for uri in [
            "http://example.invalid/audio.flac",
            "https://example.invalid/audio.flac",
            "ftp://example.invalid/audio.flac",
        ] {
            assert!(matches!(
                open_local_or_zip(uri),
                Err(LocalMediaError::NotLocal)
            ));
        }
        let absent = temp.path().join("absent.media");
        assert!(matches!(
            open_local_or_zip(absent.to_str().unwrap()),
            Err(LocalMediaError::Open(error)) if error.kind() == io::ErrorKind::NotFound
        ));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn uppercase_local_wavpack_prefers_uppercase_correction() -> io::Result<()> {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir()?;
        let main = dir.path().join("TRACK.WV");
        let upper = dir.path().join("TRACK.WVC");
        std::fs::write(&main, b"main")?;
        std::fs::write(&upper, b"upper correction")?;
        std::fs::write(dir.path().join("TRACK.wvc"), b"lower correction")?;
        let source = Vfs::default().open(main.to_str().unwrap())?;
        let mut payload = Vec::new();
        source.wavpack_correction()?.unwrap().read_to_end(&mut payload)?;
        assert_eq!(payload, b"upper correction");
        std::fs::remove_file(&upper)?;
        payload.clear();
        source.wavpack_correction()?.unwrap().read_to_end(&mut payload)?;
        assert_eq!(payload, b"lower correction");

        // Finding an unsafe preferred name is not a reason to follow it or
        // disguise rejection by silently selecting a different sibling.
        symlink(&main, upper)?;
        assert!(source.wavpack_correction().is_err());
        Ok(())
    }

    #[test]
    fn uppercase_zip_wavpack_correction_stays_in_its_directory() -> io::Result<()> {
        let temp = tempfile::NamedTempFile::new()?;
        let mut archive = zip::ZipWriter::new(temp.reopen()?);
        for (entry, payload) in [
            ("album/TRACK.WV", &b"main"[..]),
            ("album/TRACK.WVC", &b"upper correction"[..]),
            ("album/TRACK.wvc", &b"lower correction"[..]),
            ("other/TRACK.WVC", &b"unrelated correction"[..]),
            ("other2/TRACK.WV", &b"no sibling"[..]),
        ] {
            archive.start_file(entry, zip::write::FileOptions::default()).map_err(zip_err)?;
            archive.write_all(payload)?;
        }
        archive.finish().map_err(zip_err)?;
        let vfs = Vfs::default();
        let source = vfs.open(&zip_uri(temp.path(), "album/TRACK.WV")?)?;
        let mut payload = Vec::new();
        source.wavpack_correction()?.unwrap().read_to_end(&mut payload)?;
        assert_eq!(payload, b"upper correction");
        assert!(vfs.open(&zip_uri(temp.path(), "other2/TRACK.WV")?)?.wavpack_correction()?.is_none());
        Ok(())
    }

    #[test]
    fn zip_formats_seek_from_end_and_back() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let mut archive = zip::ZipWriter::new(tmp.reopen().unwrap());
        let data = b"abcdefgh";
        for (name, method) in [
            ("stored", zip::CompressionMethod::Stored),
            ("deflated", zip::CompressionMethod::Deflated),
        ] {
            archive
                .start_file(
                    name,
                    zip::write::FileOptions::default().compression_method(method),
                )
                .unwrap();
            archive.write_all(data).unwrap();
        }
        archive.finish().unwrap();
        assert_eq!(list_zip(tmp.path()).unwrap(), ["deflated", "stored"]);
        for name in ["stored", "deflated"] {
            let mut reader = Vfs::default()
                .with_user_agent(Some("MusicPlayer/1.0"))
                .unwrap()
                .open(&zip_uri(tmp.path(), name).unwrap())
                .unwrap();
            assert_eq!(reader.seek(SeekFrom::End(0)).unwrap(), 8);
            let mut bytes = [0_u8; 3];
            assert_eq!(reader.read(&mut bytes).unwrap(), 0);
            reader.seek(SeekFrom::Current(-3)).unwrap();
            reader.read_exact(&mut bytes).unwrap();
            assert_eq!(&bytes, b"fgh");
            assert!(reader.seek(SeekFrom::Start(9)).is_err());
        }
    }

    #[test]
    fn http_range_request_repositions_byte_reader() {
        const CUSTOM: &str = "MusicPlayer/1.0 (Range Test)";
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap();
        let handle = thread::spawn(move || {
            for (offset, body) in [(None, "abcdefgh"), (Some(4), "efgh")] {
                let (mut socket, _) = server.accept().unwrap();
                let req = read_request(&socket);
                assert_eq!(header(&req, "user-agent"), Some(CUSTOM));
                if let Some(start) = offset {
                    assert_eq!(header(&req, "range"), Some("bytes=4-"));
                    assert_eq!(header(&req, "if-range"), Some("\"media-v1\""));
                    write!(
                        socket,
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-7/8\r\n"
                    )
                    .unwrap();
                } else {
                    write!(socket, "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\n").unwrap();
                }
                write!(
                    socket,
                    "Content-Length: {}\r\nETag: \"media-v1\"\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let mut media = Vfs::new(Duration::from_secs(2))
            .with_user_agent(Some(CUSTOM))
            .unwrap()
            .open(&format!("http://{address}/file"))
            .unwrap();
        let mut sample = [0; 2];
        media.read_exact(&mut sample).unwrap();
        assert_eq!(&sample, b"ab");
        assert_eq!(media.byte_len(), Some(8));
        assert_eq!(media.seek(SeekFrom::Start(4)).unwrap(), 4);
        media.read_exact(&mut sample).unwrap();
        assert_eq!(&sample, b"ef");
        handle.join().unwrap();
    }

    #[test]
    fn http_user_agent_is_validated_without_affecting_local_reads() {
        for invalid in [
            "",
            "  ",
            "Music\tPlayer",
            "A\r",
            "A\n",
            "A\0",
            "\u{7f}",
            "Musik ♫",
        ] {
            assert_eq!(
                Vfs::default()
                    .with_user_agent(Some(invalid))
                    .err()
                    .unwrap()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
        let boundary = "X".repeat(MAX_USER_AGENT_BYTES);
        assert!(Vfs::default().with_user_agent(Some(&boundary)).is_ok());
        let too_long = boundary + "X";
        assert!(Vfs::default().with_user_agent(Some(&too_long)).is_err());

        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"local").unwrap();
        let mut media = Vfs::default()
            .with_user_agent(Some("MusicPlayer/1.0"))
            .unwrap()
            .open(file.path().to_str().unwrap())
            .unwrap();
        let mut data = Vec::new();
        media.read_to_end(&mut data).unwrap();
        assert_eq!(data, b"local");
    }

    #[test]
    fn http_proxy_requires_an_uncredentialed_host_and_optional_port() {
        for invalid in [
            "",
            "http://",
            "http://localhost:",
            "http://localhost:0",
            "http://localhost:65536",
            "http://localhost:abc",
            "http://localhost/",
            "http://localhost/proxy",
            "http://localhost?query",
            "http://localhost#fragment",
            "http://user@localhost",
            "https://localhost:8080",
            "socks5://localhost:1080",
            "http://[::1]:8080",
            "http://localhost\n",
            "http://.example.invalid",
        ] {
            assert_eq!(
                Vfs::default()
                    .with_http_proxy(Some(invalid))
                    .err()
                    .unwrap()
                    .kind(),
                io::ErrorKind::InvalidInput,
                "{invalid:?}"
            );
        }
        for valid in ["http://proxy.example.invalid", "http://127.0.0.1:8080"] {
            assert!(Vfs::default().with_http_proxy(Some(valid)).is_ok());
        }
    }

    #[test]
    fn explicit_http_proxy_forwards_requests_and_rejects_https() {
        const CUSTOM: &str = "MusicPlayer/1.0 (Proxy Test)";
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap();
        let handle = thread::spawn(move || {
            for (target, response) in [
                (
                    "http://example.invalid/sample?part=1",
                    "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\naudio",
                ),
                (
                    "http://example.invalid/upgrade",
                    "HTTP/1.1 302 Found\r\nLocation: https://example.invalid/media\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                ),
            ] {
                let (mut socket, _) = server.accept().unwrap();
                let request = read_request(&socket);
                assert_eq!(request.first().unwrap(), &format!("GET {target} HTTP/1.1"));
                assert_eq!(header(&request, "host"), Some("example.invalid"));
                assert_eq!(header(&request, "user-agent"), Some(CUSTOM));
                assert_eq!(header(&request, "proxy-authorization"), None);
                socket.write_all(response.as_bytes()).unwrap();
            }
        });

        let client = Vfs::new(Duration::from_secs(2))
            .with_user_agent(Some(CUSTOM))
            .unwrap()
            .with_http_proxy(Some(&format!("http://{address}")))
            .unwrap();
        assert!(client.supports("http://example.invalid/sample?part=1"));
        assert!(!client.supports("https://example.invalid/media"));
        assert_eq!(
            client
                .open("https://example.invalid/media")
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::Unsupported
        );
        let mut body = Vec::new();
        client
            .open("http://example.invalid/sample?part=1")
            .unwrap()
            .read_to_end(&mut body)
            .unwrap();
        assert_eq!(body, b"audio");
        assert_eq!(
            client
                .open("http://example.invalid/upgrade")
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::Unsupported
        );
        assert!(client
            .with_http_proxy(None)
            .unwrap()
            .supports("https://example.invalid/media"));
        handle.join().unwrap();
    }

    #[test]
    fn default_and_custom_user_agent_reach_http_and_icy() {
        const CUSTOM: &str = "MusicPlayer/1.0 (Radio Test)";
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap();
        let handle = thread::spawn(move || {
            for (path, expected) in [
                ("/default", "ureq/2.12.1"),
                ("/station", CUSTOM),
                ("/icy", CUSTOM),
            ] {
                let (mut socket, _) = server.accept().unwrap();
                let request = read_request(&socket);
                assert_eq!(request.first().unwrap(), &format!("GET {path} HTTP/1.1"));
                assert_eq!(header(&request, "user-agent"), Some(expected));
                assert_eq!(header(&request, "icy-metadata"), Some("1"));
                match path {
                    "/default" => write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").unwrap(),
                    "/station" => write!(socket, "HTTP/1.1 302 Found\r\nLocation: /icy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap(),
                    _ => {
                        let mut body = b"abc\x01".to_vec();
                        body.extend_from_slice(b"StreamTitle='A';");
                        body.extend_from_slice(b"def");
                        write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nicy-metaint: 3\r\nicy-name: Example Radio\r\nConnection: close\r\n\r\n", body.len()).unwrap();
                        socket.write_all(&body).unwrap();
                    }
                }
            }
        });

        let client = Vfs::new(Duration::from_secs(2));
        let mut media = client.open(&format!("http://{address}/default")).unwrap();
        let mut data = Vec::new();
        media.read_to_end(&mut data).unwrap();
        assert_eq!(data, b"ok");
        let (mut media, info) = client
            .with_user_agent(Some(CUSTOM))
            .unwrap()
            .stream(&format!("http://{address}/station"))
            .unwrap();
        assert!(!media.is_seekable());
        data.clear();
        media.read_to_end(&mut data).unwrap();
        assert_eq!(data, b"abcdef");
        assert_eq!(info.snapshot().station.as_deref(), Some("Example Radio"));
        assert_eq!(info.snapshot().stream_title.as_deref(), Some("A"));
        handle.join().unwrap();
    }

    #[test]
    fn icy_metadata_is_not_audio() {
        let mut raw = b"abc\x02".to_vec();
        let metadata = b"StreamTitle='A - B';";
        raw.extend_from_slice(metadata);
        raw.extend(std::iter::repeat_n(0, 32 - metadata.len()));
        raw.extend_from_slice(b"def\0ghi");
        let info = StreamInfo::default();
        let mut icy = Icy {
            input: Box::new(io::Cursor::new(raw)),
            interval: 3,
            left: 3,
            info: info.clone(),
        };
        let mut audio = Vec::new();
        icy.read_to_end(&mut audio).unwrap();
        assert_eq!(audio, b"abcdefghi");
        assert_eq!(info.snapshot().stream_title.as_deref(), Some("A - B"));
    }
}
