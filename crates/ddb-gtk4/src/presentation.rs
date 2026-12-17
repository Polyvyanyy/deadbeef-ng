//! Durable status-bar expression and named playlist grouping templates.
use crate::{
    batch_two_ui,
    files::{BatchTwoReply, BatchTwoRequest, FileControl, PlaylistPresentation},
    modal::Modal,
    release_ui::{report, selected_label},
};
use ddb_core::{
    tf::{Context, Program},
    PlaybackStatus, Snapshot,
};
use gtk::{glib, prelude::*};
use std::{cell::RefCell, rc::Rc, sync::Arc};

#[derive(Clone, Default)]
pub(crate) struct Runtime(Rc<RefCell<Option<Program>>>);

impl Runtime {
    pub fn install(window: &gtk::ApplicationWindow, service: Arc<dyn FileControl>) -> Self {
        let runtime = Self::default();
        let route = runtime.clone();
        let load = Rc::new(move || {
            let (runtime, service) = (route.clone(), service.clone());
            glib::spawn_future_local(async move {
                if let Ok(BatchTwoReply::PlaylistPresentation(value)) =
                    batch_two_ui::ask(service, BatchTwoRequest::PlaylistPresentationLoad).await
                {
                    runtime.0.replace(
                        value
                            .status_bar_format
                            .and_then(|source| Program::compile(&source).ok()),
                    );
                }
            });
        });
        load();
        crate::chrome::action(window, "reload-playlist-presentation", move || load());
        runtime
    }

    pub fn text(&self, state: &Snapshot) -> Option<String> {
        let state_program = self.0.borrow();
        let program = state_program.as_ref()?;
        let head = state.playhead;
        let tab = state.tabs.iter().find(|tab| Some(tab.id) == state.active);
        let active = head.entry.is_some() && head.status != PlaybackStatus::Stopped;
        let context = Context {
            track: state.playing.as_deref(),
            playlist: tab.map(|tab| tab.title.as_str()),
            list_total: tab.map(|tab| tab.entries.len()),
            queue_total: state.queue.len(),
            position_frames: active.then_some(head.position_frames),
            playback_bitrate: head.source_file_kbps,
            rate: head.rate_hz,
            channels: head.source_format.map(|format| format.channels),
            playing: active && head.status != PlaybackStatus::Paused,
            paused: active && head.status == PlaybackStatus::Paused,
            random_seed: head.epoch,
            ..Context::default()
        };
        let rendered = program.render(&context).ok()?.text;
        let text: String = rendered
            .chars()
            .filter(|ch| !ch.is_control())
            .take(256)
            .collect();
        (!text.trim().is_empty()).then_some(text)
    }
}

async fn load(service: Arc<dyn FileControl>) -> Result<PlaylistPresentation, String> {
    match batch_two_ui::ask(service, BatchTwoRequest::PlaylistPresentationLoad).await? {
        BatchTwoReply::PlaylistPresentation(value) => Ok(value),
        _ => Err("Playlist formatting settings were not returned.".into()),
    }
}

pub(crate) async fn edit(parent: gtk::Window, service: Arc<dyn FileControl>) {
    let mut saved = match load(service.clone()).await {
        Ok(prefs) => prefs,
        Err(error) => {
            report(&parent, "Playlist Formatting", error).await;
            return;
        }
    };
    let dialog = Modal::new(&parent, "Playlist Formatting", 620, 390);
    dialog.add_button("Close", gtk::ResponseType::Close);
    dialog.add_button("Save Settings", gtk::ResponseType::Apply);
    let area = dialog.content_area();
    area.set_margin_top(12);
    area.set_margin_start(12);
    area.set_margin_end(12);
    area.append(&selected_label(
        "Status bar Title Formatting expression (empty uses the default)",
    ));
    let status_format = gtk::Entry::builder()
        .text(saved.status_bar_format.as_deref().unwrap_or_default())
        .max_length(1024)
        .build();
    area.append(&status_format);
    area.append(&selected_label("Named grouping templates"));
    let model = gtk::StringList::new(&[]);
    let list = gtk::DropDown::new(Some(model.clone()), None::<gtk::Expression>);
    area.append(&list);
    let name = gtk::Entry::builder()
        .placeholder_text("Grouping name")
        .max_length(128)
        .build();
    let pattern = gtk::Entry::builder()
        .placeholder_text("Grouping Title Formatting expression")
        .max_length(2048)
        .build();
    area.append(&name);
    area.append(&pattern);
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    for (label, id) in [
        ("New / Clear Fields", 1),
        ("Add or Update Template", 2),
        ("Remove Selected", 3),
    ] {
        let button = gtk::Button::with_label(label);
        let weak = dialog.downgrade();
        button.connect_clicked(move |_| {
            if let Some(dialog) = weak.upgrade() {
                dialog.response(gtk::ResponseType::Other(id));
            }
        });
        buttons.append(&button);
    }
    area.append(&buttons);
    let message = selected_label("");
    area.append(&message);
    let draft = Rc::new(RefCell::new(saved.named_groups));
    let values = draft.clone();
    let (selection_name, selection_pattern) = (name.clone(), pattern.clone());
    list.connect_selected_notify(move |list| {
        if let Some((name, expression)) = values.borrow().get(list.selected() as usize) {
            selection_name.set_text(name);
            selection_pattern.set_text(expression);
        }
    });
    let refill = |selected| {
        while model.n_items() != 0 {
            model.remove(0);
        }
        let labels = draft
            .borrow()
            .iter()
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        for label in labels {
            model.append(&label);
        }
        list.set_selected(selected);
    };
    refill(gtk::INVALID_LIST_POSITION);
    loop {
        match dialog.run_future().await {
            gtk::ResponseType::Other(1) => {
                list.set_selected(gtk::INVALID_LIST_POSITION);
                name.set_text("");
                pattern.set_text("");
                name.grab_focus();
            }
            gtk::ResponseType::Other(2) => {
                let (label, expression) = (
                    name.text().trim().to_owned(),
                    pattern.text().trim().to_owned(),
                );
                if label.is_empty()
                    || expression.is_empty()
                    || Program::compile(&expression).is_err()
                {
                    message.set_text("Enter a name and a valid Title Formatting expression.");
                    continue;
                }
                let mut groups = draft.borrow_mut();
                let selected = list.selected() as usize;
                let editing = (selected < groups.len()).then_some(selected);
                if groups.iter().enumerate().any(|(index, (existing, _))| {
                    existing.eq_ignore_ascii_case(&label) && Some(index) != editing
                }) {
                    message.set_text("That grouping name is already in use.");
                    continue;
                }
                let selected = editing.unwrap_or(groups.len());
                if let Some(edit) = editing {
                    groups[edit] = (label, expression);
                } else {
                    groups.push((label, expression));
                }
                drop(groups);
                refill(selected as u32);
                message.set_text("Template draft updated. Save Settings to keep it.");
            }
            gtk::ResponseType::Other(3) => {
                let selected = list.selected() as usize;
                if selected < draft.borrow().len() {
                    draft.borrow_mut().remove(selected);
                    refill(gtk::INVALID_LIST_POSITION);
                    name.set_text("");
                    pattern.set_text("");
                    message
                        .set_text("Template removed from draft. Save Settings to keep the change.");
                }
            }
            gtk::ResponseType::Apply => {
                let format = status_format.text().trim().to_owned();
                if !format.is_empty() && Program::compile(&format).is_err() {
                    message.set_text("The status bar expression is not valid Title Formatting.");
                    continue;
                }
                saved = PlaylistPresentation {
                    named_groups: draft.borrow().clone(),
                    status_bar_format: (!format.is_empty()).then_some(format),
                };
                match batch_two_ui::ask(
                    service.clone(),
                    BatchTwoRequest::PlaylistPresentationSave(saved),
                )
                .await
                {
                    Ok(BatchTwoReply::PlaylistPresentation(_)) => {
                        let app_window = parent.transient_for().unwrap_or_else(|| parent.clone());
                        let _ =
                            app_window.activate_action("win.reload-playlist-presentation", None);
                        break;
                    }
                    Err(error) => message.set_text(&error),
                    _ => message.set_text("The service did not confirm the formatting settings."),
                }
            }
            _ => break,
        }
    }
    dialog.destroy();
}

pub(crate) fn activate_group(
    parent: gtk::Window,
    service: Arc<dyn FileControl>,
    apply: impl FnOnce(String) + 'static,
) {
    glib::spawn_future_local(async move {
        let settings = match load(service).await {
            Ok(settings) => settings,
            Err(error) => {
                report(&parent, "Grouping Templates", error).await;
                return;
            }
        };
        if settings.named_groups.is_empty() {
            report(
                &parent,
                "Grouping Templates",
                "Add a template in Preferences → Desktop & Files → Playlist Formatting.".into(),
            )
            .await;
            return;
        }
        let dialog = Modal::new(&parent, "Apply Grouping Template", 420, 160);
        dialog.add_button("Cancel", gtk::ResponseType::Cancel);
        dialog.add_button("Apply", gtk::ResponseType::Apply);
        let list = gtk::DropDown::from_strings(
            &settings
                .named_groups
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
        );
        dialog.content_area().append(&list);
        let result = dialog.run_future().await;
        dialog.destroy();
        if result == gtk::ResponseType::Apply {
            if let Some((_, expression)) = settings.named_groups.get(list.selected() as usize) {
                apply(expression.clone());
            }
        }
    });
}
