//! The process's explicit settings for opening HTTP media.
use ddb_core::config::Preferences;
use ddb_plugin_api::Media;
use ddb_vfs::Vfs;
use std::{
    io,
    sync::{Arc, OnceLock, RwLock},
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

#[cfg(feature = "gtk4")]
pub(crate) fn validate(agent: Option<&str>, proxy: bool, endpoint: Option<&str>) -> io::Result<()> {
    configured(agent, proxy, endpoint).map(|_| ())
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
            Self::Ready(vfs) => vfs.open(uri),
            Self::Unavailable(reason) => {
                let (scheme, _) = uri.split_once(':').unwrap_or_default();
                if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
                    Err(io::Error::other(format!(
                        "Network media is disabled: {reason}"
                    )))
                } else {
                    base().open(uri)
                }
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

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
