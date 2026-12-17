//! Exact-occurrence, cancellable overview distinct from the rolling PCM view.
use crate::{
    batch_three_ui,
    files::{
        BatchThreeReply, BatchThreeRequest, FileControl, FileJob, FileProgress, TrackActionTarget,
        WaveformSeekOverview,
    },
    release_ui::selected_label,
};
use ddb_core::{Command, Control, PlaybackStatus, SeekTarget, Snapshot};
use ddb_plugin_api::Encoding;
use gtk::{cairo, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    path::Path,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Receiver,
        Arc,
    },
    time::Duration,
};

const COLUMNS: u16 = 640;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Scope {
    epoch: u64,
    target: TrackActionTarget,
    source_rate: u32,
    playhead_rate: u32,
    length: u64,
}

fn scope(state: &Snapshot) -> Result<Scope, &'static str> {
    let head = state.playhead;
    if head.status == PlaybackStatus::Stopped || head.entry.is_none() {
        return Err("Play a local PCM track to see its waveform.");
    }
    let format = head.source_format.ok_or("Waiting for the source format…")?;
    if !head.seekable
        || matches!(format.encoding, Encoding::DsdMsb)
        || head.wire_format.is_some_and(|wire| wire.is_passthrough())
    {
        return Err("A waveform overview is only available for seekable PCM tracks.");
    }
    let length = head
        .length_frames
        .filter(|length| *length > 0)
        .ok_or("The track does not have a known seekable duration.")?;
    let track = state
        .playing
        .as_ref()
        .ok_or("Waiting for the current track…")?;
    if !Path::new(&track.key.uri).is_absolute() && !track.key.uri.starts_with("file://") {
        return Err("A waveform overview is unavailable for this non-local source.");
    }
    if format.rate == 0 || head.rate_hz == 0 {
        return Err("Waiting for the playback timebase…");
    }
    Ok(Scope {
        epoch: head.epoch,
        source_rate: format.rate,
        playhead_rate: head.rate_hz,
        length,
        target: TrackActionTarget {
            entry: head.entry.expect("the playhead has an entry"),
            key: track.key.clone(),
        },
    })
}

fn validated(overview: &WaveformSeekOverview, scope: &Scope) -> bool {
    overview.rate_hz == scope.source_rate
        && overview.length_frames != 0
        && !overview.peaks.is_empty()
        && overview.peaks.len() <= usize::from(COLUMNS)
        && overview
            .peaks
            .iter()
            .all(|peak| peak.min.is_finite() && peak.max.is_finite() && peak.min <= peak.max)
        && {
            let observed = u128::from(overview.length_frames) * u128::from(scope.playhead_rate);
            let expected = u128::from(scope.length) * u128::from(overview.rate_hz);
            observed.abs_diff(expected) <= u128::from(scope.source_rate.max(scope.playhead_rate))
        }
}

fn frame_at(length: u64, fraction: f64, repeat_end: Option<u64>) -> Option<u64> {
    if !fraction.is_finite() {
        return None;
    }
    let last = length.checked_sub(1)?;
    let ceiling = repeat_end.map_or(last, |end| end.saturating_sub(1).min(last));
    let frame = (fraction.clamp(0.0, 1.0) * length as f64).floor() as u64;
    Some(frame.min(ceiling))
}

struct Job {
    cancel: Arc<AtomicBool>,
    progress: Receiver<FileProgress>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

struct Pane {
    service: Arc<dyn FileControl>,
    player: Arc<dyn Control>,
    scope: RefCell<Option<Scope>>,
    overview: RefCell<Option<WaveformSeekOverview>>,
    job: RefCell<Option<Job>>,
    stamp: Cell<u64>,
    position: Cell<u64>,
    repeat_end: Cell<Option<u64>>,
    canvas: glib::WeakRef<gtk::DrawingArea>,
    status: glib::WeakRef<gtk::Label>,
}

impl Pane {
    fn label(&self, text: &str) {
        if let Some(status) = self.status.upgrade() {
            if status.text() != text {
                status.set_text(text);
            }
        }
    }

    fn repaint(&self) {
        if let Some(canvas) = self.canvas.upgrade() {
            canvas.queue_draw();
        }
    }

    fn clear(&self) {
        self.stamp.set(self.stamp.get().wrapping_add(1));
        self.job.borrow_mut().take();
        self.scope.borrow_mut().take();
        self.overview.borrow_mut().take();
        self.repeat_end.set(None);
        self.position.set(0);
        self.repaint();
    }

    fn show(self: &Rc<Self>, snapshot: &Snapshot) {
        let current = match scope(snapshot) {
            Ok(scope) => scope,
            Err(message) => {
                if self.scope.borrow().is_some() {
                    self.clear();
                }
                self.label(message);
                return;
            }
        };
        if self.scope.borrow().as_ref() != Some(&current) {
            self.clear();
            self.scope.replace(Some(current.clone()));
            self.start(current.clone());
        }
        let (position, end) = (
            snapshot.playhead.position_frames,
            snapshot
                .playback_controls
                .repeat_ab
                .filter(|range| range.epoch == current.epoch)
                .and_then(|range| range.b),
        );
        let changed_position = self.position.replace(position) != position;
        let changed_end = self.repeat_end.replace(end) != end;
        if (changed_position || changed_end) && self.overview.borrow().is_some() {
            self.repaint();
        }
        if let Some(progress) = self
            .job
            .borrow()
            .as_ref()
            .and_then(|job| job.progress.try_iter().take(32).last())
        {
            if let Some(permille) = progress.item_permille {
                self.label(&format!("Building waveform… {}%", permille.min(1000) / 10));
            }
        }
    }

    fn start(self: &Rc<Self>, key: Scope) {
        self.label("Building waveform overview…");
        let (job, progress) = FileJob::channel();
        self.job.replace(Some(Job {
            cancel: job.cancel.clone(),
            progress,
        }));
        let request = BatchThreeRequest::WaveformSeekOverview {
            target: key.target.clone(),
            columns: COLUMNS,
            job,
        };
        let (pane, service, stamp) = (Rc::downgrade(self), self.service.clone(), self.stamp.get());
        glib::spawn_future_local(async move {
            let response = batch_three_ui::ask(service, request).await;
            let Some(pane) = pane.upgrade().filter(|pane| pane.stamp.get() == stamp) else {
                return;
            };
            pane.job.borrow_mut().take();
            if scope(&pane.player.snapshot()).ok().as_ref() != Some(&key) {
                pane.clear();
                return;
            }
            match response {
                Ok(BatchThreeReply::WaveformSeekOverview(overview))
                    if validated(&overview, &key) =>
                {
                    pane.overview.replace(Some(overview));
                    pane.label("Click the waveform to seek in this track.");
                    pane.repaint();
                }
                Ok(BatchThreeReply::WaveformSeekOverview(overview))
                    if overview.peaks.is_empty() =>
                {
                    pane.label("No audio samples were available for the waveform.");
                }
                Ok(BatchThreeReply::WaveformSeekOverview(_)) => {
                    pane.label("The waveform did not match this playback range.");
                }
                Err(error) => pane.label(&error),
                _ => pane.label("No waveform overview was returned."),
            }
        });
    }

    fn click(&self, x: f64, width: i32) {
        if width <= 0 || self.overview.borrow().is_none() {
            return;
        }
        let live = self.player.snapshot();
        let Ok(current) = scope(&live) else {
            return;
        };
        if self.scope.borrow().as_ref() != Some(&current) {
            return;
        }
        let repeat_end = live
            .playback_controls
            .repeat_ab
            .filter(|range| range.epoch == current.epoch)
            .and_then(|range| range.b);
        let Some(frame) = frame_at(current.length, x / f64::from(width), repeat_end) else {
            return;
        };
        if self
            .player
            .try_command(Command::Seek {
                epoch: current.epoch,
                target: SeekTarget::AbsoluteFrames(frame),
            })
            .is_err()
        {
            self.label("The player is busy. Try seeking again.");
        }
    }

    fn draw(&self, drawing: &gtk::DrawingArea, cr: &cairo::Context, width: i32, height: i32) {
        let (w, h) = (f64::from(width.max(1)), f64::from(height.max(1)));
        let color = drawing.color();
        let (r, g, b) = (
            f64::from(color.red()),
            f64::from(color.green()),
            f64::from(color.blue()),
        );
        cr.set_line_width(1.0);
        cr.set_source_rgba(r, g, b, 0.28);
        cr.move_to(0.0, h * 0.5);
        cr.line_to(w, h * 0.5);
        let _ = cr.stroke();
        let overview = self.overview.borrow();
        let current = self.scope.borrow();
        let (Some(overview), Some(current)) = (overview.as_ref(), current.as_ref()) else {
            return;
        };
        let bins = overview.peaks.len() as f64;
        cr.set_source_rgba(r, g, b, 0.77);
        for (column, peak) in overview.peaks.iter().enumerate() {
            let x = (column as f64 + 0.5) * w / bins;
            let y = |sample: f64| h * (0.5 - 0.45 * sample.clamp(-1.0, 1.0));
            let top = y(peak.max);
            let bottom = y(peak.min).max(top + 0.75);
            cr.move_to(x, top);
            cr.line_to(x, bottom);
        }
        let _ = cr.stroke();
        let x_at = |frame: u64| w * frame.min(current.length) as f64 / current.length as f64;
        if let Some(end) = self.repeat_end.get() {
            let x = x_at(end);
            cr.set_source_rgba(r, g, b, 0.14);
            cr.rectangle(x, 0.0, w - x, h);
            let _ = cr.fill();
        }
        cr.set_line_width(2.0);
        cr.set_source_rgba(r, g, b, 1.0);
        let playhead = x_at(self.position.get()).clamp(1.0, (w - 1.0).max(1.0));
        cr.move_to(playhead, 0.0);
        cr.line_to(playhead, h);
        let _ = cr.stroke();
    }
}

pub(crate) fn panel(service: Arc<dyn FileControl>, player: Arc<dyn Control>) -> gtk::Box {
    let root = gtk::Box::new(gtk::Orientation::Vertical, 5);
    let status = selected_label("Play a local PCM track to see its waveform.");
    let canvas = gtk::DrawingArea::builder()
        .content_width(150)
        .content_height(70)
        .hexpand(true)
        .vexpand(true)
        .build();
    canvas.update_property(&[gtk::accessible::Property::Label("Waveform seekbar")]);
    root.append(&canvas);
    root.append(&status);
    let pane = Rc::new(Pane {
        service,
        player,
        scope: RefCell::new(None),
        overview: RefCell::new(None),
        job: RefCell::new(None),
        stamp: Cell::new(0),
        position: Cell::new(0),
        repeat_end: Cell::new(None),
        canvas: canvas.downgrade(),
        status: status.downgrade(),
    });
    let render = pane.clone();
    canvas.set_draw_func(move |drawing, cr, w, h| render.draw(drawing, cr, w, h));
    let click = gtk::GestureClick::builder().button(1).build();
    let route = Rc::downgrade(&pane);
    let area = canvas.downgrade();
    click.connect_released(move |_, _, x, _| {
        if let (Some(pane), Some(canvas)) = (route.upgrade(), area.upgrade()) {
            pane.click(x, canvas.width());
        }
    });
    canvas.add_controller(click);
    let unmount = Rc::downgrade(&pane);
    root.connect_unmap(move |_| {
        if let Some(pane) = unmount.upgrade() {
            pane.clear();
        }
    });
    let mount = root.downgrade();
    let timer = Rc::downgrade(&pane);
    glib::timeout_add_local(Duration::from_millis(80), move || {
        let (Some(root), Some(pane)) = (mount.upgrade(), timer.upgrade()) else {
            return glib::ControlFlow::Break;
        };
        if root.is_mapped() {
            pane.show(&pane.player.snapshot());
        }
        glib::ControlFlow::Continue
    });
    root
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn click_uses_relative_frames_and_never_passes_track_end_or_repeat_b() {
        assert_eq!(frame_at(1000, 0.25, None), Some(250));
        assert_eq!(frame_at(1000, 1.0, None), Some(999));
        assert_eq!(frame_at(1000, 0.99, Some(620)), Some(619));
        assert_eq!(frame_at(1000, 0.62, Some(620)), Some(619));
        assert_eq!(frame_at(1000, -1.0, Some(620)), Some(0));
        assert_eq!(frame_at(0, 0.25, None), None);
        assert_eq!(frame_at(1000, f64::NAN, None), None);
    }
}
