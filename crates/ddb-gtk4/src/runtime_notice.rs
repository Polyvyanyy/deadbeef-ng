//! Nonmodal native `adw::Banner` fallback for open and playback errors when the footer is off.
use adw::prelude::*;
use gtk::glib;
use std::rc::Rc;

pub(crate) struct RuntimeNotice {
    banner: adw::Banner,
    footer: glib::WeakRef<gtk::Box>,
    notice: glib::WeakRef<gtk::Label>,
}

impl RuntimeNotice {
    pub(crate) fn new(footer: &gtk::Box, notice: &gtk::Label) -> Rc<Self> {
        let banner = adw::Banner::builder()
            .button_label("Dismiss")
            .revealed(false)
            .use_markup(false)
            .build();
        banner.set_widget_name("runtime-error-banner");
        let runtime = Rc::new(Self {
            banner: banner.clone(),
            footer: footer.downgrade(),
            notice: notice.downgrade(),
        });
        let weak = Rc::downgrade(&runtime);
        banner.connect_button_clicked(move |_| {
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

    pub(crate) fn widget(&self) -> &adw::Banner {
        &self.banner
    }

    fn hide(&self) {
        self.banner.set_revealed(false);
        self.banner.set_title("");
        self.banner.set_tooltip_text(None);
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
            self.banner.set_title(reason);
            self.banner.set_tooltip_text(Some(reason));
            self.banner.set_revealed(true);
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
