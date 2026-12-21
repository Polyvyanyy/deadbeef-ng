//! One-shot sort of the reviewed active playlist without editing its columns.
use crate::{
    chrome,
    files::{ask, CustomPlaylistSortSettings, FileControl, FileReply, FileRequest},
};
use ddb_core::{tf::Program, Control, PlaylistSort, SortDirection, TabSnapshot};
use gtk::{glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

const MAX_EXPRESSION_BYTES: usize = 4096;

fn validate(expression: &str, direction: u32) -> Result<CustomPlaylistSortSettings, String> {
    if expression.trim().is_empty() || expression.len() > MAX_EXPRESSION_BYTES {
        return Err(format!(
            "Enter a nonempty title format of at most {MAX_EXPRESSION_BYTES} bytes."
        ));
    }
    Program::compile(expression).map_err(|error| format!("Invalid title format: {error}"))?;
    let direction = match direction {
        0 => SortDirection::Ascending,
        1 => SortDirection::Descending,
        _ => return Err("Choose Ascending or Descending.".into()),
    };
    Ok(CustomPlaylistSortSettings {
        expression: expression.into(),
        direction,
    })
}

fn note(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .wrap(true)
        .build()
}

struct Action {
    window: glib::WeakRef<gtk::ApplicationWindow>,
    notice: glib::WeakRef<gtk::Label>,
    player: Arc<dyn Control>,
    files: Option<Arc<dyn FileControl>>,
    current: RefCell<crate::overlay_dialog::WeakSheet>,
    remembered: RefCell<CustomPlaylistSortSettings>,
    pending: Cell<bool>,
}

impl Action {
    fn notice(&self, text: &str) {
        if let Some(label) = self.notice.upgrade() {
            label.set_label(text);
        }
    }

    fn target(&self) -> Option<TabSnapshot> {
        let snapshot = self.player.snapshot();
        snapshot
            .tabs
            .iter()
            .find(|tab| Some(tab.id) == snapshot.active)
            .cloned()
    }

    fn still_current(&self, expected: &TabSnapshot) -> bool {
        self.target()
            .is_some_and(|tab| tab.id == expected.id && tab.revision == expected.revision)
    }

    fn open(self: &Rc<Self>) {
        if let Some(dialog) = self
            .current
            .borrow()
            .upgrade()
            .filter(|window| window.is_visible())
        {
            dialog.present();
            return;
        }
        if self.pending.get() {
            self.notice("Wait for the custom sort settings to finish loading or saving.");
            return;
        }
        let Some(tab) = self.target() else {
            self.notice("No active playlist.");
            return;
        };
        let Some(files) = self.files.clone() else {
            self.present(tab, None);
            return;
        };
        self.pending.set(true);
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = ask(files, FileRequest::CustomPlaylistSortLoad).await;
            let Some(action) = weak.upgrade() else {
                return;
            };
            action.pending.set(false);
            if !action.still_current(&tab) {
                action.notice("The playlist changed. Open Custom Sort again.");
                return;
            }
            let warning = match result {
                Ok(FileReply::CustomPlaylistSort(saved)) => {
                    action.remembered.replace(saved);
                    None
                }
                Ok(_) => Some("Could not load the saved custom sort.".to_owned()),
                Err(error) => Some(format!("Could not load the saved custom sort: {error}")),
            };
            action.present(tab, warning.as_deref());
        });
    }

    fn save(self: &Rc<Self>, applied: CustomPlaylistSortSettings) {
        self.remembered.replace(applied.clone());
        let Some(files) = self.files.clone() else {
            return;
        };
        self.pending.set(true);
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(files, FileRequest::CustomPlaylistSortSave(applied)).await;
            let Some(action) = weak.upgrade() else {
                return;
            };
            action.pending.set(false);
            match reply {
                Ok(FileReply::Done) => {}
                Ok(_) => action.notice("Playlist sorted, but the options could not be saved."),
                Err(error) => action.notice(&format!(
                    "Playlist sorted, but the options could not be saved: {error}"
                )),
            }
        });
    }

    fn present(self: &Rc<Self>, tab: TabSnapshot, warning: Option<&str>) {
        let Some(parent) = self.window.upgrade() else {
            return;
        };
        let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
        body.set_margin_top(14);
        body.set_margin_bottom(14);
        body.set_margin_start(14);
        body.set_margin_end(14);
        body.append(&note(&format!(
            "Sort the current “{}” playlist once. Column settings stay unchanged.",
            tab.title
        )));
        body.append(&note("Title format"));

        let initial = self.remembered.borrow().clone();
        let field = gtk::TextView::builder()
            .monospace(true)
            .wrap_mode(gtk::WrapMode::WordChar)
            .build();
        field.update_property(&[gtk::accessible::Property::Label("Sort title format")]);
        let expression = field.buffer();
        expression.set_text(&initial.expression);
        body.append(
            &gtk::ScrolledWindow::builder()
                .has_frame(true)
                .child(&field)
                .min_content_height(95)
                .vexpand(true)
                .build(),
        );
        let order = gtk::DropDown::from_strings(&["Ascending", "Descending"]);
        order.set_selected(if initial.direction == SortDirection::Descending {
            1
        } else {
            0
        });
        order.update_property(&[gtk::accessible::Property::Label("Sort order")]);
        body.append(&order);
        let feedback = note(warning.unwrap_or(""));
        body.append(&feedback);
        let wrap = gtk::Box::new(gtk::Orientation::Vertical, 0);
        body.set_vexpand(true);
        wrap.append(&body);
        let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        footer.add_css_class("ddb-prefs-footer");
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        buttons.set_hexpand(true);
        buttons.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        cancel.add_css_class("ddb-pill-btn");
        let sort = gtk::Button::with_label("Sort");
        sort.add_css_class("suggested-action");
        sort.add_css_class("ddb-pill-primary");
        buttons.append(&cancel);
        buttons.append(&sort);
        footer.append(&buttons);
        wrap.append(&footer);
        let dialog = crate::overlay_dialog::Sheet::new(
            &parent,
            "Custom Sort",
            530,
            310,
            false,
        );
        dialog.set_child(Some(&wrap));
        dialog.set_default_widget(Some(&sort));
        let weak_dialog = dialog.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(dialog) = weak_dialog.upgrade() {
                dialog.close();
            }
        });
        let weak_dialog = dialog.downgrade();
        dialog.on_escape(move || {
            if let Some(dialog) = weak_dialog.upgrade() {
                dialog.close();
            }
        });
        let owner = self.clone();
        let weak_dialog = dialog.downgrade();
        sort.connect_clicked(move |sort| {
            let Some(dialog) = weak_dialog.upgrade() else {
                return;
            };
            let text = expression.text(&expression.start_iter(), &expression.end_iter(), false);
            let settings = match validate(text.as_str(), order.selected()) {
                Ok(settings) => settings,
                Err(error) => {
                    feedback.set_label(&error);
                    return;
                }
            };
            let op = PlaylistSort::TitleFormat {
                expression: settings.expression.clone(),
                direction: settings.direction,
            };
            if let Err(error) = owner
                .player
                .sort_playlist_matching(tab.id, tab.revision, op)
            {
                feedback.set_label(&format!("Could not sort this playlist: {error}"));
                return;
            }
            sort.set_sensitive(false);
            owner.notice("");
            owner.save(settings);
            dialog.close();
        });
        *self.current.borrow_mut() = dialog.downgrade();
        dialog.present();
        dialog.focus_widget(&field);
    }
}

pub(super) fn install(
    window: &gtk::ApplicationWindow,
    notice: &gtk::Label,
    player: Arc<dyn Control>,
    files: Option<Arc<dyn FileControl>>,
) {
    let action = Rc::new(Action {
        window: window.downgrade(),
        notice: notice.downgrade(),
        player,
        files,
        current: RefCell::new(crate::overlay_dialog::WeakSheet::default()),
        remembered: RefCell::new(CustomPlaylistSortSettings::default()),
        pending: Cell::new(false),
    });
    chrome::action(window, "sort-playlist-custom", move || action.open());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_sort_validates_only_real_title_formats_and_supported_directions() {
        let settings = validate("%album%[' / '%title%]", 1).unwrap();
        assert_eq!(settings.direction, SortDirection::Descending);
        assert_eq!(settings.expression, "%album%[' / '%title%]");
        assert!(validate("   ", 0).is_err());
        assert!(validate("%unterminated", 0).is_err());
        assert!(validate(&"é".repeat(2049), 0).is_err());
        assert!(validate("%title%", 2).is_err());
    }

    fn matches(
        widget: &gtk::Widget,
        predicate: &impl Fn(&gtk::Widget) -> bool,
    ) -> Option<gtk::Widget> {
        if predicate(widget) {
            return Some(widget.clone());
        }
        std::iter::successors(widget.first_child(), |child| child.next_sibling())
            .find_map(|child| matches(&child, predicate))
    }

    #[test]
    fn custom_sort_dialog_cancels_and_does_not_retarget_a_stale_playlist() {
        if std::env::var("DDB_TEST_CUSTOM_SORT_GTK").as_deref() != Ok("1") {
            return;
        }
        use ddb_core::{Command, Player};
        use ddb_plugin_api::{Track, TrackKey};
        gtk::init().expect("run in private Xvfb");
        let player = Arc::new(Player::new());
        let tab = player.snapshot().active.unwrap();
        let fixture = |title: &str| Track {
            key: TrackKey {
                uri: format!("/synthetic/{title}.flac"),
                stream: None,
                range: Default::default(),
            },
            tags: [("title".into(), vec![title.into()])].into_iter().collect(),
            sample_rate: Some(48_000),
            cue: None,
        };
        player
            .apply(Command::Insert {
                tab,
                at: None,
                tracks: vec![fixture("Zebra"), fixture("Alpha")],
            })
            .unwrap();
        let window = gtk::ApplicationWindow::builder().build();
        let notice = gtk::Label::new(None);
        window.set_child(Some(&notice));
        window.present();
        let action = Rc::new(Action {
            window: window.downgrade(),
            notice: notice.downgrade(),
            player: player.clone(),
            files: None,
            current: RefCell::new(crate::overlay_dialog::WeakSheet::default()),
            remembered: RefCell::new(CustomPlaylistSortSettings::default()),
            pending: Cell::new(false),
        });
        let entries = || {
            action
                .target()
                .unwrap()
                .entries
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>()
        };
        let initial = entries();
        let prepare = || {
            action.open();
            let sheet = action.current.borrow().upgrade().unwrap();
            let dialog = sheet.fallback_window().unwrap().clone();
            let body = dialog.child().unwrap();
            let text = matches(&body, &|w| w.is::<gtk::TextView>())
                .and_downcast::<gtk::TextView>()
                .unwrap();
            text.buffer().set_text("%title%");
            (dialog, body)
        };
        let click = |body: &gtk::Widget, name: &str| {
            let button = matches(body, &|w| {
                w.downcast_ref::<gtk::Button>()
                    .is_some_and(|button| button.label().as_deref() == Some(name))
            })
            .and_downcast::<gtk::Button>()
            .unwrap();
            button.emit_clicked();
        };

        let (_dialog, body) = prepare();
        click(&body, "Cancel");
        assert_eq!(entries(), initial);
        assert!(action.remembered.borrow().expression.is_empty());

        let (stale, body) = prepare();
        player
            .apply(Command::Insert {
                tab,
                at: None,
                tracks: vec![fixture("Third")],
            })
            .unwrap();
        let after_edit = entries();
        click(&body, "Sort");
        assert_eq!(entries(), after_edit);
        assert!(action.remembered.borrow().expression.is_empty());
        assert!(matches(&body, &|w| {
            w.downcast_ref::<gtk::Label>()
                .is_some_and(|label| label.label().contains("Could not sort this playlist"))
        })
        .is_some());
        stale.close();

        let (_dialog, body) = prepare();
        click(&body, "Sort");
        assert_eq!(entries(), [initial[1], after_edit[2], initial[0]]);
        assert_eq!(action.remembered.borrow().expression, "%title%");
        window.close();
    }
}
