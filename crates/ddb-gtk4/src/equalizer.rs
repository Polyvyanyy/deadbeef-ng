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
use gtk::{gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

const DEBOUNCE: Duration = Duration::from_millis(180);
const EQ_UI_MIN_DB: f64 = -24.0;
const EQ_UI_MAX_DB: f64 = 24.0;

#[derive(Clone)]
pub(crate) struct Launcher {
    service: Arc<dyn FileControl>,
    current: Rc<RefCell<Option<crate::overlay_dialog::WeakSheet>>>,
    bars_palette: LiveBars,
}

impl Launcher {
    pub(crate) fn show(&self, parent: &gtk::Window) {
        if let Some(sheet) = self
            .current
            .borrow()
            .as_ref()
            .and_then(crate::overlay_dialog::WeakSheet::upgrade)
            .filter(|s| s.is_visible())
        {
            sheet.present();
            return;
        }
        let (sheet, editor) =
            Editor::build_sheet(parent, self.service.clone(), &self.bars_palette);
        *self.current.borrow_mut() = Some(sheet.downgrade());
        sheet.present();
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
        current: Rc::new(RefCell::new(None)),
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
    sheet: crate::overlay_dialog::WeakSheet,
    service: Arc<dyn FileControl>,
    controls: gtk::Box,
    enabled: gtk::CheckButton,
    preamp: gtk::Scale,
    bands: [gtk::Scale; SUPER_EQ_BANDS],
    preset_dd: gtk::DropDown,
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

fn gain_control(parent: &gtk::Box, label: &str, accessible: &str, preamp: bool) -> gtk::Scale {
    let column = gtk::Box::new(gtk::Orientation::Vertical, 2);
    column.set_hexpand(!preamp);
    if preamp {
        column.add_css_class("ddb-eq-preamp-col");
    }
    let scale = gtk::Scale::with_range(
        gtk::Orientation::Vertical,
        EQ_UI_MIN_DB,
        EQ_UI_MAX_DB,
        0.5,
    );
    scale.add_css_class(EQ_BAR_CLASS);
    scale.add_css_class("ddb-eq-scale");
    scale.set_has_origin(false);
    scale.set_vexpand(true);
    scale.set_size_request(if preamp { 38 } else { 22 }, 138);
    scale.set_inverted(true);
    scale.set_draw_value(false);
    scale.set_digits(6);
    scale.add_mark(0.0, gtk::PositionType::Left, None);
    scale.update_property(&[gtk::accessible::Property::Label(accessible)]);

    let dbl = gtk::GestureClick::builder().button(1).build();
    let weak_scale = scale.downgrade();
    dbl.connect_pressed(move |_, n_press, _, _| {
        if n_press == 2 {
            if let Some(s) = weak_scale.upgrade() {
                s.set_value(0.0);
            }
        }
    });
    scale.add_controller(dbl);

    let value = gtk::Label::new(Some("0.0"));
    value.add_css_class("numeric");
    value.add_css_class("ddb-eq-band-val");
    value.add_css_class("dim-label");
    value.set_width_chars(5);
    let caption = gtk::Label::new(Some(label));
    caption.set_tooltip_text(Some(accessible));
    caption.add_css_class("ddb-eq-freq");
    let weak = value.downgrade();
    scale.connect_value_changed(move |scale| {
        if let Some(value) = weak.upgrade() {
            let v = scale.value();
            value.remove_css_class("boost");
            value.remove_css_class("cut");
            value.remove_css_class("dim-label");
            if v > 0.05 {
                value.add_css_class("boost");
                value.set_label(&format!("+{v:.1}"));
            } else if v < -0.05 {
                value.add_css_class("cut");
                value.set_label(&format!("{v:.1}"));
            } else {
                value.add_css_class("dim-label");
                value.set_label("0.0");
            }
        }
    });
    column.append(&scale);
    column.append(&value);
    column.append(&caption);
    parent.append(&column);
    scale
}

struct EqPresetDef {
    name: &'static str,
    preamp: f64,
    bands: [f64; SUPER_EQ_BANDS],
}

const EQ_PRESETS: &[EqPresetDef] = &[
    EqPresetDef {
        name: "Flat",
        preamp: 0.0,
        bands: [0.0; SUPER_EQ_BANDS],
    },
    EqPresetDef {
        name: "Warm & Deep",
        preamp: -1.0,
        bands: [
            4.5, 4.0, 3.0, 2.0, 1.0, 0.0, -0.5, -1.0, -1.0, -0.5, 0.0, 0.5, 1.0, 1.5, 2.0, 2.0,
            1.5, 1.0,
        ],
    },
    EqPresetDef {
        name: "Bass Boost",
        preamp: -2.5,
        bands: [
            7.0, 6.5, 5.5, 4.0, 2.5, 1.0, 0.0, -0.5, -0.5, 0.0, 0.0, 0.5, 0.5, 1.0, 1.0, 1.0,
            0.5, 0.0,
        ],
    },
    EqPresetDef {
        name: "Acoustic",
        preamp: -1.0,
        bands: [
            3.0, 3.0, 2.5, 1.5, 0.5, 0.0, 0.5, 1.0, 1.5, 2.0, 2.5, 3.0, 3.0, 3.5, 3.5, 3.0,
            2.0, 1.5,
        ],
    },
    EqPresetDef {
        name: "Vocal Clarity",
        preamp: -1.5,
        bands: [
            -2.0, -1.5, -1.0, -0.5, 0.0, 0.5, 1.5, 2.5, 3.5, 4.5, 4.5, 4.0, 3.0, 2.0, 1.5, 1.0,
            0.5, 0.0,
        ],
    },
    EqPresetDef {
        name: "Electronic",
        preamp: -2.0,
        bands: [
            5.5, 5.0, 4.0, 2.0, 0.0, -1.5, -2.0, -1.5, -0.5, 0.5, 1.5, 2.5, 3.5, 4.5, 5.0, 5.0,
            4.5, 3.5,
        ],
    },
    EqPresetDef {
        name: "Rock",
        preamp: -2.0,
        bands: [
            4.5, 4.0, 3.5, 2.0, 0.5, -1.0, -1.5, -1.0, 0.0, 1.5, 2.5, 3.5, 4.0, 4.5, 4.5, 4.0,
            3.0, 2.5,
        ],
    },
    EqPresetDef {
        name: "Classical",
        preamp: -1.0,
        bands: [
            3.0, 2.5, 2.0, 1.0, 0.5, 0.0, -0.5, -0.5, 0.0, 0.0, 0.5, 1.5, 2.0, 2.5, 3.0, 3.5,
            3.0, 2.5,
        ],
    },
    EqPresetDef {
        name: "Late Night",
        preamp: -2.0,
        bands: [
            5.0, 4.5, 3.5, 2.0, 0.5, 0.0, -0.5, -0.5, 0.0, 1.0, 2.0, 2.5, 3.5, 4.0, 4.5, 4.0,
            3.0, 2.0,
        ],
    },
];

fn db_axis_rail() -> gtk::Box {
    let col = gtk::Box::new(gtk::Orientation::Vertical, 0);
    col.set_margin_top(5);
    col.set_margin_bottom(41);
    col.set_margin_end(2);
    for (i, text) in ["+24", "+12", "0 dB", "-12", "-24"].into_iter().enumerate() {
        if i > 0 {
            let spacer = gtk::Box::new(gtk::Orientation::Vertical, 0);
            spacer.set_vexpand(true);
            col.append(&spacer);
        }
        let lbl = gtk::Label::builder()
            .label(text)
            .xalign(1.0)
            .valign(gtk::Align::Center)
            .build();
        lbl.add_css_class("numeric");
        lbl.add_css_class("ddb-eq-axis");
        col.append(&lbl);
    }
    col
}

fn band_x_positions(width: f64, left: f64, right: f64) -> [f64; SUPER_EQ_BANDS] {
    let min_log = f64::from(SUPER_EQ_BAND_HZ[0]).ln();
    let max_log = f64::from(SUPER_EQ_BAND_HZ[SUPER_EQ_BANDS - 1]).ln();
    let span = (width - left - right).max(1.0);
    std::array::from_fn(|i| {
        let t = (f64::from(SUPER_EQ_BAND_HZ[i]).ln() - min_log) / (max_log - min_log);
        left + t * span
    })
}

fn build_eq_curve(preamp: &gtk::Scale, bands: &[gtk::Scale; SUPER_EQ_BANDS]) -> gtk::Frame {
    let area = gtk::DrawingArea::builder()
        .content_height(98)
        .hexpand(true)
        .build();
    area.add_css_class("ddb-accent-fg");
    let preamp_draw = preamp.clone();
    let bands_draw = bands.clone();
    area.set_draw_func(move |widget, cr, w, h| {
        let w = f64::from(w);
        let h = f64::from(h);
        if w < 40.0 || h < 30.0 {
            return;
        }
        let acc = widget.color();
        let dark = crate::adwaita_theme::is_dark(widget);
        let matrix = crate::adwaita_theme::is_matrix(widget);
        let left = 34.0;
        let right = 12.0;
        let top = 11.0;
        let bottom = 11.0;
        let plot_h = (h - top - bottom).max(1.0);
        let db_to_y = |db: f64| -> f64 {
            let norm = (EQ_UI_MAX_DB - db) / (EQ_UI_MAX_DB - EQ_UI_MIN_DB);
            top + norm.clamp(0.0, 1.0) * plot_h
        };
        let zero_y = db_to_y(0.0);
        let xs = band_x_positions(w, left, right);
        let pts: Vec<(f64, f64)> = bands_draw
            .iter()
            .enumerate()
            .map(|(i, s)| (xs[i], db_to_y(s.value())))
            .collect();

        let trace_spline = |cr: &gtk::cairo::Context| {
            cr.move_to(pts[0].0, pts[0].1);
            for i in 0..pts.len() - 1 {
                let p0 = if i == 0 { pts[0] } else { pts[i - 1] };
                let p1 = pts[i];
                let p2 = pts[i + 1];
                let p3 = if i + 2 < pts.len() { pts[i + 2] } else { pts[pts.len() - 1] };
                let c1x = p1.0 + (p2.0 - p0.0) / 6.0;
                let c1y = (p1.1 + (p2.1 - p0.1) / 6.0).clamp(top, h - bottom);
                let c2x = p2.0 - (p3.0 - p1.0) / 6.0;
                let c2y = (p2.1 - (p3.1 - p1.1) / 6.0).clamp(top, h - bottom);
                cr.curve_to(c1x, c1y, c2x, c2y, p2.0, p2.1);
            }
        };

        if matrix {
            let round_rect = |cr: &gtk::cairo::Context, x: f64, y: f64, rw: f64, rh: f64, rad: f64| {
                let r = rad.min(rw * 0.5).min(rh * 0.5);
                cr.new_sub_path();
                cr.arc(x + r, y + r, r, std::f64::consts::PI, 1.5 * std::f64::consts::PI);
                cr.arc(x + rw - r, y + r, r, 1.5 * std::f64::consts::PI, 0.0);
                cr.arc(x + rw - r, y + rh - r, r, 0.0, 0.5 * std::f64::consts::PI);
                cr.arc(x + r, y + rh - r, r, 0.5 * std::f64::consts::PI, std::f64::consts::PI);
                cr.close_path();
            };

            // Deep dark VFD glass backdrop (always dark even in Light mode)
            let bg = gtk::cairo::LinearGradient::new(0.0, 0.0, 0.0, h);
            bg.add_color_stop_rgba(0.0, 0.043, 0.067, 0.106, 1.0);
            bg.add_color_stop_rgba(1.0, 0.075, 0.118, 0.184, 1.0);
            let _ = cr.set_source(&bg);
            cr.rectangle(0.0, 0.0, w, h);
            let _ = cr.fill();

            // Luminous phosphor RGB derived from active accent color
            let (mut r, mut g, mut b) = (f64::from(acc.red()), f64::from(acc.green()), f64::from(acc.blue()));
            let peak = r.max(g).max(b).max(0.001);
            if peak < 0.94 {
                let scale = 0.94 / peak;
                r = (r * scale).clamp(0.0, 1.0);
                g = (g * scale).clamp(0.0, 1.0);
                b = (b * scale).clamp(0.0, 1.0);
            }
            r = r * 0.84 + 0.16;
            g = g * 0.84 + 0.16;
            b = b * 0.84 + 0.16;

            // Uniform off-LED dot-matrix grid
            let step = 6.0;
            let dot = 3.2;
            let mut gx = left;
            while gx < w - right + 1.0 {
                let mut gy = top - 2.0;
                while gy < h - bottom + 1.0 {
                    let is_zero = (gy + dot * 0.5 - zero_y).abs() < step * 0.5;
                    round_rect(cr, gx, gy, dot, dot, 0.7);
                    if is_zero {
                        cr.set_source_rgba(r, g, b, 0.24);
                    } else {
                        cr.set_source_rgba(0.094, 0.137, 0.204, 0.95);
                    }
                    let _ = cr.fill();
                    gy += step;
                }
                gx += step;
            }

            // Discrete vertical LED matrix analyzer bars from 0 dB toward each band
            for &(bx, by) in &pts {
                let y_lo = by.min(zero_y);
                let y_hi = by.max(zero_y);
                if (y_hi - y_lo) < 2.0 {
                    continue;
                }
                let mut gy = ((y_lo / step).floor() * step).max(top - 2.0);
                while gy <= y_hi.min(h - bottom) {
                    let dist = (gy - zero_y).abs() / (plot_h * 0.5).max(1.0);
                    let intensity = (0.42 + 0.58 * dist).clamp(0.35, 1.0);
                    let cx = bx - dot * 0.5;
                    round_rect(cr, cx - 1.2, gy - 1.2, dot + 2.4, dot + 2.4, 1.4);
                    cr.set_source_rgba(r, g, b, 0.18 * intensity);
                    let _ = cr.fill();
                    round_rect(cr, cx, gy, dot, dot, 0.7);
                    cr.set_source_rgba(r, g, b, 0.72 * intensity);
                    let _ = cr.fill();
                    gy += step;
                }
            }

            // Preamp dashed reference line
            let pa = preamp_draw.value();
            if pa.abs() > 0.05 {
                let py = db_to_y(pa);
                cr.set_dash(&[4.0, 4.0], 0.0);
                cr.set_source_rgba(r, g, b, 0.58);
                cr.set_line_width(1.2);
                cr.move_to(left, py);
                cr.line_to(w - right, py);
                let _ = cr.stroke();
                cr.set_dash(&[], 0.0);
            }

            // Soft phosphor bloom stroke + crisp bright spline
            trace_spline(cr);
            cr.set_source_rgba(r, g, b, 0.22);
            cr.set_line_width(5.5);
            let _ = cr.stroke();

            trace_spline(cr);
            cr.set_source_rgba(r, g, b, 0.96);
            cr.set_line_width(1.8);
            let _ = cr.stroke();

            // Glowing square LED band nodes
            for &(x, y) in &pts {
                let s = 4.6;
                round_rect(cr, x - s * 0.5 - 1.5, y - s * 0.5 - 1.5, s + 3.0, s + 3.0, 1.8);
                cr.set_source_rgba(r, g, b, 0.26);
                let _ = cr.fill();
                round_rect(cr, x - s * 0.5, y - s * 0.5, s, s, 0.9);
                cr.set_source_rgba(r, g, b, 1.0);
                let _ = cr.fill();
                cr.rectangle(x - 1.0, y - 1.0, 2.0, 2.0);
                cr.set_source_rgba(1.0, 1.0, 1.0, 0.55);
                let _ = cr.fill();
            }
            return;
        }

        let (gr, gg, gb) = if dark { (1.0, 1.0, 1.0) } else { (0.0, 0.0, 0.0) };

        for (db, strong) in [(12.0, false), (0.0, true), (-12.0, false)] {
            let y = db_to_y(db);
            let alpha = if strong { 0.20 } else { 0.07 };
            cr.set_source_rgba(gr, gg, gb, alpha);
            cr.set_line_width(if strong { 1.2 } else { 1.0 });
            cr.move_to(left, y);
            cr.line_to(w - right, y);
            let _ = cr.stroke();
        }

        for &x in &xs {
            cr.set_source_rgba(gr, gg, gb, 0.05);
            cr.set_line_width(1.0);
            cr.move_to(x, top);
            cr.line_to(x, h - bottom);
            let _ = cr.stroke();
        }

        // Gradient fill relative to 0 dB center line
        let (r, g, b) = (f64::from(acc.red()), f64::from(acc.green()), f64::from(acc.blue()));
        let grad = gtk::cairo::LinearGradient::new(0.0, top, 0.0, h - bottom);
        grad.add_color_stop_rgba(0.0, r, g, b, 0.34);
        grad.add_color_stop_rgba(0.5, r, g, b, 0.07);
        grad.add_color_stop_rgba(1.0, 0.90, 0.38, 0.0, 0.24);
        trace_spline(cr);
        cr.line_to(pts[pts.len() - 1].0, zero_y);
        cr.line_to(pts[0].0, zero_y);
        cr.close_path();
        let _ = cr.set_source(&grad);
        let _ = cr.fill();

        // Preamp dashed reference line if nonzero
        let pa = preamp_draw.value();
        if pa.abs() > 0.05 {
            let py = db_to_y(pa);
            cr.set_dash(&[4.0, 4.0], 0.0);
            cr.set_source_rgba(r, g, b, 0.55);
            cr.set_line_width(1.2);
            cr.move_to(left, py);
            cr.line_to(w - right, py);
            let _ = cr.stroke();
            cr.set_dash(&[], 0.0);
        }

        // Smooth main response curve
        trace_spline(cr);
        cr.set_source_rgba(r, g, b, 0.95);
        cr.set_line_width(2.2);
        let _ = cr.stroke();

        // Band nodes
        for &(x, y) in &pts {
            cr.arc(x, y, 3.0, 0.0, std::f64::consts::TAU);
            cr.set_source_rgba(r, g, b, 1.0);
            let _ = cr.fill();
        }
    });

    // Click & drag directly on the curve to sculpt the nearest frequency band
    let apply_point = {
        let bands = bands.clone();
        let area_ref = area.downgrade();
        move |px: f64, py: f64| {
            let Some(widget) = area_ref.upgrade() else {
                return;
            };
            let w = f64::from(widget.width());
            let h = f64::from(widget.height());
            if w < 40.0 || h < 30.0 {
                return;
            }
            let xs = band_x_positions(w, 34.0, 12.0);
            let Some((idx, _)) = xs
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| ((*a - px).abs()).total_cmp(&((*b - px).abs())))
            else {
                return;
            };
            let norm = ((py - 11.0) / (h - 22.0).max(1.0)).clamp(0.0, 1.0);
            let raw = EQ_UI_MAX_DB - norm * (EQ_UI_MAX_DB - EQ_UI_MIN_DB);
            let snapped = (raw * 2.0).round() / 2.0;
            bands[idx].set_value(snapped.clamp(EQ_UI_MIN_DB, EQ_UI_MAX_DB));
        }
    };
    let click = gtk::GestureClick::builder().button(1).build();
    let ap_click = apply_point.clone();
    click.connect_pressed(move |_, _, x, y| ap_click(x, y));
    area.add_controller(click);
    let drag = gtk::GestureDrag::builder().button(1).build();
    let start_xy = Rc::new(Cell::new((0.0, 0.0)));
    let st_begin = start_xy.clone();
    drag.connect_drag_begin(move |_, x, y| {
        st_begin.set((x, y));
    });
    let st_upd = start_xy;
    drag.connect_drag_update(move |_, dx, dy| {
        let (sx, sy) = st_upd.get();
        apply_point(sx + dx, sy + dy);
    });
    area.add_controller(drag);

    for s in bands.iter().chain(std::iter::once(preamp)) {
        let weak = area.downgrade();
        s.connect_value_changed(move |_| {
            if let Some(a) = weak.upgrade() {
                a.queue_draw();
            }
        });
    }

    let overlay = gtk::Overlay::new();
    overlay.set_child(Some(&area));
    for (text, top_pad, bottom_pad) in [(" +12", 22, 0), ("  0 dB", 0, 0), (" -12", 0, 22)] {
        let lbl = gtk::Label::new(Some(text));
        lbl.add_css_class("ddb-eq-axis");
        lbl.add_css_class("numeric");
        lbl.set_halign(gtk::Align::Start);
        lbl.set_margin_start(4);
        match text {
            " +12" => {
                lbl.set_valign(gtk::Align::Start);
                lbl.set_margin_top(top_pad);
            }
            " -12" => {
                lbl.set_valign(gtk::Align::End);
                lbl.set_margin_bottom(bottom_pad);
            }
            _ => {
                lbl.set_valign(gtk::Align::Center);
                lbl.set_margin_bottom(bottom_pad);
            }
        }
        lbl.set_can_target(false);
        overlay.add_overlay(&lbl);
    }

    let frame = gtk::Frame::new(None);
    frame.add_css_class("ddb-eq-curve");
    frame.set_overflow(gtk::Overflow::Hidden);
    frame.set_child(Some(&overlay));
    frame
}

fn wire_preset_dropdown(
    preset_dd: &gtk::DropDown,
    preamp: &gtk::Scale,
    bands: &[gtk::Scale; SUPER_EQ_BANDS],
    applying: &Rc<Cell<bool>>,
) {
    let preamp_p = preamp.clone();
    let bands_p = bands.clone();
    let applying_p = applying.clone();
    preset_dd.connect_selected_notify(move |dd| {
        if applying_p.get() {
            return;
        }
        let idx = dd.selected() as usize;
        // Index 0 is "Custom", 1..=len are EQ_PRESETS
        if idx == 0 || idx > EQ_PRESETS.len() {
            return;
        }
        let def = &EQ_PRESETS[idx - 1];
        applying_p.set(true);
        preamp_p.set_value(def.preamp);
        for (s, v) in bands_p.iter().zip(def.bands.iter()) {
            s.set_value(*v);
        }
        applying_p.set(false);
    });

    let dd_weak = preset_dd.downgrade();
    let applying_s = applying.clone();
    for s in bands.iter().chain(std::iter::once(preamp)) {
        let dd_w = dd_weak.clone();
        let app = applying_s.clone();
        s.connect_value_changed(move |_| {
            if !app.get() {
                if let Some(dd) = dd_w.upgrade() {
                    if dd.selected() != 0 {
                        app.set(true);
                        dd.set_selected(0);
                        app.set(false);
                    }
                }
            }
        });
    }
}

fn set_scale_gain(scale: &gtk::Scale, db: f64) {
    if db < EQ_UI_MIN_DB {
        scale.set_range(SUPER_EQ_GAIN_MIN_DB, SUPER_EQ_GAIN_MAX_DB);
    } else {
        scale.set_range(EQ_UI_MIN_DB, EQ_UI_MAX_DB);
    }
    scale.set_value(db);
}

fn preset_names() -> Vec<&'static str> {
    let mut names = Vec::with_capacity(EQ_PRESETS.len() + 1);
    names.push("Custom");
    for p in EQ_PRESETS {
        names.push(p.name);
    }
    names
}

fn hz_caption(hz: u32) -> String {
    if hz < 1000 {
        return hz.to_string();
    }
    let rounded = format!("{:.2}", f64::from(hz) / 1000.0);
    format!("{}k", rounded.trim_end_matches('0').trim_end_matches('.'))
}

impl Editor {
    #[cfg(test)]
    fn build(
        parent: &gtk::Window,
        service: Arc<dyn FileControl>,
        bars_palette: &LiveBars,
    ) -> (gtk::Window, Rc<Self>) {
        let (sheet, editor) = Self::build_sheet(parent, service, bars_palette);
        (
            sheet
                .fallback_window()
                .cloned()
                .expect("test equalizer window must not use overlay host"),
            editor,
        )
    }

    fn build_sheet(
        parent: &gtk::Window,
        service: Arc<dyn FileControl>,
        bars_palette: &LiveBars,
    ) -> (crate::overlay_dialog::Sheet, Rc<Self>) {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        bars_palette.mount(&root, BarsSurface::GraphicEqualizer);
        root.set_margin_top(12);
        root.set_margin_bottom(12);
        root.set_margin_start(12);
        root.set_margin_end(12);
        let sheet = crate::overlay_dialog::Sheet::new(parent, "Equalizer", 940, 490, true);
        sheet.set_child(Some(&root));
        let controls = gtk::Box::new(gtk::Orientation::Vertical, 10);
        controls.set_vexpand(true);
        controls.set_sensitive(false);

        let enabled = gtk::CheckButton::with_label("Enable graphic equalizer");
        enabled.set_visible(false);
        let enable_sw = gtk::Switch::builder().valign(gtk::Align::Center).build();
        enabled
            .bind_property("active", &enable_sw, "active")
            .bidirectional()
            .sync_create()
            .build();

        let top_card = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        top_card.add_css_class("ddb-pref-card");
        top_card.set_valign(gtk::Align::Center);
        let sw_lbl = gtk::Label::builder()
            .label("Enable")
            .valign(gtk::Align::Center)
            .build();
        sw_lbl.add_css_class("heading");
        top_card.append(&enable_sw);
        top_card.append(&sw_lbl);
        top_card.append(&enabled);

        let preset_lbl = gtk::Label::builder()
            .label("Preset")
            .valign(gtk::Align::Center)
            .margin_start(8)
            .build();
        preset_lbl.add_css_class("dim-label");
        let preset_dd = gtk::DropDown::from_strings(&preset_names());
        preset_dd.set_valign(gtk::Align::Center);
        preset_dd.set_selected(1);
        top_card.append(&preset_lbl);
        top_card.append(&preset_dd);

        let toolbar_spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        toolbar_spacer.set_hexpand(true);
        top_card.append(&toolbar_spacer);

        let zero_all = gtk::Button::with_label("Zero All");
        let zero_preamp = gtk::Button::with_label("Zero Preamp");
        let zero_bands = gtk::Button::with_label("Zero Bands");
        for btn in [&zero_all, &zero_preamp, &zero_bands] {
            btn.set_valign(gtk::Align::Center);
            top_card.append(btn);
        }

        let rail_card = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        rail_card.add_css_class("ddb-pref-card");
        rail_card.set_vexpand(true);
        let preamp = gain_control(&rail_card, "Preamp", "Preamp gain (dB)", true);
        let vsep = gtk::Separator::new(gtk::Orientation::Vertical);
        vsep.set_margin_start(4);
        vsep.set_margin_end(4);
        rail_card.append(&vsep);
        rail_card.append(&db_axis_rail());
        let bands = SUPER_EQ_BAND_HZ.map(|hz| {
            gain_control(&rail_card, &hz_caption(hz), &format!("{hz} Hz gain (dB)"), false)
        });
        let curve = build_eq_curve(&preamp, &bands);
        let syncing_preset = Rc::new(Cell::new(false));
        wire_preset_dropdown(&preset_dd, &preamp, &bands, &syncing_preset);

        let scrolled = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .min_content_height(200)
            .vexpand(true)
            .child(&rail_card)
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
        controls.append(&top_card);
        controls.append(&curve);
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
            .single_line_mode(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .height_request(20)
            .build();
        feedback.add_css_class("dim-label");
        let footer = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        footer.add_css_class("ddb-prefs-footer");
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        actions.set_hexpand(true);
        actions.set_halign(gtk::Align::End);
        let retry = gtk::Button::with_label("Retry Save");
        let discard = gtk::Button::with_label("Discard Unsaved Edits");
        let close = gtk::Button::with_label("Close");
        retry.set_visible(false);
        discard.set_visible(false);
        actions.append(&retry);
        actions.append(&discard);
        actions.append(&close);
        footer.append(&actions);
        root.append(&help);
        root.append(&feedback);
        root.append(&footer);

        let editor = Rc::new(Self {
            sheet: sheet.downgrade(),
            service,
            controls,
            enabled,
            preamp,
            bands,
            preset_dd,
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
        sheet.connect_close_request(move || owner.close_requested());
        let weak = sheet.downgrade();
        sheet.on_escape(move || {
            if let Some(sheet) = weak.upgrade() {
                sheet.close();
            }
        });
        let weak = sheet.downgrade();
        close.connect_clicked(move |_| {
            if let Some(sheet) = weak.upgrade() {
                sheet.close();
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
                if let Some(sheet) = editor.sheet.upgrade() {
                    sheet.destroy();
                }
            }
        });
        (sheet, editor)
    }

    fn status(&self, text: &str, error: bool) {
        if error {
            self.feedback.add_css_class("error");
        } else {
            self.feedback.remove_css_class("error");
        }
        self.feedback.set_label(text);
        self.feedback.set_tooltip_text(Some(text));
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
                    let matched = EQ_PRESETS.iter().position(|p| {
                        (p.preamp - values.preset.preamp_db()).abs() < 0.05
                            && p.bands
                                .iter()
                                .zip(values.preset.bands_db())
                                .all(|(a, b)| (a - b).abs() < 0.05)
                    });
                    editor.preset_dd.set_selected(matched.map_or(0, |i| (i + 1) as u32));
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
            set_scale_gain(scale, *gain);
        }
        set_scale_gain(&self.preamp, preset.preamp_db());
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
                if let Some(sheet) = self.sheet.upgrade() {
                    sheet.destroy();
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
        let Some(sheet) = self.sheet.upgrade() else {
            return;
        };
        let Some(window) = sheet.host_window() else {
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
    let root = gtk::Box::new(gtk::Orientation::Vertical, 10);
    let controls = gtk::Box::new(gtk::Orientation::Vertical, 10);
    controls.set_vexpand(true);

    // Top studio bar card: Enable switch, Presets, Reset, Global/Track save actions
    let top_bar = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    top_bar.add_css_class("ddb-pref-card");
    top_bar.set_valign(gtk::Align::Center);
    let enabled = gtk::Switch::builder()
        .valign(gtk::Align::Center)
        .tooltip_text("Enable 18-band Equalizer globally")
        .build();
    let en_label = gtk::Label::builder()
        .label("Enable")
        .valign(gtk::Align::Center)
        .build();
    en_label.add_css_class("heading");
    top_bar.append(&enabled);
    top_bar.append(&en_label);

    let preset_lbl = gtk::Label::builder()
        .label("Preset")
        .valign(gtk::Align::Center)
        .margin_start(6)
        .build();
    preset_lbl.add_css_class("dim-label");
    let preset_dd = gtk::DropDown::from_strings(&preset_names());
    preset_dd.set_valign(gtk::Align::Center);
    preset_dd.set_selected(1);
    top_bar.append(&preset_lbl);
    top_bar.append(&preset_dd);

    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    top_bar.append(&spacer);

    let reset = gtk::Button::with_label("Reset Flat");
    reset.set_valign(gtk::Align::Center);
    reset.set_tooltip_text(Some(
        "Reset preamp and all 18 bands to 0.0 dB (double-click any slider to zero it)",
    ));
    top_bar.append(&reset);

    let footer_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    footer_row.set_valign(gtk::Align::Center);
    let save_track = gtk::Button::with_label("Save Per-Track EQ");
    save_track.set_valign(gtk::Align::Center);
    let save = gtk::Button::with_label("Apply Globally");
    save.add_css_class("suggested-action");
    save.set_valign(gtk::Align::Center);

    // 18-Band Console + Preamp Card
    let rail_card = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    rail_card.add_css_class("ddb-pref-card");
    rail_card.set_vexpand(true);
    let preamp = gain_control(&rail_card, "Preamp", "Preamp gain (dB) — double-click to reset", true);
    let vsep = gtk::Separator::new(gtk::Orientation::Vertical);
    vsep.set_margin_start(4);
    vsep.set_margin_end(4);
    rail_card.append(&vsep);
    rail_card.append(&db_axis_rail());
    let bands = SUPER_EQ_BAND_HZ.map(|hz| {
        gain_control(
            &rail_card,
            &hz_caption(hz),
            &format!("{hz} Hz gain (dB) — double-click to reset"),
            false,
        )
    });

    let curve = build_eq_curve(&preamp, &bands);
    let syncing_preset = Rc::new(Cell::new(false));
    wire_preset_dropdown(&preset_dd, &preamp, &bands, &syncing_preset);

    {
        let preamp_r = preamp.clone();
        let bands_r = bands.clone();
        let dd_r = preset_dd.clone();
        let sync_r = syncing_preset.clone();
        reset.connect_clicked(move |_| {
            sync_r.set(true);
            preamp_r.set_value(0.0);
            for b in &bands_r {
                b.set_value(0.0);
            }
            dd_r.set_selected(1);
            sync_r.set(false);
        });
    }

    let scroll = gtk::ScrolledWindow::builder()
        .child(&rail_card)
        .min_content_height(198)
        .vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Automatic)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .build();

    controls.append(&top_bar);
    controls.append(&curve);
    controls.append(&scroll);
    root.append(&controls);
    let feedback = selected_label("Loading equalizer…");
    feedback.set_single_line_mode(true);
    feedback.set_wrap(false);
    feedback.set_ellipsize(gtk::pango::EllipsizeMode::End);
    feedback.set_hexpand(true);
    feedback.set_height_request(28);
    feedback.set_valign(gtk::Align::Center);
    feedback.add_css_class("dim-label");
    footer_row.append(&feedback);
    footer_row.append(&save_track);
    footer_row.append(&save);
    root.append(&footer_row);
    controls.set_sensitive(false);
    let load = (
        service.clone(),
        feedback.clone(),
        controls.clone(),
        enabled.clone(),
        preamp.clone(),
        bands.clone(),
        syncing_preset.clone(),
        preset_dd.clone(),
    );
    glib::spawn_future_local(async move {
        let (service, feedback, controls, enabled, preamp, bands, sync_p, dd) = load;
        match ask(service, FileRequest::GlobalEqualizerLoad).await {
            Ok(FileReply::GlobalEqualizer(value)) => {
                sync_p.set(true);
                enabled.set_active(value.enabled);
                set_scale_gain(&preamp, value.preset.preamp_db());
                for (band, gain) in bands.iter().zip(value.preset.bands_db()) {
                    set_scale_gain(band, *gain);
                }
                let matched = EQ_PRESETS.iter().position(|p| {
                    (p.preamp - value.preset.preamp_db()).abs() < 0.05
                        && p.bands
                            .iter()
                            .zip(value.preset.bands_db())
                            .all(|(a, b)| (a - b).abs() < 0.05)
                });
                dd.set_selected(matched.map_or(0, |i| (i + 1) as u32));
                sync_p.set(false);
                controls.set_sensitive(true);
                feedback.set_text(
                    "Drag sliders or draw on the curve · Double-click a band to reset.",
                );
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
                    let msg = delivery_message(delivery);
                    status.set_text(msg);
                    status.set_tooltip_text(Some(msg));
                }
                Err(error) => {
                    status.set_tooltip_text(Some(&error));
                    status.set_text(&error);
                }
                _ => {
                    let msg = "The file service did not confirm the global equalizer.";
                    status.set_text(msg);
                    status.set_tooltip_text(Some(msg));
                }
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
