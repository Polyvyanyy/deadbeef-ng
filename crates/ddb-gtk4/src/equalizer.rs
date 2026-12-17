//! The global graphic equalizer edits the live service, never audio buffers.
use crate::{
    appearance::palette::{BarsSurface, LiveBars, EQ_BAR_CLASS},
    chrome,
    files::{ask, EqualizerDelivery, FileControl, FileReply, FileRequest},
};
use ddb_core::track_eq::{
    GlobalSuperEq, SuperEqPreset, SUPER_EQ_BANDS, SUPER_EQ_BAND_HZ, SUPER_EQ_GAIN_MAX_DB,
    SUPER_EQ_GAIN_MIN_DB,
};
use gtk::{gdk, gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

const DEBOUNCE: Duration = Duration::from_millis(180);

#[derive(Clone)]
pub(crate) struct Launcher {
    service: Arc<dyn FileControl>,
    current: Rc<glib::WeakRef<gtk::Window>>,
    bars_palette: LiveBars,
}

impl Launcher {
    pub(crate) fn show(&self, parent: &gtk::Window) {
        if let Some(window) = self.current.upgrade() {
            window.set_transient_for(Some(parent));
            window.set_modal(parent.is_modal());
            window.present();
            return;
        }
        let (window, editor) = Editor::build(parent, self.service.clone(), &self.bars_palette);
        self.current.set(Some(&window));
        window.present();
        editor.load();
    }
}

pub(crate) fn install(
    window: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    bars_palette: LiveBars,
) -> Launcher {
    let launcher = Launcher {
        service,
        current: Rc::new(glib::WeakRef::new()),
        bars_palette,
    };
    let callback = launcher.clone();
    let parent = window.downgrade();
    chrome::action(window, "equalizer", move || {
        if let Some(parent) = parent.upgrade() {
            callback.show(parent.upcast_ref());
        }
    });
    launcher
}

#[derive(Clone, Copy)]
enum PresetAction {
    Import,
    Export,
}

fn delivery_message(delivery: EqualizerDelivery) -> &'static str {
    match delivery {
        EqualizerDelivery::Staged => {
            "Saved. The change is staged for upcoming eligible PCM blocks."
        }
        EqualizerDelivery::Bypassed => "Saved. The current playback path bypasses the equalizer.",
        EqualizerDelivery::NextStream => {
            "Saved for the next eligible PCM stream. The current stream was not reopened."
        }
        EqualizerDelivery::Pending => "Saved. Live application has not yet been confirmed.",
    }
}

struct Editor {
    window: glib::WeakRef<gtk::Window>,
    service: Arc<dyn FileControl>,
    controls: gtk::Box,
    enabled: gtk::CheckButton,
    preamp: gtk::Scale,
    bands: [gtk::Scale; SUPER_EQ_BANDS],
    feedback: gtk::Label,
    preview_text: gtk::Label,
    apply_preview: gtk::Button,
    import: gtk::Button,
    export: gtk::Button,
    retry: gtk::Button,
    discard: gtk::Button,
    applying_values: Cell<bool>,
    saved: Cell<Option<GlobalSuperEq>>,
    queued: Cell<Option<GlobalSuperEq>>,
    saving: Cell<bool>,
    closing: Cell<bool>,
    delay: RefCell<Option<glib::SourceId>>,
    file_active: Cell<bool>,
    preview: Cell<Option<SuperEqPreset>>,
}

impl Drop for Editor {
    fn drop(&mut self) {
        if let Some(delay) = self.delay.take() {
            delay.remove();
        }
    }
}

fn gain_control(parent: &gtk::Box, label: &str, accessible: &str) -> gtk::Scale {
    let column = gtk::Box::new(gtk::Orientation::Vertical, 3);
    column.set_hexpand(true);
    let scale = gtk::Scale::with_range(
        gtk::Orientation::Vertical,
        SUPER_EQ_GAIN_MIN_DB,
        SUPER_EQ_GAIN_MAX_DB,
        0.5,
    );
    scale.add_css_class(EQ_BAR_CLASS);
    scale.set_vexpand(true);
    scale.set_size_request(32, 154);
    scale.set_inverted(true);
    scale.set_draw_value(false);
    scale.set_digits(6);
    scale.add_mark(0.0, gtk::PositionType::Left, None);
    scale.update_property(&[gtk::accessible::Property::Label(accessible)]);
    let value = gtk::Label::new(Some("0.0"));
    value.add_css_class("numeric");
    value.set_width_chars(6);
    let caption = gtk::Label::new(Some(label));
    caption.set_tooltip_text(Some(accessible));
    caption.add_css_class("dim-label");
    let weak = value.downgrade();
    scale.connect_value_changed(move |scale| {
        if let Some(value) = weak.upgrade() {
            value.set_label(&format!("{:+.1}", scale.value()));
        }
    });
    column.append(&scale);
    column.append(&value);
    column.append(&caption);
    parent.append(&column);
    scale
}

fn hz_caption(hz: u32) -> String {
    if hz < 1000 {
        return hz.to_string();
    }
    let rounded = format!("{:.2}", f64::from(hz) / 1000.0);
    format!("{}k", rounded.trim_end_matches('0').trim_end_matches('.'))
}

impl Editor {
    fn build(
        parent: &gtk::Window,
        service: Arc<dyn FileControl>,
        bars_palette: &LiveBars,
    ) -> (gtk::Window, Rc<Self>) {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        bars_palette.mount(&root, BarsSurface::GraphicEqualizer);
        root.set_margin_top(12);
        root.set_margin_bottom(12);
        root.set_margin_start(12);
        root.set_margin_end(12);
        let window = gtk::Window::builder()
            .title("Equalizer")
            .transient_for(parent)
            .destroy_with_parent(true)
            .modal(parent.is_modal())
            .default_width(1010)
            .default_height(355)
            .child(&root)
            .build();
        let controls = gtk::Box::new(gtk::Orientation::Vertical, 8);
        controls.set_vexpand(true);
        controls.set_sensitive(false);
        let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let enabled = gtk::CheckButton::with_label("Enable graphic equalizer");
        let zero_all = gtk::Button::with_label("Zero All");
        let zero_preamp = gtk::Button::with_label("Zero Preamp");
        let zero_bands = gtk::Button::with_label("Zero Bands");
        toolbar.append(&enabled);
        toolbar.append(&zero_all);
        toolbar.append(&zero_preamp);
        toolbar.append(&zero_bands);

        let rail = gtk::Box::new(gtk::Orientation::Horizontal, 3);
        rail.set_vexpand(true);
        let preamp = gain_control(&rail, "Preamp", "Preamp gain (dB)");
        rail.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        let bands = SUPER_EQ_BAND_HZ
            .map(|hz| gain_control(&rail, &hz_caption(hz), &format!("{hz} Hz gain (dB)")));
        let scrolled = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .min_content_height(220)
            .vexpand(true)
            .child(&rail)
            .build();

        let files = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let import = gtk::Button::with_label("Load .ddbeq / .feq…");
        let export = gtk::Button::with_label("Save New .ddbeq…");
        let apply_preview = gtk::Button::with_label("Apply Imported Preset");
        apply_preview.set_sensitive(false);
        files.append(&import);
        files.append(&export);
        files.append(&apply_preview);
        let preview_text = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .visible(false)
            .build();
        preview_text.add_css_class("dim-label");
        controls.append(&toolbar);
        controls.append(&scrolled);
        controls.append(&files);
        controls.append(&preview_text);
        root.append(&controls);

        let help = gtk::Label::builder()
            .label("Changes save automatically. Per-track settings take precedence. Native DSD, DoP and bit-perfect playback bypass PCM effects.")
            .xalign(0.0)
            .wrap(true)
            .build();
        help.add_css_class("dim-label");
        let feedback = gtk::Label::builder()
            .label("Loading equalizer settings…")
            .xalign(0.0)
            .wrap(true)
            .build();
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        actions.set_halign(gtk::Align::End);
        let retry = gtk::Button::with_label("Retry Save");
        let discard = gtk::Button::with_label("Discard Unsaved Edits");
        let close = gtk::Button::with_label("Close");
        retry.set_visible(false);
        discard.set_visible(false);
        actions.append(&retry);
        actions.append(&discard);
        actions.append(&close);
        root.append(&help);
        root.append(&feedback);
        root.append(&actions);

        let editor = Rc::new(Self {
            window: window.downgrade(),
            service,
            controls,
            enabled,
            preamp,
            bands,
            feedback,
            preview_text,
            apply_preview,
            import,
            export,
            retry,
            discard,
            applying_values: Cell::new(false),
            saved: Cell::new(None),
            queued: Cell::new(None),
            saving: Cell::new(false),
            closing: Cell::new(false),
            delay: RefCell::new(None),
            file_active: Cell::new(false),
            preview: Cell::new(None),
        });
        let owner = editor.clone();
        window.connect_close_request(move |_| owner.close_requested());
        let keys = gtk::EventControllerKey::new();
        let weak = window.downgrade();
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape {
                if let Some(window) = weak.upgrade() {
                    window.close();
                }
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        window.add_controller(keys);
        let weak = window.downgrade();
        close.connect_clicked(move |_| {
            if let Some(window) = weak.upgrade() {
                window.close();
            }
        });

        for scale in editor.bands.iter().chain(std::iter::once(&editor.preamp)) {
            let weak = Rc::downgrade(&editor);
            scale.connect_value_changed(move |_| {
                if let Some(editor) = weak.upgrade() {
                    editor.edit();
                }
            });
        }
        let weak = Rc::downgrade(&editor);
        editor.enabled.connect_toggled(move |_| {
            if let Some(editor) = weak.upgrade() {
                editor.edit();
            }
        });
        for (button, bands, preamp) in [
            (zero_all, true, true),
            (zero_preamp, false, true),
            (zero_bands, true, false),
        ] {
            let weak = Rc::downgrade(&editor);
            button.connect_clicked(move |_| {
                if let Some(editor) = weak.upgrade() {
                    editor.zero(bands, preamp);
                }
            });
        }
        for (button, action) in [
            (&editor.import, PresetAction::Import),
            (&editor.export, PresetAction::Export),
        ] {
            let weak = Rc::downgrade(&editor);
            button.connect_clicked(move |_| {
                if let Some(editor) = weak.upgrade() {
                    editor.choose(action);
                }
            });
        }
        let weak = Rc::downgrade(&editor);
        editor.apply_preview.connect_clicked(move |_| {
            if let Some(editor) = weak.upgrade() {
                editor.apply_import();
            }
        });
        let weak = Rc::downgrade(&editor);
        editor.retry.connect_clicked(move |_| {
            if let Some(editor) = weak.upgrade() {
                editor.edit();
                editor.cancel_delay();
                editor.flush();
            }
        });
        let weak = Rc::downgrade(&editor);
        editor.discard.connect_clicked(move |_| {
            if let Some(editor) = weak.upgrade().filter(|editor| !editor.saving.get()) {
                editor.cancel_delay();
                editor.queued.take();
                if let Some(window) = editor.window.upgrade() {
                    window.destroy();
                }
            }
        });
        (window, editor)
    }

    fn status(&self, text: &str, error: bool) {
        if error {
            self.feedback.add_css_class("error");
        } else {
            self.feedback.remove_css_class("error");
        }
        self.feedback.set_label(text);
    }

    fn load(self: &Rc<Self>) {
        let service = self.service.clone();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = ask(service, FileRequest::GlobalEqualizerLoad).await;
            let Some(editor) = weak.upgrade() else {
                return;
            };
            match result {
                Ok(FileReply::GlobalEqualizer(values)) => {
                    editor.saved.set(Some(values));
                    editor.applying_values.set(true);
                    editor.enabled.set_active(values.enabled);
                    editor.set_preset(values.preset);
                    editor.applying_values.set(false);
                    editor.controls.set_sensitive(true);
                    editor.status("Equalizer settings loaded.", false);
                }
                Ok(_) => editor.status("The equalizer service returned an unexpected reply.", true),
                Err(error) => {
                    editor.status(&format!("Could not load the equalizer: {error}"), true)
                }
            }
        });
    }

    fn values(&self) -> Result<GlobalSuperEq, String> {
        let preset = SuperEqPreset::new(
            std::array::from_fn(|index| self.bands[index].value()),
            self.preamp.value(),
        )
        .map_err(|error| error.to_string())?;
        Ok(GlobalSuperEq {
            enabled: self.enabled.is_active(),
            preset,
        })
    }

    fn set_preset(&self, preset: SuperEqPreset) {
        let previous = self.applying_values.replace(true);
        for (scale, gain) in self.bands.iter().zip(preset.bands_db()) {
            scale.set_value(*gain);
        }
        self.preamp.set_value(preset.preamp_db());
        self.applying_values.set(previous);
    }

    fn zero(self: &Rc<Self>, bands: bool, preamp: bool) {
        let Ok(values) = self.values() else {
            return;
        };
        let values = SuperEqPreset::new(
            if bands {
                [0.0; SUPER_EQ_BANDS]
            } else {
                *values.preset.bands_db()
            },
            if preamp {
                0.0
            } else {
                values.preset.preamp_db()
            },
        );
        if let Ok(preset) = values {
            self.set_preset(preset);
            self.edit();
        }
    }

    fn cancel_delay(&self) {
        if let Some(delay) = self.delay.take() {
            delay.remove();
        }
    }

    fn edit(self: &Rc<Self>) {
        if self.applying_values.get() || self.saved.get().is_none() || self.closing.get() {
            return;
        }
        let values = match self.values() {
            Ok(values) => values,
            Err(error) => {
                self.status(&error, true);
                return;
            }
        };
        self.queued.set(Some(values));
        self.retry.set_visible(false);
        self.discard.set_visible(false);
        self.cancel_delay();
        if !self.saving.get() && self.saved.get() == Some(values) {
            self.queued.take();
            self.status("No unsaved changes.", false);
            return;
        }
        self.status("Saving equalizer settings…", false);
        let weak = Rc::downgrade(self);
        self.delay
            .replace(Some(glib::timeout_add_local_once(DEBOUNCE, move || {
                if let Some(editor) = weak.upgrade() {
                    editor.delay.take();
                    editor.flush();
                }
            })));
    }

    fn flush(self: &Rc<Self>) {
        if self.saving.get() || self.delay.borrow().is_some() {
            return;
        }
        let Some(values) = self
            .queued
            .take()
            .filter(|values| self.saved.get() != Some(*values))
        else {
            if self.closing.get() {
                if let Some(window) = self.window.upgrade() {
                    window.destroy();
                }
            } else if self.feedback.label() == "Saving equalizer settings…" {
                self.status("No unsaved changes.", false);
            }
            return;
        };
        self.saving.set(true);
        let service = self.service.clone();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = ask(service, FileRequest::GlobalEqualizerSave(values)).await;
            let Some(editor) = weak.upgrade() else {
                return;
            };
            editor.saving.set(false);
            if let Ok(FileReply::GlobalEqualizerSaved(delivery)) = &result {
                editor.saved.set(Some(values));
                if editor.queued.get().is_none_or(|next| next == values) {
                    editor.status(delivery_message(*delivery), false);
                }
            } else if editor.queued.get().is_none() {
                editor.closing.set(false);
                editor.controls.set_sensitive(true);
                editor.retry.set_visible(true);
                editor.discard.set_visible(true);
                let error = result
                    .err()
                    .unwrap_or_else(|| "Unexpected equalizer save reply.".into());
                editor.status(
                    &format!("Equalizer changes were not confirmed saved: {error}"),
                    true,
                );
            }
            editor.flush();
        });
    }

    fn close_requested(self: &Rc<Self>) -> glib::Propagation {
        let saved = self.saved.get();
        if saved.is_none() || !self.saving.get() && self.values().ok() == saved {
            self.cancel_delay();
            self.queued.take();
            return glib::Propagation::Proceed;
        }
        let Ok(values) = self.values() else {
            self.status("Enter valid equalizer gains before closing.", true);
            return glib::Propagation::Stop;
        };
        self.closing.set(true);
        self.controls.set_sensitive(false);
        self.queued.set(Some(values));
        self.cancel_delay();
        self.flush();
        glib::Propagation::Stop
    }

    fn set_file_active(&self, busy: bool) {
        self.file_active.set(busy);
        self.import.set_sensitive(!busy);
        self.export.set_sensitive(!busy);
        self.apply_preview
            .set_sensitive(!busy && self.preview.get().is_some());
    }

    fn choose(self: &Rc<Self>, action: PresetAction) {
        if self.saved.get().is_none() || self.closing.get() || self.file_active.get() {
            return;
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        self.set_file_active(true);
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let dialog = gtk::FileDialog::builder().modal(true).build();
            let filter = gtk::FileFilter::new();
            match action {
                PresetAction::Import => {
                    dialog.set_title("Load Graphic Equalizer Preset");
                    filter.set_name(Some("Equalizer presets (.ddbeq, .feq)"));
                    filter.add_suffix("ddbeq");
                    filter.add_suffix("feq");
                }
                PresetAction::Export => {
                    dialog.set_title("Save New Graphic Equalizer Preset");
                    dialog.set_initial_name(Some("equalizer.ddbeq"));
                    filter.set_name(Some("DeaDBeeF preset (.ddbeq)"));
                    filter.add_suffix("ddbeq");
                }
            }
            let filters = gio::ListStore::new::<gtk::FileFilter>();
            filters.append(&filter);
            dialog.set_filters(Some(&filters));
            dialog.set_default_filter(Some(&filter));
            let choice = match action {
                PresetAction::Import => dialog.open_future(Some(&window)).await,
                PresetAction::Export => dialog.save_future(Some(&window)).await,
            };
            let Some(editor) = weak.upgrade() else {
                return;
            };
            if editor.closing.get() {
                return;
            }
            if let Ok(file) = choice {
                if let Some(path) = file.path() {
                    editor.preset_path(path, action);
                    return;
                }
                editor.status("Choose a local equalizer preset path.", true);
            }
            editor.set_file_active(false);
        });
    }

    fn preset_path(self: &Rc<Self>, path: PathBuf, action: PresetAction) {
        let chosen_name = path.file_name().map_or_else(
            || "Preset".into(),
            |name| name.to_string_lossy().into_owned(),
        );
        let request = match action {
            PresetAction::Import => FileRequest::GlobalEqualizerImport(path),
            PresetAction::Export => {
                if !path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("ddbeq"))
                {
                    self.status("Choose a new filename ending in .ddbeq. Existing files will not be overwritten.", true);
                    self.set_file_active(false);
                    return;
                }
                let Ok(values) = self.values() else {
                    self.status("Enter valid equalizer gains before exporting.", true);
                    self.set_file_active(false);
                    return;
                };
                FileRequest::GlobalEqualizerExport {
                    path,
                    preset: values.preset,
                }
            }
        };
        self.set_file_active(true);
        let service = self.service.clone();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = ask(service, request).await;
            let Some(editor) = weak.upgrade().filter(|editor| !editor.closing.get()) else { return; };
            match (action, result) {
                (PresetAction::Import, Ok(FileReply::GlobalEqualizerPreset(preset))) => {
                    editor.preview.set(Some(preset));
                    editor.preview_text.set_visible(true);
                    editor.preview_text.set_label(&format!(
                        "{chosen_name}: preamp {:+.1} dB, {} nonzero bands. Nothing has been applied.",
                        preset.preamp_db(),
                        preset.bands_db().iter().filter(|&&gain| gain != 0.0).count(),
                    ));
                }
                (PresetAction::Export, Ok(FileReply::Done)) => editor.status("New .ddbeq preset saved.", false),
                (_, Err(error)) => editor.status(&format!("Preset operation failed: {error}"), true),
                _ => editor.status("The equalizer service returned an unexpected preset reply.", true),
            }
            editor.set_file_active(false);
        });
    }

    fn apply_import(self: &Rc<Self>) {
        if self.file_active.get() || self.closing.get() {
            return;
        }
        if let Some(preset) = self.preview.take() {
            self.set_preset(preset);
            self.preview_text.set_visible(false);
            self.apply_preview.set_sensitive(false);
            self.edit();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{
            atomic::{AtomicBool, Ordering},
            Mutex,
        },
        time::Instant,
    };

    #[derive(Default)]
    struct Probe {
        configuration: Mutex<GlobalSuperEq>,
        saves: Mutex<Vec<GlobalSuperEq>>,
        exports: Mutex<Vec<(PathBuf, SuperEqPreset)>>,
        block_next: AtomicBool,
        release: AtomicBool,
        reject_next: AtomicBool,
    }

    impl FileControl for Probe {
        fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
            match request {
                FileRequest::GlobalEqualizerLoad => Ok(FileReply::GlobalEqualizer(
                    *self.configuration.lock().unwrap(),
                )),
                FileRequest::GlobalEqualizerSave(values) => {
                    self.saves.lock().unwrap().push(values);
                    if self.block_next.swap(false, Ordering::AcqRel) {
                        let until = Instant::now() + Duration::from_secs(6);
                        while !self.release.load(Ordering::Acquire) {
                            if Instant::now() > until {
                                return Err("fixture did not release pending save".into());
                            }
                            std::thread::sleep(Duration::from_millis(2));
                        }
                    }
                    if self.reject_next.swap(false, Ordering::AcqRel) {
                        return Err("fixture rejected saving this revision".into());
                    }
                    *self.configuration.lock().unwrap() = values;
                    Ok(FileReply::GlobalEqualizerSaved(EqualizerDelivery::Staged))
                }
                FileRequest::GlobalEqualizerImport(path)
                    if path.as_path() == std::path::Path::new("/synthetic/curved.feq") =>
                {
                    let mut gains = [0.0; SUPER_EQ_BANDS];
                    gains[4] = 4.0;
                    Ok(FileReply::GlobalEqualizerPreset(
                        SuperEqPreset::new(gains, 0.0).unwrap(),
                    ))
                }
                FileRequest::GlobalEqualizerExport { path, preset } => {
                    self.exports.lock().unwrap().push((path, preset));
                    Ok(FileReply::Done)
                }
                _ => Err("unexpected test service operation".into()),
            }
        }
    }

    fn await_gtk(mut ready: impl FnMut() -> bool) {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(8);
        while !ready() {
            for _ in 0..32 {
                if !context.pending() {
                    break;
                }
                context.iteration(false);
            }
            assert!(Instant::now() < deadline, "equalizer state did not settle");
            std::thread::sleep(Duration::from_millis(3));
        }
    }

    #[test]
    fn global_equalizer_labels_and_delivery_are_truthful() {
        assert_eq!(hz_caption(55), "55");
        assert_eq!(hz_caption(1200), "1.2k");
        assert_eq!(hz_caption(20_000), "20k");
        assert!(delivery_message(EqualizerDelivery::Staged).contains("staged"));
        assert!(delivery_message(EqualizerDelivery::Bypassed).contains("bypasses"));
        assert!(delivery_message(EqualizerDelivery::NextStream).contains("not reopened"));
        assert!(delivery_message(EqualizerDelivery::Pending).contains("not yet been confirmed"));
    }

    #[test]
    fn global_equalizer_gtk_applies_only_explicit_edits_and_serializes_live_delivery() {
        if std::env::var("DDB_TEST_EQUALIZER_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let service = Arc::new(Probe::default());
        let parent = gtk::Window::new();
        let player_root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let appearance = crate::appearance::decorate(&player_root, Default::default());
        parent.set_child(Some(&player_root));
        parent.present();
        let (window, editor) = Editor::build(&parent, service.clone(), &appearance.bars());
        window.present();
        editor.load();
        await_gtk(|| editor.controls.is_sensitive());
        assert_eq!(editor.bands.len(), 18);
        assert!(service.saves.lock().unwrap().is_empty());
        assert_eq!(editor.values().unwrap(), GlobalSuperEq::default());

        editor.preset_path("/synthetic/curved.feq".into(), PresetAction::Import);
        await_gtk(|| editor.apply_preview.is_sensitive());
        assert!(editor
            .preview_text
            .label()
            .contains("Nothing has been applied"));
        assert_eq!(editor.bands[4].value(), 0.0);
        assert!(service.saves.lock().unwrap().is_empty());
        editor.apply_preview.emit_clicked();
        await_gtk(|| editor.saved.get().unwrap().preset.bands_db()[4] == 4.0);
        assert!(!editor.saved.get().unwrap().enabled);
        assert_eq!(service.saves.lock().unwrap().len(), 1);

        service.block_next.store(true, Ordering::Release);
        editor.enabled.set_active(true);
        editor.preamp.set_value(-2.0);
        await_gtk(|| service.saves.lock().unwrap().len() == 2);
        editor.preamp.set_value(-6.0);
        editor.bands[4].set_value(-3.0);
        editor.bands[7].set_value(5.0);
        assert_eq!(service.saves.lock().unwrap().len(), 2);
        service.release.store(true, Ordering::Release);
        await_gtk(|| editor.saved.get().unwrap().preset.bands_db()[7] == 5.0);
        assert_eq!(service.saves.lock().unwrap().len(), 3);
        assert_eq!(editor.saved.get().unwrap().preset.preamp_db(), -6.0);
        assert!(editor.feedback.label().contains("staged"));
        let colors_mounted = || {
            window
                .child()
                .unwrap()
                .css_classes()
                .iter()
                .any(|class| class.starts_with("ddb-bars-palette-"))
        };
        let before_colors = editor.values().unwrap();
        let saved_colors =
            crate::files::PlaybackBarsPalette::parse_pair("#20e980", "#2c0751").unwrap();
        assert!(!colors_mounted());
        appearance.saved(crate::files::AppearanceSettings {
            bar_palette: saved_colors,
            ..Default::default()
        });
        assert!(colors_mounted());
        assert_eq!(editor.values().unwrap(), before_colors);
        assert_eq!(service.saves.lock().unwrap().len(), 3);
        appearance.saved(Default::default());
        assert!(!colors_mounted());
        assert_eq!(editor.values().unwrap(), before_colors);

        editor.preset_path("/synthetic/new.ddbeq".into(), PresetAction::Export);
        await_gtk(|| !editor.file_active.get());
        assert_eq!(
            service.exports.lock().unwrap()[0].1,
            editor.saved.get().unwrap().preset
        );
        assert_eq!(service.saves.lock().unwrap().len(), 3);

        service.reject_next.store(true, Ordering::Release);
        editor.zero(true, false);
        await_gtk(|| editor.retry.is_visible());
        assert_eq!(editor.saved.get().unwrap().preset.bands_db()[7], 5.0);
        assert!(editor.feedback.label().contains("were not confirmed saved"));
        editor.retry.emit_clicked();
        await_gtk(|| editor.saved.get().unwrap().preset.bands_db()[7] == 0.0);
        assert_eq!(editor.saved.get().unwrap().preset.preamp_db(), -6.0);

        editor.zero(false, true);
        window.close();
        await_gtk(|| !window.is_visible());
        let stored = *service.configuration.lock().unwrap();
        assert!(stored.enabled);
        assert_eq!(stored.preset, SuperEqPreset::default());
        parent.close();
    }
}

/// A design-mode equalizer with separate global and exact-track save actions.
pub(crate) fn panel(player: Arc<dyn ddb_core::Control>, service: Arc<dyn FileControl>) -> gtk::Box {
    use crate::{
        files::{ReleaseReply, ReleaseRequest, TrackActionTarget},
        release_ui::{request, selected_label},
    };
    let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let controls = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let rail = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    let preamp = gain_control(&rail, "Preamp", "Preamp gain (dB)");
    let bands = SUPER_EQ_BAND_HZ
        .map(|hz| gain_control(&rail, &hz_caption(hz), &format!("{hz} Hz gain (dB)")));
    let scroll = gtk::ScrolledWindow::builder()
        .child(&rail)
        .min_content_height(206)
        .vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Automatic)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .build();
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let enabled = gtk::CheckButton::with_label("Enable Globally");
    let save = gtk::Button::with_label("Apply Globally");
    let save_track = gtk::Button::with_label("Save Per-Track EQ");
    actions.append(&enabled);
    actions.append(&save);
    actions.append(&save_track);
    controls.append(&scroll);
    controls.append(&actions);
    root.append(&controls);
    let feedback = selected_label("Loading equalizer…");
    root.append(&feedback);
    controls.set_sensitive(false);
    let load = (
        service.clone(),
        feedback.clone(),
        controls.clone(),
        enabled.clone(),
        preamp.clone(),
        bands.clone(),
    );
    glib::spawn_future_local(async move {
        let (service, feedback, controls, enabled, preamp, bands) = load;
        match ask(service, FileRequest::GlobalEqualizerLoad).await {
            Ok(FileReply::GlobalEqualizer(value)) => {
                enabled.set_active(value.enabled);
                preamp.set_value(value.preset.preamp_db());
                for (band, gain) in bands.iter().zip(value.preset.bands_db()) {
                    band.set_value(*gain);
                }
                controls.set_sensitive(true);
                feedback
                    .set_text("Choose one playlist track to save settings just for that track.");
            }
            Err(error) => feedback.set_text(&error),
            _ => feedback.set_text("The file service did not return equalizer settings."),
        }
    });
    let current = Rc::new(move || {
        SuperEqPreset::new(std::array::from_fn(|i| bands[i].value()), preamp.value())
    });
    let current_global = current.clone();
    let (service_global, status, controls_global) =
        (service.clone(), feedback.clone(), controls.clone());
    save.connect_clicked(move |_| {
        let Ok(preset) = current_global() else {
            status.set_text("The equalizer settings are invalid.");
            return;
        };
        let (service, status, controls) = (
            service_global.clone(),
            status.clone(),
            controls_global.clone(),
        );
        let value = GlobalSuperEq {
            enabled: enabled.is_active(),
            preset,
        };
        controls.set_sensitive(false);
        glib::spawn_future_local(async move {
            match ask(service, FileRequest::GlobalEqualizerSave(value)).await {
                Ok(FileReply::GlobalEqualizerSaved(delivery)) => {
                    status.set_text(delivery_message(delivery))
                }
                Err(error) => status.set_text(&error),
                _ => status.set_text("The file service did not confirm the global equalizer."),
            }
            controls.set_sensitive(true);
        });
    });
    save_track.connect_clicked(move |_| {
        let Ok(settings) = current() else {
            feedback.set_text("The equalizer settings are invalid.");
            return;
        };
        let state = player.snapshot();
        let target = state
            .tabs
            .iter()
            .find(|tab| Some(tab.id) == state.active)
            .and_then(|tab| {
                let [entry] = tab.selected.as_ref() else {
                    return None;
                };
                Some(TrackActionTarget {
                    entry: *entry,
                    key: tab
                        .entries
                        .iter()
                        .find(|row| row.id == *entry)?
                        .track
                        .key
                        .clone(),
                })
            });
        let Some(target) = target else {
            feedback.set_text("Choose exactly one playlist track.");
            return;
        };
        let (service, feedback, controls) = (service.clone(), feedback.clone(), controls.clone());
        controls.set_sensitive(false);
        glib::spawn_future_local(async move {
            match request(service, ReleaseRequest::TrackEqSave { target, settings }).await {
                Ok(ReleaseReply::Done) => feedback
                    .set_text("Per-track equalizer saved for the next playback of this track."),
                Err(error) => feedback.set_text(&error),
                _ => feedback.set_text("The file service did not confirm the per-track equalizer."),
            }
            controls.set_sensitive(true);
        });
    });
    root
}
