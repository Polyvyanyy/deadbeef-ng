//! Review and run release file operations without blocking GTK.
use crate::files::*;
use crate::modal::Modal;
use gtk::{glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

pub(crate) async fn request(
    service: Arc<dyn FileControl>,
    request: ReleaseRequest,
) -> Result<ReleaseReply, String> {
    match ask(service, FileRequest::Release(request)).await? {
        FileReply::Release(reply) => Ok(reply),
        _ => Err("The file service did not finish the requested operation.".into()),
    }
}

pub(crate) fn selected_label(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.set_wrap(true);
    label.set_selectable(true);
    label
}

fn progress(parent: &gtk::Window, title: &str) -> (Modal, FileJob, glib::SourceId) {
    let dialog = Modal::new(parent, title, 420, 120);
    dialog.add_button("Cancel", gtk::ResponseType::Cancel);
    let bar = gtk::ProgressBar::builder()
        .show_text(true)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(16)
        .margin_end(16)
        .build();
    bar.set_text(Some("Starting…"));
    dialog.content_area().append(&bar);
    let (job, receiver) = FileJob::channel();
    let cancel = job.cancel.clone();
    let cancel_bar = bar.clone();
    let weak = dialog.downgrade();
    dialog.on_response(move |_| {
        cancel.store(true, Ordering::Relaxed);
        cancel_bar.set_text(Some("Cancelling…"));
        if let Some(dialog) = weak.upgrade() {
            dialog.set_response_sensitive(gtk::ResponseType::Cancel, false);
        }
    });
    let meter = bar.clone();
    let cancel = job.cancel.clone();
    let tick = glib::timeout_add_local(Duration::from_millis(80), move || {
        let latest = receiver.try_iter().take(32).last();
        if !cancel.load(Ordering::Relaxed) {
            if let Some(update) = latest {
                if update.total > 0 {
                    let item = f64::from(update.item_permille.unwrap_or(0).min(1000)) / 1000.0;
                    meter.set_fraction(
                        ((update.completed as f64 + item) / update.total as f64).min(1.0),
                    );
                } else {
                    meter.pulse();
                }
                meter.set_text(Some(&format!(
                    "{}/{}  {}",
                    update.completed,
                    update.total,
                    update.current.as_deref().unwrap_or("")
                )));
            } else if meter.fraction() == 0.0 {
                meter.pulse();
            }
        }
        glib::ControlFlow::Continue
    });
    dialog.present();
    (dialog, job, tick)
}

pub(crate) async fn run_job(
    parent: &gtk::Window,
    title: &str,
    service: Arc<dyn FileControl>,
    operation: impl FnOnce(FileJob) -> ReleaseRequest,
) -> Result<ReleaseReply, String> {
    let (dialog, job, tick) = progress(parent, title);
    let result = request(service, operation(job)).await;
    tick.remove();
    dialog.destroy();
    result
}

pub(crate) async fn table(
    parent: &gtk::Window,
    title: &str,
    headers: &[&str],
    rows: Vec<Vec<String>>,
    apply: Option<(&str, bool)>,
) -> bool {
    let dialog = Modal::new(parent, title, 700, 360);
    dialog.add_button(
        if apply.is_some() { "Cancel" } else { "Close" },
        gtk::ResponseType::Cancel,
    );
    if let Some((label, enabled)) = apply {
        dialog.add_button(label, gtk::ResponseType::Accept);
        dialog.set_response_sensitive(gtk::ResponseType::Accept, enabled);
    }
    let grid = gtk::Grid::builder()
        .row_spacing(8)
        .column_spacing(18)
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(12)
        .build();
    for (i, heading) in headers.iter().enumerate() {
        let label = selected_label(heading);
        label.add_css_class("heading");
        grid.attach(&label, i as i32, 0, 1, 1);
    }
    for (row, cells) in rows.iter().enumerate() {
        for (column, value) in cells.iter().enumerate() {
            grid.attach(&selected_label(value), column as i32, row as i32 + 1, 1, 1);
        }
    }
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hexpand(true)
        .child(&grid)
        .build();
    dialog.content_area().append(&scroll);
    let response = dialog.run_future().await;
    dialog.destroy();
    response == gtk::ResponseType::Accept
}

pub(crate) async fn report(parent: &gtk::Window, title: &str, message: String) {
    table(parent, title, &[], vec![vec![message]], None).await;
}

pub(crate) const RG_ACTIONS: [(&str, &str, ReplayGainScanMode); 5] = [
    (
        "rg-per-track",
        "Scan Per-Track…",
        ReplayGainScanMode::PerTrack,
    ),
    (
        "rg-by-album",
        "Scan as Albums (by tags)…",
        ReplayGainScanMode::ByAlbumTags,
    ),
    (
        "rg-single-album",
        "Scan as Single Album…",
        ReplayGainScanMode::SingleAlbum,
    ),
    (
        "rg-unscanned",
        "Scan Unscanned…",
        ReplayGainScanMode::UnscannedOnly,
    ),
    (
        "rg-remove",
        "Remove ReplayGain…",
        ReplayGainScanMode::Remove,
    ),
];

fn gain_values(values: ReplayGainValues) -> String {
    fn pair(gain: Option<f64>, peak: Option<f64>) -> String {
        format!(
            "{} / {}",
            gain.map_or_else(|| "—".to_owned(), |v| format!("{v:+.2} dB")),
            peak.map_or_else(|| "—".to_owned(), |v| format!("{v:.6}"))
        )
    }
    format!(
        "Track: {}\nAlbum: {}",
        pair(values.track_gain_db, values.track_peak),
        pair(values.album_gain_db, values.album_peak)
    )
}

pub(crate) async fn replay_gain(
    parent: gtk::Window,
    service: Arc<dyn FileControl>,
    target: TrackGainBatchTarget,
    mode: ReplayGainScanMode,
) {
    let result = run_job(&parent, "Scanning ReplayGain", service.clone(), |job| {
        ReleaseRequest::ReplayGain(ReplayGainRequest::Preview { target, mode, job })
    })
    .await;
    match result {
        Ok(ReleaseReply::ReplayGainPreview { ticket, rows }) => {
            let can_apply = rows
                .iter()
                .any(|row| row.problem.is_none() && row.previous != row.proposed);
            let cells = rows
                .into_iter()
                .map(|row| {
                    vec![
                        row.title,
                        gain_values(row.previous),
                        gain_values(row.proposed),
                        row.problem.unwrap_or_default(),
                    ]
                })
                .collect();
            if table(
                &parent,
                "ReplayGain scan results",
                &[
                    "Track",
                    "Previous gain / peak",
                    "Proposed gain / peak",
                    "Status",
                ],
                cells,
                Some(("Update Tags", can_apply)),
            )
            .await
            {
                match run_job(&parent, "Updating ReplayGain tags", service, |job| {
                    ReleaseRequest::ReplayGain(ReplayGainRequest::Apply { ticket, job })
                })
                .await
                {
                    Ok(ReleaseReply::Done) => {
                        report(&parent, "ReplayGain", "ReplayGain tags updated.".into()).await
                    }
                    Err(error) => report(&parent, "ReplayGain could not be updated", error).await,
                    _ => {
                        report(
                            &parent,
                            "ReplayGain could not be updated",
                            "The file service returned an unexpected result.".into(),
                        )
                        .await
                    }
                }
            } else {
                let _ = request(
                    service,
                    ReleaseRequest::ReplayGain(ReplayGainRequest::Discard { ticket }),
                )
                .await;
            }
        }
        Err(error) => report(&parent, "ReplayGain scan did not finish", error).await,
        _ => {
            report(
                &parent,
                "ReplayGain scan did not finish",
                "The file service returned an unexpected result.".into(),
            )
            .await
        }
    }
}

fn entry_form(caption: &str, value: &str) -> gtk::Entry {
    gtk::Entry::builder()
        .placeholder_text(caption)
        .text(value)
        .hexpand(true)
        .build()
}

fn append_field(parent: &gtk::Box, name: &str, field: &impl IsA<gtk::Widget>) {
    parent.append(&selected_label(name));
    parent.append(field);
}

pub(crate) async fn folder(parent: &gtk::Window, title: &str) -> Option<PathBuf> {
    let dialog = gtk::FileDialog::builder().title(title).modal(true).build();
    dialog
        .select_folder_future(Some(parent))
        .await
        .ok()
        .and_then(|f| f.path())
}

pub(crate) fn metadata(
    parent: gtk::Window,
    service: Arc<dyn FileControl>,
    target: TrackGainBatchTarget,
    rename: bool,
) {
    let title = if rename {
        "Rename / Move Files"
    } else {
        "Fill Tags from Filename"
    };
    let dialog = Modal::new(&parent, title, 760, 440);
    dialog.add_button("Cancel", gtk::ResponseType::Cancel);
    dialog.add_button("Apply", gtk::ResponseType::Apply);
    dialog.set_response_sensitive(gtk::ResponseType::Apply, false);
    let form = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(12)
        .build();
    let default = if rename {
        "%artist%/%album%/%track% - %title%"
    } else {
        "%artist% - %title%"
    };
    let pattern = entry_form("Template", default);
    append_field(&form, "Template", &pattern);
    let root = entry_form("Leave empty to keep the current folder", "");
    if rename {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row.append(&root);
        let choose = gtk::Button::with_label("Choose…");
        row.append(&choose);
        append_field(&form, "Destination folder (optional)", &row);
        let dialog_window = dialog.window().downgrade();
        let root = root.downgrade();
        choose.connect_clicked(move |_| {
            if let (Some(window), Some(root)) = (dialog_window.upgrade(), root.upgrade()) {
                glib::spawn_future_local(async move {
                    if let Some(path) = folder(&window, "Choose destination folder").await {
                        root.set_text(&path.to_string_lossy());
                    }
                });
            }
        });
    }
    let status = selected_label("");
    form.append(&status);
    let results = gtk::Box::new(gtk::Orientation::Vertical, 8);
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&results)
        .build();
    form.append(&scroll);
    dialog.content_area().append(&form);

    let ticket = Rc::new(Cell::new(None));
    let generation = Rc::new(Cell::new(0u64));
    let active = Rc::new(RefCell::new(None::<FileJob>));
    let redraw = Rc::new({
        let (service, target, ticket, generation, active) = (
            service.clone(),
            target.clone(),
            ticket.clone(),
            generation.clone(),
            active.clone(),
        );
        let (dialog, status, results) =
            (dialog.downgrade(), status.downgrade(), results.downgrade());
        move |pattern: String, root: String| {
            let Some(dialog) = dialog.upgrade() else {
                return;
            };
            let stamp = generation.get().wrapping_add(1);
            generation.set(stamp);
            dialog.set_response_sensitive(gtk::ResponseType::Apply, false);
            if let Some(job) = active.borrow_mut().take() {
                job.cancel.store(true, Ordering::Relaxed);
            }
            let discard = ticket.take();
            if let Some(status) = status.upgrade() {
                status.set_text(if pattern.trim().is_empty() {
                    "Enter a template."
                } else {
                    "Preparing preview…"
                });
            }
            if let Some(results) = results.upgrade() {
                while let Some(child) = results.first_child() {
                    results.remove(&child);
                }
            }
            let (service, target, ticket, generation, active, dialog, status, results) = (
                service.clone(),
                target.clone(),
                ticket.clone(),
                generation.clone(),
                active.clone(),
                dialog.downgrade(),
                status.clone(),
                results.clone(),
            );
            glib::spawn_future_local(async move {
                if let Some(ticket) = discard {
                    let _ = request(
                        service.clone(),
                        ReleaseRequest::Metadata(MetadataRequest::Discard { ticket }),
                    )
                    .await;
                }
                if pattern.trim().is_empty() {
                    return;
                }
                glib::timeout_future(Duration::from_millis(260)).await;
                if generation.get() != stamp || dialog.upgrade().is_none() {
                    return;
                }
                let edit = if rename {
                    MetadataEdit::RenameFromTags {
                        pattern,
                        destination_root: (!root.trim().is_empty())
                            .then(|| PathBuf::from(root.trim())),
                    }
                } else {
                    MetadataEdit::FillFromFilename { pattern }
                };
                let (job, _progress) = FileJob::channel();
                *active.borrow_mut() = Some(job.clone());
                let reply = request(
                    service.clone(),
                    ReleaseRequest::Metadata(MetadataRequest::Preview { target, edit, job }),
                )
                .await;
                if generation.get() != stamp || dialog.upgrade().is_none() {
                    if let Ok(ReleaseReply::MetadataPreview { ticket, .. }) = reply {
                        let _ = request(
                            service,
                            ReleaseRequest::Metadata(MetadataRequest::Discard { ticket }),
                        )
                        .await;
                    }
                    return;
                }
                active.borrow_mut().take();
                let (Some(dialog), Some(status), Some(results)) =
                    (dialog.upgrade(), status.upgrade(), results.upgrade())
                else {
                    return;
                };
                match reply {
                    Ok(ReleaseReply::MetadataPreview {
                        ticket: token,
                        rows,
                    }) => {
                        ticket.set(Some(token));
                        let valid =
                            !rows.is_empty() && rows.iter().all(|row| row.problem.is_none());
                        status.set_text(if valid {
                            "Original → proposed"
                        } else {
                            "Resolve highlighted conflicts before applying."
                        });
                        for row in rows {
                            let proposed = row
                                .destination
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|| {
                                    row.tags
                                        .iter()
                                        .map(|(key, values)| {
                                            format!("{key}: {}", values.join("; "))
                                        })
                                        .collect::<Vec<_>>()
                                        .join("\n")
                                });
                            let conflict = row.problem.is_some();
                            let label = selected_label(&match row.problem {
                                Some(problem) => {
                                    format!("{}  →  {proposed}\n{problem}", row.source.display())
                                }
                                None => format!("{}  →  {proposed}", row.source.display()),
                            });
                            if conflict {
                                label.add_css_class("error");
                            }
                            results.append(&label);
                        }
                        dialog.set_response_sensitive(gtk::ResponseType::Apply, valid);
                    }
                    Err(error) => status.set_text(&error),
                    _ => status.set_text("The file service did not return a preview."),
                }
            });
        }
    });
    let read_root = root.clone();
    let update = redraw.clone();
    pattern.connect_changed(move |pattern| {
        update(pattern.text().to_string(), read_root.text().to_string())
    });
    let read_pattern = pattern.clone();
    let update = redraw.clone();
    root.connect_changed(move |root| {
        update(read_pattern.text().to_string(), root.text().to_string())
    });
    redraw(pattern.text().to_string(), root.text().to_string());
    glib::spawn_future_local(async move {
        let response = dialog.run_future().await;
        generation.set(generation.get().wrapping_add(1));
        if let Some(job) = active.borrow_mut().take() {
            job.cancel.store(true, Ordering::Relaxed);
        }
        dialog.destroy();
        if let Some(ticket) = ticket.take() {
            if response == gtk::ResponseType::Apply {
                match run_job(&parent, title, service, |job| {
                    ReleaseRequest::Metadata(MetadataRequest::Apply { ticket, job })
                })
                .await
                {
                    Ok(ReleaseReply::Done) => {
                        report(&parent, title, "Changes applied.".into()).await
                    }
                    Err(error) => report(&parent, title, error).await,
                    _ => {
                        report(
                            &parent,
                            title,
                            "The file service did not confirm the changes.".into(),
                        )
                        .await
                    }
                }
            } else {
                let _ = request(
                    service,
                    ReleaseRequest::Metadata(MetadataRequest::Discard { ticket }),
                )
                .await;
            }
        }
    });
}

fn populate_presets(list: &gtk::StringList, presets: &[CodecPreset]) {
    while list.n_items() != 0 {
        list.remove(0);
    }
    for preset in presets {
        list.append(&match &preset.availability {
            CodecAvailability::Available => preset.name.clone(),
            CodecAvailability::Missing { program, package } => format!(
                "{} ({} not installed)",
                preset.name,
                package.as_ref().unwrap_or(program)
            ),
        });
    }
}

async fn preset_editor(
    parent: &gtk::Window,
    existing: Option<&CodecPreset>,
) -> Option<CodecPresetEdit> {
    let dialog = Modal::new(parent, "Custom CLI Encoder Preset", 440, 300);
    dialog.add_button("Cancel", gtk::ResponseType::Cancel);
    dialog.add_button("Save Preset", gtk::ResponseType::Accept);
    let area = dialog.content_area();
    area.set_spacing(6);
    let name = entry_form("Name", existing.map_or("", |p| p.name.as_str()));
    let (command, args, suffix) = match existing.map(|p| &p.codec) {
        Some(ConversionCodec::Command {
            program,
            args,
            extension,
        }) => (
            program.display().to_string(),
            args.join("\n"),
            extension.clone(),
        ),
        _ => (String::new(), "{input}\n{output}".into(), String::new()),
    };
    let program = entry_form("Encoder executable", &command);
    let extension = entry_form("Extension without a dot", &suffix);
    let arguments = gtk::TextView::new();
    arguments.buffer().set_text(&args);
    let scroll = gtk::ScrolledWindow::builder()
        .min_content_height(110)
        .child(&arguments)
        .build();
    append_field(&area, "Name", &name);
    append_field(&area, "Executable", &program);
    append_field(
        &area,
        "Arguments (one per line, including {input} and {output}; no shell expansion)",
        &scroll,
    );
    append_field(&area, "File extension", &extension);
    let status = selected_label("");
    area.append(&status);
    let result = loop {
        if dialog.run_future().await != gtk::ResponseType::Accept {
            break None;
        }
        let buffer = arguments.buffer();
        let values = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
        let name = name.text().trim().to_owned();
        let program = PathBuf::from(program.text().trim());
        let extension = extension.text().trim().to_owned();
        if name.is_empty()
            || program.as_os_str().is_empty()
            || extension.is_empty()
            || !extension.chars().all(|ch| ch.is_ascii_alphanumeric())
        {
            status.set_text("Enter a name, executable, and alphanumeric file extension.");
            continue;
        }
        let args = values.lines().map(str::to_owned).collect::<Vec<_>>();
        if ["{input}", "{output}"].iter().any(|placeholder| {
            args.iter()
                .filter(|arg| arg.as_str() == *placeholder)
                .count()
                != 1
        }) {
            status.set_text("Include exactly one {input} argument and one {output} argument.");
            continue;
        }
        break Some(CodecPresetEdit {
            existing_id: existing.map(|p| p.id.clone()),
            name,
            codec: ConversionCodec::Command {
                program,
                args,
                extension,
            },
        });
    };
    dialog.destroy();
    result
}

pub(crate) fn converter(
    parent: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    entries: Vec<ddb_plugin_api::Entry>,
) -> gtk::Window {
    let dialog = Modal::new(parent, "Multi-Codec Converter", 560, 400);
    let window = dialog.window();
    dialog.add_button("Cancel", gtk::ResponseType::Cancel);
    dialog.add_button("Preview", gtk::ResponseType::Accept);
    dialog.set_response_sensitive(gtk::ResponseType::Accept, false);
    let area = dialog.content_area();
    area.set_spacing(8);
    area.set_margin_start(12);
    area.set_margin_end(12);
    area.set_margin_top(12);
    area.set_margin_bottom(12);
    let summary = selected_label(&format!("{} selected track(s)", entries.len()));
    area.append(&summary);
    let list = gtk::StringList::new(&[]);
    let dropdown = gtk::DropDown::new(Some(list.clone()), None::<gtk::Expression>);
    let preset_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    dropdown.set_hexpand(true);
    preset_row.append(&dropdown);
    for (label, response) in [("New…", 1), ("Edit…", 2), ("Remove…", 3)] {
        let button = gtk::Button::with_label(label);
        let weak = dialog.downgrade();
        button.connect_clicked(move |_| {
            if let Some(dialog) = weak.upgrade() {
                dialog.response(gtk::ResponseType::Other(response));
            }
        });
        preset_row.append(&button);
    }
    append_field(&area, "Codec preset", &preset_row);
    let destination = entry_form("Choose a destination folder", "");
    let path_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    path_row.append(&destination);
    let choose = gtk::Button::with_label("Choose…");
    path_row.append(&choose);
    let chosen = destination.clone();
    let owner = window.downgrade();
    choose.connect_clicked(move |_| {
        let chosen = chosen.clone();
        if let Some(owner) = owner.upgrade() {
            glib::spawn_future_local(async move {
                if let Some(path) = folder(&owner, "Choose conversion output folder").await {
                    chosen.set_text(&path.to_string_lossy());
                }
            });
        }
    });
    append_field(&area, "Output folder", &path_row);
    let filename = entry_form("Empty keeps the source filename", "");
    append_field(
        &area,
        "Output filename template (Title Formatting)",
        &filename,
    );
    let dither = gtk::DropDown::from_strings(&["Off", "TPDF", "Noise-shaped"]);
    append_field(&area, "Dither", &dither);
    let toggles: Vec<gtk::CheckButton> = [
        ("Process through DSP rack", false),
        ("Apply ReplayGain", false),
        ("Copy tags", true),
        ("Copy embedded cover art", true),
        ("Copy folder artwork", false),
        ("Merge into a single file", false),
        ("Write CUE sheet", false),
        ("Sanitize filenames", true),
        ("Preserve folder structure", false),
    ]
    .iter()
    .enumerate()
    .map(|(index, (label, checked))| {
        let button = gtk::CheckButton::builder()
            .label(*label)
            .active(*checked)
            .build();
        button.set_sensitive(index != 6);
        button
    })
    .collect();
    let check_grid = gtk::Grid::builder()
        .column_spacing(12)
        .row_spacing(4)
        .build();
    for (index, button) in toggles.iter().enumerate() {
        check_grid.attach(button, (index % 2) as i32, (index / 2) as i32, 1, 1);
    }
    area.append(&check_grid);
    let cue = toggles[6].clone();
    toggles[5].connect_toggled(move |merge| cue.set_sensitive(merge.is_active()));
    let status = selected_label("Loading codecs…");
    area.append(&status);
    let result_window = window.clone();
    glib::spawn_future_local(async move {
        let rows = entries
            .into_iter()
            .map(|entry| ConversionRow {
                entry: entry.id,
                key: entry.track.key.clone(),
            })
            .collect::<Vec<_>>();
        let mut presets = match request(
            service.clone(),
            ReleaseRequest::Conversion(ConversionRequest::Presets),
        )
        .await
        {
            Ok(ReleaseReply::ConversionPresets(presets)) => presets,
            Err(error) => {
                status.set_text(&error);
                Vec::new()
            }
            _ => {
                status.set_text("The file service did not return codec presets.");
                Vec::new()
            }
        };
        if !presets.is_empty() {
            status.set_text("");
        }
        populate_presets(&list, &presets);
        loop {
            dialog.set_response_sensitive(gtk::ResponseType::Accept, !presets.is_empty());
            let response = dialog.run_future().await;
            let selected = presets.get(dropdown.selected() as usize);
            let changed = match response {
                gtk::ResponseType::Other(1) => preset_editor(&window, None)
                    .await
                    .map(ConversionRequest::SavePreset),
                gtk::ResponseType::Other(2) => {
                    if let Some(preset) = selected.filter(|p| !p.readonly) {
                        preset_editor(&window, Some(preset))
                            .await
                            .map(ConversionRequest::SavePreset)
                    } else {
                        status.set_text("Choose a custom preset to edit.");
                        None
                    }
                }
                gtk::ResponseType::Other(3) => {
                    if let Some(preset) = selected.filter(|p| !p.readonly) {
                        if table(
                            &window,
                            "Remove custom preset?",
                            &[],
                            vec![vec![preset.name.clone()]],
                            Some(("Remove Preset", true)),
                        )
                        .await
                        {
                            Some(ConversionRequest::RemovePreset {
                                id: preset.id.clone(),
                            })
                        } else {
                            None
                        }
                    } else {
                        status.set_text("Choose a custom preset to remove.");
                        None
                    }
                }
                gtk::ResponseType::Accept => {
                    let Some(preset) = selected else {
                        continue;
                    };
                    if let CodecAvailability::Missing { program, package } = &preset.availability {
                        status.set_text(&format!(
                            "Install {} to use this preset.",
                            package.as_ref().unwrap_or(program)
                        ));
                        continue;
                    }
                    let output = PathBuf::from(destination.text().trim());
                    if !output.is_absolute() {
                        status.set_text("Choose an absolute output folder.");
                        continue;
                    }
                    let active = |i: usize| toggles[i].is_active();
                    let options = CodecConversionOptions {
                        rows: rows.clone(),
                        folder: output,
                        preset_id: preset.id.clone(),
                        filename_pattern: (!filename.text().trim().is_empty())
                            .then(|| filename.text().trim().to_owned()),
                        preserve_structure: active(8),
                        dsp_rack: active(0),
                        replay_gain: active(1),
                        dither: match dither.selected() {
                            1 => DitherSetting::Tpdf,
                            2 => DitherSetting::NoiseShaped,
                            _ => DitherSetting::Off,
                        },
                        copy_tags: active(2),
                        copy_cover: active(3),
                        copy_folder_art: active(4),
                        merge: active(5),
                        write_cue: active(5) && active(6),
                        sanitize_filenames: active(7),
                    };
                    status.set_text("Checking output paths…");
                    let guard = gtk::Window::builder()
                        .transient_for(&window)
                        .modal(true)
                        .title("Checking output paths")
                        .default_width(260)
                        .deletable(false)
                        .build();
                    let spinner = gtk::Spinner::new();
                    spinner.start();
                    guard.set_child(Some(&spinner));
                    guard.present();
                    let reply = request(
                        service.clone(),
                        ReleaseRequest::Conversion(ConversionRequest::Preview(options)),
                    )
                    .await;
                    guard.destroy();
                    match reply {
                        Ok(ReleaseReply::ConversionPreview { ticket, outputs }) => {
                            status.set_text("");
                            let paths = outputs
                                .into_iter()
                                .map(|p| vec![p.display().to_string()])
                                .collect();
                            if table(
                                &window,
                                "Review conversion outputs",
                                &["Output path"],
                                paths,
                                Some(("Convert", true)),
                            )
                            .await
                            {
                                let reply =
                                    run_job(&window, "Converting audio", service.clone(), |job| {
                                        ReleaseRequest::Conversion(ConversionRequest::Run {
                                            ticket,
                                            job,
                                        })
                                    })
                                    .await;
                                match reply {
                                    Ok(ReleaseReply::ConversionDone(paths)) => {
                                        table(
                                            &window,
                                            "Conversion complete",
                                            &["Written files"],
                                            paths
                                                .into_iter()
                                                .map(|p| vec![p.display().to_string()])
                                                .collect(),
                                            None,
                                        )
                                        .await;
                                    }
                                    Err(error) => {
                                        report(&window, "Conversion did not complete", error).await
                                    }
                                    _ => {
                                        report(
                                            &window,
                                            "Conversion did not complete",
                                            "The file service did not confirm the output.".into(),
                                        )
                                        .await
                                    }
                                }
                            } else {
                                let _ = request(
                                    service.clone(),
                                    ReleaseRequest::Conversion(ConversionRequest::Discard {
                                        ticket,
                                    }),
                                )
                                .await;
                            }
                        }
                        Err(error) => status.set_text(&error),
                        _ => status
                            .set_text("The file service did not return conversion output paths."),
                    }
                    None
                }
                _ => break,
            };
            if let Some(edit) = changed {
                match request(service.clone(), ReleaseRequest::Conversion(edit)).await {
                    Ok(ReleaseReply::ConversionPresets(updated)) => {
                        presets = updated;
                        populate_presets(&list, &presets);
                        status.set_text("");
                    }
                    Err(error) => status.set_text(&error),
                    _ => status.set_text("The file service did not return updated presets."),
                }
            }
        }
        dialog.destroy();
    });
    result_window.present();
    result_window
}

pub(crate) fn artwork(
    parent: &gtk::Window,
    service: Arc<dyn FileControl>,
    target: TrackActionTarget,
) -> gtk::Box {
    let controls = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .margin_start(12)
        .margin_end(12)
        .margin_top(12)
        .margin_bottom(12)
        .build();
    let pictures = selected_label("");
    let note = selected_label("");
    controls.append(&pictures);
    let kind = gtk::DropDown::from_strings(&["Front cover", "Back cover"]);
    append_field(&controls, "Artwork type", &kind);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    controls.append(&row);
    controls.append(&note);
    let reload = Rc::new({
        let service = service.clone();
        let target = target.clone();
        let pictures = pictures.downgrade();
        move || {
            let (service, target, pictures) = (service.clone(), target.clone(), pictures.clone());
            glib::spawn_future_local(async move {
                let reply = ask(service, FileRequest::ListEmbeddedArtwork { target }).await;
                if let Some(pictures) = pictures.upgrade() {
                    match reply {
                        Ok(FileReply::EmbeddedArtwork(view)) => {
                            let (mut front, mut back) = (0, 0);
                            for picture in view.pictures {
                                if picture.picture_type == 3 {
                                    front += 1;
                                }
                                if picture.picture_type == 4 {
                                    back += 1;
                                }
                            }
                            pictures.set_text(&format!(
                                "Embedded covers: {front} front, {back} back{}.",
                                if view.truncated {
                                    " (partial inventory)"
                                } else {
                                    ""
                                }
                            ));
                        }
                        Err(error) => pictures.set_text(&error),
                        _ => pictures.set_text("Embedded artwork inventory was not returned."),
                    }
                }
            });
        }
    });
    reload();
    for (label, choice) in [("Add / Replace…", 0), ("Remove…", 1), ("Save Cover…", 2)] {
        let button = gtk::Button::with_label(label);
        let parent = parent.downgrade();
        let service = service.clone();
        let target = target.clone();
        let kind = kind.clone();
        let note = note.clone();
        let reload = reload.clone();
        button.connect_clicked(move |_| {
            let Some(parent) = parent.upgrade() else {
                return;
            };
            let kind = if kind.selected() == 0 {
                ArtworkKind::Front
            } else {
                ArtworkKind::Back
            };
            let (service, target, note, reload) = (
                service.clone(),
                target.clone(),
                note.clone(),
                reload.clone(),
            );
            glib::spawn_future_local(async move {
                if choice == 2 {
                    let chooser = gtk::FileDialog::builder()
                        .title("Save Embedded Cover")
                        .modal(true)
                        .build();
                    let Ok(output) = chooser.save_future(Some(&parent)).await else {
                        return;
                    };
                    let Some(output) = output.path() else {
                        note.set_text("Choose a local file.");
                        return;
                    };
                    match request(
                        service,
                        ReleaseRequest::Metadata(MetadataRequest::SaveArtwork {
                            target,
                            kind,
                            output,
                        }),
                    )
                    .await
                    {
                        Ok(ReleaseReply::Done) => note.set_text("Embedded cover saved."),
                        Err(error) => note.set_text(&error),
                        _ => note.set_text("The file service did not confirm the export."),
                    }
                    return;
                }
                let edit = if choice == 0 {
                    let chooser = gtk::FileDialog::builder()
                        .title("Choose Cover Image")
                        .modal(true)
                        .build();
                    let Ok(image) = chooser.open_future(Some(&parent)).await else {
                        return;
                    };
                    let Some(image) = image.path() else {
                        note.set_text("Choose a local image.");
                        return;
                    };
                    ArtworkEdit::Import { kind, image }
                } else {
                    ArtworkEdit::Remove(kind)
                };
                match request(
                    service.clone(),
                    ReleaseRequest::Metadata(MetadataRequest::PreviewArtwork { target, edit }),
                )
                .await
                {
                    Ok(ReleaseReply::MetadataPreview { ticket, rows }) => {
                        let valid = !rows.is_empty() && rows.iter().all(|r| r.problem.is_none());
                        let details = rows
                            .into_iter()
                            .map(|row| {
                                vec![
                                    row.source.display().to_string(),
                                    row.problem.unwrap_or_else(|| {
                                        if choice == 0 {
                                            "Add or replace selected cover".into()
                                        } else {
                                            "Remove selected cover".into()
                                        }
                                    }),
                                ]
                            })
                            .collect();
                        if table(
                            &parent,
                            "Review embedded artwork change",
                            &["Source", "Change"],
                            details,
                            Some(("Apply", valid)),
                        )
                        .await
                        {
                            match run_job(&parent, "Updating embedded artwork", service, |job| {
                                ReleaseRequest::Metadata(MetadataRequest::Apply { ticket, job })
                            })
                            .await
                            {
                                Ok(ReleaseReply::Done) => {
                                    note.set_text("Embedded artwork updated.");
                                    reload();
                                }
                                Err(error) => note.set_text(&error),
                                _ => note.set_text("The file service did not confirm the update."),
                            }
                        } else {
                            let _ = request(
                                service,
                                ReleaseRequest::Metadata(MetadataRequest::Discard { ticket }),
                            )
                            .await;
                        }
                    }
                    Err(error) => note.set_text(&error),
                    _ => note.set_text("The file service did not return an artwork review."),
                }
            });
        });
        row.append(&button);
    }
    controls
}
