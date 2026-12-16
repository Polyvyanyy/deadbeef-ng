//! Confirmed desktop notification policy, independent from MPRIS and the tray.
use ddb_core::config::Preferences;
use ddb_desktop::notification_format::{Formatter, Templates};
use std::sync::{Arc, RwLock};

pub(crate) struct Snapshot(Option<Formatter>);

impl Snapshot {
    pub(crate) fn new(enabled: bool, templates: Templates) -> Self {
        Self(enabled.then(|| templates.formatter()))
    }

    pub(crate) fn formatter(&self) -> Option<&Formatter> {
        self.0.as_ref()
    }
}

#[derive(Clone)]
pub(crate) struct Control(Arc<RwLock<Arc<Snapshot>>>);

impl Control {
    pub(crate) fn from_preferences(preferences: &Preferences) -> Self {
        let enabled = preferences
            .components
            .get("desktop")
            .and_then(|options| options.get("notifications"))
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        Self(Arc::new(RwLock::new(Arc::new(Snapshot::new(
            enabled,
            Templates::load(preferences),
        )))))
    }

    /// The caller prepares this snapshot without IPC and publishes only
    /// after a successful save. The desktop owner never holds this lock
    /// while it resolves artwork or makes a D-Bus request.
    #[cfg(any(feature = "gtk4", test))]
    pub(crate) fn publish_after_save(&self, prepared: Snapshot) {
        let mut snapshot = self.0.write().unwrap_or_else(|error| error.into_inner());
        *snapshot = Arc::new(prepared);
    }

    pub(crate) fn for_playing_epoch(
        &self,
        epoch: u64,
        seen: &mut Option<u64>,
    ) -> Option<Arc<Snapshot>> {
        if *seen == Some(epoch) {
            return None;
        }
        // A track already started while disabled must not be posted later
        // merely because the preference or notification template changed.
        *seen = Some(epoch);
        let snapshot = self.0.read().unwrap_or_else(|error| error.into_inner());
        snapshot.formatter().map(|_| Arc::clone(&snapshot))
    }

    pub(crate) fn still_current(&self, candidate: &Arc<Snapshot>) -> bool {
        let current = self.0.read().unwrap_or_else(|error| error.into_inner());
        Arc::ptr_eq(&current, candidate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notifications_use_committed_settings_on_the_next_playing_epoch() {
        let control = Control::from_preferences(&Preferences::default());
        let mut seen = None;
        assert!(control.for_playing_epoch(41, &mut seen).is_none());
        control.publish_after_save(Snapshot::new(true, Templates::default()));
        assert!(control.for_playing_epoch(41, &mut seen).is_none());
        let candidate = control.for_playing_epoch(42, &mut seen).unwrap();
        assert!(control.still_current(&candidate));
        assert!(control.for_playing_epoch(42, &mut seen).is_none());
        control.publish_after_save(Snapshot::new(false, Templates::default()));
        assert!(!control.still_current(&candidate));
        assert!(control.for_playing_epoch(43, &mut seen).is_none());
        control.publish_after_save(Snapshot::new(true, Templates::default()));
        assert!(control.for_playing_epoch(43, &mut seen).is_none());
        assert!(control.for_playing_epoch(44, &mut seen).is_some());
    }
}
