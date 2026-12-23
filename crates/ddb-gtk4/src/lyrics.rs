//! Synced lyrics: bounded parsing, exact track identity and GTK-time highlighting.
use crate::{
    batch_two_ui,
    files::{BatchTwoReply, BatchTwoRequest, FileControl, LyricLine, TrackActionTarget},
    release_ui::selected_label,
};
use ddb_core::Control;
use gtk::{gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    io::Read,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

const MAX_BYTES: u64 = 2 * 1024 * 1024;
const MAX_LINES: usize = 4096;

fn timestamp(input: &str) -> Option<u64> {
    let (minutes, seconds) = input.split_once(':')?;
    let minutes = minutes.parse::<u64>().ok()?;
    let (seconds, fraction) = seconds
        .split_once('.')
        .or_else(|| seconds.split_once(':'))
        .unwrap_or((seconds, ""));
    let seconds = seconds.parse::<u64>().ok().filter(|value| *value < 60)?;
    let fraction = if fraction.is_empty() {
        0
    } else {
        let width = fraction.len();
        if width > 3 {
            return None;
        }
        fraction
            .parse::<u64>()
            .ok()?
            .checked_mul(10_u64.pow((3 - width) as u32))?
    };
    minutes
        .checked_mul(60_000)?
        .checked_add(seconds * 1000 + fraction)
}

fn parse(content: &str) -> Vec<LyricLine> {
    let mut output = Vec::new();
    let mut offset = 0_i64;
    for input in content.trim_start_matches('\u{feff}').lines() {
        let line = input.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(value) = line
            .strip_prefix("[offset:")
            .and_then(|value| value.strip_suffix(']'))
        {
            offset = value.trim().parse().unwrap_or_default();
            continue;
        }
        let mut text = line;
        let mut starts = Vec::new();
        while let Some((header, rest)) = text
            .strip_prefix('[')
            .and_then(|value| value.split_once(']'))
        {
            if let Some(time) = timestamp(header) {
                starts.push(time);
                text = rest;
            } else if ["ar:", "ti:", "al:", "by:", "length:", "re:", "ve:"]
                .iter()
                .any(|prefix| header.starts_with(prefix))
            {
                text = rest;
            } else {
                break;
            }
        }
        if starts.is_empty() && text.is_empty() {
            continue;
        }
        let text: String = text.trim().chars().take(2048).collect();
        if starts.is_empty() {
            output.push(LyricLine {
                start_ms: None,
                text,
            });
        } else {
            for start in starts
                .into_iter()
                .take(MAX_LINES.saturating_sub(output.len()))
            {
                output.push(LyricLine {
                    start_ms: Some(start),
                    text: text.clone(),
                });
            }
        }
        if output.len() >= MAX_LINES {
            break;
        }
    }
    for line in &mut output {
        line.start_ms = line
            .start_ms
            .map(|value| value.saturating_add_signed(offset));
    }
    output
}

struct View {
    list: gtk::ListBox,
    scroll: gtk::ScrolledWindow,
    status: gtk::Label,
    target: RefCell<Option<TrackActionTarget>>,
    identity: Cell<u64>,
    lines: RefCell<Vec<LyricLine>>,
    active: Cell<Option<usize>>,
}

impl View {
    fn replace(&self, mut lines: Vec<LyricLine>) {
        lines.truncate(MAX_LINES);
        if lines.iter().any(|line| line.start_ms.is_some()) {
            lines.retain(|line| line.start_ms.is_some());
            lines.sort_by_key(|line| line.start_ms);
        }
        while let Some(row) = self.list.row_at_index(0) {
            self.list.remove(&row);
        }
        for line in &lines {
            let label = selected_label(&line.text);
            label.set_margin_top(3);
            label.set_margin_bottom(3);
            label.set_margin_start(6);
            label.set_margin_end(6);
            self.list.append(&label);
        }
        self.active.set(None);
        self.lines.replace(lines);
    }

    fn reflect(&self, millis: u64) {
        let lines = self.lines.borrow();
        let index = lines
            .partition_point(|line| line.start_ms.is_some_and(|start| start <= millis))
            .checked_sub(1);
        let old = self.active.replace(index);
        if old == index {
            return;
        }
        if let Some(row) = old.and_then(|i| self.list.row_at_index(i as i32)) {
            row.remove_css_class("accent");
        }
        if let Some(row) = index.and_then(|i| self.list.row_at_index(i as i32)) {
            row.add_css_class("accent");
            let (row, list, scroll) = (
                row.downgrade(),
                self.list.downgrade(),
                self.scroll.downgrade(),
            );
            glib::idle_add_local_once(move || {
                let (Some(row), Some(list), Some(scroll)) =
                    (row.upgrade(), list.upgrade(), scroll.upgrade())
                else {
                    return;
                };
                if !row.has_css_class("accent") {
                    return;
                }
                if let Some(bounds) = row.compute_bounds(&list) {
                    let adj = scroll.vadjustment();
                    let top = adj.lower();
                    let bottom = (adj.upper() - adj.page_size()).max(top);
                    adj.set_value(
                        (f64::from(bounds.y()) - adj.page_size() / 3.0).clamp(top, bottom),
                    );
                }
            });
        }
    }

    fn generation(&self) -> u64 {
        let value = self.identity.get().wrapping_add(1);
        self.identity.set(value);
        value
    }
}

pub(crate) fn panel(
    parent: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    player: Arc<dyn Control>,
) -> gtk::Box {
    let modern = crate::adwaita_theme::is_modern();
    let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
    let top_row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    top_row.set_valign(gtk::Align::Center);
    let status = selected_label(if modern {
        ""
    } else {
        "Start playing a track, or load an LRC file."
    });
    status.set_hexpand(true);
    let load = gtk::Button::builder()
        .label("Load LRC…")
        .valign(gtk::Align::Center)
        .build();
    load.add_css_class(if modern { "suggested-action" } else { "ddb-pill-primary" });
    top_row.append(&status);
    top_row.append(&load);
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .build();
    if modern {
        let empty = adw::StatusPage::builder()
            .icon_name("format-justify-left-symbolic")
            .title("No Lyrics Loaded")
            .description("Embedded lyrics appear automatically when available, or load a local .lrc file.")
            .vexpand(true)
            .hexpand(true)
            .build();
        empty.add_css_class("compact");
        list.set_placeholder(Some(&empty));
    } else {
        let empty = gtk::Box::new(gtk::Orientation::Vertical, 8);
        empty.add_css_class("ddb-empty-state");
        empty.set_halign(gtk::Align::Center);
        empty.set_valign(gtk::Align::Center);
        let empty_icon = gtk::Image::from_icon_name("format-justify-left-symbolic");
        empty_icon.set_pixel_size(40);
        empty_icon.add_css_class("dim-label");
        let empty_title = gtk::Label::new(Some("No Lyrics Loaded"));
        empty_title.add_css_class("ddb-title-2");
        let empty_sub = gtk::Label::new(Some("Embedded lyrics appear automatically when available, or load a local .lrc file."));
        empty_sub.add_css_class("dim-label");
        empty_sub.set_wrap(true);
        empty_sub.set_justify(gtk::Justification::Center);
        empty.append(&empty_icon);
        empty.append(&empty_title);
        empty.append(&empty_sub);
        list.set_placeholder(Some(&empty));
    }
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .has_frame(true)
        .child(&list)
        .build();
    root.append(&top_row);
    root.append(&scroll);
    let view = Rc::new(View {
        list,
        scroll,
        status,
        target: RefCell::new(None),
        identity: Cell::new(0),
        lines: RefCell::new(Vec::new()),
        active: Cell::new(None),
    });
    let window = parent.downgrade();
    let weak = Rc::downgrade(&view);
    load.connect_clicked(move |load| {
        let (Some(window), Some(view)) = (window.upgrade(), weak.upgrade()) else {
            return;
        };
        let load = load.clone();
        let at = view.identity.get();
        load.set_sensitive(false);
        glib::spawn_future_local(async move {
            let filter = gtk::FileFilter::new();
            filter.set_name(Some("LRC lyrics"));
            filter.add_suffix("lrc");
            let dialog = gtk::FileDialog::builder()
                .title("Load LRC Lyrics")
                .modal(true)
                .default_filter(&filter)
                .build();
            let picked = dialog.open_future(Some(&window)).await;
            load.set_sensitive(true);
            let Ok(file) = picked else {
                return;
            };
            if at != view.identity.get() {
                return;
            }
            let Some(path) = file.path() else {
                view.status.set_text("Choose a local LRC file.");
                return;
            };
            let stamp = view.generation();
            view.status.set_text("Loading lyrics…");
            let loaded = gio::spawn_blocking(move || -> std::io::Result<Vec<LyricLine>> {
                let file = std::fs::File::open(path)?;
                if !file.metadata()?.is_file() {
                    return Err(std::io::Error::other("Choose a regular LRC file."));
                }
                let mut bytes = Vec::new();
                file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
                if bytes.len() as u64 > MAX_BYTES {
                    return Err(std::io::Error::other("The LRC file is larger than 2 MiB."));
                }
                let text = std::str::from_utf8(&bytes)
                    .map_err(|_| std::io::Error::other("The LRC file must be UTF-8."))?;
                Ok(parse(text))
            })
            .await;
            if view.identity.get() != stamp {
                return;
            }
            match loaded {
                Ok(Ok(lines)) => {
                    view.status.set_text(if lines.is_empty() {
                        "No lyrics found in the LRC file."
                    } else {
                        ""
                    });
                    view.replace(lines);
                }
                Ok(Err(error)) => view.status.set_text(&error.to_string()),
                Err(_) => view.status.set_text("Loading lyrics did not finish."),
            }
        });
    });
    let weak_root = root.downgrade();
    glib::timeout_add_local(Duration::from_millis(100), move || {
        if weak_root.upgrade().is_none() {
            return glib::ControlFlow::Break;
        }
        let snapshot = player.snapshot();
        let target =
            snapshot
                .playhead
                .entry
                .zip(snapshot.playing.as_ref())
                .map(|(entry, track)| TrackActionTarget {
                    entry,
                    key: track.key.clone(),
                });
        if *view.target.borrow() != target {
            view.target.replace(target.clone());
            let stamp = view.generation();
            view.replace(Vec::new());
            if let Some(target) = target {
                view.status.set_text("Looking up lyrics…");
                let (view, service) = (Rc::downgrade(&view), service.clone());
                glib::spawn_future_local(async move {
                    let reply = batch_two_ui::ask(service, BatchTwoRequest::Lyrics(target)).await;
                    let Some(view) = view.upgrade().filter(|view| view.identity.get() == stamp)
                    else {
                        return;
                    };
                    match reply {
                        Ok(BatchTwoReply::Lyrics(lines)) => {
                            view.status.set_text(if lines.is_empty() && !modern {
                                "No lyrics found. Load an LRC file to add them here."
                            } else {
                                ""
                            });
                            view.replace(lines);
                        }
                        Err(error) => view.status.set_text(&error),
                        _ => view
                            .status
                            .set_text("The file service did not return lyrics."),
                    }
                });
            } else {
                view.status.set_text(if modern {
                    ""
                } else {
                    "Start playing a track, or load an LRC file."
                });
            }
        }
        if snapshot.playhead.rate_hz > 0 {
            view.reflect(
                snapshot.playhead.position_frames.saturating_mul(1000)
                    / u64::from(snapshot.playhead.rate_hz),
            );
        }
        glib::ControlFlow::Continue
    });
    root
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offset_and_multiple_cues_are_resolved_without_losing_fraction() {
        let lines = parse("[ar:Artist]\n[offset:-250]\n[00:01.2][02:05.004]Line");
        assert_eq!(
            lines,
            [
                LyricLine {
                    start_ms: Some(950),
                    text: "Line".into()
                },
                LyricLine {
                    start_ms: Some(124754),
                    text: "Line".into()
                }
            ]
        );
    }
}
