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
    let notice = notice.downgrade();
    glib::spawn_future_local(async move {
        let outcome = import(service, target, paths, disposition).await;
        let Some(notice) = notice.upgrade() else {
            return;
        };
        match outcome {
            Ok(_) => notice.set_text(""),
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
            if !empty {
                return;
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
    let list = gtk::ListBox::new();
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&list)
        .build();
    let weak = list.downgrade();
    let live = player.clone();
    let mut previous = Vec::new();
    let mut version = None;
    glib::timeout_add_local(std::time::Duration::from_millis(120), move || {
        let Some(list) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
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
                    tab.title.clone(),
                    tab.entries.len(),
                    state.active == Some(tab.id),
                )
            })
            .collect::<Vec<_>>();
        if current == previous {
            return glib::ControlFlow::Continue;
        }
        while let Some(child) = list.first_child() {
            list.remove(&child);
        }
        for (id, label, len, active) in &current {
            let button = gtk::Button::builder()
                .label(format!("{label} ({len})"))
                .has_frame(false)
                .build();
            if *active {
                button.add_css_class("accent");
            }
            let (id, player) = (*id, live.clone());
            button.connect_clicked(move |_| {
                let state = player.snapshot();
                if let Some(tab) = state.tabs.iter().find(|tab| tab.id == id) {
                    let _ = player.try_command(ddb_core::Command::Select {
                        tab: id,
                        entries: tab.selected.to_vec(),
                    });
                }
            });
            list.append(&button);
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
                    let id = action.id.clone();
                    let result = release_ui::run_job(&parent, &action.label, service, |job| {
                        ReleaseRequest::BatchTwo(BatchTwoRequest::RunShellAction {
                            id,
                            targets,
                            job,
                        })
                    })
                    .await;
                    match result {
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
            });
        });
    }
}
