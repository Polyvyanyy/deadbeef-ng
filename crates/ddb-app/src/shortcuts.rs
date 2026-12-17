use ddb_core::{config::Preferences, Control};
use ddb_desktop::hotkeys::{Action, Shortcut};
use std::{
    sync::{atomic::AtomicBool, Arc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub fn start(prefs: &Preferences, player: Arc<dyn Control>, stop: Arc<AtomicBool>) -> Option<JoinHandle<()>> {
    let bindings: Vec<_> = prefs
        .components
        .get("desktop")
        .and_then(|config| config.get("hotkeys"))
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
        .take(64)
        .filter_map(|binding| {
            let id = binding.get("action")?.as_str()?;
            let (action, description) = match id {
                "play-pause" => (Action::Toggle, "Play or pause"),
                "play" => (Action::Play, "Play"),
                "pause" => (Action::Pause, "Pause"),
                "stop" => (Action::Stop, "Stop"),
                "next" => (Action::Next, "Next track"),
                "previous" => (Action::Previous, "Previous track"),
                _ => return None,
            };
            Some(Shortcut {
                id: id.into(),
                description: description.into(),
                portal_trigger: binding
                    .get("trigger")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
                x11_keysym: binding
                    .get("x11_keysym")
                    .and_then(|v| v.as_u64())
                    .and_then(|v| u32::try_from(v).ok()),
                x11_modifiers: binding
                    .get("x11_modifiers")
                    .and_then(|v| v.as_u64())
                    .and_then(|v| u16::try_from(v).ok())
                    .unwrap_or(0),
                action,
                repeat: false,
            })
        })
        .collect();
    if bindings.is_empty() {
        return None;
    }
    match thread::Builder::new()
        .name("desktop-shortcuts".into())
        .spawn(move || {
            if let Err(error) = ddb_desktop::hotkeys::run(&bindings, player, stop) {
                eprintln!("deadbeef-rs: global shortcuts unavailable: {error}");
            }
        })
    {
        Ok(worker) => Some(worker),
        Err(error) => {
            eprintln!("deadbeef-rs: could not start global shortcuts: {error}");
            None
        }
    }
}

pub fn join(worker: JoinHandle<()>) {
    let deadline = Instant::now() + Duration::from_secs(1);
    while !worker.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    if worker.is_finished() {
        if worker.join().is_err() {
            eprintln!("deadbeef-rs: global shortcuts worker stopped unexpectedly");
        }
    } else {
        // Wayland is cancellable including portal startup and cleanup. A
        // dead X server may instead be stuck in its synchronous socket setup.
        eprintln!("deadbeef-rs: global shortcuts did not acknowledge shutdown");
    }
}
