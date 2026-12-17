//! Window-level playlist and relative-seek accelerators.
use crate::chrome;
use ddb_core::{Command, Control, SeekTarget, Snapshot};
use gtk::{gdk, glib, prelude::*};
use std::sync::Arc;

fn switch(player: &dyn Control, state: &Snapshot, index: usize) {
    if let Some(tab) = state.tabs.get(index) {
        let _ = player.try_command(Command::Select {
            tab: tab.id,
            entries: tab.selected.to_vec(),
        });
    }
}

pub(crate) fn install(window: &gtk::ApplicationWindow, player: Arc<dyn Control>) {
    let key = gtk::EventControllerKey::new();
    key.set_propagation_phase(gtk::PropagationPhase::Capture);
    let action = window.downgrade();
    let tabs = player.clone();
    key.connect_key_pressed(move |_, key, _, mods| {
        let mods = mods & gtk::accelerator_get_default_mod_mask();
        use gdk::{Key, ModifierType as M};
        let state = tabs.snapshot();
        if state.tabs.is_empty() {
            return glib::Propagation::Proceed;
        }
        if (key == Key::Tab || key == Key::ISO_Left_Tab)
            && (mods == M::CONTROL_MASK || mods == M::CONTROL_MASK | M::SHIFT_MASK)
        {
            let len = state.tabs.len();
            let active = state
                .tabs
                .iter()
                .position(|tab| Some(tab.id) == state.active)
                .unwrap_or(0);
            let index = if mods.contains(M::SHIFT_MASK) {
                (active + len - 1) % len
            } else {
                (active + 1) % len
            };
            switch(tabs.as_ref(), &state, index);
            return glib::Propagation::Stop;
        }
        if mods == M::ALT_MASK {
            if let Some(digit) = key
                .to_unicode()
                .and_then(|c| c.to_digit(10))
                .filter(|digit| *digit != 0)
            {
                switch(tabs.as_ref(), &state, (digit - 1) as usize);
                return glib::Propagation::Stop;
            }
        }
        if mods == M::SHIFT_MASK && key == Key::Delete {
            if let Some(window) = action.upgrade() {
                if gtk::prelude::WidgetExt::activate_action(
                    &window,
                    "win.move-files-to-trash",
                    None,
                )
                .is_ok()
                {
                    return glib::Propagation::Stop;
                }
            }
        }
        glib::Propagation::Proceed
    });
    window.add_controller(key);
    for (name, accel, seconds) in [
        ("seek-minus-5", "<Alt>Left", -5),
        ("seek-plus-5", "<Alt>Right", 5),
        ("seek-minus-30", "<Control>Left", -30),
        ("seek-plus-30", "<Control>Right", 30),
        ("seek-minus-60", "<Control><Shift>Left", -60),
        ("seek-plus-60", "<Control><Shift>Right", 60),
    ] {
        let playback = player.clone();
        chrome::action(window, name, move || {
            let head = playback.snapshot().playhead;
            if head.seekable && head.rate_hz != 0 {
                let _ = playback.try_command(Command::Seek {
                    epoch: head.epoch,
                    target: SeekTarget::RelativeFrames(i64::from(head.rate_hz) * seconds),
                });
            }
        });
        if let Some(app) = window.application() {
            app.set_accels_for_action(&format!("win.{name}"), &[accel]);
        }
    }
}
