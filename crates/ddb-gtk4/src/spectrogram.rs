//! Selected-track, off-line analysis. It never subscribes to the audio renderer.
use crate::{
    chrome,
    files::{ask, FileControl, FileReply, FileRequest, SpectrogramData},
};
use ddb_core::Control;
use ddb_plugin_api::EntryId;
use gtk::{cairo, gio, glib, prelude::*};
use std::{
    cell::RefCell,
    path::Path,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

const WIDTH: usize = 768;
const HEIGHT: usize = 384;
const MAX_CELLS: usize = 4 * 1024 * 1024;
const PALETTE: [[u8; 3]; 5] = [
    [12, 13, 33],
    [38, 52, 92],
    [23, 108, 135],
    [73, 175, 158],
    [248, 233, 122],
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Axis {
    Linear,
    Log,
}

#[derive(Debug)]
struct Geometry {
    rate_hz: u32,
    fft_size: usize,
    bins: usize,
    columns: usize,
    start: u64,
    length: u64,
    frames_per_column: u64,
    floor: f32,
}

impl Geometry {
    fn checked(data: &SpectrogramData) -> Option<Self> {
        let length = data.end_frame.checked_sub(data.start_frame)?;
        let cells = data.columns.checked_mul(data.bins)?;
        if data.rate_hz == 0
            || length == 0
            || !data.fft_size.is_power_of_two()
            || !(4..=MAX_CELLS).contains(&data.fft_size)
            || data.bins != data.fft_size / 2 + 1
            || data.frames_per_column == 0
            || data.columns as u64 != length.div_ceil(data.frames_per_column)
            || cells == 0
            || cells > MAX_CELLS
            || cells != data.dbfs.len()
            || !(-240.0..=-1.0).contains(&data.floor_dbfs)
        {
            return None;
        }
        Some(Self {
            rate_hz: data.rate_hz,
            fft_size: data.fft_size,
            bins: data.bins,
            columns: data.columns,
            start: data.start_frame,
            length,
            frames_per_column: data.frames_per_column,
            floor: data.floor_dbfs,
        })
    }

    fn nyquist(&self) -> f64 {
        f64::from(self.rate_hz) * 0.5
    }

    fn bin_width(&self) -> f64 {
        f64::from(self.rate_hz) / self.fft_size as f64
    }

    fn bottom(&self, axis: Axis) -> f64 {
        match axis {
            Axis::Linear => 0.0,
            Axis::Log => self.bin_width().max(20.0).min(self.nyquist() * 0.5),
        }
    }

    fn frequency(&self, axis: Axis, fraction: f64) -> f64 {
        let nyquist = self.nyquist();
        match axis {
            Axis::Linear => nyquist * fraction,
            Axis::Log => {
                let bottom = self.bottom(axis);
                bottom * (nyquist / bottom).powf(fraction)
            }
        }
    }

    fn frequency_fraction(&self, axis: Axis, frequency: f64) -> f64 {
        let nyquist = self.nyquist();
        match axis {
            Axis::Linear => frequency / nyquist,
            Axis::Log => {
                let bottom = self.bottom(axis);
                (frequency / bottom).ln() / (nyquist / bottom).ln()
            }
        }
    }

    fn pixel_columns(&self, x: usize, width: usize) -> std::ops::Range<usize> {
        let frame = |x| u128::from(self.length) * x as u128;
        let skip = (frame(x) / width as u128) as u64 / self.frames_per_column;
        let end = (frame(x + 1).div_ceil(width as u128) as u64).div_ceil(self.frames_per_column);
        skip as usize..(end as usize).min(self.columns)
    }

    fn pixel_bins(&self, axis: Axis, y: usize, height: usize) -> std::ops::Range<usize> {
        let low = self.frequency(axis, (height - y - 1) as f64 / height as f64);
        let high = self.frequency(axis, (height - y) as f64 / height as f64);
        let low = (low / self.bin_width() + 0.5).floor() as usize;
        let high = (high / self.bin_width() + 0.5).ceil() as usize;
        low.min(self.bins - 1)..high.min(self.bins)
    }

    fn time_seconds(&self, fraction: f64) -> f64 {
        (self.start as f64 + self.length as f64 * fraction) / f64::from(self.rate_hz)
    }
}

fn rgb(strength: f32) -> u32 {
    let level = strength.clamp(0.0, 1.0) * (PALETTE.len() - 1) as f32;
    let from = (level as usize).min(PALETTE.len() - 2);
    let t = level - from as f32;
    let channel = |n| {
        let low = f32::from(PALETTE[from][n]);
        let high = f32::from(PALETTE[from + 1][n]);
        (low + (high - low) * t).round() as u32
    };
    (channel(0) << 16) | (channel(1) << 8) | channel(2)
}

fn pixel_peak(
    data: &[f32],
    shape: &Geometry,
    columns: std::ops::Range<usize>,
    bins: std::ops::Range<usize>,
) -> f32 {
    columns.fold(shape.floor, |peak, col| {
        let offset = col * shape.bins;
        data[offset + bins.start..offset + bins.end]
            .iter()
            .copied()
            .fold(peak, f32::max)
    })
}

fn raster(
    data: &SpectrogramData,
    shape: &Geometry,
    axis: Axis,
    cancel: &AtomicBool,
) -> Option<Vec<u8>> {
    let bounds: Vec<_> = (0..WIDTH).map(|x| shape.pixel_columns(x, WIDTH)).collect();
    let mut pixels = Vec::with_capacity(WIDTH * HEIGHT * 4);
    for y in 0..HEIGHT {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let bins = shape.pixel_bins(axis, y, HEIGHT);
        for cols in &bounds {
            let peak = pixel_peak(&data.dbfs, shape, cols.clone(), bins.clone());
            pixels.extend_from_slice(&rgb((peak - shape.floor) / -shape.floor).to_ne_bytes());
        }
    }
    Some(pixels)
}

struct RawPlot {
    shape: Geometry,
    linear: Vec<u8>,
    log: Vec<u8>,
    dsd: Option<crate::files::DsdSpectrogramInfo>,
}

fn prepare(data: SpectrogramData, cancel: &AtomicBool) -> Result<RawPlot, &'static str> {
    let shape = Geometry::checked(&data).ok_or("The analysis returned an invalid plot.")?;
    let linear = raster(&data, &shape, Axis::Linear, cancel).ok_or("Analysis cancelled.")?;
    let log = raster(&data, &shape, Axis::Log, cancel).ok_or("Analysis cancelled.")?;
    Ok(RawPlot {
        shape,
        linear,
        log,
        dsd: data.dsd_analysis,
    })
}

struct Plot {
    shape: Geometry,
    linear: cairo::ImageSurface,
    log: cairo::ImageSurface,
    dsd: Option<crate::files::DsdSpectrogramInfo>,
}

impl Plot {
    fn from_raw(raw: RawPlot) -> Result<Self, cairo::Error> {
        let surface = |pixels| {
            cairo::ImageSurface::create_for_data(
                pixels,
                cairo::Format::Rgb24,
                WIDTH as i32,
                HEIGHT as i32,
                (WIDTH * 4) as i32,
            )
        };
        Ok(Self {
            shape: raw.shape,
            linear: surface(raw.linear)?,
            log: surface(raw.log)?,
            dsd: raw.dsd,
        })
    }

    fn describe(&self) -> String {
        let header = format!(
            "Source time {:.3}–{:.3} s  ·  {} Hz analysis  ·  {:.1} Hz/bin  ·  {}–0 dBFS",
            self.shape.time_seconds(0.0),
            self.shape.time_seconds(1.0),
            self.shape.rate_hz,
            self.shape.bin_width(),
            self.shape.floor,
        );
        match self.dsd {
            Some(dsd) => format!(
                "{header}\nDSD: {} Hz/ch → {} Hz PCM for analysis. FIR cutoff: {} Hz; regions above it are shaded. No data above the PCM Nyquist frequency.",
                dsd.source_bit_rate_hz, self.shape.rate_hz, dsd.cutoff_hz
            ),
            None => header,
        }
    }

    fn render(
        &self,
        cr: &cairo::Context,
        axis: Axis,
        width: i32,
        height: i32,
        foreground: &gtk::gdk::RGBA,
    ) -> Result<(), cairo::Error> {
        let (left, top, right, bottom) = (
            64.0,
            15.0,
            f64::from(width) - 80.0,
            f64::from(height) - 42.0,
        );
        let (w, h) = (right - left, bottom - top);
        if w < 72.0 || h < 54.0 {
            return Ok(());
        }
        cr.save()?;
        cr.rectangle(left, top, w, h);
        cr.clip();
        cr.translate(left, top);
        cr.scale(w / WIDTH as f64, h / HEIGHT as f64);
        let surface = match axis {
            Axis::Linear => &self.linear,
            Axis::Log => &self.log,
        };
        cr.set_source_surface(surface, 0.0, 0.0)?;
        cr.source().set_filter(cairo::Filter::Nearest);
        cr.paint()?;
        cr.restore()?;
        if let Some(dsd) = self.dsd {
            let frac = self
                .shape
                .frequency_fraction(axis, f64::from(dsd.cutoff_hz));
            if frac.is_finite() && frac < 1.0 {
                let cutoff = bottom - frac.max(0.0) * h;
                cr.set_source_rgba(0.90, 0.91, 0.94, 0.24);
                cr.rectangle(left, top, w, cutoff - top);
                cr.fill()?;
                cr.set_source_rgb(0.96, 0.91, 0.56);
                cr.set_dash(&[4.0, 4.0], 0.0);
                cr.move_to(left, cutoff);
                cr.line_to(right, cutoff);
                cr.stroke()?;
                cr.set_dash(&[], 0.0);
            }
        }

        let fg = || {
            cr.set_source_rgba(
                f64::from(foreground.red()),
                f64::from(foreground.green()),
                f64::from(foreground.blue()),
                f64::from(foreground.alpha()),
            );
        };
        fg();
        cr.set_line_width(1.0);
        cr.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Normal);
        cr.set_font_size(11.0);
        cr.rectangle(left, top, w, h);
        cr.stroke()?;
        cr.save()?;
        cr.translate(11.0, top + h * 0.5);
        cr.rotate(-std::f64::consts::FRAC_PI_2);
        let title = "Frequency (Hz)";
        cr.move_to(-cr.text_extents(title)?.width() * 0.5, 0.0);
        cr.show_text(title)?;
        cr.restore()?;

        let frequency_ticks = if h > 210.0 { 5 } else { 3 };
        for tick in 0..=frequency_ticks {
            let fraction = f64::from(tick) / f64::from(frequency_ticks);
            let y = bottom - h * fraction;
            cr.move_to(left - 5.0, y);
            cr.line_to(left, y);
            cr.stroke()?;
            let value = self.shape.frequency(axis, fraction).round();
            right_text(cr, left - 8.0, y + 4.0, &format!("{value:.0}"))?;
        }

        let time_ticks = if w > 500.0 { 6 } else { 3 };
        let duration = self.shape.time_seconds(1.0) - self.shape.time_seconds(0.0);
        let precision = if duration < 1.0 {
            3
        } else if duration < 120.0 {
            1
        } else {
            0
        };
        for tick in 0..=time_ticks {
            let fraction = f64::from(tick) / f64::from(time_ticks);
            let x = left + w * fraction;
            cr.move_to(x, bottom);
            cr.line_to(x, bottom + 4.0);
            cr.stroke()?;
            let text = format!("{:.*}", precision, self.shape.time_seconds(fraction));
            let width = cr.text_extents(&text)?.width();
            cr.move_to(x - width * 0.5, bottom + 17.0);
            cr.show_text(&text)?;
        }
        let title = "Source time (s)";
        cr.move_to(
            left + (w - cr.text_extents(title)?.width()) * 0.5,
            bottom + 35.0,
        );
        cr.show_text(title)?;

        let legend_left = right + 14.0;
        for step in 0..64 {
            let s = step as f64 / 63.0;
            let color = rgb(s as f32);
            cr.set_source_rgb(
                f64::from((color >> 16) & 255) / 255.0,
                f64::from((color >> 8) & 255) / 255.0,
                f64::from(color & 255) / 255.0,
            );
            cr.rectangle(
                legend_left,
                bottom - h * (step + 1) as f64 / 64.0,
                11.0,
                h / 64.0 + 0.5,
            );
            cr.fill()?;
        }
        fg();
        cr.rectangle(legend_left, top, 11.0, h);
        cr.stroke()?;
        for (fraction, text) in [
            (0.0, format!("{:.0}", self.shape.floor)),
            (0.5, format!("{:.0}", self.shape.floor * 0.5)),
            (1.0, "0".into()),
        ] {
            cr.move_to(legend_left + 17.0, bottom - fraction * h + 4.0);
            cr.show_text(&text)?;
        }
        cr.move_to(legend_left, bottom + 34.0);
        cr.show_text("dBFS")?;
        Ok(())
    }
}

fn right_text(cr: &cairo::Context, right: f64, y: f64, text: &str) -> Result<(), cairo::Error> {
    let width = cr.text_extents(text)?.width();
    cr.move_to(right - width, y);
    cr.show_text(text)
}

fn display_label(value: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(value)
        .xalign(0.0)
        .wrap(true)
        .selectable(true)
        .build()
}

fn dialog(
    parent: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    entry: EntryId,
    caption: &str,
) -> gtk::Window {
    let window = gtk::Window::builder()
        .title("Track Spectrogram")
        .transient_for(parent)
        .destroy_with_parent(true)
        .default_width(900)
        .default_height(560)
        .build();
    let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
    root.set_margin_start(12);
    root.set_margin_end(12);
    root.set_margin_top(10);
    root.set_margin_bottom(10);
    let caption = display_label(caption);
    caption.add_css_class("heading");
    caption.set_ellipsize(gtk::pango::EllipsizeMode::End);
    caption.set_wrap(false);
    root.append(&caption);
    let help = display_label(
        "Offline analysis of the decoded track. Playback, effects and output are not changed.",
    );
    help.add_css_class("dim-label");
    root.append(&help);

    let draw = gtk::DrawingArea::builder()
        .content_width(360)
        .content_height(160)
        .hexpand(true)
        .vexpand(true)
        .build();
    draw.update_property(&[gtk::accessible::Property::Label(
        "Spectrogram: source time in seconds, frequency in hertz, magnitude in dBFS",
    )]);
    root.append(&draw);
    let progress = gtk::ProgressBar::builder()
        .show_text(true)
        .text("Building spectrogram…")
        .pulse_step(0.08)
        .build();
    progress.pulse();
    root.append(&progress);
    let details = display_label("");
    details.set_visible(false);
    root.append(&details);

    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let picker = gtk::DropDown::from_strings(&["Linear frequency", "Log frequency"]);
    picker.set_sensitive(false);
    footer.append(&picker);
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    footer.append(&spacer);
    let cancel_button = gtk::Button::with_label("Cancel Analysis");
    footer.append(&cancel_button);
    let close = gtk::Button::with_label("Close");
    footer.append(&close);
    root.append(&footer);
    window.set_child(Some(&root));
    gtk::prelude::GtkWindowExt::set_focus(&window, Some(&close));

    let cancel = Arc::new(AtomicBool::new(false));
    let requested = cancel.clone();
    let weak_progress = progress.downgrade();
    window.connect_close_request(move |_| {
        requested.store(true, Ordering::Relaxed);
        if let Some(progress) = weak_progress.upgrade() {
            progress.set_visible(false);
        }
        glib::Propagation::Proceed
    });
    // The worker has no measured progress; pulse without owning the dialog.
    let weak_window = window.downgrade();
    let weak_progress = progress.downgrade();
    glib::timeout_add_local(Duration::from_millis(100), move || {
        let Some(progress) = weak_progress.upgrade() else {
            return glib::ControlFlow::Break;
        };
        if !progress.is_visible() {
            return glib::ControlFlow::Break;
        }
        if !weak_window
            .upgrade()
            .is_some_and(|window| window.is_visible())
        {
            progress.set_visible(false);
            return glib::ControlFlow::Break;
        }
        progress.pulse();
        glib::ControlFlow::Continue
    });
    let weak = window.downgrade();
    close.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    let escape = gtk::EventControllerKey::new();
    let weak = window.downgrade();
    escape.connect_key_pressed(move |_, key, _, modifiers| {
        if key == gtk::gdk::Key::Escape && modifiers.is_empty() {
            if let Some(window) = weak.upgrade() {
                window.close();
            }
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    window.add_controller(escape);

    let requested = cancel.clone();
    let weak = progress.downgrade();
    cancel_button.connect_clicked(move |button| {
        requested.store(true, Ordering::Relaxed);
        button.set_sensitive(false);
        if let Some(progress) = weak.upgrade() {
            progress.set_text(Some("Cancelling the analysis…"));
        }
    });
    let plot = Rc::new(RefCell::new(None::<Plot>));
    let current = plot.clone();
    let weak = picker.downgrade();
    draw.set_draw_func(move |drawing, cr, width, height| {
        if let (Some(plot), Some(picker)) = (current.borrow().as_ref(), weak.upgrade()) {
            let axis = if picker.selected() == 1 {
                Axis::Log
            } else {
                Axis::Linear
            };
            let _ = plot.render(cr, axis, width, height, &drawing.color());
        }
    });
    let weak = draw.downgrade();
    picker.connect_selected_notify(move |_| {
        if let Some(draw) = weak.upgrade() {
            draw.queue_draw();
        }
    });

    let refs = (
        window.downgrade(),
        draw.downgrade(),
        details.downgrade(),
        picker.downgrade(),
        progress.downgrade(),
        cancel_button.downgrade(),
    );
    glib::MainContext::default().spawn_local(async move {
        let request = FileRequest::TrackSpectrogram {
            entry,
            cancel: cancel.clone(),
        };
        let reply = match ask(service, request).await {
            Ok(FileReply::Spectrogram(data)) if !cancel.load(Ordering::Relaxed) => {
                let requested = cancel.clone();
                match gio::spawn_blocking(move || prepare(data, &requested)).await {
                    Ok(result) => result.map_err(str::to_owned),
                    Err(_) => Err("Could not prepare the spectrogram image.".into()),
                }
            }
            Ok(FileReply::Spectrogram(_)) => Err("Analysis cancelled.".into()),
            Ok(_) => Err("The player did not return an analysis result.".into()),
            Err(reason) => Err(reason),
        };
        let (Some(window), Some(draw), Some(details), Some(picker), Some(progress), Some(button)) = (
            refs.0.upgrade(),
            refs.1.upgrade(),
            refs.2.upgrade(),
            refs.3.upgrade(),
            refs.4.upgrade(),
            refs.5.upgrade(),
        ) else {
            return;
        };
        progress.set_visible(false);
        if !window.is_visible() {
            return;
        }
        button.set_visible(false);
        details.set_visible(true);
        if cancel.load(Ordering::Relaxed) {
            details.set_label("Analysis cancelled.");
        } else {
            match reply {
                Ok(raw) => match Plot::from_raw(raw) {
                    Ok(rendered) => {
                        let summary = rendered.describe();
                        draw.update_property(&[gtk::accessible::Property::Description(&summary)]);
                        details.set_label(&summary);
                        plot.replace(Some(rendered));
                        picker.set_sensitive(true);
                        draw.queue_draw();
                    }
                    Err(_) => details.set_label("Could not draw the spectrogram image."),
                },
                Err(reason) => {
                    details.set_label(&format!("Could not analyze this track: {reason}"))
                }
            }
        }
    });
    window
}

pub(crate) fn install(
    window: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    control: Arc<dyn Control>,
    notice: &gtk::Label,
    selected: impl Fn() -> Option<EntryId> + 'static,
) {
    let parent = window.downgrade();
    let notice = notice.downgrade();
    let active = RefCell::new(None::<(EntryId, glib::WeakRef<gtk::Window>)>);
    let show = Rc::new(move |entry: EntryId| {
        let Some(parent) = parent.upgrade() else {
            return;
        };
        let previous = active.borrow().as_ref().and_then(|(old, window)| {
            window
                .upgrade()
                .filter(gtk::prelude::WidgetExt::is_visible)
                .map(|window| (*old, window))
        });
        if let Some((old, window)) = previous {
            if old == entry {
                window.present();
                return;
            }
            window.close();
        }
        let state = control.snapshot();
        let caption = state
            .tabs
            .iter()
            .flat_map(|tab| tab.entries.iter())
            .find(|row| row.id == entry)
            .and_then(|row| {
                row.track
                    .tags
                    .get("title")
                    .and_then(|titles| titles.first().map(String::as_str))
                    .filter(|title| !title.trim().is_empty())
                    .or_else(|| {
                        Path::new(&row.track.key.uri)
                            .file_name()
                            .and_then(|title| title.to_str())
                    })
            })
            .unwrap_or("Selected track");
        let window = dialog(&parent, service.clone(), entry, caption);
        active.replace(Some((entry, window.downgrade())));
        window.present();
    });
    let by_id = show.clone();
    let action = gio::SimpleAction::new("track-spectrogram-entry", Some(glib::VariantTy::UINT64));
    action.connect_activate(move |_, id| {
        if let Some(id) = id.and_then(glib::Variant::get::<u64>) {
            by_id(EntryId(id));
        }
    });
    window.add_action(&action);
    chrome::action(window, "track-spectrogram", move || {
        if let Some(entry) = selected() {
            show(entry);
        } else if let Some(notice) = notice.upgrade() {
            notice.set_label("Select a track in the playlist.");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> SpectrogramData {
        let mut dbfs = vec![-120.0; 15];
        dbfs[5 + 2] = -4.0; // middle time column, 200 Hz in the fixture
        SpectrogramData {
            rate_hz: 800,
            start_frame: 800,
            end_frame: 816,
            fft_size: 8,
            bins: 5,
            columns: 3,
            frames_per_column: 7,
            floor_dbfs: -120.0,
            dbfs: dbfs.into(),
            dsd_analysis: None,
        }
    }

    #[test]
    fn geometry_keeps_true_source_origin_partial_tail_and_log_nyquist() {
        let data = fixture();
        let geometry = Geometry::checked(&data).unwrap();
        assert_eq!(geometry.frequency(Axis::Linear, 0.0), 0.0);
        assert_eq!(geometry.frequency(Axis::Log, 0.0), 100.0);
        assert_eq!(geometry.frequency(Axis::Log, 1.0), 400.0);
        assert_eq!(geometry.frequency_fraction(Axis::Log, 200.0), 0.5);
        assert!((geometry.time_seconds(0.0) - 1.0).abs() < 1e-8);
        assert!((geometry.time_seconds(1.0) - 1.02).abs() < 1e-8);
        assert_eq!(geometry.pixel_columns(15, 16), 2..3);
        assert_eq!(geometry.pixel_columns(0, 2), 0..2);
        assert_eq!(pixel_peak(&data.dbfs, &geometry, 0..2, 0..5), -4.0);
        assert_eq!(pixel_peak(&data.dbfs, &geometry, 2..3, 0..5), -120.0);
    }

    #[test]
    fn malformed_payload_and_cancel_are_not_drawn() {
        let mut data = fixture();
        data.columns = usize::MAX;
        assert!(Geometry::checked(&data).is_none());
        let result = prepare(fixture(), &AtomicBool::new(true));
        assert!(matches!(result, Err("Analysis cancelled.")));
        let result = prepare(fixture(), &AtomicBool::new(false)).unwrap();
        assert_eq!(result.linear.len(), WIDTH * HEIGHT * 4);
        assert_ne!(result.linear, result.log);
    }

    #[test]
    fn gtk_dialog_uses_the_selected_entry_and_cancels_on_close() {
        if std::env::var_os("DDB_TEST_SPECTROGRAM_GTK").is_none() {
            return;
        }
        gtk::init().expect("run in a private Xvfb session");
        let app = gtk::Application::builder()
            .application_id("io.github.deadbeef_rs.SpectrogramTest")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>).unwrap();
        let parent = gtk::ApplicationWindow::builder().application(&app).build();
        parent.present();

        #[derive(Clone, Copy)]
        enum Answer {
            Success,
            Failure,
            WaitForCancel,
        }
        struct Service {
            request: std::sync::mpsc::SyncSender<(EntryId, Arc<AtomicBool>)>,
            answer: Answer,
        }
        impl FileControl for Service {
            fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
                let FileRequest::TrackSpectrogram { entry, cancel } = request else {
                    return Err("wrong request".into());
                };
                self.request.send((entry, cancel.clone())).unwrap();
                match self.answer {
                    Answer::Success => Ok(FileReply::Spectrogram(fixture())),
                    Answer::Failure => Err("fixture decoder refused the source".into()),
                    Answer::WaitForCancel => {
                        let deadline = std::time::Instant::now() + Duration::from_secs(4);
                        while !cancel.load(Ordering::Relaxed) {
                            if std::time::Instant::now() >= deadline {
                                return Err("test worker timed out".into());
                            }
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err("cancelled".into())
                    }
                }
            }
        }

        let await_event = |mut check: Box<dyn FnMut() -> bool + '_>| {
            let context = glib::MainContext::default();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
            while !check() {
                for _ in 0..16 {
                    if !context.pending() {
                        break;
                    }
                    context.iteration(false);
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "spectrogram state did not update"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        let (send, recv) = std::sync::mpsc::sync_channel(2);
        let start = |id, answer| {
            let window = dialog(
                &parent,
                Arc::new(Service {
                    request: send.clone(),
                    answer,
                }),
                EntryId(id),
                "Synthetic tone",
            );
            window.present();
            let footer = window.child().unwrap().last_child().unwrap();
            let details = footer.prev_sibling().and_downcast::<gtk::Label>().unwrap();
            let progress = details
                .prev_sibling()
                .and_downcast::<gtk::ProgressBar>()
                .unwrap();
            assert!(progress.is_visible());
            assert_eq!(progress.text().as_deref(), Some("Building spectrogram…"));
            (window, footer, details, progress)
        };
        let (window, footer, details, progress) = start(71, Answer::Success);
        let picker = footer
            .first_child()
            .and_downcast::<gtk::DropDown>()
            .unwrap();
        assert!(!picker.is_sensitive());
        await_event(Box::new(|| picker.is_sensitive()));
        assert_eq!(recv.try_recv().unwrap().0, EntryId(71));
        assert!(details.label().contains("800 Hz analysis"));
        assert!(!progress.is_visible());
        picker.set_selected(1);
        assert_eq!(picker.selected(), 1);
        window.close();

        let (window, _, details, progress) = start(83, Answer::Failure);
        await_event(Box::new(|| details.is_visible()));
        assert_eq!(recv.try_recv().unwrap().0, EntryId(83));
        assert!(details
            .label()
            .contains("fixture decoder refused the source"));
        assert!(!progress.is_visible());
        window.close();

        let pending = |id| {
            let mut received = None;
            await_event(Box::new(|| {
                received = recv.try_recv().ok();
                received.is_some()
            }));
            let (entry, cancel) = received.unwrap();
            assert_eq!(entry, EntryId(id));
            assert!(!cancel.load(Ordering::Relaxed));
            cancel
        };
        let (window, footer, details, progress) = start(92, Answer::WaitForCancel);
        let cancel = pending(92);
        let button = footer
            .last_child()
            .and_then(|close| close.prev_sibling())
            .and_downcast::<gtk::Button>()
            .unwrap();
        button.emit_clicked();
        assert!(cancel.load(Ordering::Relaxed));
        assert_eq!(progress.text().as_deref(), Some("Cancelling the analysis…"));
        await_event(Box::new(|| details.is_visible()));
        assert_eq!(details.label(), "Analysis cancelled.");
        assert!(!progress.is_visible());
        window.close();

        let (window, _, _, progress) = start(99, Answer::WaitForCancel);
        let cancel = pending(99);
        window.close();
        assert!(cancel.load(Ordering::Relaxed));
        assert!(!progress.is_visible());
        parent.close();
    }
}
