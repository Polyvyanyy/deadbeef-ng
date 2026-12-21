//! Real PCM DSP preferences. Inspect a chosen impulse response on the file worker.
use crate::{
    files::{
        ask, Bs2bSetting, DitherSetting, DspFirInfo, DspSettings, FileControl, FileReply,
        FileRequest,
    },
    preferences::{note, page, picker, pref_card, row, selected},
};

mod presets;
mod rack;
use gtk::{gio, glib, prelude::*};
use rack::RackEditor;
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

const CROSSFEED: [(Bs2bSetting, &str); 4] = [
    (Bs2bSetting::Off, "Off"),
    (Bs2bSetting::Default, "BS2B default"),
    (Bs2bSetting::ChuMoy, "Chu Moy"),
    (Bs2bSetting::JanMeier, "Jan Meier"),
];

const DITHER: [(DitherSetting, &str); 3] = [
    (DitherSetting::Off, "Off"),
    (DitherSetting::Tpdf, "TPDF"),
    (DitherSetting::NoiseShaped, "Noise shaped"),
];

fn fir_details(info: DspFirInfo) -> String {
    let channels = match info.channels {
        1 => "mono".into(),
        2 => "stereo".into(),
        count => format!("{count} channels"),
    };
    format!("{} Hz · {channels} · {} frames", info.rate_hz, info.frames)
}

fn filename(path: &Path) -> String {
    path.file_name().map_or_else(
        || "Local WAV".into(),
        |name| name.to_string_lossy().into_owned(),
    )
}

pub(crate) struct DspPage {
    pub widget: gtk::Box,
    service: Arc<dyn FileControl>,
    crossfeed: gtk::DropDown,
    dither: gtk::DropDown,
    impulse: RefCell<Option<PathBuf>>,
    verified_impulse: Cell<bool>,
    rack: Rc<RackEditor>,
    preset_button: gtk::Button,
    preset_window: RefCell<Option<crate::overlay_dialog::WeakSheet>>,
    name: gtk::Label,
    details: gtk::Label,
    feedback: gtk::Label,
    choose: gtk::Button,
    clear: gtk::Button,
    loading: Cell<bool>,
    output_refresh: RefCell<Option<Box<dyn Fn()>>>,
}

impl DspPage {
    pub(crate) fn new(
        window: &gtk::Window,
        service: Arc<dyn FileControl>,
        settings: &DspSettings,
    ) -> Rc<Self> {
        let content = page();
        let (chain_group, chain_card) = pref_card(
            "PCM playback processing",
            Some("Save supported processing changes for the current or next eligible PCM stream. Sound shows when an explicit Apply is needed. Strict bit-perfect playback, Native DSD and DoP bypass these effects."),
        );
        let choose = gtk::Button::with_label("Choose WAV…");
        let rack = RackEditor::new(settings.rack.clone(), &choose);
        let preset_button = gtk::Button::with_label("Rack Presets…");
        preset_button.set_hexpand(true);
        preset_button.set_halign(gtk::Align::End);
        rack.mode_row.append(&preset_button);
        chain_card.append(&rack.widget);
        content.append(&chain_group);

        let dsp_label_group = gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal);
        let (bs2b_group, bs2b_card) = pref_card("Stereo crossfeed", None);
        let grid = gtk::Grid::builder()
            .column_spacing(16)
            .row_spacing(8)
            .build();
        let crossfeed = picker(&CROSSFEED, settings.bs2b);
        crossfeed.set_widget_name("dsp-crossfeed");
        row(&grid, 0, "BS2B preset", &crossfeed);
        crate::preferences::align_grid_labels(&grid, &dsp_label_group);
        bs2b_card.append(&grid);
        bs2b_card.append(&note(
            "BS2B is a headphone crossfeed for eligible stereo PCM.",
        ));
        content.append(&bs2b_group);

        let (fir_group, fir_card) = pref_card("FIR convolver", None);
        let name = note("No impulse response selected.");
        name.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        name.set_selectable(true);
        name.set_focusable(false);
        fir_card.append(&name);
        let details = note("");
        details.set_visible(false);
        fir_card.append(&details);
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let clear = gtk::Button::with_label("Clear Impulse Response");
        buttons.append(&choose);
        buttons.append(&clear);
        fir_card.append(&buttons);
        let feedback = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .selectable(true)
            .focusable(false)
            .build();
        feedback.set_visible(false);
        fir_card.append(&feedback);
        fir_card.append(&note("Use a local mono or stereo WAV. Its rate must match the PCM rate before output resampling; a stereo response requires stereo playback. An incompatible response causes an error, not silent resampling."));
        content.append(&fir_group);

        let (dither_group, dither_card) = pref_card("Playback dither", None);
        let grid = gtk::Grid::builder()
            .column_spacing(16)
            .row_spacing(8)
            .build();
        let dither = picker(&DITHER, settings.dither);
        dither.set_widget_name("dsp-dither");
        row(&grid, 0, "Dither", &dither);
        crate::preferences::align_grid_labels(&grid, &dsp_label_group);
        dither_card.append(&grid);
        dither_card.append(&note("Dither is a fixed output stage, not part of the reorderable rack. It applies only when shrinking precision to integer PCM output and does not affect WAV exports."));
        content.append(&dither_group);

        let page = Rc::new(Self {
            widget: content,
            service,
            crossfeed: crossfeed.clone(),
            dither,
            impulse: RefCell::new(settings.fir_wav.clone()),
            verified_impulse: Cell::new(false),
            rack,
            preset_button: preset_button.clone(),
            preset_window: RefCell::new(None),
            name,
            details,
            feedback,
            choose: choose.clone(),
            clear: clear.clone(),
            loading: Cell::new(false),
            output_refresh: RefCell::default(),
        });
        page.refresh();
        let weak = Rc::downgrade(&page);
        let owner = window.downgrade();
        preset_button.connect_clicked(move |_| {
            if let (Some(page), Some(owner)) = (weak.upgrade(), owner.upgrade()) {
                if let Some(existing) = page
                    .preset_window
                    .borrow()
                    .as_ref()
                    .and_then(crate::overlay_dialog::WeakSheet::upgrade)
                    .filter(|s| s.is_visible())
                {
                    existing.present();
                } else if !page.loading() {
                    let dialog = presets::manager(&owner, &page);
                    *page.preset_window.borrow_mut() = Some(dialog.downgrade());
                    dialog.present();
                }
            }
        });
        let weak = Rc::downgrade(&page);
        crossfeed.connect_selected_notify(move |_| {
            if let Some(page) = weak.upgrade() {
                page.refresh();
            }
        });
        let weak = Rc::downgrade(&page);
        clear.connect_clicked(move |_| {
            if let Some(page) = weak.upgrade() {
                page.clear();
            }
        });
        let owner = window.downgrade();
        let weak = Rc::downgrade(&page);
        choose.connect_clicked(move |_| {
            if let (Some(owner), Some(page)) = (owner.upgrade(), weak.upgrade()) {
                page.choose(&owner);
            }
        });
        if let Some(path) = settings.fir_wav.clone() {
            page.inspect(path, false);
        }
        page
    }

    pub(crate) fn set_output_refresh(&self, refresh: impl Fn() + 'static) {
        self.output_refresh.replace(Some(Box::new(refresh)));
    }

    fn refresh_saved_output(&self) {
        if let Some(refresh) = self.output_refresh.borrow().as_ref() {
            refresh();
        }
    }

    pub(crate) fn loading(&self) -> bool {
        self.loading.get()
    }

    pub(crate) fn values(&self) -> DspSettings {
        DspSettings {
            rack: self.rack.value(),
            bs2b: selected(&CROSSFEED, &self.crossfeed),
            fir_wav: self.impulse.borrow().clone(),
            dither: selected(&DITHER, &self.dither),
        }
    }

    fn load_preset(self: &Rc<Self>, settings: DspSettings) {
        let keep_impulse = self.verified_impulse.get()
            && self.impulse.borrow().as_ref() == settings.fir_wav.as_ref();
        self.rack.load_saved(settings.rack);
        if let Some(index) = CROSSFEED
            .iter()
            .position(|&(value, _)| value == settings.bs2b)
        {
            self.crossfeed.set_selected(index as u32);
        }
        self.impulse.replace(settings.fir_wav.clone());
        if !keep_impulse {
            self.verified_impulse.set(false);
            self.details.set_visible(false);
            self.status("", false);
            if let Some(path) = settings.fir_wav {
                self.inspect(path, false);
                return;
            }
        }
        // Dither is an output choice and may have an unrelated unsaved draft.
        self.refresh();
    }

    pub(crate) fn save_problem(&self) -> Option<&'static str> {
        self.rack.save_problem()
    }

    fn status(&self, value: &str, error: bool) {
        self.feedback.set_label(value);
        self.feedback.set_visible(!value.is_empty());
        if error {
            self.feedback.add_css_class("error");
            self.feedback.remove_css_class("dim-label");
        } else {
            self.feedback.remove_css_class("error");
            self.feedback.add_css_class("dim-label");
        }
    }

    fn refresh(&self) {
        let impulse = self.impulse.borrow();
        self.name.set_label(
            &impulse
                .as_deref()
                .map_or_else(|| "No impulse response selected.".into(), filename),
        );
        self.choose.set_sensitive(!self.loading.get());
        self.preset_button.set_sensitive(!self.loading.get());
        self.clear
            .set_sensitive(!self.loading.get() && impulse.is_some());
        self.rack.set_configuration(
            self.verified_impulse.get(),
            self.loading.get(),
            selected(&CROSSFEED, &self.crossfeed) != Bs2bSetting::Off,
        );
    }

    fn set_loading(&self, loading: bool) {
        self.loading.set(loading);
        self.refresh();
    }

    fn clear(&self) {
        if self.loading.get() {
            return;
        }
        self.impulse.replace(None);
        self.verified_impulse.set(false);
        self.details.set_visible(false);
        self.refresh();
        self.status(
            "Impulse response cleared from the draft. The WAV file was not deleted.",
            false,
        );
    }

    fn choose(self: &Rc<Self>, owner: &gtk::Window) {
        if self.loading.get() {
            return;
        }
        self.set_loading(true);
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("WAV impulse responses"));
        filter.add_pattern("*.wav");
        filter.add_pattern("*.WAV");
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        let picker = gtk::FileDialog::builder()
            .title("Choose FIR impulse response")
            .modal(true)
            .filters(&filters)
            .default_filter(&filter)
            .build();
        let weak = Rc::downgrade(self);
        let owner = owner.clone();
        glib::MainContext::default().spawn_local(async move {
            let result = picker.open_future(Some(&owner)).await;
            let Some(page) = weak.upgrade() else { return };
            match result {
                Ok(file) => {
                    if let Some(path) = file.path() {
                        page.inspect(path, true);
                    } else {
                        page.status("Choose a local WAV file.", true);
                        page.set_loading(false);
                    }
                }
                Err(error) => {
                    if !error.matches(gtk::DialogError::Dismissed)
                        && !error.matches(gtk::DialogError::Cancelled)
                    {
                        page.status(&format!("Could not open the file chooser: {error}"), true);
                    }
                    page.set_loading(false);
                }
            }
        });
    }

    fn inspect(self: &Rc<Self>, path: PathBuf, replace: bool) {
        if !replace || self.impulse.borrow().as_ref() == Some(&path) {
            self.verified_impulse.set(false);
            self.details.set_visible(false);
        }
        self.set_loading(true);
        self.status("Checking the impulse response…", false);
        let service = self.service.clone();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(service, FileRequest::DspInspectFir(path.clone())).await;
            let Some(page) = weak.upgrade() else { return };
            match reply {
                Ok(FileReply::DspFir(info)) => {
                    if replace {
                        page.impulse.replace(Some(path));
                    }
                    page.verified_impulse.set(true);
                    page.details.set_label(&fir_details(info));
                    page.details.set_visible(true);
                    page.status(
                        if replace {
                            "Impulse response validated. Save to use it in a supported PCM session."
                        } else {
                            ""
                        },
                        false,
                    );
                }
                Err(reason) => page.status(
                    &format!("Could not use this impulse response: {reason}"),
                    true,
                ),
                Ok(_) => page.status("The player did not return verified WAV information.", true),
            }
            page.set_loading(false);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn impulse_details_are_data_not_assumed_defaults() {
        assert_eq!(
            fir_details(DspFirInfo {
                rate_hz: 96000,
                channels: 2,
                frames: 2048
            }),
            "96000 Hz · stereo · 2048 frames"
        );
        assert_eq!(
            fir_details(DspFirInfo {
                rate_hz: 44100,
                channels: 1,
                frames: 32
            }),
            "44100 Hz · mono · 32 frames"
        );
    }

    #[test]
    fn gtk_dsp_inspection_changes_only_the_valid_draft() {
        if std::env::var_os("DDB_TEST_DSP_GTK").is_none() {
            return;
        }
        use std::{
            sync::Mutex,
            time::{Duration, Instant},
        };
        gtk::init().expect("run DSP preferences in private Xvfb");
        #[derive(Default)]
        struct Inspector(Mutex<Vec<PathBuf>>);
        impl FileControl for Inspector {
            fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
                let FileRequest::DspInspectFir(path) = request else {
                    return Err("Not an inspection".into());
                };
                self.0.lock().unwrap().push(path.clone());
                match path.file_name().and_then(|name| name.to_str()) {
                    Some("initial.wav") => Ok(FileReply::DspFir(DspFirInfo {
                        rate_hz: 48000,
                        channels: 1,
                        frames: 32,
                    })),
                    Some("replacement.wav") => Ok(FileReply::DspFir(DspFirInfo {
                        rate_hz: 96000,
                        channels: 2,
                        frames: 64,
                    })),
                    _ => Err("Invalid FIR impulse: expected PCM WAVE".into()),
                }
            }
        }
        fn wait(page: &DspPage) {
            let context = glib::MainContext::default();
            let deadline = Instant::now() + Duration::from_secs(4);
            while page.loading() {
                for _ in 0..16 {
                    if !context.pending() {
                        break;
                    }
                    context.iteration(false);
                }
                assert!(Instant::now() < deadline, "DSP inspection did not finish");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        let window = gtk::Window::new();
        let inspector = Arc::new(Inspector::default());
        let initial = PathBuf::from("/synthetic/initial.wav");
        let page = DspPage::new(
            &window,
            inspector.clone(),
            &DspSettings {
                fir_wav: Some(initial.clone()),
                ..DspSettings::default()
            },
        );
        window.set_child(Some(&page.widget));
        window.present();
        assert!(page.loading() && !page.choose.is_sensitive());
        assert_eq!(page.values().fir_wav, Some(initial.clone()));
        wait(&page);
        assert_eq!(page.details.label(), "48000 Hz · mono · 32 frames");

        let invalid = PathBuf::from("/synthetic/invalid.wav");
        page.inspect(invalid.clone(), true);
        wait(&page);
        assert_eq!(page.values().fir_wav, Some(initial.clone()));
        assert_eq!(page.details.label(), "48000 Hz · mono · 32 frames");
        assert!(page.feedback.label().contains("expected PCM WAVE"));

        let replacement = PathBuf::from("/synthetic/replacement.wav");
        page.crossfeed.set_selected(2);
        page.dither.set_selected(1);
        page.inspect(replacement.clone(), true);
        assert_eq!(page.values().fir_wav, Some(initial.clone()));
        wait(&page);
        assert_eq!(
            page.values(),
            DspSettings {
                rack: Default::default(),
                bs2b: Bs2bSetting::ChuMoy,
                fir_wav: Some(replacement.clone()),
                dither: DitherSetting::Tpdf,
            }
        );
        assert_eq!(page.details.label(), "96000 Hz · stereo · 64 frames");
        assert!(page.feedback.label().contains("Save and restart"));
        page.clear.emit_clicked();
        assert!(page.values().fir_wav.is_none());
        assert_eq!(
            *inspector.0.lock().unwrap(),
            [initial, invalid, replacement]
        );
        window.close();
    }
}
