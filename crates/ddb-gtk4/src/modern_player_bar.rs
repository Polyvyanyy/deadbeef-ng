//! Modern GNOME / Adwaita bottom Now Playing bar with shared artwork loading.
use crate::{
    artwork, chrome,
    files::{BatchThreeReply, BatchThreeRequest, FileControl, TrackActionTarget},
};
use ddb_core::{Command, Control, LoopMode, PlaybackStatus, SeekTarget, ShuffleMode, Snapshot};
use ddb_plugin_api::Track;
use gtk::{gdk, gdk_pixbuf, gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

fn tag_value<'a>(track: &'a Track, key: &str) -> Option<&'a str> {
    if let Some(val) = track
        .tags
        .get(key)
        .and_then(|vals| vals.iter().find(|v| !v.trim().is_empty()))
    {
        return Some(val.trim());
    }
    track.tags.iter().find_map(|(k, vals)| {
        k.eq_ignore_ascii_case(key)
            .then(|| vals.iter().find(|v| !v.trim().is_empty()).map(|s| s.trim()))
            .flatten()
    })
}

fn filename_fallback(uri: &str) -> String {
    let trimmed = uri.strip_prefix("file://").unwrap_or(uri);
    let tail = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let stem = tail
        .rsplit_once('.')
        .filter(|(left, _)| !left.is_empty())
        .map_or(tail, |(left, _)| left);
    if stem.is_empty() {
        "Unknown Track".to_owned()
    } else {
        stem.to_owned()
    }
}

/// Returns `(title, artist, album, year_and_genre)`.
pub(crate) fn track_meta(track: &Track) -> (String, String, String, String) {
    let title = tag_value(track, "title")
        .map(str::to_owned)
        .unwrap_or_else(|| filename_fallback(&track.key.uri));
    let artist = tag_value(track, "artist")
        .or_else(|| tag_value(track, "albumartist"))
        .or_else(|| tag_value(track, "album artist"))
        .or_else(|| tag_value(track, "performer"))
        .unwrap_or("Unknown Artist")
        .to_owned();
    let album = tag_value(track, "album").unwrap_or_default().to_owned();
    let year = tag_value(track, "date").or_else(|| tag_value(track, "year"));
    let genre = tag_value(track, "genre");
    let year_genre = match (year, genre) {
        (Some(y), Some(g)) => format!("{y} · {g}"),
        (Some(y), None) => y.to_owned(),
        (None, Some(g)) => g.to_owned(),
        (None, None) => String::new(),
    };
    (title, artist, album, year_genre)
}

fn icon_btn(icon: &str, tip: &str) -> gtk::Button {
    let btn = gtk::Button::from_icon_name(icon);
    btn.add_css_class("flat");
    btn.add_css_class("ddb-icon-btn");
    btn.set_halign(gtk::Align::Center);
    btn.set_valign(gtk::Align::Center);
    btn.set_tooltip_text(Some(tip));
    btn.update_property(&[gtk::accessible::Property::Label(tip)]);
    btn
}

const PLAYER_BAR_ART_SIZE: i32 = 80;

#[derive(Clone)]
pub(crate) struct ArtView {
    pub stack: gtk::Stack,
    canvas: gtk::DrawingArea,
    pixbuf: Rc<RefCell<Option<gdk_pixbuf::Pixbuf>>>,
}

#[derive(Clone)]
struct WeakArtView {
    stack: glib::WeakRef<gtk::Stack>,
    canvas: glib::WeakRef<gtk::DrawingArea>,
    pixbuf: std::rc::Weak<RefCell<Option<gdk_pixbuf::Pixbuf>>>,
}

impl ArtView {
    pub fn new(size: i32, placeholder_px: i32, alt_text: &str) -> Self {
        let stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .transition_duration(160)
            .hhomogeneous(true)
            .vhomogeneous(true)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .hexpand(false)
            .vexpand(false)
            .build();
        stack.set_size_request(size, size);

        let placeholder = gtk::Image::from_icon_name("audio-x-generic-symbolic");
        placeholder.set_pixel_size(placeholder_px);
        placeholder.set_halign(gtk::Align::Center);
        placeholder.set_valign(gtk::Align::Center);
        placeholder.add_css_class("dim-label");

        let pixbuf: Rc<RefCell<Option<gdk_pixbuf::Pixbuf>>> = Rc::new(RefCell::new(None));
        let canvas = gtk::DrawingArea::builder()
            .content_width(size)
            .content_height(size)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .hexpand(false)
            .vexpand(false)
            .build();
        canvas.update_property(&[gtk::accessible::Property::Label(alt_text)]);
        {
            let pb_cell = pixbuf.clone();
            canvas.set_draw_func(move |_, cr, width, height| {
                let borrow = pb_cell.borrow();
                let Some(pb) = borrow.as_ref() else {
                    return;
                };
                let w = f64::from(width);
                let h = f64::from(height);
                let pw = f64::from(pb.width());
                let ph = f64::from(pb.height());
                if w <= 0.0 || h <= 0.0 || pw <= 0.0 || ph <= 0.0 {
                    return;
                }
                let scale = (w / pw).max(h / ph);
                let dx = (w - pw * scale) * 0.5;
                let dy = (h - ph * scale) * 0.5;
                cr.rectangle(0.0, 0.0, w, h);
                cr.clip();
                cr.translate(dx, dy);
                cr.scale(scale, scale);
                cr.set_source_pixbuf(pb, 0.0, 0.0);
                let _ = cr.paint();
            });
        }

        stack.add_named(&placeholder, Some("placeholder"));
        stack.add_named(&canvas, Some("art"));
        stack.set_visible_child_name("placeholder");

        Self {
            stack,
            canvas,
            pixbuf,
        }
    }

    pub fn clear(&self) {
        *self.pixbuf.borrow_mut() = None;
        self.canvas.queue_draw();
        self.stack.set_visible_child_name("placeholder");
    }

    fn scale_factor(&self) -> i32 {
        self.canvas.scale_factor().max(1)
    }

    fn downgrade(&self) -> WeakArtView {
        WeakArtView {
            stack: self.stack.downgrade(),
            canvas: self.canvas.downgrade(),
            pixbuf: Rc::downgrade(&self.pixbuf),
        }
    }
}

impl WeakArtView {
    fn set_pixbuf(&self, pb: &gdk_pixbuf::Pixbuf) {
        if let (Some(stack), Some(canvas), Some(slot)) = (
            self.stack.upgrade(),
            self.canvas.upgrade(),
            self.pixbuf.upgrade(),
        ) {
            *slot.borrow_mut() = Some(pb.clone());
            canvas.queue_draw();
            stack.set_visible_child_name("art");
        }
    }
}

pub(crate) struct ModernPlayerBar {
    pub widget: gtk::Box,
    seek: gtk::Scale,
    markers: Cell<Option<(u64, u64, Option<u64>)>>,
    elapsed_label: gtk::Label,
    duration_btn: gtk::Button,
    duration_label: gtk::Label,
    show_remaining: Rc<Cell<bool>>,
    last_clock: Rc<Cell<Option<(u64, u64)>>>,
    art: ArtView,
    title_label: gtk::Label,
    subtitle_label: gtk::Label,
    quality_btn: gtk::Button,
    stop_btn: gtk::Button,
    play_pause_btn: gtk::Button,
    shuffle: gtk::MenuButton,
    repeat: gtk::MenuButton,
    lyrics_btn: gtk::Button,
    queue_btn: gtk::Button,
    eq_btn: gtk::Button,
    queue_count_label: gtk::Label,
    mute_btn: gtk::Button,
    volume_area: gtk::DrawingArea,
    vol_pct: Rc<Cell<f64>>,
    vol_writable: Rc<Cell<bool>>,
    last_nonzero_vol: Rc<Cell<f64>>,
    updating: Rc<Cell<bool>>,
    files: Option<Arc<dyn FileControl>>,
    art_state: Rc<RefCell<Option<(Option<TrackActionTarget>, i32, u64)>>>,
    art_target: Rc<RefCell<Option<TrackActionTarget>>>,
}

impl ModernPlayerBar {
    pub fn new(
        player: Arc<dyn Control>,
        files: Option<Arc<dyn FileControl>>,
        on_toggle_inspector: impl Fn() + 'static,
        on_switch_view: impl Fn(&str) + 'static,
        on_signal_path: impl Fn() + 'static,
    ) -> Self {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 2);
        widget.add_css_class("ddb-player-bar");
        widget.set_vexpand(false);
        widget.set_valign(gtk::Align::End);

        // Top sleek seek row
        let seek_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        seek_row.set_margin_start(4);
        seek_row.set_margin_end(4);
        let elapsed_label = gtk::Label::builder()
            .label("0:00")
            .width_chars(6)
            .xalign(0.0)
            .valign(gtk::Align::Center)
            .build();
        elapsed_label.add_css_class("numeric");
        elapsed_label.add_css_class("dim-label");

        let seek = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.001);
        seek.add_css_class("ddb-seek-scale");
        seek.add_css_class(crate::appearance::palette::SEEK_BAR_CLASS);
        seek.update_property(&[gtk::accessible::Property::Label("Seek position")]);
        seek.set_draw_value(false);
        seek.set_hexpand(true);
        seek.set_valign(gtk::Align::Center);

        let show_remaining = Rc::new(Cell::new(false));
        let last_clock: Rc<Cell<Option<(u64, u64)>>> = Rc::new(Cell::new(None));
        let duration_label = gtk::Label::builder()
            .label("0:00")
            .width_chars(6)
            .xalign(1.0)
            .valign(gtk::Align::Center)
            .build();
        duration_label.add_css_class("numeric");
        duration_label.add_css_class("dim-label");
        let duration_btn = gtk::Button::builder()
            .child(&duration_label)
            .valign(gtk::Align::Center)
            .tooltip_text("Click to toggle total / remaining time")
            .build();
        duration_btn.add_css_class("flat");
        duration_btn.add_css_class("ddb-time-btn");
        {
            let rem_flag = show_remaining.clone();
            let clock = last_clock.clone();
            let dur_lbl = duration_label.downgrade();
            duration_btn.connect_clicked(move |_| {
                let next = !rem_flag.get();
                rem_flag.set(next);
                if let (Some((elapsed_secs, total_secs)), Some(lbl)) =
                    (clock.get(), dur_lbl.upgrade())
                {
                    let text = if next {
                        format!("-{}", chrome::clock_text(total_secs.saturating_sub(elapsed_secs)))
                    } else {
                        chrome::clock_text(total_secs)
                    };
                    lbl.set_label(&text);
                }
            });
        }

        seek_row.append(&elapsed_label);
        seek_row.append(&seek);
        seek_row.append(&duration_btn);
        widget.append(&seek_row);

        // Bottom 3-column control row with dead-center transport
        let controls_row = gtk::CenterBox::new();
        controls_row.set_margin_top(1);

        // Left: Album art + Title / Artist · Album + Quality badge
        let left_box = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        left_box.set_valign(gtk::Align::Center);

        let art = ArtView::new(PLAYER_BAR_ART_SIZE, 28, "Album cover");

        let art_btn = gtk::Button::builder()
            .child(&art.stack)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .hexpand(false)
            .vexpand(false)
            .tooltip_text("Toggle Now Playing panel")
            .build();
        art_btn.add_css_class("flat");
        art_btn.add_css_class("ddb-art-frame");
        art_btn.set_overflow(gtk::Overflow::Hidden);
        art_btn.connect_clicked(move |_| on_toggle_inspector());

        let info_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
        info_box.set_valign(gtk::Align::Center);
        info_box.set_hexpand(true);
        let title_label = gtk::Label::builder()
            .label("Not Playing")
            .xalign(0.0)
            .max_width_chars(34)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        title_label.add_css_class("heading");
        let subtitle_label = gtk::Label::builder()
            .label("Select a track to start listening")
            .xalign(0.0)
            .max_width_chars(38)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        subtitle_label.add_css_class("dim-label");
        info_box.append(&title_label);
        info_box.append(&subtitle_label);

        let quality_btn = gtk::Button::builder()
            .tooltip_text("Open Signal Path & audio diagnostics")
            .valign(gtk::Align::Center)
            .margin_end(8)
            .visible(false)
            .build();
        quality_btn.add_css_class("ddb-quality-pill");
        quality_btn.connect_clicked(move |_| on_signal_path());

        left_box.append(&art_btn);
        left_box.append(&info_box);
        left_box.append(&quality_btn);
        controls_row.set_start_widget(Some(&left_box));

        // Center: Transport controls
        let center_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        center_box.set_halign(gtk::Align::Center);
        center_box.set_valign(gtk::Align::Center);

        let shuffle = gtk::MenuButton::builder()
            .icon_name("media-playlist-shuffle-symbolic")
            .tooltip_text("Shuffle mode")
            .valign(gtk::Align::Center)
            .has_frame(false)
            .menu_model(&chrome::mode_menu("win.shuffle", chrome::SHUFFLE_OPTIONS))
            .build();
        shuffle.add_css_class("ddb-icon-btn");

        let stop_btn = icon_btn("media-playback-stop-symbolic", "Stop playback");
        let prev_btn = icon_btn("media-skip-backward-symbolic", "Previous track");
        let play_pause_btn = gtk::Button::from_icon_name("media-playback-start-symbolic");
        play_pause_btn.add_css_class("ddb-play-btn");
        play_pause_btn.set_halign(gtk::Align::Center);
        play_pause_btn.set_valign(gtk::Align::Center);
        play_pause_btn.set_tooltip_text(Some("Play / Pause"));
        play_pause_btn.update_property(&[gtk::accessible::Property::Label("Play or Pause")]);
        let next_btn = icon_btn("media-skip-forward-symbolic", "Next track");

        let repeat = gtk::MenuButton::builder()
            .icon_name("media-playlist-repeat-symbolic")
            .tooltip_text("Repeat mode")
            .valign(gtk::Align::Center)
            .has_frame(false)
            .menu_model(&chrome::mode_menu("win.repeat", chrome::REPEAT_OPTIONS))
            .build();
        repeat.add_css_class("ddb-icon-btn");

        for (btn, cmd) in [
            (&stop_btn, Command::Stop),
            (&prev_btn, Command::Prev),
            (&play_pause_btn, Command::Toggle),
            (&next_btn, Command::Next),
        ] {
            let ctrl = player.clone();
            btn.connect_clicked(move |_| {
                let _ = ctrl.try_command(cmd.clone());
            });
        }

        center_box.append(&shuffle);
        center_box.append(&stop_btn);
        center_box.append(&prev_btn);
        center_box.append(&play_pause_btn);
        center_box.append(&next_btn);
        center_box.append(&repeat);
        controls_row.set_center_widget(Some(&center_box));

        // Right: Quick view buttons + Mute & Volume
        let right_box = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        right_box.set_halign(gtk::Align::End);
        right_box.set_valign(gtk::Align::Center);

        let switch_view = Rc::new(on_switch_view);
        let lyrics_btn = icon_btn("format-justify-left-symbolic", "Lyrics");
        {
            let sw = switch_view.clone();
            lyrics_btn.connect_clicked(move |_| sw("lyrics"));
        }

        let queue_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        queue_box.set_halign(gtk::Align::Center);
        queue_box.set_valign(gtk::Align::Center);
        let queue_img = gtk::Image::from_icon_name("media-playlist-consecutive-symbolic");
        queue_img.set_halign(gtk::Align::Center);
        queue_img.set_valign(gtk::Align::Center);
        queue_box.append(&queue_img);
        let queue_count_label = gtk::Label::new(None);
        queue_count_label.add_css_class("ddb-count-pill");
        queue_count_label.set_margin_start(4);
        queue_count_label.set_valign(gtk::Align::Center);
        queue_count_label.set_visible(false);
        queue_box.append(&queue_count_label);
        let queue_btn = gtk::Button::builder()
            .child(&queue_box)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .tooltip_text("Playback Queue")
            .build();
        queue_btn.add_css_class("flat");
        queue_btn.add_css_class("ddb-icon-btn");
        {
            let sw = switch_view.clone();
            queue_btn.connect_clicked(move |_| sw("queue"));
        }

        let eq_btn = icon_btn(crate::adwaita_theme::EQUALIZER_ICON, "Equalizer");
        {
            let sw = switch_view;
            eq_btn.connect_clicked(move |_| sw("equalizer"));
        }

        let mute_btn = icon_btn("audio-volume-high-symbolic", "Mute / Unmute");

        let vol_pct = Rc::new(Cell::new(100.0_f64));
        let vol_writable = Rc::new(Cell::new(true));
        let vol_hovered = Rc::new(Cell::new(false));
        let vol_dragging = Rc::new(Cell::new(false));
        let last_nonzero_vol = Rc::new(Cell::new(75.0));

        let volume_area = gtk::DrawingArea::builder()
            .content_width(106)
            .content_height(28)
            .valign(gtk::Align::Center)
            .focusable(true)
            .build();
        volume_area.add_css_class("ddb-volume-ramp");
        volume_area.add_css_class("ddb-accent-fg");
        volume_area.add_css_class(crate::appearance::palette::VOLUME_BAR_CLASS);
        volume_area.set_cursor_from_name(Some("pointer"));
        volume_area.update_property(&[gtk::accessible::Property::Label("Volume")]);

        {
            let pct_draw = vol_pct.clone();
            let wr_draw = vol_writable.clone();
            let hov_draw = vol_hovered.clone();
            let drg_draw = vol_dragging.clone();
            volume_area.set_draw_func(move |area, cr, width, height| {
                let w = f64::from(width);
                let h = f64::from(height);
                if w <= 8.0 || h <= 6.0 {
                    return;
                }
                let dark = crate::adwaita_theme::is_dark(area);
                let writable = wr_draw.get();
                let active_ui = hov_draw.get() || drg_draw.get();

                if crate::adwaita_theme::is_matrix(area) {
                    let round_rect = |cr: &gtk::cairo::Context, x: f64, y: f64, rw: f64, rh: f64, rad: f64| {
                        let r = rad.min(rw * 0.5).min(rh * 0.5);
                        cr.new_sub_path();
                        cr.arc(x + r, y + r, r, std::f64::consts::PI, 1.5 * std::f64::consts::PI);
                        cr.arc(x + rw - r, y + r, r, 1.5 * std::f64::consts::PI, 0.0);
                        cr.arc(x + rw - r, y + rh - r, r, 0.0, 0.5 * std::f64::consts::PI);
                        cr.arc(x + r, y + rh - r, r, 0.5 * std::f64::consts::PI, std::f64::consts::PI);
                        cr.close_path();
                    };

                    // Dark recessed VFD glass bezel (stays dark in both Dark and Light modes)
                    round_rect(cr, 0.5, 1.0, w - 1.0, h - 2.0, 5.0);
                    let bg = gtk::cairo::LinearGradient::new(0.0, 1.0, 0.0, h - 1.0);
                    bg.add_color_stop_rgba(0.0, 0.043, 0.067, 0.106, 1.0);
                    bg.add_color_stop_rgba(1.0, 0.063, 0.098, 0.153, 1.0);
                    let _ = cr.set_source(&bg);
                    let _ = cr.fill_preserve();
                    cr.set_source_rgba(0.0, 0.0, 0.0, 0.72);
                    cr.set_line_width(1.0);
                    let _ = cr.stroke();

                    // Bottom metallic catchlight
                    cr.move_to(5.0, h - 1.2);
                    cr.line_to(w - 5.0, h - 1.2);
                    cr.set_source_rgba(0.424, 0.486, 0.549, if active_ui { 0.36 } else { 0.24 });
                    cr.set_line_width(1.0);
                    let _ = cr.stroke();

                    let cols: usize = 14;
                    let rows: usize = 5;
                    let pad_x = 7.0;
                    let pad_y = 5.0;
                    let gap_x = 2.0;
                    let gap_y = 1.6;
                    let cell_w = ((w - pad_x * 2.0 - gap_x * (cols - 1) as f64) / cols as f64).clamp(2.4, 5.0);
                    let cell_h = ((h - pad_y * 2.0 - gap_y * (rows - 1) as f64) / rows as f64).clamp(2.0, 3.6);
                    let grid_w = cols as f64 * cell_w + (cols - 1) as f64 * gap_x;
                    let grid_h = rows as f64 * cell_h + (rows - 1) as f64 * gap_y;
                    let x0 = (w - grid_w) * 0.5;
                    let y0 = (h - grid_h) * 0.5;

                    let pct = pct_draw.get().clamp(0.0, 100.0);
                    let lit_cols = if pct <= 0.5 {
                        0.0
                    } else {
                        (pct / 100.0) * cols as f64
                    };

                    let acc = area.color();
                    let (mut ar, mut ag, mut ab) = if !writable {
                        (0.48, 0.56, 0.62)
                    } else {
                        (f64::from(acc.red()), f64::from(acc.green()), f64::from(acc.blue()))
                    };
                    let peak = ar.max(ag).max(ab).max(0.001);
                    if writable && peak < 0.94 {
                        let scale = 0.94 / peak;
                        ar = (ar * scale).clamp(0.0, 1.0);
                        ag = (ag * scale).clamp(0.0, 1.0);
                        ab = (ab * scale).clamp(0.0, 1.0);
                    }
                    if writable {
                        ar = ar * 0.82 + 0.18;
                        ag = ag * 0.82 + 0.18;
                        ab = ab * 0.82 + 0.18;
                    }

                    for c in 0..cols {
                        let cx = x0 + c as f64 * (cell_w + gap_x);
                        let t = c as f64 / (cols - 1) as f64;
                        let ramp_rows = (1.0 + t * (rows - 1) as f64).round() as usize;
                        let col_fill = (lit_cols - c as f64).clamp(0.0, 1.0);
                        for r in 0..rows {
                            let row_from_bottom = rows - 1 - r;
                            let cy = y0 + r as f64 * (cell_h + gap_y);
                            let in_ramp = row_from_bottom < ramp_rows;
                            if in_ramp && col_fill > 0.001 {
                                let intensity = if !writable {
                                    0.45
                                } else {
                                    (if active_ui { 1.0 } else { 0.92 }) * (0.38 + 0.62 * col_fill)
                                };
                                // 1. Soft outer LED bloom halo
                                round_rect(cr, cx - 1.5, cy - 1.5, cell_w + 3.0, cell_h + 3.0, 1.6);
                                cr.set_source_rgba(ar, ag, ab, 0.22 * intensity);
                                let _ = cr.fill();
                                // 2. Crisp discrete square LED core
                                round_rect(cr, cx, cy, cell_w, cell_h, 0.75);
                                cr.set_source_rgba(ar, ag, ab, 0.96 * intensity);
                                let _ = cr.fill();
                                // 3. Hot-white inner specular dot
                                let sw = (cell_w * 0.42).max(1.0);
                                let sh = (cell_h * 0.40).max(0.8);
                                cr.rectangle(cx + (cell_w - sw) * 0.5, cy + (cell_h - sh) * 0.5, sw, sh);
                                cr.set_source_rgba(1.0, 1.0, 1.0, 0.46 * intensity);
                                let _ = cr.fill();
                            } else {
                                // Dim off-pixel cell
                                round_rect(cr, cx, cy, cell_w, cell_h, 0.75);
                                cr.set_source_rgba(0.098, 0.145, 0.212, if in_ramp { 0.95 } else { 0.58 });
                                let _ = cr.fill();
                            }
                        }
                    }
                    return;
                }

                let bars: usize = 15;
                let pad_x = 5.0;
                let gap = 2.6;
                let usable_w = (w - pad_x * 2.0).max(20.0);
                let bar_w = ((usable_w - gap * (bars - 1) as f64) / bars as f64).clamp(2.2, 5.0);
                let total_w = bars as f64 * bar_w + (bars - 1) as f64 * gap;
                let x0 = (w - total_w) * 0.5;

                let min_h = 4.0;
                let max_h = (h - 8.0).clamp(12.0, 19.0);
                let y_base = (h + max_h) * 0.5;

                let pct = pct_draw.get().clamp(0.0, 100.0);
                let exact = if pct <= 0.5 {
                    0.0
                } else {
                    (pct / 100.0) * bars as f64
                };

                let (tr, tg, tb, ta) = if dark {
                    (1.0, 1.0, 1.0, if active_ui { 0.22 } else { 0.16 })
                } else {
                    (0.0, 0.0, 0.0, if active_ui { 0.18 } else { 0.13 })
                };
                let acc = area.color();
                let (ar, ag, ab) = if !writable {
                    if dark { (0.55, 0.55, 0.58) } else { (0.45, 0.45, 0.48) }
                } else {
                    (f64::from(acc.red()), f64::from(acc.green()), f64::from(acc.blue()))
                };

                for i in 0..bars {
                    let t = i as f64 / (bars - 1) as f64;
                    let bh = min_h + t * (max_h - min_h);
                    let bx = x0 + i as f64 * (bar_w + gap);
                    let by = y_base - bh;
                    let r = (bar_w * 0.48).min(bh * 0.48);

                    cr.new_sub_path();
                    cr.arc(bx + r, by + r, r, std::f64::consts::PI, 1.5 * std::f64::consts::PI);
                    cr.arc(bx + bar_w - r, by + r, r, 1.5 * std::f64::consts::PI, 0.0);
                    cr.arc(bx + bar_w - r, by + bh - r, r, 0.0, 0.5 * std::f64::consts::PI);
                    cr.arc(bx + r, by + bh - r, r, 0.5 * std::f64::consts::PI, std::f64::consts::PI);
                    cr.close_path();

                    let fill = (exact - i as f64).clamp(0.0, 1.0);
                    let mut alpha_scale = if !writable {
                        0.45
                    } else if active_ui {
                        1.0
                    } else {
                        0.86
                    };
                    if fill <= 0.001 {
                        cr.set_source_rgba(tr, tg, tb, ta * alpha_scale);
                    } else {
                        if fill < 1.0 {
                            alpha_scale *= 0.35 + 0.65 * fill;
                        }
                        cr.set_source_rgba(ar, ag, ab, alpha_scale);
                    }
                    let _ = cr.fill();
                }
            });
        }

        let updating = Rc::new(Cell::new(false));

        let in_seek = updating.clone();
        let seek_player = player.clone();
        seek.connect_value_changed(move |slider| {
            if in_seek.get() {
                return;
            }
            let head = seek_player.snapshot().playhead;
            if head.seekable {
                if let Some(length) = head.length_frames {
                    let target =
                        SeekTarget::AbsoluteFrames((slider.value() * length as f64).round() as u64);
                    let _ = seek_player.try_command(Command::Seek {
                        epoch: head.epoch,
                        target,
                    });
                }
            }
        });

        let apply_vol = {
            let player = player.clone();
            let pct_cell = vol_pct.clone();
            let wr_cell = vol_writable.clone();
            let mem_vol = last_nonzero_vol.clone();
            let area_weak = volume_area.downgrade();
            Rc::new(move |next_pct: f64| {
                if !wr_cell.get() || !player.snapshot().playhead.volume_writable {
                    return;
                }
                let pct = next_pct.clamp(0.0, 100.0).round();
                pct_cell.set(pct);
                if pct >= 1.0 {
                    mem_vol.set(pct);
                }
                if let Some(area) = area_weak.upgrade() {
                    area.set_tooltip_text(Some(&format!("Volume: {}%", pct as i32)));
                    area.queue_draw();
                }
                let _ = player.try_command(Command::SetGain(ddb_dsp::percent_to_linear(pct)));
            })
        };

        let x_to_pct = |area: &gtk::DrawingArea, x: f64| -> f64 {
            let w = f64::from(area.width()).max(20.0);
            let pad = 6.0;
            let span = (w - pad * 2.0).max(8.0);
            let norm = ((x - pad) / span).clamp(0.0, 1.0);
            if norm <= 0.03 {
                0.0
            } else if norm >= 0.97 {
                100.0
            } else {
                norm * 100.0
            }
        };

        let drag = gtk::GestureDrag::new();
        drag.set_button(gdk::BUTTON_PRIMARY);
        let drag_start_x = Rc::new(Cell::new(0.0_f64));
        {
            let start_x = drag_start_x.clone();
            let drg = vol_dragging.clone();
            let area_weak = volume_area.downgrade();
            let set_vol = apply_vol.clone();
            drag.connect_drag_begin(move |_, x, _| {
                start_x.set(x);
                drg.set(true);
                if let Some(area) = area_weak.upgrade() {
                    set_vol(x_to_pct(&area, x));
                }
            });
        }
        {
            let start_x = drag_start_x;
            let area_weak = volume_area.downgrade();
            let set_vol = apply_vol.clone();
            drag.connect_drag_update(move |_, offset_x, _| {
                if let Some(area) = area_weak.upgrade() {
                    set_vol(x_to_pct(&area, start_x.get() + offset_x));
                }
            });
        }
        {
            let drg = vol_dragging.clone();
            let area_weak = volume_area.downgrade();
            drag.connect_drag_end(move |_, _, _| {
                drg.set(false);
                if let Some(area) = area_weak.upgrade() {
                    area.queue_draw();
                }
            });
        }
        volume_area.add_controller(drag);

        let motion = gtk::EventControllerMotion::new();
        {
            let hov = vol_hovered.clone();
            let area_weak = volume_area.downgrade();
            motion.connect_enter(move |_, _, _| {
                hov.set(true);
                if let Some(area) = area_weak.upgrade() {
                    area.queue_draw();
                }
            });
        }
        {
            let hov = vol_hovered;
            let area_weak = volume_area.downgrade();
            motion.connect_leave(move |_| {
                hov.set(false);
                if let Some(area) = area_weak.upgrade() {
                    area.queue_draw();
                }
            });
        }
        volume_area.add_controller(motion);

        let scroll = gtk::EventControllerScroll::new(
            gtk::EventControllerScrollFlags::VERTICAL
                | gtk::EventControllerScrollFlags::HORIZONTAL,
        );
        {
            let pct_cell = vol_pct.clone();
            let set_vol = apply_vol.clone();
            scroll.connect_scroll(move |_, dx, dy| {
                let delta = if dy.abs() >= dx.abs() { -dy } else { dx };
                if delta.abs() > 0.01 {
                    let step = if delta > 0.0 { 5.0 } else { -5.0 };
                    set_vol((pct_cell.get() + step).clamp(0.0, 100.0));
                }
                glib::Propagation::Stop
            });
        }
        volume_area.add_controller(scroll);

        let keys = gtk::EventControllerKey::new();
        {
            let pct_cell = vol_pct.clone();
            let set_vol = apply_vol;
            keys.connect_key_pressed(move |_, key, _, _| {
                let step = match key {
                    gdk::Key::Left | gdk::Key::Down | gdk::Key::KP_Subtract => Some(-5.0),
                    gdk::Key::Right | gdk::Key::Up | gdk::Key::KP_Add => Some(5.0),
                    _ => None,
                };
                if let Some(delta) = step {
                    set_vol((pct_cell.get() + delta).clamp(0.0, 100.0));
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            });
        }
        volume_area.add_controller(keys);

        let mute_player = player.clone();
        let mute_mem = last_nonzero_vol.clone();
        mute_btn.connect_clicked(move |_| {
            let head = mute_player.snapshot().playhead;
            if !head.volume_writable {
                return;
            }
            let cur = ddb_dsp::linear_to_percent(head.linear_gain);
            let next_pct = if cur > 0.5 {
                mute_mem.set(cur);
                0.0
            } else {
                mute_mem.get().max(25.0)
            };
            let _ = mute_player.try_command(Command::SetGain(ddb_dsp::percent_to_linear(next_pct)));
        });

        let vol_sep = gtk::Separator::new(gtk::Orientation::Vertical);
        vol_sep.set_margin_start(4);
        vol_sep.set_margin_end(4);
        vol_sep.set_margin_top(6);
        vol_sep.set_margin_bottom(6);
        right_box.append(&lyrics_btn);
        right_box.append(&queue_btn);
        right_box.append(&eq_btn);
        right_box.append(&vol_sep);
        right_box.append(&mute_btn);
        right_box.append(&volume_area);
        controls_row.set_end_widget(Some(&right_box));

        widget.append(&controls_row);

        Self {
            widget,
            seek,
            markers: Cell::new(None),
            elapsed_label,
            duration_btn,
            duration_label,
            show_remaining,
            last_clock,
            art,
            title_label,
            subtitle_label,
            quality_btn,
            stop_btn,
            play_pause_btn,
            shuffle,
            repeat,
            lyrics_btn,
            queue_btn,
            eq_btn,
            queue_count_label,
            mute_btn,
            volume_area,
            vol_pct,
            vol_writable,
            last_nonzero_vol,
            updating,
            files,
            art_state: Rc::new(RefCell::new(None)),
            art_target: Rc::new(RefCell::new(None)),
        }
    }

    pub fn set_active_view(&self, view: &str) {
        for (btn, id) in [
            (&self.lyrics_btn, "lyrics"),
            (&self.queue_btn, "queue"),
            (&self.eq_btn, "equalizer"),
        ] {
            let active = view == id;
            if btn.has_css_class("active-mode") != active {
                if active {
                    btn.add_css_class("active-mode");
                } else {
                    btn.remove_css_class("active-mode");
                }
            }
        }
    }

    pub fn refresh(
        &self,
        state: &Snapshot,
        inspector_art: Option<&ArtView>,
        banner_art: Option<&ArtView>,
    ) {
        let playback = crate::model::PlaybackControlsView::from(state);
        let head = playback.playhead;
        self.stop_btn.set_sensitive(head.status != PlaybackStatus::Stopped);

        let play_icon = if matches!(head.status, PlaybackStatus::Playing | PlaybackStatus::Buffering)
        {
            "media-playback-pause-symbolic"
        } else {
            "media-playback-start-symbolic"
        };
        if self.play_pause_btn.icon_name().as_deref() != Some(play_icon) {
            self.play_pause_btn.set_icon_name(play_icon);
        }

        let range = playback
            .controls
            .repeat_ab
            .filter(|r| r.epoch == head.epoch);
        let markers = head
            .length_frames
            .filter(|length| *length > 0)
            .zip(range)
            .map(|(length, range)| (length, range.a, range.b));
        if self.markers.replace(markers) != markers {
            self.seek.clear_marks();
            if let Some((length, a, b)) = markers {
                self.seek.add_mark(
                    a as f64 / length as f64,
                    gtk::PositionType::Bottom,
                    Some("A"),
                );
                if let Some(b) = b {
                    self.seek.add_mark(
                        b as f64 / length as f64,
                        gtk::PositionType::Bottom,
                        Some("B"),
                    );
                }
            }
        }

        self.updating.set(true);
        self.seek.set_sensitive(head.seekable);
        self.seek.set_value(
            head.length_frames
                .filter(|&frames| frames > 0)
                .map_or(0.0, |frames| head.position_frames as f64 / frames as f64),
        );
        let vol_pct = ddb_dsp::linear_to_percent(head.linear_gain).clamp(0.0, 100.0);
        if vol_pct >= 1.0 {
            self.last_nonzero_vol.set(vol_pct);
        }
        let changed = (self.vol_pct.replace(vol_pct) - vol_pct).abs() > 0.1
            || self.vol_writable.replace(head.volume_writable) != head.volume_writable;
        if changed {
            self.volume_area.set_cursor_from_name(
                head.volume_writable.then_some("pointer"),
            );
            self.volume_area.queue_draw();
        }
        self.updating.set(false);
        if head.volume_writable {
            self.volume_area
                .set_tooltip_text(Some(&format!("Volume: {}%", vol_pct.round() as i32)));
        } else {
            self.volume_area
                .set_tooltip_text(Some("This output does not allow volume changes"));
        }

        let vol_icon = if vol_pct <= 0.5 {
            "audio-volume-muted-symbolic"
        } else if vol_pct < 34.0 {
            "audio-volume-low-symbolic"
        } else if vol_pct < 67.0 {
            "audio-volume-medium-symbolic"
        } else {
            "audio-volume-high-symbolic"
        };
        if self.mute_btn.icon_name().as_deref() != Some(vol_icon) {
            self.mute_btn.set_icon_name(vol_icon);
        }

        let unit = u64::from(head.rate_hz.max(1));
        let elapsed_secs = head.position_frames / unit;
        let elapsed = chrome::clock_text(elapsed_secs);
        if self.elapsed_label.label() != elapsed {
            self.elapsed_label.set_label(&elapsed);
        }
        let duration_str = match head.length_frames {
            Some(total_frames) => {
                let total_secs = total_frames / unit;
                self.last_clock.set(Some((elapsed_secs, total_secs)));
                if self.show_remaining.get() {
                    let rem = total_secs.saturating_sub(elapsed_secs);
                    format!("-{}", chrome::clock_text(rem))
                } else {
                    chrome::clock_text(total_secs)
                }
            }
            None => {
                self.last_clock.set(None);
                "--:--".to_owned()
            }
        };
        if self.duration_label.label() != duration_str {
            self.duration_label.set_label(&duration_str);
        }
        self.duration_btn
            .set_sensitive(head.length_frames.is_some());

        for (btn, active) in [
            (&self.repeat, playback.repeat != LoopMode::None),
            (&self.shuffle, playback.shuffle != ShuffleMode::None),
        ] {
            if btn.has_css_class("active-mode") != active {
                if active {
                    btn.add_css_class("active-mode");
                } else {
                    btn.remove_css_class("active-mode");
                }
            }
        }
        let repeat_icon = if playback.repeat == LoopMode::Track {
            "media-playlist-repeat-song-symbolic"
        } else {
            "media-playlist-repeat-symbolic"
        };
        if self.repeat.icon_name().as_deref() != Some(repeat_icon) {
            self.repeat.set_icon_name(repeat_icon);
        }

        let queue_len = state.queue.len();
        let has_queue = queue_len > 0;
        self.queue_count_label.set_visible(has_queue);
        if self.queue_btn.has_css_class("has-badge") != has_queue {
            if has_queue {
                self.queue_btn.add_css_class("has-badge");
            } else {
                self.queue_btn.remove_css_class("has-badge");
            }
        }
        if has_queue {
            let q_txt = queue_len.to_string();
            if self.queue_count_label.label() != q_txt {
                self.queue_count_label.set_label(&q_txt);
            }
        }

        let active = head.entry.is_some() && head.status != PlaybackStatus::Stopped;
        if active {
            if let Some(track) = state.playing.as_deref() {
                let (title, artist, album, _) = track_meta(track);
                let sub = if album.is_empty() {
                    artist
                } else {
                    format!("{artist} · {album}")
                };
                if self.title_label.label() != title {
                    self.title_label.set_label(&title);
                }
                if self.subtitle_label.label() != sub {
                    self.subtitle_label.set_label(&sub);
                }
            }
            if let Some(badge) = chrome::format_quality_badge(&head) {
                if self.quality_btn.label().as_deref() != Some(&badge) {
                    self.quality_btn.set_label(&badge);
                }
                self.quality_btn.set_visible(true);
            } else {
                self.quality_btn.set_visible(false);
            }
        } else {
            if self.title_label.label() != "Not Playing" {
                self.title_label.set_label("Not Playing");
            }
            if self.subtitle_label.label() != "Select a track to start listening" {
                self.subtitle_label
                    .set_label("Select a track to start listening");
            }
            self.quality_btn.set_visible(false);
        }

        self.refresh_artwork(state, inspector_art, banner_art);
    }

    fn refresh_artwork(
        &self,
        state: &Snapshot,
        inspector_art: Option<&ArtView>,
        banner_art: Option<&ArtView>,
    ) {
        let target = if state.playhead.status != PlaybackStatus::Stopped {
            state
                .playhead
                .entry
                .zip(state.playing.as_ref())
                .map(|(entry, track)| TrackActionTarget {
                    entry,
                    key: track.key.clone(),
                })
        } else {
            None
        };
        let scale = self.art.scale_factor();
        let gen = artwork::generation();
        let next_key = (target.clone(), scale, gen);
        if *self.art_state.borrow() == Some(next_key.clone()) {
            return;
        }
        *self.art_state.borrow_mut() = Some(next_key);
        *self.art_target.borrow_mut() = target.clone();

        self.art.clear();
        for target_art in [inspector_art, banner_art].into_iter().flatten() {
            target_art.clear();
        }

        let (Some(track), Some(service)) = (target, self.files.clone()) else {
            return;
        };
        let px = (256 * scale).min(1024);
        let weak_art = self.art.downgrade();
        let weak_insp = inspector_art.map(ArtView::downgrade);
        let weak_ban = banner_art.map(ArtView::downgrade);
        let live_target = self.art_target.clone();

        glib::spawn_future_local(async move {
            let reply = crate::batch_three_ui::ask(
                service,
                BatchThreeRequest::ResolveAlbumArtwork {
                    target: track.clone(),
                },
            )
            .await;
            let Ok(BatchThreeReply::AlbumArtwork(Some(bytes))) = reply else {
                return;
            };
            let decoded = gio::spawn_blocking(move || {
                let stream = gio::MemoryInputStream::from_bytes(&glib::Bytes::from_owned(bytes));
                let pb = gdk_pixbuf::Pixbuf::from_stream_at_scale(
                    &stream,
                    px,
                    px,
                    true,
                    None::<&gio::Cancellable>,
                )
                .ok()?;
                Some((
                    pb.read_pixel_bytes(),
                    pb.colorspace(),
                    pb.has_alpha(),
                    pb.bits_per_sample(),
                    pb.width(),
                    pb.height(),
                    pb.rowstride(),
                ))
            })
            .await;
            let Ok(Some((pixels, colorspace, has_alpha, bps, w, h, rowstride))) = decoded else {
                return;
            };
            if live_target.borrow().as_ref() != Some(&track) || artwork::generation() != gen {
                return;
            }
            let pb = gdk_pixbuf::Pixbuf::from_bytes(
                &pixels,
                colorspace,
                has_alpha,
                bps,
                w,
                h,
                rowstride,
            );
            weak_art.set_pixbuf(&pb);
            if let Some(insp) = &weak_insp {
                insp.set_pixbuf(&pb);
            }
            if let Some(ban) = &weak_ban {
                ban.set_pixbuf(&pb);
            }
        });
    }

    pub(crate) fn queue_redraw(&self) {
        self.volume_area.queue_draw();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_plugin_api::{TrackKey, TrackRange};
    use std::collections::BTreeMap;

    #[test]
    fn track_meta_falls_back_to_filename_and_handles_case() {
        let bare = Track {
            key: TrackKey {
                uri: "file:///music/01 - Midnight City.flac".into(),
                stream: None,
                range: TrackRange::default(),
            },
            sample_rate: Some(44_100),
            tags: BTreeMap::new(),
            cue: None,
        };
        assert_eq!(
            track_meta(&bare),
            (
                "01 - Midnight City".into(),
                "Unknown Artist".into(),
                "".into(),
                "".into()
            )
        );
        let tagged = Track {
            key: bare.key.clone(),
            sample_rate: Some(96_000),
            tags: BTreeMap::from([
                ("TITLE".into(), vec!["Starlight".into()]),
                ("Artist".into(), vec!["Muse".into()]),
                ("ALBUM".into(), vec!["Black Holes".into()]),
                ("DATE".into(), vec!["2006".into()]),
                ("genre".into(), vec!["Alternative".into()]),
            ]),
            cue: None,
        };
        assert_eq!(
            track_meta(&tagged),
            (
                "Starlight".into(),
                "Muse".into(),
                "Black Holes".into(),
                "2006 · Alternative".into()
            )
        );
    }
}
