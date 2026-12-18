use ddb_core::{Command, Control, PlaybackStatus, SeekTarget};
use ddb_plugin_api::TrayScrollAction;
use ksni::{blocking, menu, MenuItem, Orientation, Tray};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

mod monitored;
pub use monitored::Monitored;

#[derive(Clone, Copy, Debug)]
pub enum Scroll {
    Volume,
    Seek,
    Track,
    None,
}

impl From<TrayScrollAction> for Scroll {
    fn from(value: TrayScrollAction) -> Self {
        match value {
            TrayScrollAction::Volume => Self::Volume,
            TrayScrollAction::Seek => Self::Seek,
            TrayScrollAction::PreviousNext => Self::Track,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Item {
    Show,
    Toggle,
    Previous,
    Next,
    Stop,
    Quit,
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub activate: Item,
    pub secondary: Item,
    pub scroll: Scroll,
    pub menu: Vec<Item>,
}

impl Default for Settings {
    fn default() -> Self {
        use Item::*;
        Self {
            activate: Show,
            secondary: Toggle,
            scroll: Scroll::Volume,
            menu: vec![Show, Toggle, Previous, Next, Stop, Quit],
        }
    }
}

pub struct StatusItem {
    control: Arc<dyn Control>,
    raise: Arc<dyn Fn() + Send + Sync>,
    quit: Arc<dyn Fn() + Send + Sync>,
    settings: Settings,
    playback: PlaybackStatus,
    has_watcher: Arc<AtomicBool>,
    managed: bool,
}

impl StatusItem {
    fn invoke(&self, action: Item) {
        let command = match action {
            Item::Show => {
                (self.raise)();
                return;
            }
            Item::Quit => {
                (self.quit)();
                return;
            }
            Item::Toggle => Command::Toggle,
            Item::Previous => Command::Prev,
            Item::Next => Command::Next,
            Item::Stop => Command::Stop,
        };
        let _ = self.control.try_command(command);
    }
}

fn icon(playback: PlaybackStatus) -> &'static str {
    match playback {
        PlaybackStatus::Stopped => "deadbeef-ng",
        PlaybackStatus::Playing | PlaybackStatus::Buffering => "media-playback-start",
        PlaybackStatus::Paused => "media-playback-pause",
    }
}

impl Tray for StatusItem {
    fn id(&self) -> String {
        "deadbeef-ng".into()
    }
    fn title(&self) -> String {
        crate::DISPLAY_NAME.into()
    }
    fn icon_name(&self) -> String {
        icon(self.playback).into()
    }

    fn activate(&mut self, _: i32, _: i32) {
        self.invoke(self.settings.activate);
    }

    fn secondary_activate(&mut self, _: i32, _: i32) {
        self.invoke(self.settings.secondary);
    }

    fn scroll(&mut self, delta: i32, orientation: Orientation) {
        if delta == 0 {
            return;
        }
        match self.settings.scroll {
            Scroll::Volume if matches!(orientation, Orientation::Vertical) => {
                let head = self.control.snapshot().playhead;
                if head.volume_writable {
                    let percent = ddb_dsp::linear_to_percent(head.linear_gain);
                    let gain = ddb_dsp::percent_to_linear(
                        (percent + f64::from(delta.signum()) * 2.0).clamp(0.0, 100.0),
                    );
                    let _ = self.control.try_command(Command::SetGain(gain));
                }
            }
            Scroll::Seek => {
                let head = self.control.snapshot().playhead;
                if head.seekable && head.rate_hz != 0 {
                    let frames = i64::from(head.rate_hz) * i64::from(delta.signum()) * 5;
                    let _ = self.control.try_command(Command::Seek {
                        epoch: head.epoch,
                        target: SeekTarget::RelativeFrames(frames),
                    });
                }
            }
            Scroll::Track => self.invoke(if delta > 0 {
                Item::Previous
            } else {
                Item::Next
            }),
            _ => {}
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        self.settings
            .menu
            .iter()
            .map(|&action| {
                menu::StandardItem {
                    label: match action {
                        Item::Show => "Show player",
                        Item::Toggle
                            if matches!(
                                self.playback,
                                PlaybackStatus::Playing | PlaybackStatus::Buffering
                            ) =>
                        {
                            "Pause"
                        }
                        Item::Toggle => "Play",
                        Item::Previous => "Previous track",
                        Item::Next => "Next track",
                        Item::Stop => "Stop",
                        Item::Quit => "Quit",
                    }
                    .into(),
                    activate: Box::new(move |this: &mut Self| this.invoke(action)),
                    ..Default::default()
                }
                .into()
            })
            .collect()
    }

    fn watcher_online(&self) {
        if !self.managed {
            self.has_watcher.store(true, Ordering::Release);
        }
    }
    fn watcher_offline(&self, _: ksni::OfflineReason) -> bool {
        self.has_watcher.store(false, Ordering::Release);
        !self.managed
    }
}

pub struct Service {
    handle: blocking::Handle<StatusItem>,
    has_watcher: Arc<AtomicBool>,
}

pub fn watcher_present() -> bool {
    let Ok(connection) = zbus::blocking::Connection::session() else {
        return false;
    };
    let Ok(proxy) = zbus::blocking::fdo::DBusProxy::new(&connection) else {
        return false;
    };
    let watcher =
        zbus::names::BusName::try_from("org.kde.StatusNotifierWatcher").expect("constant bus name");
    proxy.name_has_owner(watcher).unwrap_or(false)
}

impl Service {
    pub fn start(
        control: Arc<dyn Control>,
        settings: Settings,
        raise: Arc<dyn Fn() + Send + Sync>,
        quit: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, ksni::Error> {
        use blocking::TrayMethods;
        // ksni only returns a handle if a host accepted the registration.
        // Starting true leaves a concurrent watcher_offline free to clear it.
        let has_watcher = Arc::new(AtomicBool::new(true));
        let playback = control.snapshot().playhead.status;
        // Handlers stay registered while a compatible SNI watcher restarts.
        // ksni updates the availability flag exclusively via D-Bus signals.
        let handle = StatusItem {
            control,
            raise,
            quit,
            settings,
            playback,
            has_watcher: has_watcher.clone(),
            managed: false,
        }
        .spawn_without_dbus_name()?;
        Ok(Self {
            handle,
            has_watcher,
        })
    }

    pub fn set_playback(&self, playback: PlaybackStatus) {
        self.handle.update(|tray| tray.playback = playback);
    }

    pub fn set_scroll(&self, scroll: TrayScrollAction) {
        self.handle
            .update(|tray| tray.settings.scroll = scroll.into());
    }

    pub fn watcher_available(&self) -> bool {
        self.has_watcher.load(Ordering::Acquire)
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.handle.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn icon_reflects_transport_state() {
        assert_eq!(
            icon(PlaybackStatus::Buffering),
            icon(PlaybackStatus::Playing)
        );
        assert_ne!(icon(PlaybackStatus::Playing), icon(PlaybackStatus::Paused));
    }
}
