//! GTK front end. Only commands and immutable state cross into the player.
#![forbid(unsafe_code)]

pub mod layout;
pub mod model;

use ddb_core::{Command, Control, PlaybackStatus, SeekTarget};
use ddb_plugin_api::Entry;
use gtk::{gio, glib, prelude::*};
use model::PlaylistModel;
use std::{
    cell::Cell,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

pub const APPLICATION_ID: &str = "io.github.deadbeef_rs";

pub fn playlist_view(
    model: &PlaylistModel,
    activate: impl FnMut(Entry) + 'static,
) -> gtk::ListView {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        if let Some(row) = item.downcast_ref::<gtk::ListItem>() {
            let label = gtk::Label::builder()
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            row.set_child(Some(&label));
        }
    });
    factory.connect_bind(|_, item| {
        let Some(row) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(label) = row.child().and_downcast::<gtk::Label>() else {
            return;
        };
        let Some(boxed) = row.item().and_downcast::<glib::BoxedAnyObject>() else {
            return;
        };
        let entry = boxed.borrow::<Entry>();
        let tag = |key| {
            entry
                .track
                .tags
                .get(key)
                .and_then(|v| v.first())
                .map(String::as_str)
        };
        let title =
            tag("title").unwrap_or_else(|| entry.track.key.uri.rsplit('/').next().unwrap_or(""));
        let text = match tag("artist") {
            Some(artist) => format!("{artist} · {title}"),
            None => title.to_owned(),
        };
        label.set_label(&text);
    });
    let selection = gtk::SingleSelection::new(Some(model.clone()));
    let view = gtk::ListView::new(Some(selection), Some(factory));
    let model = model.clone();
    let callback = std::cell::RefCell::new(activate);
    view.connect_activate(move |_, position| {
        if let Some(entry) = model.entry(position) {
            callback.borrow_mut()(entry);
        }
    });
    view
}

fn transport(label: &str, control: &Arc<dyn Control>, cmd: Command, bar: &gtk::Box) {
    let control = control.clone();
    let button = gtk::Button::with_label(label);
    button.connect_clicked(move |_| {
        let _ = control.try_command(cmd.clone());
    });
    bar.append(&button);
}

pub fn run(
    control: Arc<dyn Control>,
    stop: Arc<AtomicBool>,
    raise: Arc<AtomicBool>,
) -> glib::ExitCode {
    let app = gtk::Application::builder()
        .application_id(APPLICATION_ID)
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_activate(move |app| {
        if let Some(window) = app.active_window() {
            window.present();
            return;
        }
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 4);
        panel.add_css_class("ddb-window");
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 3);
        bar.add_css_class("ddb-transport");
        for (label, cmd) in [
            ("Previous", Command::Prev),
            ("Play / pause", Command::Toggle),
            ("Stop", Command::Stop),
            ("Next", Command::Next),
        ] {
            transport(label, &control, cmd, &bar);
        }
        let status = gtk::Label::new(Some("Stopped"));
        bar.append(&status);
        panel.append(&bar);
        let model = PlaylistModel::default();
        let player = control.clone();
        let list = playlist_view(&model, move |row| {
            let _ = player.try_command(Command::PlayEntry(row.id));
        });
        let scroll = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .child(&list)
            .build();
        panel.append(&scroll);
        let seek = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.01);
        seek.set_draw_value(false);
        seek.add_css_class("ddb-seek");
        panel.append(&seek);
        let window = gtk::ApplicationWindow::builder()
            .application(app)
            .title("DeaDBeeF")
            .default_width(840)
            .default_height(520)
            .child(&panel)
            .build();
        let updating = Rc::new(Cell::new(false));
        let player = control.clone();
        let in_update = updating.clone();
        seek.connect_value_changed(move |slider| {
            let head = player.snapshot().playhead;
            if !in_update.get() && head.seekable {
                if let Some(len) = head.length_frames {
                    let target = SeekTarget::AbsoluteFrames((slider.value() * len as f64) as u64);
                    let _ = player.try_command(Command::Seek {
                        epoch: head.epoch,
                        target,
                    });
                }
            }
        });
        let player = control.clone();
        let stop = stop.clone();
        let raise = raise.clone();
        let weak_app = app.downgrade();
        let weak_window = window.downgrade();
        let events = player.subscribe(64);
        let mut version = None;
        glib::timeout_add_local(Duration::from_millis(33), move || {
            let Some(window) = weak_window.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if stop.load(Ordering::Relaxed) {
                if let Some(app) = weak_app.upgrade() {
                    app.quit();
                }
                return glib::ControlFlow::Break;
            }
            if raise.swap(false, Ordering::Relaxed) {
                window.present();
            }
            for _ in events.try_iter().take(64) {}
            let state = player.snapshot();
            if version == Some(state.version) {
                return glib::ControlFlow::Continue;
            }
            version = Some(state.version);
            if let Some(tab) = state.tabs.iter().find(|t| Some(t.id) == state.active) {
                model.replace(tab.entries.clone());
            }
            status.set_label(match state.playhead.status {
                PlaybackStatus::Playing => "Playing",
                PlaybackStatus::Paused => "Paused",
                PlaybackStatus::Buffering => "Buffering",
                PlaybackStatus::Stopped => "Stopped",
            });
            updating.set(true);
            seek.set_sensitive(state.playhead.seekable);
            seek.set_value(
                state
                    .playhead
                    .length_frames
                    .filter(|&n| n > 0)
                    .map_or(0.0, |n| state.playhead.position_frames as f64 / n as f64),
            );
            updating.set(false);
            glib::ControlFlow::Continue
        });
        window.present();
    });
    app.run_with_args::<&str>(&[])
}
