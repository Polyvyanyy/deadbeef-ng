use crate::files::{
    ask, FileControl, FileReply, FileRequest, FrontCoverAction, FrontCoverEditRequest,
    FrontCoverThumbnail, FrontCoverView, TrackActionTarget,
};
use gtk::{gdk, gdk_pixbuf, gio, glib, prelude::*};
use std::{cell::Cell, rc::Rc, sync::Arc};

pub struct CoverPane {
    pub widget: gtk::Box,
    inspect: gtk::Button,
    choose: gtk::Button,
    remove: gtk::Button,
    apply: gtk::Button,
    status: gtk::Label,
    description: gtk::Label,
    proposed_description: gtk::Label,
    current: gtk::Picture,
    proposed: gtk::Picture,
    loaded: Cell<bool>,
    has_cover: Cell<bool>,
    ticket: Cell<Option<u64>>,
    closed: Cell<bool>,
    service: Arc<dyn FileControl>,
    target: TrackActionTarget,
}

fn label(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .wrap(true)
        .xalign(0.0)
        .build()
}

fn picture(description: &str) -> gtk::Picture {
    gtk::Picture::builder()
        .alternative_text(description)
        .width_request(176)
        .height_request(112)
        .can_shrink(true)
        .build()
}

fn texture(sample: &FrontCoverThumbnail) -> Option<gdk::Texture> {
    if sample.width == 0
        || sample.height == 0
        || sample.width > 4096
        || sample.height > 4096
        || sample.bytes.len() > 4 * 1024 * 1024
        || !matches!(sample.mime, "image/png" | "image/jpeg")
    {
        return None;
    }
    let loader = gdk_pixbuf::PixbufLoader::with_mime_type(sample.mime).ok()?;
    loader.connect_size_prepared(|loader, width, height| {
        let fit = (176.0 / f64::from(width.max(height).max(1))).min(1.0);
        loader.set_size(
            (f64::from(width) * fit).round().max(1.0) as i32,
            (f64::from(height) * fit).round().max(1.0) as i32,
        );
    });
    loader.write(&sample.bytes).ok()?;
    loader.close().ok()?;
    loader.pixbuf().as_ref().map(gdk::Texture::for_pixbuf)
}

fn discard(service: Arc<dyn FileControl>, ticket: u64) {
    glib::MainContext::default().spawn_local(async move {
        let _ = ask(service, FileRequest::DiscardFrontCover { ticket }).await;
    });
}

impl CoverPane {
    pub fn new(
        window: &gtk::Window,
        service: Arc<dyn FileControl>,
        target: TrackActionTarget,
    ) -> Rc<Self> {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 10);
        widget.set_margin_top(12);
        widget.set_margin_bottom(12);
        widget.set_margin_start(12);
        widget.set_margin_end(12);
        widget.append(&label("Edit the embedded front cover of this whole local FLAC. Other artwork and audio are not edited."));
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let inspect = gtk::Button::with_label("Load Front Cover");
        let choose = gtk::Button::with_label("Choose Image…");
        let remove = gtk::Button::with_label("Preview Removal");
        let apply = gtk::Button::with_label("Apply to File");
        apply.add_css_class("suggested-action");
        for button in [&inspect, &choose, &remove, &apply] {
            actions.append(button);
        }
        widget.append(&actions);

        let images = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        let current = picture("Current embedded front cover");
        let proposed = picture("Proposed front cover");
        let proposed_description = label("");
        for (title, image) in [("Current", &current), ("Proposed", &proposed)] {
            let column = gtk::Box::new(gtk::Orientation::Vertical, 4);
            column.append(&label(title));
            column.append(image);
            if title == "Proposed" {
                column.append(&proposed_description);
            }
            images.append(&column);
        }
        widget.append(&images);

        let status = label("");
        let description = label("");
        widget.append(&description);
        widget.append(&status);
        let pane = Rc::new(Self {
            widget,
            inspect,
            choose,
            remove,
            apply,
            status,
            description,
            proposed_description,
            current,
            proposed,
            loaded: Cell::new(false),
            has_cover: Cell::new(false),
            ticket: Cell::new(None),
            closed: Cell::new(false),
            service,
            target,
        });
        pane.busy(false);
        let weak = Rc::downgrade(&pane);
        pane.inspect.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.reload(None);
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.remove.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.preview(FrontCoverEditRequest::Remove);
            }
        });
        let weak = Rc::downgrade(&pane);
        let window = window.downgrade();
        pane.choose.connect_clicked(move |_| {
            let Some(window) = window.upgrade() else {
                return;
            };
            let weak = weak.clone();
            glib::MainContext::default().spawn_local(async move {
                let formats = gio::ListStore::new::<gtk::FileFilter>();
                let images = gtk::FileFilter::new();
                images.set_name(Some("PNG and JPEG images"));
                images.add_mime_type("image/png");
                images.add_mime_type("image/jpeg");
                formats.append(&images);
                let dialog = gtk::FileDialog::builder()
                    .title("Choose a PNG or JPEG front cover")
                    .filters(&formats)
                    .modal(true)
                    .build();
                let Ok(file) = dialog.open_future(Some(&window)).await else {
                    return;
                };
                if let Some(pane) = weak.upgrade().filter(|pane| !pane.closed.get()) {
                    if let Some(path) = file.path() {
                        pane.preview(FrontCoverEditRequest::Image(path));
                    } else {
                        pane.status.set_label("Choose a local PNG or JPEG image.");
                    }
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
                .set_label("Checking and applying this front cover change…");
            let service = pane.service.clone();
            let weak = Rc::downgrade(&pane);
            glib::MainContext::default().spawn_local(async move {
                let reply = ask(service, FileRequest::ApplyFrontCover { ticket }).await;
                let Some(pane) = weak.upgrade().filter(|pane| !pane.closed.get()) else {
                    return;
                };
                match reply {
                    Ok(FileReply::FrontCoverSaved { changed }) => pane.reload(Some(if changed {
                        "Front cover saved to the FLAC file."
                    } else {
                        "The front cover was unchanged."
                    })),
                    other => {
                        pane.clear();
                        pane.busy(false);
                        pane.status.set_label(
                            other
                                .err()
                                .as_deref()
                                .unwrap_or("No front cover result was returned."),
                        );
                    }
                }
            });
        });
        pane
    }

    fn reload(self: &Rc<Self>, saved: Option<&'static str>) {
        self.clear();
        self.loaded.set(false);
        self.busy(true);
        self.status.set_label("Reading embedded front cover…");
        let weak = Rc::downgrade(self);
        let service = self.service.clone();
        let target = self.target.clone();
        glib::MainContext::default().spawn_local(async move {
            let result = ask(service, FileRequest::LoadFrontCover { target }).await;
            let Some(pane) = weak.upgrade().filter(|pane| !pane.closed.get()) else {
                return;
            };
            match result {
                Ok(FileReply::FrontCoverCurrent(view)) => {
                    pane.display(&view);
                    pane.loaded.set(true);
                    pane.status.set_label(saved.unwrap_or("No files changed."));
                }
                other => pane.status.set_label(
                    other
                        .err()
                        .as_deref()
                        .unwrap_or("No front cover information was returned."),
                ),
            }
            pane.busy(false);
        });
    }

    fn preview(self: &Rc<Self>, edit: FrontCoverEditRequest) {
        self.clear();
        self.busy(true);
        self.status
            .set_label("Preparing a preview, without writing the file…");
        let weak = Rc::downgrade(self);
        let service = self.service.clone();
        let target = self.target.clone();
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(service.clone(), FileRequest::PreviewFrontCover { target, edit }).await;
            let pane = weak.upgrade().filter(|pane| !pane.closed.get());
            match (pane, reply) {
                (None, Ok(FileReply::FrontCoverPreview(summary))) => discard(service, summary.ticket),
                (Some(pane), Ok(FileReply::FrontCoverPreview(summary))) => {
                    pane.display(&summary.current);
                    let proposed = summary.proposed.as_ref().and_then(texture);
                    if let Some(image) = summary.proposed.as_ref() {
                        pane.proposed_description.set_label(&format!(
                            "{} · {}×{} · {} bytes",
                            if image.mime == "image/png" { "PNG" } else { "JPEG" },
                            image.width, image.height, image.bytes.len()
                        ));
                    } else if summary.action == FrontCoverAction::Remove {
                        pane.proposed_description.set_label("No front cover");
                    }
                    match summary.action {
                        FrontCoverAction::Unchanged => pane.status.set_label("No front cover changes are needed."),
                        FrontCoverAction::Add | FrontCoverAction::Replace if proposed.is_none() => {
                            discard(service, summary.ticket);
                            pane.status.set_label("The proposed image cannot be displayed. Choose a valid PNG or JPEG up to 4096 pixels per side and 4 MiB.");
                        }
                        action => {
                            pane.ticket.set(Some(summary.ticket));
                            pane.proposed.set_paintable(proposed.as_ref());
                            pane.status.set_label(match action {
                                FrontCoverAction::Add => "Preview: add a front cover. Apply to File writes this change.",
                                FrontCoverAction::Replace => "Preview: replace the front cover. Apply to File writes this change.",
                                FrontCoverAction::Remove => "Preview: remove the front cover. Apply to File writes this change.",
                                FrontCoverAction::Unchanged => unreachable!(),
                            });
                        }
                    }
                    pane.busy(false);
                }
                (Some(pane), other) => {
                    pane.busy(false);
                    pane.status.set_label(other.err().as_deref().unwrap_or("No cover preview was returned."));
                }
                (None, _) => {}
            }
        });
    }

    fn display(&self, view: &FrontCoverView) {
        let cover = view.thumbnail.as_ref().and_then(texture);
        self.current.set_paintable(cover.as_ref());
        self.has_cover.set(view.existing.is_some());
        let info = view.existing.as_ref().map_or_else(
            || "No embedded front cover".into(),
            |info| {
                let assess = if cover.is_some() {
                    ""
                } else {
                    " (thumbnail unavailable)"
                };
                format!(
                    "{} front cover · {}×{} · {} bytes{assess}",
                    info.format.unwrap_or("Unsupported image format"),
                    info.width,
                    info.height,
                    info.byte_len
                )
            },
        );
        self.description
            .set_label(&format!("{}\n{info}", view.file_name));
    }

    fn busy(&self, active: bool) {
        self.inspect.set_sensitive(!active);
        self.choose.set_sensitive(!active && self.loaded.get());
        self.remove
            .set_sensitive(!active && self.loaded.get() && self.has_cover.get());
        self.apply
            .set_sensitive(!active && self.ticket.get().is_some());
    }

    fn clear(&self) {
        if let Some(ticket) = self.ticket.take() {
            discard(self.service.clone(), ticket);
        }
        self.proposed.set_paintable(None::<&gdk::Paintable>);
        self.proposed_description.set_label("");
        self.apply.set_sensitive(false);
    }

    pub fn close(&self) {
        self.closed.set(true);
        self.clear();
    }
}
