//! Named snapshots of saved DSP configuration, separate from editable drafts.
use super::DspPage;
use crate::files::DspPresetApplyEffect;
use crate::{
    files::{ask, DspPresetInfo, FileReply, FileRequest},
    preferences::{heading, note, page, preference_size, row, scroll_page},
};
use gtk::{glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    rc::{Rc, Weak},
};

const MAX_PRESETS: usize = 32;
const MAX_NAME_BYTES: usize = 96;

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && name == name.trim()
        && !name.chars().any(char::is_control)
}

fn valid_inventory(entries: &[DspPresetInfo]) -> bool {
    let mut names = HashSet::new();
    entries.len() <= MAX_PRESETS
        && entries.iter().all(|entry| {
            entry.generation != 0
                && valid_name(&entry.name)
                && names.insert(entry.name.to_lowercase())
        })
}

struct Manager {
    page: Weak<DspPage>,
    window: glib::WeakRef<gtk::Window>,
    entries: RefCell<Vec<DspPresetInfo>>,
    loaded: Cell<bool>,
    busy: Cell<bool>,
    picker: gtk::DropDown,
    apply: gtk::Button,
    add: gtk::Button,
    replace: gtk::Button,
    remove: gtk::Button,
    reload: gtk::Button,
    new_name: gtk::Entry,
    status: gtk::Label,
}

#[derive(Clone, Copy)]
enum SelectionAction {
    Apply,
    Replace,
    Remove,
}

impl SelectionAction {
    fn request(self, preset: DspPresetInfo) -> FileRequest {
        let DspPresetInfo { name, generation } = preset;
        match self {
            Self::Apply => FileRequest::DspPresetApply { name, generation },
            Self::Replace => FileRequest::DspPresetSaveCurrent {
                name,
                replace: Some(generation),
            },
            Self::Remove => FileRequest::DspPresetRemove { name, generation },
        }
    }

    fn confirmation(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Apply => (
                "Apply this saved DSP preset?",
                "Replace the saved rack, global Graphic EQ, FIR and BS2B settings. Unsaved edits to those fields in this window will be discarded. Per-track EQ, the device profile, dither and other tabs stay unchanged. The result will show how to use the saved preset.",
                "Apply",
            ),
            Self::Replace => (
                "Replace this DSP preset?",
                "Overwrite this preset with the already saved DSP settings. Unsaved edits in Preferences are not included.",
                "Replace",
            ),
            Self::Remove => (
                "Delete this DSP preset?",
                "This deletes the preset only. Saved playback settings and impulse WAV files are unchanged.",
                "Delete",
            ),
        }
    }
}

impl Manager {
    fn selected(&self) -> Option<DspPresetInfo> {
        self.entries
            .borrow()
            .get(self.picker.selected() as usize)
            .cloned()
    }

    fn accept_inventory(&self, entries: Vec<DspPresetInfo>, preferred: Option<&str>) -> bool {
        if !valid_inventory(&entries) {
            return false;
        }
        let index = preferred.and_then(|name| entries.iter().position(|entry| entry.name == name));
        let labels = gtk::StringList::new(&[]);
        for entry in &entries {
            labels.append(&entry.name);
        }
        self.entries.replace(entries);
        self.picker.set_model(Some(&labels));
        self.picker.set_selected(index.unwrap_or(0) as u32);
        self.loaded.set(true);
        self.sync();
        true
    }

    fn sync(&self) {
        let idle = !self.busy.get();
        let selected = idle && self.loaded.get() && self.selected().is_some();
        let room = idle && self.loaded.get() && self.entries.borrow().len() < MAX_PRESETS;
        self.picker.set_sensitive(selected);
        self.apply.set_sensitive(selected);
        self.replace.set_sensitive(selected);
        self.remove.set_sensitive(selected);
        self.add.set_sensitive(room);
        self.new_name.set_sensitive(room);
        self.reload.set_sensitive(idle);
    }

    fn add_current(self: &Rc<Self>) {
        if self.busy.get() || !self.loaded.get() || self.entries.borrow().len() >= MAX_PRESETS {
            return;
        }
        let name = self.new_name.text().to_string();
        if !valid_name(&name) {
            self.status.set_label("Enter a nonempty preset name up to 96 bytes, without outer spaces or control characters.");
            self.new_name.grab_focus();
            return;
        }
        let folded = name.to_lowercase();
        if self
            .entries
            .borrow()
            .iter()
            .any(|entry| entry.name.to_lowercase() == folded)
        {
            self.status.set_label("That preset already exists. Choose a new name or explicitly replace the selected preset.");
            return;
        }
        self.request(FileRequest::DspPresetSaveCurrent {
            name,
            replace: None,
        });
    }

    fn confirm(self: &Rc<Self>, action: SelectionAction) {
        if self.busy.get() {
            return;
        }
        let (Some(preset), Some(owner)) = (self.selected(), self.window.upgrade()) else {
            return;
        };
        let (message, explanation, affirmative) = action.confirmation();
        let detail = format!("“{}”\n\n{explanation}", preset.name);
        let confirm = adw::AlertDialog::builder()
            .heading(message)
            .body(detail)
            .close_response("cancel")
            .default_response("cancel")
            .build();
        adw::prelude::AlertDialogExt::add_response(&confirm, "cancel", "Cancel");
        adw::prelude::AlertDialogExt::add_response(&confirm, "confirm", affirmative);
        if matches!(action, SelectionAction::Remove) {
            adw::prelude::AlertDialogExt::set_response_appearance(
                &confirm,
                "confirm",
                adw::ResponseAppearance::Destructive,
            );
        }
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            if adw::prelude::AlertDialogExtManual::choose_future(confirm, &owner).await == "confirm"
            {
                if let Some(manager) = weak.upgrade() {
                    // Apply/Replace/Delete are bound to the actual row shown
                    // by this confirmation, not a later picker selection.
                    manager.request(action.request(preset));
                }
            }
        });
    }

    fn request(self: &Rc<Self>, request: FileRequest) {
        let Some(page) = self.page.upgrade() else {
            return;
        };
        let applying = matches!(&request, FileRequest::DspPresetApply { .. });
        if applying && page.loading() {
            self.status
                .set_label("Wait for the FIR impulse check before applying another preset.");
            return;
        }
        if self.busy.replace(true) {
            return;
        }
        let preferred = match &request {
            FileRequest::DspPresetSaveCurrent { name, .. } => Some(name.clone()),
            _ => self.selected().map(|entry| entry.name),
        };
        let adding = matches!(
            &request,
            FileRequest::DspPresetSaveCurrent { replace: None, .. }
        );
        let listing = matches!(&request, FileRequest::DspPresetsList);
        let removing = matches!(&request, FileRequest::DspPresetRemove { .. });
        self.status.set_label("Working…");
        self.sync();
        let service = page.service.clone();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = ask(service, request).await;
            // Application already persisted an accepted Apply. Update the
            // originating Preferences draft even if its modal no longer exists.
            if let (true, Ok(FileReply::DspPresetApplied { settings, .. })) = (applying, &result) {
                page.load_preset(settings.clone());
                page.refresh_saved_output();
            }
            let Some(manager) = weak.upgrade() else {
                return;
            };
            manager.busy.set(false);
            match result {
                Ok(FileReply::DspPresets(entries)) if !applying => {
                    if manager.accept_inventory(entries, preferred.as_deref()) {
                        if adding {
                            manager.new_name.set_text("");
                        }
                        manager.status.set_label(if removing {
                            "Preset deleted. Playback settings were not changed."
                        } else if listing {
                            if manager.entries.borrow().is_empty() {
                                "No saved DSP presets yet."
                            } else {
                                ""
                            }
                        } else {
                            "Saved DSP settings stored in the preset."
                        });
                    } else {
                        manager
                            .status
                            .set_label("The player did not return a valid DSP preset list.");
                    }
                }
                Ok(FileReply::DspPresetApplied { effect, .. }) if applying => {
                    manager.status.set_label(match effect {
                        DspPresetApplyEffect::ApplyAfterStop => "Preset saved. With playback stopped, use Apply Saved Output in Sound.",
                        DspPresetApplyEffect::CurrentUnchanged => "This preset matches the selected output settings.",
                        DspPresetApplyEffect::StoredOnly => "Preset saved. It cannot be applied to the current output in this session.",
                    });
                }
                Ok(_) => manager
                    .status
                    .set_label("The player did not confirm this preset action."),
                Err(error) => manager.status.set_label(&error),
            }
            manager.sync();
        });
    }
}

pub(super) fn manager(owner: &gtk::Window, dsp: &Rc<DspPage>) -> crate::overlay_dialog::Sheet {
    build(owner, dsp).0
}

fn build(
    owner: &gtk::Window,
    dsp: &Rc<DspPage>,
) -> (crate::overlay_dialog::Sheet, Rc<Manager>) {
    let (width, height) = preference_size(owner);
    let sheet = crate::overlay_dialog::Sheet::new(
        owner,
        "DSP Rack Presets",
        width.min(620),
        height.min(430),
        false,
    );
    let host_win = sheet.host_window().unwrap_or_else(|| owner.clone());
    let body = page();
    body.append(&heading("Named DSP presets"));
    body.append(&note("Presets contain the saved rack order, global Graphic EQ, FIR impulse reference and BS2B. Per-track EQ, device PEQ, dither and output settings are not stored in a preset."));
    let picker = gtk::DropDown::from_strings(&[]);
    let choices = gtk::Grid::builder().column_spacing(12).build();
    row(&choices, 0, "Saved preset", &picker);
    body.append(&choices);
    let [apply, replace, remove, reload] =
        ["Apply…", "Replace Selected…", "Delete…", "Reload"].map(gtk::Button::with_label);
    let tools = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .column_spacing(6)
        .row_spacing(6)
        .max_children_per_line(4)
        .build();
    for button in [&apply, &replace, &remove, &reload] {
        tools.insert(button, -1);
    }
    body.append(&tools);
    body.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    body.append(&note("Save Current takes a snapshot of settings already saved in Preferences. Save any edits in Preferences first if you want to include them."));
    let new_name = gtk::Entry::builder()
        .placeholder_text("New preset name")
        .build();
    let grid = gtk::Grid::builder().column_spacing(12).build();
    row(&grid, 0, "New name", &new_name);
    let add = gtk::Button::with_label("Save Current");
    grid.attach(&add, 2, 0, 1, 1);
    body.append(&grid);
    let status = note("");
    status.set_selectable(true);
    status.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    body.append(&status);
    let close = gtk::Button::with_label("Close");
    close.add_css_class("ddb-pill-btn");
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    footer.set_halign(gtk::Align::End);
    footer.set_margin_bottom(12);
    footer.set_margin_end(18);
    footer.append(&close);
    let scroll = scroll_page(&body);
    scroll.set_vexpand(true);
    let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
    root.append(&scroll);
    root.append(&footer);
    sheet.set_child(Some(&root));

    let manager = Rc::new(Manager {
        page: Rc::downgrade(dsp),
        window: host_win.downgrade(),
        entries: RefCell::default(),
        loaded: Cell::new(false),
        busy: Cell::new(false),
        picker: picker.clone(),
        apply: apply.clone(),
        add: add.clone(),
        replace: replace.clone(),
        remove: remove.clone(),
        reload: reload.clone(),
        new_name: new_name.clone(),
        status,
    });
    let weak = Rc::downgrade(&manager);
    picker.connect_selected_notify(move |_| {
        if let Some(manager) = weak.upgrade() {
            manager.sync();
        }
    });
    let weak = Rc::downgrade(&manager);
    add.connect_clicked(move |_| {
        if let Some(manager) = weak.upgrade() {
            manager.add_current();
        }
    });
    for (button, action) in [
        (&apply, SelectionAction::Apply),
        (&replace, SelectionAction::Replace),
        (&remove, SelectionAction::Remove),
    ] {
        let weak = Rc::downgrade(&manager);
        button.connect_clicked(move |_| {
            if let Some(manager) = weak.upgrade() {
                manager.confirm(action);
            }
        });
    }
    let weak = Rc::downgrade(&manager);
    reload.connect_clicked(move |_| {
        if let Some(manager) = weak.upgrade() {
            manager.request(FileRequest::DspPresetsList);
        }
    });
    let weak = sheet.downgrade();
    close.connect_clicked(move |_| {
        if let Some(sheet) = weak.upgrade() {
            sheet.close();
        }
    });
    let active = manager.clone();
    sheet.connect_close_request(move || {
        if active.busy.get() {
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    let weak = sheet.downgrade();
    sheet.on_escape(move || {
        if let Some(sheet) = weak.upgrade() {
            sheet.close();
        }
    });
    manager.request(FileRequest::DspPresetsList);
    (sheet, manager)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::{
        Bs2bSetting, DitherSetting, DspFirInfo, DspRackSetting, DspRackStage, DspSettings,
        FileControl,
    };
    use std::{
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    fn preset(name: &str, generation: u64) -> DspPresetInfo {
        DspPresetInfo {
            name: name.into(),
            generation,
        }
    }

    #[test]
    fn preset_names_are_bounded_and_unicode_case_unique() {
        assert!(valid_name(&"é".repeat(48)));
        for name in ["", " Café", "Rack ", "A\nB", &"é".repeat(49)] {
            assert!(!valid_name(name), "{name:?}");
        }
        assert!(valid_inventory(&[preset("Étage", 1), preset("Other", 2)]));
        assert!(!valid_inventory(&[preset("Étage", 1), preset("étage", 2)]));
        assert!(!valid_inventory(&[preset("Unknown generation", 0)]));
    }

    #[test]
    fn rack_preset_dialog_rebinds_dsp_without_reverting_dither_draft() {
        if std::env::var("DDB_TEST_DSP_PRESETS_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();

        #[derive(Default)]
        struct Service(Mutex<Vec<FileRequest>>);

        impl FileControl for Service {
            fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
                self.0.lock().unwrap().push(request.clone());
                match request {
                    FileRequest::DspPresetsList => {
                        Ok(FileReply::DspPresets(vec![preset("Étage", 7)]))
                    }
                    FileRequest::DspPresetSaveCurrent {
                        name,
                        replace: None,
                    } => Ok(FileReply::DspPresets(vec![
                        preset("Étage", 7),
                        preset(&name, 8),
                    ])),
                    FileRequest::DspPresetApply {
                        name,
                        generation: 7,
                    } if name == "Étage" => Ok(FileReply::DspPresetApplied {
                        settings: DspSettings {
                            rack: DspRackSetting::Custom(vec![
                                DspRackStage::Fir,
                                DspRackStage::GraphicEq,
                            ]),
                            bs2b: Bs2bSetting::JanMeier,
                            fir_wav: Some("/synthetic/impulse.wav".into()),
                            dither: DitherSetting::Off,
                        },
                        effect: DspPresetApplyEffect::ApplyAfterStop,
                    }),
                    FileRequest::DspInspectFir(path)
                        if path == std::path::Path::new("/synthetic/impulse.wav") =>
                    {
                        Ok(FileReply::DspFir(DspFirInfo {
                            rate_hz: 48_000,
                            channels: 1,
                            frames: 64,
                        }))
                    }
                    FileRequest::DspPresetSaveCurrent {
                        replace: Some(7), ..
                    } => Err("The selected preset changed. Reload the list.".into()),
                    _ => Err("Unexpected request".into()),
                }
            }
        }

        fn settle(mut ready: impl FnMut() -> bool) {
            let context = glib::MainContext::default();
            let deadline = Instant::now() + Duration::from_secs(6);
            while !ready() {
                for _ in 0..16 {
                    if !context.pending() {
                        break;
                    }
                    context.iteration(false);
                }
                assert!(
                    Instant::now() < deadline,
                    "DSP presets dialog did not settle"
                );
                std::thread::sleep(Duration::from_millis(4));
            }
        }

        let owner = gtk::Window::new();
        let service = Arc::new(Service::default());
        let page = DspPage::new(&owner, service.clone(), &DspSettings::default());
        page.dither.set_selected(2);
        owner.set_child(Some(&page.widget));
        owner.present();
        let (dialog, manager) = build(&owner, &page);
        dialog.present();
        settle(|| manager.add.is_sensitive());
        manager.new_name.set_text("étage");
        manager.add.emit_clicked();
        assert!(manager.status.label().contains("already exists"));
        assert_eq!(service.0.lock().unwrap().len(), 1);

        manager.new_name.set_text("My chain");
        manager.add.emit_clicked();
        settle(|| {
            manager
                .selected()
                .is_some_and(|entry| entry.name == "My chain")
        });
        assert!(matches!(
            &service.0.lock().unwrap()[1],
            FileRequest::DspPresetSaveCurrent { name, replace: None } if name == "My chain"
        ));
        assert!(matches!(page.values().rack, DspRackSetting::Automatic));

        manager.picker.set_selected(0);
        let shown = manager.selected().unwrap();
        manager.request(SelectionAction::Apply.request(shown.clone()));
        settle(|| !manager.busy.get() && !page.loading());
        assert_eq!(
            page.values(),
            DspSettings {
                rack: DspRackSetting::Custom(vec![DspRackStage::Fir, DspRackStage::GraphicEq]),
                bs2b: Bs2bSetting::JanMeier,
                fir_wav: Some("/synthetic/impulse.wav".into()),
                dither: DitherSetting::NoiseShaped,
            }
        );
        assert_eq!(page.details.label(), "48000 Hz · mono · 64 frames");
        assert!(manager.status.label().contains("Apply Saved Output"));
        assert!(page.save_problem().is_none());

        manager.request(SelectionAction::Replace.request(shown.clone()));
        settle(|| !manager.busy.get());
        assert!(manager.status.label().contains("changed"));
        assert_eq!(manager.selected(), Some(shown));
        assert_eq!(manager.entries.borrow().len(), 2);
        dialog.close();
        owner.close();
    }
}
