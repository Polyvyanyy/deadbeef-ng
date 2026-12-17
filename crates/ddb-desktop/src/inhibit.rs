//! Optional playback inhibition; all calls run on a desktop worker, never GTK or audio.
use async_io::Timer;
use futures_lite::future::{block_on, race};
use std::{future::Future, time::Duration};
use zbus::{
    blocking::Connection, connection::Builder, fdo::DBusProxy, names::BusName, zvariant::OwnedFd,
    Proxy,
};

const LOGIND: &str = "org.freedesktop.login1";
const LOGIND_PATH: &str = "/org/freedesktop/login1";
const LOGIND_MANAGER: &str = "org.freedesktop.login1.Manager";
const SCREEN_SAVER: &str = "org.freedesktop.ScreenSaver";
const SCREEN_SAVER_PATHS: [&str; 2] = ["/org/freedesktop/ScreenSaver", "/ScreenSaver"];
const CALL_TIMEOUT: Duration = Duration::from_millis(500);

/// The session fallback only inhibits the desktop's idle/display behavior.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InhibitionBackend {
    LogindSleep,
    ScreenSaverIdle,
}

enum Lease {
    Logind {
        owner: String,
        _owned_fd: OwnedFd,
    },
    ScreenSaver {
        owner: String,
        path: &'static str,
        cookie: u32,
    },
}

impl Lease {
    fn backend(&self) -> InhibitionBackend {
        match self {
            Self::Logind { .. } => InhibitionBackend::LogindSleep,
            Self::ScreenSaver { .. } => InhibitionBackend::ScreenSaverIdle,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CallFailure {
    Failed,
    TimedOut,
}

fn bounded<T>(operation: impl Future<Output = zbus::Result<T>>) -> Result<T, CallFailure> {
    block_on(race(
        async { operation.await.map_err(|_| CallFailure::Failed) },
        async {
            Timer::after(CALL_TIMEOUT).await;
            Err(CallFailure::TimedOut)
        },
    ))
}

fn owner(connection: &Connection, service: &str) -> Result<String, CallFailure> {
    bounded(async {
        let bus = DBusProxy::new(connection.inner()).await?;
        let name = BusName::try_from(service)?;
        Ok(bus.get_name_owner(name).await?.to_string())
    })
}

fn logind(connection: &Connection) -> Result<Lease, CallFailure> {
    let owner = owner(connection, LOGIND)?;
    let fd = bounded(async {
        let proxy = Proxy::new(
            connection.inner(),
            owner.as_str(),
            LOGIND_PATH,
            LOGIND_MANAGER,
        )
        .await?;
        proxy
            .call(
                "Inhibit",
                &("sleep", crate::DISPLAY_NAME, "Playing audio", "block"),
            )
            .await
    })?;
    Ok(Lease::Logind {
        owner,
        _owned_fd: fd,
    })
}

fn screen_saver(connection: &Connection) -> Result<Lease, CallFailure> {
    let owner = owner(connection, SCREEN_SAVER)?;
    for path in SCREEN_SAVER_PATHS {
        let acquired = bounded(async {
            let proxy = Proxy::new(connection.inner(), owner.as_str(), path, SCREEN_SAVER).await?;
            proxy
                .call("Inhibit", &(crate::DISPLAY_NAME, "Playing audio"))
                .await
        });
        match acquired {
            Ok(cookie) => {
                return Ok(Lease::ScreenSaver {
                    owner,
                    path,
                    cookie,
                })
            }
            Err(CallFailure::Failed) => {}
            Err(CallFailure::TimedOut) => return Err(CallFailure::TimedOut),
        }
    }
    Err(CallFailure::Failed)
}

fn disconnect(slot: &mut Option<Connection>) {
    if let Some(connection) = slot.take() {
        // An acquire may have reached a service before its reply timed out.
        // Close this dedicated client so a lost cookie cannot outlive it.
        let _ = bounded(connection.into_inner().close());
    }
}

/// Owns at most one active lease. Construct and call this on a desktop worker.
pub struct SleepInhibitor {
    use_default_buses: bool,
    system: Option<Connection>,
    session: Option<Connection>,
    lease: Option<Lease>,
}

impl Default for SleepInhibitor {
    fn default() -> Self {
        Self::new()
    }
}

impl SleepInhibitor {
    /// Create an idle inhibitor. No connection is attempted until playing.
    pub fn new() -> Self {
        Self {
            use_default_buses: true,
            system: None,
            session: None,
            lease: None,
        }
    }

    /// Use dedicated injected clients, without ever finding a default bus.
    /// On timeout this can disconnect the injected client and any clones of it.
    pub fn with_connections(system: Option<Connection>, session: Option<Connection>) -> Self {
        Self {
            use_default_buses: false,
            system,
            session,
            lease: None,
        }
    }

    pub fn active_backend(&self) -> Option<InhibitionBackend> {
        self.lease.as_ref().map(Lease::backend)
    }

    /// Release on pause/stop, or acquire/refresh a lease while playing.
    /// Repeated true calls only check the owner of a live lease, not re-inhibit.
    pub fn set_playing(&mut self, playing: bool) -> Option<InhibitionBackend> {
        if !playing {
            self.release();
            return None;
        }
        if let Some(lease) = &self.lease {
            let (connection, service, held) = match lease {
                Lease::Logind { owner, .. } => (self.system.as_ref(), LOGIND, owner),
                Lease::ScreenSaver { owner, .. } => (self.session.as_ref(), SCREEN_SAVER, owner),
            };
            if connection
                .and_then(|connection| owner(connection, service).ok())
                .is_some_and(|current| current == *held)
            {
                return self.active_backend();
            }
            self.release();
        }

        if self.use_default_buses && self.system.is_none() {
            self.system = bounded(async { Builder::system()?.build().await })
                .ok()
                .map(Into::into);
        }
        if let Some(system) = &self.system {
            match logind(system) {
                Ok(lease) => {
                    self.lease = Some(lease);
                    return self.active_backend();
                }
                Err(CallFailure::TimedOut) => disconnect(&mut self.system),
                Err(CallFailure::Failed) => {}
            }
        }
        if self.use_default_buses && self.session.is_none() {
            self.session = bounded(async { Builder::session()?.build().await })
                .ok()
                .map(Into::into);
        }
        if let Some(session) = &self.session {
            match screen_saver(session) {
                Ok(lease) => self.lease = Some(lease),
                Err(CallFailure::TimedOut) => disconnect(&mut self.session),
                Err(CallFailure::Failed) => {}
            }
        }
        self.active_backend()
    }

    /// Idempotent. Dropping a logind FD releases it; a session cookie is sent
    /// only to the owner that issued it, never to a new owner of the same name.
    pub fn release(&mut self) {
        let Some(Lease::ScreenSaver {
            owner,
            path,
            cookie,
        }) = self.lease.take()
        else {
            return;
        };
        if let Some(session) = &self.session {
            let result = bounded(async {
                let proxy = Proxy::new(session.inner(), owner.as_str(), path, SCREEN_SAVER).await?;
                proxy.call::<_, _, ()>("UnInhibit", &(cookie,)).await
            });
            if result.is_err() {
                disconnect(&mut self.session);
            }
        }
    }
}

impl Drop for SleepInhibitor {
    fn drop(&mut self) {
        self.release();
    }
}
