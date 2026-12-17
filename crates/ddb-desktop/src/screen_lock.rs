//! Observe only the current logind session and the authorized session-bus
//! screen saver signal senders. No lock status is guessed from display state.
use futures_lite::{
    future,
    stream::{self, Stream, StreamExt},
};
use std::{
    collections::HashSet,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use zbus::{zvariant::OwnedObjectPath, Connection, MatchRule, MessageStream};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Source {
    Freedesktop,
    Gnome,
    Logind,
}

async fn screen_saver(
    connection: &Connection,
    service: &'static str,
    source: Source,
) -> Option<impl Stream<Item = (Source, bool)>> {
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(service)
        .ok()?
        .interface(service)
        .ok()?
        .member("ActiveChanged")
        .ok()?
        .build();
    let signals = MessageStream::for_match_rule(rule, connection, Some(16))
        .await
        .ok()?;
    Some(signals.filter_map(move |signal| {
        signal
            .ok()?
            .body()
            .deserialize::<bool>()
            .ok()
            .map(|active| (source, active))
    }))
}

async fn login(connection: &Connection) -> Option<impl Stream<Item = (Source, bool)>> {
    let service = "org.freedesktop.login1";
    let manager = zbus::Proxy::new(
        connection,
        service,
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await
    .ok()?;
    let session: OwnedObjectPath = manager
        .call("GetSessionByPID", &(std::process::id(),))
        .await
        .ok()?;
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(service)
        .ok()?
        .interface("org.freedesktop.login1.Session")
        .ok()?
        .path(session)
        .ok()?
        .build();
    let signals = MessageStream::for_match_rule(rule, connection, Some(16))
        .await
        .ok()?;
    Some(signals.filter_map(|signal| {
        let signal = signal.ok()?;
        match signal.header().member()?.as_str() {
            "Lock" => Some((Source::Logind, true)),
            "Unlock" => Some((Source::Logind, false)),
            _ => None,
        }
    }))
}

pub fn run(stop: &AtomicBool, mut callback: impl FnMut(bool)) {
    future::block_on(async {
        let session = Connection::session().await.ok();
        let system = Connection::system().await.ok();
        let (desktop, gnome) = if let Some(connection) = &session {
            (
                screen_saver(
                    connection,
                    "org.freedesktop.ScreenSaver",
                    Source::Freedesktop,
                )
                .await,
                screen_saver(connection, "org.gnome.ScreenSaver", Source::Gnome).await,
            )
        } else {
            (None, None)
        };
        let logind = if let Some(connection) = &system {
            login(connection).await
        } else {
            None
        };
        let as_stream = |value: Option<_>| stream::iter(value).flatten();
        // Each source is independent. Coalesce redundant Lock and Unlock
        // events so a multi-provider desktop changes transport only once.
        let streams = stream::or(
            stream::or(as_stream(desktop), as_stream(gnome)),
            stream::iter(logind).flatten(),
        );
        futures_lite::pin!(streams);
        let mut locked = HashSet::new();
        future::race(
            async {
                while let Some((source, on)) = streams.next().await {
                    let was_locked = !locked.is_empty();
                    if on {
                        locked.insert(source);
                    } else {
                        locked.remove(&source);
                    }
                    let is_locked = !locked.is_empty();
                    if was_locked != is_locked {
                        callback(is_locked);
                    }
                }
            },
            async {
                while !stop.load(Ordering::Acquire) {
                    async_io::Timer::after(Duration::from_millis(200)).await;
                }
            },
        )
        .await;
    });
}
