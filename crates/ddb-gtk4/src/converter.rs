//! WAVE export stages exact tracks and options before an explicit conversion.
use crate::{
    chrome,
    files::{
        ask, ConversionNaming, ConversionOptions, ConversionOutput, ConversionPreset,
        ConversionPresetEdit, ConversionRow, DitherSetting, FileControl, FileReply, FileRequest,
        WavePreset, CONVERSION_CLASSIC_FILENAME_PATTERN, CONVERSION_FILENAME_PATTERN_MAX_BYTES,
    },
};
use ddb_core::{Control, TabSnapshot};
use ddb_plugin_api::{Entry, PlaylistId};
use gtk::{gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    fmt::Write,
    path::PathBuf,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

pub(crate) const MAX_ROWS: usize = 256;
pub(crate) const MARK_ROWS_NOTICE: &str =
    "Mark between 1 and 256 visible playlist tracks to convert.";
// Internal GAction tuple: the active tab, its projection revision, and the
// exact marks in visual order. FileControl already accepts an exact row vector.
pub(crate) type MarkedRows = (u64, u64, Vec<u64>);

const PRESETS: [WavePreset; 5] = [
    WavePreset::Preserve,
    WavePreset::Pcm16,
    WavePreset::Pcm24,
    WavePreset::Pcm32,
    WavePreset::Float32,
];
const DITHER: [DitherSetting; 3] = [
    DitherSetting::Off,
    DitherSetting::Tpdf,
    DitherSetting::NoiseShaped,
];

const PCM_NAMES: [&str; 5] = [
    "Preserve PCM encoding",
    "16-bit PCM",
    "24-bit PCM",
    "32-bit PCM",
    "32-bit float",
];

fn dither_name(dither: DitherSetting) -> &'static str {
    match dither {
        DitherSetting::Off => "Off",
        DitherSetting::Tpdf => "TPDF",
        DitherSetting::NoiseShaped => "Noise shaped",
    }
}

fn integer_preset(preset: WavePreset) -> bool {
    matches!(
        preset,
        WavePreset::Pcm16 | WavePreset::Pcm24 | WavePreset::Pcm32
    )
}

fn preview_text(outputs: &[ConversionOutput]) -> String {
    let mut details = String::new();
    for output in outputs {
        if !details.is_empty() {
            details.push_str("\n\n");
        }
        let _ = write!(
            details,
            "{}\n{} · {} Hz · {} ch · {} frames · {} audio bytes\nDither: {}",
            output.path.display(),
            output.bits.map_or_else(
                || "32-bit float".to_owned(),
                |bits| format!("{bits}-bit PCM")
            ),
            output.rate_hz,
            output.channels,
            output.frames,
            output.pcm_bytes,
            dither_name(output.dither),
        );
    }
    details
}

fn result_text(written: &[PathBuf], failures: &[String], cancelled: bool) -> (String, String) {
    let state = if cancelled {
        "Conversion cancelled."
    } else if failures.is_empty() {
        "Conversion finished."
    } else {
        "Conversion finished with errors."
    };
    let mut details = String::new();
    for path in written {
        let _ = writeln!(details, "Written: {}", path.display());
    }
    for failure in failures {
        let _ = writeln!(details, "Error: {failure}");
    }
    (
        format!(
            "{state} {} WAV {} written.",
            written.len(),
            if written.len() == 1 { "file" } else { "files" },
        ),
        details,
    )
}

enum Phase {
    Editing,
    Choosing,
    Previewing,
    Ready(u64),
    Running(Arc<AtomicBool>),
}

#[derive(Clone, Copy)]
enum PresetCommand {
    Add,
    Edit,
    Copy,
    Remove,
}

struct NamedPresets {
    picker: gtk::DropDown,
    add: gtk::Button,
    edit: gtk::Button,
    copy: gtk::Button,
    remove: gtk::Button,
    status: gtk::Label,
    entries: RefCell<Vec<ConversionPreset>>,
    loaded: Cell<bool>,
    busy: Cell<bool>,
    syncing: Cell<bool>,
}

impl NamedPresets {
    fn selected(&self) -> Option<ConversionPreset> {
        let position = self.picker.selected().checked_sub(1)?;
        self.entries.borrow().get(position as usize).cloned()
    }

    fn refresh(&self, controls_available: bool) {
        let editable = controls_available && self.loaded.get();
        let selected = self.selected();
        let writable = editable
            && selected
                .as_ref()
                .is_some_and(|preset| preset.id != 0 && !preset.readonly);
        self.picker.set_sensitive(editable);
        self.add.set_sensitive(editable);
        self.edit.set_sensitive(writable);
        self.copy.set_sensitive(editable && selected.is_some());
        self.remove.set_sensitive(writable);
    }
}

fn valid_inventory(entries: &[ConversionPreset]) -> bool {
    let mut ids = HashSet::new();
    !entries.is_empty()
        && entries.len() <= 65
        && entries.first().is_some_and(|stock| {
            stock.id == 0 && stock.readonly && stock.preset == WavePreset::Preserve
        })
        && entries.iter().all(|entry| {
            ids.insert(entry.id)
                && (entry.id == 0) == entry.readonly
                && (integer_preset(entry.preset) || entry.dither == DitherSetting::Off)
        })
}

struct Form {
    window: glib::WeakRef<gtk::Window>,
    service: Arc<dyn FileControl>,
    rows: Vec<ConversionRow>,
    folder: RefCell<Option<PathBuf>>,
    phase: RefCell<Phase>,
    options_epoch: Cell<u64>,
    naming_loading: Cell<bool>,
    invalid_saved_pattern: Cell<bool>,
    naming_notice: gtk::Label,
    named: NamedPresets,
    folder_label: gtk::Label,
    browse: gtk::Button,
    preset: gtk::DropDown,
    dither: gtk::DropDown,
    filename: gtk::Entry,
    classic: gtk::Button,
    preserve: gtk::CheckButton,
    preview: gtk::Button,
    convert: gtk::Button,
    cancel: gtk::Button,
    progress: gtk::Spinner,
    status: gtk::Label,
    details: gtk::Label,
}

impl Form {
    fn preset(&self) -> WavePreset {
        PRESETS
            .get(self.preset.selected() as usize)
            .copied()
            .unwrap_or_default()
    }

    fn effective_dither(&self) -> DitherSetting {
        if integer_preset(self.preset()) {
            DITHER
                .get(self.dither.selected() as usize)
                .copied()
                .unwrap_or_default()
        } else {
            DitherSetting::Off
        }
    }

    fn options(&self) -> Option<ConversionOptions> {
        let preset = self.preset();
        let dither = self.effective_dither();
        let pattern = self.filename.text();
        Some(ConversionOptions {
            rows: self.rows.clone(),
            folder: self.folder.borrow().clone()?,
            preset,
            dither,
            filename_pattern: (!pattern.is_empty()).then(|| pattern.to_string()),
            preserve_structure: self.preserve.is_active(),
        })
    }

    fn refresh(&self) {
        let phase = self.phase.borrow();
        let available = !self.named.busy.get() && !self.naming_loading.get();
        let ready = available && matches!(*phase, Phase::Ready(_));
        let editable = available && matches!(*phase, Phase::Editing | Phase::Ready(_));
        self.named.refresh(editable);
        self.browse.set_sensitive(editable);
        self.preset.set_sensitive(editable);
        self.filename.set_sensitive(editable);
        self.classic.set_sensitive(editable);
        self.preserve.set_sensitive(editable);
        self.dither
            .set_sensitive(editable && integer_preset(self.preset()));
        self.preview.set_sensitive(
            editable && !self.invalid_saved_pattern.get() && self.folder.borrow().is_some(),
        );
        self.convert.set_sensitive(ready);
        self.cancel.set_visible(matches!(*phase, Phase::Running(_)));
        self.cancel.set_sensitive(
            matches!(&*phase, Phase::Running(flag) if !flag.load(Ordering::Relaxed)),
        );
        self.progress
            .set_spinning(matches!(*phase, Phase::Previewing | Phase::Running(_)));
    }

    fn release_ticket(&self, ticket: u64) {
        let service = self.service.clone();
        glib::MainContext::default().spawn_local(async move {
            let _ = ask(service, FileRequest::ConverterDiscardPreview { ticket }).await;
        });
    }

    fn discard_ready(&self) {
        let ticket = match *self.phase.borrow() {
            Phase::Ready(ticket) => ticket,
            _ => return,
        };
        self.phase.replace(Phase::Editing);
        self.release_ticket(ticket);
    }

    fn invalidate(&self) {
        self.options_epoch
            .set(self.options_epoch.get().wrapping_add(1));
        self.discard_ready();
        self.details.set_label("");
        self.status.set_label(if self.folder.borrow().is_some() {
            "Preview the output to check what will be written."
        } else {
            "Choose an output folder to continue."
        });
        self.refresh();
    }

    fn set_encoding(&self, preset: WavePreset, dither: DitherSetting) {
        self.preset.set_selected(
            PRESETS
                .iter()
                .position(|&candidate| candidate == preset)
                .unwrap_or(0) as u32,
        );
        self.dither.set_selected(if integer_preset(preset) {
            DITHER
                .iter()
                .position(|&candidate| candidate == dither)
                .unwrap_or(0) as u32
        } else {
            0
        });
    }

    fn choose_named(&self) {
        if self.named.syncing.get() {
            return;
        }
        if let Some(selected) = self.named.selected() {
            self.named.syncing.set(true);
            self.set_encoding(selected.preset, selected.dither);
            self.named.syncing.set(false);
            self.invalidate();
        } else {
            self.refresh();
        }
    }

    fn manual_options_changed(&self) {
        if self.named.syncing.get() {
            return;
        }
        self.named.syncing.set(true);
        if !integer_preset(self.preset()) {
            self.dither.set_selected(0);
        }
        if self.named.selected().is_some_and(|entry| {
            entry.preset != self.preset() || entry.dither != self.effective_dither()
        }) {
            self.named.picker.set_selected(0);
        }
        self.named.syncing.set(false);
        self.invalidate();
    }

    fn accept_inventory(&self, entries: Vec<ConversionPreset>, selected: Option<u64>) -> bool {
        if !valid_inventory(&entries) {
            return false;
        }
        let index = if let Some(id) = selected {
            let Some(index) = entries.iter().position(|entry| entry.id == id) else {
                return false;
            };
            1 + index as u32
        } else {
            0
        };
        let labels = gtk::StringList::new(&["Current settings (custom)"]);
        for entry in &entries {
            labels.append(&entry.name);
        }
        self.named.syncing.set(true);
        self.named.entries.replace(entries);
        self.named.picker.set_model(Some(&labels));
        self.named.picker.set_selected(index);
        self.named.syncing.set(false);
        self.named.loaded.set(true);
        self.choose_named();
        true
    }

    fn naming_notice(&self, message: &str) {
        self.naming_notice.set_visible(!message.is_empty());
        self.naming_notice.set_label(message);
    }

    fn restore_naming(&self, choices: ConversionNaming, problem: Option<String>) {
        self.filename
            .set_text(choices.filename_pattern.as_deref().unwrap_or_default());
        self.preserve.set_active(choices.preserve_structure);
        self.invalid_saved_pattern.set(problem.is_some());
        if let Some(problem) = problem {
            self.naming_notice(&format!(
                "Saved filename format: {problem}. Edit it to preview."
            ));
        } else {
            self.naming_notice("");
        }
        self.refresh();
    }

    fn load_naming(self: &Rc<Self>) {
        self.naming_loading.set(true);
        self.refresh();
        let service = self.service.clone();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = ask(service, FileRequest::ConverterNaming).await;
            let Some(form) = weak.upgrade() else {
                return;
            };
            match result {
                Ok(FileReply::ConverterNaming { choices, problem }) => {
                    form.restore_naming(choices, problem);
                }
                Ok(_) => form.naming_notice("Saved filename choices were not returned."),
                Err(error) => form.naming_notice(&format!(
                    "Saved filename choices could not be loaded: {error}"
                )),
            }
            form.naming_loading.set(false);
            form.refresh();
        });
    }

    fn load_presets(self: &Rc<Self>) {
        self.named.busy.set(true);
        self.named.status.set_label("Loading saved WAVE presets…");
        self.refresh();
        let service = self.service.clone();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = ask(service, FileRequest::ConverterPresets).await;
            let Some(form) = weak.upgrade() else { return; };
            form.named.busy.set(false);
            match result {
                Ok(FileReply::ConverterPresets(entries)) => {
                    if form.accept_inventory(entries, None) {
                        form.named.status.set_label("Saved presets are available. The current format can still be changed manually.");
                    } else {
                        form.named.status.set_label("The player did not return a valid preset list.");
                    }
                }
                Ok(_) => form.named.status.set_label("No saved presets were returned."),
                Err(error) => form.named.status.set_label(&format!("Could not load presets: {error}")),
            }
            form.refresh();
        });
    }

    fn change_presets(self: &Rc<Self>, edit: ConversionPresetEdit) {
        let read_only_change = match &edit {
            ConversionPresetEdit::Update { expected, .. }
            | ConversionPresetEdit::Remove { expected } => expected.id == 0 || expected.readonly,
            _ => false,
        };
        if read_only_change
            || self.named.busy.get()
            || !self.named.loaded.get()
            || !matches!(*self.phase.borrow(), Phase::Editing | Phase::Ready(_))
        {
            return;
        }
        self.named.busy.set(true);
        self.named.status.set_label("Saving preset changes…");
        self.refresh();
        let service = self.service.clone();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = ask(service, FileRequest::ConverterPresetEdit(edit)).await;
            let Some(form) = weak.upgrade() else { return; };
            form.named.busy.set(false);
            match result {
                Ok(FileReply::ConverterPresetsSaved { entries, selected }) => {
                    if form.accept_inventory(entries, Some(selected)) {
                        form.named.status.set_label("Saved presets updated. Preview again before converting.");
                    } else {
                        form.named.status.set_label("Preset change could not be confirmed. Reopen the converter to reload the list.");
                    }
                }
                Ok(_) => form.named.status.set_label("The player did not confirm this preset change."),
                Err(error) => form.named.status.set_label(&format!("Preset was not changed: {error}")),
            }
            form.refresh();
        });
    }

    fn apply_folder(&self, path: PathBuf) {
        self.folder_label.set_label(&path.to_string_lossy());
        self.folder.replace(Some(path));
        self.invalidate();
    }

    fn choose(self: &Rc<Self>) {
        if self.named.busy.get()
            || !matches!(*self.phase.borrow(), Phase::Editing | Phase::Ready(_))
        {
            return;
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        self.invalidate();
        self.phase.replace(Phase::Choosing);
        self.refresh();
        let form = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let picker = gtk::FileDialog::builder()
                .title("Choose WAVE output folder")
                .modal(true)
                .build();
            if let Some(path) = form.folder.borrow().as_ref() {
                picker.set_initial_folder(Some(&gio::File::for_path(path)));
            }
            let chosen = picker.select_folder_future(Some(&window)).await;
            form.phase.replace(Phase::Editing);
            if let Ok(folder) = chosen {
                if let Some(path) = folder.path().filter(|p| p.is_absolute()) {
                    form.apply_folder(path);
                } else {
                    form.status.set_label("Choose a local output folder.");
                }
            }
            form.refresh();
        });
    }

    fn preview(self: &Rc<Self>) {
        if self.named.busy.get()
            || self.naming_loading.get()
            || self.invalid_saved_pattern.get()
            || !matches!(*self.phase.borrow(), Phase::Editing | Phase::Ready(_))
        {
            return;
        }
        let Some(options) = self.options() else {
            return;
        };
        let epoch = self.options_epoch.get();
        self.phase.replace(Phase::Previewing);
        self.details.set_label("");
        self.status
            .set_label("Checking the source and destination…");
        self.refresh();
        let form = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(
                form.service.clone(),
                FileRequest::ConverterPreview(options.clone()),
            )
            .await;
            form.phase.replace(Phase::Editing);
            if !form
                .window
                .upgrade()
                .is_some_and(|window| window.is_visible())
                || form.options_epoch.get() != epoch
                || form.options().as_ref() != Some(&options)
            {
                if let Ok(FileReply::ConverterPreview { ticket, .. }) = reply {
                    form.release_ticket(ticket);
                }
                form.invalidate();
                return;
            }
            match reply {
                Ok(FileReply::ConverterPreview { ticket, outputs })
                    if outputs.len() == form.rows.len() =>
                {
                    form.details.set_label(&preview_text(&outputs));
                    form.status
                        .set_label("Ready. Choose Convert to write the listed WAV files.");
                    form.phase.replace(Phase::Ready(ticket));
                }
                Ok(FileReply::ConverterPreview { ticket, .. }) => {
                    form.release_ticket(ticket);
                    form.status.set_label(
                        "The preview does not cover all selected tracks. Nothing was written.",
                    );
                }
                Ok(_) => form
                    .status
                    .set_label("The player did not return a WAVE preview."),
                Err(message) => form.status.set_label(&message),
            }
            form.refresh();
        });
    }

    fn run(self: &Rc<Self>) {
        if self.named.busy.get() || self.naming_loading.get() || self.invalid_saved_pattern.get() {
            return;
        }
        let Phase::Ready(ticket) = *self.phase.borrow() else {
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.phase.replace(Phase::Running(cancel.clone()));
        self.status.set_label("Writing WAV files…");
        self.refresh();
        let form = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(
                form.service.clone(),
                FileRequest::ConverterRun { ticket, cancel },
            )
            .await;
            form.phase.replace(Phase::Editing);
            match reply {
                Ok(FileReply::ConverterDone {
                    written,
                    failures,
                    cancelled,
                    naming_warning,
                }) => {
                    if let Some(warning) = naming_warning {
                        form.naming_notice(&format!("The WAV files were written, but filename choices were not saved: {warning}"));
                    }
                    let (status, details) = result_text(&written, &failures, cancelled);
                    form.status.set_label(&status);
                    form.details.set_label(&details);
                }
                Ok(_) => {
                    form.status
                        .set_label("The player did not confirm this conversion.");
                    form.details.set_label("");
                }
                Err(message) => {
                    form.status.set_label(&message);
                    form.details.set_label("");
                }
            }
            form.refresh();
        });
    }

    fn request_cancel(&self) -> bool {
        let running = if let Phase::Running(cancel) = &*self.phase.borrow() {
            cancel.store(true, Ordering::Relaxed);
            true
        } else {
            false
        };
        if running {
            self.status
                .set_label("Cancelling… Already completed WAV files will be kept.");
            self.refresh();
        }
        running
    }
}

fn label(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .build()
}

fn preset_dialog(form: &Rc<Form>, command: PresetCommand) {
    if form.named.busy.get()
        || !form.named.loaded.get()
        || !matches!(*form.phase.borrow(), Phase::Editing | Phase::Ready(_))
    {
        return;
    }
    let Some(parent) = form.window.upgrade() else {
        return;
    };
    let expected = form.named.selected();
    if !matches!(command, PresetCommand::Add) && expected.is_none() {
        return;
    }
    if matches!(command, PresetCommand::Edit | PresetCommand::Remove)
        && expected
            .as_ref()
            .is_some_and(|preset| preset.id == 0 || preset.readonly)
    {
        return;
    }
    let taking_name = !matches!(command, PresetCommand::Remove);
    let taking_format = matches!(command, PresetCommand::Add | PresetCommand::Edit);
    let (title, confirmation) = match command {
        PresetCommand::Add => ("Add WAVE Preset", "Add Preset"),
        PresetCommand::Edit => ("Edit WAVE Preset", "Save Preset"),
        PresetCommand::Copy => ("Copy WAVE Preset", "Copy Preset"),
        PresetCommand::Remove => ("Remove WAVE Preset?", "Remove Preset"),
    };
    let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
    body.set_margin_top(12);
    body.set_margin_bottom(12);
    body.set_margin_start(12);
    body.set_margin_end(12);
    let window = gtk::Window::builder()
        .title(title)
        .transient_for(&parent)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(460)
        .child(&body)
        .build();

    let name = gtk::Entry::builder()
        .max_length(129)
        .activates_default(true)
        .hexpand(true)
        .build();
    let format = gtk::DropDown::from_strings(&PCM_NAMES);
    let dither = gtk::DropDown::from_strings(&DITHER.map(dither_name));
    if taking_name {
        let grid = gtk::Grid::builder()
            .row_spacing(8)
            .column_spacing(8)
            .build();
        let caption = label("Display name");
        caption.set_mnemonic_widget(Some(&name));
        grid.attach(&caption, 0, 0, 1, 1);
        grid.attach(&name, 1, 0, 1, 1);
        if let Some(previous) = &expected {
            match command {
                PresetCommand::Edit => name.set_text(&previous.name),
                PresetCommand::Copy if previous.name.len() + 5 <= 128 => {
                    name.set_text(&format!("{} copy", previous.name));
                }
                _ => {}
            }
        }
        if taking_format {
            let (encoding, quantization) = if matches!(command, PresetCommand::Edit) {
                expected
                    .as_ref()
                    .map_or((form.preset(), form.effective_dither()), |previous| {
                        (previous.preset, previous.dither)
                    })
            } else {
                (form.preset(), form.effective_dither())
            };
            format.set_selected(
                PRESETS
                    .iter()
                    .position(|&preset| preset == encoding)
                    .unwrap_or(0) as u32,
            );
            dither.set_selected(
                DITHER
                    .iter()
                    .position(|&setting| setting == quantization)
                    .unwrap_or(0) as u32,
            );
            dither.set_sensitive(integer_preset(encoding));
            let weak = dither.downgrade();
            format.connect_selected_notify(move |format| {
                if let Some(dither) = weak.upgrade() {
                    let integer = PRESETS
                        .get(format.selected() as usize)
                        .is_some_and(|&preset| integer_preset(preset));
                    if !integer {
                        dither.set_selected(0);
                    }
                    dither.set_sensitive(integer);
                }
            });
            for (row, title, picker) in [(1, "WAVE format", &format), (2, "Dither", &dither)] {
                let caption = label(title);
                caption.set_mnemonic_widget(Some(picker));
                grid.attach(&caption, 0, row, 1, 1);
                grid.attach(picker, 1, row, 1, 1);
            }
        }
        body.append(&grid);
        body.append(&label(
            "Use a display name of 1 to 128 bytes without leading or trailing spaces. Saving a preset does not write any audio file.",
        ));
    } else if let Some(previous) = &expected {
        body.append(&label(&format!(
            "Remove “{}” from the saved WAVE presets? No audio files will be deleted.",
            previous.name
        )));
    }

    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    let apply = gtk::Button::with_label(confirmation);
    if taking_name {
        apply.add_css_class("suggested-action");
        apply.set_sensitive(valid_preset_name(&name.text()));
        let weak = apply.downgrade();
        name.connect_changed(move |name| {
            if let Some(apply) = weak.upgrade() {
                apply.set_sensitive(valid_preset_name(&name.text()));
            }
        });
        window.set_default_widget(Some(&apply));
    } else {
        apply.add_css_class("destructive-action");
        window.set_default_widget(Some(&cancel));
    }
    row.append(&cancel);
    row.append(&apply);
    body.append(&row);
    let weak = window.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });

    let keys = gtk::EventControllerKey::new();
    let weak = window.downgrade();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gtk::gdk::Key::Escape {
            if let Some(window) = weak.upgrade() {
                window.close();
            }
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    window.add_controller(keys);
    let weak_form = Rc::downgrade(form);
    let weak = window.downgrade();
    apply.connect_clicked(move |_| {
        let Some(form) = weak_form.upgrade() else {
            return;
        };
        let name = name.text().to_string();
        if taking_name && !valid_preset_name(&name) {
            return;
        }
        let preset = PRESETS
            .get(format.selected() as usize)
            .copied()
            .unwrap_or_default();
        let dither = if integer_preset(preset) {
            DITHER
                .get(dither.selected() as usize)
                .copied()
                .unwrap_or_default()
        } else {
            DitherSetting::Off
        };
        let edit = match (command, expected.clone()) {
            (PresetCommand::Add, _) => ConversionPresetEdit::Add {
                name,
                preset,
                dither,
            },
            (PresetCommand::Edit, Some(expected)) => ConversionPresetEdit::Update {
                expected,
                name,
                preset,
                dither,
            },
            (PresetCommand::Copy, Some(expected)) => ConversionPresetEdit::Copy { expected, name },
            (PresetCommand::Remove, Some(expected)) => ConversionPresetEdit::Remove { expected },
            _ => return,
        };
        form.change_presets(edit);
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    window.present();
}

fn valid_preset_name(name: &str) -> bool {
    !name.is_empty()
        && name == name.trim()
        && name.len() <= 128
        && !name.chars().any(char::is_control)
}

fn dialog(
    owner: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    rows: Vec<ConversionRow>,
    summary: &str,
) -> (gtk::Window, Rc<Form>) {
    let body = gtk::Box::new(gtk::Orientation::Vertical, 10);
    body.set_margin_top(16);
    body.set_margin_bottom(12);
    body.set_margin_start(16);
    body.set_margin_end(16);
    let source = label(summary);
    source.add_css_class("heading");
    body.append(&source);
    let note = label(
        "Export the selected local PCM tracks or CUE ranges as WAV. The source is not modified. Existing files are not overwritten. Native DSD and DoP are not exported.",
    );
    body.append(&note);
    let options = gtk::Grid::builder()
        .row_spacing(8)
        .column_spacing(10)
        .build();
    body.append(&options);

    let folder_label = label("No folder selected");
    folder_label.set_selectable(true);
    folder_label.set_hexpand(true);
    let browse = gtk::Button::with_label("Choose Folder…");
    options.attach(&label("Output folder"), 0, 0, 1, 1);
    options.attach(&folder_label, 1, 0, 1, 1);
    options.attach(&browse, 2, 0, 1, 1);

    let named = NamedPresets {
        picker: gtk::DropDown::from_strings(&["Current settings (custom)"]),
        add: gtk::Button::with_label("Add…"),
        edit: gtk::Button::with_label("Edit…"),
        copy: gtk::Button::with_label("Copy…"),
        remove: gtk::Button::with_label("Remove…"),
        status: label(""),
        entries: RefCell::new(Vec::new()),
        loaded: Cell::new(false),
        busy: Cell::new(false),
        syncing: Cell::new(false),
    };
    named.picker.set_hexpand(true);
    let caption = label("Named preset");
    caption.set_mnemonic_widget(Some(&named.picker));
    options.attach(&caption, 0, 1, 1, 1);
    options.attach(&named.picker, 1, 1, 2, 1);
    let management = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    for button in [&named.add, &named.edit, &named.copy, &named.remove] {
        management.append(button);
    }
    options.attach(&management, 1, 2, 2, 1);
    options.attach(&named.status, 1, 3, 2, 1);

    let preset = gtk::DropDown::from_strings(&PCM_NAMES);
    let dither = gtk::DropDown::from_strings(&DITHER.map(dither_name));
    for (row, title, dropdown) in [(4, "WAVE format", &preset), (5, "Dither", &dither)] {
        let caption = label(title);
        caption.set_mnemonic_widget(Some(dropdown));
        options.attach(&caption, 0, row, 1, 1);
        options.attach(dropdown, 1, row, 2, 1);
    }
    dither.set_tooltip_text(Some(
        "Dither is used only when reducing precision to integer PCM.",
    ));
    let filename = gtk::Entry::builder()
        .hexpand(true)
        .placeholder_text("Automatic (title or filename)")
        .build();
    let classic = gtk::Button::with_label("Use Classic format");
    let caption = label("Filename format");
    caption.set_mnemonic_widget(Some(&filename));
    options.attach(&caption, 0, 6, 1, 1);
    options.attach(&filename, 1, 6, 1, 1);
    options.attach(&classic, 2, 6, 1, 1);
    options.attach(
        &label(&format!(
            "Optional Title Formatting ({CONVERSION_FILENAME_PATTERN_MAX_BYTES} UTF-8 bytes max). It names the file only; .wav is added automatically."
        )),
        1,
        7,
        2,
        1,
    );
    let preserve = gtk::CheckButton::with_label("Preserve folder structure");
    options.attach(&preserve, 1, 8, 2, 1);
    options.attach(
        &label(
            "Keep subfolders below the selected tracks’ common source folder. Preview creates nothing. Filename choices are saved after a successful conversion.",
        ),
        1,
        9,
        2,
        1,
    );
    let naming_notice = label("");
    naming_notice.set_visible(false);
    options.attach(&naming_notice, 1, 10, 2, 1);
    body.append(&label("Preview shows the effective encoding and dither. Audio byte counts do not include headers."));
    let details = label("");
    details.set_selectable(true);
    details.set_yalign(0.0);
    let report = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&details)
        .vexpand(true)
        .min_content_height(96)
        .build();
    let frame = gtk::Frame::builder().child(&report).build();
    body.append(&frame);
    let status = label("");
    let progress = gtk::Spinner::new();
    let status_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    status_row.append(&progress);
    status_row.append(&status);
    body.append(&status_row);

    let close = gtk::Button::with_label("Close");
    let preview = gtk::Button::with_label("Preview");
    let convert = gtk::Button::with_label("Convert");
    convert.add_css_class("suggested-action");
    let cancel = gtk::Button::with_label("Cancel Conversion");
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    buttons.set_halign(gtk::Align::End);
    buttons.set_margin_top(10);
    buttons.set_margin_bottom(10);
    buttons.set_margin_end(16);
    buttons.append(&close);
    buttons.append(&cancel);
    buttons.append(&preview);
    buttons.append(&convert);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.append(
        &gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&body)
            .vexpand(true)
            .build(),
    );
    content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    content.append(&buttons);
    let window = gtk::Window::builder()
        .title("Convert to WAV")
        .transient_for(owner)
        .modal(true)
        .destroy_with_parent(true)
        .default_width(650)
        .default_height(470)
        .child(&content)
        .build();
    let form = Rc::new(Form {
        window: window.downgrade(),
        service,
        rows,
        folder: RefCell::default(),
        phase: RefCell::new(Phase::Editing),
        options_epoch: Cell::new(0),
        naming_loading: Cell::new(false),
        invalid_saved_pattern: Cell::new(false),
        naming_notice,
        named,
        folder_label,
        browse,
        preset,
        dither,
        filename,
        classic,
        preserve,
        preview,
        convert,
        cancel,
        progress,
        status,
        details,
    });

    let weak = Rc::downgrade(&form);
    form.browse.connect_clicked(move |_| {
        if let Some(form) = weak.upgrade() {
            form.choose();
        }
    });
    let weak = Rc::downgrade(&form);
    form.named.picker.connect_selected_notify(move |_| {
        if let Some(form) = weak.upgrade() {
            form.choose_named();
        }
    });
    for (button, command) in [
        (&form.named.add, PresetCommand::Add),
        (&form.named.edit, PresetCommand::Edit),
        (&form.named.copy, PresetCommand::Copy),
        (&form.named.remove, PresetCommand::Remove),
    ] {
        let weak = Rc::downgrade(&form);
        button.connect_clicked(move |_| {
            if let Some(form) = weak.upgrade() {
                preset_dialog(&form, command);
            }
        });
    }
    for dropdown in [&form.preset, &form.dither] {
        let weak = Rc::downgrade(&form);
        dropdown.connect_selected_notify(move |_| {
            if let Some(form) = weak.upgrade() {
                form.manual_options_changed();
            }
        });
    }
    let weak = Rc::downgrade(&form);
    form.filename.connect_changed(move |_| {
        if let Some(form) = weak.upgrade() {
            if form.invalid_saved_pattern.replace(false) {
                form.naming_notice("");
            }
            form.invalidate();
        }
    });
    let weak = Rc::downgrade(&form);
    form.preserve.connect_toggled(move |_| {
        if let Some(form) = weak.upgrade() {
            form.invalidate();
        }
    });
    let input = form.filename.downgrade();
    form.classic.connect_clicked(move |_| {
        if let Some(input) = input.upgrade() {
            input.set_text(CONVERSION_CLASSIC_FILENAME_PATTERN);
        }
    });
    for (button, click) in [
        (&form.preview, Form::preview as fn(&Rc<Form>)),
        (&form.convert, Form::run),
    ] {
        let weak = Rc::downgrade(&form);
        button.connect_clicked(move |_| {
            if let Some(form) = weak.upgrade() {
                click(&form);
            }
        });
    }
    let weak = Rc::downgrade(&form);
    form.cancel.connect_clicked(move |_| {
        if let Some(form) = weak.upgrade() {
            form.request_cancel();
        }
    });

    let active = form.clone();
    window.connect_close_request(move |_| {
        if active.request_cancel() {
            glib::Propagation::Stop
        } else {
            active.discard_ready();
            glib::Propagation::Proceed
        }
    });
    let weak = window.downgrade();
    close.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    let keys = gtk::EventControllerKey::new();
    let weak = window.downgrade();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gtk::gdk::Key::Escape {
            if let Some(window) = weak.upgrade() {
                window.close();
            }
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    window.add_controller(keys);
    form.invalidate();
    (window, form)
}

fn open_dialog(
    owner: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    entries: Vec<Entry>,
) -> gtk::Window {
    let summary = match entries.as_slice() {
        [entry] => {
            let title = entry
                .track
                .tags
                .get("title")
                .and_then(|values| values.first())
                .filter(|title| !title.trim().is_empty())
                .unwrap_or(&entry.track.key.uri);
            format!("Selected track: {title}")
        }
        entries => format!("Selected tracks: {}", entries.len()),
    };
    let rows = entries
        .into_iter()
        .map(|entry| ConversionRow {
            entry: entry.id,
            key: entry.track.key.clone(),
        })
        .collect();
    let (window, form) = dialog(owner, service, rows, &summary);
    window.present();
    form.load_naming();
    form.load_presets();
    window
}

pub(crate) fn resolve_marks(
    tab: &TabSnapshot,
    (id, revision, ids): MarkedRows,
) -> Result<Vec<Entry>, String> {
    if tab.id != PlaylistId(id) || tab.revision != revision {
        return Err(
            "The playlist changed. Select its current rows and open the converter again.".into(),
        );
    }
    if ids.is_empty() || ids.len() > MAX_ROWS {
        return Err(MARK_ROWS_NOTICE.into());
    }
    let wanted: HashSet<_> = ids.iter().copied().collect();
    if wanted.len() != ids.len() {
        return Err("A playlist row was marked more than once.".into());
    }
    let mut selected = HashMap::with_capacity(ids.len());
    for entry in tab
        .entries
        .iter()
        .filter(|entry| wanted.contains(&entry.id.0))
    {
        selected.insert(entry.id.0, entry.clone());
        if selected.len() == ids.len() {
            break;
        }
    }
    ids.into_iter()
        .map(|id| {
            selected
                .remove(&id)
                .ok_or_else(|| "A marked playlist row no longer exists.".into())
        })
        .collect()
}

pub(crate) fn install(
    owner: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    control: Arc<dyn Control>,
    notice: &gtk::Label,
    selected: impl Fn() -> Result<Vec<Entry>, String> + 'static,
) {
    if !service.can_convert() {
        return;
    }
    let selected = Rc::new(selected);
    let classic_selected = selected.clone();
    let classic_window = owner.downgrade();
    let classic_service = service.clone();
    let classic_notice = notice.downgrade();
    chrome::action(owner, "convert-wav-classic", move || {
        let Some(owner) = classic_window.upgrade() else {
            return;
        };
        match classic_selected() {
            Ok(entries) => {
                open_dialog(&owner, classic_service.clone(), entries);
            }
            Err(message) => {
                if let Some(notice) = classic_notice.upgrade() {
                    notice.set_text(&message);
                }
            }
        }
    });
    let window = owner.downgrade();
    let active = RefCell::new(None::<glib::WeakRef<gtk::Window>>);
    let notice = notice.downgrade();
    let open = Rc::new(move |result: Result<Vec<Entry>, String>| {
        let entries = match result {
            Ok(entries) => entries,
            Err(message) => {
                if let Some(notice) = notice.upgrade() {
                    notice.set_label(&message);
                }
                return;
            }
        };
        let Some(owner) = window.upgrade() else {
            return;
        };
        if let Some(previous) = active
            .borrow()
            .as_ref()
            .and_then(glib::WeakRef::upgrade)
            .filter(gtk::prelude::WidgetExt::is_visible)
        {
            previous.present();
            return;
        }
        active.replace(Some(
            crate::release_ui::converter(&owner, service.clone(), entries).downgrade(),
        ));
    });
    let by_marks = open.clone();
    let action = gio::SimpleAction::new(
        "convert-marked",
        Some(glib::VariantTy::new("(ttat)").expect("known GVariant tuple")),
    );
    action.connect_activate(move |_, argument| {
        let Some(marks) = argument.and_then(glib::Variant::get::<MarkedRows>) else {
            return;
        };
        let snapshot = control.snapshot();
        let result = snapshot
            .tabs
            .iter()
            .find(|tab| Some(tab.id) == snapshot.active)
            .ok_or_else(|| "There is no active playlist.".to_owned())
            .and_then(|tab| resolve_marks(tab, marks));
        by_marks(result);
    });
    owner.add_action(&action);
    chrome::action(owner, "convert-selection", move || open(selected()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_plugin_api::{EntryId, Track, TrackKey, TrackRange};
    use std::{
        sync::{atomic::AtomicU64, mpsc},
        time::{Duration, Instant},
    };

    struct ConverterService {
        requests: mpsc::SyncSender<FileRequest>,
        release_preserve: Option<Arc<AtomicBool>>,
        preserve_ticket: AtomicU64,
    }

    impl FileControl for ConverterService {
        fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
            self.requests.try_send(request.clone()).unwrap();
            match request {
                FileRequest::ConverterPresets => Ok(FileReply::ConverterPresets(vec![
                    stock(),
                    fixture_preset(7, "Portable", WavePreset::Pcm16, DitherSetting::Tpdf),
                ])),
                FileRequest::ConverterNaming => Ok(FileReply::ConverterNaming {
                    choices: ConversionNaming {
                        filename_pattern: Some("%title%".into()),
                        preserve_structure: true,
                    },
                    problem: None,
                }),
                FileRequest::ConverterPresetEdit(edit) => {
                    let retained =
                        fixture_preset(7, "Portable", WavePreset::Pcm16, DitherSetting::Tpdf);
                    let (entries, selected) = match edit {
                        ConversionPresetEdit::Add {
                            name,
                            preset,
                            dither,
                        } => (
                            vec![stock(), retained, fixture_preset(8, &name, preset, dither)],
                            8,
                        ),
                        ConversionPresetEdit::Update {
                            expected,
                            name,
                            preset,
                            dither,
                        } if expected.id == 7 && name != "duplicate" => (
                            vec![stock(), fixture_preset(expected.id, &name, preset, dither)],
                            expected.id,
                        ),
                        ConversionPresetEdit::Copy { expected, name } => (
                            vec![
                                stock(),
                                retained,
                                fixture_preset(8, &name, expected.preset, expected.dither),
                            ],
                            8,
                        ),
                        ConversionPresetEdit::Remove { expected }
                            if expected.id != 0 && !expected.readonly =>
                        {
                            (vec![stock()], 0)
                        }
                        _ => return Err("Stale or invalid preset".into()),
                    };
                    Ok(FileReply::ConverterPresetsSaved { entries, selected })
                }
                FileRequest::ConverterDiscardPreview { .. } => Ok(FileReply::Done),
                FileRequest::ConverterPreview(options) => {
                    if options.filename_pattern.as_deref() == Some("%unterminated") {
                        return Err("Invalid filename format: unterminated field".into());
                    }
                    let (mut ticket, bits) = match options.preset {
                        WavePreset::Pcm16 => (1, Some(16)),
                        WavePreset::Float32 => (2, None),
                        _ => return Err("Unsupported fixture option".into()),
                    };
                    if options.preserve_structure {
                        ticket = self.preserve_ticket.fetch_add(1, Ordering::Relaxed);
                        if ticket == 3 {
                            if let Some(release) = &self.release_preserve {
                                let end = Instant::now() + Duration::from_secs(4);
                                while !release.load(Ordering::Acquire) {
                                    if Instant::now() >= end {
                                        return Err("fixture did not release preview".into());
                                    }
                                    std::thread::sleep(Duration::from_millis(3));
                                }
                            }
                        }
                    }
                    Ok(FileReply::ConverterPreview {
                        ticket,
                        outputs: options
                            .rows
                            .iter()
                            .enumerate()
                            .map(|(index, _)| ConversionOutput {
                                path: options.folder.join(
                                    match (options.preserve_structure, index) {
                                        (true, 0) => "A/exact.wav",
                                        (true, _) => "B/exact.wav",
                                        (false, 0) => "exact.wav",
                                        (false, _) => "exact (2).wav",
                                    },
                                ),
                                frames: 24_000,
                                pcm_bytes: 96_000,
                                rate_hz: 48_000,
                                channels: 2,
                                bits,
                                dither: options.dither,
                            })
                            .collect(),
                    })
                }
                FileRequest::ConverterRun { ticket: 2, cancel } => {
                    let deadline = Instant::now() + Duration::from_secs(4);
                    while !cancel.load(Ordering::Relaxed) && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    assert!(cancel.load(Ordering::Relaxed));
                    Ok(FileReply::ConverterDone {
                        written: vec!["/synthetic/outputs/already-written.wav".into()],
                        failures: vec!["A destination was not published.".into()],
                        cancelled: true,
                        naming_warning: None,
                    })
                }
                _ => Err("Unexpected request".into()),
            }
        }
    }

    fn fixture_preset(
        id: u64,
        name: &str,
        preset: WavePreset,
        dither: DitherSetting,
    ) -> ConversionPreset {
        ConversionPreset {
            id,
            name: name.into(),
            preset,
            dither,
            readonly: id == 0,
        }
    }

    fn stock() -> ConversionPreset {
        fixture_preset(
            0,
            "WAVE (preserve PCM)",
            WavePreset::Preserve,
            DitherSetting::Off,
        )
    }

    fn drive(mut ready: impl FnMut() -> bool) {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(6);
        while !ready() {
            while context.pending() {
                context.iteration(false);
            }
            assert!(Instant::now() < deadline, "converter UI did not update");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn expect_discard(requests: &mpsc::Receiver<FileRequest>, expected: u64) {
        let mut discarded = None;
        drive(|| {
            discarded = requests.try_recv().ok();
            discarded.is_some()
        });
        assert!(matches!(
            discarded,
            Some(FileRequest::ConverterDiscardPreview { ticket }) if ticket == expected
        ));
    }

    #[test]
    fn marked_rows_resolve_in_visual_order_and_reject_stale_or_partial_scope() {
        let track = Arc::new(Track {
            key: TrackKey {
                uri: "/synthetic/repeated.flac".into(),
                stream: None,
                range: Default::default(),
            },
            tags: Default::default(),
            sample_rate: None,
            cue: None,
        });
        let tab = TabSnapshot {
            id: PlaylistId(11),
            revision: 30,
            title: "Duplicates".into(),
            entries: [EntryId(7), EntryId(8), EntryId(9)]
                .into_iter()
                .map(|id| Entry {
                    id,
                    track: track.clone(),
                })
                .collect::<Vec<_>>()
                .into(),
            selected: vec![EntryId(8)].into(),
        };
        let wanted: MarkedRows = (11, 30, vec![9, 7]);
        let variant = wanted.to_variant();
        assert_eq!(variant.type_().as_str(), "(ttat)");
        let resolved = resolve_marks(&tab, variant.get::<MarkedRows>().unwrap()).unwrap();
        assert!(resolved
            .iter()
            .map(|entry| entry.id)
            .eq([EntryId(9), EntryId(7)]));
        assert!(Arc::ptr_eq(&resolved[0].track, &resolved[1].track));
        for invalid in [
            (12, 30, vec![9, 7]),
            (11, 29, vec![9, 7]),
            (11, 30, vec![9, 101]),
            (11, 30, vec![7, 7]),
            (11, 30, vec![7; MAX_ROWS + 1]),
            (11, 30, vec![]),
        ] {
            assert!(resolve_marks(&tab, invalid).is_err());
        }
    }

    #[test]
    fn cancelled_report_discloses_only_written_paths_and_errors() {
        let (status, details) = result_text(
            &["/synthetic/outputs/an exact path.wav".into()],
            &["destination changed".into()],
            true,
        );
        assert_eq!(status, "Conversion cancelled. 1 WAV file written.");
        assert_eq!(
            details,
            "Written: /synthetic/outputs/an exact path.wav\nError: destination changed\n"
        );
    }

    #[test]
    fn converter_preset_inventory_requires_stock_and_refuses_invalid_dither() {
        assert!(valid_inventory(&[stock()]));
        assert!(!valid_inventory(&[stock(), stock()]));
        assert!(!valid_inventory(&[fixture_preset(
            3,
            "Wrong",
            WavePreset::Float32,
            DitherSetting::Off
        )]));
        assert!(!valid_inventory(&[
            stock(),
            fixture_preset(1, "Wrong", WavePreset::Preserve, DitherSetting::Tpdf)
        ]));
        assert!(!valid_preset_name(" "));
        assert!(!valid_preset_name("name\nother"));
        assert!(!valid_preset_name(&"é".repeat(65)));
        assert!(valid_preset_name("Studio export"));
    }

    #[test]
    fn converter_presets_gtk_preserve_working_options_and_invalidate_only_changed_preview() {
        if std::env::var("DDB_TEST_CONVERTER_PRESETS_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let app = gtk::Application::builder()
            .application_id("io.github.deadbeef_rs.converter_presets_test")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let owner = gtk::ApplicationWindow::new(&app);
        let (sender, requests) = mpsc::sync_channel(12);
        let row = ConversionRow {
            entry: EntryId(4),
            key: TrackKey {
                uri: "/synthetic/a.flac".into(),
                stream: None,
                range: Default::default(),
            },
        };
        let (window, form) = dialog(
            &owner,
            Arc::new(ConverterService {
                requests: sender,
                release_preserve: None,
                preserve_ticket: AtomicU64::new(3),
            }),
            vec![row],
            "Selected track: Fixture",
        );
        window.present();
        form.apply_folder("/synthetic/out".into());
        form.load_naming();
        drive(|| !form.naming_loading.get());
        assert!(matches!(
            requests.try_recv(),
            Ok(FileRequest::ConverterNaming)
        ));
        assert_eq!(form.filename.text(), "%title%");
        assert!(form.preserve.is_active());

        form.restore_naming(
            ConversionNaming {
                filename_pattern: Some("%unterminated".into()),
                preserve_structure: true,
            },
            Some("invalid fixture pattern".into()),
        );
        assert_eq!(form.filename.text(), "%unterminated");
        assert!(form
            .naming_notice
            .text()
            .contains("invalid fixture pattern"));
        assert!(!form.preview.is_sensitive());
        form.preview.emit_clicked();
        assert!(requests.try_recv().is_err());
        form.filename.set_text("");
        form.preserve.set_active(false);
        assert!(form.preview.is_sensitive());

        form.preset.set_selected(4);
        form.load_presets();
        drive(|| form.named.loaded.get());
        assert!(matches!(
            requests.try_recv(),
            Ok(FileRequest::ConverterPresets)
        ));
        assert_eq!(form.preset(), WavePreset::Float32);
        assert!(form.named.selected().is_none());

        form.named.picker.set_selected(2);
        assert_eq!(form.preset(), WavePreset::Pcm16);
        assert_eq!(form.effective_dither(), DitherSetting::Tpdf);
        form.preview.emit_clicked();
        drive(|| form.convert.is_sensitive());
        assert!(
            matches!(requests.try_recv(), Ok(FileRequest::ConverterPreview(options))
            if options.preset == WavePreset::Pcm16 && options.dither == DitherSetting::Tpdf)
        );
        let expected = form.named.selected().unwrap();
        form.change_presets(ConversionPresetEdit::Update {
            expected: expected.clone(),
            name: "duplicate".into(),
            preset: WavePreset::Pcm24,
            dither: DitherSetting::Off,
        });
        drive(|| !form.named.busy.get());
        assert!(
            matches!(requests.try_recv(), Ok(FileRequest::ConverterPresetEdit(ConversionPresetEdit::Update { expected: sent, .. })) if sent == expected)
        );
        assert_eq!(form.named.selected(), Some(expected));
        assert!(form.convert.is_sensitive());

        form.named.picker.set_selected(1);
        assert!(!form.convert.is_sensitive());
        assert_eq!(form.preset(), WavePreset::Preserve);
        assert_eq!(form.dither.selected(), 0);
        assert!(!form.named.edit.is_sensitive() && !form.named.remove.is_sensitive());
        assert!(form.named.copy.is_sensitive());
        expect_discard(&requests, 1);
        assert!(
            requests.try_recv().is_err(),
            "selection must not write an output"
        );
        form.change_presets(ConversionPresetEdit::Remove { expected: stock() });
        assert!(
            requests.try_recv().is_err(),
            "stock is protected before the app call"
        );

        form.change_presets(ConversionPresetEdit::Copy {
            expected: stock(),
            name: "Working copy".into(),
        });
        drive(|| form.named.selected().is_some_and(|entry| entry.id == 8));
        assert!(
            matches!(requests.try_recv(), Ok(FileRequest::ConverterPresetEdit(ConversionPresetEdit::Copy { expected, .. })) if expected.id == 0)
        );
        assert!(form.named.remove.is_sensitive());
        form.change_presets(ConversionPresetEdit::Remove {
            expected: form.named.selected().unwrap(),
        });
        drive(|| form.named.selected().is_some_and(|entry| entry.id == 0));
        assert!(
            matches!(requests.try_recv(), Ok(FileRequest::ConverterPresetEdit(ConversionPresetEdit::Remove { expected })) if expected.id == 8)
        );
        assert!(!form.convert.is_sensitive());
        window.close();
    }

    #[test]
    fn actual_dialog_guards_preview_identity_effective_dither_and_cancel() {
        if std::env::var("DDB_TEST_CONVERTER_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let app = gtk::Application::builder()
            .application_id("io.github.deadbeef_rs.converter_test")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let owner = gtk::ApplicationWindow::new(&app);
        let (sender, requests) = mpsc::sync_channel(8);
        let exact = ConversionRow {
            entry: EntryId(28),
            key: TrackKey {
                uri: "/synthetic/disc.wav".into(),
                stream: None,
                range: TrackRange::new(48_000, Some(72_000)).unwrap(),
            },
        };
        let sibling = ConversionRow {
            entry: EntryId(43),
            key: TrackKey {
                range: TrackRange::new(72_000, Some(96_000)).unwrap(),
                ..exact.key.clone()
            },
        };
        let rows = vec![exact, sibling];
        let folder = PathBuf::from("/synthetic/outputs");
        let release_preserve = Arc::new(AtomicBool::new(false));
        let (window, form) = dialog(
            &owner,
            Arc::new(ConverterService {
                requests: sender,
                release_preserve: Some(release_preserve.clone()),
                preserve_ticket: AtomicU64::new(3),
            }),
            rows.clone(),
            "Selected tracks: 2",
        );
        window.present();
        assert!(!form.preview.is_sensitive());
        assert!(!form.convert.is_sensitive());
        assert!(!form.dither.is_sensitive());
        assert!(!form.preserve.is_active());
        form.convert.emit_clicked();
        assert!(requests.try_recv().is_err());

        form.apply_folder(folder.clone());
        form.preset.set_selected(1);
        form.dither.set_selected(2);
        assert!(form.dither.is_sensitive());
        assert!(form.preview.is_sensitive());
        assert!(requests.try_recv().is_err());
        form.preview.emit_clicked();
        drive(|| form.convert.is_sensitive());
        assert!(form.details.text().contains("/synthetic/outputs/exact.wav"));
        assert!(form
            .details
            .text()
            .contains("/synthetic/outputs/exact (2).wav"));
        assert!(form.details.text().contains("48000 Hz"));
        assert!(form.details.text().contains("Dither: Noise shaped"));
        assert!(matches!(
            requests.try_recv(),
            Ok(FileRequest::ConverterPreview(options))
            if options.folder == folder
                && options.rows == rows
                && options.preset == WavePreset::Pcm16
                && options.dither == DitherSetting::NoiseShaped
                && options.filename_pattern.is_none()
                && !options.preserve_structure
        ));
        assert!(requests.try_recv().is_err());

        // The explicit Classic choice edits the pattern and revokes the old preview.
        form.classic.emit_clicked();
        assert_eq!(form.filename.text(), CONVERSION_CLASSIC_FILENAME_PATTERN);
        assert!(!form.convert.is_sensitive());
        expect_discard(&requests, 1);
        form.filename.set_text("%unterminated");
        form.preview.emit_clicked();
        drive(|| form.status.text().starts_with("Invalid filename format"));
        assert!(!form.convert.is_sensitive());
        assert!(matches!(
            requests.try_recv(),
            Ok(FileRequest::ConverterPreview(options))
                if options.filename_pattern.as_deref() == Some("%unterminated")
        ));
        form.filename.set_text("%title%");
        form.preset.set_selected(4);
        assert!(!form.dither.is_sensitive());
        assert!(!form.convert.is_sensitive());
        form.convert.emit_clicked();
        assert!(requests.try_recv().is_err());
        form.preview.emit_clicked();
        drive(|| form.convert.is_sensitive());
        assert!(form.details.text().contains("32-bit float"));
        assert!(form.details.text().contains("Dither: Off"));
        assert!(matches!(
            requests.try_recv(),
            Ok(FileRequest::ConverterPreview(options))
            if options.folder == folder
                && options.rows == rows
                && options.preset == WavePreset::Float32
                && options.dither == DitherSetting::Off
                && options.filename_pattern.as_deref() == Some("%title%")
        ));
        form.preserve.set_active(true);
        assert!(!form.convert.is_sensitive() && form.details.text().is_empty());
        expect_discard(&requests, 2);
        form.convert.emit_clicked();
        assert!(requests.try_recv().is_err());

        form.preview.emit_clicked();
        let mut request = None;
        drive(|| {
            request = requests.try_recv().ok();
            request.is_some()
        });
        assert!(matches!(
            request,
            Some(FileRequest::ConverterPreview(options))
                if options.preserve_structure
                    && options.filename_pattern.as_deref() == Some("%title%")
                    && options.rows == rows
        ));
        assert!(!form.preserve.is_sensitive());
        // A delayed result must not be armed even after programmatic edits
        // return every control to the original value.
        form.preserve.set_active(false);
        form.preserve.set_active(true);
        release_preserve.store(true, Ordering::Release);
        expect_discard(&requests, 3);
        assert!(!form.convert.is_sensitive() && form.details.text().is_empty());
        form.convert.emit_clicked();
        assert!(requests.try_recv().is_err());

        form.preview.emit_clicked();
        drive(|| form.convert.is_sensitive());
        assert!(matches!(
            requests.try_recv(),
            Ok(FileRequest::ConverterPreview(options)) if options.preserve_structure
        ));
        assert!(form
            .details
            .text()
            .contains("/synthetic/outputs/A/exact.wav"));
        assert!(form
            .details
            .text()
            .contains("/synthetic/outputs/B/exact.wav"));
        assert!(!form.details.text().contains("exact (2).wav"));

        form.preserve.set_active(false);
        expect_discard(&requests, 4);
        form.preview.emit_clicked();
        drive(|| form.convert.is_sensitive());
        assert!(matches!(
            requests.try_recv(),
            Ok(FileRequest::ConverterPreview(options)) if !options.preserve_structure
        ));
        assert!(form
            .details
            .text()
            .contains("/synthetic/outputs/exact (2).wav"));

        form.convert.emit_clicked();
        drive(|| form.cancel.is_visible() && form.cancel.is_sensitive());
        form.cancel.emit_clicked();
        drive(|| form.status.text().starts_with("Conversion cancelled."));
        assert!(form
            .details
            .text()
            .contains("Written: /synthetic/outputs/already-written.wav"));
        assert!(form
            .details
            .text()
            .contains("Error: A destination was not published."));
        assert!(matches!(
            requests.try_recv(),
            Ok(FileRequest::ConverterRun { ticket: 2, cancel }) if cancel.load(Ordering::Relaxed)
        ));
        assert!(!form.convert.is_sensitive());
        assert!(requests.try_recv().is_err());
        window.close();
    }
}
