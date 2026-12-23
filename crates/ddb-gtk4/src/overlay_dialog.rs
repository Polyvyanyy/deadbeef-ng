//! Native `adw::Dialog` & `adw::ToastOverlay` host with `gtk::Window` fallback for Classic Mode.
use crate::adwaita_theme;
use adw::prelude::*;
use gtk::{gdk, glib};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

thread_local! {
    static HOSTS: RefCell<Vec<(glib::WeakRef<gtk::Window>, Rc<OverlayHost>)>> =
        const { RefCell::new(Vec::new()) };
}

pub(crate) struct OverlayHost {
    window: glib::WeakRef<gtk::Window>,
    toast_overlay: adw::ToastOverlay,
    layers: RefCell<Vec<(glib::WeakRef<adw::Dialog>, Rc<SheetKind>)>>,
}

impl OverlayHost {
    pub(crate) fn install(
        window: &impl IsA<gtk::Window>,
        content: &impl IsA<gtk::Widget>,
    ) -> adw::ToastOverlay {
        let win: &gtk::Window = window.as_ref();
        let toast_overlay = adw::ToastOverlay::new();
        toast_overlay.set_hexpand(true);
        toast_overlay.set_vexpand(true);
        toast_overlay.set_child(Some(content));

        let host = Rc::new(Self {
            window: win.downgrade(),
            toast_overlay: toast_overlay.clone(),
            layers: RefCell::new(Vec::new()),
        });

        HOSTS.with(|list| {
            let mut list = list.borrow_mut();
            list.retain(|(w, _)| w.upgrade().is_some());
            list.push((win.downgrade(), host));
        });
        toast_overlay
    }

    pub(crate) fn add_toast(&self, toast: adw::Toast) {
        self.toast_overlay.add_toast(toast);
    }

    fn register_dialog(&self, dialog: &adw::Dialog, owner: Rc<SheetKind>) {
        let mut layers = self.layers.borrow_mut();
        layers.retain(|(d, _)| d.upgrade().is_some());
        if !layers.iter().any(|(d, _)| d.upgrade().as_ref() == Some(dialog)) {
            layers.push((dialog.downgrade(), owner));
        }
    }

    fn unregister_dialog(&self, dialog: &adw::Dialog) {
        let mut layers = self.layers.borrow_mut();
        layers.retain(|(d, _)| {
            d.upgrade()
                .is_some_and(|existing| existing.as_ptr() != dialog.as_ptr())
        });
    }

    #[cfg(test)]
    pub(crate) fn active_layers(&self) -> usize {
        self.layers
            .borrow()
            .iter()
            .filter(|(d, _)| d.upgrade().is_some())
            .count()
    }
}

pub(crate) fn show_toast(widget: &impl IsA<gtk::Widget>, message: &str) {
    if message.trim().is_empty() {
        return;
    }
    if let Some(host) = host_for_widget(widget) {
        let toast = adw::Toast::new(message);
        host.add_toast(toast);
    }
}

pub(crate) fn host_for_widget(widget: &impl IsA<gtk::Widget>) -> Option<Rc<OverlayHost>> {
    if !adwaita_theme::is_modern() {
        return None;
    }
    let root_win = widget
        .as_ref()
        .downcast_ref::<gtk::Window>()
        .cloned()
        .or_else(|| widget.as_ref().root().and_downcast::<gtk::Window>());
    let mut cursor = root_win;
    HOSTS.with(|list| {
        let mut list = list.borrow_mut();
        list.retain(|(w, _)| w.upgrade().is_some());
        while let Some(win) = cursor {
            if let Some((_, host)) = list
                .iter()
                .find(|(w, _)| w.upgrade().as_ref() == Some(&win))
            {
                return Some(host.clone());
            }
            cursor = win.transient_for();
        }
        None
    })
}

#[derive(Clone)]
pub(crate) struct Sheet {
    inner: Rc<SheetKind>,
}

struct AdwDialogEntry {
    dialog: adw::Dialog,
    headerbar: adw::HeaderBar,
    body_slot: gtk::Box,
    visible: Cell<bool>,
    closing_forced: Cell<bool>,
    on_close: RefCell<Vec<Rc<dyn Fn() -> glib::Propagation>>>,
    on_escape: RefCell<Option<Rc<dyn Fn()>>>,
}

enum SheetKind {
    Overlay {
        host: Rc<OverlayHost>,
        entry: Rc<AdwDialogEntry>,
    },
    Window(gtk::Window),
}

impl Sheet {
    pub(crate) fn new(
        parent: &impl IsA<gtk::Widget>,
        title: &str,
        width: i32,
        height: i32,
        scalable: bool,
    ) -> Self {
        if let Some(host) = host_for_widget(parent) {
            let follows = width <= 0 || height <= 0;
            let mut builder = adw::Dialog::builder()
                .title(title)
                .follows_content_size(follows)
                .can_close(true);
            if width > 0 {
                builder = builder.content_width(width);
            }
            if height > 0 {
                builder = builder.content_height(height);
            }
            let dialog = builder.build();
            if scalable {
                dialog.add_css_class("ddb-scalable-dialog");
            }
            dialog.add_css_class("ddb-adw-dialog");

            let toolbar = adw::ToolbarView::new();
            toolbar.set_top_bar_style(adw::ToolbarStyle::RaisedBorder);
            let headerbar = adw::HeaderBar::builder()
                .show_start_title_buttons(false)
                .show_end_title_buttons(true)
                .build();
            headerbar.add_css_class("ddb-adw-headerbar");
            toolbar.add_top_bar(&headerbar);

            let body_slot = gtk::Box::new(gtk::Orientation::Vertical, 0);
            body_slot.set_vexpand(true);
            body_slot.set_hexpand(true);
            toolbar.set_content(Some(&body_slot));
            dialog.set_child(Some(&toolbar));

            let entry = Rc::new(AdwDialogEntry {
                dialog: dialog.clone(),
                headerbar,
                body_slot,
                visible: Cell::new(false),
                closing_forced: Cell::new(false),
                on_close: RefCell::new(Vec::new()),
                on_escape: RefCell::new(None),
            });

            let host_w = Rc::downgrade(&host);
            let entry_w = Rc::downgrade(&entry);
            dialog.connect_close_attempt(move |dlg| {
                let Some(entry) = entry_w.upgrade() else {
                    dlg.force_close();
                    return;
                };
                if entry.closing_forced.get() {
                    dlg.force_close();
                    return;
                }
                let guards = entry.on_close.borrow().clone();
                for cb in guards {
                    if cb() == glib::Propagation::Stop {
                        return;
                    }
                }
                entry.closing_forced.set(true);
                if let Some(h) = host_w.upgrade() {
                    h.unregister_dialog(dlg);
                }
                dlg.force_close();
            });

            let host_w = Rc::downgrade(&host);
            let entry_w = Rc::downgrade(&entry);
            dialog.connect_closed(move |dlg| {
                if let Some(entry) = entry_w.upgrade() {
                    entry.visible.set(false);
                    entry.closing_forced.set(false);
                    entry.on_close.borrow_mut().clear();
                    entry.on_escape.borrow_mut().take();
                }
                if let Some(h) = host_w.upgrade() {
                    h.unregister_dialog(dlg);
                }
            });

            let entry_w = Rc::downgrade(&entry);
            let keys = gtk::EventControllerKey::new();
            keys.set_name(Some("ddb-overlay-escape"));
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            keys.connect_key_pressed(move |_, key, _, _| {
                if key == gdk::Key::Escape {
                    if let Some(entry) = entry_w.upgrade() {
                        let focus = entry.dialog.focus();
                        let rec = focus
                            .as_ref()
                            .is_some_and(|w| w.widget_name() == "ddb-hotkey-capture");
                        if rec {
                            return glib::Propagation::Proceed;
                        }
                        let has_search_text = focus.as_ref().is_some_and(|w| {
                            if let Some(se) = w.downcast_ref::<gtk::SearchEntry>() {
                                !se.text().is_empty()
                            } else if let Some(txt) = w.downcast_ref::<gtk::Text>() {
                                txt.parent()
                                    .and_downcast::<gtk::SearchEntry>()
                                    .is_some_and(|se| !se.text().is_empty())
                            } else {
                                false
                            }
                        });
                        if has_search_text {
                            return glib::Propagation::Proceed;
                        }
                        let esc = entry.on_escape.borrow().as_ref().cloned();
                        if let Some(esc) = esc {
                            esc();
                            return glib::Propagation::Stop;
                        }
                    }
                }
                glib::Propagation::Proceed
            });
            dialog.add_controller(keys);

            Self {
                inner: Rc::new(SheetKind::Overlay { host, entry }),
            }
        } else {
            let parent_win = parent
                .as_ref()
                .downcast_ref::<gtk::Window>()
                .cloned()
                .or_else(|| parent.as_ref().root().and_downcast::<gtk::Window>());
            let builder = gtk::Window::builder()
                .title(title)
                .modal(true)
                .destroy_with_parent(true)
                .default_width(width)
                .default_height(height);
            let win = match parent_win {
                Some(ref pw) => builder.transient_for(pw).build(),
                None => builder.build(),
            };
            adwaita_theme::decorate_window(&win, title);
            Self {
                inner: Rc::new(SheetKind::Window(win)),
            }
        }
    }

    pub(crate) fn standalone(title: &str, width: i32, height: i32) -> Self {
        let win = gtk::Window::builder()
            .title(title)
            .modal(true)
            .default_width(width)
            .default_height(height)
            .build();
        adwaita_theme::decorate_window(&win, title);
        Self {
            inner: Rc::new(SheetKind::Window(win)),
        }
    }

    pub(crate) fn is_overlay(&self) -> bool {
        matches!(self.inner.as_ref(), SheetKind::Overlay { .. })
    }

    pub(crate) fn set_child(&self, child: Option<&impl IsA<gtk::Widget>>) {
        match self.inner.as_ref() {
            SheetKind::Overlay { entry, .. } => {
                while let Some(old) = entry.body_slot.first_child() {
                    entry.body_slot.remove(&old);
                }
                if let Some(c) = child {
                    entry.body_slot.append(c);
                }
            }
            SheetKind::Window(win) => win.set_child(child),
        }
    }

    pub(crate) fn set_header_title_widget(&self, w: Option<&impl IsA<gtk::Widget>>) {
        match self.inner.as_ref() {
            SheetKind::Overlay { entry, .. } => entry.headerbar.set_title_widget(w),
            SheetKind::Window(win) => {
                if let Some(hb) = win.titlebar().and_downcast::<gtk::HeaderBar>() {
                    hb.set_title_widget(w);
                } else if let Some(hb) = win.titlebar().and_downcast::<adw::HeaderBar>() {
                    hb.set_title_widget(w);
                }
            }
        }
    }

    #[allow(dead_code)]
    pub(crate) fn set_title(&self, title: &str) {
        match self.inner.as_ref() {
            SheetKind::Overlay { entry, .. } => entry.dialog.set_title(title),
            SheetKind::Window(win) => win.set_title(Some(title)),
        }
    }

    pub(crate) fn set_resizable(&self, resizable: bool) {
        if let SheetKind::Window(win) = self.inner.as_ref() {
            win.set_resizable(resizable);
        }
    }

    pub(crate) fn set_deletable(&self, deletable: bool) {
        match self.inner.as_ref() {
            SheetKind::Overlay { entry, .. } => {
                entry.headerbar.set_show_end_title_buttons(deletable);
                entry.dialog.set_can_close(
                    deletable && entry.on_close.borrow().is_empty(),
                );
            }
            SheetKind::Window(win) => win.set_deletable(deletable),
        }
    }

    pub(crate) fn set_default_widget(&self, widget: Option<&impl IsA<gtk::Widget>>) {
        match self.inner.as_ref() {
            SheetKind::Overlay { entry, .. } => {
                entry.dialog.set_default_widget(widget);
            }
            SheetKind::Window(win) => win.set_default_widget(widget),
        }
    }

    pub(crate) fn add_controller(&self, controller: impl IsA<gtk::EventController>) {
        match self.inner.as_ref() {
            SheetKind::Overlay { entry, .. } => entry.dialog.add_controller(controller),
            SheetKind::Window(win) => win.add_controller(controller),
        }
    }

    pub(crate) fn present(&self) {
        match self.inner.as_ref() {
            SheetKind::Overlay { host, entry } => {
                if !entry.visible.get() {
                    entry.visible.set(true);
                    entry.closing_forced.set(false);
                    host.register_dialog(&entry.dialog, self.inner.clone());
                    adwaita_theme::clear_label_focus(entry.body_slot.upcast_ref());
                    let parent = host.window.upgrade();
                    entry.dialog.present(parent.as_ref());
                }
            }
            SheetKind::Window(win) => win.present(),
        }
    }

    pub(crate) fn close(&self) {
        match self.inner.as_ref() {
            SheetKind::Overlay { entry, .. } => {
                let guards = entry.on_close.borrow().clone();
                if guards.is_empty() {
                    entry.dialog.close();
                } else {
                    for cb in guards {
                        if cb() == glib::Propagation::Stop {
                            return;
                        }
                    }
                    entry.closing_forced.set(true);
                    entry.dialog.force_close();
                }
            }
            SheetKind::Window(win) => win.close(),
        }
    }

    pub(crate) fn destroy(&self) {
        match self.inner.as_ref() {
            SheetKind::Overlay { host, entry } => {
                entry.closing_forced.set(true);
                host.unregister_dialog(&entry.dialog);
                entry.dialog.force_close();
            }
            SheetKind::Window(win) => win.destroy(),
        }
    }

    pub(crate) fn is_visible(&self) -> bool {
        match self.inner.as_ref() {
            SheetKind::Overlay { entry, .. } => entry.visible.get(),
            SheetKind::Window(win) => win.is_visible(),
        }
    }

    pub(crate) fn host_window(&self) -> Option<gtk::Window> {
        match self.inner.as_ref() {
            SheetKind::Overlay { host, .. } => host.window.upgrade(),
            SheetKind::Window(win) => Some(win.clone()),
        }
    }

    #[cfg(test)]
    pub(crate) fn fallback_window(&self) -> Option<&gtk::Window> {
        match self.inner.as_ref() {
            SheetKind::Window(win) => Some(win),
            SheetKind::Overlay { .. } => None,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn card_widget(&self) -> gtk::Widget {
        match self.inner.as_ref() {
            SheetKind::Overlay { entry, .. } => entry.dialog.clone().upcast(),
            SheetKind::Window(win) => win.clone().upcast(),
        }
    }

    pub(crate) fn focus_widget(&self, w: &impl IsA<gtk::Widget>) {
        match self.inner.as_ref() {
            SheetKind::Overlay { entry, .. } => {
                entry.dialog.set_focus(Some(w));
            }
            SheetKind::Window(win) => gtk::prelude::GtkWindowExt::set_focus(win, Some(w)),
        }
    }

    pub(crate) fn connect_close_request(&self, f: impl Fn() -> glib::Propagation + 'static) {
        match self.inner.as_ref() {
            SheetKind::Overlay { entry, .. } => {
                entry.on_close.borrow_mut().push(Rc::new(f));
                entry.dialog.set_can_close(false);
            }
            SheetKind::Window(win) => {
                win.connect_close_request(move |_| f());
            }
        }
    }

    pub(crate) fn on_escape(&self, f: impl Fn() + 'static) {
        match self.inner.as_ref() {
            SheetKind::Overlay { entry, .. } => {
                *entry.on_escape.borrow_mut() = Some(Rc::new(f));
            }
            SheetKind::Window(win) => {
                let keys = gtk::EventControllerKey::new();
                keys.connect_key_pressed(move |_, key, _, _| {
                    if key == gdk::Key::Escape {
                        f();
                        glib::Propagation::Stop
                    } else {
                        glib::Propagation::Proceed
                    }
                });
                win.add_controller(keys);
            }
        }
    }

    pub(crate) fn downgrade(&self) -> WeakSheet {
        WeakSheet(Rc::downgrade(&self.inner))
    }
}

#[derive(Clone, Default)]
pub(crate) struct WeakSheet(std::rc::Weak<SheetKind>);

impl WeakSheet {
    pub(crate) fn upgrade(&self) -> Option<Sheet> {
        self.0.upgrade().map(|inner| Sheet { inner })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adw_dialogs_stack_and_close_via_overlay_host() {
        if std::env::var("DDB_TEST_OVERLAY_GTK").as_deref() != Ok("1") {
            return;
        }
        adw::init().unwrap();
        let win = adw::ApplicationWindow::builder()
            .default_width(900)
            .default_height(640)
            .build();
        let tv = adw::ToolbarView::new();
        let hb = adw::HeaderBar::new();
        tv.add_top_bar(&hb);
        let root_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        tv.set_content(Some(&root_box));
        let ov = OverlayHost::install(&win, &tv);
        win.set_content(Some(&ov));
        win.present();

        let s1 = Sheet::new(&win, "First", 600, 400, false);
        let b1 = gtk::Button::with_label("Open Second");
        s1.set_child(Some(&b1));
        s1.present();
        assert!(s1.is_visible());

        let w2 = {
            let s2 = Sheet::new(&win, "Second", 360, 200, false);
            let b2 = gtk::Button::with_label("Close");
            s2.set_child(Some(&b2));
            s2.present();
            s2.downgrade()
        };
        assert!(s1.is_visible() && w2.upgrade().is_some_and(|s| s.is_visible()));
        let host = host_for_widget(&win).unwrap();
        assert_eq!(host.active_layers(), 2);

        w2.upgrade().unwrap().close();
        let ctx = glib::MainContext::default();
        for _ in 0..32 {
            if w2.upgrade().is_none() {
                break;
            }
            ctx.iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(s1.is_visible() && w2.upgrade().is_none());
        s1.close();
        for _ in 0..32 {
            if !s1.is_visible() {
                break;
            }
            ctx.iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!s1.is_visible());
        assert_eq!(host.active_layers(), 0);
        win.close();
    }
}
