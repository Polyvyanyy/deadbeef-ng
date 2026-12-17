//! Opt-in listens. Playback only wakes an observer; TLS and queue I/O are
//! isolated on a worker. Never log a response body, credential, URL or track.
use crate::services::Settings;
use ddb_core::{config::Preferences, Control, Event, PlaybackStatus, Player};
use ddb_plugin_api::{ScrobbleProvider, Track};
use md5::{Digest, Md5};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, TryRecvError},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const MAX_QUEUE: usize = 4096;
const MAX_JSON: u64 = 12 * 1024 * 1024;
const MAX_RESPONSE: u64 = 64 * 1024;
const PROVIDERS: [ScrobbleProvider; 2] = [ScrobbleProvider::LastFm, ScrobbleProvider::ListenBrainz];

static NONCE: AtomicU64 = AtomicU64::new(0);

fn basename(provider: ScrobbleProvider) -> &'static str {
    match provider {
        ScrobbleProvider::LastFm => "lastfm",
        ScrobbleProvider::ListenBrainz => "listenbrainz",
    }
}

fn state_path(root: &Path, provider: ScrobbleProvider, kind: &str) -> PathBuf {
    root.join(format!("scrobble-{}-{kind}.json", basename(provider)))
}

fn read_private(path: &Path, max: u64) -> io::Result<Option<Value>> {
    let before = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !before.is_file() || before.len() > max || before.mode() & 0o077 != 0 {
        return Err(io::Error::other("Unsafe or oversized scrobble state"));
    }
    let file = File::open(path)?;
    let opened = file.metadata()?;
    if !opened.is_file()
        || opened.len() > max
        || opened.mode() & 0o077 != 0
        || opened.dev() != before.dev()
        || opened.ino() != before.ino()
    {
        return Err(io::Error::other("Scrobble state changed while opening"));
    }
    serde_json::from_reader(file.take(max + 1))
        .map(Some)
        .map_err(|_| io::Error::other("Unreadable scrobble state"))
}

fn write_private(path: &Path, data: &Value) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Missing scrobble state folder"))?;
    fs::create_dir_all(parent)?;
    let suffix = NONCE.fetch_add(1, Ordering::Relaxed);
    let temporary = parent.join(format!(".scrobble-{}-{suffix}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let result = (|| {
        serde_json::to_writer(&mut file, data).map_err(io::Error::other)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        File::open(parent)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

enum Credential {
    LastFm {
        key: String,
        secret: String,
        session: String,
    },
    ListenBrainz(String),
}

impl Credential {
    fn parse(provider: ScrobbleProvider, value: &str) -> io::Result<Self> {
        let format = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                match provider {
                    ScrobbleProvider::LastFm => {
                        "Last.fm requires API key:shared secret:session key"
                    }
                    ScrobbleProvider::ListenBrainz => "Enter a valid ListenBrainz user token",
                },
            )
        };
        let value = value.trim();
        let token = |field: &str| {
            (16..=128).contains(&field.len())
                && field
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        };
        match provider {
            ScrobbleProvider::LastFm => {
                let mut pieces = value.split(':');
                let (Some(key), Some(secret), Some(session), None) =
                    (pieces.next(), pieces.next(), pieces.next(), pieces.next())
                else {
                    return Err(format());
                };
                if ![key, secret, session].into_iter().all(token) {
                    return Err(format());
                }
                Ok(Self::LastFm {
                    key: key.into(),
                    secret: secret.into(),
                    session: session.into(),
                })
            }
            ScrobbleProvider::ListenBrainz if token(value) => Ok(Self::ListenBrainz(value.into())),
            _ => Err(format()),
        }
    }
    // A different token must never submit the previous account's offline
    // listens. This domain-separated opaque value is not sent over the wire.
    fn queue_id(&self) -> String {
        let mut hash = Md5::new();
        hash.update(b"deadbeef-rs/private-scrobble-queue/v1/");
        match self {
            Self::LastFm {
                key,
                secret,
                session,
            } => {
                hash.update(key.as_bytes());
                hash.update(b":");
                hash.update(secret.as_bytes());
                hash.update(b":");
                hash.update(session.as_bytes());
            }
            Self::ListenBrainz(token) => hash.update(token.as_bytes()),
        }
        format!("{:x}", hash.finalize())
    }
}

pub fn set_credential(
    root: &Path,
    provider: ScrobbleProvider,
    credential: Option<String>,
) -> io::Result<()> {
    let path = state_path(root, provider, "credential");
    if let Some(credential) = credential {
        let _ = Credential::parse(provider, &credential)?;
        write_private(&path, &json!(credential.trim()))?;
        // A change clears stale auth errors, without exposing the prior value.
        clear_status(root, provider)?;
        return Ok(());
    }
    match fs::remove_file(&path) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    clear_status(root, provider)
}

fn clear_status(root: &Path, provider: ScrobbleProvider) -> io::Result<()> {
    match fs::remove_file(state_path(root, provider, "status")) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn credential(root: &Path, provider: ScrobbleProvider) -> io::Result<Option<Credential>> {
    read_private(&state_path(root, provider, "credential"), 1024)?
        .map(|value| {
            value
                .as_str()
                .ok_or_else(|| io::Error::other("Invalid credential storage"))
                .and_then(|text| Credential::parse(provider, text))
        })
        .transpose()
}

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub has_credential: bool,
    pub pending: usize,
    pub issue: Option<String>,
}

pub fn status(root: &Path, provider: ScrobbleProvider) -> Status {
    let (credential, mut issue) = match credential(root, provider) {
        Ok(value) => (value, None),
        Err(_) => (
            None,
            Some("Could not read the private credential".to_owned()),
        ),
    };
    let has_credential = credential.is_some();
    let count = match credential
        .as_ref()
        .map(|credential| load_queue(root, provider, &credential.queue_id()))
        .transpose()
    {
        Ok(queue) => queue.map_or(0, |queue| queue.len()),
        Err(_) => {
            issue = Some(Issue::Storage.text().into());
            0
        }
    };
    if issue.is_none() {
        issue = read_private(&state_path(root, provider, "status"), 128)
            .ok()
            .flatten()
            .and_then(|value| {
                value
                    .as_str()
                    .and_then(Issue::parse)
                    .map(|issue| issue.text().to_owned())
            });
    }
    Status {
        has_credential,
        pending: count,
        issue,
    }
}

#[derive(Clone)]
struct Listen {
    artist: String,
    title: String,
    album: String,
    album_artist: String,
    duration: Option<u64>,
    started: u64,
}

impl Listen {
    fn from_track(
        track: &Track,
        started: u64,
        length_frames: Option<u64>,
        rate: u32,
    ) -> Option<Self> {
        let value = |key: &str| {
            track
                .tags
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(key))
                .and_then(|(_, values)| values.first())
                .map(|text| text.trim().chars().take(256).collect())
                .unwrap_or_default()
        };
        let listen = Self {
            artist: value("artist"),
            title: value("title"),
            album: value("album"),
            album_artist: value("album artist"),
            duration: length_frames
                .and_then(|frames| frames.checked_mul(1000)?.checked_div(rate.into())),
            started,
        };
        (!listen.artist.is_empty() && !listen.title.is_empty()).then_some(listen)
    }

    fn encode(&self) -> Value {
        json!({"artist": self.artist, "title": self.title, "album": self.album,
            "album_artist": self.album_artist, "duration": self.duration, "started": self.started})
    }

    fn decode(value: &Value) -> Option<Self> {
        let text = |key| {
            value[key]
                .as_str()
                .filter(|text| text.chars().count() <= 256)
                .map(str::to_owned)
        };
        Some(Self {
            artist: text("artist")?,
            title: text("title")?,
            album: text("album")?,
            album_artist: text("album_artist")?,
            duration: value["duration"].as_u64(),
            started: value["started"].as_u64()?,
        })
    }
}

fn load_queue(
    root: &Path,
    provider: ScrobbleProvider,
    account: &str,
) -> io::Result<VecDeque<Listen>> {
    let Some(value) = read_private(
        &state_path(root, provider, &format!("queue-{account}")),
        MAX_JSON,
    )?
    else {
        return Ok(VecDeque::new());
    };
    value
        .as_array()
        .filter(|array| array.len() <= MAX_QUEUE)
        .and_then(|array| array.iter().map(Listen::decode).collect())
        .ok_or_else(|| io::Error::other("Invalid scrobble queue"))
}

fn save_queue(
    root: &Path,
    provider: ScrobbleProvider,
    account: &str,
    queue: &VecDeque<Listen>,
) -> io::Result<()> {
    write_private(
        &state_path(root, provider, &format!("queue-{account}")),
        &Value::Array(queue.iter().map(Listen::encode).collect()),
    )
}

#[derive(Clone, Copy)]
enum Issue {
    Credential,
    Temporary,
    Rejected,
    Storage,
    QueueFull,
}

impl Issue {
    fn text(self) -> &'static str {
        match self {
            Self::Credential => {
                "The service rejected the credential; check the token or Last.fm session key"
            }
            Self::Temporary => "The service is unavailable; saved listens will retry",
            Self::Rejected => "The service rejected a listen",
            Self::Storage => "Could not read or save the private scrobble queue",
            Self::QueueFull => "The offline scrobble queue is full",
        }
    }
    fn code(self) -> &'static str {
        match self {
            Self::Credential => "credential",
            Self::Temporary => "temporary",
            Self::Rejected => "rejected",
            Self::Storage => "storage",
            Self::QueueFull => "queue-full",
        }
    }
    fn parse(input: &str) -> Option<Self> {
        [
            Self::Credential,
            Self::Temporary,
            Self::Rejected,
            Self::Storage,
            Self::QueueFull,
        ]
        .into_iter()
        .find(|issue| issue.code() == input)
    }
}

fn set_issue(root: &Path, provider: ScrobbleProvider, issue: Option<Issue>) {
    if let Some(issue) = issue {
        let _ = write_private(&state_path(root, provider, "status"), &json!(issue.code()));
    } else {
        let _ = clear_status(root, provider);
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Now,
    Listen,
}

trait SendListen {
    fn submit(&self, credential: &Credential, listen: &Listen, kind: Kind) -> Result<(), Issue>;
}

struct Https(ureq::Agent);

fn lastfm(credential: &Credential, listen: &Listen, kind: Kind) -> BTreeMap<String, String> {
    let Credential::LastFm {
        key,
        secret,
        session,
    } = credential
    else {
        return BTreeMap::new();
    };
    let mut fields: BTreeMap<String, String> = BTreeMap::from([
        (
            "method".into(),
            match kind {
                Kind::Now => "track.updateNowPlaying",
                Kind::Listen => "track.scrobble",
            }
            .into(),
        ),
        ("api_key".into(), key.clone()),
        ("sk".into(), session.clone()),
        ("artist".into(), listen.artist.clone()),
        ("track".into(), listen.title.clone()),
    ]);
    if !listen.album.is_empty() {
        fields.insert("album".into(), listen.album.clone());
    }
    if !listen.album_artist.is_empty() {
        fields.insert("albumArtist".into(), listen.album_artist.clone());
    }
    if let Some(duration) = listen.duration {
        fields.insert("duration".into(), (duration / 1000).to_string());
    }
    if matches!(kind, Kind::Listen) {
        fields.insert("timestamp".into(), listen.started.to_string());
    }
    let mut hash = Md5::new();
    for (key, value) in &fields {
        hash.update(key.as_bytes());
        hash.update(value.as_bytes());
    }
    hash.update(secret.as_bytes());
    fields.insert("api_sig".into(), format!("{:x}", hash.finalize()));
    fields.insert("format".into(), "json".into());
    fields
}

fn listenbrainz(listen: &Listen, kind: Kind) -> Value {
    let mut info = serde_json::Map::new();
    info.insert("media_player".into(), "DeaDBeeF RS".into());
    if !listen.album_artist.is_empty() {
        info.insert(
            "release_artist_name".into(),
            listen.album_artist.clone().into(),
        );
    }
    if let Some(duration) = listen.duration {
        info.insert("duration_ms".into(), duration.into());
    }
    let mut metadata =
        json!({"artist_name":listen.artist,"track_name":listen.title,"additional_info":info});
    if !listen.album.is_empty() {
        metadata["release_name"] = listen.album.clone().into();
    }
    let mut payload = json!({"track_metadata":metadata});
    if matches!(kind, Kind::Listen) {
        payload["listened_at"] = listen.started.into();
    }
    json!({"listen_type":match kind { Kind::Now => "playing_now", Kind::Listen => "single" }, "payload":[payload]})
}

impl SendListen for Https {
    fn submit(&self, credential: &Credential, listen: &Listen, kind: Kind) -> Result<(), Issue> {
        let response = match credential {
            Credential::LastFm { .. } => {
                let form = lastfm(credential, listen, kind);
                let form = form
                    .iter()
                    .map(|(key, value)| (key.as_str(), value.as_str()))
                    .collect::<Vec<_>>();
                self.0
                    .post("https://ws.audioscrobbler.com/2.0/")
                    .send_form(&form)
            }
            Credential::ListenBrainz(token) => {
                let payload = listenbrainz(listen, kind).to_string();
                self.0
                    .post("https://api.listenbrainz.org/1/submit-listens")
                    .set("Authorization", &format!("Token {token}"))
                    .set("Content-Type", "application/json")
                    .send_string(&payload)
            }
        };
        let response = match response {
            Ok(response) if response.status() < 300 => response,
            Err(ureq::Error::Status(401 | 403, _)) => return Err(Issue::Credential),
            Err(ureq::Error::Status(400 | 404 | 422, _)) => return Err(Issue::Rejected),
            _ => return Err(Issue::Temporary),
        };
        let value = serde_json::from_reader::<_, Value>(response.into_reader().take(MAX_RESPONSE))
            .map_err(|_| Issue::Temporary)?;
        if let Credential::LastFm { .. } = credential {
            let ignored = &value["scrobbles"]["@attr"]["ignored"];
            if ignored
                .as_u64()
                .or_else(|| ignored.as_str()?.parse().ok())
                .is_some_and(|count| count > 0)
            {
                return Err(Issue::Rejected);
            }
            return match value["error"].as_u64() {
                Some(4 | 9 | 10 | 13 | 26) => Err(Issue::Credential),
                Some(8 | 11 | 16 | 29) => Err(Issue::Temporary),
                Some(_) => Err(Issue::Rejected),
                None if value
                    .get(match kind {
                        Kind::Now => "nowplaying",
                        Kind::Listen => "scrobbles",
                    })
                    .is_some() =>
                {
                    Ok(())
                }
                None => Err(Issue::Temporary),
            };
        }
        if value["status"] == "ok" {
            Ok(())
        } else {
            Err(Issue::Temporary)
        }
    }
}

struct Work {
    listen: Listen,
    kind: Kind,
    // Whether this provider was explicitly enabled when the listen occurred.
    active: [bool; 2],
}

fn settings(path: &Path) -> Settings {
    Preferences::load(path)
        .and_then(|prefs| Settings::load(&prefs))
        .unwrap_or_default()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

struct Provider {
    id: ScrobbleProvider,
    account: Option<String>,
    queue: VecDeque<Listen>,
    now: Option<Listen>,
    retry: Instant,
    failures: u32,
    ready: bool,
}

impl Provider {
    fn new(id: ScrobbleProvider) -> Self {
        Self {
            id,
            account: None,
            queue: VecDeque::new(),
            now: None,
            retry: Instant::now(),
            failures: 0,
            ready: true,
        }
    }

    fn load_account(&mut self, root: &Path, exact: &Credential) {
        let account = exact.queue_id();
        if self.account.as_ref() == Some(&account) {
            return;
        }
        self.now = None;
        let state = load_queue(root, self.id, &account);
        self.ready = state.is_ok();
        if !self.ready {
            set_issue(root, self.id, Some(Issue::Storage));
        }
        self.queue = state.unwrap_or_default();
        self.account = Some(account);
        self.failures = 0;
        self.retry = Instant::now();
    }

    fn enqueue(&mut self, listen: Listen, root: &Path) {
        let Some(account) = self.account.as_deref() else {
            return;
        };
        if !self.ready || self.queue.len() == MAX_QUEUE {
            set_issue(
                root,
                self.id,
                Some(if self.ready {
                    Issue::QueueFull
                } else {
                    Issue::Storage
                }),
            );
            return;
        }
        self.queue.push_back(listen);
        if save_queue(root, self.id, account, &self.queue).is_err() {
            self.queue.pop_back();
            set_issue(root, self.id, Some(Issue::Storage));
        }
    }

    fn deliver(&mut self, root: &Path, prefs: &Path, client: &impl SendListen) {
        if !settings(prefs).enabled(self.id) {
            self.now = None;
            return;
        }
        if Instant::now() < self.retry {
            return;
        }
        let credential = match credential(root, self.id) {
            Ok(Some(credential)) => credential,
            _ => {
                set_issue(root, self.id, Some(Issue::Credential));
                self.retry = Instant::now() + Duration::from_secs(5);
                self.now = None;
                return;
            }
        };
        self.load_account(root, &credential);
        let Some(account) = self.account.as_deref() else {
            return;
        };
        if !self.ready {
            return;
        }
        let now_playing = self
            .now
            .take()
            .filter(|listen| now().saturating_sub(listen.started) <= 30);
        let result = if let Some(listen) = now_playing.as_ref() {
            client.submit(&credential, listen, Kind::Now)
        } else if let Some(listen) = self.queue.front() {
            client.submit(&credential, listen, Kind::Listen)
        } else {
            return;
        };
        let queued = now_playing.is_none();
        match result {
            Ok(()) | Err(Issue::Rejected) => {
                if queued {
                    self.queue.pop_front();
                    if save_queue(root, self.id, account, &self.queue).is_err() {
                        self.ready = false;
                        set_issue(root, self.id, Some(Issue::Storage));
                        return;
                    }
                }
                set_issue(root, self.id, result.err());
                self.failures = 0;
                self.retry = Instant::now();
            }
            Err(issue) => {
                set_issue(root, self.id, Some(issue));
                self.failures = (self.failures + 1).min(7);
                self.retry = Instant::now()
                    + Duration::from_secs(if matches!(issue, Issue::Credential) {
                        15
                    } else {
                        (5u64 << self.failures).min(600)
                    });
            }
        }
    }
}

pub struct Service {
    observer: JoinHandle<()>,
    worker: JoinHandle<()>,
}

impl Service {
    /// The caller sets its shared shutdown flag before joining. On shutdown,
    /// pending events are persisted, but no new network attempt is made.
    pub fn join(self) {
        let _ = self.observer.join();
        let _ = self.worker.join();
    }
}

pub fn start(
    player: Arc<Player>,
    stop: Arc<AtomicBool>,
    prefs: PathBuf,
    state: PathBuf,
) -> io::Result<Service> {
    let events = player.subscribe(256);
    let (sender, work) = mpsc::sync_channel::<Work>(256);
    let settings_path = prefs.clone();
    let observer_stop = stop.clone();
    let observer = thread::Builder::new()
        .name("desktop-scrobble-events".into())
        .spawn(move || {
            let mut recent: VecDeque<(
                u64,
                ddb_plugin_api::EntryId,
                ddb_plugin_api::TrackKey,
                Listen,
                [bool; 2],
            )> = VecDeque::new();
            while !observer_stop.load(Ordering::Acquire) {
                let snapshot = player.snapshot();
                if let (Some(entry), Some(track)) =
                    (snapshot.playhead.entry, snapshot.playing.as_ref())
                {
                    if snapshot.playhead.status == PlaybackStatus::Playing
                        && !recent.iter().any(|(epoch, id, key, _, _)| {
                            *epoch == snapshot.playhead.epoch && *id == entry && *key == track.key
                        })
                    {
                        if let Some(listen) = Listen::from_track(
                            track,
                            now(),
                            snapshot.playhead.length_frames,
                            snapshot.playhead.rate_hz,
                        ) {
                            let config = settings(&settings_path);
                            let active = PROVIDERS.map(|provider| config.enabled(provider));
                            recent.push_back((
                                snapshot.playhead.epoch,
                                entry,
                                track.key.clone(),
                                listen.clone(),
                                active,
                            ));
                            if recent.len() > 16 {
                                recent.pop_front();
                            }
                            if active.into_iter().any(|enabled| enabled) {
                                let _ = sender.try_send(Work {
                                    listen,
                                    kind: Kind::Now,
                                    active,
                                });
                            }
                        }
                    }
                }
                match events.recv_timeout(Duration::from_millis(500)) {
                    Ok(Event::ListenQualified { epoch, entry, key }) => {
                        if let Some((_, _, _, listen, active)) =
                            recent.iter().find(|(ep, id, observed, _, _)| {
                                *ep == epoch && *id == entry && *observed == key
                            })
                        {
                            if active.into_iter().any(|enabled| *enabled) {
                                let _ = sender.try_send(Work {
                                    listen: listen.clone(),
                                    kind: Kind::Listen,
                                    active: *active,
                                });
                            }
                        }
                    }
                    Ok(Event::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    _ => (),
                }
            }
        })?;
    let worker = thread::Builder::new()
        .name("desktop-scrobble-network".into())
        .spawn(move || {
            let client = Https(
                ureq::AgentBuilder::new()
                    .redirects(0)
                    .timeout(Duration::from_secs(5))
                    .build(),
            );
            let mut providers = PROVIDERS.map(Provider::new);
            let admit = |work: Work, providers: &mut [Provider]| {
                let current = settings(&prefs);
                for (provider, active) in providers.iter_mut().zip(work.active) {
                    if !active || !current.enabled(provider.id) {
                        continue;
                    }
                    let Some(exact) = credential(&state, provider.id).ok().flatten() else {
                        continue;
                    };
                    provider.load_account(&state, &exact);
                    match work.kind {
                        Kind::Listen => provider.enqueue(work.listen.clone(), &state),
                        Kind::Now => provider.now = Some(work.listen.clone()),
                    }
                }
            };
            loop {
                match work.recv_timeout(Duration::from_millis(500)) {
                    Ok(event) => admit(event, &mut providers),
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => (),
                }
                for _ in 0..256 {
                    match work.try_recv() {
                        Ok(event) => admit(event, &mut providers),
                        Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
                    }
                }
                if !stop.load(Ordering::Acquire) {
                    for provider in &mut providers {
                        provider.deliver(&state, &prefs, &client);
                    }
                }
            }
        })?;
    Ok(Service { observer, worker })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct Mock(Cell<usize>);
    impl SendListen for Mock {
        fn submit(&self, _: &Credential, listen: &Listen, _: Kind) -> Result<(), Issue> {
            assert_eq!(listen.album_artist, "Various Artists");
            let call = self.0.get();
            self.0.set(call + 1);
            if call == 0 {
                Err(Issue::Temporary)
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn queue_retries_without_network_and_never_crosses_credentials() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!(
            "ddb-scrobble-{}-{}",
            std::process::id(),
            NONCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root)?;
        let result = (|| {
            let prefs = root.join("preferences.json");
            let mut content = Preferences::default();
            Settings {
                listen_brainz: true,
                ..Default::default()
            }
            .save(&mut content)?;
            content.save(&prefs)?;
            let id = ScrobbleProvider::ListenBrainz;
            let alpha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
            let beta = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
            set_credential(&root, id, Some(alpha.into()))?;
            let mut worker = Provider::new(id);
            worker.load_account(&root, &Credential::parse(id, alpha)?);
            worker.enqueue(
                Listen {
                    artist: "Artist".into(),
                    title: "Track".into(),
                    album: "Album".into(),
                    album_artist: "Various Artists".into(),
                    duration: Some(60_000),
                    started: 172_000_000,
                },
                &root,
            );
            let mock = Mock(Cell::new(0));
            worker.deliver(&root, &prefs, &mock);
            assert_eq!(status(&root, id).pending, 1);
            set_credential(&root, id, Some(beta.into()))?;
            worker.retry = Instant::now();
            worker.deliver(&root, &prefs, &mock);
            assert_eq!(status(&root, id).pending, 0);
            assert_eq!(mock.0.get(), 1);
            set_credential(&root, id, Some(alpha.into()))?;
            worker.deliver(&root, &prefs, &mock);
            assert_eq!(mock.0.get(), 2);
            assert_eq!(status(&root, id).pending, 0);
            Ok(())
        })();
        fs::remove_dir_all(root)?;
        result
    }
}
