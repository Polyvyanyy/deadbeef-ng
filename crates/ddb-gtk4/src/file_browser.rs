//! A lazily opened folder tree and an independent filterable file list.
use crate::{batch_two_ui, files::*, release_ui::selected_label};
use ddb_core::Control;
use gtk::{gdk, gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

struct Browser {
    service: Arc<dyn FileControl>,
    player: Arc<dyn Control>,
    listing: gtk::ListBox,
    location: gtk::Label,
    status: gtk::Label,
    filter: gtk::SearchEntry,
    items: RefCell<Vec<FileBrowserEntry>>,
    current: RefCell<PathBuf>,
    request_id: Cell<u64>,
}

impl Browser {
    fn load(self: &Rc<Self>, directory: PathBuf) {
        let stamp = self.request_id.get().wrapping_add(1);
        self.request_id.set(stamp);
        self.current.replace(directory.clone());
        self.location.set_text(&directory.to_string_lossy());
        self.status.set_text("Reading folder…");
        self.items.borrow_mut().clear();
        self.draw();
        let weak = Rc::downgrade(self);
        let service = self.service.clone();
        glib::spawn_future_local(async move {
            let result = batch_two_ui::ask(service, BatchTwoRequest::Browse { directory }).await;
            let Some(owner) = weak
                .upgrade()
                .filter(|owner| owner.request_id.get() == stamp)
            else {
                return;
            };
            match result {
                Ok(BatchTwoReply::Browser(rows)) => {
                    owner.status.set_text("");
                    owner.items.replace(rows);
                    owner.draw();
                }
                Err(error) => owner.status.set_text(&error),
                _ => owner
                    .status
                    .set_text("The file service did not return this folder."),
            }
        });
    }

    fn perform(&self, path: PathBuf, new: bool, disposition: BrowserImportDisposition) {
        let target = if new {
            Some(BrowserImportTarget::New)
        } else {
            batch_two_ui::active(&self.player.snapshot())
        };
        let Some(target) = target else {
            self.status.set_text("No current playlist.");
            return;
        };
        batch_two_ui::start_import(
            self.service.clone(),
            target,
            vec![path],
            disposition,
            &self.status,
        );
    }

    fn draw(self: &Rc<Self>) {
        let needle = self.filter.text().to_lowercase();
        while let Some(row) = self.listing.first_child() {
            self.listing.remove(&row);
        }
        for item in self
            .items
            .borrow()
            .iter()
            .filter(|entry| entry.name.to_lowercase().contains(&needle))
        {
            let row = gtk::ListBoxRow::new();
            let directory = item.kind == FileBrowserKind::Directory;
            let contents = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            contents.set_margin_start(8);
            contents.set_margin_end(8);
            contents.set_margin_top(4);
            contents.set_margin_bottom(4);
            let icon = gtk::Image::from_icon_name(if directory {
                "folder-symbolic"
            } else {
                "audio-x-generic-symbolic"
            });
            let text = selected_label(&item.name);
            text.set_selectable(false);
            contents.append(&icon);
            contents.append(&text);
            row.set_child(Some(&contents));
            let click = gtk::GestureClick::builder().button(1).build();
            let weak = Rc::downgrade(self);
            let path = item.path.clone();
            click.connect_released(move |_, count, _, _| {
                if count != 2 {
                    return;
                }
                let Some(owner) = weak.upgrade() else {
                    return;
                };
                if directory {
                    owner.load(path.clone());
                } else {
                    owner.perform(path.clone(), false, BrowserImportDisposition::Play);
                }
            });
            row.add_controller(click);
            let context = gtk::GestureClick::builder().button(3).build();
            let weak = Rc::downgrade(self);
            let anchor = row.downgrade();
            let path = item.path.clone();
            context.connect_released(move |_, _, x, y| {
                let (Some(owner), Some(anchor)) = (weak.upgrade(), anchor.upgrade()) else {
                    return;
                };
                let popup = gtk::Popover::new();
                popup.set_has_arrow(false);
                popup.add_css_class("menu");
                popup.add_css_class("ddb-context-menu");
                popup.set_parent(&anchor);
                popup.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
                popup.connect_closed(|popup| popup.unparent());
                let menu = gtk::Box::new(gtk::Orientation::Vertical, 2);
                for (name, new, operation) in [
                    ("Play", false, BrowserImportDisposition::Play),
                    (
                        "Add to Current Playlist",
                        false,
                        BrowserImportDisposition::Add,
                    ),
                    ("Add to New Playlist", true, BrowserImportDisposition::Add),
                    ("Enqueue", false, BrowserImportDisposition::Enqueue),
                ] {
                    let item = gtk::Button::builder()
                        .label(name)
                        .has_frame(false)
                        .focus_on_click(false)
                        .build();
                    item.add_css_class("ddb-menu-item");
                    if let Some(label) = item.child().and_downcast::<gtk::Label>() {
                        label.set_xalign(0.0);
                        label.set_hexpand(true);
                    }
                    let (path, owner, popup) =
                        (path.clone(), Rc::downgrade(&owner), popup.downgrade());
                    item.connect_clicked(move |_| {
                        if let Some(popup) = popup.upgrade() {
                            popup.popdown();
                        }
                        if let Some(owner) = owner.upgrade() {
                            owner.perform(path.clone(), new, operation);
                        }
                    });
                    menu.append(&item);
                }
                popup.set_child(Some(&menu));
                popup.popup();
            });
            row.add_controller(context);
            let drag = gtk::DragSource::builder()
                .actions(gdk::DragAction::COPY)
                .build();
            let file = gdk::FileList::from_array(&[gio::File::for_path(&item.path)]);
            drag.connect_prepare(move |_, _, _| {
                Some(gdk::ContentProvider::for_value(&file.to_value()))
            });
            row.add_controller(drag);
            self.listing.append(&row);
        }
    }
}

fn tree_node(owner: &Rc<Browser>, path: PathBuf, title: &str, depth: usize) -> gtk::Expander {
    let line = gtk::Button::builder()
        .label(title)
        .has_frame(false)
        .halign(gtk::Align::Start)
        .build();
    let select = Rc::downgrade(owner);
    let directory = path.clone();
    line.connect_clicked(move |_| {
        if let Some(owner) = select.upgrade() {
            owner.load(directory.clone());
        }
    });
    let expander = gtk::Expander::new(None);
    expander.set_label_widget(Some(&line));
    let children = gtk::Box::new(gtk::Orientation::Vertical, 2);
    children.set_margin_start(12);
    expander.set_child(Some(&children));
    let once = Rc::new(Cell::new(false));
    let weak = Rc::downgrade(owner);
    expander.connect_expanded_notify(move |expander| {
        if !expander.is_expanded() || depth >= 24 || once.replace(true) {
            return;
        }
        let Some(owner) = weak.upgrade() else {
            return;
        };
        let (service, directory, children, owner, once) = (
            owner.service.clone(),
            path.clone(),
            children.downgrade(),
            weak.clone(),
            once.clone(),
        );
        glib::spawn_future_local(async move {
            let result = batch_two_ui::ask(service, BatchTwoRequest::Browse { directory }).await;
            let (Some(children), Some(owner)) = (children.upgrade(), owner.upgrade()) else {
                return;
            };
            match result {
                Ok(BatchTwoReply::Browser(rows)) => {
                    for row in rows
                        .into_iter()
                        .filter(|row| row.kind == FileBrowserKind::Directory)
                    {
                        children.append(&tree_node(&owner, row.path, &row.name, depth + 1));
                    }
                }
                Err(error) => {
                    once.set(false);
                    owner.status.set_text(&error);
                }
                _ => {
                    once.set(false);
                    owner
                        .status
                        .set_text("The folder tree could not be loaded.");
                }
            }
        });
    });
    expander
}

pub(crate) fn panel(service: Arc<dyn FileControl>, player: Arc<dyn Control>) -> gtk::Box {
    let root = gtk::Box::new(gtk::Orientation::Vertical, 5);
    let bookmark = gtk::Box::new(gtk::Orientation::Horizontal, 5);
    root.append(&bookmark);
    let tree = gtk::Box::new(gtk::Orientation::Vertical, 3);
    let split = gtk::Paned::builder()
        .orientation(gtk::Orientation::Horizontal)
        .wide_handle(true)
        .position(180)
        .vexpand(true)
        .build();
    let listing = gtk::ListBox::new();
    listing.set_placeholder(Some(&selected_label("No matching files or folders.")));
    let location = selected_label("");
    let status = selected_label("");
    let filter = gtk::SearchEntry::builder()
        .placeholder_text("Filter by name")
        .build();
    let browser_box = gtk::Box::new(gtk::Orientation::Vertical, 3);
    browser_box.append(&location);
    browser_box.append(&filter);
    browser_box.append(
        &gtk::ScrolledWindow::builder()
            .vexpand(true)
            .child(&listing)
            .build(),
    );
    split.set_start_child(Some(
        &gtk::ScrolledWindow::builder()
            .vexpand(true)
            .child(&tree)
            .build(),
    ));
    split.set_end_child(Some(&browser_box));
    root.append(&split);
    root.append(&status);
    let browser = Rc::new(Browser {
        service,
        player,
        listing,
        location,
        status,
        filter,
        items: RefCell::new(Vec::new()),
        current: RefCell::new(PathBuf::new()),
        request_id: Cell::new(0),
    });
    let home = glib::home_dir();
    let mut locations = vec![("Home", home.clone())];
    if let Some(music) = glib::user_special_dir(glib::UserDirectory::Music) {
        locations.push(("Music", music));
    }
    locations.push(("Roots", PathBuf::from("/")));
    for (title, path) in locations {
        let button = gtk::Button::with_label(title);
        let choose = Rc::downgrade(&browser);
        let directory = path.clone();
        button.connect_clicked(move |_| {
            if let Some(browser) = choose.upgrade() {
                browser.load(directory.clone());
            }
        });
        bookmark.append(&button);
        tree.append(&tree_node(&browser, path, title, 0));
    }
    let up = gtk::Button::builder()
        .icon_name("go-up-symbolic")
        .tooltip_text("Parent folder")
        .build();
    let weak = Rc::downgrade(&browser);
    up.connect_clicked(move |_| {
        if let Some(browser) = weak.upgrade() {
            let parent = browser.current.borrow().parent().map(Path::to_path_buf);
            if let Some(parent) = parent {
                browser.load(parent);
            }
        }
    });
    bookmark.append(&up);
    let weak = Rc::downgrade(&browser);
    browser.filter.connect_search_changed(move |_| {
        if let Some(browser) = weak.upgrade() {
            browser.draw();
        }
    });
    browser.load(home);
    root.connect_destroy(move |_| {
        let _ = &browser;
    });
    root
}
