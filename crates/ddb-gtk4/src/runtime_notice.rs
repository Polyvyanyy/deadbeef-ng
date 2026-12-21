//! Nonmodal fallback for actual open and playback errors when the footer is off.
use gtk::{glib, prelude::*};
use std::rc::Rc;

pub(crate) struct RuntimeNotice {
    banner: gtk::Revealer,
    message: gtk::Label,
    footer: glib::WeakRef<gtk::Box>,
    notice: glib::WeakRef<gtk::Label>,
}

impl RuntimeNotice {
    pub(crate) fn new(footer: &gtk::Box, notice: &gtk::Label) -> Rc<Self> {
        let message = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .lines(2)
            .build();
        message.set_widget_name("runtime-error-message");
        let icon = gtk::Image::from_icon_name("dialog-warning-symbolic");
        icon.add_css_class("warning");
        let dismiss = gtk::Button::with_label("Dismiss");
        dismiss.add_css_class("ddb-pill-btn");
        dismiss.set_widget_name("runtime-error-dismiss");
        dismiss.set_tooltip_text(Some("Dismiss this error"));

        // The error should not move focus on appearance or by clicking its
        // dismiss button; the button remains reachable by keyboard.
        dismiss.set_focus_on_click(false);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.add_css_class("ddb-runtime-banner");
        row.set_margin_top(5);
        row.set_margin_bottom(5);
        row.set_margin_start(10);
        row.set_margin_end(10);
        row.append(&icon);
        row.append(&message);
        row.append(&dismiss);
        let banner = gtk::Revealer::builder()
            .visible(false)
            .transition_type(gtk::RevealerTransitionType::None)
            .child(&row)
            .build();
        banner.set_widget_name("runtime-error-banner");
        let runtime = Rc::new(Self {
            banner,
            message,
            footer: footer.downgrade(),
            notice: notice.downgrade(),
        });
        let weak = Rc::downgrade(&runtime);
        dismiss.connect_clicked(move |_| {
            if let Some(runtime) = weak.upgrade() {
                runtime.hide();
            }
        });
        let weak = Rc::downgrade(&runtime);
        footer.connect_visible_notify(move |footer| {
            if let Some(runtime) = weak.upgrade().filter(|_| footer.is_visible()) {
                runtime.hide();
            }
        });
        runtime
    }

    pub(crate) fn widget(&self) -> &gtk::Revealer {
        &self.banner
    }

    fn hide(&self) {
        self.banner.set_reveal_child(false);
        self.banner.set_visible(false);
        self.message.set_label("");
        self.message.set_tooltip_text(None);
    }

    pub(crate) fn report(&self, reason: &str) {
        if reason.trim().is_empty() {
            return;
        }
        let (Some(footer), Some(notice)) = (self.footer.upgrade(), self.notice.upgrade()) else {
            return;
        };
        // The original notice is still the single source for View → Log,
        // including when the notice's parent widget is hidden.
        notice.set_label(reason);
        if footer.is_visible() {
            self.hide();
        } else {
            self.message.set_label(reason);
            self.message.set_tooltip_text(Some(reason));
            self.banner.set_visible(true);
            self.banner.set_reveal_child(true);
        }
    }

    pub(crate) fn open_finished(&self, result: Result<bool, String>) {
        match result {
            Ok(false) => {} // Cancel, dismiss or empty native file selection.
            Ok(true) => {
                self.hide();
                if let Some(notice) = self.notice.upgrade() {
                    notice.set_label("");
                }
            }
            Err(reason) => self.report(&reason),
        }
    }
}
