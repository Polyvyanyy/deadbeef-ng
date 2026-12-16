//! Draft editor for local shortcuts. Only Apply changes the file or active dispatcher.
use crate::{
    files::{ask, FileControl, FileReply, FileRequest},
    hotkeys::{self, HotkeyAction, HotkeyBinding, HotkeyContext, KeyCombination, Runtime},
    preferences::{heading, note, page, scroll_page},
};
use gtk::{gdk, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

pub(crate) struct Editor {
    owner: glib::WeakRef<gtk::Window>,
    files: Arc<dyn FileControl>,
    runtime: Runtime,
    list: gtk::ListBox,
    columns: [gtk::SizeGroup; 3],
    add: gtk::Button,
    edit: gtk::Button,
    remove: gtk::Button,
    apply: gtk::Button,
    revert: gtk::Button,
    defaults: gtk::Button,
    retry: gtk::Button,
    status: gtk::Label,
    saved: RefCell<Option<Vec<HotkeyBinding>>>,
    draft: RefCell<Vec<HotkeyBinding>>,
    busy: Cell<bool>,
    requires_apply: Cell<bool>,
}

impl Editor {
    fn selected(&self) -> Option<usize> {
        let index = self.list.selected_row().map(|row| row.index())?;
        usize::try_from(index)
            .ok()
            .filter(|&index| index < self.draft.borrow().len())
    }

    fn refresh(&self) {
        let saved = self.saved.borrow();
        let draft = self.draft.borrow();
        let ready = !self.busy.get() && saved.is_some();
        let changed = saved.as_ref().is_some_and(|saved| *saved != *draft);
        self.add
            .set_sensitive(ready && draft.len() < hotkeys::MAX_BINDINGS);
        self.edit.set_sensitive(ready && self.selected().is_some());
        self.remove
            .set_sensitive(ready && self.selected().is_some());
        self.apply
            .set_sensitive(ready && (changed || self.requires_apply.get()));
        self.revert.set_sensitive(ready && changed);
        self.defaults
            .set_sensitive(ready && *draft != hotkeys::defaults());
        self.list.set_sensitive(ready);
    }

    fn table(&self, selection: Option<usize>) {
        while let Some(child) = self.list.first_child() {
            self.list.remove(&child);
        }
        for binding in &*self.draft.borrow() {
            self.list.append(&cells(
                &self.columns,
                [
                    &binding.combination.to_string(),
                    binding.action.label(),
                    binding.context.label(),
                ],
                false,
            ));
        }
        if let Some(selection) = selection {
            self.list
                .select_row(self.list.row_at_index(selection as i32).as_ref());
        }
        self.refresh();
    }

    fn load(self: &Rc<Self>) {
        if self.saved.borrow().is_some() || self.busy.replace(true) {
            return;
        }
        self.retry.set_visible(false);
        self.status.set_label("Reading saved local shortcuts…");
        self.refresh();
        let weak = Rc::downgrade(self);
        let service = self.files.clone();
        glib::MainContext::default().spawn_local(async move {
            let response = ask(service, FileRequest::HotkeysLoad).await;
            let Some(editor) = weak.upgrade() else {
                return;
            };
            editor.busy.set(false);
            match response {
                Ok(FileReply::Hotkeys(snapshot))
                    if hotkeys::validate(&snapshot.bindings).is_ok() =>
                {
                    let matches_runtime = editor.runtime.matches(&snapshot.bindings);
                    editor
                        .requires_apply
                        .set(snapshot.warning.is_some() || !matches_runtime);
                    editor.saved.replace(Some(snapshot.bindings.clone()));
                    editor.draft.replace(snapshot.bindings);
                    editor
                        .status
                        .set_label(snapshot.warning.as_deref().unwrap_or(if matches_runtime {
                            "No pending shortcut changes."
                        } else {
                            "Saved shortcuts differ from this window. Use Apply to activate them."
                        }));
                    editor.table(Some(0));
                }
                Ok(_) => editor.load_error("The player did not return local shortcuts."),
                Err(reason) => editor.load_error(&reason),
            }
        });
    }

    fn load_error(&self, reason: &str) {
        self.status.set_label(reason);
        self.retry.set_visible(true);
        self.refresh();
    }

    fn apply(self: &Rc<Self>) {
        if !self.apply.is_sensitive() || self.busy.replace(true) {
            return;
        }
        let draft = self.draft.borrow().clone();
        self.status.set_label("Saving local shortcuts…");
        self.refresh();
        let editor = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(
                editor.files.clone(),
                FileRequest::HotkeysApply(draft.clone()),
            )
            .await;
            editor.busy.set(false);
            match reply {
                Ok(FileReply::Done) => {
                    editor.runtime.replace(draft.clone());
                    editor.saved.replace(Some(draft));
                    editor
                        .status
                        .set_label("Saved and applied in this player window.");
                }
                Ok(_) => editor
                    .status
                    .set_label("The player did not confirm the shortcut save."),
                Err(reason) => editor.status.set_label(&reason),
            }
            editor.refresh();
        });
    }

    fn remove(&self) {
        let Some(index) = self.selected().filter(|_| self.remove.is_sensitive()) else {
            return;
        };
        self.draft.borrow_mut().remove(index);
        let len = self.draft.borrow().len();
        self.table(len.checked_sub(1).map(|end| index.min(end)));
        self.status
            .set_label("Shortcut removed from the draft. Use Apply to save.");
    }

    fn restore(&self, defaults: bool) {
        let Some(saved) = self.saved.borrow().clone().filter(|_| !self.busy.get()) else {
            return;
        };
        if defaults {
            self.draft.replace(hotkeys::defaults());
            self.status
                .set_label("Defaults loaded into the draft. Use Apply to save.");
        } else {
            self.draft.replace(saved);
            self.status
                .set_label("Draft reverted. The active shortcuts are unchanged.");
        }
        self.table(Some(0));
    }

    fn edit(self: &Rc<Self>, index: Option<usize>) {
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        if self.busy.get() || self.saved.borrow().is_none() {
            return;
        }
        let existing = index.and_then(|index| self.draft.borrow().get(index).copied());
        let weak = Rc::downgrade(self);
        binding_dialog(&owner, existing, move |binding| {
            let editor = weak.upgrade().ok_or("Preferences have closed.")?;
            let mut draft = editor.draft.borrow().clone();
            let selected = if let Some(index) = index {
                let entry = draft.get_mut(index).ok_or("The shortcut draft changed.")?;
                *entry = binding;
                index
            } else {
                draft.push(binding);
                draft.len() - 1
            };
            hotkeys::validate(&draft)?;
            editor.draft.replace(draft);
            editor.table(Some(selected));
            editor
                .status
                .set_label("Draft changed. Use Apply to save and activate it.");
            Ok(())
        });
    }
}

fn cells(columns: &[gtk::SizeGroup; 3], values: [&str; 3], header: bool) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.set_margin_top(3);
    row.set_margin_bottom(3);
    row.set_margin_start(6);
    row.set_margin_end(6);
    for (index, (column, value)) in columns.iter().zip(values).enumerate() {
        let label = gtk::Label::builder()
            .label(value)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .width_chars(14)
            .hexpand(index == 1)
            .build();
        if header {
            label.add_css_class("heading");
        }
        column.add_widget(&label);
        row.append(&label);
    }
    row
}

fn binding_dialog(
    owner: &gtk::Window,
    existing: Option<HotkeyBinding>,
    accept: impl Fn(HotkeyBinding) -> Result<(), String> + 'static,
) {
    let body = page();
    let action = gtk::DropDown::from_strings(&HotkeyAction::ALL.map(HotkeyAction::label));
    action.set_enable_search(true);
    let context = gtk::DropDown::from_strings(&HotkeyContext::ALL.map(HotkeyContext::label));
    if let Some(binding) = existing {
        action.set_selected(
            HotkeyAction::ALL
                .iter()
                .position(|item| *item == binding.action)
                .unwrap_or(0) as u32,
        );
        context.set_selected(
            HotkeyContext::ALL
                .iter()
                .position(|item| *item == binding.context)
                .unwrap_or(0) as u32,
        );
    }
    for (label, dropdown) in [("Action", &action), ("Context", &context)] {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let name = gtk::Label::new(Some(label));
        name.set_mnemonic_widget(Some(dropdown));
        row.append(&name);
        row.append(dropdown);
        body.append(&row);
    }
    body.append(&note("Key combination"));
    let field = gtk::Entry::builder().editable(false).hexpand(true).build();
    field.update_property(&[gtk::accessible::Property::Label("Captured key combination")]);
    let combo = Rc::new(Cell::new(existing.map(|binding| binding.combination)));
    field.set_text(&combo.get().map_or_else(String::new, |key| key.to_string()));
    let record = gtk::Button::with_label("Record Key…");
    let recording = Rc::new(Cell::new(false));
    let line = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    line.append(&field);
    line.append(&record);
    body.append(&line);
    let status = note(
        "Use Ctrl or Alt with a letter, digit, arrow, Space or Enter, or choose a function key. Shortcuts work only in the player; the context can further restrict when they run.",
    );
    body.append(&status);

    let cancel = gtk::Button::with_label("Cancel");
    let use_binding = gtk::Button::with_label("Use Shortcut");
    use_binding.add_css_class("suggested-action");
    use_binding.set_sensitive(combo.get().is_some());
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    footer.set_halign(gtk::Align::End);
    footer.append(&cancel);
    footer.append(&use_binding);
    body.append(&footer);
    let window = gtk::Window::builder()
        .title(if existing.is_some() {
            "Edit Local Shortcut"
        } else {
            "Add Local Shortcut"
        })
        .transient_for(owner)
        .modal(true)
        .destroy_with_parent(true)
        .default_width(510)
        .child(&body)
        .build();

    let input = field.clone();
    let state = recording.clone();
    let message = status.clone();
    let use_button = use_binding.clone();
    record.connect_clicked(move |_| {
        state.set(true);
        use_button.set_sensitive(false);
        message.set_label("Press the keys now. Escape cancels recording.");
        input.grab_focus();
    });
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let input = field.downgrade();
    let state = recording.clone();
    let captured = combo.clone();
    let message = status.clone();
    let use_button = use_binding.clone();
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        if !state.get() {
            return glib::Propagation::Proceed;
        }
        if key == gdk::Key::Escape {
            state.set(false);
            use_button.set_sensitive(captured.get().is_some());
            message.set_label("Recording cancelled.");
            return glib::Propagation::Stop;
        }
        if matches!(
            key,
            gdk::Key::Shift_L
                | gdk::Key::Shift_R
                | gdk::Key::Control_L
                | gdk::Key::Control_R
                | gdk::Key::Alt_L
                | gdk::Key::Alt_R
        ) {
            return glib::Propagation::Stop;
        }
        let result = KeyCombination::from_event(key, modifiers)
            .ok_or_else(|| "Unsupported key combination.".to_owned())
            .and_then(|key| key.validate().map(|()| key));
        match result {
            Ok(key) => {
                captured.set(Some(key));
                state.set(false);
                if let Some(input) = input.upgrade() {
                    input.set_text(&key.to_string());
                }
                use_button.set_sensitive(true);
                message.set_label("Captured. Choose Use Shortcut to update the draft.");
            }
            Err(reason) => message.set_label(&reason),
        }
        glib::Propagation::Stop
    });
    field.add_controller(keys);

    let weak = window.downgrade();
    use_binding.connect_clicked(move |_| {
        let Some(combination) = combo.get() else {
            return;
        };
        let (Some(&action), Some(&context)) = (
            HotkeyAction::ALL.get(action.selected() as usize),
            HotkeyContext::ALL.get(context.selected() as usize),
        ) else {
            return;
        };
        let binding = HotkeyBinding {
            combination,
            action,
            context,
        };
        if let Err(reason) = accept(binding) {
            status.set_label(&reason);
        } else if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    let weak = window.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    let escape = gtk::EventControllerKey::new();
    let weak = window.downgrade();
    escape.connect_key_pressed(move |_, key, _, _| {
        if key == gdk::Key::Escape {
            if let Some(window) = weak.upgrade() {
                window.close();
            }
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    window.add_controller(escape);
    window.present();
}

pub(crate) struct HotkeyPage {
    pub widget: gtk::ScrolledWindow,
    pub footer: gtk::Box,
}

pub(crate) fn append_page(
    owner: &gtk::Window,
    notebook: &gtk::Notebook,
    files: Arc<dyn FileControl>,
    runtime: Runtime,
) -> HotkeyPage {
    let body = page();
    body.append(&heading("Local keyboard shortcuts"));
    body.append(&note("These shortcuts work only in this player's window. Text fields keep their usual keys. No global shortcuts are registered here."));
    let columns = std::array::from_fn(|_| gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal));
    body.append(&cells(
        &columns,
        ["Key combination", "Action", "Context"],
        true,
    ));
    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::Single);
    list.add_css_class("boxed-list");
    list.update_property(&[gtk::accessible::Property::Label(
        "Local shortcut assignments",
    )]);
    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .min_content_height(92)
        .child(&list)
        .build();
    body.append(&scroll);

    let add = gtk::Button::with_label("Add…");
    let edit = gtk::Button::with_label("Edit…");
    let remove = gtk::Button::with_label("Remove");
    let retry = gtk::Button::with_label("Retry");
    retry.set_visible(false);
    let controls = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    for button in [&add, &edit, &remove, &retry] {
        controls.append(button);
    }
    body.append(&controls);
    let apply = gtk::Button::with_label("Apply");
    apply.add_css_class("suggested-action");
    let revert = gtk::Button::with_label("Revert");
    let defaults = gtk::Button::with_label("Defaults");
    let changes = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    changes.set_hexpand(true);
    let status = note("");
    status.set_hexpand(true);
    changes.append(&status);
    for button in [&defaults, &revert, &apply] {
        changes.append(button);
    }
    let page = scroll_page(&body);
    notebook.append_page(&page, Some(&gtk::Label::new(Some("Hotkeys"))));
    let editor = Rc::new(Editor {
        owner: owner.downgrade(),
        files,
        runtime,
        list,
        columns,
        add,
        edit,
        remove,
        apply,
        revert,
        defaults,
        retry,
        status,
        saved: RefCell::default(),
        draft: RefCell::default(),
        busy: Cell::new(false),
        requires_apply: Cell::new(false),
    });
    editor.refresh();

    let weak = Rc::downgrade(&editor);
    editor.list.connect_row_selected(move |_, _| {
        if let Some(editor) = weak.upgrade() {
            editor.refresh();
        }
    });
    let weak = Rc::downgrade(&editor);
    editor.list.connect_row_activated(move |_, row| {
        if let (Some(editor), Ok(index)) = (weak.upgrade(), usize::try_from(row.index())) {
            editor.edit(Some(index));
        }
    });
    type EditorClick = fn(&Rc<Editor>);
    let bindings: [(&gtk::Button, EditorClick); 7] = [
        (&editor.add, |editor| editor.edit(None)),
        (&editor.edit, |editor| {
            if let Some(index) = editor.selected() {
                editor.edit(Some(index));
            }
        }),
        (&editor.remove, |editor| editor.remove()),
        (&editor.defaults, |editor| editor.restore(true)),
        (&editor.revert, |editor| editor.restore(false)),
        (&editor.apply, Editor::apply),
        (&editor.retry, Editor::load),
    ];
    for (button, action) in bindings {
        let weak = Rc::downgrade(&editor);
        button.connect_clicked(move |_| {
            if let Some(editor) = weak.upgrade() {
                action(&editor);
            }
        });
    }
    let this_page = page.downgrade();
    notebook.connect_switch_page(move |_, visible, _| {
        if this_page
            .upgrade()
            .as_ref()
            .map(gtk::ScrolledWindow::upcast_ref)
            == Some(visible)
        {
            editor.load();
        }
    });
    HotkeyPage {
        widget: page,
        footer: changes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotkeys::{HotkeyKey, HotkeysSnapshot};
    use std::{
        sync::{
            atomic::{AtomicUsize, Ordering},
            Mutex,
        },
        time::{Duration, Instant},
    };

    struct Service {
        saved: Mutex<Vec<HotkeyBinding>>,
        tries: AtomicUsize,
    }

    impl FileControl for Service {
        fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
            match request {
                FileRequest::HotkeysLoad => Ok(FileReply::Hotkeys(HotkeysSnapshot {
                    bindings: self.saved.lock().unwrap().clone(),
                    warning: None,
                })),
                FileRequest::HotkeysApply(rows) => {
                    hotkeys::validate(&rows)?;
                    if self.tries.fetch_add(1, Ordering::Relaxed) == 0 {
                        return Err("synthetic settings write failed".into());
                    }
                    *self.saved.lock().unwrap() = rows;
                    Ok(FileReply::Done)
                }
                _ => Err("unexpected request".into()),
            }
        }
    }

    fn widgets<T: IsA<gtk::Widget> + glib::object::Cast>(root: &gtk::Widget) -> Vec<T> {
        let mut list = root
            .clone()
            .downcast::<T>()
            .ok()
            .into_iter()
            .collect::<Vec<_>>();
        let mut child = root.first_child();
        while let Some(widget) = child.take() {
            child = widget.next_sibling();
            list.extend(widgets::<T>(&widget));
        }
        list
    }

    fn drive(mut ready: impl FnMut() -> bool) {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(6);
        while !ready() {
            while context.pending() {
                context.iteration(false);
            }
            assert!(Instant::now() < deadline, "hotkey editor did not update");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn actual_hotkey_editor_keeps_draft_and_failed_apply_out_of_active_shortcuts() {
        if std::env::var("DDB_TEST_HOTKEYS_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let mut custom = hotkeys::defaults();
        custom[0].combination = KeyCombination {
            key: HotkeyKey::Function(9),
            ctrl: false,
            alt: false,
            shift: false,
        };
        let runtime = Runtime::new(custom.clone());
        let service = Arc::new(Service {
            saved: Mutex::new(custom.clone()),
            tries: AtomicUsize::new(0),
        });
        let tabs = gtk::Notebook::new();
        tabs.append_page(
            &gtk::Label::new(Some("General")),
            Some(&gtk::Label::new(Some("General"))),
        );
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        body.append(&tabs);
        let owner = gtk::Window::builder()
            .child(&body)
            .default_width(620)
            .default_height(400)
            .build();
        let hotkeys = super::append_page(&owner, &tabs, service.clone(), runtime.clone());
        body.append(&hotkeys.footer);
        owner.present();
        tabs.set_current_page(Some(1));
        let root: &gtk::Widget = body.upcast_ref();
        let list = widgets::<gtk::ListBox>(root).pop().unwrap();
        let button = |label: &str| {
            widgets::<gtk::Button>(root)
                .into_iter()
                .find(|button| button.label().as_deref() == Some(label))
                .unwrap()
        };
        let status = |snippet: &str| {
            widgets::<gtk::Label>(root)
                .iter()
                .any(|label| label.text().contains(snippet))
        };
        let rows = || -> Vec<[String; 3]> {
            (0..)
                .map_while(|index| list.row_at_index(index))
                .map(|row| {
                    let cells = row.child().unwrap().downcast::<gtk::Box>().unwrap();
                    let mut next = cells.first_child();
                    let values = std::array::from_fn(|_| {
                        let cell = next.take().unwrap().downcast::<gtk::Label>().unwrap();
                        next = cell.next_sibling();
                        cell.text().to_string()
                    });
                    assert!(next.is_none());
                    values
                })
                .collect()
        };
        let expected = |bindings: &[HotkeyBinding]| -> Vec<[String; 3]> {
            bindings
                .iter()
                .map(|binding| {
                    [
                        binding.combination.to_string(),
                        binding.action.label().to_owned(),
                        binding.context.label().to_owned(),
                    ]
                })
                .collect()
        };
        let original = expected(&custom);
        drive(|| rows().len() == custom.len() && button("Apply").height() > 0);
        assert_eq!(rows(), original);
        for control in widgets::<gtk::Button>(hotkeys.footer.upcast_ref()) {
            let bounds = control.compute_bounds(&owner).unwrap();
            assert!(bounds.x() + bounds.width() <= owner.width() as f32);
            assert!(bounds.y() + bounds.height() <= owner.height() as f32);
        }
        assert!(!button("Apply").is_sensitive());
        assert!(runtime.matches(&custom));

        let removed = original.iter().position(|row| row[0] == "F9").unwrap();
        list.select_row(list.row_at_index(removed as i32).as_ref());
        button("Remove").emit_clicked();
        let actual = rows();
        assert_eq!(actual.len(), original.len() - 1);
        assert!(actual.iter().all(|row| row[0] != "F9"));
        let mut remaining = original.clone();
        remaining.remove(removed);
        assert_eq!(actual, remaining);
        assert!(button("Apply").is_sensitive());
        assert!(runtime.matches(&custom));
        assert_eq!(*service.saved.lock().unwrap(), custom);
        assert_eq!(service.tries.load(Ordering::Relaxed), 0);

        button("Revert").emit_clicked();
        assert_eq!(rows(), original);
        assert!(!button("Apply").is_sensitive());
        assert!(runtime.matches(&custom));
        assert_eq!(service.tries.load(Ordering::Relaxed), 0);

        button("Defaults").emit_clicked();
        assert_eq!(rows(), expected(&hotkeys::defaults()));
        assert!(runtime.matches(&custom));
        button("Apply").emit_clicked();
        drive(|| status("synthetic settings write failed"));
        assert!(runtime.matches(&custom));
        assert_eq!(*service.saved.lock().unwrap(), custom);

        button("Apply").emit_clicked();
        drive(|| status("Saved and applied"));
        assert!(runtime.matches(&hotkeys::defaults()));
        assert_eq!(*service.saved.lock().unwrap(), hotkeys::defaults());
        assert!(!button("Revert").is_sensitive());
        owner.close();
    }
}
