use crate::files::{ask, CueDiscoverySettings, FileControl, FileReply, FileRequest};
use ddb_core::CuePreference;
use gtk::{glib, prelude::*};
use std::sync::Arc;

const POLICIES: [CuePreference; 5] = [
    CuePreference::ExternalFirst,
    CuePreference::EmbeddedFirst,
    CuePreference::ExternalOnly,
    CuePreference::EmbeddedOnly,
    CuePreference::Never,
];

fn label(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .wrap(true)
        .xalign(0.0)
        .build()
}

fn patterns(editor: &gtk::TextView) -> Vec<String> {
    let buffer = editor.buffer();
    let (start, end) = buffer.bounds();
    buffer
        .text(&start, &end, true)
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn editor(body: &gtk::Box, name: &str, values: &[String]) -> gtk::TextView {
    body.append(&label(name));
    let input = gtk::TextView::builder()
        .monospace(true)
        .accepts_tab(false)
        .wrap_mode(gtk::WrapMode::WordChar)
        .left_margin(6)
        .right_margin(6)
        .top_margin(6)
        .bottom_margin(6)
        .build();
    input.update_property(&[gtk::accessible::Property::Label(name)]);
    input.buffer().set_text(&values.join("\n"));
    let scroll = gtk::ScrolledWindow::builder()
        .child(&input)
        .min_content_height(68)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .build();
    let frame = gtk::Frame::builder().child(&scroll).build();
    body.append(&frame);
    input
}

pub fn show(parent: &gtk::Window, service: Arc<dyn FileControl>) {
    let sheet = crate::overlay_dialog::Sheet::new(parent, "CUE Import Settings", 580, 400, false);
    let outer = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let body = gtk::Box::new(gtk::Orientation::Vertical, 10);
    body.set_margin_top(12);
    body.set_margin_bottom(12);
    body.set_margin_start(12);
    body.set_margin_end(12);
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&body)
        .build();
    outer.append(&scroll);
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    footer.add_css_class("ddb-prefs-footer");
    let message = label("Loading CUE preferences…");
    message.set_hexpand(true);
    let close = gtk::Button::with_label("Close");
    close.add_css_class("ddb-pill-btn");
    let save = gtk::Button::with_label("Apply");
    save.add_css_class("suggested-action");
    save.add_css_class("ddb-pill-primary");
    save.set_sensitive(false);
    footer.append(&message);
    footer.append(&close);
    footer.append(&save);
    outer.append(&footer);
    sheet.set_child(Some(&outer));

    let weak_sheet = sheet.downgrade();
    close.connect_clicked(move |_| {
        if let Some(sheet) = weak_sheet.upgrade() {
            sheet.close();
        }
    });
    let weak_sheet = sheet.downgrade();
    sheet.on_escape(move || {
        if let Some(sheet) = weak_sheet.upgrade() {
            sheet.close();
        }
    });
    let weak = sheet.downgrade();
    glib::MainContext::default().spawn_local(async move {
        let result = ask(service.clone(), FileRequest::CueDiscoveryLoad).await;
        if weak.upgrade().is_none() {
            return;
        }
        let settings = match result {
            Ok(FileReply::CueDiscovery(value)) => value,
            other => {
                message.set_label(other.err().as_deref().unwrap_or("CUE preferences could not be loaded."));
                return;
            }
        };
        body.append(&label("These settings affect future imports and media-library scans, not existing playlist rows. Explicitly opened CUE sheets do not use the discovery filters."));
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.append(&label("Automatic discovery"));
        let policy = gtk::DropDown::from_strings(&[
            "Prefer external sheets",
            "Prefer embedded sheets",
            "External sheets only",
            "Embedded sheets only",
            "Do not discover CUE sheets",
        ]);
        let selected = POLICIES.iter().position(|value| *value == settings.policy).unwrap_or(0);
        policy.set_selected(selected as u32);
        policy.update_property(&[gtk::accessible::Property::Label("Automatic CUE discovery")]);
        row.append(&policy);
        body.append(&row);
        let pairing = gtk::CheckButton::with_label("Automatically find matching external CUE sheets");
        pairing.set_active(settings.auto_pair);
        body.append(&pairing);
        body.append(&label("Enter one filename pattern per line. Use * or ?. An allow match takes precedence; when the allow list is nonempty, only its matches are discovered."));
        let allow = editor(&body, "Allowed CUE filenames", &settings.allow);
        let deny = editor(&body, "Excluded CUE filenames", &settings.deny);
        message.set_label("");
        save.set_sensitive(true);

        let save_weak = save.downgrade();
        save.connect_clicked(move |_| {
            let Some(&policy) = POLICIES.get(policy.selected() as usize) else {
                return;
            };
            let Some(save) = save_weak.upgrade() else {
                return;
            };
            let request = CueDiscoverySettings {
                policy,
                auto_pair: pairing.is_active(),
                allow: patterns(&allow),
                deny: patterns(&deny),
            };
            save.set_sensitive(false);
            message.set_label("Saving…");
            let save_weak = save.downgrade();
            let service = service.clone();
            let message = message.downgrade();
            glib::MainContext::default().spawn_local(async move {
                let result = ask(service, FileRequest::CueDiscoverySave(request)).await;
                let (Some(save), Some(message)) = (save_weak.upgrade(), message.upgrade()) else {
                    return;
                };
                save.set_sensitive(true);
                match result {
                    Ok(FileReply::Done) => message.set_label("Saved for future imports and library scans."),
                    other => message.set_label(other.err().as_deref().unwrap_or("CUE preferences could not be saved.")),
                }
            });
        });
    });
    sheet.present();
}
