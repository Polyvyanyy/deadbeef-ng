//! Queue edits capture the exact ordered occurrence list shown on screen.
use crate::{model::PlaybackQueueView, release_ui::selected_label};
use ddb_core::{Command, Control, QueueChange, Snapshot};
use ddb_plugin_api::EntryId;
use gtk::{gdk, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

static NEXT_PANEL: AtomicU64 = AtomicU64::new(1);

struct Queue {
    player: Arc<dyn Control>,
    list: gtk::ListBox,
    feedback: gtk::Label,
    displayed: RefCell<PlaybackQueueView>,
    panel_id: u64,
    serial: Cell<u64>,
    up: gtk::Button,
    down: gtk::Button,
    remove: gtk::Button,
    clear: gtk::Button,
}

impl Queue {
    fn selected(&self) -> Vec<usize> {
        self.list
            .selected_rows()
            .into_iter()
            .filter_map(|row| usize::try_from(row.index()).ok())
            .collect()
    }

    fn sync(&self) {
        let len = self.displayed.borrow().ordered.len();
        let indices = self.selected();
        self.up
            .set_sensitive(matches!(indices.as_slice(), [p] if *p > 0));
        self.down
            .set_sensitive(matches!(indices.as_slice(), [p] if *p + 1 < len));
        self.remove.set_sensitive(!indices.is_empty());
        self.clear.set_sensitive(len > 0);
    }

    fn edit(&self, edit: QueueChange) -> bool {
        let expected = self.displayed.borrow().ordered.clone();
        if self.player.snapshot().queue != expected {
            self.feedback
                .set_text("The queue changed. Review the new order and try again.");
            return false;
        }
        match self
            .player
            .try_command(Command::EditPlaybackQueue { expected, edit })
        {
            Ok(_) => {
                self.feedback.set_text("");
                true
            }
            Err(_) => {
                self.feedback.set_text("The player is busy. Try again.");
                false
            }
        }
    }

    fn draw(self: &Rc<Self>, state: &Snapshot, force: bool) {
        let view = PlaybackQueueView::from(state);
        if !force && view == *self.displayed.borrow() {
            return;
        }
        let normalized = self.selected();
        let serial = self.serial.get().wrapping_add(1);
        self.serial.set(serial);
        self.displayed.replace(view.clone());
        while let Some(row) = self.list.row_at_index(0) {
            self.list.remove(&row);
        }
        let entries = state
            .tabs
            .iter()
            .flat_map(|tab| tab.entries.iter().map(|entry| (entry.id, entry)))
            .collect::<HashMap<EntryId, _>>();
        for (index, entry) in view.ordered.iter().enumerate() {
            let title = entries.get(entry).map_or_else(
                || format!("Playlist entry {}", entry.0),
                |entry| {
                    entry
                        .track
                        .tags
                        .iter()
                        .find(|(key, _)| key.eq_ignore_ascii_case("title"))
                        .and_then(|(_, values)| values.first())
                        .filter(|value| !value.trim().is_empty())
                        .cloned()
                        .unwrap_or_else(|| entry.track.key.uri.clone())
                },
            );
            let row = gtk::ListBoxRow::new();
            let label = selected_label(&format!("{}. {title}", index + 1));
            label.set_selectable(false);
            label.set_margin_top(4);
            label.set_margin_bottom(4);
            label.set_margin_start(8);
            label.set_margin_end(8);
            if view.playing == Some(*entry) {
                label.add_css_class("accent");
            }
            row.set_child(Some(&label));
            let drag = gtk::DragSource::builder()
                .actions(gdk::DragAction::MOVE)
                .build();
            let payload = (self.panel_id, serial, index as u64).to_variant();
            drag.connect_prepare(move |_, _, _| {
                Some(gdk::ContentProvider::for_value(&payload.to_value()))
            });
            row.add_controller(drag);
            let drop = gtk::DropTarget::new(glib::Variant::static_type(), gdk::DragAction::MOVE);
            let owner = Rc::downgrade(self);
            drop.connect_drop(move |_, value, _, _| {
                let Some(owner) = owner.upgrade() else {
                    return false;
                };
                let Ok(variant) = value.get::<glib::Variant>() else {
                    return false;
                };
                let Some((panel, generation, from)) = variant.get::<(u64, u64, u64)>() else {
                    return false;
                };
                let Ok(from) = usize::try_from(from) else {
                    return false;
                };
                if owner.panel_id != panel
                    || owner.serial.get() != generation
                    || from == index
                    || from >= owner.displayed.borrow().ordered.len()
                {
                    return false;
                }
                owner.edit(QueueChange::Move { from, to: index })
            });
            row.add_controller(drop);
            self.list.append(&row);
            if normalized.contains(&index) {
                self.list.select_row(Some(&row));
            }
        }
        self.sync();
    }
}

pub(crate) fn panel(player: Arc<dyn Control>) -> gtk::Box {
    let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Multiple)
        .build();
    let modern = crate::adwaita_theme::is_modern();
    if modern {
        let empty = adw::StatusPage::builder()
            .icon_name("media-playlist-consecutive-symbolic")
            .title("Queue Is Empty")
            .description("Right-click a track in the playlist to add it to the playback queue.")
            .vexpand(true)
            .hexpand(true)
            .build();
        empty.add_css_class("compact");
        list.set_placeholder(Some(&empty));
    } else {
        let empty = gtk::Box::new(gtk::Orientation::Vertical, 8);
        empty.add_css_class("ddb-empty-state");
        empty.set_halign(gtk::Align::Center);
        empty.set_valign(gtk::Align::Center);
        let empty_icon = gtk::Image::from_icon_name("media-playlist-consecutive-symbolic");
        empty_icon.set_pixel_size(40);
        empty_icon.add_css_class("dim-label");
        let empty_title = gtk::Label::new(Some("Queue Is Empty"));
        empty_title.add_css_class("ddb-title-2");
        let empty_sub = gtk::Label::new(Some("Right-click a track in the playlist to add it to the playback queue."));
        empty_sub.add_css_class("dim-label");
        empty_sub.set_wrap(true);
        empty_sub.set_justify(gtk::Justification::Center);
        empty.append(&empty_icon);
        empty.append(&empty_title);
        empty.append(&empty_sub);
        list.set_placeholder(Some(&empty));
    }
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .has_frame(true)
        .min_content_height(160)
        .child(&list)
        .build();
    root.append(&scroll);
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    buttons.set_valign(gtk::Align::Center);
    let move_group = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    move_group.add_css_class("linked");
    let up = gtk::Button::with_label("Move Up");
    let down = gtk::Button::with_label("Move Down");
    if !modern {
        up.add_css_class("ddb-pill-btn");
        down.add_css_class("ddb-pill-btn");
    }
    move_group.append(&up);
    move_group.append(&down);
    buttons.append(&move_group);
    let remove = gtk::Button::with_label("Remove Selected");
    let clear = gtk::Button::with_label("Clear Queue");
    if !modern {
        remove.add_css_class("ddb-pill-btn");
        clear.add_css_class("ddb-pill-btn");
    }
    clear.set_tooltip_text(Some("Remove all upcoming tracks from the queue"));
    buttons.append(&remove);
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    buttons.append(&spacer);
    buttons.append(&clear);
    root.append(&buttons);
    let feedback = selected_label("");
    root.append(&feedback);
    let queue = Rc::new(Queue {
        player,
        list,
        feedback,
        displayed: RefCell::new(PlaybackQueueView::default()),
        panel_id: NEXT_PANEL.fetch_add(1, Ordering::Relaxed),
        serial: Cell::new(0),
        up,
        down,
        remove,
        clear,
    });
    let weak = Rc::downgrade(&queue);
    queue.list.connect_selected_rows_changed(move |_| {
        if let Some(queue) = weak.upgrade() {
            queue.sync();
        }
    });
    for (button, by) in [(&queue.up, -1), (&queue.down, 1)] {
        let weak = Rc::downgrade(&queue);
        button.connect_clicked(move |_| {
            let Some(queue) = weak.upgrade() else { return };
            let [from] = queue.selected()[..] else { return };
            if let Some(to) = from.checked_add_signed(by) {
                queue.edit(QueueChange::Move { from, to });
            }
        });
    }
    let weak = Rc::downgrade(&queue);
    queue.remove.connect_clicked(move |_| {
        let Some(queue) = weak.upgrade() else { return };
        let mut positions = queue.selected();
        positions.sort_unstable();
        if !positions.is_empty() {
            queue.edit(QueueChange::Remove { positions });
        }
    });
    let weak = Rc::downgrade(&queue);
    queue.clear.connect_clicked(move |_| {
        if let Some(queue) = weak.upgrade() {
            queue.edit(QueueChange::Clear);
        }
    });
    queue.draw(&queue.player.snapshot(), true);
    let weak = root.downgrade();
    let mut version = None;
    glib::timeout_add_local(Duration::from_millis(100), move || {
        if weak.upgrade().is_none() {
            return glib::ControlFlow::Break;
        }
        let snapshot = queue.player.snapshot();
        if version != Some(snapshot.version) {
            version = Some(snapshot.version);
            queue.draw(&snapshot, false);
        }
        glib::ControlFlow::Continue
    });
    root
}

pub(crate) fn install(window: &gtk::ApplicationWindow, player: Arc<dyn Control>) {
    let parent = window.downgrade();
    let open: std::cell::RefCell<Option<crate::overlay_dialog::WeakSheet>> =
        std::cell::RefCell::new(None);
    crate::chrome::action(window, "playback-queue", move || {
        if let Some(sheet) = open
            .borrow()
            .as_ref()
            .and_then(crate::overlay_dialog::WeakSheet::upgrade)
            .filter(|s| s.is_visible())
        {
            sheet.present();
            return;
        }
        let Some(parent) = parent.upgrade() else {
            return;
        };
        let wrap = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let contents = panel(player.clone());
        contents.set_vexpand(true);
        contents.set_margin_top(12);
        contents.set_margin_bottom(10);
        contents.set_margin_start(14);
        contents.set_margin_end(14);
        wrap.append(&contents);
        let sheet =
            crate::overlay_dialog::Sheet::new(&parent, "Playback Queue", 620, 390, true);
        let footer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        footer.add_css_class("ddb-prefs-footer");
        let close = gtk::Button::with_label("Close");
        if !crate::adwaita_theme::is_modern() {
            close.add_css_class("ddb-pill-btn");
        }
        close.set_hexpand(true);
        close.set_halign(gtk::Align::End);
        footer.append(&close);
        wrap.append(&footer);
        sheet.set_child(Some(&wrap));
        let dialog = sheet.downgrade();
        close.connect_clicked(move |_| {
            if let Some(dialog) = dialog.upgrade() {
                dialog.close();
            }
        });
        sheet.focus_widget(&close);
        let weak = sheet.downgrade();
        sheet.on_escape(move || {
            if let Some(sheet) = weak.upgrade() {
                sheet.close();
            }
        });
        *open.borrow_mut() = Some(sheet.downgrade());
        sheet.present();
    });
}
