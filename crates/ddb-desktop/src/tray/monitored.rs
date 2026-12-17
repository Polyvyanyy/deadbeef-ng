//! Watch actual session-bus host transitions. A watcher name alone does not
//! mean the desktop can display an icon or restore a hidden player window.
use super::{Control, PlaybackStatus, Service, Settings, StatusItem, TrayScrollAction};
use futures_lite::{future, io::AsyncReadExt, stream, StreamExt};
use ksni::TrayMethods;
use std::{
    io,
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
};
use zbus::{
    fdo::DBusProxy, names::BusName, proxy::CacheProperties, Connection, MatchRule, MessageStream,
};

const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const PATH: &str = "/StatusNotifierWatcher";
const PROPS: &str = "org.freedesktop.DBus.Properties";
type Handle = ksni::Handle<StatusItem>;

struct Desired {
    settings: Settings,
    playback: PlaybackStatus,
    handle: Option<Handle>,
}

struct Inputs {
    control: Arc<dyn Control>,
    raise: Arc<dyn Fn() + Send + Sync>,
    quit: Arc<dyn Fn() + Send + Sync>,
    available: Arc<AtomicBool>,
    desired: Arc<Mutex<Desired>>,
}

pub struct Monitored {
    input: Arc<Inputs>,
    shutdown: UnixStream,
    worker: Option<JoinHandle<()>>,
}

impl Service {
    /// Start even if the session currently has no tray process. Registration,
    /// availability and recovery are driven by D-Bus signals, not polling.
    pub fn start_monitored(
        control: Arc<dyn Control>,
        settings: Settings,
        raise: Arc<dyn Fn() + Send + Sync>,
        quit: Arc<dyn Fn() + Send + Sync>,
        available: Arc<AtomicBool>,
    ) -> io::Result<Monitored> {
        let (shutdown, read) = UnixStream::pair()?;
        let mut read = async_io::Async::new(read)?;
        let playback = control.snapshot().playhead.status;
        available.store(false, Ordering::Release);
        let input = Arc::new(Inputs {
            control,
            raise,
            quit,
            available,
            desired: Arc::new(Mutex::new(Desired {
                settings,
                playback,
                handle: None,
            })),
        });
        let worker_input = input.clone();
        let worker = thread::Builder::new()
            .name("desktop-sni-monitor".into())
            .spawn(move || {
                future::block_on(async {
                    future::race(
                        async {
                            run(&worker_input).await;
                        },
                        async {
                            let _ = read.read(&mut [0u8; 1]).await;
                        },
                    )
                    .await;
                    drop_handle(&worker_input).await;
                });
            })?;
        Ok(Monitored {
            input,
            shutdown,
            worker: Some(worker),
        })
    }
}

impl Monitored {
    /// Does not consult D-Bus; the monitor and ksni's offline callback own the flag.
    pub fn watcher_available(&self) -> bool {
        self.input.available.load(Ordering::Acquire)
    }

    pub fn set_playback(&self, playback: PlaybackStatus) {
        let handle = {
            let mut desired = self
                .input
                .desired
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            desired.playback = playback;
            desired.handle.clone()
        };
        if let Some(handle) = handle {
            future::block_on(handle.update(|tray| tray.playback = playback));
        }
    }

    pub fn set_scroll(&self, scroll: TrayScrollAction) {
        let handle = {
            let mut desired = self
                .input
                .desired
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            desired.settings.scroll = scroll.into();
            desired.handle.clone()
        };
        if let Some(handle) = handle {
            future::block_on(handle.update(|tray| tray.settings.scroll = scroll.into()));
        }
    }
}

impl Drop for Monitored {
    fn drop(&mut self) {
        self.input.available.store(false, Ordering::Release);
        let _ = self.shutdown.shutdown(Shutdown::Both);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

async fn drop_handle(input: &Inputs) {
    input.available.store(false, Ordering::Release);
    let handle = input
        .desired
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .handle
        .take();
    if let Some(handle) = handle {
        future::race(handle.shutdown(), async {
            async_io::Timer::after(std::time::Duration::from_millis(250)).await;
        })
        .await;
    }
}

async fn watcher(connection: &Connection, owner: &str) -> Option<bool> {
    let proxy: zbus::Proxy<'_> = zbus::proxy::Builder::new(connection)
        .destination(owner)
        .ok()?
        .path(PATH)
        .ok()?
        .interface(WATCHER)
        .ok()?
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .ok()?;
    proxy
        .get_property("IsStatusNotifierHostRegistered")
        .await
        .ok()
}

async fn register(input: &Inputs) -> Option<Handle> {
    let (settings, playback) = {
        let desired = input
            .desired
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (desired.settings.clone(), desired.playback)
    };
    let item = StatusItem {
        control: input.control.clone(),
        raise: input.raise.clone(),
        quit: input.quit.clone(),
        settings,
        playback,
        managed: true,
        has_watcher: input.available.clone(),
    };
    // The bus can report a host while its watcher is being replaced. Never
    // mark the icon available until ksni actually registered successfully.
    // ksni 0.3.1's named path waits for RequestName before its zbus
    // executor runs. Register the already assigned unique connection name
    // instead; KDE-compatible watchers also accept that bus name.
    future::race(async { item.spawn_without_dbus_name().await.ok() }, async {
        async_io::Timer::after(std::time::Duration::from_secs(2)).await;
        None
    })
    .await
}

async fn run(input: &Inputs) {
    let Ok(connection) = Connection::session().await else {
        return;
    };
    let Ok(bus) = DBusProxy::new(&connection).await else {
        return;
    };
    let Ok(owner_changes) = bus.receive_name_owner_changed().await else {
        return;
    };
    let owner_changes = owner_changes.filter_map(|event| {
        let args = event.args().ok()?;
        let name = args.name().as_str();
        (name == WATCHER
            || name.starts_with("org.kde.StatusNotifierHost")
            || name.starts_with("org.freedesktop.StatusNotifierHost"))
        .then_some(())
    });
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .path(PATH)
        .expect("constant watcher object path")
        .build();
    let Ok(host_changes) = MessageStream::for_match_rule(rule, &connection, Some(64)).await else {
        return;
    };
    let host_changes = host_changes.filter_map(|message| {
        let signal = message.ok()?;
        let header = signal.header();
        match (header.interface()?.as_str(), header.member()?.as_str()) {
            (WATCHER, "StatusNotifierHostRegistered" | "StatusNotifierHostUnregistered") => {
                Some(())
            }
            (PROPS, "PropertiesChanged") => (signal
                .body()
                .deserialize::<(
                    String,
                    std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
                    Vec<String>,
                )>()
                .ok()?
                .0
                == WATCHER)
                .then_some(()),
            _ => None,
        }
    });
    // Both subscriptions were installed before the first probe: a host
    // arriving concurrently can't be missed between setup and observation.
    let changes = stream::or(owner_changes, host_changes);
    futures_lite::pin!(changes);
    let name = BusName::try_from(WATCHER).expect("constant watcher name");
    let mut active_owner = None;
    loop {
        let owner = bus.get_name_owner(name.clone()).await.ok();
        let has_host = if let Some(owner) = &owner {
            watcher(&connection, owner.as_str()).await == Some(true)
        } else {
            false
        };
        let healthy = input
            .desired
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .handle
            .as_ref()
            .is_some_and(|handle| !handle.is_closed())
            && input.available.load(Ordering::Acquire);
        if !has_host || active_owner != owner || !healthy {
            drop_handle(input).await;
            active_owner = None;
            if has_host {
                if let Some(handle) = register(input).await {
                    // Protect against owner replacement during registration.
                    let verified = bus.get_name_owner(name.clone()).await.ok();
                    if owner == verified && !handle.is_closed() {
                        input
                            .desired
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .handle = Some(handle.clone());
                        // Read the latest desired state when the handle
                        // processes the update, not before it is enqueued.
                        if handle
                            .update(|tray| {
                                let desired = input
                                    .desired
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                tray.playback = desired.playback;
                                tray.settings.scroll = desired.settings.scroll;
                            })
                            .await
                            .is_some()
                            && !handle.is_closed()
                        {
                            input.available.store(true, Ordering::Release);
                            active_owner = owner;
                        }
                    } else {
                        let _ = handle.shutdown().await;
                    }
                }
            }
        }
        if changes.next().await.is_none() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::AtomicUsize,
        time::{Duration, Instant},
    };

    struct Watcher {
        host: Arc<AtomicBool>,
        registrations: Arc<AtomicUsize>,
        probes: Arc<AtomicUsize>,
    }

    #[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
    impl Watcher {
        fn register_status_notifier_item(&self, name: &str) {
            assert!(
                name.starts_with(':'),
                "expected a unique D-Bus connection name"
            );
            self.registrations.fetch_add(1, Ordering::AcqRel);
        }

        #[zbus(property)]
        fn is_status_notifier_host_registered(&self) -> bool {
            let registered = self.host.load(Ordering::Acquire);
            self.probes.fetch_add(1, Ordering::AcqRel);
            registered
        }
    }

    fn wait_until(phase: &str, mut condition: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(4);
        while !condition() {
            assert!(
                Instant::now() < end,
                "SNI availability did not update: {phase}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn discovers_late_sni_host_and_recovers_watcher_on_private_bus() {
        if std::env::var_os("DDB_TEST_DBUS").is_none() {
            return;
        }
        let available = Arc::new(AtomicBool::new(false));
        let tray = Service::start_monitored(
            Arc::new(ddb_core::Player::new()),
            Settings::default(),
            Arc::new(|| {}),
            Arc::new(|| {}),
            available.clone(),
        )
        .unwrap();
        assert!(!tray.watcher_available());

        let host = Arc::new(AtomicBool::new(false));
        let registrations = Arc::new(AtomicUsize::new(0));
        let probes = Arc::new(AtomicUsize::new(0));
        let watcher = || {
            zbus::blocking::connection::Builder::session()
                .unwrap()
                .serve_at(
                    PATH,
                    Watcher {
                        host: host.clone(),
                        registrations: registrations.clone(),
                        probes: probes.clone(),
                    },
                )
                .unwrap()
                .name(WATCHER)
                .unwrap()
                .build()
                .unwrap()
        };
        let first = watcher();
        // Verify the watcher was actually probed without a host before
        // registering one, so this can't pass as ordinary startup.
        wait_until("hostless watcher probed", || {
            probes.load(Ordering::Acquire) > 0
        });
        assert!(!available.load(Ordering::Acquire));
        assert_eq!(registrations.load(Ordering::Acquire), 0);
        let host_changed = |registered| {
            host.store(registered, Ordering::Release);
            let member = if registered {
                "StatusNotifierHostRegistered"
            } else {
                "StatusNotifierHostUnregistered"
            };
            first
                .emit_signal(None::<&str>, PATH, WATCHER, member, &())
                .unwrap();
        };
        host_changed(true);
        wait_until("late host registration", || {
            tray.watcher_available() && registrations.load(Ordering::Acquire) > 0
        });

        let registrations_before = registrations.load(Ordering::Acquire);
        host_changed(false);
        wait_until("host unregistered", || !tray.watcher_available());
        host_changed(true);
        wait_until("host returned under same watcher", || {
            tray.watcher_available() && registrations.load(Ordering::Acquire) > registrations_before
        });

        let registrations_before = registrations.load(Ordering::Acquire);
        assert!(first.release_name(WATCHER).unwrap());
        wait_until("watcher name released", || !tray.watcher_available());
        let _second = watcher();
        wait_until("replacement watcher registration", || {
            tray.watcher_available() && registrations.load(Ordering::Acquire) > registrations_before
        });
    }
}
