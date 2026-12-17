//! The process's explicit settings for opening HTTP media.
use ddb_core::config::Preferences;
use ddb_plugin_api::{Media, RadioPreferences, TagMap, Track};
use ddb_vfs::{open_local_or_zip, LocalMediaError, StreamInfo, StreamMetadata, Vfs};
use std::{
    collections::VecDeque,
    io,
    sync::{Arc, Mutex, OnceLock, RwLock},
    time::Duration,
};

enum Network {
    Ready(Vfs),
    Unavailable(String),
}

struct Current(RwLock<Arc<Network>>);

impl Current {
    fn new(network: Network) -> Self {
        Self(RwLock::new(Arc::new(network)))
    }

    fn snapshot(&self) -> Arc<Network> {
        let current = self.0.read().unwrap_or_else(|error| error.into_inner());
        Arc::clone(&current)
    }

    #[cfg(feature = "gtk4")]
    fn replace(&self, next: Network) {
        let next = Arc::new(next);
        let old = {
            let mut current = self.0.write().unwrap_or_else(|error| error.into_inner());
            std::mem::replace(&mut *current, next)
        };
        drop(old);
    }
}

static NETWORK: OnceLock<Current> = OnceLock::new();

fn current() -> &'static Current {
    NETWORK.get_or_init(|| Current::new(Network::Ready(base())))
}

fn base() -> Vfs {
    Vfs::new(Duration::from_secs(3))
}

fn configured(agent: Option<&str>, proxy: bool, endpoint: Option<&str>) -> io::Result<Vfs> {
    if proxy && endpoint.is_none() {
        return Err(io::Error::other(
            "An enabled HTTP proxy requires an endpoint",
        ));
    }
    base()
        .with_user_agent(agent)?
        .with_http_proxy(if proxy { endpoint } else { None })
}

struct Stored<'a> {
    user_agent: Option<&'a str>,
    proxy_enabled: bool,
    proxy_endpoint: Option<&'a str>,
}

impl<'a> Stored<'a> {
    fn read(prefs: &'a Preferences) -> Self {
        let settings = prefs.components.get("network");
        let text = |key| {
            settings
                .and_then(|s| s.get(key))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        };
        Self {
            user_agent: text("user_agent"),
            proxy_enabled: settings
                .and_then(|s| s.get("proxy_enabled"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            proxy_endpoint: text("proxy_endpoint"),
        }
    }
}

#[cfg(feature = "gtk4")]
pub(crate) struct PreparedUpdate {
    next: Option<Network>,
    endpoint_update: Option<String>,
}

#[cfg(feature = "gtk4")]
impl PreparedUpdate {
    /// None preserves the stored endpoint verbatim; Some("") clears it.
    pub(crate) fn proxy_endpoint_update(&self) -> Option<&str> {
        self.endpoint_update.as_deref()
    }

    /// Call only after the owning Preferences transaction has published.
    pub(crate) fn publish(self) -> bool {
        self.publish_to(current)
    }

    fn publish_to<'a>(self, target: impl FnOnce() -> &'a Current) -> bool {
        if let Some(next) = self.next {
            target().replace(next);
            true
        } else {
            false
        }
    }
}

#[cfg(feature = "gtk4")]
pub(crate) fn prepare_update(
    prefs: &Preferences,
    agent: Option<&str>,
    proxy_enabled: bool,
    endpoint: Option<&str>,
) -> io::Result<PreparedUpdate> {
    fn address(value: Option<&str>) -> Option<&str> {
        value.map(str::trim).filter(|s| !s.is_empty())
    }

    let before = Stored::read(prefs);
    let agent = agent.filter(|s| !s.is_empty());
    let endpoint = address(endpoint);
    let address_changed = endpoint != address(before.proxy_endpoint);
    let newly_enabled = proxy_enabled && !before.proxy_enabled;
    // The GTK entry trims for display/submit. This is not authorization to
    // normalize or re-save an old disabled endpoint during unrelated saves.
    let update_endpoint = address_changed || (newly_enabled && endpoint != before.proxy_endpoint);
    if address_changed {
        // Validate edited disabled addresses too: no credentials or invalid
        // raw strings are newly persisted, but do not read or contact a proxy.
        base().with_http_proxy(endpoint)?;
    }
    let next_endpoint = if update_endpoint {
        endpoint
    } else {
        before.proxy_endpoint
    };
    let changed = agent != before.user_agent
        || proxy_enabled != before.proxy_enabled
        || (proxy_enabled && update_endpoint);
    let next = changed
        .then(|| configured(agent, proxy_enabled, next_endpoint).map(Network::Ready))
        .transpose()?;
    Ok(PreparedUpdate {
        next,
        endpoint_update: update_endpoint.then(|| endpoint.unwrap_or_default().to_owned()),
    })
}

impl Network {
    fn from_preferences(prefs: &Preferences) -> Self {
        let saved = Stored::read(prefs);
        match configured(saved.user_agent, saved.proxy_enabled, saved.proxy_endpoint) {
            Ok(vfs) => Self::Ready(vfs),
            Err(error) => Self::Unavailable(error.to_string()),
        }
    }

    fn open(&self, uri: &str) -> io::Result<Box<dyn Media>> {
        match self {
            Self::Ready(vfs) if is_radio_uri(uri) => {
                let (media, info) = vfs.stream(uri)?;
                let mut streams = STREAMS.lock().unwrap_or_else(|e| e.into_inner());
                streams.retain(|(_, info)| info.media_is_open());
                if streams.len() == 8 {
                    streams.pop_front();
                }
                streams.push_back((uri.to_owned(), info));
                Ok(media)
            }
            Self::Ready(vfs) => vfs.open(uri),
            Self::Unavailable(reason) => match open_local_or_zip(uri) {
                Ok(media) => Ok(media),
                Err(LocalMediaError::NotLocal) => Err(io::Error::other(format!(
                    "Network media is disabled: {reason}"
                ))),
                Err(LocalMediaError::Open(error)) => Err(error),
            },
        }
    }
}

pub fn configure(prefs: &Preferences) {
    let _ = NETWORK.set(Current::new(Network::from_preferences(prefs)));
}

pub fn open(uri: &str) -> io::Result<Box<dyn Media>> {
    // Resolve/connect without holding the preference lock. An opened Http
    // media owns its Agent and keeps it for reads and range requests.
    current().snapshot().open(uri)
}

/// Playlist input shares the configured network client, redirect and proxy
/// rules without adding a completed playlist download to live-radio metadata.
pub(crate) fn open_http_playlist(uri: &str) -> io::Result<(Box<dyn Media>, String)> {
    if !is_radio_uri(uri) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "A network playlist needs an HTTP(S) URL."));
    }
    match current().snapshot().as_ref() {
        Network::Ready(vfs) => vfs.open_http_with_origin(uri),
        Network::Unavailable(reason) => Err(io::Error::other(format!("Network media is disabled: {reason}"))),
    }
}

const STATION: &str = "station";
const STATION_DISPLAY: &str = "station_display";
const STATION_OVERRIDE: &str = "radio_station_override";
const STATION_SWAP: &str = "radio_swap_artist_title";
const STREAM_TITLE: &str = "radio_stream_title";

static STREAMS: Mutex<VecDeque<(String, StreamInfo)>> = Mutex::new(VecDeque::new());

pub(crate) fn is_radio_uri(uri: &str) -> bool {
    uri.split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    })
}

fn stream_snapshot(uri: &str) -> Option<StreamMetadata> {
    let streams = STREAMS.lock().unwrap_or_else(|e| e.into_inner());
    streams
        .iter()
        .rev()
        .find(|(key, info)| key == uri && info.media_is_open())
        .map(|(_, info)| info.snapshot())
}

fn first<'a>(tags: &'a TagMap, key: &str) -> Option<&'a str> {
    tags.get(key)?
        .first()
        .map(String::as_str)
        .filter(|v| !v.is_empty())
}

fn field(tags: &mut TagMap, key: &str, value: Option<&str>) {
    if let Some(value) = value {
        tags.insert(key.into(), vec![value.to_owned()]);
    } else {
        tags.remove(key);
    }
}

pub(crate) fn radio_preferences(track: &Track) -> io::Result<RadioPreferences> {
    if !is_radio_uri(&track.key.uri) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Select an HTTP(S) radio stream",
        ));
    }
    Ok(RadioPreferences {
        station_override: first(&track.tags, STATION_OVERRIDE).map(str::to_owned),
        swap_artist_and_title: first(&track.tags, STATION_SWAP) == Some("1"),
    })
}

fn radio_tags(
    track: &Track,
    metadata: Option<&StreamMetadata>,
    preferences: &RadioPreferences,
) -> TagMap {
    let mut tags = track.tags.clone();
    let original = first(&track.tags, STATION)
        .or_else(|| metadata.and_then(|m| m.station.as_deref()))
        .or_else(|| first(&track.tags, "title"))
        .filter(|name| !is_radio_uri(name));
    field(&mut tags, STATION, original);
    let display = preferences
        .station_override
        .as_deref()
        .or(original)
        .or(Some(&track.key.uri));
    field(&mut tags, STATION_DISPLAY, display);
    field(
        &mut tags,
        STATION_OVERRIDE,
        preferences.station_override.as_deref(),
    );
    field(
        &mut tags,
        STATION_SWAP,
        preferences.swap_artist_and_title.then_some("1"),
    );
    let raw = match metadata {
        Some(data) if data.title_received => data.stream_title.as_deref(),
        _ => first(&track.tags, STREAM_TITLE),
    };
    field(&mut tags, STREAM_TITLE, raw);
    let (artist, title) = match raw {
        Some(raw) => {
            let (artist, title) = raw.split_once(" - ").map_or((None, Some(raw)), |(a, t)| {
                let (a, t) = (a.trim(), t.trim());
                if a.is_empty() || t.is_empty() {
                    (None, Some(raw))
                } else {
                    (Some(a), Some(t))
                }
            });
            if preferences.swap_artist_and_title && artist.is_some() {
                (title, artist)
            } else {
                (artist, title)
            }
        }
        None => (None, display),
    };
    field(&mut tags, "artist", artist);
    field(&mut tags, "title", title);
    tags
}

/// Build the new session tags without creating any connection or replacing
/// the original station identity. The caller commits to the exact row.
#[cfg(feature = "gtk4")]
pub(crate) fn radio_save_tags(track: &Track, mut prefs: RadioPreferences) -> io::Result<TagMap> {
    radio_preferences(track)?;
    if let Some(name) = prefs.station_override.take() {
        let name = name.trim();
        if name.chars().count() > 128 || name.chars().any(char::is_control) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Radio name must contain at most 128 printable characters",
            ));
        }
        prefs.station_override = (!name.is_empty()).then(|| name.to_owned());
    }
    let metadata = stream_snapshot(&track.key.uri);
    Ok(radio_tags(track, metadata.as_ref(), &prefs))
}

/// Refresh from the active stream or from a bounded independent metadata
/// probe for a nonplaying row. Does not stop or restart the current decoder.
#[cfg(feature = "gtk4")]
pub(crate) fn radio_refresh_tags(track: &Track) -> io::Result<TagMap> {
    let prefs = radio_preferences(track)?;
    let metadata = match stream_snapshot(&track.key.uri) {
        Some(meta) => meta,
        None => match current().snapshot().as_ref() {
            Network::Ready(vfs) => vfs.refresh_stream_metadata(&track.key.uri)?,
            Network::Unavailable(reason) => {
                return Err(io::Error::other(format!(
                    "Network media is disabled: {reason}"
                )))
            }
        },
    };
    Ok(radio_tags(track, Some(&metadata), &prefs))
}

/// Check the current stream on an existing app control timer (never on
/// the audio callback). No network or filesystem I/O is done here.
pub(crate) fn poll_radio_metadata(player: &ddb_core::Player) {
    use ddb_core::Control;
    let state = player.snapshot();
    let (Some(id), Some(track)) = (state.playhead.entry, state.playing.as_ref()) else {
        return;
    };
    let Some(metadata) = stream_snapshot(&track.key.uri) else {
        return;
    };
    if !metadata.title_received && metadata.station.is_none() {
        return;
    }
    let Ok(prefs) = radio_preferences(track) else {
        return;
    };
    let tags = radio_tags(track, Some(&metadata), &prefs);
    if tags != track.tags && player.snapshot().playhead.epoch == state.playhead.epoch {
        player.refresh_tags_for_entries(&[(id, tags)]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[cfg(target_os = "linux")]
    #[test]
    fn native_wavpack_uses_zip_and_http_readers_and_respects_seekability() -> io::Result<()> {
        use ddb_plugin_api::{AudioMut, Decoder, DecoderFactory, SourceCodec};
        use std::{
            io::{BufRead, BufReader, Write},
            net::TcpListener,
            sync::atomic::{AtomicBool, Ordering},
            thread,
        };
        const ENTRY: &str = "Музыка/Тест.wv";
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("Тест.zip");
        std::fs::write(&path, include_bytes!("../../ddb-vfs/tests/fixtures/virtual-wavpack.zip"))?;
        let uri = ddb_vfs::zip_uri(&path, ENTRY)?;
        let vfs = Vfs::default();
        let expected = |frame: usize| (((frame * 7919 + 1049) % 65521) as i32 - 32760) << 16;
        let check = |decoder: &mut dyn Decoder, frame: u64| -> io::Result<()> {
            decoder.seek(frame)?;
            let mut out = [0; 123];
            let mut written = 0;
            while written < out.len() {
                let n = decoder.read(AudioMut::S32(&mut out[written..]))?;
                assert!(n > 0);
                written += n;
            }
            for (i, sample) in out.into_iter().enumerate() {
                assert_eq!(sample, expected(frame as usize + i));
            }
            Ok(())
        };
        let mut zipped = ddb_decoders::PcmFactory.open(vfs.open(&uri)?, None)?;
        assert_eq!(zipped.source_codec(), Some(SourceCodec::WavPackHybridLossless));
        check(zipped.as_mut(), 6201)?;
        check(zipped.as_mut(), 99)?;
        let mut wv = Vec::new();
        let mut wvc = Vec::new();
        vfs.open(&uri)?.read_to_end(&mut wv)?;
        vfs.open(&ddb_vfs::zip_uri(&path, &format!("{ENTRY}c"))?)?.read_to_end(&mut wvc)?;

        let socket = TcpListener::bind(("127.0.0.1", 0))?;
        socket.set_nonblocking(true)?;
        let base = format!("http://{}", socket.local_addr()?);
        let done = Arc::new(AtomicBool::new(false));
        let done_for_server = done.clone();
        let server = thread::spawn(move || -> io::Result<()> {
            while !done_for_server.load(Ordering::Acquire) {
                let (mut connection, _) = match socket.accept() {
                    Ok(pair) => pair,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                connection.set_read_timeout(Some(Duration::from_secs(1)))?;
                let mut request = BufReader::new(&connection);
                let mut line = String::new();
                if request.read_line(&mut line)? == 0 { continue; }
                let path = line.split_whitespace().nth(1).unwrap_or("/");
                let (body, ranges) = match path {
                    "/track.wv" | "/lossy.wv" => (&wv, true),
                    "/track.wvc" => (&wvc, true),
                    "/live.wv" => (&wv, false),
                    _ => {
                        let _ = connection.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        continue;
                    }
                };
                let mut from = None;
                loop {
                    line.clear();
                    if request.read_line(&mut line)? == 0 || line == "\r\n" { break; }
                    if let Some(bytes) = line.trim().to_ascii_lowercase().strip_prefix("range: bytes=") {
                        from = bytes.strip_suffix('-').and_then(|n| n.parse::<usize>().ok());
                    }
                }
                let response = if let Some(from) = from.filter(|&n| n < body.len()) {
                    format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{}/{}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n", body.len()-1, body.len(), body.len()-from)
                } else {
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n{}Connection: close\r\n\r\n", body.len(), if ranges { "Accept-Ranges: bytes\r\n" } else { "" })
                };
                if connection.write_all(response.as_bytes()).is_ok() {
                    let _ = connection.write_all(&body[from.filter(|&n| n < body.len()).unwrap_or(0)..]);
                }
            }
            Ok(())
        });
        let result = (|| {
            let mut http = ddb_decoders::PcmFactory.open(vfs.open(&format!("{base}/track.wv"))?, None)?;
            assert_eq!(http.source_codec(), Some(SourceCodec::WavPackHybridLossless));
            check(http.as_mut(), 5743)?;
            check(http.as_mut(), 67)?;
            let lossy = ddb_decoders::PcmFactory.open(vfs.open(&format!("{base}/lossy.wv"))?, None)?;
            assert_eq!(lossy.source_codec(), Some(SourceCodec::WavPackHybridLossy));
            let mut live = ddb_decoders::PcmFactory.open(vfs.open(&format!("{base}/live.wv"))?, None)?;
            assert_eq!(live.source_codec(), Some(SourceCodec::WavPackHybridLossy));
            assert!(live.read(AudioMut::S32(&mut [0; 32]))? > 0);
            assert_eq!(live.seek(7000).unwrap_err().kind(), io::ErrorKind::Unsupported);
            Ok::<_, io::Error>(())
        })();
        done.store(true, Ordering::Release);
        server.join().map_err(|_| io::Error::other("loopback server panicked"))??;
        result
    }

    #[test]
    fn radio_rename_does_not_replace_station_and_swap_only_changes_song_fields() {
        let track = ddb_playlist::uri_track("http://example.invalid/music");
        let metadata = StreamMetadata {
            station: Some("Server station".into()),
            stream_title: Some("Artist - Song".into()),
            title_received: true,
            ..StreamMetadata::default()
        };
        let prefs = RadioPreferences {
            station_override: Some("My station".into()),
            swap_artist_and_title: true,
        };
        let tags = radio_tags(&track, Some(&metadata), &prefs);
        assert_eq!(first(&tags, STATION), Some("Server station"));
        assert_eq!(first(&tags, STATION_DISPLAY), Some("My station"));
        assert_eq!(first(&tags, "artist"), Some("Song"));
        assert_eq!(first(&tags, "title"), Some("Artist"));
    }

    #[test]
    fn an_invalid_proxy_never_turns_into_a_direct_network_connection() -> io::Result<()> {
        let mut prefs = Preferences::default();
        prefs.set(Some("network"), "proxy_enabled", true.into());
        let setup = Network::from_preferences(&prefs);
        let result = setup.open("https://example.invalid/audio");
        assert!(matches!(result, Err(error) if error.to_string().contains("requires an endpoint")));
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("local");
        std::fs::write(&path, b"local media")?;
        let mut bytes = Vec::new();
        setup
            .open(path.to_str().unwrap())?
            .read_to_end(&mut bytes)?;
        assert_eq!(bytes, b"local media");
        Ok(())
    }
    #[cfg(feature = "gtk4")]
    #[test]
    fn disabled_legacy_proxy_is_retained_but_an_edited_invalid_address_is_rejected() {
        let mut prefs = Preferences::default();
        let legacy = "  http://example-user:fake-password@127.0.0.1:8123  ";
        prefs.set(Some("network"), "proxy_endpoint", legacy.into());

        let unedited = prepare_update(&prefs, None, false, Some(legacy.trim())).unwrap();
        assert_eq!(unedited.proxy_endpoint_update(), None);
        assert!(!unedited.publish_to(|| panic!("unrelated Save must not publish")));

        let agent_only =
            prepare_update(&prefs, Some("Player/2"), false, Some(legacy.trim())).unwrap();
        assert_eq!(agent_only.proxy_endpoint_update(), None);
        let current = Current::new(Network::from_preferences(&prefs));
        let old = current.snapshot();
        assert!(agent_only.publish_to(|| &current));
        assert!(!Arc::ptr_eq(&old, &current.snapshot()));

        for enabled in [false, true] {
            let bad = prepare_update(
                &prefs,
                None,
                enabled,
                Some("http://user:secret-example@127.0.0.1:8765"),
            );
            let message = bad.err().unwrap().to_string();
            assert!(message.contains("proxy must be"));
            assert!(!message.contains("secret-example"));
        }
        assert!(prepare_update(&prefs, None, true, Some(legacy.trim())).is_err());
        let repair = prepare_update(&prefs, None, false, Some("http://127.0.0.1:8124")).unwrap();
        assert_eq!(
            repair.proxy_endpoint_update(),
            Some("http://127.0.0.1:8124")
        );
        assert!(!repair.publish_to(|| panic!("disabled proxy setting is not live traffic")));
        let cleared = prepare_update(&prefs, None, false, None).unwrap();
        assert_eq!(cleared.proxy_endpoint_update(), Some(""));
    }

    #[cfg(feature = "gtk4")]
    #[test]
    fn changing_a_network_snapshot_preserves_existing_media_and_uses_new_proxy_on_reopen(
    ) -> io::Result<()> {
        use std::{
            io::{BufRead, BufReader, Seek, SeekFrom, Write},
            net::TcpListener,
            thread,
            time::Instant,
        };

        fn serve(listener: TcpListener, responses: &[&[u8]]) -> io::Result<Vec<String>> {
            listener.set_nonblocking(true)?;
            let end = Instant::now() + Duration::from_secs(8);
            let mut seen = Vec::new();
            for reply in responses {
                let mut connection = loop {
                    match listener.accept() {
                        Ok((connection, _)) => break connection,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            if Instant::now() >= end {
                                return Err(io::Error::other(
                                    "expected loopback request not received",
                                ));
                            }
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => return Err(error),
                    }
                };
                connection.set_read_timeout(Some(Duration::from_secs(2)))?;
                connection.set_write_timeout(Some(Duration::from_secs(2)))?;
                let mut reader = BufReader::new(&connection);
                let mut request = String::new();
                loop {
                    let position = request.len();
                    if reader.read_line(&mut request)? == 0 || request.len() > 4096 {
                        return Err(io::Error::other("unexpected loopback request"));
                    }
                    if &request[position..] == "\r\n" {
                        break;
                    }
                }
                drop(reader);
                seen.push(request);
                connection.write_all(reply)?;
            }
            Ok(seen)
        }

        const DIRECT: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nAccept-Ranges: bytes\r\nETag: \"fixture\"\r\nConnection: close\r\n\r\nabcdefgh";
        const RANGE: &[u8] = b"HTTP/1.1 206 Partial Content\r\nContent-Length: 5\r\nContent-Range: bytes 3-7/8\r\nConnection: close\r\n\r\ndefgh";
        const PROXIED: &[u8] =
            b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nPROXYNEW";
        let origin = TcpListener::bind(("127.0.0.1", 0))?;
        let uri = format!("http://{}/media.flac", origin.local_addr()?);
        let proxy = TcpListener::bind(("127.0.0.1", 0))?;
        let endpoint = format!("http://{}", proxy.local_addr()?);
        let direct = thread::spawn(move || serve(origin, &[DIRECT, RANGE]));
        let forwarded = thread::spawn(move || serve(proxy, &[PROXIED]));

        let mut prefs = Preferences::default();
        prefs.set(Some("network"), "user_agent", "Player/1".into());
        let current = Current::new(Network::from_preferences(&prefs));
        let old = current.snapshot();
        let mut existing = old.open(&uri)?;
        let mut first = [0; 2];
        existing.read_exact(&mut first)?;
        assert_eq!(&first, b"ab");

        let update = prepare_update(&prefs, Some("Player/2"), true, Some(&endpoint))?;
        assert!(
            Arc::ptr_eq(&old, &current.snapshot()),
            "prepare is read-only"
        );
        let temp = tempfile::tempdir()?;
        prefs.set(Some("network"), "user_agent", "Player/2".into());
        prefs.set(Some("network"), "proxy_enabled", true.into());
        prefs.set(
            Some("network"),
            "proxy_endpoint",
            update.proxy_endpoint_update().unwrap().into(),
        );
        prefs.save(&temp.path().join("preferences.json"))?;
        assert!(update.publish_to(|| &current));
        assert!(!Arc::ptr_eq(&old, &current.snapshot()));

        let mut remaining = [0; 2];
        existing.read_exact(&mut remaining)?;
        assert_eq!(&remaining, b"cd");
        existing.seek(SeekFrom::Start(3))?;
        let mut tail = Vec::new();
        existing.read_to_end(&mut tail)?;
        assert_eq!(&tail, b"defgh");
        let mut reopened = Vec::new();
        current.snapshot().open(&uri)?.read_to_end(&mut reopened)?;
        assert_eq!(&reopened, b"PROXYNEW");

        let direct = direct
            .join()
            .map_err(|_| io::Error::other("origin panicked"))??;
        let forwarded = forwarded
            .join()
            .map_err(|_| io::Error::other("proxy panicked"))??;
        assert!(direct[0].starts_with("GET /media.flac "));
        assert!(direct[1]
            .to_ascii_lowercase()
            .contains("\r\nrange: bytes=3-\r\n"));
        assert!(direct.iter().all(|req| req
            .to_ascii_lowercase()
            .contains("\r\nuser-agent: player/1\r\n")));
        assert!(forwarded[0].starts_with(&format!("GET {uri} ")));
        assert!(forwarded[0]
            .to_ascii_lowercase()
            .contains("\r\nuser-agent: player/2\r\n"));
        Ok(())
    }
}
