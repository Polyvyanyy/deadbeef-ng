//! Context actions belong to the tab under the pointer, not the active playlist.
use crate::files::{ask, FileControl, FileReply, FileRequest};
use ddb_core::{Control, PlaybackStatus};
use ddb_plugin_api::PlaylistId;
use gtk::{gdk, glib, prelude::*};
use std::{cell::Cell, rc::Rc, sync::Arc};

#[derive(Clone)]
struct Target {
    id: PlaylistId,
    revision: u64,
    title: String,
}

pub(crate) struct TabContext {
    window: glib::WeakRef<gtk::ApplicationWindow>,
    player: Arc<dyn Control>,
    files: Option<Arc<dyn FileControl>>,
    popup: glib::WeakRef<gtk::Popover>,
    busy: Cell<bool>,
}

struct Modal(Rc<TabContext>);

impl Drop for Modal {
    fn drop(&mut self) {
        self.0.busy.set(false);
    }
}

impl TabContext {
    pub(crate) fn new(
        window: &gtk::ApplicationWindow,
        player: Arc<dyn Control>,
        files: Option<Arc<dyn FileControl>>,
    ) -> Rc<Self> {
        let view = Rc::new(Self {
            window: window.downgrade(),
            player,
            files,
            popup: glib::WeakRef::new(),
            busy: Cell::new(false),
        });
        let weak = Rc::downgrade(&view);
        window.connect_close_request(move |_| {
            if let Some(view) = weak.upgrade() {
                view.dismiss_popup();
            }
            glib::Propagation::Proceed
        });
        view
    }

    pub(crate) fn attach(
        self: &Rc<Self>,
        anchor: &impl IsA<gtk::Widget>,
        id: Option<PlaylistId>,
        keyboard: bool,
    ) {
        if self.files.is_none() {
            return;
        }
        let right = gtk::GestureClick::builder()
            .button(3)
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        let view = self.clone();
        let weak = anchor.as_ref().downgrade();
        right.connect_pressed(move |gesture, _, x, y| {
            if let Some(anchor) = weak.upgrade() {
                if view.open(&anchor, id, x as i32, y as i32) {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                }
            }
        });
        anchor.add_controller(right);
        if let Some(id) = id {
            for (mouse, count) in [(1, 2), (2, 1)] {
                let click = gtk::GestureClick::builder()
                    .button(mouse)
                    .propagation_phase(gtk::PropagationPhase::Capture)
                    .build();
                let view = self.clone();
                click.connect_pressed(move |gesture, pressed, _, _| {
                    if pressed != count {
                        return;
                    }
                    if let Some(target) = view.target(id) {
                        gesture.set_state(gtk::EventSequenceState::Claimed);
                        if mouse == 1 {
                            view.rename(target);
                        } else {
                            view.remove(target);
                        }
                    }
                });
                anchor.add_controller(click);
            }
        }
        if keyboard {
            let keys = gtk::EventControllerKey::new();
            let view = self.clone();
            let weak = anchor.as_ref().downgrade();
            keys.connect_key_pressed(move |_, key, _, state| {
                let tab_menu = key == gdk::Key::Menu
                    || (key == gdk::Key::F10 && state.contains(gdk::ModifierType::SHIFT_MASK));
                let other = gdk::ModifierType::CONTROL_MASK
                    | gdk::ModifierType::ALT_MASK
                    | gdk::ModifierType::SUPER_MASK;
                if tab_menu && !state.intersects(other) {
                    if let Some(anchor) = weak.upgrade() {
                        if view.open(&anchor, id, anchor.width() / 2, anchor.height() - 1) {
                            return glib::Propagation::Stop;
                        }
                    }
                }
                glib::Propagation::Proceed
            });
            anchor.add_controller(keys);
        }
    }

    pub(crate) fn dismiss_popup(&self) {
        let popup = self.popup.upgrade();
        self.popup.set(None);
        if let Some(popup) = popup {
            popup.popdown();
            if popup.parent().is_some() {
                popup.unparent();
            }
        }
    }

    fn target(&self, id: PlaylistId) -> Option<Target> {
        self.player
            .snapshot()
            .tabs
            .iter()
            .find(|tab| tab.id == id)
            .map(|tab| Target {
                id,
                revision: tab.revision,
                title: tab.title.clone(),
            })
    }

    fn open(self: &Rc<Self>, anchor: &gtk::Widget, id: Option<PlaylistId>, x: i32, y: i32) -> bool {
        let Some(window) = self.window.upgrade() else {
            return false;
        };
        if self.busy.get() || window.lookup_action("new-playlist").is_none() {
            return false;
        }
        let target = if let Some(id) = id {
            let Some(target) = self.target(id) else {
                return false;
            };
            Some(target)
        } else {
            None
        };
        self.dismiss_popup();
        let popup = gtk::Popover::builder()
            .has_arrow(false)
            .autohide(true)
            .pointing_to(&gdk::Rectangle::new(x, y, 1, 1))
            .build();
        popup.add_css_class("menu");
        popup.add_css_class("ddb-context-menu");
        let menu = gtk::Box::new(gtk::Orientation::Vertical, 2);
        menu.set_width_request(184);
        if let Some(target) = target {
            let rename = menu_button(&menu, "Rename Playlist…");
            let view = self.clone();
            let rename_target = target.clone();
            rename.connect_clicked(move |_| {
                view.dismiss_popup();
                view.rename(rename_target.clone());
            });
            let remove = menu_button(&menu, "Remove Playlist…");
            remove.add_css_class("destructive-menu");
            let view = self.clone();
            remove.connect_clicked(move |_| {
                view.dismiss_popup();
                view.remove(target.clone());
            });
            let sep = gtk::Separator::new(gtk::Orientation::Horizontal);
            sep.set_margin_top(2);
            sep.set_margin_bottom(2);
            menu.append(&sep);
        }
        let add = menu_button(&menu, "Add New Playlist");
        let view = self.clone();
        add.connect_clicked(move |_| {
            view.dismiss_popup();
            if let Some(window) = view.window.upgrade() {
                let _ = gtk::prelude::WidgetExt::activate_action(&window, "win.new-playlist", None);
            }
        });
        popup.set_child(Some(&menu));
        popup.set_parent(anchor);
        popup.connect_closed(|popup| {
            if popup.parent().is_some() {
                popup.unparent();
            }
        });
        self.popup.set(Some(&popup));
        popup.popup();
        true
    }

    fn begin(self: &Rc<Self>) -> Option<Modal> {
        if self.busy.replace(true) {
            return None;
        }
        Some(Modal(self.clone()))
    }

    fn rename(self: &Rc<Self>, target: Target) {
        let (Some(parent), Some(modal)) = (self.window.upgrade(), self.begin()) else {
            return;
        };
        if !self.is_current(&target) {
            alert(
                &parent,
                "Could not rename the playlist",
                "The playlist changed. Open its menu again.",
            );
            return;
        }
        let dialog = crate::overlay_dialog::Sheet::new(
            &parent,
            "Rename Playlist",
            410,
            -1,
            false,
        );
        dialog.set_resizable(false);
        let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
        body.set_margin_top(12);
        body.set_margin_bottom(12);
        body.set_margin_start(12);
        body.set_margin_end(12);
        let label = gtk::Label::new(Some("Playlist name"));
        label.set_xalign(0.0);
        body.append(&label);
        let entry = gtk::Entry::builder()
            .text(&target.title)
            .activates_default(true)
            .build();
        label.set_mnemonic_widget(Some(&entry));
        body.append(&entry);
        let message = gtk::Label::new(None);
        message.set_xalign(0.0);
        message.set_wrap(true);
        message.add_css_class("error");
        body.append(&message);
        let wrap = gtk::Box::new(gtk::Orientation::Vertical, 0);
        wrap.append(&body);
        let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        footer.add_css_class("ddb-prefs-footer");
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        buttons.set_hexpand(true);
        buttons.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        cancel.add_css_class("ddb-pill-btn");
        let okay = gtk::Button::with_label("Rename");
        okay.add_css_class("suggested-action");
        okay.add_css_class("ddb-pill-primary");
        buttons.append(&cancel);
        buttons.append(&okay);
        footer.append(&buttons);
        wrap.append(&footer);
        dialog.set_child(Some(&wrap));
        dialog.set_default_widget(Some(&okay));
        let weak = dialog.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(dialog) = weak.upgrade() {
                dialog.close();
            }
        });
        let weak = dialog.downgrade();
        dialog.on_escape(move || {
            if let Some(dialog) = weak.upgrade() {
                dialog.close();
            }
        });
        let hold = Rc::new(std::cell::RefCell::new(Some(modal)));
        dialog.connect_close_request(move || {
            hold.borrow_mut().take();
            glib::Propagation::Proceed
        });
        let weak = dialog.downgrade();
        let view = self.clone();
        let field = entry.clone();
        okay.connect_clicked(move |_| {
            let draft = field.text();
            let name = draft.trim();
            if name.is_empty() || draft.chars().any(char::is_control) || name.len() > 256 {
                message.set_label(
                    "Enter a nonempty name of at most 256 bytes, without control characters.",
                );
                return;
            }
            match view
                .player
                .rename_playlist_matching(target.id, target.revision, name.to_owned())
            {
                Ok(()) => {
                    if let Some(dialog) = weak.upgrade() {
                        dialog.close();
                    }
                }
                Err(error) => message.set_label(&error.to_string()),
            }
        });
        dialog.present();
        dialog.focus_widget(&entry);
        entry.select_region(0, -1);
    }

    fn is_current(&self, target: &Target) -> bool {
        self.target(target.id)
            .is_some_and(|now| now.revision == target.revision)
    }

    fn owns_current_track(&self, target: &Target) -> bool {
        let state = self.player.snapshot();
        if state.playhead.status == PlaybackStatus::Stopped {
            return false;
        }
        state.playhead.entry.is_some_and(|id| {
            state
                .tabs
                .iter()
                .any(|tab| tab.id == target.id && tab.entries.iter().any(|entry| entry.id == id))
        })
    }

    fn remove(self: &Rc<Self>, target: Target) {
        let (Some(service), Some(modal)) = (self.files.clone(), self.begin()) else {
            return;
        };
        let view = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let _modal = modal;
            let result = ask(service, FileRequest::Inspect { tab: target.id }).await;
            let Some(parent) = view.window.upgrade().filter(|window| window.is_visible()) else {
                return;
            };
            if !view.is_current(&target) {
                alert(&parent, "Could not remove the playlist", "The playlist changed. Open its menu again.");
                return;
            }
            if view.owns_current_track(&target) {
                alert(&parent, "Could not remove the playlist", "Stop playback before removing the playlist that owns the current track.");
                return;
            }
            let dirty = match result {
                Ok(FileReply::Info { dirty, .. }) => dirty,
                Ok(_) => {
                    alert(&parent, "Could not remove the playlist", "The player did not return playlist information.");
                    return;
                }
                Err(error) => {
                    alert(&parent, "Could not remove the playlist", &error);
                    return;
                }
            };
            let (detail, action) = if dirty {
                (
                    "This playlist has unsaved changes. Removing the tab loses those changes. Audio files and saved playlist files are not deleted.",
                    "Remove without saving",
                )
            } else {
                (
                    "Remove only this tab. Audio files and saved playlist files are not deleted.",
                    "Remove Playlist",
                )
            };
            let prompt = adw::AlertDialog::builder()
                .heading(format!("Remove “{}”?", target.title))
                .body(detail)
                .close_response("cancel")
                .default_response("cancel")
                .build();
            adw::prelude::AlertDialogExt::add_response(&prompt, "cancel", "Cancel");
            adw::prelude::AlertDialogExt::add_response(&prompt, "remove", action);
            adw::prelude::AlertDialogExt::set_response_appearance(
                &prompt,
                "remove",
                adw::ResponseAppearance::Destructive,
            );
            if adw::prelude::AlertDialogExtManual::choose_future(prompt, &parent).await != "remove" {
                return;
            }
            if view.owns_current_track(&target) {
                alert(&parent, "Could not remove the playlist", "Stop playback before removing the playlist that owns the current track.");
                return;
            }
            if let Err(error) = view.player.close_playlist_matching(target.id, target.revision, dirty) {
                alert(&parent, "Could not remove the playlist", &error.to_string());
            }
        });
    }
}

fn menu_button(menu: &gtk::Box, label: &str) -> gtk::Button {
    let button = gtk::Button::with_label(label);
    button.add_css_class("flat");
    button.add_css_class("ddb-menu-item");
    button.set_focus_on_click(false);
    if let Some(label) = button.child().and_downcast::<gtk::Label>() {
        label.set_xalign(0.0);
    }
    menu.append(&button);
    button
}

fn alert(parent: &gtk::ApplicationWindow, title: &str, detail: &str) {
    let dialog = adw::AlertDialog::builder()
        .heading(title)
        .body(detail)
        .close_response("ok")
        .default_response("ok")
        .build();
    adw::prelude::AlertDialogExt::add_response(&dialog, "ok", "OK");
    adw::prelude::AdwDialogExt::present(&dialog, Some(parent));
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_core::{Command, Player};
    use std::time::{Duration, Instant};

    struct Probe(Arc<Player>);

    impl FileControl for Probe {
        fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
            if let FileRequest::Inspect { tab } = request {
                return Ok(FileReply::Info {
                    source: self.0.playlist_path(tab),
                    dirty: self
                        .0
                        .playlist_dirty(tab)
                        .map_err(|error| error.to_string())?,
                });
            }
            Err("unexpected playlist tab request".into())
        }
    }

    fn drive(check: impl Fn() -> bool) {
        let ctx = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(4);
        while !check() {
            for _ in 0..16 {
                if !ctx.pending() {
                    break;
                }
                ctx.iteration(false);
            }
            assert!(
                Instant::now() < deadline,
                "playlist tab view did not settle"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn buttons(box_: &gtk::Box) -> Vec<gtk::Button> {
        let mut next = box_.first_child();
        let mut result = Vec::new();
        while let Some(widget) = next.take() {
            next = widget.next_sibling();
            if let Ok(button) = widget.downcast::<gtk::Button>() {
                result.push(button);
            }
        }
        result
    }

    fn caption(button: &gtk::Button) -> String {
        button.label().unwrap_or_default().to_string()
    }

    #[test]
    fn tab_context_renames_the_background_occurrence_and_blank_context_only_adds() {
        if std::env::var("DDB_TEST_TAB_CONTEXT_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().expect("run in private Xvfb");
        let player = Arc::new(Player::new());
        let old = player.snapshot().active.unwrap();
        player
            .apply(Command::Insert {
                tab: old,
                at: None,
                tracks: vec![ddb_plugin_api::Track {
                    key: ddb_plugin_api::TrackKey {
                        uri: "/synthetic/01.flac".into(),
                        stream: None,
                        range: Default::default(),
                    },
                    sample_rate: None,
                    cue: None,
                    tags: Default::default(),
                }],
            })
            .unwrap();
        let entry = player.snapshot().tabs[0].entries[0].id;
        player.enqueue(&[entry]).unwrap();
        let front = player.create_tab("Second album").unwrap();
        let parent = gtk::ApplicationWindow::builder().default_width(640).build();
        let create = gtk::gio::SimpleAction::new("new-playlist", None);
        let service = player.clone();
        create.connect_activate(move |_, _| {
            service.create_tab("New playlist").unwrap();
        });
        parent.add_action(&create);
        let context = TabContext::new(
            &parent,
            player.clone(),
            Some(Arc::new(Probe(player.clone()))),
        );
        let contents = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        let tab = gtk::Button::with_label("Default");
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        contents.append(&tab);
        contents.append(&spacer);
        context.attach(&tab, Some(old), true);
        context.attach(&spacer, None, false);
        parent.set_child(Some(&contents));
        parent.present();
        drive(|| tab.is_mapped() && spacer.width() > 20);

        let menu = |anchor: &gtk::Widget, id| {
            assert!(context.open(anchor, id, 8, 8));
            buttons(
                &context
                    .popup
                    .upgrade()
                    .unwrap()
                    .child()
                    .and_downcast()
                    .unwrap(),
            )
        };
        assert_eq!(
            menu(tab.upcast_ref(), Some(old))
                .iter()
                .map(caption)
                .collect::<Vec<_>>(),
            ["Rename Playlist…", "Remove Playlist…", "Add New Playlist"],
        );
        let find_dialog = || {
            gtk::Window::list_toplevels()
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
                .find(|win| win.title().as_deref() == Some("Rename Playlist") && win.is_visible())
                .unwrap()
        };
        let fields = |dialog: &gtk::Window| {
            let body = dialog.child().and_downcast::<gtk::Box>().unwrap();
            let entry = body
                .first_child()
                .and_then(|label| label.next_sibling())
                .and_downcast::<gtk::Entry>()
                .unwrap();
            let controls = buttons(&body.last_child().and_downcast().unwrap());
            (entry, controls)
        };
        menu(tab.upcast_ref(), Some(old))[0].emit_clicked();
        let dialog = find_dialog();
        let (name, actions) = fields(&dialog);
        assert_eq!(name.text(), "Default");
        name.set_text("Canceled");
        actions[0].emit_clicked();
        drive(|| !context.busy.get());
        assert_eq!(context.target(old).unwrap().title, "Default");

        menu(tab.upcast_ref(), Some(old))[0].emit_clicked();
        let dialog = find_dialog();
        let (name, actions) = fields(&dialog);
        player.rename_tab(old, "Edited elsewhere".into()).unwrap();
        name.set_text("Stale draft");
        actions[1].emit_clicked();
        assert!(dialog.is_visible());
        assert_eq!(context.target(old).unwrap().title, "Edited elsewhere");
        actions[0].emit_clicked();
        drive(|| !context.busy.get());

        menu(tab.upcast_ref(), Some(old))[0].emit_clicked();
        let dialog = find_dialog();
        let (name, actions) = fields(&dialog);
        name.set_text("Album A");
        actions[1].emit_clicked();
        drive(|| !context.busy.get());
        let state = player.snapshot();
        assert_eq!(state.active, Some(front));
        assert_eq!(context.target(old).unwrap().title, "Album A");
        assert_eq!(&*state.queue, &[entry]);
        assert!(state.playhead.entry.is_none());
        assert_eq!(state.tabs[0].entries[0].id, entry);

        let available = menu(spacer.upcast_ref(), None);
        assert_eq!(
            available.iter().map(caption).collect::<Vec<_>>(),
            ["Add New Playlist"]
        );
        available[0].emit_clicked();
        assert_eq!(player.snapshot().tabs.len(), 3);
        assert_ne!(player.snapshot().active, Some(front));
        assert_eq!(&*player.snapshot().queue, &[entry]);
        context.dismiss_popup();
        parent.close();
    }
}
