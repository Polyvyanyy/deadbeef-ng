use crate::files::{
    ask, BatchThreeReply, BatchThreeRequest, FileControl, FileReply, FileRequest,
    LegacyConfigSource, MigrationInputs, MigrationPreview, ReleaseReply, ReleaseRequest,
};
use crate::window_title::{Runtime, WindowTitleMode};
use ddb_core::migration::{MigrationExtra, PreferenceField};
use gtk::{gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

#[derive(Clone, Copy)]
enum Pick {
    Profile,
    Config,
    Playlists,
    Equalizer,
}

struct Wizard {
    window: glib::WeakRef<gtk::Window>,
    front: Arc<dyn FileControl>,
    titles: Runtime,
    input: RefCell<MigrationInputs>,
    ticket: Cell<Option<u64>>,
    busy: Cell<bool>,
    sources: gtk::Label,
    report: gtk::Label,
    details: gtk::Box,
    close: gtk::Button,
    preview: gtk::Button,
    import: gtk::Button,
    settings: gtk::Button,
    apply_titles: gtk::Button,
    title_report: gtk::Label,
    editors: Vec<gtk::Button>,
    playlists: RefCell<Vec<(usize, gtk::CheckButton)>>,
    preferences: RefCell<Vec<(PreferenceField, gtk::CheckButton)>>,
    reviewed_titles: RefCell<Vec<(WindowTitleMode, gtk::CheckButton)>>,
    titles_applied: Cell<bool>,
    extra_buttons: RefCell<Vec<(MigrationExtra, gtk::Button)>>,
    extras_applied: RefCell<Vec<MigrationExtra>>,
}

fn note(label: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(label)
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .build()
}

fn preference(field: PreferenceField) -> &'static str {
    use PreferenceField::*;
    match field {
        ResumePreviousSession => "Resume previous session",
        ResumeAlwaysPaused => "Keep resumed playback paused",
        StopAfterTrackOnce => "Reset Stop After Track after it is used",
        StopAfterQueueOnce => "Reset Stop After Queue after it is used",
        StopAfterAlbumOnce => "Reset Stop After Album after it is used",
        DesktopNotifications => "Desktop notifications",
    }
}

fn extra_name(extra: MigrationExtra) -> &'static str {
    match extra {
        MigrationExtra::PlaylistColumns => "playlist columns",
        MigrationExtra::PlaylistGrouping => "playlist grouping",
        MigrationExtra::EqualizerPreset => "SuperEQ preset",
        MigrationExtra::PlaybackModes => "shuffle and repeat modes",
    }
}

fn basename(path: &std::path::Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .chars()
        .take(100)
        .collect()
}

impl Wizard {
    fn buttons(&self) {
        let busy = self.busy.get();
        for button in &self.editors {
            button.set_sensitive(!busy);
        }
        self.close.set_sensitive(!busy);
        for (_, checked) in self.playlists.borrow().iter() {
            checked.set_sensitive(!busy);
        }
        for (_, checked) in self.preferences.borrow().iter() {
            checked.set_sensitive(!busy);
        }
        let can_choose_titles = !busy && !self.titles_applied.get();
        let titles = self.reviewed_titles.borrow();
        for (_, checked) in titles.iter() {
            checked.set_sensitive(can_choose_titles);
        }
        self.apply_titles.set_sensitive(
            can_choose_titles
                && self.ticket.get().is_some()
                && titles.iter().any(|(_, checked)| checked.is_active()),
        );
        let inputs = self.input.borrow();
        self.preview.set_sensitive(
            !busy
                && (inputs.config.is_some()
                    || !inputs.playlists.is_empty()
                    || inputs.equalizer_preset.is_some()),
        );
        let previewed = !busy && self.ticket.get().is_some();
        for (extra, button) in self.extra_buttons.borrow().iter() {
            button.set_sensitive(previewed && !self.extras_applied.borrow().contains(extra));
        }
        self.import.set_sensitive(
            previewed
                && self
                    .playlists
                    .borrow()
                    .iter()
                    .any(|(_, selected)| selected.is_active()),
        );
        self.settings.set_sensitive(
            previewed
                && self
                    .preferences
                    .borrow()
                    .iter()
                    .any(|(_, selected)| selected.is_active()),
        );
    }

    fn report_titles(&self, message: &str) {
        self.title_report.set_label(message);
        self.title_report.set_visible(!message.is_empty());
    }

    fn clear_review(&self) {
        self.ticket.set(None);
        self.playlists.borrow_mut().clear();
        self.preferences.borrow_mut().clear();
        self.reviewed_titles.borrow_mut().clear();
        self.extra_buttons.borrow_mut().clear();
        self.extras_applied.borrow_mut().clear();
        self.titles_applied.set(false);
        self.report_titles("");
        while let Some(child) = self.details.first_child() {
            self.details.remove(&child);
        }
    }

    fn changed(&self) {
        self.clear_review();
        let input = self.input.borrow();
        let config = match &input.config {
            Some(LegacyConfigSource::Profile(path)) => format!("{} / config", basename(path)),
            Some(LegacyConfigSource::File(path)) => basename(path),
            None => "none".into(),
        };
        let eq = input
            .equalizer_preset
            .as_deref()
            .map(basename)
            .unwrap_or_else(|| "none".into());
        self.sources.set_label(&format!(
            "Config: {config} · Playlists: {} · EQ preset: {eq}",
            input.playlists.len(),
        ));
        if input.config.is_some() || !input.playlists.is_empty() || input.equalizer_preset.is_some()
        {
            self.report
                .set_label("Preview the selected files. Nothing has been imported.");
        } else {
            self.report
                .set_label("Choose the legacy files you want to review.");
        }
        drop(input);
        self.buttons();
    }

    fn pick(self: &Rc<Self>, kind: Pick) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let this = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let title = match kind {
                Pick::Profile => "Choose the legacy DeaDBeeF profile folder",
                Pick::Config => "Choose a legacy DeaDBeeF config file",
                Pick::Playlists => "Choose legacy DBPL files",
                Pick::Equalizer => "Choose a DDBEQ preset for review",
            };
            let chooser = gtk::FileDialog::builder().title(title).modal(true).build();
            let paths = if matches!(kind, Pick::Playlists) {
                let files = match chooser.open_multiple_future(Some(&window)).await {
                    Ok(files) => files,
                    Err(_) => return,
                };
                if files.n_items() > 64 {
                    this.report
                        .set_label("Choose at most 64 local .dbpl files.");
                    return;
                }
                (0..files.n_items())
                    .map(|index| files.item(index)?.downcast::<gio::File>().ok()?.path())
                    .collect::<Option<Vec<_>>>()
            } else {
                let chosen = if matches!(kind, Pick::Profile) {
                    chooser.select_folder_future(Some(&window)).await
                } else {
                    chooser.open_future(Some(&window)).await
                };
                let Ok(file) = chosen else {
                    return;
                };
                file.path().map(|path| vec![path])
            };
            let Some(paths) = paths else {
                this.report
                    .set_label("Choose local files, not a remote location.");
                return;
            };
            let mut state = this.input.borrow_mut();
            match (kind, paths) {
                (Pick::Playlists, paths) => {
                    let mut existing = state.playlists.clone();
                    for path in paths {
                        if !existing.contains(&path) {
                            existing.push(path);
                        }
                    }
                    if existing.len() > 64 {
                        this.report
                            .set_label("Choose at most 64 local .dbpl files.");
                        return;
                    }
                    state.playlists = existing;
                }
                (kind, paths) => {
                    let Some(path) = paths.into_iter().next() else {
                        return;
                    };
                    match kind {
                        Pick::Config => state.config = Some(LegacyConfigSource::File(path)),
                        Pick::Profile => state.config = Some(LegacyConfigSource::Profile(path)),
                        Pick::Equalizer => state.equalizer_preset = Some(path),
                        Pick::Playlists => {}
                    }
                }
            }
            drop(state);
            this.changed();
        });
    }

    fn render(self: &Rc<Self>, preview: MigrationPreview) {
        self.ticket.set(Some(preview.ticket));
        self.report
            .set_label("Review and select exactly what to import. All items start unchecked.");
        if !preview.window_titles.is_empty() {
            let bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            let title = note("Window title formats");
            title.set_hexpand(true);
            title.add_css_class("heading");
            bar.append(&title);
            if preview.window_titles.iter().any(|row| row.example.is_ok()) {
                bar.append(&self.apply_titles);
            }
            self.details.append(&bar);
            self.details.append(&self.title_report);
            for row in preview.window_titles {
                let detail = gtk::Box::new(gtk::Orientation::Vertical, 2);
                if !row.expression.is_empty() {
                    detail.append(&note(&format!("Expression: {}", row.expression)));
                }
                match row.example {
                    Ok(example) => {
                        let button = gtk::CheckButton::with_label(row.mode.label());
                        let weak = Rc::downgrade(self);
                        button.connect_toggled(move |_| {
                            if let Some(this) = weak.upgrade() {
                                this.buttons();
                            }
                        });
                        self.details.append(&button);
                        detail.set_margin_start(22);
                        detail.append(&note(&format!("Example with sample data: {example}")));
                        self.reviewed_titles.borrow_mut().push((row.mode, button));
                    }
                    Err(reason) => {
                        self.details.append(&note(row.mode.label()));
                        detail.set_margin_start(22);
                        detail.append(&note(&format!("Not transferable: {reason}")));
                    }
                }
                self.details.append(&detail);
            }
            self.details
                .append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        }
        self.details
            .append(&note("Playlists (new tabs; originals are never edited)"));
        if preview.playlists.is_empty() {
            self.details
                .append(&note("No valid playlists in this preview."));
        }
        for row in preview.playlists {
            let button = gtk::CheckButton::new();
            button.set_child(Some(&note(&format!(
                "{} ({}, {} tracks)",
                row.name, row.file_name, row.tracks,
            ))));
            let weak = Rc::downgrade(self);
            button.connect_toggled(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.buttons();
                }
            });
            self.details.append(&button);
            self.playlists.borrow_mut().push((row.source_index, button));
        }
        self.details
            .append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        self.details.append(&note(
            "Preferences (only checked items are saved, effective after restart)",
        ));
        if preview.preferences.is_empty() {
            self.details
                .append(&note("No supported preference values in this preview."));
        }
        for (field, value) in preview.preferences {
            let button = gtk::CheckButton::with_label(&format!(
                "{}: {}",
                preference(field),
                if value { "On" } else { "Off" },
            ));
            let weak = Rc::downgrade(self);
            button.connect_toggled(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.buttons();
                }
            });
            self.details.append(&button);
            self.preferences.borrow_mut().push((field, button));
        }
        if !preview.warnings.is_empty() {
            let list = gtk::Box::new(gtk::Orientation::Vertical, 4);
            for warning in preview.warnings {
                list.append(&note(&warning));
            }
            let disclosure = gtk::Expander::new(Some("Warnings"));
            disclosure.set_child(Some(&list));
            self.details.append(&disclosure);
        }
        if !preview.applicable_extras.is_empty() {
            self.details.append(&note("Other reviewed settings (applied individually)"));
            for extra in preview.applicable_extras {
                let button = gtk::Button::with_label(&format!("Apply {}", extra_name(extra)));
                button.set_halign(gtk::Align::Start);
                let weak = Rc::downgrade(self);
                button.connect_clicked(move |_| {
                    if let Some(this) = weak.upgrade() {
                        if let Some(ticket) = this.ticket.get() {
                            this.request(FileRequest::Release(ReleaseRequest::BatchThree(
                                BatchThreeRequest::MigrationApplyExtra { ticket, extra },
                            )));
                        }
                    }
                });
                self.details.append(&button);
                self.extra_buttons.borrow_mut().push((extra, button));
            }
        }
        if !preview.review_only.is_empty() {
            let list = gtk::Box::new(gtk::Orientation::Vertical, 4);
            for item in preview.review_only {
                list.append(&note(&item));
            }
            let disclosure = gtk::Expander::new(Some(
                "Source details and settings that could not be applied",
            ));
            disclosure.set_child(Some(&list));
            self.details.append(&disclosure);
        }
        self.buttons();
    }

    fn request(self: &Rc<Self>, request: FileRequest) {
        if self.busy.replace(true) {
            return;
        }
        if matches!(request, FileRequest::MigrationPreview(_)) {
            self.clear_review();
        }
        self.buttons();
        let applying_titles = matches!(request, FileRequest::MigrationApplyWindowTitles { .. });
        let applying_extra = match &request {
            FileRequest::Release(ReleaseRequest::BatchThree(
                BatchThreeRequest::MigrationApplyExtra { extra, .. },
            )) => Some(*extra),
            _ => None,
        };
        if applying_titles {
            self.report_titles("Saving the checked window titles…");
        } else {
            self.report
                .set_label("Working with the selected migration data…");
        }
        let this = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(this.front.clone(), request).await;
            this.busy.set(false);
            match reply {
                Ok(FileReply::MigrationPreview(preview)) => this.render(preview),
                Ok(FileReply::MigrationPlaylistsImported { added, skipped_duplicate }) => {
                    let names = added.join(", ");
                    let summary = if added.is_empty() {
                        format!("No tabs added; {skipped_duplicate} identical playlists skipped.")
                    } else {
                        format!("Added {} new tab(s): {names}. Skipped {skipped_duplicate} identical playlists. Tabs are saved on normal exit.", added.len())
                    };
                    this.report.set_label(&summary);
                }
                Ok(FileReply::MigrationPreferencesApplied { changed }) => this.report.set_label(&format!(
                    "{changed} selected preference values changed. Saved; takes effect after restart.",
                )),
                Ok(FileReply::MigrationWindowTitlesApplied { titles, changed }) => {
                    this.titles.migrated(&titles, &changed);
                    this.titles_applied.set(true);
                    if changed.is_empty() {
                        this.report_titles("The checked titles already match. Nothing was changed.");
                    } else {
                        let names = changed.into_iter().map(WindowTitleMode::label).collect::<Vec<_>>().join(", ");
                        this.report_titles(&format!(
                            "Saved: {names}. Effective now; no restart needed."
                        ));
                    }
                }
                Ok(FileReply::Release(ReleaseReply::BatchThree(BatchThreeReply::Done)))
                    if applying_extra.is_some() =>
                {
                    if let Some(extra) = applying_extra {
                        this.extras_applied.borrow_mut().push(extra);
                        let when = if extra == MigrationExtra::PlaybackModes {
                            "Effective now."
                        } else {
                            "Takes effect when the player restarts."
                        };
                        this.report.set_label(&format!("Saved {}. {when}", extra_name(extra)));
                    }
                }
                Err(error) if applying_titles => this.report_titles(&error),
                Err(error) => this.report.set_label(&error),
                _ if applying_titles => this.report_titles("Window title import did not finish."),
                _ => this.report.set_label("Migration request did not finish."),
            }
            this.buttons();
        });
    }
}

pub(crate) fn install(
    window: &gtk::ApplicationWindow,
    front: Arc<dyn FileControl>,
    titles: Runtime,
) {
    let weak = window.downgrade();
    crate::chrome::action(window, "legacy-migration", move || {
        if let Some(window) = weak.upgrade() {
            present(&window, front.clone(), titles.clone());
        }
    });
}

fn present(parent: &gtk::ApplicationWindow, front: Arc<dyn FileControl>, titles: Runtime) {
    let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.set_margin_start(12);
    content.set_margin_end(12);
    content.set_margin_top(10);
    content.set_margin_bottom(10);
    content.append(&note(
        "Bring over selected files from an older DeaDBeeF profile. The original files stay untouched. Preview does not open music or start playback.",
    ));

    let profile = gtk::Button::with_label("Profile Folder…");
    let config = gtk::Button::with_label("Config File…");
    let playlists = gtk::Button::with_label("Add DBPL Files…");
    let equalizer = gtk::Button::with_label("Choose EQ Preset…");
    let reset = gtk::Button::with_label("Clear Files");
    for row in [
        vec![&profile, &config, &reset],
        vec![&playlists, &equalizer],
    ] {
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 7);
        for button in row {
            bar.append(button);
        }
        content.append(&bar);
    }

    let sources = note("");
    let report = note("");
    let details = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let title_report = note("");
    let apply_titles = gtk::Button::with_label("Apply Checked Window Titles");
    content.append(&sources);
    content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    content.append(&report);
    content.append(&details);
    let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
    body.append(
        &gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&content)
            .build(),
    );
    body.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    footer.set_halign(gtk::Align::End);
    footer.set_margin_top(8);
    footer.set_margin_bottom(8);
    footer.set_margin_end(10);
    let close = gtk::Button::with_label("Close");
    let preview = gtk::Button::with_label("Preview");
    let import = gtk::Button::with_label("Import Selected Playlists");
    let settings = gtk::Button::with_label("Apply Selected Preferences");
    preview.add_css_class("suggested-action");
    for button in [&close, &preview, &import, &settings] {
        footer.append(button);
    }
    body.append(&footer);
    let dialog = gtk::Window::builder()
        .title("Import from DeaDBeeF")
        .transient_for(parent)
        .modal(true)
        .default_width(660)
        .default_height(435)
        .child(&body)
        .build();
    let wizard = Rc::new(Wizard {
        window: dialog.downgrade(),
        front,
        titles,
        sources,
        report,
        details,
        input: RefCell::default(),
        ticket: Cell::default(),
        busy: Cell::default(),
        close: close.clone(),
        preview: preview.clone(),
        import: import.clone(),
        settings: settings.clone(),
        apply_titles: apply_titles.clone(),
        title_report,
        editors: vec![
            profile.clone(),
            config.clone(),
            playlists.clone(),
            equalizer.clone(),
            reset.clone(),
        ],
        playlists: RefCell::default(),
        preferences: RefCell::default(),
        reviewed_titles: RefCell::default(),
        titles_applied: Cell::default(),
        extra_buttons: RefCell::default(),
        extras_applied: RefCell::default(),
    });
    for (button, mode) in [
        (&profile, Pick::Profile),
        (&config, Pick::Config),
        (&playlists, Pick::Playlists),
        (&equalizer, Pick::Equalizer),
    ] {
        let weak = Rc::downgrade(&wizard);
        button.connect_clicked(move |_| {
            if let Some(wizard) = weak.upgrade() {
                wizard.pick(mode);
            }
        });
    }
    let weak = Rc::downgrade(&wizard);
    reset.connect_clicked(move |_| {
        if let Some(wizard) = weak.upgrade() {
            wizard.input.replace(MigrationInputs::default());
            wizard.changed();
        }
    });
    let weak = Rc::downgrade(&wizard);
    preview.connect_clicked(move |_| {
        if let Some(wizard) = weak.upgrade() {
            let input = wizard.input.borrow().clone();
            wizard.request(FileRequest::MigrationPreview(input));
        }
    });
    let weak = Rc::downgrade(&wizard);
    import.connect_clicked(move |_| {
        if let Some(wizard) = weak.upgrade() {
            if let Some(ticket) = wizard.ticket.get() {
                let selected = wizard
                    .playlists
                    .borrow()
                    .iter()
                    .filter(|(_, checked)| checked.is_active())
                    .map(|(index, _)| *index)
                    .collect();
                wizard.request(FileRequest::MigrationImportPlaylists { ticket, selected });
            }
        }
    });
    let weak = Rc::downgrade(&wizard);
    settings.connect_clicked(move |_| {
        if let Some(wizard) = weak.upgrade() {
            if let Some(ticket) = wizard.ticket.get() {
                let selected = wizard
                    .preferences
                    .borrow()
                    .iter()
                    .filter(|(_, checked)| checked.is_active())
                    .map(|(field, _)| *field)
                    .collect();
                wizard.request(FileRequest::MigrationApplyPreferences { ticket, selected });
            }
        }
    });
    let weak = Rc::downgrade(&wizard);
    apply_titles.connect_clicked(move |_| {
        if let Some(wizard) = weak.upgrade() {
            if let Some(ticket) = wizard.ticket.get() {
                let selected = wizard
                    .reviewed_titles
                    .borrow()
                    .iter()
                    .filter(|(_, checked)| checked.is_active())
                    .map(|(mode, _)| *mode)
                    .collect();
                wizard.request(FileRequest::MigrationApplyWindowTitles { ticket, selected });
            }
        }
    });
    let weak = dialog.downgrade();
    close.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    let weak = dialog.downgrade();
    let keys = gtk::EventControllerKey::new();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gtk::gdk::Key::Escape {
            if let Some(window) = weak.upgrade() {
                window.close();
            }
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    dialog.add_controller(keys);
    wizard.changed();
    dialog.connect_close_request(move |_| {
        if wizard.busy.get() {
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    dialog.present();
}
