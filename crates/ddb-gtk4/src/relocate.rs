//! Preview and commit folder changes to playlist references, not media files.
use crate::files::{ask, FileControl, FileReply, FileRequest};
use gtk::{glib, prelude::*};
use std::{
    cell::Cell,
    path::{Component, PathBuf},
    rc::Rc,
    sync::Arc,
};

#[derive(Debug, PartialEq, Eq)]
struct Draft {
    source: PathBuf,
    destination: PathBuf,
    all_playlists: bool,
}

impl Draft {
    fn read(source: &str, destination: &str, scope: u32) -> Result<Self, &'static str> {
        fn folder(text: &str) -> Result<PathBuf, &'static str> {
            if text.is_empty() {
                return Err("Enter both folder paths.");
            }
            if text.contains('\0') || text.len() > 4096 {
                return Err("Enter a valid local folder path, at most 4096 bytes.");
            }
            let path = PathBuf::from(text);
            if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
                return Err("Use absolute local folder paths without “..”.");
            }
            Ok(path)
        }
        let source = folder(source)?;
        let destination = folder(destination)?;
        if source == destination {
            return Err("The source and destination folders must be different.");
        }
        let all_playlists = match scope {
            0 => false,
            1 => true,
            _ => return Err("Choose a playlist scope."),
        };
        Ok(Self {
            source,
            destination,
            all_playlists,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Editing,
    Choosing,
    Previewing,
    Applying,
}

#[derive(Clone, Copy)]
enum Pick {
    Source,
    Destination,
}

#[derive(Clone, Copy)]
struct Preview {
    ticket: u64,
    occurrences: usize,
}

struct Form {
    window: glib::WeakRef<gtk::Window>,
    service: Arc<dyn FileControl>,
    source: gtk::Entry,
    destination: gtk::Entry,
    source_browse: gtk::Button,
    destination_browse: gtk::Button,
    scope: gtk::DropDown,
    status: gtk::Label,
    preview: gtk::Button,
    commit: gtk::Button,
    cancel: gtk::Button,
    phase: Cell<Phase>,
    generation: Cell<u64>,
    checked: Cell<Option<Preview>>,
    closed: Cell<bool>,
}

fn discard(service: Arc<dyn FileControl>, ticket: u64) {
    glib::MainContext::default().spawn_local(async move {
        let _ = ask(service, FileRequest::RelocateDiscard { ticket }).await;
    });
}

// The native chooser lets this read-only workflow explicitly prohibit creating
// folders. FileDialog does not expose that switch.
#[allow(deprecated)]
async fn browse_folder(window: &gtk::Window, pick: Pick) -> Result<Option<PathBuf>, &'static str> {
    let chooser = gtk::FileChooserNative::builder()
        .title(match pick {
            Pick::Source => "Choose source folder",
            Pick::Destination => "Choose destination folder",
        })
        .transient_for(window)
        .action(gtk::FileChooserAction::SelectFolder)
        .accept_label("Choose")
        .cancel_label("Cancel")
        .modal(true)
        .build();
    chooser.set_create_folders(false);
    let response = chooser.run_future().await;
    let chosen = if response == gtk::ResponseType::Accept {
        chooser
            .file()
            .and_then(|file| file.path())
            .filter(|path| path.is_absolute())
            .map(Some)
            .ok_or("Choose a local folder.")
    } else {
        Ok(None)
    };
    chooser.destroy();
    chosen
}

impl Form {
    fn draft(&self) -> Result<Draft, &'static str> {
        Draft::read(
            &self.source.text(),
            &self.destination.text(),
            self.scope.selected(),
        )
    }

    fn refresh(&self) {
        let phase = self.phase.get();
        let editing = phase == Phase::Editing;
        let fields = editing || phase == Phase::Previewing;
        self.source.set_sensitive(fields);
        self.destination.set_sensitive(fields);
        self.scope.set_sensitive(fields);
        self.source_browse.set_sensitive(editing);
        self.destination_browse.set_sensitive(editing);
        self.preview.set_sensitive(editing && self.draft().is_ok());
        self.commit
            .set_sensitive(editing && self.checked.get().is_some());
        self.cancel.set_sensitive(phase != Phase::Applying);
        if let Some(window) = self.window.upgrade() {
            window.set_deletable(phase != Phase::Applying);
        }
    }

    fn invalidate(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        if let Some(previous) = self.checked.take() {
            discard(self.service.clone(), previous.ticket);
        }
    }

    fn changed(&self) {
        self.invalidate();
        self.cancel.set_label("Cancel");
        self.status.set_label(match self.draft() {
            Ok(_) => "Preview the matching playlist entries before applying.",
            Err(reason) => reason,
        });
        self.refresh();
    }

    fn close(&self) -> glib::Propagation {
        if self.phase.get() == Phase::Applying {
            return glib::Propagation::Stop;
        }
        self.closed.set(true);
        self.invalidate();
        glib::Propagation::Proceed
    }

    fn choose(self: &Rc<Self>, pick: Pick) {
        if self.closed.get() || self.phase.get() != Phase::Editing {
            return;
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        self.phase.set(Phase::Choosing);
        self.refresh();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = browse_folder(&window, pick).await;
            let Some(form) = weak.upgrade().filter(|form| !form.closed.get()) else {
                return;
            };
            form.phase.set(Phase::Editing);
            match result {
                Ok(Some(path)) => {
                    if let Some(text) = path.to_str() {
                        match pick {
                            Pick::Source => form.source.set_text(text),
                            Pick::Destination => form.destination.set_text(text),
                        }
                    } else {
                        form.status
                            .set_label("Choose a folder with a valid UTF-8 path.");
                    }
                }
                Ok(None) => {}
                Err(error) => form.status.set_label(error),
            }
            form.refresh();
        });
    }

    fn preview(self: &Rc<Self>) {
        if self.closed.get() || self.phase.get() != Phase::Editing {
            return;
        }
        let Ok(draft) = self.draft() else {
            return;
        };
        self.invalidate();
        self.phase.set(Phase::Previewing);
        self.cancel.set_label("Cancel");
        self.status.set_label("Checking matching playlist entries…");
        self.refresh();
        let generation = self.generation.get();
        let service = self.service.clone();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(service.clone(), FileRequest::RelocatePreview {
                source:draft.source, destination:draft.destination, all_playlists:draft.all_playlists,
            }).await;
            let form = weak.upgrade().filter(|form| !form.closed.get());
            if let Some(form) = &form {
                form.phase.set(Phase::Editing);
            }
            let Some(form) = form.filter(|form| form.generation.get() == generation) else {
                if let Ok(FileReply::RelocatePreview {ticket,..}) = reply {
                    discard(service,ticket);
                }
                if let Some(form) = weak.upgrade().filter(|form| !form.closed.get()) {
                    form.status.set_label("Folder or scope changed. Preview again.");
                    form.refresh();
                }
                return;
            };
            match reply {
                Ok(FileReply::RelocatePreview { ticket, occurrences:0, playlists:0 }) => {
                    discard(service,ticket);
                    form.status.set_label("No matching playlist entries. No links were changed.");
                }
                Ok(FileReply::RelocatePreview { ticket, occurrences, playlists })
                    if playlists > 0 && occurrences >= playlists =>
                {
                    form.checked.set(Some(Preview { ticket,occurrences }));
                    form.status.set_label(&format!(
                        "Ready to update {occurrences} playlist {} in {playlists} {}. Review the paths above. The player checks them again when you apply.",
                        if occurrences==1 {"entry"} else {"entries"},
                        if playlists==1 {"playlist"} else {"playlists"},
                    ));
                }
                Ok(FileReply::RelocatePreview { ticket,.. }) => {
                    discard(service,ticket);
                    form.status.set_label("The player returned an invalid preview. No links were changed.");
                }
                Ok(_) => form.status.set_label("The player did not return a relocation preview."),
                Err(error) => form.status.set_label(&format!("Could not preview relocation: {error}")),
            }
            form.refresh();
        });
    }

    fn apply(self: &Rc<Self>) {
        if self.closed.get() || self.phase.get() != Phase::Editing {
            return;
        }
        let Some(Preview {
            ticket,
            occurrences: expected,
        }) = self.checked.take()
        else {
            return;
        };
        self.phase.set(Phase::Applying);
        self.status.set_label("Updating playlist links…");
        self.refresh();
        let service = self.service.clone();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(service.clone(), FileRequest::RelocateApply { ticket }).await;
            discard(service,ticket);
            let Some(form) = weak.upgrade().filter(|form| !form.closed.get()) else {
                return;
            };
            form.phase.set(Phase::Editing);
            match reply {
                Ok(FileReply::Relocated { occurrences }) if occurrences==expected => {
                    form.cancel.set_label("Close");
                    form.status.set_label(&format!(
                        "Updated {occurrences} playlist {}. Use Edit → Undo to restore the previous links.",
                        if occurrences==1 {"entry"} else {"entries"},
                    ));
                }
                Ok(FileReply::Relocated {occurrences}) => form.status.set_label(&format!(
                    "The player reported {occurrences} updates, not the {expected} previewed. Inspect the playlists before retrying.",
                )),
                Ok(_) => form.status.set_label("The player did not confirm the update. Inspect the playlists before retrying."),
                Err(error) => form.status.set_label(&format!("Could not apply relocation: {error}. Preview again.")),
            }
            form.refresh();
        });
    }
}

pub(crate) fn install(window: &gtk::ApplicationWindow, service: Arc<dyn FileControl>) {
    let owner = window.downgrade();
    let open = glib::WeakRef::<gtk::Window>::new();
    crate::chrome::action(window, "relocate-playlist", move || {
        if let Some(dialog) = open.upgrade().filter(WidgetExt::is_visible) {
            dialog.present();
        } else if let Some(owner) = owner.upgrade() {
            let (window, _) = dialog(&owner, service.clone());
            open.set(Some(&window));
            window.present();
        }
    });
}

fn field(grid: &gtk::Grid, row: i32, label: &str) -> (gtk::Entry, gtk::Button) {
    let entry = gtk::Entry::builder()
        .hexpand(true)
        .activates_default(true)
        .build();
    let label = gtk::Label::builder()
        .label(label)
        .use_underline(true)
        .xalign(0.0)
        .build();
    label.set_mnemonic_widget(Some(&entry));
    let browse = gtk::Button::with_label("Browse…");
    grid.attach(&label, 0, row, 1, 1);
    grid.attach(&entry, 1, row, 1, 1);
    grid.attach(&browse, 2, row, 1, 1);
    (entry, browse)
}

fn dialog(
    owner: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
) -> (gtk::Window, Rc<Form>) {
    let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
    body.set_margin_top(16);
    body.set_margin_bottom(16);
    body.set_margin_start(16);
    body.set_margin_end(16);
    let note = gtk::Label::builder()
        .label("Change where matching playlist entries point. This does not move, create or write any files. You can type a source folder that no longer exists; the replacement files must already exist. Only supported whole local tracks in ordinary playlists are eligible.")
        .wrap(true).xalign(0.0).build();
    body.append(&note);
    let grid = gtk::Grid::builder()
        .column_spacing(8)
        .row_spacing(8)
        .build();
    let (source, source_browse) = field(&grid, 0, "_Source folder");
    let (destination, destination_browse) = field(&grid, 1, "_Destination folder");
    source.set_widget_name("relocate-source");
    destination.set_widget_name("relocate-destination");
    source_browse.update_property(&[gtk::accessible::Property::Label("Browse for source folder")]);
    destination_browse.update_property(&[gtk::accessible::Property::Label(
        "Browse for destination folder",
    )]);
    let scope = gtk::DropDown::from_strings(&["Active playlist only", "All ordinary playlists"]);
    scope.set_widget_name("relocate-scope");
    scope.update_property(&[gtk::accessible::Property::Label("Playlist scope")]);
    let scope_label = gtk::Label::builder().label("Scope").xalign(0.0).build();
    grid.attach(&scope_label, 0, 2, 1, 1);
    grid.attach(&scope, 1, 2, 2, 1);
    body.append(&grid);
    let status = gtk::Label::builder()
        .wrap(true)
        .selectable(true)
        .xalign(0.0)
        .label("Enter both folder paths.")
        .build();
    status.set_widget_name("relocate-status");
    body.append(&status);
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    footer.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    let preview = gtk::Button::with_label("Preview");
    let commit = gtk::Button::with_label("Apply");
    preview.set_widget_name("relocate-preview");
    commit.set_widget_name("relocate-apply");
    commit.add_css_class("suggested-action");
    for button in [&cancel, &preview, &commit] {
        footer.append(button);
    }
    body.append(&footer);
    let window = gtk::Window::builder()
        .title("Relocate playlist entries")
        .transient_for(owner)
        .modal(true)
        .destroy_with_parent(true)
        .default_width(590)
        .child(&body)
        .build();
    window.set_default_widget(Some(&preview));
    let form = Rc::new(Form {
        window: window.downgrade(),
        service,
        source,
        destination,
        source_browse,
        destination_browse,
        scope,
        status,
        preview,
        commit,
        cancel,
        phase: Cell::default(),
        generation: Cell::new(0),
        checked: Cell::new(None),
        closed: Cell::new(false),
    });
    for entry in [&form.source, &form.destination] {
        let weak = Rc::downgrade(&form);
        entry.connect_changed(move |_| {
            if let Some(form) = weak.upgrade() {
                form.changed();
            }
        });
    }
    let weak = Rc::downgrade(&form);
    form.scope.connect_selected_notify(move |_| {
        if let Some(form) = weak.upgrade() {
            form.changed();
        }
    });
    for (kind, button) in [
        (Pick::Source, &form.source_browse),
        (Pick::Destination, &form.destination_browse),
    ] {
        let weak = Rc::downgrade(&form);
        button.connect_clicked(move |_| {
            if let Some(form) = weak.upgrade() {
                form.choose(kind);
            }
        });
    }
    let weak = Rc::downgrade(&form);
    form.preview.connect_clicked(move |_| {
        if let Some(form) = weak.upgrade() {
            form.preview();
        }
    });
    let weak = Rc::downgrade(&form);
    form.commit.connect_clicked(move |_| {
        if let Some(form) = weak.upgrade() {
            form.apply();
        }
    });
    let weak = window.downgrade();
    form.cancel.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    let keys = gtk::EventControllerKey::new();
    let weak = window.downgrade();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key != gtk::gdk::Key::Escape {
            return glib::Propagation::Proceed;
        }
        if let Some(window) = weak.upgrade() {
            window.close();
        }
        glib::Propagation::Stop
    });
    window.add_controller(keys);
    let closing = form.clone();
    window.connect_close_request(move |_| closing.close());
    form.refresh();
    (window, form)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{
            atomic::{AtomicBool, AtomicU64, Ordering},
            Mutex,
        },
        time::{Duration, Instant},
    };

    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        Preview {
            source: PathBuf,
            destination: PathBuf,
            all: bool,
        },
        Apply(u64),
        Discard(u64),
    }

    #[derive(Default)]
    struct Probe {
        calls: Mutex<Vec<Call>>,
        next: AtomicU64,
        reject_next_apply: AtomicBool,
        waiting: AtomicBool,
        release: AtomicBool,
    }

    impl Probe {
        fn saw(&self, wanted: Call) -> bool {
            self.calls.lock().unwrap().contains(&wanted)
        }
    }

    impl FileControl for Probe {
        fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
            Ok(match request {
                FileRequest::RelocatePreview {
                    source,
                    destination,
                    all_playlists,
                } => {
                    let ticket = 1 + self.next.fetch_add(1, Ordering::Relaxed);
                    let no_matches = source.as_path() == std::path::Path::new("/nothing");
                    let wait = source.as_path() == std::path::Path::new("/late");
                    self.calls.lock().unwrap().push(Call::Preview {
                        source,
                        destination,
                        all: all_playlists,
                    });
                    if wait {
                        self.waiting.store(true, Ordering::Release);
                        let end = Instant::now() + Duration::from_secs(5);
                        while !self.release.load(Ordering::Acquire) {
                            if Instant::now() >= end {
                                return Err("fixture timed out".into());
                            }
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                    let (occurrences, playlists) = if no_matches {
                        (0, 0)
                    } else if all_playlists {
                        (3, 2)
                    } else {
                        (2, 1)
                    };
                    FileReply::RelocatePreview {
                        ticket,
                        occurrences,
                        playlists,
                    }
                }
                FileRequest::RelocateApply { ticket } => {
                    self.calls.lock().unwrap().push(Call::Apply(ticket));
                    if self.reject_next_apply.swap(false, Ordering::Relaxed) {
                        return Err("Playback or the destination changed".into());
                    }
                    FileReply::Relocated { occurrences: 2 }
                }
                FileRequest::RelocateDiscard { ticket } => {
                    self.calls.lock().unwrap().push(Call::Discard(ticket));
                    FileReply::Done
                }
                _ => return Err("unexpected request".into()),
            })
        }
    }

    fn settle(mut condition: impl FnMut() -> bool) {
        let context = glib::MainContext::default();
        let end = Instant::now() + Duration::from_secs(7);
        while !condition() {
            for _ in 0..32 {
                if !context.pending() {
                    break;
                }
                context.iteration(false);
            }
            assert!(Instant::now() < end, "relocation dialog stalled");
            std::thread::sleep(Duration::from_millis(4));
        }
    }

    #[test]
    fn relocation_inputs_require_different_absolute_local_paths_without_trimming() {
        assert_eq!(
            Draft::read("/old music /collection", "/new music ", 1),
            Ok(Draft {
                source: PathBuf::from("/old music /collection"),
                destination: PathBuf::from("/new music "),
                all_playlists: true,
            })
        );
        for (from, to, scope) in [
            ("", "/new", 0),
            ("/old", "", 0),
            ("music", "/new", 0),
            ("file:///old", "/new", 0),
            ("/old", "https://example.test/music", 0),
            ("/old/a/../b", "/new", 0),
            ("/old", "/old//", 0),
            ("/old", "/new", 2),
        ] {
            assert!(
                Draft::read(from, to, scope).is_err(),
                "{from:?} {to:?} {scope}"
            );
        }
    }

    #[test]
    fn relocation_dialog_requires_fresh_preview_and_discards_late_or_closed_tickets() {
        if std::env::var("DDB_TEST_RELOCATE_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let owner = gtk::ApplicationWindow::builder().build();
        owner.present();
        let service = Arc::new(Probe::default());
        let (window, form) = dialog(&owner, service.clone());
        window.present();
        assert!(!form.preview.is_sensitive() && !form.commit.is_sensitive());
        form.source.set_text("/moved");
        form.destination.set_text("/present");
        form.scope.set_selected(1);
        assert!(form.preview.is_sensitive() && !form.commit.is_sensitive());
        form.preview.emit_clicked();
        settle(|| form.commit.is_sensitive());
        assert!(form
            .status
            .text()
            .contains("3 playlist entries in 2 playlists"));
        assert!(service.saw(Call::Preview {
            source: "/moved".into(),
            destination: "/present".into(),
            all: true,
        }));
        form.scope.set_selected(0);
        assert!(!form.commit.is_sensitive());
        settle(|| service.saw(Call::Discard(1)));

        form.source.set_text("/nothing");
        form.preview.emit_clicked();
        settle(|| form.status.text().contains("No matching"));
        assert!(!form.commit.is_sensitive());
        settle(|| service.saw(Call::Discard(2)));

        form.source.set_text("/moved");
        form.preview.emit_clicked();
        settle(|| form.commit.is_sensitive());
        service.reject_next_apply.store(true, Ordering::Relaxed);
        form.commit.emit_clicked();
        assert_eq!(form.close(), glib::Propagation::Stop);
        assert!(!form.commit.is_sensitive() && !form.cancel.is_sensitive());
        settle(|| form.status.text().contains("destination changed"));
        assert!(service.saw(Call::Apply(3)));
        assert!(!form.commit.is_sensitive());

        form.preview.emit_clicked();
        settle(|| form.commit.is_sensitive());
        form.commit.emit_clicked();
        settle(|| form.status.text().contains("Updated 2 playlist entries"));
        assert!(form.status.text().contains("Edit → Undo"));
        assert!(service.saw(Call::Apply(4)));
        assert!(!form.commit.is_sensitive());

        form.source.set_text("/late");
        form.preview.emit_clicked();
        settle(|| service.waiting.load(Ordering::Acquire));
        form.destination.set_text("/changed-after-preview");
        form.cancel.emit_clicked();
        assert!(form.closed.get());
        service.release.store(true, Ordering::Release);
        settle(|| service.saw(Call::Discard(5)));
        assert!(!service.saw(Call::Apply(5)));
        owner.close();
    }
}
