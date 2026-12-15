use crate::files::{
    ask, CueReloadCharset, CueReloadSummary, FileControl, FileReply, FileRequest, TrackActionTarget,
};
use gtk::{glib, prelude::*};
use std::{cell::Cell, rc::Rc, sync::Arc};

const ENCODINGS: [CueReloadCharset; 6] = [
    CueReloadCharset::Saved,
    CueReloadCharset::Auto,
    CueReloadCharset::Utf8,
    CueReloadCharset::Windows1251,
    CueReloadCharset::Windows1252,
    CueReloadCharset::ShiftJis,
];

pub struct ReloadPane {
    pub widget: gtk::Box,
    encoding: gtk::DropDown,
    preview: gtk::Button,
    apply: gtk::Button,
    remember: gtk::Button,
    status: gtk::Label,
    details: gtk::Label,
    ticket: Cell<Option<u64>>,
    encoding_ticket: Cell<Option<u64>>,
    closed: Cell<bool>,
    service: Arc<dyn FileControl>,
}

fn label(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .wrap(true)
        .xalign(0.0)
        .build()
}

fn describe(summary: &CueReloadSummary) -> String {
    let range = |(start, end): (u64, Option<u64>)| {
        let end = end.map_or_else(|| "end of file".into(), |value| value.to_string());
        format!("frame {start} to {end} (end excluded)")
    };
    format!(
        "Sheet: {}\nEncoding: {}\nCurrent: {} ({})\nProposed: {} ({})\nAuthored PREGAP: {} frames",
        summary.sheet,
        summary.charset.as_deref().unwrap_or("Automatic detection"),
        summary.before_title,
        range(summary.before_range),
        summary.after_title,
        range(summary.after_range),
        summary.pregap_frames,
    )
}

fn discard(service: Arc<dyn FileControl>, ticket: u64) {
    glib::MainContext::default().spawn_local(async move {
        let _ = ask(service, FileRequest::DiscardCueReload { ticket }).await;
    });
}

impl ReloadPane {
    pub fn new(service: Arc<dyn FileControl>, target: TrackActionTarget) -> Rc<Self> {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 10);
        widget.set_margin_top(12);
        widget.set_margin_bottom(12);
        widget.set_margin_start(12);
        widget.set_margin_end(12);
        widget.append(&label(
            "Preview changes from the external CUE sheet. Apply Reload changes the playlist only. Save Encoding changes future imports without editing the sheet or audio.",
        ));
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.append(&label("Encoding for this reload"));
        let encoding = gtk::DropDown::from_strings(&[
            "Use saved setting",
            "Automatic detection",
            "UTF-8",
            "Windows-1251",
            "Windows-1252",
            "Shift JIS",
        ]);
        encoding.update_property(&[gtk::accessible::Property::Label(
            "CUE encoding for this reload",
        )]);
        row.append(&encoding);
        widget.append(&row);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let preview = gtk::Button::with_label("Preview Reload");
        let apply = gtk::Button::with_label("Apply Reload");
        apply.set_sensitive(false);
        let remember = gtk::Button::with_label("Save Encoding for This Sheet");
        remember.set_sensitive(false);
        actions.append(&preview);
        actions.append(&apply);
        actions.append(&remember);
        widget.append(&actions);

        let status = label("");
        let details = label("");
        details.set_selectable(true);
        widget.append(&status);
        widget.append(&details);
        let pane = Rc::new(Self {
            widget,
            encoding,
            preview,
            apply,
            remember,
            status,
            details,
            ticket: Cell::new(None),
            encoding_ticket: Cell::new(None),
            closed: Cell::new(false),
            service,
        });

        let weak = Rc::downgrade(&pane);
        pane.encoding.connect_selected_notify(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.clear();
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.preview.connect_clicked(move |_| {
            let Some(pane) = weak.upgrade() else {
                return;
            };
            let Some(&charset) = ENCODINGS.get(pane.encoding.selected() as usize) else {
                return;
            };
            pane.clear();
            pane.busy(true);
            pane.status.set_label("Reading CUE sheet…");
            let weak = Rc::downgrade(&pane);
            let service = pane.service.clone();
            let target = target.clone();
            glib::MainContext::default().spawn_local(async move {
                let result = ask(
                    service.clone(),
                    FileRequest::PreviewCueReload { target, charset },
                )
                .await;
                let pane = weak.upgrade().filter(|pane| !pane.closed.get());
                match (pane, result) {
                    (None, Ok(FileReply::CueReloadPreview(summary))) => {
                        discard(service, summary.ticket)
                    }
                    (Some(pane), Ok(FileReply::CueReloadPreview(summary))) => {
                        pane.details.set_label(&describe(&summary));
                        if summary.can_remember_encoding {
                            pane.encoding_ticket.set(Some(summary.ticket));
                        }
                        if summary.changed {
                            pane.ticket.set(Some(summary.ticket));
                            pane.status
                                .set_label("Preview only. No playlist changes yet.");
                        } else {
                            if !summary.can_remember_encoding {
                                discard(service, summary.ticket);
                            }
                            pane.status
                                .set_label("This playlist track already matches the sheet.");
                        }
                        pane.busy(false);
                    }
                    (Some(pane), result) => {
                        pane.busy(false);
                        pane.status.set_label(
                            result
                                .err()
                                .as_deref()
                                .unwrap_or("No reload preview was returned."),
                        );
                    }
                    (None, _) => {}
                }
            });
        });
        let weak = Rc::downgrade(&pane);
        pane.apply.connect_clicked(move |_| {
            let Some(pane) = weak.upgrade() else {
                return;
            };
            let Some(ticket) = pane.ticket.take() else {
                return;
            };
            pane.busy(true);
            pane.status
                .set_label("Checking the preview before applying…");
            let weak = Rc::downgrade(&pane);
            let service = pane.service.clone();
            glib::MainContext::default().spawn_local(async move {
                let result = ask(service.clone(), FileRequest::ApplyCueReload { ticket }).await;
                if result.is_err() {
                    discard(service, ticket);
                }
                let Some(pane) = weak.upgrade().filter(|pane| !pane.closed.get()) else {
                    return;
                };
                if result.is_err() {
                    pane.clear();
                }
                pane.busy(false);
                if let Ok(FileReply::CueReloaded { rows: 1 }) = result {
                    pane.status.set_label(
                        "Updated one playlist track. Reopen Track Properties to see the new tags.",
                    );
                } else if let Ok(FileReply::CueReloaded { rows: 0 }) = result {
                    pane.status.set_label("No playlist changes were needed.");
                } else {
                    pane.status.set_label(
                        result
                            .err()
                            .as_deref()
                            .unwrap_or("No reload result was returned."),
                    );
                }
            });
        });
        let weak = Rc::downgrade(&pane);
        pane.remember.connect_clicked(move |_| {
            let Some(pane) = weak.upgrade() else {
                return;
            };
            let Some(ticket) = pane.encoding_ticket.take() else {
                return;
            };
            let was_auto = ENCODINGS.get(pane.encoding.selected() as usize)
                == Some(&CueReloadCharset::Auto);
            pane.busy(true);
            pane.status.set_label("Saving the encoding preference…");
            let service = pane.service.clone();
            let weak = Rc::downgrade(&pane);
            glib::MainContext::default().spawn_local(async move {
                let result = ask(service, FileRequest::SaveCueSheetEncoding { ticket }).await;
                let Some(pane) = weak.upgrade().filter(|pane| !pane.closed.get()) else {
                    return;
                };
                pane.busy(false);
                match result {
                    Ok(FileReply::Done) if was_auto => pane.status.set_label(
                        "Cleared the saved override. Future imports will detect the encoding.",
                    ),
                    Ok(FileReply::Done) => pane.status.set_label(
                        "Saved the encoding for this sheet. The audio and CUE files were not edited.",
                    ),
                    other => pane.status.set_label(
                        other.err().as_deref().unwrap_or("No encoding result was returned."),
                    ),
                }
            });
        });
        pane
    }

    fn busy(&self, active: bool) {
        self.encoding.set_sensitive(!active);
        self.preview.set_sensitive(!active);
        self.apply
            .set_sensitive(!active && self.ticket.get().is_some());
        self.remember
            .set_sensitive(!active && self.encoding_ticket.get().is_some());
    }

    fn clear(&self) {
        let playlist = self.ticket.take();
        let encoding = self.encoding_ticket.take();
        if let Some(ticket) = playlist.or(encoding) {
            discard(self.service.clone(), ticket);
        }
        self.apply.set_sensitive(false);
        self.remember.set_sensitive(false);
        self.status.set_label("");
        self.details.set_label("");
    }

    pub fn close(&self) {
        self.closed.set(true);
        self.clear();
    }
}
