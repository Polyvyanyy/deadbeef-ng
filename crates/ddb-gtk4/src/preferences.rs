//! Persistent application preferences. Requests always go through the player.
use crate::{
    chrome,
    files::{
        ask, AudioBackend, DeviceChoice, DsdSetting, FileControl, FileReply, FileRequest,
        PreferencesSnapshot, PreferencesValues,
    },
};
use gtk::{glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

fn backend_label(backend: AudioBackend) -> &'static str {
    match backend {
        AudioBackend::Auto => "Automatic",
        AudioBackend::PipeWire => "PipeWire",
        AudioBackend::Alsa => "ALSA",
        AudioBackend::Null => "Null output",
    }
}

fn page() -> gtk::Box {
    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_start(18);
    content.set_margin_end(18);
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    content
}

fn heading(title: &str) -> gtk::Label {
    let heading = gtk::Label::builder().label(title).xalign(0.0).build();
    heading.add_css_class("title-4");
    heading
}

fn note(text: &str) -> gtk::Label {
    let label = gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .wrap(true)
        .build();
    label.add_css_class("dim-label");
    label
}

fn row(grid: &gtk::Grid, position: i32, title: &str, value: &impl IsA<gtk::Widget>) {
    let label = gtk::Label::builder().label(title).xalign(0.0).build();
    value.set_hexpand(true);
    grid.attach(&label, 0, position, 1, 1);
    grid.attach(value, 1, position, 1, 1);
}

struct Form {
    service: Arc<dyn FileControl>,
    original: PreferencesValues,
    options: Vec<AudioBackend>,
    available: Vec<AudioBackend>,
    backend: gtk::DropDown,
    devices: gtk::DropDown,
    device: gtk::Entry,
    device_note: gtk::Label,
    dsd: gtk::DropDown,
    resume: gtk::CheckButton,
    scan: gtk::CheckButton,
    links: gtk::CheckButton,
    notifications: gtk::CheckButton,
    status: gtk::Label,
    listed: RefCell<Vec<DeviceChoice>>,
    updating: Cell<bool>,
    sequence: Cell<u64>,
}

impl Form {
    fn backend(&self) -> AudioBackend {
        self.options
            .get(self.backend.selected() as usize)
            .copied()
            .unwrap_or(AudioBackend::Auto)
    }

    fn sync_dsd(&self) {
        let direct =
            self.backend() == AudioBackend::Alsa && self.device.text().trim().starts_with("hw:");
        self.dsd.set_sensitive(direct);
        if !direct {
            self.dsd.set_selected(0);
        }
    }

    fn values(&self) -> PreferencesValues {
        let value = self.device.text();
        let value = value.trim();
        let dsd = match self.dsd.selected() {
            1 => DsdSetting::Native,
            2 => DsdSetting::Dop,
            _ => DsdSetting::Auto,
        };
        PreferencesValues {
            backend: self.backend(),
            device: if value.is_empty() {
                None
            } else {
                Some(value.to_owned())
            },
            dsd,
            resume_paused: self.resume.is_active(),
            scan_library_on_startup: self.scan.is_active(),
            follow_library_links: self.links.is_active(),
            notifications: self.notifications.is_active(),
            ..self.original.clone()
        }
    }

    fn devices(self: &Rc<Self>) {
        let generation = self.sequence.get().wrapping_add(1);
        self.sequence.set(generation);
        let backend = self.backend();
        self.updating.set(true);
        self.devices
            .set_model(Some(&gtk::StringList::new(&["System default"])));
        self.updating.set(false);
        self.devices.set_sensitive(false);
        self.device_note.set_label("Checking output devices…");
        let service = self.service.clone();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(service, FileRequest::PreferencesDevices { backend }).await;
            let Some(form) = weak.upgrade() else {
                return;
            };
            if form.sequence.get() != generation {
                return;
            }
            form.updating.set(true);
            match reply {
                Ok(FileReply::PreferencesDevices(mut choices)) => {
                    choices.retain(|choice| !choice.id.is_empty());
                    let devices = gtk::StringList::new(&["System default"]);
                    for choice in &choices {
                        devices.append(&choice.label);
                    }
                    let typed = form.device.text();
                    let selected = if typed.is_empty() {
                        0
                    } else {
                        choices
                            .iter()
                            .position(|item| item.id == typed.as_str())
                            .map_or(u32::MAX, |i| i as u32 + 1)
                    };
                    form.devices.set_model(Some(&devices));
                    form.devices.set_selected(selected);
                    form.devices.set_sensitive(!choices.is_empty());
                    form.device_note.set_label(if selected == u32::MAX {
                        "The saved device was not reported. Keep its ID or choose another device."
                    } else if choices.is_empty() {
                        "This output did not report separate devices."
                    } else {
                        ""
                    });
                    *form.listed.borrow_mut() = choices;
                }
                Err(message) => form
                    .device_note
                    .set_label(&format!("Could not list devices: {message}")),
                _ => form.device_note.set_label("No device list was returned."),
            }
            form.updating.set(false);
        });
    }
}

fn build(
    parent: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    snapshot: PreferencesSnapshot,
) -> gtk::Window {
    let window = gtk::Window::builder()
        .title("DeaDBeeF Preferences")
        .transient_for(parent)
        .modal(true)
        .default_width(690)
        .default_height(440)
        .build();
    let tabs = gtk::Notebook::new();
    tabs.set_vexpand(true);
    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.append(&tabs);

    let audio = page();
    audio.append(&heading("Sound output"));
    audio.append(&note(&format!(
        "Current output: {}. Output changes take effect after restarting DeaDBeeF.",
        backend_label(snapshot.current_backend)
    )));
    let grid = gtk::Grid::builder()
        .column_spacing(16)
        .row_spacing(8)
        .build();
    let available = snapshot.backends;
    let mut options = available.clone();
    if !options.contains(&snapshot.values.backend) {
        options.push(snapshot.values.backend);
    }
    let labels: Vec<_> = options
        .iter()
        .map(|backend| {
            if available.contains(backend) {
                backend_label(*backend).to_owned()
            } else {
                format!("{} (unavailable)", backend_label(*backend))
            }
        })
        .collect();
    let backend =
        gtk::DropDown::from_strings(&labels.iter().map(String::as_str).collect::<Vec<_>>());
    if let Some(i) = options
        .iter()
        .position(|&option| option == snapshot.values.backend)
    {
        backend.set_selected(i as u32);
    }
    let devices = gtk::DropDown::from_strings(&["System default"]);
    let device = gtk::Entry::builder()
        .placeholder_text("Empty uses the default device")
        .build();
    if let Some(seed) = &snapshot.values.device {
        device.set_text(seed);
    }
    let device_note = note("");
    let dsd = gtk::DropDown::from_strings(&[
        "Convert to PCM (default)",
        "Native DSD",
        "DSD over PCM (DoP)",
    ]);
    dsd.set_selected(match snapshot.values.dsd {
        DsdSetting::Auto => 0,
        DsdSetting::Native => 1,
        DsdSetting::Dop => 2,
    });
    row(&grid, 0, "Output backend", &backend);
    row(&grid, 1, "Output device", &devices);
    row(&grid, 2, "Device ID", &device);
    grid.attach(&device_note, 1, 3, 1, 1);
    row(&grid, 4, "DSD playback", &dsd);
    grid.attach(&note("Native DSD and DoP require an explicit ALSA hw: device. The selected hardware must support the chosen mode."), 1, 5, 1, 1);
    audio.append(&grid);
    tabs.append_page(&audio, Some(&gtk::Label::new(Some("Sound"))));

    let playlists = page();
    playlists.append(&heading("Playlists and session"));
    let resume = gtk::CheckButton::with_label("Resume the saved track in a paused state");
    resume.set_active(snapshot.values.resume_paused);
    playlists.append(&resume);
    let scan = gtk::CheckButton::with_label("Scan configured music folders on startup");
    scan.set_active(snapshot.values.scan_library_on_startup);
    let links = gtk::CheckButton::with_label("Follow symbolic links within music folders");
    links.set_active(snapshot.values.follow_library_links);
    if snapshot.medialib_available {
        playlists.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        playlists.append(&heading("Media Library"));
        playlists.append(&scan);
        playlists.append(&links);
    }
    tabs.append_page(
        &playlists,
        Some(&gtk::Label::new(Some("Playlists & session"))),
    );

    let interface = page();
    interface.append(&heading("Interface"));
    interface.append(&note("The player follows the desktop’s GTK appearance. Layout and Design Mode are in the View menu."));
    let notifications =
        gtk::CheckButton::with_label("Show a desktop notification when the track changes");
    notifications.set_active(snapshot.values.notifications);
    if snapshot.notifications_available {
        interface.append(&notifications);
    }
    tabs.append_page(&interface, Some(&gtk::Label::new(Some("Interface"))));

    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    footer.add_css_class("ddb-status");
    let status = note("");
    status.set_hexpand(true);
    let close = gtk::Button::with_label("Close");
    let save = gtk::Button::with_label("Save");
    save.add_css_class("suggested-action");
    footer.append(&status);
    footer.append(&close);
    footer.append(&save);
    root.append(&footer);
    window.set_child(Some(&root));

    let form = Rc::new(Form {
        service,
        original: snapshot.values,
        options,
        available,
        backend: backend.clone(),
        devices: devices.clone(),
        device: device.clone(),
        device_note,
        dsd,
        resume,
        scan,
        links,
        notifications,
        status,
        listed: RefCell::new(Vec::new()),
        updating: Cell::new(false),
        sequence: Cell::new(0),
    });
    let weak = Rc::downgrade(&form);
    backend.connect_selected_notify(move |_| {
        if let Some(form) = weak.upgrade() {
            form.device.set_text("");
            form.dsd.set_selected(0);
            form.sync_dsd();
            form.devices();
        }
    });
    let weak = Rc::downgrade(&form);
    device.connect_changed(move |_| {
        if let Some(form) = weak.upgrade() {
            form.sync_dsd();
        }
    });
    let weak = Rc::downgrade(&form);
    devices.connect_selected_notify(move |picker| {
        let Some(form) = weak.upgrade() else {
            return;
        };
        if form.updating.get() {
            return;
        }
        match picker.selected() {
            0 => form.device.set_text(""),
            n if n != u32::MAX => {
                if let Some(choice) = form.listed.borrow().get(n as usize - 1) {
                    form.device.set_text(&choice.id);
                }
            }
            _ => {}
        }
    });

    let weak_window = window.downgrade();
    close.connect_clicked(move |_| {
        if let Some(window) = weak_window.upgrade() {
            window.close();
        }
    });
    form.sync_dsd();
    form.devices();
    save.connect_clicked(move |button| {
        let values = form.values();
        if !form.available.contains(&values.backend) {
            form.status.set_label("Select an available output backend.");
            return;
        }
        let form = form.clone();
        let button = button.clone();
        button.set_sensitive(false);
        glib::MainContext::default().spawn_local(async move {
            match ask(form.service.clone(), FileRequest::PreferencesSave(values)).await {
                Ok(FileReply::Done) => form
                    .status
                    .set_label("Saved. Restart DeaDBeeF to apply changes."),
                Ok(_) => form
                    .status
                    .set_label("The player did not confirm the save."),
                Err(message) => form.status.set_label(&message),
            }
            button.set_sensitive(true);
        });
    });
    window
}

pub(crate) fn install(
    window: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    notice: &gtk::Label,
) {
    let owner = window.downgrade();
    let notice = notice.downgrade();
    let current = Rc::new(RefCell::new(glib::WeakRef::<gtk::Window>::new()));
    let loading = Rc::new(Cell::new(false));
    chrome::action(window, "preferences", move || {
        if let Some(existing) = current.borrow().upgrade() {
            existing.present();
            return;
        }
        if loading.replace(true) {
            return;
        }
        let current = current.clone();
        let loading = loading.clone();
        let owner = owner.clone();
        let notice = notice.clone();
        let files = service.clone();
        glib::MainContext::default().spawn_local(async move {
            let result = ask(files.clone(), FileRequest::PreferencesLoad).await;
            loading.set(false);
            if let Ok(FileReply::Preferences(snapshot)) = result {
                if let Some(owner) = owner.upgrade() {
                    let dialog = build(&owner, files, snapshot);
                    current.replace(dialog.downgrade());
                    dialog.present();
                }
            } else if let Some(notice) = notice.upgrade() {
                notice.set_label(
                    &result
                        .err()
                        .unwrap_or_else(|| "Preferences are unavailable".into()),
                );
            }
        });
    });
    if let Some(app) = window.application() {
        app.set_accels_for_action("win.preferences", &["<Control>p"]);
    }
}
