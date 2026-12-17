use crate::{
    model::{PlaylistModel, PlaylistSnapshot},
    playlist::{Column, PlaylistPane},
};
use ddb_core::{Control, PlaylistSort, SortDirection};
use ddb_plugin_api::PlaylistId;
use gtk::{gdk, gio, glib, pango, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SortStamp {
    tab: PlaylistId,
    revision: u64,
    column: usize,
    direction: SortDirection,
}

impl SortStamp {
    fn applies(self, tab: PlaylistId, revision: u64) -> bool {
        self.tab == tab && self.revision == revision
    }
}

fn next_direction(
    stamp: Option<SortStamp>,
    tab: PlaylistId,
    revision: u64,
    column: usize,
) -> SortDirection {
    // Classic GTK first sorts a newly clicked column descending.
    match stamp.filter(|stamp| stamp.applies(tab, revision) && stamp.column == column) {
        Some(stamp) if stamp.direction == SortDirection::Descending => SortDirection::Ascending,
        _ => SortDirection::Descending,
    }
}

struct Heading {
    label: glib::WeakRef<gtk::Label>,
    title: String,
}

struct HeaderSort {
    source: PlaylistModel,
    subscription: RefCell<Option<glib::SignalHandlerId>>,
    view: glib::WeakRef<gtk::ListView>,
    search: glib::WeakRef<gtk::SearchEntry>,
    bar: glib::WeakRef<gtk::SearchBar>,
    notice: glib::WeakRef<gtk::Label>,
    headings: Vec<Heading>,
    player: Arc<dyn Control>,
    pending: Cell<bool>,
    applied: Cell<Option<SortStamp>>,
}

impl Drop for HeaderSort {
    fn drop(&mut self) {
        if let Some(subscription) = self.subscription.take() {
            self.source.disconnect(subscription);
        }
    }
}

impl HeaderSort {
    fn notice(&self, text: &str) {
        if let Some(notice) = self.notice.upgrade() {
            notice.set_label(text);
        }
    }

    fn filtered(&self) -> bool {
        self.bar.upgrade().is_some_and(|bar| bar.is_search_mode())
            && self
                .search
                .upgrade()
                .is_some_and(|entry| !entry.text().trim().is_empty())
    }

    fn displayed(&self) -> Option<PlaylistSnapshot> {
        let view = self
            .view
            .upgrade()
            .filter(gtk::prelude::WidgetExt::is_mapped)?;
        let source = self.source.snapshot();
        PlaylistPane::projects_snapshot(&view, &source).then_some(source)
    }

    fn sort(self: &Rc<Self>, column: usize, expression: &str) {
        if self.pending.get() {
            return;
        }
        if self.filtered() {
            self.notice("Clear the playlist search before sorting the full playlist.");
            return;
        }
        let Some(displayed) = self.displayed() else {
            self.notice("Wait for the active playlist rows to finish updating.");
            return;
        };
        let (Some(tab), Some(revision)) = (displayed.tab, displayed.revision) else {
            return;
        };
        if displayed.entries.is_empty() {
            return;
        }
        let direction = next_direction(self.applied.get(), tab, revision, column);
        self.pending.set(true);
        self.reflect();
        let player = self.player.clone();
        let sort = PlaylistSort::TitleFormat {
            expression: expression.to_owned(),
            direction,
        };
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result =
                gio::spawn_blocking(move || player.sort_playlist_matching(tab, revision, sort))
                    .await;
            let Some(header) = weak.upgrade() else {
                return;
            };
            header.pending.set(false);
            match result {
                Ok(Ok(revision)) => header.applied.set(Some(SortStamp {
                    tab,
                    revision,
                    column,
                    direction,
                })),
                Ok(Err(error)) => header.notice(&format!("Could not sort this playlist: {error}")),
                Err(_) => header.notice("Playlist sorting did not finish."),
            }
            header.reflect();
        });
    }

    fn reflect(&self) {
        let stamp = self.applied.get().filter(|stamp| {
            !self.pending.get()
                && !self.filtered()
                && self.displayed().is_some_and(|view| {
                    view.tab == Some(stamp.tab) && view.revision == Some(stamp.revision)
                })
        });
        for (column, heading) in self.headings.iter().enumerate() {
            let Some(label) = heading.label.upgrade() else {
                continue;
            };
            let sort = stamp
                .filter(|stamp| stamp.column == column)
                .map(|stamp| stamp.direction);
            let settings = label.settings();
            let alternative = settings
                .find_property("gtk-alternative-sort-arrows")
                .is_some()
                && settings.property::<bool>("gtk-alternative-sort-arrows");
            let (up, down) = if alternative {
                ('↓', '↑')
            } else {
                ('↑', '↓')
            };
            let (text, role, ellipsize) = match sort {
                Some(SortDirection::Ascending) => (
                    format!("{} {up}", heading.title),
                    gtk::AccessibleSort::Ascending,
                    pango::EllipsizeMode::Middle,
                ),
                Some(SortDirection::Descending) => (
                    format!("{} {down}", heading.title),
                    gtk::AccessibleSort::Descending,
                    pango::EllipsizeMode::Middle,
                ),
                None => (
                    heading.title.clone(),
                    gtk::AccessibleSort::None,
                    pango::EllipsizeMode::End,
                ),
            };
            if label.label() != text {
                label.set_label(&text);
                label.set_ellipsize(ellipsize);
                label.update_property(&[gtk::accessible::Property::Sort(role)]);
            }
        }
    }
}

pub(crate) fn install(
    pane: &PlaylistPane,
    columns: &[Column],
    source: &PlaylistModel,
    player: Arc<dyn Control>,
    notice: Option<&gtk::Label>,
) {
    let labels = pane.headings();
    let this = Rc::new(HeaderSort {
        source: source.clone(),
        subscription: RefCell::new(None),
        view: pane.view.downgrade(),
        search: pane.search.downgrade(),
        bar: pane.search_bar.downgrade(),
        notice: notice.map_or_else(glib::WeakRef::new, |notice| notice.downgrade()),
        headings: labels
            .iter()
            .zip(columns)
            .map(|(label, column)| Heading {
                label: label.downgrade(),
                title: column.title.clone(),
            })
            .collect(),
        player,
        pending: Cell::new(false),
        applied: Cell::new(None),
    });
    let weak = Rc::downgrade(&this);
    this.subscription
        .replace(Some(source.connect_items_changed(move |_, _, _, _| {
            if let Some(header) = weak.upgrade() {
                header.reflect();
            }
        })));
    let weak = Rc::downgrade(&this);
    pane.view.connect_model_notify(move |_| {
        let weak = weak.clone();
        glib::idle_add_local_once(move || {
            if let Some(header) = weak.upgrade() {
                header.reflect();
            }
        });
    });
    let weak = Rc::downgrade(&this);
    pane.search.connect_changed(move |_| {
        if let Some(header) = weak.upgrade() {
            header.reflect();
        }
    });
    let weak = Rc::downgrade(&this);
    pane.search_bar
        .connect_search_mode_enabled_notify(move |_| {
            if let Some(header) = weak.upgrade() {
                header.reflect();
            }
        });
    for (index, (label, column)) in labels.iter().zip(columns).enumerate() {
        let Some(expression) = column.sort_expression() else {
            continue;
        };
        label.set_tooltip_text(Some(&format!(
            "{}\nClick or press Enter to sort. Right-click or press Shift+F10 for column options.",
            column.title
        )));
        let click = gtk::GestureClick::builder().button(1).build();
        let pressed = Rc::new(Cell::new(false));
        let on_press = pressed.clone();
        click.connect_pressed(move |click, presses, _, _| {
            on_press.set(presses == 1 && plain(click.current_event_state()));
        });
        let header = this.clone();
        let key = expression.to_owned();
        click.connect_released(move |click, presses, _, _| {
            if pressed.replace(false) && presses == 1 && plain(click.current_event_state()) {
                header.sort(index, &key);
            }
        });
        label.add_controller(click);
        let keyboard = gtk::EventControllerKey::new();
        let header = this.clone();
        let key = expression.to_owned();
        keyboard.connect_key_pressed(move |_, keyval, _, modifiers| {
            if plain(modifiers)
                && matches!(
                    keyval,
                    gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::space
                )
            {
                header.sort(index, &key);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        label.add_controller(keyboard);
    }
}

fn plain(modifiers: gdk::ModifierType) -> bool {
    use gdk::ModifierType as Mod;
    !modifiers.intersects(
        Mod::SHIFT_MASK
            | Mod::CONTROL_MASK
            | Mod::ALT_MASK
            | Mod::SUPER_MASK
            | Mod::META_MASK
            | Mod::HYPER_MASK,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_sort_requires_the_exact_column_tab_and_revision_to_toggle() {
        let tab = PlaylistId(8);
        let stamp = Some(SortStamp {
            tab,
            revision: 17,
            column: 3,
            direction: SortDirection::Descending,
        });
        assert_eq!(next_direction(None, tab, 17, 3), SortDirection::Descending);
        assert_eq!(next_direction(stamp, tab, 17, 3), SortDirection::Ascending);
        assert_eq!(next_direction(stamp, tab, 18, 3), SortDirection::Descending);
        assert_eq!(next_direction(stamp, tab, 17, 4), SortDirection::Descending);
        assert_eq!(
            next_direction(stamp, PlaylistId(9), 17, 3),
            SortDirection::Descending
        );
        assert!(plain(gdk::ModifierType::empty()));
        assert!(!plain(gdk::ModifierType::SHIFT_MASK));
        assert!(!plain(gdk::ModifierType::CONTROL_MASK));
    }
}
