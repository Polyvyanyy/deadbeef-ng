//! Editing a profile saves preferences for one exact endpoint; no device is opened here.
use crate::{
    files::{ask, AudioBackend, DeviceProfileSaveEffect, FileControl, FileReply, FileRequest},
    preferences::{heading, note, page, picker, row, scroll_page, selected},
};
use ddb_core::device_profiles::{
    DeviceKey, DeviceProfile, DsdOutputMode, OutputBackend, PeqOrigin, PeqProfile,
    ReplayGainProcessing, ReplayGainProfile, ReplayGainSource, MAX_PRE_ROLL_MS,
};
use gtk::{gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

pub(crate) fn target(backend: AudioBackend, id: &str) -> Option<DeviceKey> {
    let backend = match backend {
        AudioBackend::PipeWire => OutputBackend::PipeWire,
        AudioBackend::Alsa => OutputBackend::Alsa,
        AudioBackend::Auto | AudioBackend::Null => return None,
    };
    DeviceKey::new(backend, id.trim()).ok()
}

const DSD: [(DsdOutputMode, &str); 4] = [
    (DsdOutputMode::Auto, "Auto (software PCM by default)"),
    (DsdOutputMode::Pcm, "Convert DSD to PCM"),
    (DsdOutputMode::Native, "Native DSD"),
    (DsdOutputMode::Dop, "DSD over PCM (DoP)"),
];

const SOURCE: [(ReplayGainSource, &str); 3] = [
    (ReplayGainSource::PlaybackOrder, "By playback order"),
    (ReplayGainSource::Track, "Track"),
    (ReplayGainSource::Album, "Album"),
];

const PROCESSING: [(ReplayGainProcessing, &str); 6] = [
    (ReplayGainProcessing::Disabled, "None"),
    (ReplayGainProcessing::Gain, "Apply gain"),
    (ReplayGainProcessing::PreventClipping, "Prevent clipping using tagged peaks"),
    (ReplayGainProcessing::GainAndPreventClipping, "Apply gain and prevent clipping using tagged peaks"),
    (ReplayGainProcessing::PreventClippingWithLimiter, "Prevent clipping with the rack limiter (tagged peak if absent)"),
    (ReplayGainProcessing::GainAndPreventClippingWithLimiter, "Apply gain with the rack limiter (tagged peak if absent)"),
];

fn spin(value: f64, low: f64, high: f64, step: f64, digits: u32) -> gtk::SpinButton {
    let control = gtk::SpinButton::with_range(low, high, step);
    control.set_digits(digits);
    control.set_numeric(true);
    control.set_value(value);
    control
}

fn profile_saved_message(removes: bool, effect: DeviceProfileSaveEffect) -> String {
    let action = if removes {
        "Profile removed."
    } else {
        "Profile saved."
    };
    let outcome = match effect {
        DeviceProfileSaveEffect::CurrentUnchanged => {
            "The current output already uses these effective settings."
        }
        DeviceProfileSaveEffect::ApplyAfterStop => {
            "With playback stopped, use Apply Saved Output in Sound."
        }
        DeviceProfileSaveEffect::WhenSelected => {
            "This change takes effect when this device is selected. The current output is unchanged."
        }
        DeviceProfileSaveEffect::StoredOnly => {
            "Live application is unavailable for this route. The current output is unchanged."
        }
    };
    format!("{action} {outcome}")
}

struct Editor {
    backend: AudioBackend,
    device: String,
    service: Arc<dyn FileControl>,
    on_saved: Rc<dyn Fn()>,
    dsd: gtk::DropDown,
    transport_note: gtk::Label,
    dop: gtk::CheckButton,
    exact: gtk::CheckButton,
    pre_roll: gtk::SpinButton,
    processing_section: gtk::Box,
    source: gtk::DropDown,
    processing: gtk::DropDown,
    preamp: gtk::SpinButton,
    missing: gtk::SpinButton,
    peq: RefCell<Option<PeqProfile>>,
    peq_note: gtk::Label,
    clear_peq: gtk::Button,
    status: gtk::Label,
    save: gtk::Button,
    remove: gtk::Button,
    body: gtk::Box,
    busy: Cell<bool>,
    exists: Cell<bool>,
    removed: Cell<bool>,
}

impl Editor {
    fn mode(&self) -> DsdOutputMode {
        selected(&DSD, &self.dsd)
    }

    fn transport(&self, reset_confirmation: bool) {
        let dop = self.mode() == DsdOutputMode::Dop;
        if !dop || reset_confirmation {
            self.dop.set_active(false);
        }
        self.dop.set_visible(dop);
        self.transport_note.set_label(match self.mode() {
            DsdOutputMode::Auto => "The default route converts DSD to PCM.",
            DsdOutputMode::Pcm => {
                "DSD is converted to software PCM. A bit-perfect request forbids the conversion."
            }
            DsdOutputMode::Native => {
                "Requires native DSD support from this endpoint. No PCM fallback."
            }
            DsdOutputMode::Dop => "Requires DoP support from this exact endpoint. No PCM fallback.",
        });
    }

    fn update_peq(&self) {
        let peq = self.peq.borrow();
        let description = peq.as_ref().map_or_else(
            || "No parametric equalizer in this profile.".into(),
            |peq| {
                let origin = match peq.origin {
                    PeqOrigin::Manual => "Manual",
                    PeqOrigin::AutoEq => "AutoEq",
                };
                let active = peq.bands.iter().filter(|band| band.enabled).count();
                format!(
                    "{origin}: {active}/{} active filter(s), {:+.1} dB preamp.",
                    peq.bands.len(),
                    peq.preamp_db
                )
            },
        );
        self.peq_note.set_label(&description);
        self.clear_peq.set_sensitive(peq.is_some());
    }

    fn values(&self) -> DeviceProfile {
        self.pre_roll.update();
        self.preamp.update();
        self.missing.update();
        DeviceProfile {
            dsd_mode: self.mode(),
            bit_perfect: self.exact.is_active(),
            pre_roll_ms: self.pre_roll.value_as_int() as u16,
            peq: self.peq.borrow().clone(),
            replaygain: ReplayGainProfile {
                source: selected(&SOURCE, &self.source),
                processing: selected(&PROCESSING, &self.processing),
                preamp_db: self.preamp.value(),
                missing_preamp_db: self.missing.value(),
            },
        }
    }

    fn busy(&self, busy: bool) {
        self.busy.set(busy);
        self.body.set_sensitive(!busy && !self.removed.get());
        self.save.set_sensitive(!busy && !self.removed.get());
        self.remove
            .set_sensitive(!busy && self.exists.get() && !self.removed.get());
    }

    fn save(self: &Rc<Self>) {
        if self.busy.get() || self.removed.get() {
            return;
        }
        let profile = self.values();
        let dop_confirmed = profile.dsd_mode == DsdOutputMode::Dop && self.dop.is_active();
        if profile.dsd_mode == DsdOutputMode::Dop && !dop_confirmed {
            self.status
                .set_label("Confirm DoP support for this exact endpoint before saving.");
            return;
        }
        if let Err(error) = profile.validate() {
            self.status.set_label(&error.to_string());
            return;
        }
        self.submit(
            FileRequest::DeviceProfileSave {
                backend: self.backend,
                device: self.device.clone(),
                profile,
                dop_confirmed,
            },
            false,
        );
    }

    fn submit(self: &Rc<Self>, request: FileRequest, removes: bool) {
        self.busy(true);
        self.status.set_label(if removes {
            "Removing profile…"
        } else {
            "Saving profile…"
        });
        let service = self.service.clone();
        let editor = Rc::downgrade(self);
        let on_saved = self.on_saved.clone();
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(service, request).await;
            // The modal can be closed while the durable save is running.
            // Still invalidate the parent Sound offer on a confirmed change.
            if matches!(&reply, Ok(FileReply::DeviceProfileSaved(_))) {
                on_saved();
            }
            let Some(editor) = editor.upgrade() else {
                return;
            };
            match reply {
                Ok(FileReply::DeviceProfileSaved(effect)) => {
                    editor.exists.set(!removes);
                    editor.removed.set(removes);
                    editor
                        .status
                        .set_label(&profile_saved_message(removes, effect));
                }
                Ok(_) => editor
                    .status
                    .set_label("The player did not confirm the change."),
                Err(reason) => editor.status.set_label(&reason),
            }
            editor.busy(false);
        });
    }

    fn remove(self: &Rc<Self>, owner: &gtk::Window) {
        if self.busy.get() || !self.exists.get() {
            return;
        }
        let confirm = adw::AlertDialog::builder()
            .heading("Remove this device profile?")
            .body("Only this endpoint’s profile and DoP confirmation are removed. Global preferences and other devices are unchanged.")
            .close_response("keep")
            .default_response("keep")
            .build();
        adw::prelude::AlertDialogExt::add_response(&confirm, "keep", "Keep profile");
        adw::prelude::AlertDialogExt::add_response(&confirm, "remove", "Remove profile");
        adw::prelude::AlertDialogExt::set_response_appearance(
            &confirm,
            "remove",
            adw::ResponseAppearance::Destructive,
        );
        let editor = Rc::downgrade(self);
        let owner = owner.clone();
        glib::MainContext::default().spawn_local(async move {
            if adw::prelude::AlertDialogExtManual::choose_future(confirm, &owner).await == "remove"
            {
                if let Some(editor) = editor.upgrade().filter(|editor| !editor.busy.get()) {
                    editor.submit(
                        FileRequest::DeviceProfileRemove {
                            backend: editor.backend,
                            device: editor.device.clone(),
                        },
                        true,
                    );
                }
            }
        });
    }

    fn import(self: &Rc<Self>, owner: &gtk::Window) {
        if self.busy.get() {
            return;
        }
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("Parametric EQ text presets"));
        filter.add_pattern("*.txt");
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        let picker = gtk::FileDialog::builder()
            .title("Import AutoEq parametric preset")
            .modal(true)
            .filters(&filters)
            .default_filter(&filter)
            .build();
        let editor = Rc::downgrade(self);
        let owner = owner.clone();
        glib::MainContext::default().spawn_local(async move {
            let Ok(file) = picker.open_future(Some(&owner)).await else {
                return;
            };
            let Some(current) = editor.upgrade().filter(|editor| !editor.busy.get()) else {
                return;
            };
            let Some(path) = file.path() else {
                current.status.set_label("Choose a local text file.");
                return;
            };
            current.busy(true);
            current.status.set_label("Reading preset…");
            let service = current.service.clone();
            drop(current);
            let reply = ask(service, FileRequest::DeviceProfileImportPeq { path }).await;
            let Some(current) = editor.upgrade() else {
                return;
            };
            match reply {
                Ok(FileReply::DeviceProfilePeq(peq)) => {
                    current.peq.replace(Some(peq));
                    current.update_peq();
                    current
                        .status
                        .set_label("Preset loaded into the draft. Save Profile to keep it.");
                }
                Ok(_) => current
                    .status
                    .set_label("The player did not return a preset."),
                Err(reason) => current.status.set_label(&reason),
            }
            current.busy(false);
        });
    }
}

pub(crate) fn dialog(
    parent: &gtk::Window,
    service: Arc<dyn FileControl>,
    device: (AudioBackend, String),
    profile: DeviceProfile,
    dop_confirmed: bool,
    exists: bool,
    on_saved: impl Fn() + 'static,
) -> crate::overlay_dialog::Sheet {
    let (backend, device) = device;
    let (width, height) = crate::preferences::preference_size(parent);
    let window = crate::overlay_dialog::Sheet::new(
        parent,
        "Device Profile",
        width,
        height,
        false,
    );

    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let body = page();
    body.append(&heading("Profile for this device"));
    let endpoint = match backend {
        AudioBackend::PipeWire => "PipeWire",
        AudioBackend::Alsa => "ALSA",
        _ => "Output",
    };
    let endpoint = note(&format!("{endpoint}: {device}"));
    endpoint.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    endpoint.set_selectable(true);
    body.append(&endpoint);
    body.append(&note("This profile overrides global playback settings only for this exact device ID. Saving or removing it does not select or open the device."));

    let grid = gtk::Grid::builder()
        .column_spacing(16)
        .row_spacing(8)
        .build();
    let dsd = picker(&DSD, profile.dsd_mode);
    let transport_note = note("");
    let dop = gtk::CheckButton::with_label("I verified DoP support on this exact endpoint");
    dop.set_active(exists && dop_confirmed && profile.dsd_mode == DsdOutputMode::Dop);
    let exact = gtk::CheckButton::with_label("Request bit-perfect playback");
    exact.set_active(profile.bit_perfect);
    let exact_note = note("Bypasses PCM processing, including software volume, ReplayGain, PEQ and dither. This does not verify the graph or DAC.");
    let pre_roll = spin(
        f64::from(profile.pre_roll_ms),
        0.0,
        f64::from(MAX_PRE_ROLL_MS),
        1.0,
        0,
    );
    row(&grid, 0, "DSD playback", &dsd);
    grid.attach(&transport_note, 1, 1, 1, 1);
    grid.attach(&dop, 1, 2, 1, 1);
    grid.attach(&exact, 1, 3, 1, 1);
    grid.attach(&exact_note, 1, 4, 1, 1);
    row(&grid, 5, "Pre-roll silence (ms)", &pre_roll);
    grid.attach(
        &note("0 disables start-up silence. Range: 0–1000 ms."),
        1,
        6,
        1,
        1,
    );
    body.append(&grid);

    let processing_section = gtk::Box::new(gtk::Orientation::Vertical, 10);
    processing_section.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    processing_section.append(&heading("ReplayGain"));
    let grid = gtk::Grid::builder()
        .column_spacing(16)
        .row_spacing(8)
        .build();
    let source = picker(&SOURCE, profile.replaygain.source);
    let processing = picker(&PROCESSING, profile.replaygain.processing);
    let preamp = spin(profile.replaygain.preamp_db, -12.0, 12.0, 0.1, 1);
    let missing = spin(profile.replaygain.missing_preamp_db, -12.0, 12.0, 0.1, 1);
    row(&grid, 0, "Source", &source);
    row(&grid, 1, "Processing", &processing);
    row(&grid, 2, "Preamp (dB)", &preamp);
    row(&grid, 3, "Untagged preamp (dB)", &missing);
    processing_section.append(&grid);

    processing_section.append(&heading("Parametric EQ"));
    let peq_note = note("");
    processing_section.append(&peq_note);
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let import = gtk::Button::with_label("Import AutoEq .txt…");
    let clear_peq = gtk::Button::with_label("Clear preset");
    actions.append(&import);
    actions.append(&clear_peq);
    processing_section.append(&actions);
    processing_section.set_sensitive(!profile.bit_perfect);
    body.append(&processing_section);
    let scrolling = scroll_page(&body);
    scrolling.set_vexpand(true);
    root.append(&scrolling);

    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    footer.add_css_class("ddb-status");
    let status = note(if exists {
        "Editing saved profile."
    } else {
        "No profile saved for this device."
    });
    status.set_hexpand(true);
    let remove = gtk::Button::with_label("Remove…");
    remove.set_sensitive(exists);
    let close = gtk::Button::with_label("Close");
    let save = gtk::Button::with_label("Save Profile");
    save.add_css_class("suggested-action");
    footer.append(&status);
    footer.append(&remove);
    footer.append(&close);
    footer.append(&save);
    root.append(&footer);
    window.set_child(Some(&root));

    let editor = Rc::new(Editor {
        backend,
        device,
        service,
        on_saved: Rc::new(on_saved),
        dsd: dsd.clone(),
        transport_note,
        dop,
        exact: exact.clone(),
        pre_roll,
        processing_section,
        source,
        processing,
        preamp,
        missing,
        peq: RefCell::new(profile.peq),
        peq_note,
        clear_peq: clear_peq.clone(),
        status,
        save: save.clone(),
        remove: remove.clone(),
        body,
        busy: Cell::new(false),
        exists: Cell::new(exists),
        removed: Cell::new(false),
    });
    editor.transport(false);
    editor.update_peq();

    let weak_editor = Rc::downgrade(&editor);
    dsd.connect_selected_notify(move |_| {
        if let Some(editor) = weak_editor.upgrade() {
            editor.transport(true);
        }
    });
    let weak_editor = Rc::downgrade(&editor);
    exact.connect_toggled(move |_| {
        if let Some(editor) = weak_editor.upgrade() {
            editor
                .processing_section
                .set_sensitive(!editor.exact.is_active());
        }
    });
    let host_win = window.host_window().unwrap_or_else(|| parent.clone());
    let weak_editor = Rc::downgrade(&editor);
    let weak_host = host_win.downgrade();
    import.connect_clicked(move |_| {
        if let (Some(editor), Some(host)) = (weak_editor.upgrade(), weak_host.upgrade()) {
            editor.import(&host);
        }
    });
    let weak_editor = Rc::downgrade(&editor);
    clear_peq.connect_clicked(move |_| {
        if let Some(editor) = weak_editor.upgrade() {
            editor.peq.replace(None);
            editor.update_peq();
            editor.status.set_label("Preset cleared from the draft.");
        }
    });
    let weak_editor = Rc::downgrade(&editor);
    let weak_host = host_win.downgrade();
    remove.connect_clicked(move |_| {
        if let (Some(editor), Some(host)) = (weak_editor.upgrade(), weak_host.upgrade()) {
            editor.remove(&host);
        }
    });
    let weak_editor = Rc::downgrade(&editor);
    save.connect_clicked(move |_| {
        if let Some(editor) = weak_editor.upgrade() {
            editor.save();
        }
    });
    let weak_window = window.downgrade();
    close.connect_clicked(move |_| {
        if let Some(window) = weak_window.upgrade() {
            window.close();
        }
    });
    let weak_window = window.downgrade();
    window.on_escape(move || {
        if let Some(window) = weak_window.upgrade() {
            window.close();
        }
    });
    window.connect_close_request(move || {
        // The sheet owns the model; widget callbacks only hold weak references.
        let _keep_alive = &editor;
        glib::Propagation::Proceed
    });
    window
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_targets_require_a_stable_explicit_backend_and_id() {
        for id in ["", "Default", "102", "@DEFAULT_AUDIO_SINK@"] {
            assert!(target(AudioBackend::PipeWire, id).is_none());
        }
        assert!(target(AudioBackend::Auto, "node.exact").is_none());
        assert!(target(AudioBackend::Null, "null").is_none());
        assert_eq!(
            target(AudioBackend::PipeWire, "node.exact").unwrap().id(),
            "node.exact"
        );
        assert!(target(AudioBackend::Alsa, "hw:1,0").is_none());
        assert!(target(AudioBackend::Alsa, "hw:CARD=Codec,DEV=0").is_some());
    }

    #[test]
    fn profile_receipt_guidance_depends_on_the_confirmed_runtime_effect() {
        use DeviceProfileSaveEffect::*;
        for removes in [false, true] {
            let prefix = if removes {
                "Profile removed."
            } else {
                "Profile saved."
            };
            let apply = profile_saved_message(removes, ApplyAfterStop);
            assert!(apply.starts_with(prefix));
            assert!(apply.contains("With playback stopped, use Apply Saved Output in Sound."));
            for (effect, wording) in [
                (CurrentUnchanged, "already uses these effective settings"),
                (WhenSelected, "takes effect when this device is selected"),
                (StoredOnly, "Live application is unavailable for this route"),
            ] {
                let non_apply = profile_saved_message(removes, effect);
                assert!(non_apply.starts_with(prefix));
                assert!(non_apply.contains(wording));
                assert!(!non_apply.contains("Apply Saved Output"));
                assert!(!non_apply.to_lowercase().contains("restart"));
            }
        }
    }

    fn descendants<T: IsA<gtk::Widget> + glib::types::StaticType>(widget: &gtk::Widget) -> Vec<T> {
        let mut found = Vec::new();
        let mut child = widget.first_child();
        while let Some(widget) = child {
            child = widget.next_sibling();
            if let Ok(found_widget) = widget.clone().downcast::<T>() {
                found.push(found_widget);
            }
            found.extend(descendants(&widget));
        }
        found
    }

    #[test]
    fn exact_profile_draft_requires_consent_and_sends_only_the_shown_device() {
        if std::env::var_os("DDB_TEST_DEVICE_PROFILE_GTK").is_none() {
            return;
        }
        use std::{
            sync::Mutex,
            time::{Duration, Instant},
        };
        gtk::init().expect("run the profile dialog in private Xvfb");
        #[derive(Default)]
        struct Service(Mutex<Vec<FileRequest>>);
        impl FileControl for Service {
            fn execute(&self, req: FileRequest) -> Result<FileReply, String> {
                let mut requests = self.0.lock().unwrap();
                let reply = match &req {
                    FileRequest::DeviceProfileSave { .. } if requests.is_empty() => FileReply::Done,
                    FileRequest::DeviceProfileSave { profile, .. } if profile.bit_perfect => {
                        FileReply::DeviceProfileSaved(DeviceProfileSaveEffect::StoredOnly)
                    }
                    FileRequest::DeviceProfileSave { .. } => {
                        FileReply::DeviceProfileSaved(DeviceProfileSaveEffect::ApplyAfterStop)
                    }
                    _ => return Err("Unexpected profile fixture request".into()),
                };
                requests.push(req);
                Ok(reply)
            }
        }
        let parent = gtk::Window::new();
        parent.present();
        let service = Arc::new(Service::default());
        let refreshes = Rc::new(Cell::new(0));
        let callback = refreshes.clone();
        let sheet = dialog(
            &parent,
            service.clone(),
            (AudioBackend::Alsa, "hw:CARD=Codec,DEV=2".into()),
            DeviceProfile {
                replaygain: ReplayGainProfile {
                    preamp_db: 2.5,
                    ..ReplayGainProfile::default()
                },
                ..DeviceProfile::default()
            },
            false,
            false,
            move || callback.set(callback.get() + 1),
        );
        let window = sheet.fallback_window().unwrap().clone();
        window.present();
        let get_button = |name| {
            descendants::<gtk::Button>(window.upcast_ref())
                .into_iter()
                .find(|b| b.label().as_deref() == Some(name))
                .unwrap()
        };
        let save = get_button("Save Profile");
        let remove = get_button("Remove…");
        let checks = descendants::<gtk::CheckButton>(window.upcast_ref());
        let consent = &checks[0];
        let bit_perfect = &checks[1];
        let dropdowns = descendants::<gtk::DropDown>(window.upcast_ref());
        let pre_roll = &descendants::<gtk::SpinButton>(window.upcast_ref())[0];
        assert!(!remove.is_sensitive());
        assert!(!consent.is_visible());
        dropdowns[0].set_selected(3);
        assert!(consent.is_visible() && !consent.is_active());
        save.emit_clicked();
        assert!(service.0.lock().unwrap().is_empty());
        consent.set_active(true);
        dropdowns[0].set_selected(2);
        dropdowns[0].set_selected(3);
        assert!(!consent.is_active());
        consent.set_active(true);
        pre_roll.set_value(1000.0);
        bit_perfect.set_active(true);
        assert!(!dropdowns[1].is_sensitive());
        save.emit_clicked();
        let context = glib::MainContext::default();
        let wait = |confirmed: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(4);
            while !confirmed() {
                for _ in 0..16 {
                    if !context.pending() {
                        break;
                    }
                    context.iteration(false);
                }
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let shows = |text: &str| {
            descendants::<gtk::Label>(window.upcast_ref())
                .iter()
                .any(|label| label.label().contains(text))
        };
        wait(&|| save.is_sensitive() && shows("The player did not confirm the change."));
        assert!(!remove.is_sensitive(), "bare Done must not confirm storage");
        assert_eq!(refreshes.get(), 0);
        save.emit_clicked();
        wait(&|| remove.is_sensitive() && shows("Live application is unavailable for this route."));
        assert_eq!(refreshes.get(), 1);
        let saved = service.0.lock().unwrap();
        let [_, FileRequest::DeviceProfileSave {
            backend,
            device,
            profile,
            dop_confirmed,
        }] = saved.as_slice()
        else {
            panic!("unexpected requests: {saved:?}")
        };
        assert_eq!(*backend, AudioBackend::Alsa);
        assert_eq!(device, "hw:CARD=Codec,DEV=2");
        assert_eq!(profile.dsd_mode, DsdOutputMode::Dop);
        assert_eq!(profile.pre_roll_ms, MAX_PRE_ROLL_MS);
        assert_eq!(profile.replaygain.preamp_db, 2.5);
        assert!(profile.bit_perfect && *dop_confirmed);
        drop(saved);

        dropdowns[0].set_selected(1);
        bit_perfect.set_active(false);
        save.emit_clicked();
        wait(&|| shows("With playback stopped, use Apply Saved Output in Sound."));
        assert_eq!(refreshes.get(), 2);
        assert!(remove.is_sensitive());
        assert!(!shows("Restart DeaDBeeF"));
        window.close();
        parent.close();
    }
}
