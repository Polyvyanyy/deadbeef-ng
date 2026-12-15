#![forbid(unsafe_code)]
use ddb_plugin_api::{Media, VfsProvider};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use url::Url;

const ARCHIVE_MAX: u64 = 1024 * 1024 * 1024;
const ARCHIVE_ENTRIES: usize = 100_000;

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

fn open_regular(path: &Path) -> io::Result<File> {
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
    if !file.metadata()?.is_file() {
        return Err(unsupported("not a regular media file"));
    }
    Ok(file)
}

struct Local {
    file: File,
    len: u64,
}
impl Local {
    fn open(path: &Path) -> io::Result<Self> {
        let file = open_regular(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(unsupported("not a regular media file"));
        }
        Ok(Self {
            file,
            len: metadata.len(),
        })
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
impl Media for Local {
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

fn open_zip(uri: &str) -> io::Result<Box<dyn Media>> {
    let (path, name) = zip_parts(uri)?;
    let file = open_regular(&path)?;
    let file_len = file.metadata()?.len();
    let mut archive = zip::ZipArchive::new(file).map_err(zip_err)?;
    if archive.len() > ARCHIVE_ENTRIES {
        return Err(invalid("ZIP entry count exceeds limit"));
    }
    let mut entry = archive.by_name(&name).map_err(zip_err)?;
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
    }))
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StreamMetadata {
    pub station: Option<String>,
    pub url: Option<String>,
    pub stream_title: Option<String>,
}

#[derive(Clone, Default)]
pub struct StreamInfo(Arc<Mutex<StreamMetadata>>);
impl StreamInfo {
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
            let text = String::from_utf8_lossy(&metadata);
            if let Some((_, rest)) = text.split_once("StreamTitle='") {
                if let Some((title, _)) = rest.split_once("';") {
                    let mut info = self
                        .info
                        .0
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner());
                    info.stream_title = (!title.is_empty()).then(|| title.to_owned());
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

fn initial_response(client: &ureq::Agent, mut url: Url) -> io::Result<(Url, ureq::Response)> {
    for _ in 0..=5 {
        validate_http_target(&url)?;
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
    fn connect(url: &str, timeout: Duration) -> io::Result<Self> {
        let parsed = Url::parse(url).map_err(io::Error::other)?;
        let client = ureq::AgentBuilder::new()
            .timeout_connect(timeout)
            .timeout_read(timeout)
            .redirects(0)
            .build();
        let (url, response) = initial_response(&client, parsed)?;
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
            station: response.header("icy-name").map(str::to_owned),
            url: response.header("icy-url").map(str::to_owned),
            stream_title: None,
        };
        let info = StreamInfo(Arc::new(Mutex::new(metadata)));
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
        Ok(Self {
            client,
            url: url.into(),
            input,
            info,
            position: 0,
            length,
            seekable,
            validator,
        })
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
        let count = self.input.read(&mut dst[..limit])?;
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
    fn is_seekable(&self) -> bool {
        self.seekable
    }
    fn byte_len(&self) -> Option<u64> {
        self.length
    }
}

pub struct Vfs {
    timeout: Duration,
}
impl Default for Vfs {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(12),
        }
    }
}
impl Vfs {
    pub fn new(timeout: Duration) -> Self {
        Self { timeout }
    }
    pub fn open(&self, uri: &str) -> io::Result<Box<dyn Media>> {
        <Self as VfsProvider>::open(self, uri)
    }
    pub fn stream(&self, uri: &str) -> io::Result<(Box<dyn Media>, StreamInfo)> {
        let http = Http::connect(uri, self.timeout)?;
        let info = http.info.clone();
        Ok((Box::new(http), info))
    }
}
impl VfsProvider for Vfs {
    fn supports(&self, uri: &str) -> bool {
        Url::parse(uri).map_or(true, |u| {
            matches!(u.scheme(), "file" | "zip" | "http" | "https")
        })
    }
    fn open(&self, uri: &str) -> io::Result<Box<dyn Media>> {
        let url = Url::parse(uri).ok();
        match url.as_ref().map(Url::scheme) {
            Some("zip") => open_zip(uri),
            Some("http" | "https") => self.stream(uri).map(|(media, _)| media),
            Some("file") | None => Ok(Box::new(Local::open(&local_path(uri)?)?)),
            _ => Err(unsupported("unsupported media scheme")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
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
        use std::{
            io::{BufRead, BufReader},
            net::TcpListener,
            thread,
        };
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap();
        let handle = thread::spawn(move || {
            for (offset, body) in [(None, "abcdefgh"), (Some(4), "efgh")] {
                let (mut socket, _) = server.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut req = Vec::new();
                let mut reader = BufReader::new(&socket);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    req.push(line.trim().to_ascii_lowercase());
                }
                if let Some(start) = offset {
                    assert!(req
                        .iter()
                        .any(|line| line == &format!("range: bytes={start}-")));
                    assert!(req.iter().any(|line| line == "if-range: \"media-v1\""));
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
