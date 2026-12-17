//! Live, font-relative sizing of a playlist pane's existing virtual columns.
use super::{column_chars, column_label, Column};
use gtk::{gdk, glib, pango, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

pub(crate) const MIN_WIDTH_CHARS: u8 = 4;
pub(crate) const MAX_WIDTH_CHARS: u8 = 64;
const HANDLE_WIDTH: i32 = 8;

#[derive(Clone, Copy, Eq, PartialEq)]
struct Width {
    chars: i32,
    expand: bool,
}

impl From<&Column> for Width {
    fn from(column: &Column) -> Self {
        Self {
            chars: column_chars(column),
            expand: column.expand && !column.lock_width,
        }
    }
}

impl Width {
    fn apply(self, label: &gtk::Label) {
        let _notify = label.freeze_notify();
        label.set_width_chars(self.chars);
        label.set_max_width_chars(if self.expand { -1 } else { self.chars });
        label.set_hexpand(self.expand);
    }

    fn fixed(chars: u8) -> Self {
        Self {
            chars: i32::from(chars),
            expand: false,
        }
    }
}

#[derive(Clone)]
pub(super) struct ColumnSize {
    group: gtk::SizeGroup,
    width: Rc<Cell<Width>>,
}

impl ColumnSize {
    fn new(column: &Column) -> Self {
        Self {
            group: gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal),
            width: Rc::new(Cell::new(Width::from(column))),
        }
    }

    pub(super) fn add_widget(&self, widget: &impl IsA<gtk::Widget>) {
        self.group.add_widget(widget);
    }

    pub(super) fn add_label(&self, label: &gtk::Label) {
        // A virtual row can first be materialized during a drag.
        self.width.get().apply(label);
        self.add_widget(label);
    }

    fn apply(&self, width: Width) {
        if self.width.replace(width) == width {
            return;
        }
        // Only instantiated header / list-factory widgets, not playlist rows.
        for widget in self.group.widgets() {
            if let Ok(label) = widget.downcast::<gtk::Label>() {
                width.apply(&label);
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Motion {
    original: Width,
    chars: f64,
    logical_px_per_char: f64,
}

impl Motion {
    fn target(self, dx: f64) -> Option<u8> {
        let delta = dx / self.logical_px_per_char;
        if !delta.is_finite() || delta.round() == 0.0 {
            return None;
        }
        let width = (self.chars + delta)
            .round()
            .clamp(f64::from(MIN_WIDTH_CHARS), f64::from(MAX_WIDTH_CHARS))
            as u8;
        (self.original != Width::fixed(width)).then_some(width)
    }
}

struct SurfacePoint<S> {
    surface: S,
    x: f64,
}

impl<S: PartialEq> SurfacePoint<S> {
    fn new(surface: S, x: f64) -> Option<Self> {
        x.is_finite().then_some(Self { surface, x })
    }

    fn delta_to(&self, current: &Self) -> Option<f64> {
        let dx = current.x - self.x;
        (self.surface == current.surface && dx.is_finite()).then_some(dx)
    }
}

impl SurfacePoint<gdk::Surface> {
    fn from_event(event: &gdk::Event) -> Option<Self> {
        let (x, _) = event.position()?;
        Self::new(event.surface()?, x)
    }
}

struct Drag {
    index: usize,
    motion: Motion,
    direction: f64,
    origin: SurfacePoint<gdk::Surface>,
    focus: glib::WeakRef<gtk::Widget>,
}

impl Drag {
    fn target(&self, event: Option<&gdk::Event>) -> Option<u8> {
        let current = SurfacePoint::from_event(event?)?;
        let dx = self.origin.delta_to(&current)?;
        self.motion.target(dx * self.direction)
    }

    fn restore_focus(&self, header: &gtk::Box) {
        if header.has_focus() {
            if let Some(focus) = self
                .focus
                .upgrade()
                .filter(gtk::prelude::WidgetExt::is_mapped)
            {
                focus.grab_focus();
            }
        }
    }
}

pub(super) struct Header {
    pub(super) widget: gtk::Box,
    pub(super) labels: Vec<gtk::Label>,
    pub(super) columns: Rc<RefCell<Vec<Column>>>,
    pub(super) sizes: Vec<ColumnSize>,
    grips: Vec<Option<gtk::CenterBox>>,
}

pub(super) fn last_gap() -> gtk::Box {
    // The row's GtkBox already supplies its usual 8 px spacing.
    gtk::Box::new(gtk::Orientation::Horizontal, 0)
}

impl Header {
    pub(super) fn new(columns: &[Column]) -> Self {
        let widget = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        widget.add_css_class("ddb-playlist-header");
        let mut labels = Vec::with_capacity(columns.len());
        let mut sizes = Vec::with_capacity(columns.len());
        let mut grips = Vec::with_capacity(columns.len());
        for column in columns {
            let size = ColumnSize::new(column);
            let label = column_label(column);
            size.add_label(&label);
            label.set_label(&column.title);
            label.add_css_class("heading");
            widget.append(&label);
            labels.push(label);
            sizes.push(size);

            let grip = gtk::CenterBox::new();
            grip.set_width_request(HANDLE_WIDTH);
            widget.append(&grip);
            if column.is_playback_marker() || column.lock_width {
                grips.push(None);
            } else {
                grips.push(Some(grip));
            }
        }
        Self {
            widget,
            labels,
            sizes,
            grips,
            columns: Rc::new(RefCell::new(columns.to_vec())),
        }
    }

    pub(super) fn scroller(&self, rows: &gtk::ScrolledWindow) -> gtk::ScrolledWindow {
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::External)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .child(&self.widget)
            .build();
        let head = scroll.hadjustment();
        let body = rows.hadjustment();
        let weak = head.downgrade();
        body.connect_value_changed(move |body| {
            if let Some(head) = weak.upgrade() {
                head.set_value(body.value());
            }
        });
        let weak = body.downgrade();
        head.connect_changed(move |head| {
            if let Some(body) = weak.upgrade() {
                head.set_value(body.value());
            }
        });
        // One horizontal scroll owner. The header follows the playlist.
        let wheel = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::HORIZONTAL);
        wheel.set_propagation_phase(gtk::PropagationPhase::Capture);
        wheel.connect_scroll(|_, _, _| glib::Propagation::Stop);
        scroll.add_controller(wheel);
        scroll
    }

    pub(super) fn install(
        &self,
        save: impl Fn(&[Column], usize, u8) -> Result<(), &'static str> + 'static,
    ) {
        for handle in self.grips.iter().flatten() {
            let line = gtk::Separator::new(gtk::Orientation::Vertical);
            line.set_can_target(false);
            line.set_margin_top(1);
            line.set_margin_bottom(1);
            handle.set_center_widget(Some(&line));
            handle.set_cursor_from_name(Some("col-resize"));
            handle.set_tooltip_text(Some("Drag to adjust column width."));
        }

        // The header is useful for hit-testing, but it is not stationary:
        // layout and its horizontal adjustment move it during a live preview.
        // Measure pointer motion in the native surface's logical coordinates.
        let gesture = gtk::GestureDrag::builder()
            .button(1)
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        let active = Rc::new(RefCell::new(None::<Drag>));
        let in_progress = active.clone();
        let grips: Vec<_> = self
            .grips
            .iter()
            .map(|grip| grip.as_ref().map(gtk::prelude::ObjectExt::downgrade))
            .collect();
        let labels: Vec<_> = self
            .labels
            .iter()
            .map(gtk::prelude::ObjectExt::downgrade)
            .collect();
        gesture.connect_drag_begin(move |gesture, x, y| {
            let Some(header) = gesture.widget().and_downcast::<gtk::Box>() else {
                return;
            };
            let picked = header.pick(x, y, gtk::PickFlags::DEFAULT);
            let index = grips.iter().position(|grip| {
                grip.as_ref()
                    .and_then(glib::WeakRef::upgrade)
                    .is_some_and(|grip| picked.as_ref() == Some(grip.upcast_ref()))
            });
            let Some((index, label)) =
                index.and_then(|i| labels[i].upgrade().map(|label| (i, label)))
            else {
                gesture.set_state(gtk::EventSequenceState::Denied);
                return;
            };
            if in_progress.borrow().is_some() {
                gesture.set_state(gtk::EventSequenceState::Denied);
                return;
            }
            let Some(origin) = gesture
                .current_event()
                .as_ref()
                .and_then(SurfacePoint::from_event)
            else {
                gesture.set_state(gtk::EventSequenceState::Denied);
                return;
            };
            let original = Width {
                chars: label.width_chars(),
                expand: label.hexpands(),
            };
            let metrics = label.pango_context().metrics(None, None);
            let unit = f64::from(
                metrics
                    .approximate_char_width()
                    .max(metrics.approximate_digit_width()),
            ) / f64::from(pango::SCALE);
            let unit = unit.max(1.0);
            let chars = if original.expand {
                f64::from(label.width()) / unit
            } else {
                f64::from(original.chars)
            };
            let focus = header
                .root()
                .and_downcast::<gtk::Window>()
                .and_then(|window| gtk::prelude::GtkWindowExt::focus(&window))
                .map_or_else(glib::WeakRef::new, |widget| widget.downgrade());
            in_progress.replace(Some(Drag {
                index,
                motion: Motion {
                    original,
                    chars,
                    logical_px_per_char: unit,
                },
                direction: if header.direction() == gtk::TextDirection::Rtl {
                    -1.0
                } else {
                    1.0
                },
                origin,
                focus,
            }));
            gesture.set_state(gtk::EventSequenceState::Claimed);
            header.grab_focus();
        });
        let in_progress = active.clone();
        let sizes = self.sizes.clone();
        gesture.connect_drag_update(move |gesture, _, _| {
            let event = gesture.current_event();
            let pending = in_progress.borrow().as_ref().map(|drag| {
                let width = drag
                    .target(event.as_ref())
                    .map_or(drag.motion.original, Width::fixed);
                (drag.index, width)
            });
            if let Some((index, width)) = pending {
                sizes[index].apply(width);
            }
        });
        let in_progress = active.clone();
        let sizes = self.sizes.clone();
        let columns = self.columns.clone();
        gesture.connect_drag_end(move |gesture, _, _| {
            let Some(drag) = in_progress.take() else {
                return;
            };
            let header = gesture.widget().and_downcast::<gtk::Box>();
            // A cancelled/reset gesture can also emit drag-end. Only a
            // physical release on the original surface commits the preview.
            let released = gesture.current_event().filter(|event| {
                matches!(
                    event.event_type(),
                    gdk::EventType::ButtonRelease | gdk::EventType::TouchEnd
                )
            });
            let width = drag.target(released.as_ref()).filter(|_| {
                header
                    .as_ref()
                    .is_some_and(gtk::prelude::WidgetExt::is_mapped)
            });
            let committed = width.filter(|&width| {
                let expected = columns.borrow().clone();
                if save(&expected, drag.index, width).is_err() {
                    return false;
                }
                let mut columns = columns.borrow_mut();
                columns[drag.index].width_chars = Some(width);
                columns[drag.index].expand = false;
                true
            });
            sizes[drag.index].apply(committed.map_or(drag.motion.original, Width::fixed));
            if let Some(header) = header {
                drag.restore_focus(&header);
            }
        });
        let in_progress = active.clone();
        let sizes = self.sizes.clone();
        gesture.connect_cancel(move |gesture, _| {
            if let Some(drag) = in_progress.take() {
                sizes[drag.index].apply(drag.motion.original);
                if let Some(header) = gesture.widget().and_downcast::<gtk::Box>() {
                    drag.restore_focus(&header);
                }
            }
        });
        let keyboard = gtk::EventControllerKey::new();
        keyboard.set_propagation_phase(gtk::PropagationPhase::Capture);
        let reset = gesture.downgrade();
        let sizes = self.sizes.clone();
        keyboard.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape {
                if let Some(drag) = active.take() {
                    sizes[drag.index].apply(drag.motion.original);
                    if let Some(gesture) = reset.upgrade() {
                        if let Some(header) = gesture.widget().and_downcast::<gtk::Box>() {
                            drag.restore_focus(&header);
                        }
                        gesture.reset();
                    }
                    return glib::Propagation::Stop;
                }
            }
            glib::Propagation::Proceed
        });
        self.widget.set_focusable(true);
        self.widget.add_controller(gesture);
        self.widget.add_controller(keyboard);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_uses_font_relative_columns_and_never_commits_a_click_or_return_to_start() {
        for unit in [7.0, 14.0] {
            let drag = Motion {
                original: Width::fixed(17),
                chars: 17.0,
                logical_px_per_char: unit,
            };
            assert_eq!(drag.target(0.0), None);
            assert_eq!(drag.target(2.0), None);
            assert_eq!(drag.target(unit * 5.0), Some(22));
            assert_eq!(drag.target(-4000.0), Some(MIN_WIDTH_CHARS));
            assert_eq!(drag.target(4000.0), Some(MAX_WIDTH_CHARS));
            assert_eq!(drag.target(0.0), None);
            assert_eq!(drag.target(f64::NAN), None);
        }
        let expand = Motion {
            original: Width {
                chars: 17,
                expand: true,
            },
            chars: 32.0,
            logical_px_per_char: 8.0,
        };
        assert_eq!(expand.target(0.0), None);
        assert_eq!(expand.target(-16.0), Some(30));
    }
    #[test]
    fn surface_motion_does_not_accumulate_horizontal_header_scroll() {
        let first = SurfacePoint::new(1, 532.0).unwrap();
        let moved = SurfacePoint::new(1, 585.0).unwrap();
        let still = SurfacePoint::new(1, 532.0).unwrap();
        let forward = Motion {
            original: Width::fixed(12),
            chars: 12.0,
            logical_px_per_char: 8.0,
        };
        // The header has been shifted left between the captured GtkWidget
        // coordinates. That delta would slam the column into the max width.
        let local_delta = moved.x + 420.0 - first.x;
        assert_eq!(forward.target(local_delta), Some(MAX_WIDTH_CHARS));
        assert_eq!(forward.target(first.delta_to(&moved).unwrap()), Some(19));
        assert_eq!(
            forward.target(still.x + 420.0 - first.x),
            Some(MAX_WIDTH_CHARS)
        );
        assert_eq!(forward.target(first.delta_to(&still).unwrap()), None);

        let reverse = Motion {
            original: Width::fixed(64),
            chars: 64.0,
            logical_px_per_char: 8.0,
        };
        let moved = SurfacePoint::new(1, 477.0).unwrap();
        let local_delta = moved.x - 480.0 - first.x;
        assert_eq!(reverse.target(local_delta), Some(MIN_WIDTH_CHARS));
        assert_eq!(reverse.target(first.delta_to(&moved).unwrap()), Some(57));
        // RTL uses the same coordinates with reversed direction.
        assert_eq!(forward.target(-first.delta_to(&moved).unwrap()), Some(19));
        assert_eq!(first.delta_to(&SurfacePoint::new(2, 585.0).unwrap()), None);
        assert!(SurfacePoint::new(1, f64::NAN).is_none());
    }
}
