//! In-window Adwaita overlay dialog host with dimmed backdrop scrims (AdwDialog-style).
use crate::adwaita_theme;
use gtk::{gdk, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

thread_local! {
    static HOSTS: RefCell<Vec<(glib::WeakRef<gtk::Window>, Rc<OverlayHost>)>> =
        const { RefCell::new(Vec::new()) };
}

struct LayerEntry {
    scrim: gtk::Box,
    card: gtk::Box,
    headerbar: gtk::HeaderBar,
    close_btn: gtk::Button,
    default_w: i32,
    default_h: i32,
    scalable: bool,
    on_close: RefCell<Vec<Rc<dyn Fn() -> glib::Propagation>>>,
    on_escape: RefCell<Option<Rc<dyn Fn()>>>,
    prev_focus: RefCell<Option<glib::WeakRef<gtk::Widget>>>,
    default_widget: RefCell<Option<glib::WeakRef<gtk::Widget>>>,
    alive: RefCell<Option<Rc<SheetKind>>>,
}

pub(crate) struct OverlayHost {
    window: glib::WeakRef<gtk::Window>,
    overlay: gtk::Overlay,
    layers: RefCell<Vec<Rc<LayerEntry>>>,
    syncing_size: Cell<bool>,
}

impl OverlayHost {
    pub(crate) fn install(window: &impl IsA<gtk::Window>, content: &impl IsA<gtk::Widget>) -> gtk::Overlay {
        let win: &gtk::Window = window.as_ref();
        let overlay = gtk::Overlay::new();
        overlay.set_hexpand(true);
        overlay.set_vexpand(true);
        overlay.set_child(Some(content));

        let host = Rc::new(Self {
            window: win.downgrade(),
            overlay: overlay.clone(),
            layers: RefCell::new(Vec::new()),
            syncing_size: Cell::new(false),
        });

        let weak_host = Rc::downgrade(&host);
        let keys = gtk::EventControllerKey::new();
        keys.set_name(Some("ddb-overlay-escape"));
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape {
                if let Some(host) = weak_host.upgrade() {
                    let rec = host
                        .window
                        .upgrade()
                        .and_then(|w| gtk::prelude::GtkWindowExt::focus(&w))
                        .is_some_and(|w| w.widget_name() == "ddb-hotkey-capture");
                    if rec {
                        return glib::Propagation::Proceed;
                    }
                    let top = host.layers.borrow().last().cloned();
                    if let Some(top) = top {
                        let esc = top.on_escape.borrow().as_ref().cloned();
                        if let Some(esc) = esc {
                            esc();
                        } else {
                            host.request_close(&top);
                        }
                        return glib::Propagation::Stop;
                    }
                }
            }
            glib::Propagation::Proceed
        });
        win.add_controller(keys);

        let weak_host = Rc::downgrade(&host);
        overlay.add_tick_callback(move |ov, _| {
            if let Some(host) = weak_host.upgrade() {
                host.update_sizes(ov.width(), ov.height());
            }
            glib::ControlFlow::Continue
        });

        HOSTS.with(|list| {
            let mut list = list.borrow_mut();
            list.retain(|(w, _)| w.upgrade().is_some());
            list.push((win.downgrade(), host));
        });
        overlay
    }

    fn update_sizes(&self, host_w: i32, host_h: i32) {
        if host_w <= 60 || host_h <= 60 || self.syncing_size.get() {
            return;
        }
        let layers = self.layers.borrow();
        if layers.is_empty() {
            return;
        }
        self.syncing_size.set(true);
        let max_w = (host_w - 36).max(260);
        let max_h = (host_h - 32).max(200);
        for layer in layers.iter() {
            let (tw, th) = if layer.scalable {
                (
                    (host_w - 56).clamp(layer.default_w.min(max_w), 1460).min(max_w),
                    (host_h - 48).clamp(layer.default_h.min(max_h), 860).min(max_h),
                )
            } else {
                (
                    if layer.default_w > 0 {
                        layer.default_w.min(max_w)
                    } else {
                        -1
                    },
                    if layer.default_h > 0 {
                        layer.default_h.min(max_h)
                    } else {
                        -1
                    },
                )
            };
            if layer.card.width_request() != tw || layer.card.height_request() != th {
                layer.card.set_size_request(tw, th);
            }
        }
        self.syncing_size.set(false);
    }

    fn sync_chrome(&self) {
        let layers = self.layers.borrow().clone();
        let active = !layers.is_empty();
        for (idx, layer) in layers.iter().enumerate() {
            let is_top = idx + 1 == layers.len();
            layer.scrim.set_sensitive(is_top);
        }
        if let Some(win) = self.window.upgrade() {
            if let Some(tb) = win.titlebar() {
                tb.set_sensitive(!active);
            }
            let top_default = layers.last().and_then(|l| {
                l.default_widget
                    .borrow()
                    .as_ref()
                    .and_then(glib::WeakRef::upgrade)
            });
            gtk::prelude::GtkWindowExt::set_default_widget(&win, top_default.as_ref());
            if win.has_css_class("ddb-has-overlay") != active {
                if active {
                    win.add_css_class("ddb-has-overlay");
                } else {
                    win.remove_css_class("ddb-has-overlay");
                }
            }
        }
    }

    fn request_close(&self, entry: &Rc<LayerEntry>) {
        let guards = entry.on_close.borrow().clone();
        for cb in guards {
            if cb() == glib::Propagation::Stop {
                return;
            }
        }
        self.remove_entry(entry);
    }

    fn remove_entry(&self, entry: &Rc<LayerEntry>) {
        let removed = {
            let mut layers = self.layers.borrow_mut();
            if let Some(pos) = layers.iter().position(|x| Rc::ptr_eq(x, entry)) {
                layers.remove(pos);
                true
            } else {
                false
            }
        };
        if !removed {
            return;
        }
        if let Some(win) = self.window.upgrade() {
            gtk::prelude::GtkWindowExt::set_default_widget(&win, gtk::Widget::NONE);
        }
        self.overlay.remove_overlay(&entry.scrim);
        entry.alive.borrow_mut().take();
        entry.on_close.borrow_mut().clear();
        entry.on_escape.borrow_mut().take();
        self.sync_chrome();
        let prev = entry
            .prev_focus
            .borrow()
            .as_ref()
            .and_then(glib::WeakRef::upgrade);
        if let Some(prev) = prev {
            if prev.is_visible() && prev.is_sensitive() {
                prev.grab_focus();
            }
        }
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

enum SheetKind {
    Overlay {
        host: Rc<OverlayHost>,
        entry: Rc<LayerEntry>,
        #[allow(dead_code)]
        title_label: gtk::Label,
        body_slot: gtk::Box,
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
            let scrim = gtk::Box::new(gtk::Orientation::Vertical, 0);
            scrim.add_css_class("ddb-overlay-scrim");
            scrim.set_hexpand(true);
            scrim.set_vexpand(true);
            scrim.set_can_target(true);

            let card = gtk::Box::new(gtk::Orientation::Vertical, 0);
            card.add_css_class("ddb-adw-dialog");
            card.add_css_class("ddb-overlay-card");
            card.set_halign(gtk::Align::Center);
            card.set_valign(gtk::Align::Center);
            card.set_hexpand(false);
            card.set_vexpand(false);
            card.set_overflow(gtk::Overflow::Hidden);
            card.set_size_request(width, height);

            let headerbar = gtk::HeaderBar::builder().show_title_buttons(false).build();
            headerbar.add_css_class("ddb-adw-headerbar");
            let title_label = gtk::Label::new(Some(title));
            title_label.add_css_class("title");
            title_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
            headerbar.set_title_widget(Some(&title_label));

            let close_btn = gtk::Button::builder()
                .icon_name("window-close-symbolic")
                .focus_on_click(false)
                .valign(gtk::Align::Center)
                .tooltip_text("Close")
                .build();
            close_btn.add_css_class("flat");
            close_btn.add_css_class("circular");
            close_btn.add_css_class("close");
            headerbar.pack_end(&close_btn);

            let body_slot = gtk::Box::new(gtk::Orientation::Vertical, 0);
            body_slot.set_vexpand(true);
            body_slot.set_hexpand(true);

            card.append(&headerbar);
            card.append(&body_slot);

            let center_wrap = gtk::Box::new(gtk::Orientation::Vertical, 0);
            center_wrap.set_vexpand(true);
            center_wrap.set_hexpand(true);
            center_wrap.set_halign(gtk::Align::Center);
            center_wrap.set_valign(gtk::Align::Center);
            center_wrap.append(&card);
            scrim.append(&center_wrap);

            let entry = Rc::new(LayerEntry {
                scrim,
                card,
                headerbar,
                close_btn: close_btn.clone(),
                default_w: width,
                default_h: height,
                scalable,
                on_close: RefCell::new(Vec::new()),
                on_escape: RefCell::new(None),
                prev_focus: RefCell::new(None),
                default_widget: RefCell::new(None),
                alive: RefCell::new(None),
            });

            let host_w = Rc::downgrade(&host);
            let entry_w = Rc::downgrade(&entry);
            close_btn.connect_clicked(move |_| {
                if let (Some(h), Some(e)) = (host_w.upgrade(), entry_w.upgrade()) {
                    h.request_close(&e);
                }
            });

            Self {
                inner: Rc::new(SheetKind::Overlay {
                    host,
                    entry,
                    title_label,
                    body_slot,
                }),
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
            SheetKind::Overlay { body_slot, .. } => {
                while let Some(old) = body_slot.first_child() {
                    body_slot.remove(&old);
                }
                if let Some(c) = child {
                    body_slot.append(c);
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
                }
            }
        }
    }

    #[allow(dead_code)]
    pub(crate) fn set_title(&self, title: &str) {
        match self.inner.as_ref() {
            SheetKind::Overlay { title_label, .. } => title_label.set_label(title),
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
            SheetKind::Overlay { entry, .. } => entry.close_btn.set_sensitive(deletable),
            SheetKind::Window(win) => win.set_deletable(deletable),
        }
    }

    pub(crate) fn set_default_widget(&self, widget: Option<&impl IsA<gtk::Widget>>) {
        match self.inner.as_ref() {
            SheetKind::Overlay { host, entry, .. } => {
                *entry.default_widget.borrow_mut() =
                    widget.map(|w| w.as_ref().downgrade());
                let is_top = host
                    .layers
                    .borrow()
                    .last()
                    .is_some_and(|top| Rc::ptr_eq(top, entry));
                if is_top {
                    host.sync_chrome();
                }
            }
            SheetKind::Window(win) => win.set_default_widget(widget),
        }
    }

    pub(crate) fn add_controller(&self, controller: impl IsA<gtk::EventController>) {
        match self.inner.as_ref() {
            SheetKind::Overlay { entry, .. } => entry.card.add_controller(controller),
            SheetKind::Window(win) => win.add_controller(controller),
        }
    }

    pub(crate) fn present(&self) {
        match self.inner.as_ref() {
            SheetKind::Overlay {
                host,
                entry,
                body_slot,
                ..
            } => {
                let already = host
                    .layers
                    .borrow()
                    .iter()
                    .any(|x| Rc::ptr_eq(x, entry));
                if already {
                    host.sync_chrome();
                    return;
                }
                let prev = host
                    .window
                    .upgrade()
                    .and_then(|w| gtk::prelude::GtkWindowExt::focus(&w))
                    .map(|f| f.downgrade());
                *entry.prev_focus.borrow_mut() = prev;
                *entry.alive.borrow_mut() = Some(self.inner.clone());
                host.layers.borrow_mut().push(entry.clone());
                host.overlay.add_overlay(&entry.scrim);
                host.update_sizes(host.overlay.width(), host.overlay.height());
                host.sync_chrome();
                adwaita_theme::clear_label_focus(entry.card.upcast_ref());
                focus_inside_card(&entry.card, &body_slot);
                adwaita_theme::animate_fade_in(entry.card.upcast_ref(), 150);
                if let Some(win) = host.window.upgrade() {
                    gtk::prelude::GtkWindowExt::set_focus_visible(&win, false);
                }
            }
            SheetKind::Window(win) => win.present(),
        }
    }

    pub(crate) fn close(&self) {
        match self.inner.as_ref() {
            SheetKind::Overlay { host, entry, .. } => host.request_close(entry),
            SheetKind::Window(win) => win.close(),
        }
    }

    pub(crate) fn destroy(&self) {
        match self.inner.as_ref() {
            SheetKind::Overlay { host, entry, .. } => host.remove_entry(entry),
            SheetKind::Window(win) => win.destroy(),
        }
    }

    pub(crate) fn is_visible(&self) -> bool {
        match self.inner.as_ref() {
            SheetKind::Overlay { host, entry, .. } => host
                .layers
                .borrow()
                .iter()
                .any(|x| Rc::ptr_eq(x, entry)),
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
            SheetKind::Overlay { entry, .. } => entry.card.clone().upcast(),
            SheetKind::Window(win) => win.clone().upcast(),
        }
    }

    pub(crate) fn focus_widget(&self, w: &impl IsA<gtk::Widget>) {
        match self.inner.as_ref() {
            SheetKind::Overlay { .. } => {
                w.as_ref().grab_focus();
            }
            SheetKind::Window(win) => gtk::prelude::GtkWindowExt::set_focus(win, Some(w)),
        }
    }

    pub(crate) fn connect_close_request(&self, f: impl Fn() -> glib::Propagation + 'static) {
        match self.inner.as_ref() {
            SheetKind::Overlay { entry, .. } => {
                entry.on_close.borrow_mut().push(Rc::new(f));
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

fn first_focusable(root: &gtk::Widget) -> Option<gtk::Widget> {
    if root.can_focus()
        && root.is_visible()
        && root.is_sensitive()
        && !root.is::<gtk::Label>()
    {
        return Some(root.clone());
    }
    let mut child = root.first_child();
    while let Some(w) = child {
        if let Some(found) = first_focusable(&w) {
            return Some(found);
        }
        child = w.next_sibling();
    }
    None
}

fn focus_inside_card(card: &gtk::Box, body_slot: &gtk::Box) {
    if let Some(target) = first_focusable(body_slot.upcast_ref()) {
        target.grab_focus();
    } else {
        card.set_focusable(true);
        card.grab_focus();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_closes_top_overlay_layer_one_at_a_time() {
        if std::env::var("DDB_TEST_OVERLAY_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let win = gtk::Window::builder()
            .default_width(900)
            .default_height(640)
            .build();
        let hb = gtk::HeaderBar::new();
        let hb_btn = gtk::Button::with_label("Menu");
        hb.pack_end(&hb_btn);
        win.set_titlebar(Some(&hb));
        let root_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let ov = OverlayHost::install(&win, &root_box);
        win.set_child(Some(&ov));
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
            let weak = s2.downgrade();
            s2.on_escape(move || {
                if let Some(s) = weak.upgrade() {
                    s.close();
                }
            });
            s2.present();
            s2.downgrade()
        };
        assert!(s1.is_visible() && w2.upgrade().is_some_and(|s| s.is_visible()));

        let host = host_for_widget(&win).unwrap();
        let ctrls = win.observe_controllers();
        let key_ctrl = (0..ctrls.n_items())
            .filter_map(|i| ctrls.item(i).and_downcast::<gtk::EventControllerKey>())
            .find(|c| c.name().as_deref() == Some("ddb-overlay-escape"))
            .unwrap();
        let handled = key_ctrl.emit_by_name::<bool>(
            "key-pressed",
            &[&gdk::Key::Escape, &0_u32, &gdk::ModifierType::empty()],
        );
        assert!(handled);
        assert!(s1.is_visible() && w2.upgrade().is_none());

        let handled2 = key_ctrl.emit_by_name::<bool>(
            "key-pressed",
            &[&gdk::Key::Escape, &0_u32, &gdk::ModifierType::empty()],
        );
        assert!(handled2);
        assert!(!s1.is_visible());
        assert!(host.layers.borrow().is_empty());
        win.close();
    }
}
