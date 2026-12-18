//! GTK4 modal windows with explicit buttons and async responses.
use gtk::prelude::*;
use std::{
    cell::{Cell, RefCell},
    future::poll_fn,
    rc::{Rc, Weak},
    task::{Poll, Waker},
};

type ResponseHandler = Box<dyn Fn(gtk::ResponseType)>;

struct Surface {
    sheet: crate::overlay_dialog::Sheet,
    content: gtk::Box,
    actions: gtk::Box,
    buttons: RefCell<Vec<(gtk::ResponseType, gtk::Button)>>,
    response: Cell<Option<gtk::ResponseType>>,
    waiting: Cell<bool>,
    wake: RefCell<Option<Waker>>,
    handler: RefCell<Option<ResponseHandler>>,
}

#[derive(Clone)]
pub(crate) struct Modal(Rc<Surface>);
pub(crate) struct WeakModal(Weak<Surface>);

impl WeakModal {
    pub fn upgrade(&self) -> Option<Modal> {
        self.0.upgrade().map(Modal)
    }
}

impl Modal {
    pub fn new(parent: &impl IsA<gtk::Window>, title: &str, width: i32, height: i32) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
        content.set_vexpand(true);
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.add_css_class("ddb-prefs-footer");
        actions.set_halign(gtk::Align::Fill);
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        actions.append(&spacer);
        root.append(&content);
        root.append(&actions);
        let sheet = crate::overlay_dialog::Sheet::new(
            parent.upcast_ref::<gtk::Window>().upcast_ref::<gtk::Widget>(),
            title,
            width,
            height,
            false,
        );
        sheet.set_child(Some(&root));
        let modal = Self(Rc::new(Surface {
            sheet,
            content,
            actions,
            buttons: RefCell::new(Vec::new()),
            response: Cell::new(None),
            waiting: Cell::new(false),
            wake: RefCell::new(None),
            handler: RefCell::new(None),
        }));
        let weak = modal.downgrade();
        modal.0.sheet.connect_close_request(move || {
            if let Some(modal) = weak.upgrade() {
                modal.response(gtk::ResponseType::Close);
            }
            gtk::glib::Propagation::Stop
        });
        let weak = modal.downgrade();
        modal.0.sheet.on_escape(move || {
            if let Some(modal) = weak.upgrade() {
                modal.response(gtk::ResponseType::Cancel);
            }
        });
        modal
    }

    pub fn downgrade(&self) -> WeakModal {
        WeakModal(Rc::downgrade(&self.0))
    }

    pub fn window(&self) -> gtk::Window {
        self.0
            .sheet
            .host_window()
            .unwrap_or_else(|| gtk::Window::builder().build())
    }

    pub(crate) fn sheet(&self) -> &crate::overlay_dialog::Sheet {
        &self.0.sheet
    }

    pub fn focus_widget(&self, widget: &impl IsA<gtk::Widget>) {
        self.0.sheet.focus_widget(widget);
    }

    #[allow(dead_code)]
    pub fn is_visible(&self) -> bool {
        self.0.sheet.is_visible()
    }

    pub fn content_area(&self) -> gtk::Box {
        self.0.content.clone()
    }

    pub fn add_button(&self, label: &str, response: gtk::ResponseType) {
        let button = gtk::Button::with_label(label);
        let weak = self.downgrade();
        button.connect_clicked(move |_| {
            if let Some(modal) = weak.upgrade() {
                modal.response(response);
            }
        });
        if matches!(
            response,
            gtk::ResponseType::Accept | gtk::ResponseType::Apply
        ) {
            button.add_css_class("suggested-action");
            button.add_css_class("ddb-pill-primary");
        } else {
            button.add_css_class("ddb-pill-btn");
        }
        self.0.actions.append(&button);
        self.0.buttons.borrow_mut().push((response, button));
    }

    pub fn set_response_sensitive(&self, response: gtk::ResponseType, enabled: bool) {
        for (_, button) in self
            .0
            .buttons
            .borrow()
            .iter()
            .filter(|(code, _)| *code == response)
        {
            button.set_sensitive(enabled);
        }
    }

    pub fn on_response(&self, handler: impl Fn(gtk::ResponseType) + 'static) {
        self.0.handler.replace(Some(Box::new(handler)));
    }

    pub fn response(&self, response: gtk::ResponseType) {
        if let Some(handler) = self.0.handler.borrow().as_ref() {
            handler(response);
        }
        if self.0.waiting.get() && self.0.response.get().is_none() {
            self.0.response.set(Some(response));
            if let Some(waker) = self.0.wake.take() {
                waker.wake();
            }
        }
    }

    fn focus_footer_if_needed(&self) {
        if let Some(host_win) = self.0.sheet.host_window() {
            if !self.0.sheet.is_overlay() && gtk::prelude::GtkWindowExt::focus(&host_win).is_some() {
                return;
            }
        }
        let buttons = self.0.buttons.borrow();
        let target = buttons
            .iter()
            .find(|(code, btn)| {
                btn.is_sensitive()
                    && matches!(*code, gtk::ResponseType::Accept | gtk::ResponseType::Apply)
            })
            .or_else(|| buttons.iter().find(|(_, btn)| btn.is_sensitive()));
        if let Some((_, button)) = target {
            self.0.sheet.focus_widget(button);
            if let Some(host_win) = self.0.sheet.host_window() {
                gtk::prelude::GtkWindowExt::set_focus_visible(&host_win, false);
            }
        }
    }

    pub async fn run_future(&self) -> gtk::ResponseType {
        self.0.waiting.set(true);
        self.0.sheet.present();
        self.focus_footer_if_needed();
        let response = poll_fn(|cx| match self.0.response.take() {
            Some(response) => Poll::Ready(response),
            None => {
                self.0.wake.replace(Some(cx.waker().clone()));
                Poll::Pending
            }
        })
        .await;
        self.0.waiting.set(false);
        response
    }

    pub fn present(&self) {
        self.0.sheet.present();
        self.focus_footer_if_needed();
    }

    pub fn destroy(&self) {
        self.response(gtk::ResponseType::Close);
        self.0.sheet.destroy();
    }
}
