use crate::files::{ask, FileControl, FileReply, FileRequest};
use ddb_core::{Control, SmartTabSnapshot};
use gtk::{glib, prelude::*};
use std::{cell::Cell, rc::Rc, sync::Arc};

pub(crate) fn install(
    window: &gtk::ApplicationWindow,
    player: Arc<dyn Control>,
    service: Arc<dyn FileControl>,
    notice: &gtk::Label,
) {
    let parent = window.downgrade();
    let front = service.clone();
    let feedback = notice.downgrade();
    crate::chrome::action(window, "new-smart-playlist", move || {
        if let Some(window) = parent.upgrade() {
            present(&window, front.clone(), feedback.clone(), None);
        }
    });

    let parent = window.downgrade();
    let front = service.clone();
    let feedback = notice.downgrade();
    crate::chrome::action(window, "edit-smart-playlist", move || {
        let Some(tab) = player.snapshot().active else {
            return;
        };
        let (front, parent, feedback) = (front.clone(), parent.clone(), feedback.clone());
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(front.clone(), FileRequest::SmartPlaylistEdit(tab)).await;
            match (reply, parent.upgrade()) {
                (Ok(FileReply::SmartPlaylistDraft(draft)), Some(window)) => {
                    present(&window, front, feedback, Some(draft));
                }
                (Err(error), _) => {
                    if let Some(notice) = feedback.upgrade() {
                        notice.set_label(&error);
                    }
                }
                _ => {}
            }
        });
    });

    let feedback = notice.downgrade();
    crate::chrome::action(window, "rescan-smart-library", move || {
        let (front, feedback) = (service.clone(), feedback.clone());
        if let Some(notice) = feedback.upgrade() {
            notice.set_label("Scanning the Media Library…");
        }
        glib::MainContext::default().spawn_local(async move {
            let result = ask(front, FileRequest::LibraryRescan).await;
            if let Some(notice) = feedback.upgrade() {
                match result {
                    Ok(FileReply::Done) => {
                        notice.set_label(
                            "Media Library scan finished. Smart Playlists update automatically.",
                        );
                    }
                    Err(error) => notice.set_label(&error),
                    _ => notice.set_label("Media Library scan did not complete."),
                }
            }
        });
    });
}

fn note(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .build()
}

fn present(
    parent: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    notice: glib::WeakRef<gtk::Label>,
    draft: Option<SmartTabSnapshot>,
) {
    let name = gtk::Entry::builder()
        .placeholder_text("Playlist name")
        .max_length(256)
        .hexpand(true)
        .build();
    let expression = gtk::Entry::builder()
        .placeholder_text("format IS \"PCM\" AND sample_rate >= 96000")
        .max_length(4096)
        .hexpand(true)
        .build();
    if let Some(draft) = &draft {
        name.set_text(draft.definition.name());
        expression.set_text(draft.definition.expression());
    }
    let summary = note("Preview to see what matches. No tracks will be played.");
    let sample = note("");
    let contents = gtk::Box::new(gtk::Orientation::Vertical, 7);
    contents.set_margin_start(12);
    contents.set_margin_end(12);
    contents.set_margin_top(12);
    contents.set_margin_bottom(12);
    for child in [
        note("Smart Playlists are read-only views that update when the Media Library changes.").upcast::<gtk::Widget>(),
        note("Name").upcast(),
        name.clone().upcast(),
        note("Query").upcast(),
        expression.clone().upcast(),
        note("Use AND between conditions. Examples: format IS \"DSD\", sample_rate >= 96000, genre HAS \"Jazz\", rating >= 4. Format and rate refer to the source, not the output. Rescan to include sources from older library caches.").upcast(),
        summary.clone().upcast(),
        sample.clone().upcast(),
    ] {
        contents.append(&child);
    }
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&contents)
        .build();

    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    footer.set_margin_top(8);
    footer.set_margin_bottom(8);
    footer.set_margin_end(10);
    footer.set_halign(gtk::Align::End);
    let close = gtk::Button::with_label("Close");
    let preview = gtk::Button::with_label("Preview");
    let apply = gtk::Button::with_label("Apply");
    apply.add_css_class("suggested-action");
    apply.set_sensitive(false);
    for button in [&close, &preview, &apply] {
        footer.append(button);
    }
    let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
    body.append(&scroll);
    body.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    body.append(&footer);
    let dialog = gtk::Window::builder()
        .title(if draft.is_some() {
            "Edit Smart Playlist"
        } else {
            "New Smart Playlist"
        })
        .transient_for(parent)
        .modal(true)
        .default_width(600)
        .default_height(433)
        .child(&body)
        .build();

    let ticket = Rc::new(Cell::new(None));
    let applying = Rc::new(Cell::new(false));
    for field in [&name, &expression] {
        let (ticket, apply, summary, sample) = (
            ticket.clone(),
            apply.downgrade(),
            summary.clone(),
            sample.clone(),
        );
        field.connect_changed(move |_| {
            ticket.set(None);
            if let Some(apply) = apply.upgrade() {
                apply.set_sensitive(false);
            }
            summary.set_label("Preview the edited query before applying.");
            sample.set_label("");
        });
    }
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak = dialog.downgrade();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gtk::gdk::Key::Escape {
            if let Some(dialog) = weak.upgrade() {
                dialog.close();
            }
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    dialog.add_controller(keys);
    {
        let applying = applying.clone();
        dialog.connect_close_request(move |_| {
            if applying.get() {
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
    }
    let weak = dialog.downgrade();
    close.connect_clicked(move |_| {
        if let Some(dialog) = weak.upgrade() {
            dialog.close();
        }
    });

    let target = draft.map(|draft| draft.token);
    {
        let (front, name, expression, summary, sample, apply, ticket, dialog) = (
            service.clone(),
            name.clone(),
            expression.clone(),
            summary.clone(),
            sample.clone(),
            apply.downgrade(),
            ticket.clone(),
            dialog.downgrade(),
        );
        preview.connect_clicked(move |button| {
            let request = FileRequest::SmartPlaylistPreview {
                target: target.clone(),
                name: name.text().into(),
                expression: expression.text().into(),
            };
            name.set_sensitive(false);
            expression.set_sensitive(false);
            button.set_sensitive(false);
            if let Some(apply) = apply.upgrade() {
                apply.set_sensitive(false);
            }
            ticket.set(None);
            summary.set_label("Checking the indexed tracks…");
            sample.set_label("");
            let (front, button, name, expression, summary, sample, apply, ticket, dialog) = (
                front.clone(), button.clone(), name.clone(), expression.clone(), summary.clone(),
                sample.clone(), apply.clone(), ticket.clone(), dialog.clone(),
            );
            glib::MainContext::default().spawn_local(async move {
                let reply = ask(front, request).await;
                if dialog.upgrade().is_none_or(|dialog| !dialog.is_visible()) {
                    return;
                }
                button.set_sensitive(true);
                name.set_sensitive(true);
                expression.set_sensitive(true);
                match reply {
                    Ok(FileReply::SmartPlaylistPreview(result)) => {
                        let mut description = format!("{} matching tracks.", result.matches);
                        if result.title_sample.len() < result.matches {
                            description.push_str(" Showing the first matches.");
                        }
                        if result.offline_roots != 0 {
                            description.push_str(" Some library folders are unavailable; cached tracks are included.");
                        }
                        summary.set_label(&description);
                        sample.set_label(&result.title_sample.join("\n"));
                        ticket.set(Some(result.ticket));
                        if let Some(apply) = apply.upgrade() {
                            apply.set_sensitive(true);
                        }
                    }
                    Err(reason) => summary.set_label(&reason),
                    _ => summary.set_label("The preview did not finish."),
                }
            });
        });
    }
    let weak = dialog.downgrade();
    apply.connect_clicked(move |button| {
        let Some(captured) = ticket.take() else {
            return;
        };
        applying.set(true);
        button.set_sensitive(false);
        close.set_sensitive(false);
        preview.set_sensitive(false);
        name.set_sensitive(false);
        expression.set_sensitive(false);
        summary.set_label("Applying the reviewed Smart Playlist…");
        let (front, close, preview, name, expression, summary, sample, weak, notice, applying) = (
            service.clone(),
            close.clone(),
            preview.clone(),
            name.clone(),
            expression.clone(),
            summary.clone(),
            sample.clone(),
            weak.clone(),
            notice.clone(),
            applying.clone(),
        );
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(front, FileRequest::SmartPlaylistApply { ticket: captured }).await;
            applying.set(false);
            if let Ok(FileReply::SmartPlaylistApplied { matches, .. }) = reply {
                if let Some(notice) = notice.upgrade() {
                    notice.set_label(&format!(
                        "Smart Playlist updated: {matches} matching tracks."
                    ));
                }
                if let Some(dialog) = weak.upgrade() {
                    dialog.close();
                }
                return;
            }
            close.set_sensitive(true);
            preview.set_sensitive(true);
            name.set_sensitive(true);
            expression.set_sensitive(true);
            sample.set_label("");
            summary.set_label(
                reply
                    .as_ref()
                    .err()
                    .map(String::as_str)
                    .unwrap_or("The Smart Playlist could not be applied."),
            );
        });
    });
    dialog.present();
}
