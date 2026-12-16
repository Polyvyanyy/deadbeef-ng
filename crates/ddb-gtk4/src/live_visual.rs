//! Mapped GTK panels subscribe to bounded observations of submitted PCM.
use crate::{
    appearance::palette::{contrast_ratio, PaletteColor, VisualizationPalette},
    files::{LiveVisualControl, LiveVisualData, LiveVisualState, LiveVisualViews},
    layout::Kind,
};
use gtk::{cairo, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    rc::{Rc, Weak},
    sync::Arc,
    time::Duration,
};

const REFRESH: Duration = Duration::from_millis(50);
const HISTORY_SECONDS: u32 = 6;
const HISTORY_SLICES: usize = 128;
const HISTORY_BINS: usize = 128;
pub(crate) const DEFAULT_CHART_BACKGROUND: PaletteColor = PaletteColor::rgb(12, 14, 23);
pub(crate) const DEFAULT_TRACE_COLOR: PaletteColor = PaletteColor::rgb(71, 217, 230);
const TRACE_COLORS: [PaletteColor; 4] = [
    DEFAULT_TRACE_COLOR,
    PaletteColor::rgb(250, 173, 87),
    PaletteColor::rgb(184, 163, 247),
    PaletteColor::rgb(156, 227, 135),
];
const METER_COLORS: [(f64, f64, f64); 2] = [(0.28, 0.85, 0.90), (0.98, 0.68, 0.34)];
const DEFAULT_BORDER: PaletteColor = PaletteColor::rgb(82, 89, 102);

#[derive(Clone, Copy, Eq, PartialEq)]
struct VisualPaint {
    background: PaletteColor,
    border: PaletteColor,
    traces: [PaletteColor; 4],
    rolling_background: PaletteColor,
    rolling_border: PaletteColor,
}

impl VisualPaint {
    fn new(preferences: VisualizationPalette) -> Self {
        let preferences = preferences.validate().unwrap_or_default();
        let custom_trace = preferences.base.custom();
        let custom_background = preferences.background.custom();
        let mut background = custom_background.unwrap_or(DEFAULT_CHART_BACKGROUND);
        let mut traces = TRACE_COLORS;
        traces[0] = custom_trace.unwrap_or(DEFAULT_TRACE_COLOR);
        if custom_trace.is_some()
            && custom_background.is_none()
            && contrast_ratio(traces[0], background) < 3.0
        {
            background = opposite(traces[0]);
        }
        for color in &mut traces {
            *color = legible_trace(*color, background);
        }
        // The rolling spectrogram uses a fixed heat scale, not a trace.
        let rolling_background = custom_background.unwrap_or(DEFAULT_CHART_BACKGROUND);
        let border = |color| {
            if color == DEFAULT_CHART_BACKGROUND {
                DEFAULT_BORDER
            } else {
                opposite(color)
            }
        };
        Self {
            background,
            border: border(background),
            traces,
            rolling_background,
            rolling_border: border(rolling_background),
        }
    }
}

/// Cairo paint preferences for this player only. Drawing areas subscribe
/// weakly and every draw reads the latest palette; no audio state is owned or
/// refreshed here.
#[derive(Clone)]
pub(crate) struct LivePaint(Rc<PaintState>);

struct PaintState {
    current: Cell<VisualPaint>,
    canvases: RefCell<Vec<glib::WeakRef<gtk::DrawingArea>>>,
}

impl LivePaint {
    pub(crate) fn new(palette: VisualizationPalette) -> Self {
        Self(Rc::new(PaintState {
            current: Cell::new(VisualPaint::new(palette)),
            canvases: RefCell::new(Vec::new()),
        }))
    }

    pub(crate) fn saved(&self, palette: VisualizationPalette) {
        let paint = VisualPaint::new(palette);
        if self.0.current.replace(paint) == paint {
            return;
        }
        let mut mapped = Vec::new();
        self.0.canvases.borrow_mut().retain(|weak| {
            let Some(canvas) = weak.upgrade() else {
                return false;
            };
            if canvas.is_mapped() {
                mapped.push(canvas);
            }
            true
        });
        for canvas in mapped {
            canvas.queue_draw();
        }
    }

    fn bind(&self, canvas: &gtk::DrawingArea) {
        let mut canvases = self.0.canvases.borrow_mut();
        canvases.retain(|weak| weak.upgrade().is_some());
        canvases.push(canvas.downgrade());
    }

    fn current(&self) -> VisualPaint {
        self.0.current.get()
    }
}

fn legible_trace(trace: PaletteColor, background: PaletteColor) -> PaletteColor {
    let opposite = opposite(background);
    (0..8)
        .map(|step| trace.blend_eighths(opposite, step))
        .find(|&color| contrast_ratio(color, background) >= 3.0)
        .unwrap_or(opposite)
}

fn opposite(color: PaletteColor) -> PaletteColor {
    let white = PaletteColor::rgb(255, 255, 255);
    let black = PaletteColor::rgb(0, 0, 0);
    if contrast_ratio(white, color) >= contrast_ratio(black, color) {
        white
    } else {
        black
    }
}

fn paint_color(cr: &cairo::Context, color: PaletteColor) {
    let [r, g, b] = color.cairo_rgb();
    cr.set_source_rgb(r, g, b);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PanelKind {
    Spectrum,
    Spectrogram,
    Oscilloscope,
    Vectorscope,
    Waveform,
    Levels,
}

impl PanelKind {
    pub(crate) fn of(kind: &Kind) -> Option<Self> {
        Some(match kind {
            Kind::Spectrum => Self::Spectrum,
            Kind::Spectrogram => Self::Spectrogram,
            Kind::Oscilloscope => Self::Oscilloscope,
            Kind::Vectorscope => Self::Vectorscope,
            Kind::Waveform => Self::Waveform,
            Kind::LevelMeters => Self::Levels,
            _ => return None,
        })
    }

    fn title(self) -> &'static str {
        match self {
            Self::Spectrum => "Spectrum",
            Self::Spectrogram => "Spectrogram",
            Self::Oscilloscope => "Oscilloscope",
            Self::Vectorscope => "Vectorscope",
            Self::Waveform => "Recent waveform",
            Self::Levels => "Level meters",
        }
    }

    fn add_interest(self, views: &mut LiveVisualViews) {
        match self {
            Self::Spectrum | Self::Spectrogram => views.spectrum = true,
            Self::Oscilloscope | Self::Vectorscope => views.oscilloscope = true,
            Self::Waveform => views.waveform = true,
            Self::Levels => views.levels = true,
        }
    }

    fn available(self, data: &LiveVisualData) -> bool {
        match self {
            Self::Spectrum | Self::Spectrogram => data.spectrum.as_ref().is_some_and(|spectrum| {
                spectrum.fft_frames >= 2
                    && !spectrum.amplitudes.is_empty()
                    && spectrum.amplitudes.len() == spectrum.fft_frames / 2 + 1
            }),
            Self::Oscilloscope | Self::Vectorscope => data
                .oscilloscope
                .as_ref()
                .is_some_and(|scope| !scope.interleaved_samples.is_empty()),
            Self::Waveform => data.waveform.as_ref().is_some_and(|waveform| {
                waveform.frames_per_column > 0 && !waveform.columns.is_empty()
            }),
            Self::Levels => data
                .levels
                .as_ref()
                .is_some_and(|levels| !levels.channels.is_empty()),
        }
    }

    fn status(self, data: &LiveVisualData) -> String {
        if self == Self::Vectorscope && data.format.channels != 2 {
            return "Vectorscope needs stereo PCM.".into();
        }
        if !self.available(data) {
            return "Waiting for a complete PCM measurement…".into();
        }
        let caption = format!(
            "Submitted PCM · {} Hz · {} ch",
            data.format.rate, data.format.channels
        );
        let detail = match self {
            Self::Spectrum => "Peak across channels, dBFS",
            Self::Spectrogram => "Rolling FFT, −120 to 0 dBFS (dark to bright)",
            Self::Oscilloscope if data.format.channels > 8 => "First 8 consecutive PCM channels",
            Self::Oscilloscope => "Consecutive output samples",
            Self::Vectorscope => "Left vs right, normalized amplitude",
            Self::Waveform => "Rolling min/max, not a seek overview",
            Self::Levels => "Sample peak (dBFS) · 300 ms VU",
        };
        format!("{caption}  |  {detail}")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Continuity {
    epoch: u64,
    first: u64,
    rate: u32,
    fft: usize,
}

struct Slice {
    through: u64,
    amplitudes: [f32; HISTORY_BINS],
}

#[derive(Default)]
struct History {
    continuity: Option<Continuity>,
    slices: VecDeque<Slice>,
}

impl History {
    fn push(&mut self, data: &LiveVisualData) {
        let Some(spectrum) = &data.spectrum else {
            return;
        };
        if !PanelKind::Spectrogram.available(data) || data.format.rate == 0 {
            return;
        }
        let continuity = Continuity {
            epoch: data.epoch,
            first: data.first_output_frame,
            rate: data.format.rate,
            fft: spectrum.fft_frames,
        };
        if self.continuity != Some(continuity) {
            self.slices.clear();
            self.continuity = Some(continuity);
        }
        if self
            .slices
            .back()
            .is_some_and(|last| last.through >= data.through_output_frame)
        {
            return;
        }
        let len = spectrum.amplitudes.len();
        let amplitudes = std::array::from_fn(|bin| {
            let a = bin * len / HISTORY_BINS;
            let b = ((bin + 1) * len / HISTORY_BINS).max(a + 1).min(len);
            spectrum.amplitudes[a..b]
                .iter()
                .copied()
                .filter(|value| value.is_finite())
                .fold(0.0, f32::max)
        });
        self.slices.push_back(Slice {
            through: data.through_output_frame,
            amplitudes,
        });
        let cutoff = data
            .through_output_frame
            .saturating_sub(u64::from(data.format.rate) * u64::from(HISTORY_SECONDS));
        while self.slices.len() > HISTORY_SLICES
            || self
                .slices
                .front()
                .is_some_and(|slice| slice.through < cutoff)
        {
            self.slices.pop_front();
        }
    }
}

struct Panel {
    kind: PanelKind,
    paint: LivePaint,
    canvas: glib::WeakRef<gtk::DrawingArea>,
    caption: glib::WeakRef<gtk::Label>,
    latest: RefCell<Option<Arc<LiveVisualState>>>,
    history: RefCell<History>,
}

impl Panel {
    fn clear(&self) {
        self.latest.take();
        self.history.replace(History::default());
    }

    fn update(&self, state: &Arc<LiveVisualState>) {
        if self
            .latest
            .borrow()
            .as_ref()
            .is_some_and(|previous| Arc::ptr_eq(previous, state))
        {
            return;
        }
        let label = match &**state {
            LiveVisualState::Data(data) => {
                if self.kind == PanelKind::Spectrogram {
                    self.history.borrow_mut().push(data);
                }
                self.kind.status(data)
            }
            LiveVisualState::Idle => {
                self.history.replace(History::default());
                "No PCM playing.".into()
            }
            LiveVisualState::Pending { .. } => {
                self.history.replace(History::default());
                "Waiting for submitted PCM…".into()
            }
            LiveVisualState::RawUnsupported { .. } => {
                self.history.replace(History::default());
                "Raw DSD or DoP output has no PCM measurements.".into()
            }
        };
        self.latest.replace(Some(state.clone()));
        if let Some(caption) = self.caption.upgrade() {
            caption.set_label(&label);
        }
        if let Some(canvas) = self.canvas.upgrade() {
            canvas.queue_draw();
        }
    }

    fn paint(
        &self,
        drawing: &gtk::DrawingArea,
        cr: &cairo::Context,
        w: i32,
        h: i32,
    ) -> Result<(), cairo::Error> {
        let latest = self.latest.borrow();
        let Some(LiveVisualState::Data(data)) = latest.as_deref() else {
            return Ok(());
        };
        if !self.kind.available(data) || data.format.rate == 0 {
            return Ok(());
        }
        if self.kind == PanelKind::Levels {
            return levels(cr, w, h, drawing.color(), data);
        }
        let Some(mut chart) = Chart::new(w, h, drawing.color(), self.paint.current(), self.kind)
        else {
            return Ok(());
        };
        if self.kind == PanelKind::Vectorscope {
            let side = chart.height.min(chart.width);
            chart.left += (chart.width - side) * 0.5;
            chart.width = side;
            chart.height = side;
        }
        chart.background(cr)?;
        match self.kind {
            PanelKind::Spectrum => spectrum(cr, &chart, data),
            PanelKind::Spectrogram => {
                spectrogram(cr, &chart, &self.history.borrow(), data.format.rate)
            }
            PanelKind::Oscilloscope => scope(cr, &chart, data, false),
            PanelKind::Vectorscope => scope(cr, &chart, data, true),
            PanelKind::Waveform => waveform(cr, &chart, data),
            PanelKind::Levels => Ok(()),
        }
    }
}

pub(crate) struct Hub {
    control: Arc<dyn LiveVisualControl>,
    paint: LivePaint,
    interest: Cell<LiveVisualViews>,
    panels: RefCell<Vec<Weak<Panel>>>,
    tick: Cell<Option<glib::SourceId>>,
}

impl Hub {
    pub(crate) fn new(control: Arc<dyn LiveVisualControl>, paint: LivePaint) -> Rc<Self> {
        Rc::new(Self {
            control,
            paint,
            interest: Cell::new(LiveVisualViews::default()),
            panels: RefCell::new(Vec::new()),
            tick: Cell::new(None),
        })
    }

    fn start(self: &Rc<Self>) {
        self.update();
        if let Some(id) = self.tick.take() {
            self.tick.set(Some(id));
            return;
        }
        let weak = Rc::downgrade(self);
        let source = glib::timeout_add_local(REFRESH, move || {
            let Some(hub) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if hub.update() {
                glib::ControlFlow::Continue
            } else {
                hub.tick.take();
                glib::ControlFlow::Break
            }
        });
        self.tick.set(Some(source));
    }

    pub(crate) fn add(self: &Rc<Self>, kind: PanelKind) -> gtk::Widget {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 3);
        root.set_margin_start(6);
        root.set_margin_end(6);
        root.set_margin_top(3);
        root.set_margin_bottom(2);
        let caption = gtk::Label::builder()
            .label("No PCM playing.")
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        caption.add_css_class("dim-label");
        let drawing = gtk::DrawingArea::builder()
            .content_width(150)
            .content_height(if kind == PanelKind::Levels { 78 } else { 52 })
            .hexpand(true)
            .vexpand(true)
            .build();
        drawing.update_property(&[gtk::accessible::Property::Label(kind.title())]);
        root.append(&caption);
        root.append(&drawing);
        if kind != PanelKind::Levels {
            self.paint.bind(&drawing);
        }
        let panel = Rc::new(Panel {
            kind,
            paint: self.paint.clone(),
            canvas: drawing.downgrade(),
            caption: caption.downgrade(),
            latest: RefCell::new(None),
            history: RefCell::new(History::default()),
        });
        self.panels.borrow_mut().push(Rc::downgrade(&panel));
        drawing.set_draw_func(move |drawing, cr, w, h| {
            let _ = panel.paint(drawing, cr, w, h);
        });
        let weak = Rc::downgrade(self);
        drawing.connect_map(move |_| {
            if let Some(hub) = weak.upgrade() {
                hub.start();
            }
        });
        let weak = Rc::downgrade(self);
        drawing.connect_unmap(move |_| {
            if let Some(hub) = weak.upgrade() {
                hub.update();
            }
        });
        root.upcast()
    }

    fn update(&self) -> bool {
        let mut panels = self.panels.borrow_mut();
        let mut views = LiveVisualViews::default();
        panels.retain(|weak| {
            let Some(panel) = weak.upgrade() else {
                return false;
            };
            if panel
                .canvas
                .upgrade()
                .is_some_and(|canvas| canvas.is_mapped())
            {
                panel.kind.add_interest(&mut views);
            } else {
                panel.clear();
            }
            true
        });
        if self.interest.replace(views) != views {
            self.control.set_views(views);
        }
        if views.any() {
            if let Some(state) = self.control.latest() {
                for panel in panels.iter().filter_map(Weak::upgrade) {
                    if panel
                        .canvas
                        .upgrade()
                        .is_some_and(|canvas| canvas.is_mapped())
                    {
                        panel.update(&state);
                    }
                }
            }
        }
        views.any()
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        if let Some(tick) = self.tick.take() {
            tick.remove();
        }
        if self.interest.get().any() {
            self.control.set_views(LiveVisualViews::default());
        }
    }
}

struct Chart {
    left: f64,
    top: f64,
    width: f64,
    height: f64,
    foreground: gtk::gdk::RGBA,
    paint: VisualPaint,
    rolling: bool,
}

impl Chart {
    fn new(
        w: i32,
        h: i32,
        foreground: gtk::gdk::RGBA,
        paint: VisualPaint,
        kind: PanelKind,
    ) -> Option<Self> {
        let chart = Self {
            left: 44.0,
            top: 6.0,
            width: f64::from(w) - 59.0,
            height: f64::from(h) - 29.0,
            foreground,
            paint,
            rolling: kind == PanelKind::Spectrogram,
        };
        (chart.width >= 62.0 && chart.height >= 20.0).then_some(chart)
    }

    fn x(&self, normalized: f64) -> f64 {
        self.left + normalized * self.width
    }
    fn y(&self, normalized: f64) -> f64 {
        self.top + (1.0 - normalized) * self.height
    }

    fn background(&self, cr: &cairo::Context) -> Result<(), cairo::Error> {
        let (background, border) = if self.rolling {
            (self.paint.rolling_background, self.paint.rolling_border)
        } else {
            (self.paint.background, self.paint.border)
        };
        paint_color(cr, background);
        cr.rectangle(self.left, self.top, self.width, self.height);
        cr.fill()?;
        paint_color(cr, border);
        cr.set_line_width(1.0);
        cr.rectangle(self.left, self.top, self.width, self.height);
        cr.stroke()
    }

    fn clip(&self, cr: &cairo::Context) -> Result<(), cairo::Error> {
        cr.save()?;
        cr.rectangle(self.left, self.top, self.width, self.height);
        cr.clip();
        Ok(())
    }

    fn axes(
        &self,
        cr: &cairo::Context,
        xs: &[(f64, String)],
        ys: &[(f64, String)],
    ) -> Result<(), cairo::Error> {
        text_style(cr, self.foreground);
        for (fraction, label) in xs {
            let x = self.x(*fraction);
            let bottom = self.y(0.0);
            cr.move_to(x, bottom);
            cr.line_to(x, bottom + 3.0);
            cr.stroke()?;
            cr.move_to(x - cr.text_extents(label)?.width() * 0.5, bottom + 15.0);
            cr.show_text(label)?;
        }
        for (fraction, label) in ys {
            let y = self.y(*fraction);
            cr.move_to(self.left - 3.0, y);
            cr.line_to(self.left, y);
            cr.stroke()?;
            cr.move_to(self.left - 6.0 - cr.text_extents(label)?.width(), y + 3.5);
            cr.show_text(label)?;
        }
        Ok(())
    }
}

fn text_style(cr: &cairo::Context, color: gtk::gdk::RGBA) {
    cr.set_source_rgba(
        color.red().into(),
        color.green().into(),
        color.blue().into(),
        color.alpha().into(),
    );
    cr.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Normal);
    cr.set_font_size(10.0);
}

fn amp_db(value: f32) -> Option<f32> {
    (value > 0.0 && value.is_finite()).then(|| 20.0 * value.log10())
}

fn frequency(rate: u32, fraction: f64) -> String {
    let hz = f64::from(rate) * 0.5 * fraction;
    if fraction == 0.0 {
        "0 Hz".into()
    } else if hz >= 1000.0 {
        format!("{:.1}k", hz / 1000.0)
    } else {
        format!("{hz:.0}")
    }
}

fn trace_color(cr: &cairo::Context, chart: &Chart, lane: usize) {
    paint_color(cr, chart.paint.traces[lane % chart.paint.traces.len()]);
    cr.set_line_width(1.0);
}

fn spectrum(cr: &cairo::Context, chart: &Chart, data: &LiveVisualData) -> Result<(), cairo::Error> {
    let Some(spec) = &data.spectrum else {
        return Ok(());
    };
    let bands = (chart.width.round() as usize).clamp(1, 1024);
    let len = spec.amplitudes.len();
    chart.clip(cr)?;
    trace_color(cr, chart, 0);
    for pixel in 0..bands {
        let a = pixel * len / bands;
        let end = ((pixel + 1) * len / bands).max(a + 1).min(len);
        let amplitude = spec.amplitudes[a..end]
            .iter()
            .copied()
            .filter(|sample| sample.is_finite())
            .fold(0.0, f32::max);
        let db = amp_db(amplitude).unwrap_or(-120.0);
        let y = chart.y(f64::from((db / 120.0 + 1.0).clamp(0.0, 1.0)));
        let x = chart.x(pixel as f64 / bands as f64);
        if pixel == 0 {
            cr.move_to(x, y)
        } else {
            cr.line_to(x, y)
        };
    }
    cr.stroke()?;
    cr.restore()?;
    let freq = [0.0, 0.25, 0.5, 0.75, 1.0].map(|p| (p, frequency(data.format.rate, p)));
    chart.axes(
        cr,
        &freq,
        &[(0.0, "-120".into()), (0.5, "-60".into()), (1.0, "0".into())],
    )
}

fn spectrogram(
    cr: &cairo::Context,
    chart: &Chart,
    history: &History,
    rate: u32,
) -> Result<(), cairo::Error> {
    let Some(last) = history.slices.back() else {
        return Ok(());
    };
    let span = rate as f64 * f64::from(HISTORY_SECONDS);
    let right = last.through;
    let maximum_step = u64::from(rate).div_ceil(10);
    chart.clip(cr)?;
    let mut previous = None;
    for slice in &history.slices {
        let from = previous.unwrap_or_else(|| slice.through.saturating_sub(maximum_step));
        previous = Some(slice.through);
        let from = from.max(slice.through.saturating_sub(maximum_step));
        let a = chart.x(1.0 - right.saturating_sub(from) as f64 / span);
        let b = chart.x(1.0 - right.saturating_sub(slice.through) as f64 / span);
        for (bin, amplitude) in slice.amplitudes.iter().enumerate() {
            let normalized =
                f64::from((amp_db(*amplitude).unwrap_or(-120.0) / 120.0 + 1.0).clamp(0.0, 1.0));
            if normalized <= 0.0 {
                continue;
            }
            let (r, g, blue) = (
                normalized.powi(2),
                0.92 * normalized,
                0.34 + 0.20 * normalized,
            );
            cr.set_source_rgb(r, g, blue);
            let y = chart.y((bin + 1) as f64 / HISTORY_BINS as f64);
            cr.rectangle(
                a,
                y,
                (b - a).max(1.0),
                (chart.height / HISTORY_BINS as f64).max(1.0),
            );
            cr.fill()?;
        }
    }
    cr.restore()?;
    let hz = [0.0, 0.5, 1.0].map(|p| (p, frequency(rate, p)));
    chart.axes(
        cr,
        &[
            (0.0, "-6 s".into()),
            (0.5, "-3 s".into()),
            (1.0, "now".into()),
        ],
        &hz,
    )
}

fn scope(
    cr: &cairo::Context,
    chart: &Chart,
    data: &LiveVisualData,
    vectors: bool,
) -> Result<(), cairo::Error> {
    let Some(scope) = &data.oscilloscope else {
        return Ok(());
    };
    let channels = usize::from(data.format.channels);
    if channels == 0
        || (vectors && channels != 2)
        || scope.interleaved_samples.len() % channels != 0
    {
        return Ok(());
    }
    let frames = scope.interleaved_samples.len() / channels;
    let bound = scope
        .interleaved_samples
        .iter()
        .copied()
        .filter(|sample| sample.is_finite())
        .map(f32::abs)
        .fold(1.0, f32::max);
    let norm = |sample: f32| {
        if sample.is_finite() {
            0.5 * (1.0 + f64::from(sample) / f64::from(bound))
        } else {
            0.5
        }
    };
    chart.clip(cr)?;
    if vectors {
        trace_color(cr, chart, 0);
        for (i, pair) in scope.interleaved_samples.chunks_exact(2).enumerate() {
            let x = chart.x(norm(pair[0]));
            let y = chart.y(norm(pair[1]));
            if i == 0 {
                cr.move_to(x, y)
            } else {
                cr.line_to(x, y)
            };
        }
        cr.stroke()?;
    } else {
        for lane in 0..channels.min(8) {
            trace_color(cr, chart, lane);
            for (i, frame) in scope.interleaved_samples.chunks_exact(channels).enumerate() {
                let x = chart.x(i as f64 / frames.saturating_sub(1).max(1) as f64);
                let y = chart.y(norm(frame[lane]));
                if i == 0 {
                    cr.move_to(x, y)
                } else {
                    cr.line_to(x, y)
                };
            }
            cr.stroke()?;
        }
    }
    cr.restore()?;
    let bounds = [
        (0.0, format!("-{bound:.1}")),
        (0.5, "0".into()),
        (1.0, format!("+{bound:.1}")),
    ];
    if vectors {
        chart.axes(cr, &bounds, &bounds)
    } else {
        let ms = frames.saturating_sub(1) as f64 * 1000.0 / f64::from(data.format.rate);
        chart.axes(
            cr,
            &[(0.0, "0 ms".into()), (1.0, format!("{ms:.1} ms"))],
            &bounds,
        )
    }
}

fn waveform(cr: &cairo::Context, chart: &Chart, data: &LiveVisualData) -> Result<(), cairo::Error> {
    let Some(wave) = &data.waveform else {
        return Ok(());
    };
    let len = wave.columns.len();
    let bound = wave
        .columns
        .iter()
        .flat_map(|column| [column.min, column.max])
        .filter(|sample| sample.is_finite())
        .map(f32::abs)
        .fold(1.0, f32::max);
    let norm = |sample: f32| 0.5 * (1.0 + f64::from(sample) / f64::from(bound));
    chart.clip(cr)?;
    trace_color(cr, chart, 0);
    for (i, column) in wave.columns.iter().enumerate() {
        if column.min.is_finite() && column.max.is_finite() {
            let x = chart.x((i as f64 + 0.5) / len as f64);
            cr.move_to(x, chart.y(norm(column.min)));
            cr.line_to(x, chart.y(norm(column.max)));
        }
    }
    cr.stroke()?;
    cr.restore()?;
    let ms = len as f64 * f64::from(wave.frames_per_column) * 1000.0 / f64::from(data.format.rate);
    chart.axes(
        cr,
        &[(0.0, format!("-{ms:.0} ms")), (1.0, "now".into())],
        &[
            (0.0, format!("-{bound:.1}")),
            (0.5, "0".into()),
            (1.0, format!("+{bound:.1}")),
        ],
    )
}

fn bar(
    cr: &cairo::Context,
    rect: [f64; 4],
    fill: Option<f32>,
    color: usize,
) -> Result<(), cairo::Error> {
    let [x, y, w, h] = rect;
    cr.set_source_rgb(0.19, 0.21, 0.25);
    cr.rectangle(x, y, w, h);
    cr.fill()?;
    if let Some(value) = fill {
        // Peak and VU fills retain distinct, fixed measurement colors.
        let (r, g, b) = METER_COLORS[color];
        cr.set_source_rgb(r, g, b);
        cr.rectangle(x, y, w * f64::from(value.clamp(0.0, 1.0)), h);
        cr.fill()?;
    }
    Ok(())
}

fn levels(
    cr: &cairo::Context,
    w: i32,
    h: i32,
    color: gtk::gdk::RGBA,
    data: &LiveVisualData,
) -> Result<(), cairo::Error> {
    let Some(levels) = &data.levels else {
        return Ok(());
    };
    let w = f64::from(w);
    if w < 250.0 || h < 36 {
        return Ok(());
    }
    let half = (w - 50.0) * 0.5;
    let count = levels
        .channels
        .len()
        .min((h.saturating_sub(25) as usize / 19).max(1));
    text_style(cr, color);
    cr.move_to(33.0, 11.0);
    cr.show_text("Sample peak (dBFS)")?;
    cr.move_to(39.0 + half, 11.0);
    cr.show_text("300 ms VU")?;
    for (i, lane) in levels.channels.iter().take(count).enumerate() {
        let y = 17.0 + i as f64 * 19.0;
        let peak = amp_db(lane.sample_peak);
        bar(
            cr,
            [33.0, y, half - 51.0, 10.0],
            peak.map(|db| db / 60.0 + 1.0),
            0,
        )?;
        bar(
            cr,
            [39.0 + half, y, half - 51.0, 10.0],
            lane.vu.map(|vu| (vu + 30.0) / 36.0),
            1,
        )?;
        text_style(cr, color);
        cr.move_to(4.0, y + 9.0);
        cr.show_text(&format!("Ch {}", i + 1))?;
        cr.move_to(half - 14.0, y + 9.0);
        cr.show_text(&peak.map_or_else(|| "−∞".into(), |value| format!("{value:.1}")))?;
        cr.move_to(2.0 * half - 9.0, y + 9.0);
        cr.show_text(
            &lane
                .vu
                .map_or_else(|| "—".into(), |value| format!("{value:+.1}")),
        )?;
    }
    let lufs =
        |value: Option<f64>| value.map_or_else(|| "—".into(), |number| format!("{number:.1}"));
    let extra = if count < levels.channels.len() {
        format!("  ·  {count}/{} channels", levels.channels.len())
    } else {
        String::new()
    };
    text_style(cr, color);
    cr.move_to(6.0, 20.0 + count as f64 * 19.0);
    cr.show_text(&format!(
        "Momentary (400 ms): {} LUFS  |  Short-term (3 s): {} LUFS{extra}",
        lufs(levels.momentary_lufs),
        lufs(levels.short_term_lufs)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::LiveSpectrum;
    use ddb_plugin_api::{WireEncoding, WireFormat};

    fn data(epoch: u64, first: u64, through: u64) -> LiveVisualData {
        let mut amplitudes = vec![0.0; 513];
        amplitudes[259] = 1.0;
        LiveVisualData {
            epoch,
            format: WireFormat {
                rate: 48000,
                channels: 2,
                channel_mask: 3,
                encoding: WireEncoding::F32Le,
            },
            first_output_frame: first,
            through_output_frame: through,
            levels: None,
            spectrum: Some(LiveSpectrum {
                fft_frames: 1024,
                amplitudes: amplitudes.into(),
            }),
            oscilloscope: None,
            waveform: None,
        }
    }

    #[test]
    fn visualization_primary_and_backdrop_keep_the_exact_saved_rgb() {
        use crate::files::{LiveOscilloscope, LiveWaveform, LiveWaveformColumn};
        let mut pcm = data(1, 0, 4800);
        pcm.oscilloscope = Some(LiveOscilloscope {
            first_output_frame: 0,
            interleaved_samples: [-0.9, 0.1, 0.6, 0.8, 0.7, -0.2, -0.7, -0.6].into(),
        });
        pcm.waveform = Some(LiveWaveform {
            first_output_frame: 0,
            frames_per_column: 1,
            columns: [LiveWaveformColumn {
                min: -0.8,
                max: 0.7,
            }; 6]
                .into(),
        });
        let colors = VisualizationPalette::parse_saved("#f5d64a", "#1c0836");
        let theme = gtk::gdk::RGBA::new(0.2, 0.2, 0.2, 1.0);
        let exact_base = 0xfff5d64a;
        let exact_background = 0xff1c0836;
        let count_rgb = |kind, colors, rgba: u32| {
            let chart = Chart::new(320, 160, theme, VisualPaint::new(colors), kind).unwrap();
            let mut bitmap = cairo::ImageSurface::create(cairo::Format::ARgb32, 320, 160).unwrap();
            {
                let cr = cairo::Context::new(&bitmap).unwrap();
                cr.set_antialias(cairo::Antialias::None);
                chart.background(&cr).unwrap();
                match kind {
                    PanelKind::Spectrum => spectrum(&cr, &chart, &pcm).unwrap(),
                    PanelKind::Oscilloscope => scope(&cr, &chart, &pcm, false).unwrap(),
                    PanelKind::Vectorscope => scope(&cr, &chart, &pcm, true).unwrap(),
                    PanelKind::Waveform => waveform(&cr, &chart, &pcm).unwrap(),
                    PanelKind::Spectrogram => {
                        let mut history = History::default();
                        history.push(&pcm);
                        spectrogram(&cr, &chart, &history, pcm.format.rate).unwrap();
                    }
                    PanelKind::Levels => unreachable!("meters do not use chart colors"),
                }
            }
            let packed = rgba.to_ne_bytes();
            let pixels = bitmap.data().unwrap();
            pixels
                .chunks_exact(4)
                .filter(|pixel| *pixel == packed)
                .count()
        };
        for kind in [
            PanelKind::Spectrum,
            PanelKind::Oscilloscope,
            PanelKind::Vectorscope,
            PanelKind::Waveform,
        ] {
            assert!(count_rgb(kind, colors, exact_base) > 4, "{kind:?}");
            assert!(count_rgb(kind, colors, exact_background) > 500, "{kind:?}");
            assert_eq!(
                count_rgb(kind, VisualizationPalette::default(), exact_base),
                0,
                "{kind:?}"
            );
        }
        assert_eq!(count_rgb(PanelKind::Spectrogram, colors, exact_base), 0);
        assert!(count_rgb(PanelKind::Spectrogram, colors, exact_background) > 500);
    }

    #[test]
    fn one_custom_visualization_role_does_not_replace_the_other_stored_role() {
        let dark = PaletteColor::rgb(4, 5, 12);
        let light = PaletteColor::rgb(246, 238, 237);
        let base_only = VisualPaint::new(VisualizationPalette::parse_saved("#04050c", ""));
        assert_eq!(base_only.traces[0], dark);
        assert!(contrast_ratio(base_only.traces[0], base_only.background) >= 3.0);
        assert_eq!(base_only.rolling_background, DEFAULT_CHART_BACKGROUND);
        let background_only = VisualPaint::new(VisualizationPalette::parse_saved("", "#f6eeed"));
        assert_eq!(background_only.background, light);
        assert_eq!(background_only.rolling_background, light);
        assert!(background_only
            .traces
            .iter()
            .all(|&trace| contrast_ratio(trace, light) >= 3.0));
        assert_ne!(background_only.traces[0], background_only.traces[1]);
    }

    #[test]
    fn both_visual_kinds_share_the_same_measured_interest() {
        let mut interests = LiveVisualViews::default();
        PanelKind::Spectrum.add_interest(&mut interests);
        PanelKind::Spectrogram.add_interest(&mut interests);
        assert_eq!(
            interests,
            LiveVisualViews {
                spectrum: true,
                ..LiveVisualViews::default()
            }
        );
        PanelKind::Vectorscope.add_interest(&mut interests);
        assert!(interests.oscilloscope);
        assert!(!interests.waveform);
    }

    #[test]
    fn history_preserves_narrow_peaks_and_resets_on_discontinuity() {
        let mut history = History::default();
        history.push(&data(9, 0, 4800));
        assert_eq!(
            history.slices[0]
                .amplitudes
                .iter()
                .filter(|&&value| value == 1.0)
                .count(),
            1
        );
        history.push(&data(9, 0, 4800));
        assert_eq!(history.slices.len(), 1);
        history.push(&data(9, 0, 9600));
        assert_eq!(history.slices.len(), 2);
        history.push(&data(9, 10000, 14800));
        assert_eq!(history.slices.len(), 1);
        history.push(&data(10, 0, 4800));
        assert_eq!(history.slices[0].through, 4800);
    }

    #[test]
    fn gtk_only_mapped_tabs_subscribe_and_raw_replaces_pcm() {
        if std::env::var_os("DDB_TEST_LIVE_VISUAL_GTK").is_none() {
            return;
        }
        use crate::files::AppearanceSettings;
        use gtk::gdk;
        use std::{sync::Mutex, time::Instant};
        gtk::init().expect("run in private Xvfb");
        #[derive(Default)]
        struct TestLens {
            views: Mutex<LiveVisualViews>,
            subscriptions: Mutex<Vec<LiveVisualViews>>,
            state: Mutex<Option<Arc<LiveVisualState>>>,
        }
        impl LiveVisualControl for TestLens {
            fn set_views(&self, views: LiveVisualViews) {
                *self.views.lock().unwrap() = views;
                self.subscriptions.lock().unwrap().push(views);
            }
            fn latest(&self) -> Option<Arc<LiveVisualState>> {
                self.state.lock().unwrap().clone()
            }
        }

        let service = Arc::new(TestLens::default());
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let appearance = crate::appearance::decorate(&root, AppearanceSettings::default());
        let hub = Hub::new(service.clone(), appearance.visual());
        let notebook = gtk::Notebook::new();
        notebook.set_vexpand(true);
        let charts = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let spectrum = hub.add(PanelKind::Spectrum);
        let waterfall = hub.add(PanelKind::Spectrogram);
        let meters = hub.add(PanelKind::Levels);
        for chart in [&spectrum, &waterfall] {
            chart.set_hexpand(true);
            charts.append(chart);
        }
        notebook.append_page(&charts, Some(&gtk::Label::new(Some("Spectrum"))));
        notebook.append_page(&meters, Some(&gtk::Label::new(Some("Levels"))));
        root.append(&notebook);
        let window = gtk::Window::builder()
            .default_width(790)
            .default_height(280)
            .child(&root)
            .build();
        assert!(!service.views.lock().unwrap().any());
        assert!(hub.tick.take().is_none());
        window.present();
        let await_gtk = |mut until: Box<dyn FnMut() -> bool + '_>| {
            let context = glib::MainContext::default();
            let deadline = Instant::now() + Duration::from_secs(4);
            while !until() {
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
        await_gtk(Box::new(|| service.views.lock().unwrap().spectrum));
        assert!(!service.views.lock().unwrap().levels);

        let sample = |through| {
            let mut pcm = data(1, 0, through);
            // A long non-clipped trace segment is unambiguously visible even
            // with a native renderer's antialiasing; keep a narrow hot bin too.
            let spectrum = pcm.spectrum.as_mut().unwrap();
            let mut amplitudes = vec![0.1; spectrum.amplitudes.len()];
            amplitudes[259] = 1.0;
            spectrum.amplitudes = amplitudes.into();
            pcm
        };
        let label = spectrum.first_child().and_downcast::<gtk::Label>().unwrap();
        let waterfall_panel = hub
            .panels
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .find(|panel| panel.kind == PanelKind::Spectrogram)
            .unwrap();
        *service.state.lock().unwrap() = Some(Arc::new(LiveVisualState::Data(sample(4800))));
        await_gtk(Box::new(|| label.label().contains("48000 Hz")));
        let pcm = sample(9600);
        let newest = Arc::new(LiveVisualState::Data(pcm.clone()));
        *service.state.lock().unwrap() = Some(newest.clone());
        await_gtk(Box::new(|| {
            waterfall_panel.history.borrow().slices.len() == 2
        }));
        let history = || {
            let saved = waterfall_panel.history.borrow();
            (
                saved.continuity,
                saved
                    .slices
                    .iter()
                    .map(|slice| (slice.through, slice.amplitudes))
                    .collect::<Vec<_>>(),
            )
        };
        let before_history = history();
        let before_subscriptions = service.subscriptions.lock().unwrap().clone();

        let canvas = |panel: &gtk::Widget| {
            panel
                .last_child()
                .and_downcast::<gtk::DrawingArea>()
                .unwrap()
        };
        let spectrum_canvas = canvas(&spectrum);
        let waterfall_canvas = canvas(&waterfall);
        let meter_canvas = canvas(&meters);
        let paint_counts = |drawing: &gtk::DrawingArea| -> Option<(usize, usize, usize, usize)> {
            let renderer = window.renderer()?;
            let size = (root.width(), root.height());
            if !drawing.is_mapped() || size.0 <= 0 || size.1 <= 0 {
                return None;
            }
            let viewport = gtk::graphene::Rect::new(0.0, 0.0, size.0 as f32, size.1 as f32);
            let snapshot = gtk::Snapshot::new();
            gtk::WidgetPaintable::new(Some(&root)).snapshot(
                &snapshot,
                f64::from(size.0),
                f64::from(size.1),
            );
            let bitmap = renderer.render_texture(snapshot.to_node()?, Some(&viewport));
            let mut download = gdk::TextureDownloader::new(&bitmap);
            download.set_format(gdk::MemoryFormat::R8g8b8a8);
            let (pixels, stride) = download.download_bytes();
            let pixels: &[u8] = pixels.as_ref();
            let box_ = drawing.compute_bounds(&root)?;
            let x0 = box_.x().floor().max(0.0) as usize;
            let y0 = box_.y().floor().max(0.0) as usize;
            let x1 = ((box_.x() + box_.width()).ceil() as usize).min(bitmap.width() as usize);
            let y1 = ((box_.y() + box_.height()).ceil() as usize).min(bitmap.height() as usize);
            if x1 <= x0 || y1 <= y0 {
                return None;
            }
            let mut counts = (0, 0, 0, 0);
            for y in y0..y1 {
                for px in pixels
                    .get(y * stride + x0 * 4..y * stride + x1 * 4)?
                    .chunks_exact(4)
                {
                    counts.0 += usize::from(px == [0x0c, 0x0e, 0x17, 0xff]);
                    counts.1 += usize::from(px == [0x1c, 0x08, 0x36, 0xff]);
                    // Palette trace's amber hue, including partial coverage.
                    // Match only exact saved trace RGB in the waterfall: heat
                    // cells can otherwise antialias into a similar hue.
                    counts.2 += usize::from(
                        px[0] > 80
                            && px[1] > 65
                            && i16::from(px[0]) - i16::from(px[2]) > 30
                            && px[2] < 94,
                    );
                    counts.3 += usize::from(px == [0xf5, 0xd6, 0x4a, 0xff]);
                }
            }
            Some(counts)
        };
        let themed = |drawing| {
            paint_counts(drawing)
                .is_some_and(|(default, custom, _, _)| default > 500 && custom == 0)
        };
        let customized = |drawing| {
            paint_counts(drawing)
                .is_some_and(|(default, custom, _, _)| default == 0 && custom > 500)
        };
        await_gtk(Box::new(|| {
            themed(&spectrum_canvas) && themed(&waterfall_canvas)
        }));
        let registered = hub
            .paint
            .0
            .canvases
            .borrow()
            .iter()
            .filter_map(glib::WeakRef::upgrade)
            .collect::<Vec<_>>();
        assert_eq!(
            registered,
            [spectrum_canvas.clone(), waterfall_canvas.clone()]
        );
        assert!(!registered.contains(&meter_canvas));

        appearance.saved(AppearanceSettings {
            visualization_palette: VisualizationPalette::parse_saved("#f5d64a", "#1c0836"),
            ..Default::default()
        });
        await_gtk(Box::new(|| {
            customized(&spectrum_canvas)
                && customized(&waterfall_canvas)
                && paint_counts(&spectrum_canvas).is_some_and(|(_, _, amber, _)| amber > 30)
        }));
        assert!(paint_counts(&waterfall_canvas).is_some_and(|(_, _, _, exact)| exact == 0));
        assert_eq!(before_history, history());
        assert_eq!(*service.subscriptions.lock().unwrap(), before_subscriptions);
        assert!(waterfall_panel
            .latest
            .borrow()
            .as_ref()
            .is_some_and(|state| Arc::ptr_eq(state, &newest)));

        // Add a later panel without replacing the others or publishing new PCM:
        // its draw starts with the already-saved paint and the same measured lens.
        let late = hub.add(PanelKind::Spectrum);
        late.set_hexpand(true);
        charts.append(&late);
        let late_canvas = canvas(&late);
        await_gtk(Box::new(|| customized(&late_canvas)));
        assert_eq!(*service.subscriptions.lock().unwrap(), before_subscriptions);

        appearance.saved(AppearanceSettings {
            // Malformed base must not discard a healthy saved background.
            visualization_palette: VisualizationPalette::parse_saved("invalid", "#1c0836"),
            ..Default::default()
        });
        await_gtk(Box::new(|| {
            customized(&spectrum_canvas)
                && paint_counts(&spectrum_canvas).is_some_and(|(_, _, amber, _)| amber == 0)
        }));
        appearance.saved(AppearanceSettings::default());
        await_gtk(Box::new(|| {
            themed(&spectrum_canvas) && themed(&waterfall_canvas) && themed(&late_canvas)
        }));
        assert_eq!(notebook.current_page(), Some(0));
        assert_eq!(canvas(&spectrum), spectrum_canvas);
        assert_eq!(canvas(&waterfall), waterfall_canvas);
        assert_eq!(before_history, history());
        assert_eq!(*service.subscriptions.lock().unwrap(), before_subscriptions);
        *service.state.lock().unwrap() = Some(Arc::new(LiveVisualState::RawUnsupported {
            epoch: 2,
            format: WireFormat {
                encoding: WireEncoding::DopS32Le,
                ..pcm.format
            },
        }));
        await_gtk(Box::new(|| label.label().contains("no PCM measurements")));

        notebook.set_current_page(Some(1));
        await_gtk(Box::new(|| service.views.lock().unwrap().levels));
        assert!(!service.views.lock().unwrap().spectrum);
        window.close();
        await_gtk(Box::new(|| !service.views.lock().unwrap().any()));
    }
}
