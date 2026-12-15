//! GTK front end. Only commands and immutable state cross into the player.
#![forbid(unsafe_code)]

mod design;
pub mod files;
pub mod layout;
mod library;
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

pub fn initialize() -> Result<(), glib::BoolError> {
    gtk::init()
}

pub fn run(
    control: Arc<dyn Control>,
    stop: Arc<AtomicBool>,
    raise: Arc<AtomicBool>,
) -> glib::ExitCode {
    run_with_files(control, stop, raise, None)
}

pub fn run_with_files(
    control: Arc<dyn Control>,
    stop: Arc<AtomicBool>,
    raise: Arc<AtomicBool>,
    files: Option<Arc<dyn files::FileControl>>,
) -> glib::ExitCode {
    if let Err(error) = gtk::init() {
        eprintln!("deadbeef-rs: cannot initialize GTK: {error}");
        return glib::ExitCode::FAILURE;
    }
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
        let status = gtk::Label::builder().label("Stopped").xalign(0.0).build();
        let model = PlaylistModel::default();
        let seek = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.01);
        seek.set_draw_value(false);
        seek.add_css_class("ddb-seek");
        let window = gtk::ApplicationWindow::builder()
            .application(app)
            .title("DeaDBeeF")
            .default_width(840)
            .default_height(520)
            .child(&panel)
            .build();
        if let Some(files) = &files {
            panel.append(&files::toolbar(&window, control.clone(), files.clone()));
        }
        let tabs = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        tabs.add_css_class("ddb-tabs");
        let tab_scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .child(&tabs)
            .build();
        panel.append(&tab_scroll);
        panel.append(&design::surface(
            &window,
            &model,
            control.clone(),
            files.clone(),
        ));
        panel.append(&seek);
        panel.append(&status);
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
        let mut previous_tabs = Vec::new();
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
            let descriptors: Vec<_> = state
                .tabs
                .iter()
                .map(|tab| (tab.id, tab.title.as_str(), state.active == Some(tab.id)))
                .collect();
            let same = descriptors.len() == previous_tabs.len()
                && descriptors.iter().zip(&previous_tabs).all(
                    |(&(id, title, active), (old_id, old_title, old_active))| {
                        id == *old_id && title == old_title && active == *old_active
                    },
                );
            if !same {
                while let Some(old) = tabs.first_child() {
                    tabs.remove(&old);
                }
                for &(id, title, active) in &descriptors {
                    let button = gtk::Button::with_label(title);
                    if active {
                        button.add_css_class("suggested-action");
                    }
                    let control = player.clone();
                    button.connect_clicked(move |_| {
                        let state = control.snapshot();
                        if let Some(tab) = state.tabs.iter().find(|tab| tab.id == id) {
                            let _ = control.try_command(Command::Select {
                                tab: id,
                                entries: tab.selected.to_vec(),
                            });
                        }
                    });
                    tabs.append(&button);
                }
                previous_tabs = descriptors
                    .into_iter()
                    .map(|(id, label, active)| (id, label.to_owned(), active))
                    .collect();
            }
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
