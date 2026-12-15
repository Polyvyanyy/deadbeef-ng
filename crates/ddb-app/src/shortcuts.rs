use ddb_core::{config::Preferences, Control};
use ddb_desktop::hotkeys::{Action, Shortcut};
use std::sync::{atomic::AtomicBool, Arc};

pub fn start(prefs: &Preferences, player: Arc<dyn Control>, stop: Arc<AtomicBool>) {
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
        return;
    }
    let _ = std::thread::Builder::new()
        .name("desktop-shortcuts".into())
        .spawn(move || {
            if let Err(error) = ddb_desktop::hotkeys::run(&bindings, player, stop) {
                eprintln!("deadbeef-rs: global shortcuts unavailable: {error}");
            }
        });
}
