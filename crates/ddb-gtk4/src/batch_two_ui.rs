//! Typed release file-service operations shared by GTK Batch 2 UI.
use crate::{files::*, release_ui};
use ddb_core::Snapshot;
use gtk::{gio, glib, prelude::*};
use std::{path::PathBuf, sync::Arc};

pub(crate) async fn ask(
    service: Arc<dyn FileControl>,
    request: BatchTwoRequest,
) -> Result<BatchTwoReply, String> {
    match release_ui::request(service, ReleaseRequest::BatchTwo(request)).await? {
        ReleaseReply::BatchTwo(reply) => Ok(reply),
        _ => Err("The file service did not return the requested result.".into()),
    }
}

pub(crate) fn active(state: &Snapshot) -> Option<BrowserImportTarget> {
    state
        .tabs
        .iter()
        .find(|tab| Some(tab.id) == state.active)
        .map(|tab| BrowserImportTarget::Tab {
            tab: tab.id,
            revision: tab.revision,
        })
}

pub(crate) async fn import(
    service: Arc<dyn FileControl>,
    target: BrowserImportTarget,
    paths: Vec<PathBuf>,
    disposition: BrowserImportDisposition,
) -> Result<usize, String> {
    match ask(
        service,
        BatchTwoRequest::ImportPaths {
            target,
            paths,
            disposition,
        },
    )
    .await?
    {
        BatchTwoReply::Imported { entries, .. } if !entries.is_empty() => Ok(entries.len()),
        BatchTwoReply::Imported { .. } => Err("No tracks were found.".into()),
        _ => Err("The file service did not confirm the imported tracks.".into()),
    }
}

pub(crate) async fn import_with_progress(
    window: &gtk::Window,
    service: Arc<dyn FileControl>,
    target: MediaImportTarget,
    paths: Vec<PathBuf>,
    disposition: BrowserImportDisposition,
) -> Result<Option<(usize, Option<String>)>, String> {
    match release_ui::run_job(window, "Adding media", service, move |job| {
        ReleaseRequest::BatchThree(BatchThreeRequest::ImportMedia { target, paths, disposition, job })
    }).await? {
        ReleaseReply::BatchThree(BatchThreeReply::MediaImported { entries, post_action_error, .. }) =>
            Ok(Some((entries.len(), post_action_error))),
        ReleaseReply::BatchThree(BatchThreeReply::ImportCancelled) => Ok(None),
        _ => Err("The file service did not confirm the imported tracks.".into()),
    }
}

pub(crate) fn file_drop(
    widget: &impl IsA<gtk::Widget>,
    accept: impl Fn(Vec<PathBuf>) -> bool + 'static,
) {
    let drop_target = gtk::DropTarget::new(
        gtk::gdk::FileList::static_type(),
        gtk::gdk::DragAction::COPY,
    );
    drop_target.connect_drop(move |_, value, _, _| {
        let Ok(files) = value.get::<gtk::gdk::FileList>() else {
            return false;
        };
        let paths: Vec<_> = files.files().iter().filter_map(gio::File::path).collect();
        !paths.is_empty() && accept(paths)
    });
    widget.add_controller(drop_target);
}

pub(crate) fn start_import(
    service: Arc<dyn FileControl>,
    target: BrowserImportTarget,
    paths: Vec<PathBuf>,
    disposition: BrowserImportDisposition,
    notice: &gtk::Label,
) {
    let parent = notice.root().and_downcast::<gtk::Window>().map(|window| window.downgrade());
    let notice = notice.downgrade();
    glib::spawn_future_local(async move {
        let outcome = if let Some(window) = parent.and_then(|weak| weak.upgrade()) {
            import_with_progress(&window, service, MediaImportTarget::Reviewed(target), paths, disposition).await
        } else {
            import(service, target, paths, disposition).await.map(|count| Some((count, None)))
        };
        let Some(notice) = notice.upgrade() else {
            return;
        };
        match outcome {
            Ok(Some((count, Some(error)))) => notice.set_text(&format!("Added {count} tracks. {error}")),
            Ok(Some((0, None))) => notice.set_text("No tracks were added."),
            Ok(Some((_, None))) => notice.set_text(""),
            Ok(None) => notice.set_text("Import cancelled; no tracks were added."),
            Err(error) => notice.set_text(&error),
        }
    });
}

pub(crate) fn playlist_gestures(list: &gtk::ListView, player: Arc<dyn ddb_core::Control>) {
    use gtk::gdk::{Key, ModifierType as M};
    let key = gtk::EventControllerKey::new();
    key.set_propagation_phase(gtk::PropagationPhase::Capture);
    let live = player.clone();
    let weak = list.downgrade();
    key.connect_key_pressed(move |_, key, _, mods| {
        if (mods & gtk::accelerator_get_default_mod_mask()) != M::ALT_MASK
            || !matches!(key, Key::Up | Key::Down)
        {
            return glib::Propagation::Proceed;
        }
        let state = live.snapshot();
        let (Some(list), Some(tab)) = (
            weak.upgrade(),
            state.tabs.iter().find(|tab| Some(tab.id) == state.active),
        ) else {
            return glib::Propagation::Stop;
        };
        let Ok(entries) = crate::playlist::PlaylistPane::marked_for_edit(&list, &tab.entries)
        else {
            return glib::Propagation::Stop;
        };
        let chosen = entries
            .iter()
            .copied()
            .collect::<std::collections::HashSet<_>>();
        let first = tab
            .entries
            .iter()
            .position(|entry| chosen.contains(&entry.id));
        let last = tab
            .entries
            .iter()
            .rposition(|entry| chosen.contains(&entry.id));
        let (Some(first), Some(last)) = (first, last) else {
            return glib::Propagation::Stop;
        };
        let anchor = if key == Key::Up {
            let Some(previous) = first.checked_sub(1) else {
                return glib::Propagation::Stop;
            };
            Some(tab.entries[previous].id)
        } else {
            if last + 1 == tab.entries.len() {
                return glib::Propagation::Stop;
            }
            tab.entries.get(last + 2).map(|entry| entry.id)
        };
        let _ = live.try_command(ddb_core::Command::Move {
            src: tab.id,
            dst: tab.id,
            entries,
            before: anchor,
        });
        glib::Propagation::Stop
    });
    list.add_controller(key);
    for mouse in [1, 3] {
        let gesture = gtk::GestureClick::builder().button(mouse).build();
        let owner = list.downgrade();
        let live = player.clone();
        gesture.connect_released(move |gesture, count, x, y| {
            if (mouse == 1 && count != 2) || (mouse == 3 && count != 1) {
                return;
            }
            let Some(list) = owner.upgrade() else {
                return;
            };
            let state = live.snapshot();
            let empty = state
                .tabs
                .iter()
                .any(|tab| Some(tab.id) == state.active && tab.entries.is_empty());
            if mouse == 1 && !empty {
                return;
            }
            if mouse == 3 && !empty {
                let mut picked = list.pick(x, y, gtk::PickFlags::DEFAULT);
                while let Some(widget) = picked {
                    if widget == *list.upcast_ref::<gtk::Widget>() {
                        break;
                    }
                    if widget.has_css_class("ddb-track-cells")
                        || widget.has_css_class("ddb-playlist-group")
                        || widget.css_name() == "row"
                    {
                        return;
                    }
                    picked = widget.parent();
                }
            }
            gesture.set_state(gtk::EventSequenceState::Claimed);
            if mouse == 1 {
                let _ = list.activate_action("win.add-folder", None);
            } else {
                let model = gio::Menu::new();
                for (label, action) in [
                    ("Add Files…", "win.add-files"),
                    ("Add Folder…", "win.add-folder"),
                    ("Paste", "win.playlist-paste-end"),
                ] {
                    model.append(Some(label), Some(action));
                }
                crate::playlist_edit::append_sort(&model);
                let popup = gtk::PopoverMenu::from_model(Some(&model));
                popup.set_parent(&list);
                popup.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
                popup.connect_closed(|popup| {
                    if popup.parent().is_some() {
                        popup.unparent();
                    }
                });
                popup.popup();
            }
        });
        list.add_controller(gesture);
    }
}

pub(crate) fn playlist_browser(
    player: Arc<dyn ddb_core::Control>,
    service: Option<Arc<dyn FileControl>>,
    notice: Option<&gtk::Label>,
) -> gtk::ScrolledWindow {
    use std::{cell::Cell, rc::Rc};
    let content = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let labels = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    for (name, expand, width) in [
        ("Playlist", true, 24),
        ("Tracks", false, 6),
        ("Duration", false, 12),
    ] {
        let label = release_ui::selected_label(name);
        label.add_css_class("heading");
        label.set_width_chars(width);
        label.set_hexpand(expand);
        labels.append(&label);
    }
    content.append(&labels);
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .build();
    content.append(&list);
    let feedback = release_ui::selected_label("");
    content.append(&feedback);
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&content)
        .build();
    let (weak, feedback) = (list.downgrade(), feedback.downgrade());
    let live = player.clone();
    let editing = Rc::new(Cell::new(None));
    let mut previous = Vec::new();
    let mut version = None;
    glib::timeout_add_local(std::time::Duration::from_millis(120), move || {
        let Some(list) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        if editing.get().is_some() {
            return glib::ControlFlow::Continue;
        }
        let state = live.snapshot();
        if version == Some(state.version) {
            return glib::ControlFlow::Continue;
        }
        version = Some(state.version);
        let current = state
            .tabs
            .iter()
            .map(|tab| {
                (
                    tab.id,
                    tab.revision,
                    tab.title.clone(),
                    tab.entries.len(),
                    state.active == Some(tab.id),
                    live.is_playlist_locked(tab.id) == Some(true),
                    state
                        .playhead
                        .entry
                        .is_some_and(|entry| tab.entries.iter().any(|track| track.id == entry)),
                )
            })
            .collect::<Vec<_>>();
        if current == previous {
            return glib::ControlFlow::Continue;
        }
        while let Some(child) = list.first_child() {
            list.remove(&child);
        }
        for ((id, revision, label, count, active, locked, playing), tab) in
            current.iter().zip(state.tabs.iter())
        {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            for (show, icon, tip) in [
                (*locked, "changes-prevent-symbolic", "Locked"),
                (*playing, "media-playback-start-symbolic", "Now playing"),
            ] {
                let marker = gtk::Image::from_icon_name(icon);
                marker.set_tooltip_text(Some(tip));
                marker.update_property(&[gtk::accessible::Property::Label(tip)]);
                marker.set_opacity(if show { 1.0 } else { 0.0 });
                row.append(&marker);
            }
            let title = gtk::Button::builder()
                .label(label)
                .has_frame(false)
                .hexpand(true)
                .build();
            if *active {
                title.add_css_class("accent");
            }
            let name = gtk::Stack::new();
            name.set_hexpand(true);
            name.add_named(&title, Some("title"));
            let entry = gtk::Entry::builder()
                .text(label)
                .hexpand(true)
                .max_length(256)
                .build();
            name.add_named(&entry, Some("edit"));
            row.append(&name);
            let count = gtk::Label::new(Some(&count.to_string()));
            count.set_width_chars(6);
            row.append(&count);
            let duration = gtk::Label::new(Some("…"));
            duration.set_width_chars(12);
            row.append(&duration);
            let weak_duration = duration.downgrade();
            let tracks = tab.entries.clone();
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || {
                    let length = crate::playlist::TrackLength::new();
                    tracks.iter().fold((0_u64, false), |(sum, unknown), track| {
                        match length.millis(&track.track) {
                            Some(ms) => (sum.saturating_add(ms), unknown),
                            None => (sum, true),
                        }
                    })
                })
                .await;
                if let (Some(duration), Ok((sum, unknown))) = (weak_duration.upgrade(), result) {
                    let time = sum / 1000;
                    let text = if unknown && time == 0 {
                        "Unknown".to_owned()
                    } else {
                        format!(
                            "{}:{:02}:{:02}{}",
                            time / 3600,
                            time / 60 % 60,
                            time % 60,
                            if unknown { "+" } else { "" }
                        )
                    };
                    duration.set_text(&text);
                }
            });
            let (id, revision) = (*id, *revision);
            let select = live.clone();
            title.connect_clicked(move |_| {
                if let Some(tab) = select.snapshot().tabs.iter().find(|tab| tab.id == id) {
                    let _ = select.try_command(ddb_core::Command::Select {
                        tab: id,
                        entries: tab.selected.to_vec(),
                    });
                }
            });
            let rename = gtk::Button::builder()
                .icon_name("document-edit-symbolic")
                .has_frame(false)
                .tooltip_text("Rename Playlist")
                .sensitive(!*locked)
                .build();
            rename.update_property(&[gtk::accessible::Property::Label("Rename Playlist")]);
            row.append(&rename);
            {
                let (stack, field, editing) = (name.clone(), entry.clone(), editing.clone());
                let original = label.clone();
                rename.connect_clicked(move |_| {
                    if editing.get().is_some() {
                        return;
                    }
                    editing.set(Some(id));
                    stack.set_visible_child_name("edit");
                    field.set_text(&original);
                    field.grab_focus();
                    field.select_region(0, -1);
                });
            }
            let save_player = live.clone();
            let (stack, selected, notice, caption, button) = (
                name.clone(),
                editing.clone(),
                feedback.clone(),
                title.clone(),
                rename.clone(),
            );
            entry.connect_activate(move |field| {
                let new_name = field.text().trim().to_owned();
                if new_name.is_empty() || new_name.len() > 256 {
                    if let Some(notice) = notice.upgrade() {
                        notice.set_text("Enter a non-empty playlist name of at most 256 bytes.");
                    }
                    return;
                }
                let (field, stack, selected, notice, caption, button, player) = (
                    field.clone(),
                    stack.clone(),
                    selected.clone(),
                    notice.clone(),
                    caption.clone(),
                    button.clone(),
                    save_player.clone(),
                );
                field.set_sensitive(false);
                button.set_sensitive(false);
                glib::spawn_future_local(async move {
                    let confirmed = new_name.clone();
                    match gio::spawn_blocking(move || {
                        player.rename_playlist_matching(id, revision, new_name)
                    })
                    .await
                    {
                        Ok(Ok(())) => {
                            if let Some(notice) = notice.upgrade() {
                                notice.set_text("");
                            }
                            caption.set_label(&confirmed);
                            selected.set(None);
                            stack.set_visible_child_name("title");
                        }
                        Ok(Err(error)) => {
                            if let Some(notice) = notice.upgrade() {
                                notice.set_text(&error.to_string());
                            }
                        }
                        Err(_) => {
                            if let Some(notice) = notice.upgrade() {
                                notice.set_text("The playlist rename did not finish.");
                            }
                        }
                    }
                    field.set_sensitive(true);
                    button.set_sensitive(true);
                });
            });
            let escape = gtk::EventControllerKey::new();
            let (stack, selected) = (name.clone(), editing.clone());
            escape.connect_key_pressed(move |_, key, _, _| {
                if key != gtk::gdk::Key::Escape {
                    return glib::Propagation::Proceed;
                }
                selected.set(None);
                stack.set_visible_child_name("title");
                glib::Propagation::Stop
            });
            entry.add_controller(escape);
            list.append(&row);
        }
        previous = current;
        glib::ControlFlow::Continue
    });
    if let (Some(service), Some(notice)) = (service, notice) {
        let notice = notice.downgrade();
        file_drop(&scroll, move |paths| {
            let Some(notice) = notice.upgrade() else {
                return false;
            };
            start_import(
                service.clone(),
                BrowserImportTarget::New,
                paths,
                BrowserImportDisposition::Add,
                &notice,
            );
            true
        });
    }
    scroll
}

pub(crate) fn install_track_actions(
    window: &gtk::ApplicationWindow,
    player: Arc<dyn ddb_core::Control>,
    captured: impl Fn() -> Result<TrackGainBatchTarget, String> + 'static,
    service: Option<Arc<dyn FileControl>>,
) {
    for (name, kind) in [
        ("context-play-entry", 0),
        ("context-add-to-playlist", 1),
        ("context-open-folder", 2),
    ] {
        let action = gio::SimpleAction::new(name, Some(glib::VariantTy::UINT64));
        let (player, parent) = (player.clone(), window.downgrade());
        action.connect_activate(move |_, parameter| {
            let Some(id) = parameter
                .and_then(glib::Variant::get::<u64>)
                .map(ddb_plugin_api::EntryId)
            else {
                return;
            };
            let Some(parent) = parent.upgrade() else {
                return;
            };
            let parent = parent.upcast::<gtk::Window>();
            let state = player.snapshot();
            let Some(entry) = state
                .tabs
                .iter()
                .flat_map(|tab| tab.entries.iter())
                .find(|entry| entry.id == id)
            else {
                return;
            };
            match kind {
                0 => {
                    let _ = player.try_command(ddb_core::Command::PlayEntry(id));
                }
                1 => {
                    let dialog =
                        crate::modal::Modal::new(&parent, "Add Track to Playlist", 400, 160);
                    dialog.add_button("Cancel", gtk::ResponseType::Cancel);
                    dialog.add_button("Add", gtk::ResponseType::Accept);
                    let choices = state
                        .tabs
                        .iter()
                        .map(|tab| tab.title.as_str())
                        .collect::<Vec<_>>();
                    let list = gtk::DropDown::from_strings(&choices);
                    dialog.content_area().append(&list);
                    let player = player.clone();
                    glib::spawn_future_local(async move {
                        let answer = dialog.run_future().await;
                        let chosen = state.tabs.get(list.selected() as usize).map(|tab| tab.id);
                        dialog.destroy();
                        if answer == gtk::ResponseType::Accept {
                            if let Some(tab) = chosen {
                                if player
                                    .try_command(ddb_core::Command::AddEntriesToPlaylist {
                                        tab,
                                        entries: vec![id],
                                    })
                                    .is_err()
                                {
                                    release_ui::report(
                                        &parent,
                                        "Add Track to Playlist",
                                        "The player was busy; the track was not added.".into(),
                                    )
                                    .await;
                                }
                            }
                        }
                    });
                }
                _ => {
                    let uri = &entry.track.key.uri;
                    let file = if uri.starts_with("file:") {
                        gio::File::for_uri(uri)
                    } else {
                        gio::File::for_path(uri)
                    };
                    let Some(folder) = file
                        .path()
                        .filter(|p| p.is_absolute())
                        .and_then(|p| p.parent().map(PathBuf::from))
                    else {
                        return;
                    };
                    let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(folder)));
                    glib::spawn_future_local(async move {
                        if let Err(error) = launcher.launch_future(Some(&parent)).await {
                            release_ui::report(
                                &parent,
                                "Open Containing Folder",
                                error.to_string(),
                            )
                            .await;
                        }
                    });
                }
            }
        });
        window.add_action(&action);
    }
    if let Some(service) = service {
        let sacd = gio::SimpleAction::new("context-sacd-area", Some(glib::VariantTy::UINT64));
        let owner = window.downgrade();
        let backend = service.clone();
        sacd.connect_activate(move |_, parameter| {
            let Some(id) = parameter
                .and_then(glib::Variant::get::<u64>)
                .map(ddb_plugin_api::EntryId)
            else {
                return;
            };
            let Some(parent) = owner.upgrade() else {
                return;
            };
            let state = player.snapshot();
            let Some(entry) = state
                .tabs
                .iter()
                .flat_map(|tab| tab.entries.iter())
                .find(|entry| entry.id == id)
            else {
                return;
            };
            let target = TrackActionTarget {
                entry: entry.id,
                key: entry.track.key.clone(),
            };
            let backend = backend.clone();
            glib::spawn_future_local(async move {
                crate::batch_three_ui::sacd_area(parent.upcast(), backend, Some(target)).await;
            });
        });
        window.add_action(&sacd);
        let parent = window.downgrade();
        crate::chrome::action(window, "context-shell-exec", move || {
            let Some(parent) = parent.upgrade() else {
                return;
            };
            let parent = parent.upcast::<gtk::Window>();
            let selection = captured();
            let service = service.clone();
            glib::spawn_future_local(async move {
                let targets = match selection {
                    Ok(selection) => selection.tracks,
                    Err(error) => {
                        release_ui::report(&parent, "ShellExec", error).await;
                        return;
                    }
                };
                let actions = match ask(service.clone(), BatchTwoRequest::DesktopLoad).await {
                    Ok(BatchTwoReply::Desktop(settings)) if !settings.shell_actions.is_empty() => {
                        settings.shell_actions
                    }
                    Ok(BatchTwoReply::Desktop(_)) => {
                        release_ui::report(
                            &parent,
                            "ShellExec",
                            "Add commands in Preferences → Desktop & Files → Desktop Integration."
                                .into(),
                        )
                        .await;
                        return;
                    }
                    Err(error) => {
                        release_ui::report(&parent, "ShellExec", error).await;
                        return;
                    }
                    _ => {
                        release_ui::report(
                            &parent,
                            "ShellExec",
                            "ShellExec commands were not returned.".into(),
                        )
                        .await;
                        return;
                    }
                };
                let chooser = crate::modal::Modal::new(&parent, "ShellExec", 460, 190);
                let labels = actions
                    .iter()
                    .map(|action| action.label.as_str())
                    .collect::<Vec<_>>();
                let dropdown = gtk::DropDown::from_strings(&labels);
                chooser
                    .content_area()
                    .append(&release_ui::selected_label(&format!(
                        "Run a configured command on {} selected track(s).",
                        targets.len()
                    )));
                chooser.content_area().append(&dropdown);
                chooser.add_button("Cancel", gtk::ResponseType::Cancel);
                chooser.add_button("Run", gtk::ResponseType::Accept);
                let confirmed = chooser.run_future().await == gtk::ResponseType::Accept;
                let action = actions.get(dropdown.selected() as usize);
                chooser.destroy();
                if let Some(action) = action.filter(|_| confirmed) {
                    run_shell_action(parent, service, action.clone(), targets).await;
                }
            });
        });
    }
}

pub(crate) async fn run_shell_action(
    parent: gtk::Window,
    service: Arc<dyn FileControl>,
    action: ShellAction,
    targets: Vec<TrackActionTarget>,
) {
    match release_ui::run_job(&parent, &action.label, service, |job| {
        ReleaseRequest::BatchTwo(BatchTwoRequest::RunShellAction {
            id: action.id,
            targets,
            job,
        })
    })
    .await
    {
        Ok(ReleaseReply::BatchTwo(BatchTwoReply::Done)) => {}
        Err(error) => release_ui::report(&parent, "ShellExec", error).await,
        _ => {
            release_ui::report(
                &parent,
                "ShellExec",
                "The command did not return a verified result.".into(),
            )
            .await
        }
    }
}
