//! Program-level Classic view controls independent of the desktop session.
use crate::{
    chrome,
    files::{ask, FileControl, FileReply, FileRequest},
};
use gtk::{gio, glib, prelude::*};
use std::{cell::RefCell, collections::VecDeque, rc::Rc, sync::Arc};

struct StatusBar {
    window: glib::WeakRef<gtk::ApplicationWindow>,
    row: glib::WeakRef<gtk::Box>,
    notice: glib::WeakRef<gtk::Label>,
    files: Option<Arc<dyn FileControl>>,
}

impl StatusBar {
    fn set(&self, action: &gio::SimpleAction, visible: bool) {
        if let Some(row) = self.row.upgrade() {
            row.set_visible(visible);
            action.set_state(&visible.to_variant());
        }
    }

    fn error(&self, text: &str) {
        if self.row.upgrade().is_some_and(|row| row.is_visible()) {
            if let Some(notice) = self.notice.upgrade() {
                notice.set_label(text);
            }
        } else if let Some(window) = self.window.upgrade() {
            gtk::AlertDialog::builder()
                .message("Status bar setting")
                .detail(text)
                .modal(true)
                .build()
                .show(Some(&window));
        }
    }

    fn toggle(self: &Rc<Self>, action: &gio::SimpleAction) {
        let Some(row) = self.row.upgrade() else {
            return;
        };
        let visible = !row.is_visible();
        let Some(files) = self.files.clone() else {
            self.set(action, visible);
            return;
        };
        let weak = Rc::downgrade(self);
        let action = action.clone();
        action.set_enabled(false);
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(files, FileRequest::StatusBarSave(visible)).await;
            let Some(view) = weak.upgrade() else {
                return;
            };
            match reply {
                Ok(FileReply::Done) => view.set(&action, visible),
                Ok(_) => view.error("The status bar change was not saved."),
                Err(error) => {
                    view.error(&format!("Could not save the status bar setting: {error}"))
                }
            }
            action.set_enabled(true);
        });
    }

    fn install(
        window: &gtk::ApplicationWindow,
        row: &gtk::Box,
        notice: &gtk::Label,
        files: Option<Arc<dyn FileControl>>,
    ) {
        let view = Rc::new(Self {
            window: window.downgrade(),
            row: row.downgrade(),
            notice: notice.downgrade(),
            files,
        });
        let action = gio::SimpleAction::new_stateful("toggle-status-bar", None, &true.to_variant());
        let owner = view.clone();
        action.connect_activate(move |action, _| owner.toggle(action));
        window.add_action(&action);
        if let Some(files) = view.files.clone() {
            let weak = Rc::downgrade(&view);
            action.set_enabled(false);
            glib::MainContext::default().spawn_local(async move {
                let reply = ask(files, FileRequest::StatusBarLoad).await;
                let Some(view) = weak.upgrade() else {
                    return;
                };
                match reply {
                    Ok(FileReply::StatusBarVisible(visible)) => view.set(&action, visible),
                    Ok(_) => view.error("The saved status bar setting was not returned."),
                    Err(error) => {
                        view.error(&format!("Could not load the status bar setting: {error}"))
                    }
                }
                action.set_enabled(true);
            });
        }
    }
}

const MAX_LOG_MESSAGES: usize = 128;
const MAX_LOG_MESSAGE_BYTES: usize = 1024;

#[derive(Default)]
struct NoticeHistory(VecDeque<String>);

impl NoticeHistory {
    fn append(&mut self, message: &str) -> bool {
        let message = message.trim();
        if message.is_empty() {
            return false;
        }
        let mut end = message.len().min(MAX_LOG_MESSAGE_BYTES);
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        let line = if end == message.len() {
            message.to_owned()
        } else {
            format!("{}…", &message[..end])
        };
        if self.0.back() == Some(&line) {
            return false;
        }
        if self.0.len() == MAX_LOG_MESSAGES {
            self.0.pop_front();
        }
        self.0.push_back(line);
        true
    }

    fn text(&self) -> String {
        self.0
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

struct PlayerLog {
    owner: glib::WeakRef<gtk::ApplicationWindow>,
    window: RefCell<crate::overlay_dialog::WeakSheet>,
    buffer: glib::WeakRef<gtk::TextBuffer>,
    copy: glib::WeakRef<gtk::Button>,
    clear: glib::WeakRef<gtk::Button>,
    history: RefCell<NoticeHistory>,
}

impl PlayerLog {
    fn refresh(&self) {
        let history = self.history.borrow();
        let any = !history.0.is_empty();
        if let Some(buffer) = self.buffer.upgrade() {
            buffer.set_text(&history.text());
        }
        for button in [&self.copy, &self.clear] {
            if let Some(button) = button.upgrade() {
                button.set_sensitive(any);
            }
        }
    }

    fn append(&self, text: &str) {
        let changed = self.history.borrow_mut().append(text);
        if changed && self.buffer.upgrade().is_some() {
            self.refresh();
        }
    }

    fn open(self: &Rc<Self>) {
        if let Some(window) = self
            .window
            .borrow()
            .upgrade()
            .filter(|window| window.is_visible())
        {
            window.present();
            return;
        }
        let Some(parent) = self.owner.upgrade() else {
            return;
        };
        let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
        body.set_margin_top(12);
        body.set_margin_bottom(12);
        body.set_margin_start(12);
        body.set_margin_end(12);
        let heading = gtk::Label::builder()
            .label("Recent player notices and errors from this session.")
            .wrap(true)
            .xalign(0.0)
            .build();
        body.append(&heading);
        let view = gtk::TextView::builder()
            .editable(false)
            .cursor_visible(false)
            .monospace(true)
            .wrap_mode(gtk::WrapMode::WordChar)
            .build();
        self.buffer.set(Some(&view.buffer()));
        body.append(
            &gtk::ScrolledWindow::builder()
                .vexpand(true)
                .has_frame(true)
                .child(&view)
                .build(),
        );
        let wrap = gtk::Box::new(gtk::Orientation::Vertical, 0);
        wrap.append(&body);
        let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        footer.add_css_class("ddb-prefs-footer");
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        buttons.set_hexpand(true);
        buttons.set_halign(gtk::Align::End);
        let clear = gtk::Button::with_label("Clear");
        let copy = gtk::Button::with_label("Copy");
        let close = gtk::Button::with_label("Close");
        for button in [&clear, &copy, &close] {
            button.add_css_class("ddb-pill-btn");
            buttons.append(button);
        }
        footer.append(&buttons);
        wrap.append(&footer);
        self.copy.set(Some(&copy));
        self.clear.set(Some(&clear));

        let window = crate::overlay_dialog::Sheet::new(
            &parent,
            "Player Log",
            655,
            420,
            false,
        );
        window.set_child(Some(&wrap));
        window.set_default_widget(Some(&close));
        let weak = window.downgrade();
        close.connect_clicked(move |_| {
            if let Some(window) = weak.upgrade() {
                window.close();
            }
        });
        let weak = window.downgrade();
        window.on_escape(move || {
            if let Some(window) = weak.upgrade() {
                window.close();
            }
        });
        let log = self.clone();
        clear.connect_clicked(move |_| {
            log.history.borrow_mut().0.clear();
            log.refresh();
        });
        let log = self.clone();
        copy.connect_clicked(move |button| {
            let text = log.history.borrow().text();
            if !text.is_empty() {
                gtk::prelude::WidgetExt::display(button)
                    .clipboard()
                    .set_text(&text);
            }
        });
        *self.window.borrow_mut() = window.downgrade();
        self.refresh();
        window.present();
    }

    fn install(window: &gtk::ApplicationWindow, notice: &gtk::Label) {
        let log = Rc::new(Self {
            owner: window.downgrade(),
            window: RefCell::new(crate::overlay_dialog::WeakSheet::default()),
            buffer: glib::WeakRef::new(),
            copy: glib::WeakRef::new(),
            clear: glib::WeakRef::new(),
            history: RefCell::new(NoticeHistory::default()),
        });
        log.append(notice.label().as_str());
        let observer = log.clone();
        // Main-window notices include the actual asynchronous player Failure
        // events. This log does not claim to collect process stderr or plugins.
        notice.connect_label_notify(move |notice| observer.append(notice.label().as_str()));
        chrome::action(window, "view-log", move || log.open());
    }
}

pub(crate) fn install(
    window: &gtk::ApplicationWindow,
    row: &gtk::Box,
    notice: &gtk::Label,
    files: Option<Arc<dyn FileControl>>,
) {
    StatusBar::install(window, row, notice, files);
    PlayerLog::install(window, notice);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn player_log_is_session_bounded_and_preserves_utf8() {
        let mut history = NoticeHistory::default();
        assert!(!history.append("   "));
        assert!(history.append("fixture refused"));
        assert!(!history.append("fixture refused"));
        for index in 0..MAX_LOG_MESSAGES {
            assert!(history.append(&format!("message {index}")));
        }
        assert_eq!(history.0.len(), MAX_LOG_MESSAGES);
        assert_eq!(history.0.front().map(String::as_str), Some("message 0"));
        let long = format!("{}界", "a".repeat(MAX_LOG_MESSAGE_BYTES - 1));
        assert!(history.append(&long));
        assert!(history.text().ends_with('…'));
        assert!(!history.text().ends_with("界…"));
    }

    fn find(widget: &gtk::Widget, pred: &impl Fn(&gtk::Widget) -> bool) -> Option<gtk::Widget> {
        if pred(widget) {
            return Some(widget.clone());
        }
        std::iter::successors(widget.first_child(), |child| child.next_sibling())
            .find_map(|child| find(&child, pred))
    }

    #[test]
    fn classic_status_toggle_and_log_follow_acknowledged_settings_and_real_notices() {
        if std::env::var("DDB_TEST_CLASSIC_CHROME_GTK").as_deref() != Ok("1") {
            return;
        }
        use std::{
            sync::Mutex,
            time::{Duration, Instant},
        };

        struct Probe(Mutex<Vec<bool>>);
        impl FileControl for Probe {
            fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
                match request {
                    FileRequest::StatusBarLoad => Ok(FileReply::StatusBarVisible(false)),
                    FileRequest::StatusBarSave(value) => {
                        self.0.lock().unwrap().push(value);
                        if value {
                            Ok(FileReply::Done)
                        } else {
                            Err("fixture cannot save".into())
                        }
                    }
                    _ => Err("unexpected classic view request".into()),
                }
            }
        }
        fn drive(done: impl Fn() -> bool) {
            let context = glib::MainContext::default();
            let time = Instant::now() + Duration::from_secs(5);
            while !done() {
                for _ in 0..16 {
                    if !context.pending() {
                        break;
                    }
                    context.iteration(false);
                }
                assert!(Instant::now() < time, "Classic view test timed out");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        gtk::init().expect("run in private Xvfb");
        let settings = Arc::new(Probe(Mutex::new(Vec::new())));
        let parent = gtk::ApplicationWindow::builder().build();
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let focus_anchor = gtk::Button::with_label("Keep the current control focused");
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        let notice = gtk::Label::new(None);
        row.append(&notice);
        let errors = crate::runtime_notice::RuntimeNotice::new(&row, &notice);
        root.append(&focus_anchor);
        root.append(errors.widget());
        root.append(&row);
        parent.set_child(Some(&root));
        install(&parent, &row, &notice, Some(settings.clone()));
        parent.present();
        let toggle = parent.lookup_action("toggle-status-bar").unwrap();
        drive(|| toggle.is_enabled());
        assert_eq!(toggle.state().and_then(|s| s.get::<bool>()), Some(false));
        assert!(!row.is_visible());
        assert!(focus_anchor.grab_focus());
        let focus = gtk::prelude::GtkWindowExt::focus(&parent);
        let message = find(errors.widget().upcast_ref(), &|widget| {
            widget.widget_name() == "runtime-error-message"
        })
        .and_downcast::<gtk::Label>()
        .unwrap();
        let dismiss = find(errors.widget().upcast_ref(), &|widget| {
            widget.widget_name() == "runtime-error-dismiss"
        })
        .and_downcast::<gtk::Button>()
        .unwrap();
        let toplevels = gtk::Window::list_toplevels().len();
        let open_error = "Fixture FLAC failed validation";
        let decode_error = "Fixture decoder refused the accepted track";
        let playlist_error = "Fixture playlist could not be read";
        let visible_error = "Footer already shows this error";

        errors.open_finished(Ok(false));
        assert!(!message.is_mapped());
        assert!(notice.label().is_empty());
        errors.open_finished(Err(open_error.into()));
        drive(|| message.is_mapped());
        assert_eq!(message.label(), open_error);
        assert_eq!(notice.label(), open_error);
        assert_eq!(gtk::prelude::GtkWindowExt::focus(&parent), focus);
        assert_eq!(gtk::Window::list_toplevels().len(), toplevels);
        errors.open_finished(Ok(false));
        assert_eq!(message.label(), open_error);
        errors.report(decode_error);
        assert_eq!(message.label(), decode_error);
        assert_eq!(notice.label(), decode_error);
        dismiss.emit_clicked();
        drive(|| !message.is_mapped());
        assert_eq!(
            notice.label(),
            decode_error,
            "dismiss does not erase log input"
        );

        errors.open_finished(Err(playlist_error.into()));
        drive(|| message.is_mapped());
        assert_eq!(message.label(), playlist_error);
        toggle.activate(None);
        drive(|| toggle.is_enabled());
        assert!(row.is_visible());
        assert_eq!(toggle.state().and_then(|s| s.get::<bool>()), Some(true));
        drive(|| !message.is_mapped());
        errors.report(visible_error);
        assert!(!message.is_mapped());
        assert_eq!(notice.label(), visible_error);
        toggle.activate(None);
        drive(|| toggle.is_enabled());
        assert!(
            row.is_visible(),
            "a failed settings write does not hide the status bar"
        );
        assert!(notice.label().contains("fixture cannot save"));
        assert_eq!(*settings.0.lock().unwrap(), [true, false]);
        row.set_visible(false);
        assert!(
            !message.is_mapped(),
            "hiding the footer must not replay a prior error"
        );
        row.set_visible(true);

        let log_action = parent.lookup_action("view-log").unwrap();
        notice.set_label("A real fixture notice reached the player");
        log_action.activate(None);
        let log = gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
            .find(|window| window.title().as_deref() == Some("Player Log"))
            .unwrap();
        let content = log.child().unwrap();
        let view = find(&content, &|widget| widget.is::<gtk::TextView>())
            .and_downcast::<gtk::TextView>()
            .unwrap();
        let buffer = view.buffer();
        let text = || buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
        assert!(text().contains("fixture cannot save"));
        assert!(text().contains("A real fixture notice reached the player"));
        for message in [open_error, decode_error, playlist_error, visible_error] {
            assert_eq!(text().lines().filter(|line| *line == message).count(), 1);
        }
        let button = |name| {
            find(&content, &|w| {
                w.downcast_ref::<gtk::Button>()
                    .is_some_and(|button| button.label().as_deref() == Some(name))
            })
            .and_downcast::<gtk::Button>()
            .unwrap()
        };
        button("Copy").emit_clicked();
        let clipboard = gtk::prelude::WidgetExt::display(&view).clipboard();
        let copied = glib::MainContext::default()
            .block_on(clipboard.read_text_future())
            .unwrap()
            .unwrap();
        assert_eq!(copied, text());
        button("Clear").emit_clicked();
        assert!(text().is_empty());
        assert!(!button("Copy").is_sensitive());
        log.close();
        parent.close();
    }
}

/// A bounded embedded log of notices and player failures, independent of the log dialog.
pub(crate) fn log_panel(
    player: Arc<dyn ddb_core::Control>,
    notice: Option<&gtk::Label>,
) -> gtk::ScrolledWindow {
    use std::collections::VecDeque;
    let text = gtk::TextView::builder()
        .editable(false)
        .cursor_visible(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .build();
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&text)
        .build();
    let text = text.downgrade();
    let notice = notice.map(gtk::Label::downgrade);
    let events = player.subscribe(32);
    let mut entries = VecDeque::<String>::new();
    let mut last = String::new();
    gtk::glib::timeout_add_local(std::time::Duration::from_millis(200), move || {
        let Some(text) = text.upgrade() else {
            return gtk::glib::ControlFlow::Break;
        };
        let mut changed = false;
        if let Some(notice) = notice.as_ref().and_then(gtk::glib::WeakRef::upgrade) {
            let current = notice.text().to_string();
            if current != last {
                last = current.clone();
                if !current.trim().is_empty() && entries.back() != Some(&current) {
                    entries.push_back(current);
                    changed = true;
                }
            }
        }
        for event in events.try_iter().take(32) {
            if let ddb_core::Event::Failure { reason, .. } = event {
                let message = reason.to_string();
                if entries.back() != Some(&message) {
                    entries.push_back(message);
                    changed = true;
                }
            }
        }
        if changed {
            while entries.len() > 150 {
                entries.pop_front();
            }
            text.buffer().set_text(
                &entries
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
        gtk::glib::ControlFlow::Continue
    });
    scroll
}
