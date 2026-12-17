#![cfg(feature = "sleep-inhibition")]

use std::{
    io::{BufRead, BufReader, Read},
    os::unix::net::UnixStream,
    process::{Child, Command, Stdio},
    sync::{mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use ddb_desktop::inhibit::{InhibitionBackend, SleepInhibitor};
use zbus::{blocking::connection::Builder, blocking::Connection, zvariant::OwnedFd};

const LOGIN_NAME: &str = "org.freedesktop.login1";
const LOGIN_PATH: &str = "/org/freedesktop/login1";
const SAVER_NAME: &str = "org.freedesktop.ScreenSaver";
const SHORT_SAVER_PATH: &str = "/ScreenSaver";

struct PrivateBus {
    daemon: Child,
    address: String,
}

impl PrivateBus {
    fn start() -> Self {
        let daemon = Command::new("dbus-daemon")
            .args([
                "--session",
                "--nofork",
                "--print-address=1",
                "--address=unix:tmpdir=/tmp",
            ])
            .stdout(Stdio::piped())
            .spawn()
            .expect("dbus-daemon is required for private inhibition tests");
        let mut bus = Self {
            daemon,
            address: String::new(),
        };
        let output = bus.daemon.stdout.take().unwrap();
        let (send, recv) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let mut address = String::new();
            BufReader::new(output).read_line(&mut address).unwrap();
            let _ = send.send(address.trim().to_owned());
        });
        bus.address = recv.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(bus.address.starts_with("unix:"));
        bus
    }

    fn builder(&self) -> Builder<'_> {
        Builder::address(self.address.as_str()).unwrap()
    }

    fn client(&self) -> Connection {
        self.builder().build().unwrap()
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

struct FakeLogind(Arc<Mutex<Vec<UnixStream>>>);

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl FakeLogind {
    fn inhibit(&self, what: &str, who: &str, why: &str, mode: &str) -> OwnedFd {
        assert_eq!(
            (what, who, why, mode),
            ("sleep", "DeaDBeeF RS", "Playing audio", "block")
        );
        let (fd, peer) = UnixStream::pair().unwrap();
        self.0.lock().unwrap().push(peer);
        let fd: std::os::fd::OwnedFd = fd.into();
        fd.into()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Call {
    Inhibit,
    UnInhibit(u32),
}

struct FakeScreenSaver {
    cookie: u32,
    calls: Arc<Mutex<Vec<Call>>>,
}

#[zbus::interface(name = "org.freedesktop.ScreenSaver")]
impl FakeScreenSaver {
    fn inhibit(&self, app: &str, reason: &str) -> u32 {
        assert_eq!((app, reason), ("DeaDBeeF RS", "Playing audio"));
        self.calls.lock().unwrap().push(Call::Inhibit);
        self.cookie
    }

    #[zbus(name = "UnInhibit")]
    fn un_inhibit(&self, cookie: u32) {
        self.calls.lock().unwrap().push(Call::UnInhibit(cookie));
        assert_eq!(cookie, self.cookie);
    }
}

fn saver(bus: &PrivateBus, cookie: u32) -> (Connection, Arc<Mutex<Vec<Call>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let connection = bus
        .builder()
        .serve_at(
            SHORT_SAVER_PATH,
            FakeScreenSaver {
                cookie,
                calls: Arc::clone(&calls),
            },
        )
        .unwrap()
        .name(SAVER_NAME)
        .unwrap()
        .build()
        .unwrap();
    (connection, calls)
}

#[test]
fn private_logind_fd_released_on_pause_loss_and_drop() {
    let system = PrivateBus::start();
    let session = PrivateBus::start();
    let peers = Arc::new(Mutex::new(Vec::new()));
    let logind = system
        .builder()
        .serve_at(LOGIN_PATH, FakeLogind(Arc::clone(&peers)))
        .unwrap()
        .name(LOGIN_NAME)
        .unwrap()
        .build()
        .unwrap();
    let (_saver, saver_calls) = saver(&session, 55);
    let mut player =
        SleepInhibitor::with_connections(Some(system.client()), Some(session.client()));
    assert_eq!(player.set_playing(false), None);
    assert!(peers.lock().unwrap().is_empty());
    assert!(saver_calls.lock().unwrap().is_empty());

    assert_eq!(
        player.set_playing(true),
        Some(InhibitionBackend::LogindSleep)
    );
    assert_eq!(
        player.set_playing(true),
        Some(InhibitionBackend::LogindSleep)
    );
    let mut first_peer = peers.lock().unwrap().pop().unwrap();
    assert!(peers.lock().unwrap().is_empty());
    first_peer.set_nonblocking(true).unwrap();
    assert_eq!(
        first_peer.read(&mut [0]).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(player.set_playing(false), None);
    first_peer.set_nonblocking(false).unwrap();
    first_peer
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    assert_eq!(first_peer.read(&mut [0]).unwrap(), 0);
    player.release();
    assert!(saver_calls.lock().unwrap().is_empty());

    assert_eq!(
        player.set_playing(true),
        Some(InhibitionBackend::LogindSleep)
    );
    let mut second_peer = peers.lock().unwrap().pop().unwrap();
    let _ = logind.release_name(LOGIN_NAME).unwrap();
    assert_eq!(
        player.set_playing(true),
        Some(InhibitionBackend::ScreenSaverIdle)
    );
    second_peer
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    assert_eq!(second_peer.read(&mut [0]).unwrap(), 0);
    drop(player);
    assert_eq!(
        *saver_calls.lock().unwrap(),
        [Call::Inhibit, Call::UnInhibit(55)]
    );
}

#[test]
fn private_screensaver_replacement_does_not_receive_the_previous_cookie() {
    let system = PrivateBus::start();
    let session = PrivateBus::start();
    let (first, first_calls) = saver(&session, 21);
    let mut player =
        SleepInhibitor::with_connections(Some(system.client()), Some(session.client()));
    assert_eq!(player.set_playing(false), None);
    player.release();
    assert!(first_calls.lock().unwrap().is_empty());

    assert_eq!(
        player.set_playing(true),
        Some(InhibitionBackend::ScreenSaverIdle)
    );
    assert_eq!(
        player.set_playing(true),
        Some(InhibitionBackend::ScreenSaverIdle)
    );
    assert_eq!(*first_calls.lock().unwrap(), [Call::Inhibit]);
    assert!(first.release_name(SAVER_NAME).unwrap());
    let (second, second_calls) = saver(&session, 22);
    assert_eq!(
        player.set_playing(true),
        Some(InhibitionBackend::ScreenSaverIdle)
    );
    assert_eq!(
        *first_calls.lock().unwrap(),
        [Call::Inhibit, Call::UnInhibit(21)]
    );
    assert_eq!(*second_calls.lock().unwrap(), [Call::Inhibit]);

    assert!(second.release_name(SAVER_NAME).unwrap());
    assert_eq!(player.set_playing(true), None);
    assert_eq!(
        *second_calls.lock().unwrap(),
        [Call::Inhibit, Call::UnInhibit(22)]
    );
    drop(player);
    assert_eq!(
        *second_calls.lock().unwrap(),
        [Call::Inhibit, Call::UnInhibit(22)]
    );
}

struct SlowScreenSaver(mpsc::SyncSender<()>);

#[zbus::interface(name = "org.freedesktop.ScreenSaver")]
impl SlowScreenSaver {
    async fn inhibit(&self, _app: &str, _reason: &str) -> u32 {
        self.0.try_send(()).unwrap();
        async_io::Timer::after(Duration::from_secs(3)).await;
        901
    }
}

#[test]
fn unresponsive_private_screensaver_is_bounded_and_disconnects_client() {
    let session = PrivateBus::start();
    let (called, calls) = mpsc::sync_channel(1);
    let _service = session
        .builder()
        .serve_at("/org/freedesktop/ScreenSaver", SlowScreenSaver(called))
        .unwrap()
        .name(SAVER_NAME)
        .unwrap()
        .build()
        .unwrap();
    let client = session.client();
    let unique = client.unique_name().unwrap().to_owned();
    let mut player = SleepInhibitor::with_connections(None, Some(client));
    let start = Instant::now();
    assert_eq!(player.set_playing(true), None);
    assert!(start.elapsed() < Duration::from_secs(2));
    calls.recv_timeout(Duration::from_secs(1)).unwrap();
    let probe = session.client();
    let dbus = zbus::blocking::fdo::DBusProxy::new(&probe).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while dbus
        .name_has_owner(zbus::names::BusName::from(&unique))
        .unwrap()
    {
        assert!(
            Instant::now() < deadline,
            "timed-out cookie client stayed connected"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(player.set_playing(false), None);
}
