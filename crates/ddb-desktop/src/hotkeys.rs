//! Route explicitly configured shortcuts through the session's native mechanism.
use ddb_core::{Command, Control};
use std::{
    collections::{HashMap, HashSet},
    env,
    error::Error,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Clone, Debug)]
pub struct Shortcut {
    pub id: String,
    pub description: String,
    pub portal_trigger: Option<String>,
    pub x11_keysym: Option<u32>,
    pub x11_modifiers: u16,
    pub action: Action,
    pub repeat: bool,
}

#[derive(Clone, Copy, Debug)]
pub enum Action {
    Toggle,
    Play,
    Pause,
    Stop,
    Previous,
    Next,
}

impl Action {
    fn invoke(self, player: &dyn Control) {
        let command = match self {
            Self::Toggle => Command::Toggle,
            Self::Play => Command::Play,
            Self::Pause => Command::Pause,
            Self::Stop => Command::Stop,
            Self::Previous => Command::Prev,
            Self::Next => Command::Next,
        };
        let _ = player.try_command(command);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Session {
    Wayland,
    X11,
    None,
}

/// The XDG shortcut spelling is LOGO. Accept familiar desktop names
/// in configuration and use the same intent when searching the X11 map.
pub fn normalize_trigger(trigger: &str) -> Option<String> {
    let parts = trigger.split('+').map(str::trim).collect::<Vec<_>>();
    let (key, modifiers) = parts.split_last()?;
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return None;
    }
    let mut seen = HashSet::new();
    let mut output = Vec::new();
    for modifier in modifiers {
        let modifier = match modifier.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => "CTRL",
            "alt" => "ALT",
            "shift" => "SHIFT",
            "num" => "NUM",
            "super" | "meta" | "logo" | "win" => "LOGO",
            _ => return None,
        };
        if !seen.insert(modifier) {
            return None;
        }
        output.push(modifier);
    }
    output.push(key);
    Some(output.join("+"))
}

fn x11_keysym(trigger: &str) -> Option<u32> {
    let key = trigger.rsplit('+').next()?;
    if key.len() == 1 {
        return Some(u32::from(key.as_bytes()[0].to_ascii_lowercase()));
    }
    if let Some(n) = key
        .strip_prefix('F')
        .and_then(|n| n.parse::<u32>().ok())
        .filter(|n| (1..=35).contains(n))
    {
        return Some(0xffbd + n);
    }
    Some(match key {
        "space" => 0x20,
        "Return" => 0xff0d,
        "Escape" => 0xff1b,
        "Left" => 0xff51,
        "Up" => 0xff52,
        "Right" => 0xff53,
        "Down" => 0xff54,
        "XF86AudioPlay" => 0x1008ff14,
        "XF86AudioStop" => 0x1008ff15,
        "XF86AudioPrev" => 0x1008ff16,
        "XF86AudioNext" => 0x1008ff17,
        "XF86AudioPause" => 0x1008ff31,
        _ => return None,
    })
}

fn session(kind: Option<&str>, wayland: bool, x11: bool) -> Session {
    match kind {
        Some("wayland") => Session::Wayland,
        Some("x11") => Session::X11,
        Some(_) => Session::None,
        None if wayland => Session::Wayland,
        None if x11 => Session::X11,
        None => Session::None,
    }
}

pub fn run(bindings: &[Shortcut], player: Arc<dyn Control>, stop: Arc<AtomicBool>) -> Result<()> {
    if bindings.is_empty() {
        return Ok(());
    }
    let mut ids = HashSet::new();
    if bindings
        .iter()
        .any(|binding| binding.id.is_empty() || !ids.insert(&binding.id))
    {
        return Err(std::io::Error::other("empty or duplicate shortcut id").into());
    }
    let kind = env::var("XDG_SESSION_TYPE").ok();
    match session(
        kind.as_deref(),
        env::var_os("WAYLAND_DISPLAY").is_some(),
        env::var_os("DISPLAY").is_some(),
    ) {
        Session::Wayland => futures_lite::future::block_on(futures_lite::future::race(
            portal(bindings, player.as_ref(), stop.as_ref()),
            async {
                // Cancel startup, subscriptions and cleanup as well as Bind.
                // Give the normal worker a short chance to close its session.
                while !stop.load(Ordering::Acquire) {
                    async_io::Timer::after(Duration::from_millis(50)).await;
                }
                async_io::Timer::after(Duration::from_millis(200)).await;
                Ok(())
            },
        )),
        Session::X11 => x11(bindings, player.as_ref(), stop.as_ref()),
        Session::None => Ok(()),
    }
}

async fn portal(bindings: &[Shortcut], player: &dyn Control, stop: &AtomicBool) -> Result<()> {
    use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
    use futures_lite::{future, StreamExt};
    use zbus::zvariant::{serialized::Context, ObjectPath, LE};

    let cancelled = || async {
        while !stop.load(Ordering::Acquire) {
            async_io::Timer::after(Duration::from_millis(100)).await;
        }
    };

    let service = GlobalShortcuts::new().await?;
    let session = service.create_session().await?;
    let stamp = zbus::zvariant::to_bytes(Context::new_dbus(LE, 0), &session)?;
    let (expected, _) = stamp.deserialize::<ObjectPath<'_>>()?;
    let triggers = bindings
        .iter()
        .map(|binding| {
            binding
                .portal_trigger
                .as_deref()
                .and_then(normalize_trigger)
        })
        .collect::<Vec<_>>();
    let new: Vec<_> = bindings
        .iter()
        .zip(&triggers)
        .map(|(binding, trigger)| {
            NewShortcut::new(&binding.id, &binding.description)
                .preferred_trigger(trigger.as_deref())
        })
        .collect();
    let request = future::race(
        async { service.bind_shortcuts(&session, &new, None).await.map(Some) },
        async {
            cancelled().await;
            Ok(None)
        },
    )
    .await;
    let Some(accepted) = request?.map(|request| request.response()).transpose()? else {
        let _ = session.close().await;
        return Ok(());
    };
    let allowed: HashSet<_> = accepted
        .shortcuts()
        .iter()
        .map(|shortcut| shortcut.id())
        .collect();
    let by_id: HashMap<_, _> = bindings
        .iter()
        .filter(|binding| allowed.contains(binding.id.as_str()))
        .map(|binding| (binding.id.as_str(), (binding.action, binding.repeat)))
        .collect();
    let activations = service.receive_activated().await?.filter_map(|event| {
        (event.session_handle() == expected).then(|| (event.shortcut_id().to_owned(), true))
    });
    let releases = service.receive_deactivated().await?.filter_map(|event| {
        (event.session_handle() == expected).then(|| (event.shortcut_id().to_owned(), false))
    });
    let updates = futures_lite::stream::or(activations, releases);
    futures_lite::pin!(updates);
    let mut closed = session.receive_closed().await?;
    future::race(
        async {
            let mut pressed = HashSet::new();
            while let Some((id, down)) = updates.next().await {
                if down {
                    if let Some((action, repeat)) = by_id.get(id.as_str()) {
                        if pressed.insert(id) || *repeat {
                            action.invoke(player);
                        }
                    }
                } else {
                    pressed.remove(&id);
                }
            }
        },
        future::race(cancelled(), async {
            let _ = closed.next().await;
        }),
    )
    .await;
    let _ = session.close().await;
    Ok(())
}

fn x11(bindings: &[Shortcut], player: &dyn Control, stop: &AtomicBool) -> Result<()> {
    use x11rb::{
        connection::Connection,
        protocol::{
            xkb::{BoolCtrl, ConnectionExt as XkbExt, PerClientFlag, ID},
            xproto::{ConnectionExt, GrabMode, ModMask},
            Event,
        },
    };

    let (connection, screen) = x11rb::connect(None)?;
    let setup = connection.setup();
    let root = setup.roots[screen].root;
    let min = setup.min_keycode;
    let count = setup.max_keycode.saturating_sub(min).saturating_add(1);
    let repeat_flag = PerClientFlag::DETECTABLE_AUTO_REPEAT;
    let detectable = connection
        .xkb_use_extension(1, 0)
        .ok()
        .and_then(|request| request.reply().ok())
        .is_some_and(|extension| extension.supported)
        && connection
            .xkb_per_client_flags(
                u16::from(ID::USE_CORE_KBD),
                repeat_flag,
                repeat_flag,
                BoolCtrl::default(),
                BoolCtrl::default(),
                BoolCtrl::default(),
            )
            .ok()
            .and_then(|request| request.reply().ok())
            .is_some_and(|reply| (reply.value & repeat_flag) == repeat_flag);
    let keyboard = connection.get_keyboard_mapping(min, count)?.reply()?;
    let width = usize::from(keyboard.keysyms_per_keycode);
    if width == 0 {
        return Ok(());
    }
    let mods = connection.get_modifier_mapping()?.reply()?;
    let mut lock_mask = u16::from(ModMask::LOCK);
    let mut logo_mask = 0u16;
    let mut meta_mask = 0u16;
    let per_group = mods.keycodes.len() / 8;
    if per_group > 0 {
        for (group, keys) in mods.keycodes.chunks(per_group).enumerate().take(8) {
            for &key in keys {
                if key < min {
                    continue;
                }
                let row = usize::from(key - min);
                let Some(symbols) = keyboard.keysyms.get(row * width..(row + 1) * width) else {
                    continue;
                };
                if symbols.contains(&0xff7f) {
                    lock_mask |= 1 << group;
                }
                if symbols
                    .iter()
                    .any(|symbol| matches!(*symbol, 0xffeb | 0xffec))
                {
                    logo_mask |= 1 << group;
                }
                if symbols
                    .iter()
                    .any(|symbol| matches!(*symbol, 0xffe7 | 0xffe8))
                {
                    meta_mask |= 1 << group;
                }
            }
        }
    }
    if logo_mask == 0 {
        logo_mask = meta_mask;
    }
    let logo = if logo_mask == 0 {
        0
    } else {
        1 << logo_mask.trailing_zeros()
    };
    let mut actions = HashMap::new();
    for binding in bindings {
        let trigger = binding
            .portal_trigger
            .as_deref()
            .and_then(normalize_trigger);
        let Some(keysym) = binding
            .x11_keysym
            .or_else(|| trigger.as_deref().and_then(x11_keysym))
        else {
            continue;
        };
        let mut modifiers = binding.x11_modifiers & 0xff & !lock_mask;
        if let Some(trigger) = trigger {
            let parts = trigger.split('+').collect::<Vec<_>>();
            for part in parts.iter().take(parts.len().saturating_sub(1)) {
                modifiers |= match *part {
                    "CTRL" => u16::from(ModMask::CONTROL),
                    "SHIFT" => u16::from(ModMask::SHIFT),
                    "ALT" => u16::from(ModMask::M1),
                    "LOGO" if logo != 0 => logo,
                    "LOGO" => {
                        return Err(std::io::Error::other(
                            "No Super/Meta key is available in the X11 modifier map",
                        )
                        .into())
                    }
                    _ => 0,
                };
            }
        }
        for (row, symbols) in keyboard.keysyms.chunks_exact(width).enumerate() {
            if !symbols.contains(&keysym) {
                continue;
            }
            let key = min + row as u8;
            if actions.insert((key, modifiers), binding).is_some() {
                return Err(std::io::Error::other("duplicate X11 shortcut").into());
            }
            let mut subset = lock_mask;
            loop {
                connection
                    .grab_key(
                        false,
                        root,
                        ModMask::from(modifiers | subset),
                        key,
                        GrabMode::ASYNC,
                        GrabMode::ASYNC,
                    )?
                    .check()?;
                if subset == 0 {
                    break;
                }
                subset = (subset - 1) & lock_mask;
            }
        }
    }
    let mut pressed = HashSet::new();
    let mut release = None;
    while !stop.load(Ordering::Acquire) {
        match connection.poll_for_event()? {
            Some(Event::KeyPress(event)) => {
                if let Some((key, time)) = release.take() {
                    if key != event.detail || time != event.time {
                        pressed.remove(&key);
                    }
                }
                let first = pressed.insert(event.detail);
                let mods = u16::from(event.state) & 0xff & !lock_mask;
                if let Some(binding) = actions.get(&(event.detail, mods)) {
                    if first || binding.repeat {
                        binding.action.invoke(player);
                    }
                }
            }
            Some(Event::KeyRelease(event)) if detectable => {
                pressed.remove(&event.detail);
            }
            Some(Event::KeyRelease(event)) => {
                if let Some((key, _)) = release.replace((event.detail, event.time)) {
                    pressed.remove(&key);
                }
            }
            Some(_) => {}
            None => thread::sleep(Duration::from_millis(8)),
        }
    }
    // The private X11 connection owns all passive grabs and releases them on close.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn xwayland_does_not_start_second_global_listener() {
        assert_eq!(session(Some("wayland"), true, true), Session::Wayland);
        assert_eq!(session(None, true, true), Session::Wayland);
        assert_eq!(session(Some("x11"), false, true), Session::X11);
        assert_eq!(session(Some("tty"), false, true), Session::None);
    }
}
