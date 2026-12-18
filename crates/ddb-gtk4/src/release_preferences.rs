//! UI for persisted Linux desktop, tags, and output policies.
use crate::{
    batch_two_ui,
    files::*,
    modal::Modal,
    release_ui::{report, request, selected_label},
};
use ddb_plugin_api::{CoverSearchSource, ScrobbleProvider, TrayScrollAction};
use gtk::{glib, prelude::*};
use std::{path::PathBuf, sync::Arc};

const COVER_CHOICES: [CoverSearchSource; 3] = [
    CoverSearchSource::Embedded,
    CoverSearchSource::Directory,
    CoverSearchSource::ParentDirectory,
];
const KIND: [Mp3TagKind; 3] = [Mp3TagKind::Id3v2, Mp3TagKind::ApeV2, Mp3TagKind::Id3v1];
const SCROLL: [TrayScrollAction; 3] = [
    TrayScrollAction::Volume,
    TrayScrollAction::Seek,
    TrayScrollAction::PreviousNext,
];

fn configure_dialog(
    parent: &gtk::Window,
    title: &str,
    width: i32,
    height: i32,
) -> (Modal, gtk::Box) {
    let dialog = Modal::new(parent, title, width, height);
    dialog.add_button("Close", gtk::ResponseType::Close);
    let form = gtk::Box::new(gtk::Orientation::Vertical, 8);
    form.set_margin_top(10);
    form.set_margin_bottom(10);
    form.set_margin_start(12);
    form.set_margin_end(12);
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&form)
        .build();
    dialog.content_area().append(&scroll);
    (dialog, form)
}

fn heading(form: &gtk::Box, text: &str) {
    let heading = selected_label(text);
    heading.add_css_class("heading");
    form.append(&heading);
}

fn toggle(form: &gtk::Box, label: &str, active: bool) -> gtk::CheckButton {
    let field = gtk::CheckButton::builder()
        .label(label)
        .active(active)
        .build();
    form.append(&field);
    field
}

fn choice<T: PartialEq>(
    form: &gtk::Box,
    labels: &[&str],
    options: &[T],
    initial: &T,
) -> gtk::DropDown {
    let result = gtk::DropDown::from_strings(labels);
    result.set_selected(options.iter().position(|v| v == initial).unwrap_or(0) as u32);
    form.append(&result);
    result
}

fn entry(form: &gtk::Box, label: &str, value: &str) -> gtk::Entry {
    form.append(&selected_label(label));
    let input = gtk::Entry::builder().text(value).hexpand(true).build();
    form.append(&input);
    input
}

fn append_response_button(parent: &gtk::Box, dialog: &Modal, label: &str, response: u16) {
    let button = gtk::Button::with_label(label);
    let weak = dialog.downgrade();
    button.connect_clicked(move |_| {
        if let Some(dialog) = weak.upgrade() {
            dialog.response(gtk::ResponseType::Other(response));
        }
    });
    parent.append(&button);
}

async fn shell_editor(parent: &gtk::Window, action: Option<&ShellAction>) -> Option<ShellAction> {
    let (dialog, form) = configure_dialog(parent, "ShellExec Command", 480, 380);
    dialog.add_button("Use Command", gtk::ResponseType::Accept);
    let label = entry(&form, "Menu label", action.map_or("", |a| a.label.as_str()));
    let path = entry(
        &form,
        "Absolute executable or trusted script path",
        &action
            .map(|a| a.executable.to_string_lossy())
            .unwrap_or_default(),
    );
    form.append(&selected_label(
        "Arguments (one Title Formatting template per line, no shell expansion)",
    ));
    let args = gtk::TextView::new();
    args.buffer()
        .set_text(&action.map_or_else(String::new, |a| a.argument_templates.join("\n")));
    form.append(
        &gtk::ScrolledWindow::builder()
            .min_content_height(100)
            .child(&args)
            .build(),
    );
    let selection = choice(
        &form,
        &["Run once per track", "Pass selected files as arguments"],
        &[
            ShellSelectionMode::PerFile,
            ShellSelectionMode::SingleArgumentList,
        ],
        &action.map_or(ShellSelectionMode::PerFile, |a| a.selection),
    );
    let reload = toggle(
        &form,
        "Reload metadata after command",
        action.is_some_and(|a| a.reload_metadata),
    );
    let status = selected_label("");
    form.append(&status);
    let result = loop {
        if dialog.run_future().await != gtk::ResponseType::Accept {
            break None;
        }
        let label = label.text().trim().to_owned();
        let executable = PathBuf::from(path.text().trim());
        if label.is_empty() || !executable.is_absolute() {
            status.set_text("Enter a menu label and an absolute executable path.");
            continue;
        }
        let buffer = args.buffer();
        let argument_templates = buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), false)
            .lines()
            .map(str::to_owned)
            .collect();
        break Some(ShellAction {
            id: action
                .map(|a| a.id.clone())
                .unwrap_or_else(|| glib::uuid_string_random().to_string()),
            label,
            executable,
            argument_templates,
            selection: if selection.selected() == 0 {
                ShellSelectionMode::PerFile
            } else {
                ShellSelectionMode::SingleArgumentList
            },
            reload_metadata: reload.is_active(),
        });
    };
    dialog.destroy();
    result
}

async fn credential(
    parent: &gtk::Window,
    service: Arc<dyn FileControl>,
    provider: ScrobbleProvider,
    label: &str,
    present: bool,
) -> Result<(), String> {
    let (dialog, form) = configure_dialog(parent, label, 400, 210);
    dialog.add_button("Save Credential", gtk::ResponseType::Accept);
    if present {
        dialog.add_button("Remove Credential", gtk::ResponseType::Other(1));
    }
    form.append(&selected_label(match provider {
        ScrobbleProvider::LastFm => "Enter API key:shared secret:session key (not your account password). Saved credentials cannot be displayed.",
        ScrobbleProvider::ListenBrainz => "Enter the ListenBrainz user token. Saved credentials cannot be displayed.",
    }));
    let input = gtk::PasswordEntry::builder().show_peek_icon(true).build();
    form.append(&input);
    let message = selected_label("");
    form.append(&message);
    let result = loop {
        let credential = match dialog.run_future().await {
            gtk::ResponseType::Accept => {
                let value = input.text().trim().to_owned();
                if value.is_empty() {
                    message.set_text("Enter a credential to save.");
                    continue;
                }
                Some(CredentialInput::new(value))
            }
            gtk::ResponseType::Other(1) => None,
            _ => break Ok(()),
        };
        match batch_two_ui::ask(
            service.clone(),
            BatchTwoRequest::ScrobbleCredential {
                provider,
                credential,
            },
        )
        .await
        {
            Ok(BatchTwoReply::Done | BatchTwoReply::Desktop(_)) => break Ok(()),
            Err(error) => message.set_text(&error),
            _ => message.set_text("The service did not confirm the credential change."),
        }
    };
    input.set_text("");
    dialog.destroy();
    result
}

fn scrobble_status(label: &gtk::Label, state: &ScrobbleStatus) {
    label.set_text(&format!(
        "Credential {} · {} pending{}",
        if state.has_credential {
            "saved"
        } else {
            "not saved"
        },
        state.pending,
        state
            .issue
            .as_ref()
            .map_or_else(String::new, |issue| format!(" · {issue}"))
    ));
}

async fn desktop(parent: gtk::Window, service: Arc<dyn FileControl>) {
    let mut settings = match batch_two_ui::ask(service.clone(), BatchTwoRequest::DesktopLoad).await
    {
        Ok(BatchTwoReply::Desktop(settings)) => settings,
        Err(error) => {
            report(&parent, "Desktop Integration", error).await;
            return;
        }
        _ => {
            report(
                &parent,
                "Desktop Integration",
                "Desktop settings were not returned.".into(),
            )
            .await;
            return;
        }
    };
    let (dialog, form) = configure_dialog(&parent, "Desktop Integration", 520, 600);
    let owner = dialog.window();
    dialog.add_button("Apply", gtk::ResponseType::Apply);
    heading(&form, "ShellExec");
    let action_model = gtk::StringList::new(&[]);
    let actions = gtk::DropDown::new(Some(action_model.clone()), None::<gtk::Expression>);
    form.append(&actions);
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    for (title, id) in [("Add…", 1), ("Edit…", 2), ("Remove", 3)] {
        append_response_button(&buttons, &dialog, title, id);
    }
    form.append(&buttons);
    heading(&form, "Scrobbling");
    let last_fm = toggle(&form, "Enable Last.fm", settings.last_fm.enabled);
    let last_status = selected_label("");
    form.append(&last_status);
    append_response_button(&form, &dialog, "Last.fm Credential…", 4);
    let listen = toggle(&form, "Enable ListenBrainz", settings.listen_brainz.enabled);
    let listen_status = selected_label("");
    form.append(&listen_status);
    append_response_button(&form, &dialog, "ListenBrainz Credential…", 5);
    heading(&form, "System tray");
    let tray = toggle(&form, "Close to tray", settings.close_to_tray);
    form.append(&selected_label("Tray scroll action"));
    let scroll = choice(
        &form,
        &["Volume", "Seek", "Previous or next track"],
        &SCROLL,
        &settings.tray_scroll,
    );
    heading(&form, "Screen lock");
    let lock = toggle(&form, "Pause when the screen locks", settings.pause_on_lock);
    let unlock = toggle(&form, "Resume on unlock", settings.resume_on_unlock);
    unlock.set_sensitive(lock.is_active());
    let affect_unlock = unlock.clone();
    lock.connect_toggled(move |lock| affect_unlock.set_sensitive(lock.is_active()));
    heading(&form, "Cover art priority (highest first)");
    let cover = settings.cover_priority.map(|kind| {
        choice(
            &form,
            &["Embedded", "Folder", "Parent folder"],
            &COVER_CHOICES,
            &kind,
        )
    });
    heading(&form, "Portable mode");
    form.append(&selected_label(
        &settings.portable_root.as_ref().map_or_else(
            || "Off · standard XDG directories".to_owned(),
            |root| format!("On · {}", root.display()),
        ),
    ));
    let feedback = selected_label("");
    form.append(&feedback);
    let mut refill = true;
    loop {
        if refill {
            let earlier = actions.selected();
            while action_model.n_items() > 0 {
                action_model.remove(0);
            }
            for action in &settings.shell_actions {
                action_model.append(&action.label);
            }
            actions.set_selected(if action_model.n_items() > 0 {
                earlier.min(action_model.n_items() - 1)
            } else {
                gtk::INVALID_LIST_POSITION
            });
            refill = false;
        }
        scrobble_status(&last_status, &settings.last_fm);
        scrobble_status(&listen_status, &settings.listen_brainz);
        let answer = dialog.run_future().await;
        let selected = (actions.selected() as usize).min(settings.shell_actions.len());
        match answer {
            gtk::ResponseType::Other(1) => {
                if let Some(action) = shell_editor(&owner, None).await {
                    settings.shell_actions.push(action);
                    refill = true;
                }
            }
            gtk::ResponseType::Other(2) if selected < settings.shell_actions.len() => {
                if let Some(action) =
                    shell_editor(&owner, settings.shell_actions.get(selected)).await
                {
                    settings.shell_actions[selected] = action;
                    refill = true;
                }
            }
            gtk::ResponseType::Other(3) if selected < settings.shell_actions.len() => {
                settings.shell_actions.remove(selected);
                refill = true;
            }
            gtk::ResponseType::Other(2 | 3) => {
                feedback.set_text("Choose a ShellExec command first.")
            }
            gtk::ResponseType::Other(id @ (4 | 5)) => {
                let (provider, name, present) = if id == 4 {
                    (
                        ScrobbleProvider::LastFm,
                        "Last.fm Credential",
                        settings.last_fm.has_credential,
                    )
                } else {
                    (
                        ScrobbleProvider::ListenBrainz,
                        "ListenBrainz Credential",
                        settings.listen_brainz.has_credential,
                    )
                };
                if let Err(error) =
                    credential(&owner, service.clone(), provider, name, present).await
                {
                    feedback.set_text(&error);
                }
                if let Ok(BatchTwoReply::Desktop(current)) =
                    batch_two_ui::ask(service.clone(), BatchTwoRequest::DesktopLoad).await
                {
                    settings.last_fm = current.last_fm;
                    settings.listen_brainz = current.listen_brainz;
                }
            }
            gtk::ResponseType::Apply => {
                let ordinals = cover.each_ref().map(|value| value.selected() as usize);
                if ordinals[0] == ordinals[1]
                    || ordinals[0] == ordinals[2]
                    || ordinals[1] == ordinals[2]
                {
                    feedback.set_text("Choose each cover source exactly once.");
                    continue;
                }
                settings.cover_priority = ordinals.map(|i| COVER_CHOICES[i]);
                settings.last_fm.enabled = last_fm.is_active();
                settings.listen_brainz.enabled = listen.is_active();
                settings.close_to_tray = tray.is_active();
                settings.pause_on_lock = lock.is_active();
                settings.resume_on_unlock = lock.is_active() && unlock.is_active();
                settings.tray_scroll = SCROLL[scroll.selected() as usize];
                match batch_two_ui::ask(
                    service.clone(),
                    BatchTwoRequest::DesktopSave(settings.clone()),
                )
                .await
                {
                    Ok(BatchTwoReply::Desktop(saved)) => {
                        settings = saved;
                        refill = true;
                        crate::artwork::invalidate_album_cover();
                        feedback.set_text("Desktop settings saved.");
                    }
                    Ok(BatchTwoReply::Done) => feedback.set_text("Desktop settings saved."),
                    Err(error) => feedback.set_text(&error),
                    _ => feedback.set_text("The service did not confirm the settings change."),
                }
            }
            _ => break,
        }
    }
    dialog.destroy();
}

async fn tags(parent: gtk::Window, service: Arc<dyn FileControl>) {
    let settings =
        match batch_two_ui::ask(service.clone(), BatchTwoRequest::Mp3TagPriorityLoad).await {
            Ok(BatchTwoReply::Mp3TagPriority(settings)) => settings,
            Err(error) => {
                report(&parent, "MP3 Tag Priority", error).await;
                return;
            }
            _ => {
                report(
                    &parent,
                    "MP3 Tag Priority",
                    "MP3 reader settings were not returned.".into(),
                )
                .await;
                return;
            }
        };
    let (dialog, form) = configure_dialog(&parent, "MP3 Tag Priority", 400, 260);
    dialog.add_button("Apply", gtk::ResponseType::Apply);
    form.append(&selected_label(
        "Tag reading order (highest priority first)",
    ));
    let order = settings
        .order
        .map(|kind| choice(&form, &["ID3v2", "APEv2", "ID3v1"], &KIND, &kind));
    let first_tag_only = toggle(
        &form,
        "Read only the first matching tag",
        settings.first_tag_only,
    );
    let message = selected_label("");
    form.append(&message);
    while dialog.run_future().await == gtk::ResponseType::Apply {
        let indices = order.each_ref().map(|field| field.selected() as usize);
        if indices[0] == indices[1] || indices[0] == indices[2] || indices[1] == indices[2] {
            message.set_text("Choose each tag format exactly once.");
            continue;
        }
        let request = Mp3TagPriority {
            order: indices.map(|i| KIND[i]),
            first_tag_only: first_tag_only.is_active(),
        };
        match batch_two_ui::ask(
            service.clone(),
            BatchTwoRequest::Mp3TagPrioritySave(request),
        )
        .await
        {
            Ok(BatchTwoReply::Mp3TagPriority(_) | BatchTwoReply::Done) => break,
            Err(error) => message.set_text(&error),
            _ => message.set_text("The settings change was not confirmed."),
        }
    }
    dialog.destroy();
}

async fn soundfont(parent: gtk::Window, service: Arc<dyn FileControl>) {
    let state = match request(service.clone(), ReleaseRequest::DecodersLoad).await {
        Ok(ReleaseReply::Decoders(value)) => value,
        Err(error) => {
            report(&parent, "MIDI SoundFont", error).await;
            return;
        }
        _ => {
            report(
                &parent,
                "MIDI SoundFont",
                "Decoder settings were not returned.".into(),
            )
            .await;
            return;
        }
    };
    let (dialog, form) = configure_dialog(&parent, "MIDI SoundFont", 460, 220);
    let owner = dialog.window();
    dialog.add_button("Choose SoundFont…", gtk::ResponseType::Accept);
    if state.soundfont.is_some() {
        dialog.add_button("Use System Default", gtk::ResponseType::Other(1));
    }
    form.append(&selected_label(&state.soundfont.as_ref().map_or_else(
        || "Using system SoundFont search".to_owned(),
        |path| path.display().to_string(),
    )));
    let message = selected_label("");
    form.append(&message);
    loop {
        let path = match dialog.run_future().await {
            gtk::ResponseType::Accept => {
                let filter = gtk::FileFilter::new();
                filter.add_suffix("sf2");
                let chooser = gtk::FileDialog::builder()
                    .title("Choose a MIDI SoundFont")
                    .modal(true)
                    .default_filter(&filter)
                    .build();
                let Ok(file) = chooser.open_future(Some(&owner)).await else {
                    continue;
                };
                let Some(path) = file.path() else {
                    message.set_text("Choose a local SoundFont file.");
                    continue;
                };
                Some(path)
            }
            gtk::ResponseType::Other(1) => None,
            _ => break,
        };
        match request(service.clone(), ReleaseRequest::SoundFontSave(path)).await {
            Ok(ReleaseReply::Done | ReleaseReply::Decoders(_)) => break,
            Err(error) => message.set_text(&error),
            _ => message.set_text("The service did not confirm the SoundFont change."),
        }
    }
    dialog.destroy();
}

async fn output(parent: gtk::Window, service: Arc<dyn FileControl>) {
    let (policy, mut rack) = match (
        batch_two_ui::ask(service.clone(), BatchTwoRequest::OutputLoad).await,
        request(service.clone(), ReleaseRequest::DspRackLoad).await,
    ) {
        (Ok(BatchTwoReply::Output(policy)), Ok(ReleaseReply::DspRack(rack))) => (policy, rack),
        (Err(error), _) | (_, Err(error)) => {
            report(&parent, "Audio Buffer and Recovery", error).await;
            return;
        }
        _ => {
            report(
                &parent,
                "Audio Buffer and Recovery",
                "Audio settings were not returned.".into(),
            )
            .await;
            return;
        }
    };
    let (dialog, form) = configure_dialog(&parent, "Audio Buffer and Recovery", 480, 420);
    dialog.add_button("Apply", gtk::ResponseType::Apply);
    let spin = |label: &str, value: Option<u32>| {
        form.append(&selected_label(label));
        let field = gtk::SpinButton::with_range(0.0, 10_000.0, 1.0);
        field.set_value(f64::from(value.unwrap_or(0)));
        form.append(&field);
        field
    };
    let buffer = spin("Buffer (ms, 0 = backend default)", rack.buffering.buffer_ms);
    let prebuffer = spin(
        "Prebuffer (ms, 0 = backend default)",
        rack.buffering.prebuffer_ms,
    );
    let f32 = toggle(
        &form,
        "Force float PCM before software volume",
        rack.buffering.force_f32_before_soft_volume,
    );
    let fallback = toggle(
        &form,
        "Allow automatic fallback for ordinary PCM",
        policy.auto_fallback,
    );
    let hardware = toggle(
        &form,
        "Use hardware ALSA device only",
        policy.hardware_alsa_only,
    );
    let reopen = toggle(
        &form,
        "Reopen ALSA on sample rate change",
        policy.reopen_alsa_on_rate_change,
    );
    let resample = toggle(&form, "Allow ALSA resampling", policy.alsa_resampling);
    let message = selected_label("");
    form.append(&message);
    while dialog.run_future().await == gtk::ResponseType::Apply {
        let value = |widget: &gtk::SpinButton| {
            (widget.value_as_int() > 0).then(|| widget.value_as_int() as u32)
        };
        rack.buffering.buffer_ms = value(&buffer);
        rack.buffering.prebuffer_ms = value(&prebuffer);
        rack.buffering.force_f32_before_soft_volume = f32.is_active();
        match request(service.clone(), ReleaseRequest::DspRackSave(rack.clone())).await {
            Ok(ReleaseReply::DspRack(saved)) => rack = saved,
            Err(error) => {
                message.set_text(&error);
                continue;
            }
            _ => {
                message.set_text("The buffer settings were not confirmed.");
                continue;
            }
        }
        let request = ddb_plugin_api::OutputRecoveryPolicy {
            auto_fallback: fallback.is_active(),
            hardware_alsa_only: hardware.is_active(),
            reopen_alsa_on_rate_change: reopen.is_active(),
            alsa_resampling: resample.is_active(),
        };
        match batch_two_ui::ask(service.clone(), BatchTwoRequest::OutputSave(request)).await {
            Ok(BatchTwoReply::Output(_) | BatchTwoReply::Done) => break,
            Err(error) => {
                message.set_text(&format!("Buffer saved. Output recovery not saved: {error}"))
            }
            _ => message.set_text("Buffer saved. Output recovery was not confirmed."),
        }
    }
    dialog.destroy();
}

pub(crate) fn panel(parent: &gtk::Window, service: Arc<dyn FileControl>) -> gtk::Box {
    let page = crate::preferences::page();
    let (group, card) = crate::preferences::pref_card(
        "Desktop & File Settings",
        Some("System tray, cover art, tags, MIDI, audio buffers and formatting"),
    );
    let entries = [
        (
            "preferences-other-symbolic",
            "Desktop Integration…",
            "System tray behavior, scroll action and cover art lookup",
        ),
        (
            "document-properties-symbolic",
            "MP3 Tag Priority…",
            "Preferred ID3v2, APEv2 and ID3v1 tag parsing order",
        ),
        (
            "audio-x-generic-symbolic",
            "MIDI SoundFont…",
            "Configure SF2 soundbank for MIDI synthesis",
        ),
        (
            "network-cellular-signal-excellent-symbolic",
            "Audio Buffer and Recovery…",
            "Playback buffer sizing and stream error recovery",
        ),
        (
            "view-list-symbolic",
            "Playlist Formatting…",
            "Title formatting templates and custom grouping expressions",
        ),
        (
            "media-optical-symbolic",
            "SACD Area Preference…",
            "Choose stereo or multichannel SACD ISO playback area",
        ),
    ];
    for (index, (icon, title, subtitle)) in entries.into_iter().enumerate() {
        if index > 0 {
            card.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        }
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        row.set_valign(gtk::Align::Center);
        let img = gtk::Image::from_icon_name(icon);
        img.set_valign(gtk::Align::Center);
        let text_col = gtk::Box::new(gtk::Orientation::Vertical, 1);
        text_col.set_valign(gtk::Align::Center);
        text_col.set_hexpand(true);
        let title_lbl = gtk::Label::builder()
            .label(title)
            .xalign(0.0)
            .valign(gtk::Align::Center)
            .build();
        let sub_lbl = crate::preferences::note(subtitle);
        text_col.append(&title_lbl);
        text_col.append(&sub_lbl);
        let arrow = gtk::Image::from_icon_name("go-next-symbolic");
        arrow.set_valign(gtk::Align::Center);
        arrow.add_css_class("dim-label");
        row.append(&img);
        row.append(&text_col);
        row.append(&arrow);
        let button = gtk::Button::builder().child(&row).build();
        button.add_css_class("flat");
        button.add_css_class("ddb-action-row");
        let parent = parent.downgrade();
        let service = service.clone();
        button.connect_clicked(move |button| {
            let Some(parent) = parent.upgrade() else {
                return;
            };
            let (button, service) = (button.clone(), service.clone());
            button.set_sensitive(false);
            glib::spawn_future_local(async move {
                match index {
                    0 => desktop(parent, service).await,
                    1 => tags(parent, service).await,
                    2 => soundfont(parent, service).await,
                    3 => output(parent, service).await,
                    4 => crate::presentation::edit(parent, service).await,
                    _ => crate::batch_three_ui::sacd_area(parent, service, None).await,
                }
                button.set_sensitive(true);
            });
        });
        card.append(&button);
    }
    page.append(&group);
    page
}
