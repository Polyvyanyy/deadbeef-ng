//! WAVE export stages exact tracks and options before an explicit conversion.
use crate::{
    chrome,
    files::{
        ask, ConversionOptions, ConversionOutput, ConversionRow, DitherSetting, FileControl,
        FileReply, FileRequest, WavePreset,
    },
};
use ddb_core::Control;
use ddb_plugin_api::{Entry, EntryId};
use gtk::{gio, glib, prelude::*};
use std::{
    cell::RefCell,
    fmt::Write,
    path::PathBuf,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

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

struct Form {
    window: glib::WeakRef<gtk::Window>,
    service: Arc<dyn FileControl>,
    row: ConversionRow,
    folder: RefCell<Option<PathBuf>>,
    phase: RefCell<Phase>,
    folder_label: gtk::Label,
    browse: gtk::Button,
    preset: gtk::DropDown,
    dither: gtk::DropDown,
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

    fn options(&self) -> Option<ConversionOptions> {
        let preset = self.preset();
        let dither = if integer_preset(preset) {
            DITHER
                .get(self.dither.selected() as usize)
                .copied()
                .unwrap_or_default()
        } else {
            DitherSetting::Off
        };
        Some(ConversionOptions {
            rows: vec![self.row.clone()],
            folder: self.folder.borrow().clone()?,
            preset,
            dither,
        })
    }

    fn refresh(&self) {
        let phase = self.phase.borrow();
        let ready = matches!(*phase, Phase::Ready(_));
        let editable = matches!(*phase, Phase::Editing | Phase::Ready(_));
        self.browse.set_sensitive(editable);
        self.preset.set_sensitive(editable);
        self.dither
            .set_sensitive(editable && integer_preset(self.preset()));
        self.preview
            .set_sensitive(editable && self.folder.borrow().is_some());
        self.convert.set_sensitive(ready);
        self.cancel.set_visible(matches!(*phase, Phase::Running(_)));
        self.cancel.set_sensitive(
            matches!(&*phase, Phase::Running(flag) if !flag.load(Ordering::Relaxed)),
        );
        self.progress
            .set_spinning(matches!(*phase, Phase::Previewing | Phase::Running(_)));
    }

    fn invalidate(&self) {
        if matches!(*self.phase.borrow(), Phase::Ready(_)) {
            self.phase.replace(Phase::Editing);
        }
        self.details.set_label("");
        self.status.set_label(if self.folder.borrow().is_some() {
            "Preview the output to check what will be written."
        } else {
            "Choose an output folder to continue."
        });
        self.refresh();
    }

    fn apply_folder(&self, path: PathBuf) {
        self.folder_label.set_label(&path.to_string_lossy());
        self.folder.replace(Some(path));
        self.phase.replace(Phase::Editing);
        self.invalidate();
    }

    fn choose(self: &Rc<Self>) {
        if !matches!(*self.phase.borrow(), Phase::Editing | Phase::Ready(_)) {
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
        if !matches!(*self.phase.borrow(), Phase::Editing | Phase::Ready(_)) {
            return;
        }
        let Some(options) = self.options() else {
            return;
        };
        self.phase.replace(Phase::Previewing);
        self.details.set_label("");
        self.status
            .set_label("Checking the source and destination…");
        self.refresh();
        let form = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(form.service.clone(), FileRequest::ConverterPreview(options)).await;
            form.phase.replace(Phase::Editing);
            match reply {
                Ok(FileReply::ConverterPreview { ticket, outputs }) if !outputs.is_empty() => {
                    form.details.set_label(&preview_text(&outputs));
                    form.status
                        .set_label("Ready. Choose Convert to write the listed WAV files.");
                    form.phase.replace(Phase::Ready(ticket));
                }
                Ok(_) => form.status.set_label("No WAVE output was planned."),
                Err(message) => form.status.set_label(&message),
            }
            form.refresh();
        });
    }

    fn run(self: &Rc<Self>) {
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
                }) => {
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

fn dialog(
    owner: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    row: ConversionRow,
    title: &str,
) -> (gtk::Window, Rc<Form>) {
    let body = gtk::Box::new(gtk::Orientation::Vertical, 10);
    body.set_margin_top(16);
    body.set_margin_bottom(12);
    body.set_margin_start(16);
    body.set_margin_end(16);
    let source = label(&format!("Selected track: {title}"));
    source.add_css_class("heading");
    body.append(&source);
    let note = label(
        "Export the selected local PCM track or CUE range as WAV. The source is not modified. Existing files are not overwritten. Native DSD and DoP are not exported.",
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

    let preset = gtk::DropDown::from_strings(&[
        "Preserve PCM encoding",
        "16-bit PCM",
        "24-bit PCM",
        "32-bit PCM",
        "32-bit float",
    ]);
    let dither = gtk::DropDown::from_strings(&DITHER.map(dither_name));
    for (row, title, dropdown) in [(1, "WAVE format", &preset), (2, "Dither", &dither)] {
        let caption = label(title);
        caption.set_mnemonic_widget(Some(dropdown));
        options.attach(&caption, 0, row, 1, 1);
        options.attach(dropdown, 1, row, 2, 1);
    }
    dither.set_tooltip_text(Some(
        "Dither is used only when reducing precision to integer PCM.",
    ));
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
        row,
        folder: RefCell::default(),
        phase: RefCell::new(Phase::Editing),
        folder_label,
        browse,
        preset,
        dither,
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
    for dropdown in [&form.preset, &form.dither] {
        let weak = Rc::downgrade(&form);
        dropdown.connect_selected_notify(move |_| {
            if let Some(form) = weak.upgrade() {
                form.invalidate();
            }
        });
    }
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
    entry: Entry,
) -> gtk::Window {
    let title = entry
        .track
        .tags
        .get("title")
        .and_then(|values| values.first())
        .filter(|title| !title.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| entry.track.key.uri.clone());
    let (window, _) = dialog(
        owner,
        service,
        ConversionRow {
            entry: entry.id,
            key: entry.track.key.clone(),
        },
        &title,
    );
    window.present();
    window
}

pub(crate) fn install(
    owner: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    control: Arc<dyn Control>,
    notice: &gtk::Label,
    selected: impl Fn() -> Option<Entry> + 'static,
) {
    if !service.can_convert() {
        return;
    }
    let window = owner.downgrade();
    let active = RefCell::new(None::<glib::WeakRef<gtk::Window>>);
    let open = Rc::new(move |entry: Entry| {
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
            open_dialog(&owner, service.clone(), entry).downgrade(),
        ));
    });
    let notice_ref = notice.downgrade();
    let by_entry = open.clone();
    let action = gio::SimpleAction::new("convert-entry", Some(glib::VariantTy::UINT64));
    action.connect_activate(move |_, argument| {
        let Some(id) = argument.and_then(glib::Variant::get::<u64>) else {
            return;
        };
        let snapshot = control.snapshot();
        if let Some(entry) = snapshot
            .tabs
            .iter()
            .flat_map(|tab| tab.entries.iter())
            .find(|entry| entry.id == EntryId(id))
        {
            by_entry(entry.clone());
        } else if let Some(notice) = notice_ref.upgrade() {
            notice.set_label("That playlist track is no longer available.");
        }
    });
    owner.add_action(&action);
    let notice = notice.downgrade();
    chrome::action(owner, "convert-selection", move || {
        if let Some(entry) = selected() {
            open(entry);
        } else if let Some(notice) = notice.upgrade() {
            notice.set_label("Select a playlist track to convert.");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_plugin_api::{TrackKey, TrackRange};
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };

    struct ConverterService {
        requests: mpsc::SyncSender<FileRequest>,
    }

    impl FileControl for ConverterService {
        fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
            self.requests.try_send(request.clone()).unwrap();
            match request {
                FileRequest::ConverterPreview(options) => {
                    let (ticket, bits) = match options.preset {
                        WavePreset::Pcm16 => (1, Some(16)),
                        WavePreset::Float32 => (2, None),
                        _ => return Err("Unsupported fixture option".into()),
                    };
                    Ok(FileReply::ConverterPreview {
                        ticket,
                        outputs: vec![ConversionOutput {
                            path: options.folder.join("exact.wav"),
                            frames: 24_000,
                            pcm_bytes: 96_000,
                            rate_hz: 48_000,
                            channels: 2,
                            bits,
                            dither: options.dither,
                        }],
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
                    })
                }
                _ => Err("Unexpected request".into()),
            }
        }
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
        let folder = PathBuf::from("/synthetic/outputs");
        let (window, form) = dialog(
            &owner,
            Arc::new(ConverterService { requests: sender }),
            exact.clone(),
            "Exact CUE selection",
        );
        window.present();
        assert!(!form.preview.is_sensitive());
        assert!(!form.convert.is_sensitive());
        assert!(!form.dither.is_sensitive());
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
        assert!(form.details.text().contains("48000 Hz"));
        assert!(form.details.text().contains("Dither: Noise shaped"));
        assert!(matches!(
            requests.try_recv(),
            Ok(FileRequest::ConverterPreview(options))
            if options.folder == folder
                && options.rows == [exact.clone()]
                && options.preset == WavePreset::Pcm16
                && options.dither == DitherSetting::NoiseShaped
        ));
        assert!(requests.try_recv().is_err());

        // Change settings after preview. Neither a keyboard activation nor an old
        // ticket may write an output, and float never carries stale dither.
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
                && options.rows == [exact]
                && options.preset == WavePreset::Float32
                && options.dither == DitherSetting::Off
        ));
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
