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
        Session::Wayland => {
            futures_lite::future::block_on(portal(bindings, player.as_ref(), stop.as_ref()))
        }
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
    let new: Vec<_> = bindings
        .iter()
        .map(|b| {
            NewShortcut::new(&b.id, &b.description).preferred_trigger(b.portal_trigger.as_deref())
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
        .map(|binding| (binding.id.as_str(), binding.action))
        .collect();
    let mut activations = service.receive_activated().await?;
    let mut closed = session.receive_closed().await?;
    future::race(
        async {
            while let Some(activated) = activations.next().await {
                if activated.session_handle() == expected {
                    if let Some(action) = by_id.get(activated.shortcut_id()) {
                        action.invoke(player);
                    }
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
            xproto::{ConnectionExt, GrabMode, ModMask},
            Event,
        },
    };

    let (connection, screen) = x11rb::connect(None)?;
    let setup = connection.setup();
    let root = setup.roots[screen].root;
    let min = setup.min_keycode;
    let count = setup.max_keycode - min + 1;
    let keyboard = connection.get_keyboard_mapping(min, count)?.reply()?;
    let width = usize::from(keyboard.keysyms_per_keycode);
    if width == 0 {
        return Ok(());
    }
    let mods = connection.get_modifier_mapping()?.reply()?;
    let mut lock_mask = u16::from(ModMask::LOCK);
    let per_group = mods.keycodes.len() / 8;
    if per_group > 0 {
        for (group, keys) in mods.keycodes.chunks(per_group).enumerate().take(8) {
            if keys.iter().any(|key| {
                let row = usize::from(key.saturating_sub(min));
                *key >= min
                    && keyboard
                        .keysyms
                        .get(row * width..(row + 1) * width)
                        .is_some_and(|symbols| symbols.contains(&0xff7f))
            }) {
                lock_mask |= 1 << group;
            }
        }
    }
    let mut actions = HashMap::new();
    for binding in bindings {
        let Some(keysym) = binding.x11_keysym else {
            continue;
        };
        for (row, symbols) in keyboard.keysyms.chunks_exact(width).enumerate() {
            if !symbols.contains(&keysym) {
                continue;
            }
            let key = min + row as u8;
            let modifiers = binding.x11_modifiers & 0xff & !lock_mask;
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
            Some(Event::KeyRelease(event)) => {
                if let Some((key, _)) = release.replace((event.detail, event.time)) {
                    pressed.remove(&key);
                }
            }
            Some(_) => {}
            None => {
                if let Some((key, _)) = release.take() {
                    pressed.remove(&key);
                }
                thread::sleep(Duration::from_millis(8));
            }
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
