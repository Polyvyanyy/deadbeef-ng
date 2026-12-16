use crate::files::{
    ask, EmbeddedArtworkView, FileControl, FileReply, FileRequest, FrontCoverAction,
    FrontCoverEditRequest, FrontCoverThumbnail, FrontCoverView, TrackActionTarget,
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
    gallery: Gallery,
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
    bounded_texture(sample, 176.0)
}

fn bounded_texture(sample: &FrontCoverThumbnail, extent: f64) -> Option<gdk::Texture> {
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
    loader.connect_size_prepared(move |loader, width, height| {
        let fit = (extent / f64::from(width.max(height).max(1))).min(1.0);
        loader.set_size(
            (f64::from(width) * fit).round().max(1.0) as i32,
            (f64::from(height) * fit).round().max(1.0) as i32,
        );
    });
    loader.write(&sample.bytes).ok()?;
    loader.close().ok()?;
    loader.pixbuf().as_ref().map(gdk::Texture::for_pixbuf)
}

const MAX_GALLERY_ROWS: usize = 16;
const GALLERY_THUMBNAIL_EXTENT: f64 = 64.0;

fn picture_caption(ordinal: u32, picture_type: u32) -> String {
    let kind = match picture_type {
        0 => "Other picture",
        1 => "File icon",
        2 => "Other file icon",
        3 => "Front cover",
        4 => "Back cover",
        5 => "Leaflet",
        6 => "Media",
        7 => "Lead artist",
        8 => "Artist",
        9 => "Conductor",
        10 => "Band",
        11 => "Composer",
        12 => "Lyricist",
        13 => "Recording location",
        14 => "During recording",
        15 => "During performance",
        16 => "Video still",
        17 => "A bright coloured fish",
        18 => "Illustration",
        19 => "Band logo",
        20 => "Publisher logo",
        _ => return format!("Picture {ordinal} · Unrecognized type {picture_type}"),
    };
    format!("Picture {ordinal} · {kind}")
}

struct Gallery {
    status: gtk::Label,
    reload: gtk::Button,
    rows: gtk::ListBox,
    scroller: gtk::ScrolledWindow,
    generation: Cell<u64>,
}

impl Gallery {
    fn install(parent: &gtk::Box) -> Self {
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let heading = label("Embedded pictures");
        heading.add_css_class("heading");
        heading.set_hexpand(true);
        let reload = gtk::Button::with_label("Reload Artwork");
        reload.set_tooltip_text(Some(
            "Read the embedded pictures again without changing the file",
        ));
        header.append(&heading);
        header.append(&reload);
        parent.append(&header);
        let status = label("");
        parent.append(&status);
        let rows = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .build();
        rows.add_css_class("boxed-list");
        let scroller = gtk::ScrolledWindow::builder()
            .child(&rows)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .min_content_height(76)
            .max_content_height(184)
            .propagate_natural_height(true)
            .visible(false)
            .build();
        parent.append(&scroller);
        Self {
            status,
            reload,
            rows,
            scroller,
            generation: Cell::new(0),
        }
    }

    fn clear(&self) {
        while let Some(child) = self.rows.first_child() {
            self.rows.remove(&child);
        }
        self.scroller.set_visible(false);
    }

    fn begin_read(&self) -> u64 {
        self.reload.set_sensitive(false);
        self.clear();
        self.status.set_label("Reading embedded pictures…");
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        generation
    }

    fn display(&self, view: &EmbeddedArtworkView) {
        let truncated = view.truncated || view.pictures.len() > MAX_GALLERY_ROWS;
        self.status.set_label(if truncated {
            "Some embedded pictures are not listed."
        } else if view.pictures.is_empty() {
            "No embedded pictures."
        } else {
            "Only the front cover can be edited below."
        });

        for item in view.pictures.iter().take(MAX_GALLERY_ROWS) {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            row.set_margin_top(6);
            row.set_margin_bottom(6);
            row.set_margin_start(8);
            row.set_margin_end(8);

            let caption = picture_caption(item.ordinal, item.picture_type);
            let details = gtk::Box::new(gtk::Orientation::Vertical, 2);
            details.set_valign(gtk::Align::Center);
            details.append(&label(&caption));

            if let Some((sample, paintable)) = item.thumbnail.as_ref().and_then(|sample| {
                bounded_texture(sample, GALLERY_THUMBNAIL_EXTENT)
                    .map(|paintable| (sample, paintable))
            }) {
                let image = gtk::Picture::builder()
                    .alternative_text(&caption)
                    .width_request(68)
                    .height_request(64)
                    .can_shrink(true)
                    .build();
                image.set_paintable(Some(&paintable));
                row.append(&image);
                details.append(&label(&format!(
                    "{} · {}×{}",
                    if sample.mime == "image/png" {
                        "PNG"
                    } else {
                        "JPEG"
                    },
                    sample.width,
                    sample.height
                )));
            } else {
                details.append(&label("Thumbnail unsupported or unavailable."));
            }

            row.append(&details);
            self.rows.append(&row);
        }
        self.scroller.set_visible(!view.pictures.is_empty());
    }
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
        let gallery = Gallery::install(&widget);
        widget.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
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
            gallery,
            loaded: Cell::new(false),
            has_cover: Cell::new(false),
            ticket: Cell::new(None),
            closed: Cell::new(false),
            service,
            target,
        });
        pane.busy(false);
        let weak = Rc::downgrade(&pane);
        pane.widget.connect_map(move |_| {
            if let Some(pane) = weak.upgrade().filter(|pane| !pane.closed.get()) {
                if pane.gallery.generation.get() == 0 {
                    pane.reload_gallery();
                }
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.gallery.reload.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade().filter(|pane| !pane.closed.get()) {
                pane.reload_gallery();
            }
        });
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
                    Ok(FileReply::FrontCoverSaved { changed }) => {
                        if changed {
                            pane.reload_gallery();
                        }
                        pane.reload(Some(if changed {
                            "Front cover saved to the FLAC file."
                        } else {
                            "The front cover was unchanged."
                        }));
                    }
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

    fn reload_gallery(self: &Rc<Self>) {
        let generation = self.gallery.begin_read();
        let service = self.service.clone();
        let target = self.target.clone();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let response = ask(service, FileRequest::ListEmbeddedArtwork { target }).await;
            let Some(pane) = weak
                .upgrade()
                .filter(|pane| !pane.closed.get() && pane.gallery.generation.get() == generation)
            else {
                return;
            };
            pane.gallery.reload.set_sensitive(true);
            match response {
                Ok(FileReply::EmbeddedArtwork(view)) => pane.gallery.display(&view),
                Err(error) => pane
                    .gallery
                    .status
                    .set_label(&format!("Embedded pictures could not be read: {error}")),
                Ok(_) => pane
                    .gallery
                    .status
                    .set_label("No embedded picture list was returned."),
            }
        });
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::EmbeddedArtworkItem;
    use ddb_plugin_api::{EntryId, TrackKey, TrackRange};
    use std::{
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        time::{Duration, Instant},
    };

    struct Fixture {
        target: TrackActionTarget,
        reads: AtomicUsize,
        busy_once: AtomicBool,
        removed: AtomicBool,
        front: FrontCoverThumbnail,
        back: FrontCoverThumbnail,
    }

    impl FileControl for Fixture {
        fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
            match request {
                FileRequest::ListEmbeddedArtwork { target } => {
                    assert_eq!(target, self.target);
                    self.reads.fetch_add(1, Ordering::SeqCst);
                    if self.busy_once.swap(false, Ordering::SeqCst) {
                        return Err("Another embedded artwork read is still in progress.".into());
                    }
                    let removed = self.removed.load(Ordering::SeqCst);
                    let mut pictures = Vec::new();
                    if !removed {
                        pictures.push(EmbeddedArtworkItem {
                            ordinal: 1,
                            picture_type: 3,
                            thumbnail: Some(self.front.clone()),
                        });
                    }
                    pictures.extend([
                        EmbeddedArtworkItem {
                            ordinal: if removed { 1 } else { 2 },
                            picture_type: 4,
                            thumbnail: Some(self.back.clone()),
                        },
                        EmbeddedArtworkItem {
                            ordinal: if removed { 3 } else { 4 },
                            picture_type: 18,
                            thumbnail: None,
                        },
                    ]);
                    Ok(FileReply::EmbeddedArtwork(EmbeddedArtworkView {
                        pictures,
                        truncated: true,
                    }))
                }
                FileRequest::ApplyFrontCover { ticket: 19 } => {
                    assert!(!self.removed.swap(true, Ordering::SeqCst));
                    Ok(FileReply::FrontCoverSaved { changed: true })
                }
                FileRequest::LoadFrontCover { target } => {
                    assert_eq!(target, self.target);
                    assert!(self.removed.load(Ordering::SeqCst));
                    Ok(FileReply::FrontCoverCurrent(FrontCoverView {
                        file_name: "gallery.flac".into(),
                        existing: None,
                        thumbnail: None,
                    }))
                }
                _ => Err("Unexpected artwork request".into()),
            }
        }
    }

    fn thumbnail(color: u32) -> FrontCoverThumbnail {
        let pixbuf = gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, true, 8, 2, 2)
            .expect("synthetic thumbnail");
        pixbuf.fill(color);
        FrontCoverThumbnail {
            mime: "image/png",
            width: 2,
            height: 2,
            bytes: pixbuf.save_to_bufferv("png", &[]).unwrap().into(),
        }
    }

    fn contents(rows: &gtk::ListBox, index: i32) -> (String, bool, String) {
        let row = rows.row_at_index(index).unwrap().child().unwrap();
        let has_texture = row
            .first_child()
            .and_downcast::<gtk::Picture>()
            .is_some_and(|picture| picture.paintable().is_some());
        let details = row.last_child().unwrap();
        let caption = details.first_child().and_downcast::<gtk::Label>().unwrap();
        let info = details.last_child().and_downcast::<gtk::Label>().unwrap();
        (
            caption.label().to_string(),
            has_texture,
            info.label().to_string(),
        )
    }

    fn drive_until(done: impl Fn() -> bool) {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            for _ in 0..20 {
                if !context.pending() {
                    break;
                }
                context.iteration(false);
            }
            assert!(Instant::now() < deadline, "artwork did not finish loading");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn caption_does_not_conflate_front_back_or_unrecognized_types() {
        assert_eq!(picture_caption(1, 3), "Picture 1 · Front cover");
        assert_eq!(picture_caption(2, 4), "Picture 2 · Back cover");
        assert_eq!(picture_caption(9, 255), "Picture 9 · Unrecognized type 255");
    }

    #[test]
    fn mapped_gallery_loads_both_covers_and_refreshes_after_changed_front() {
        if std::env::var("DDB_TEST_EMBEDDED_ARTWORK_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().expect("run in private Xvfb");
        let target = TrackActionTarget {
            entry: EntryId(7),
            key: TrackKey {
                uri: "/gallery.flac".into(),
                stream: None,
                range: TrackRange::default(),
            },
        };
        let service = Arc::new(Fixture {
            target: target.clone(),
            reads: AtomicUsize::new(0),
            busy_once: AtomicBool::new(true),
            removed: AtomicBool::new(false),
            front: thumbnail(0xff0000ff),
            back: thumbnail(0x0000ffff),
        });
        let window = gtk::Window::new();
        let pane = CoverPane::new(&window, service.clone(), target);
        let tabs = gtk::Notebook::new();
        tabs.append_page(&label("Test metadata"), Some(&label("Metadata")));
        tabs.append_page(&pane.widget, Some(&label("Artwork")));
        tabs.set_current_page(Some(0));
        window.set_child(Some(&tabs));
        window.present();
        drive_until(|| tabs.is_mapped());
        assert_eq!(pane.gallery.generation.get(), 0);
        assert_eq!(service.reads.load(Ordering::SeqCst), 0);

        tabs.set_current_page(Some(1));
        let rows = &pane.gallery.rows;
        drive_until(|| pane.gallery.status.label().contains("still in progress"));
        assert!(pane.gallery.reload.is_sensitive());
        assert_eq!(service.reads.load(Ordering::SeqCst), 1);
        assert!(rows.row_at_index(0).is_none());
        assert!(!service.removed.load(Ordering::SeqCst));
        pane.gallery.reload.emit_clicked();
        drive_until(|| rows.row_at_index(2).is_some());
        assert_eq!(service.reads.load(Ordering::SeqCst), 2);
        assert_eq!(
            contents(rows, 0),
            ("Picture 1 · Front cover".into(), true, "PNG · 2×2".into())
        );
        assert_eq!(
            contents(rows, 1),
            ("Picture 2 · Back cover".into(), true, "PNG · 2×2".into())
        );
        assert_eq!(
            contents(rows, 2),
            (
                "Picture 4 · Illustration".into(),
                false,
                "Thumbnail unsupported or unavailable.".into(),
            )
        );
        assert!(rows.row_at_index(3).is_none());
        assert_eq!(
            pane.gallery.status.label(),
            "Some embedded pictures are not listed."
        );
        assert!(!service.removed.load(Ordering::SeqCst));
        tabs.set_current_page(Some(0));
        tabs.set_current_page(Some(1));
        assert_eq!(pane.gallery.generation.get(), 2);

        // A previously confirmed front-only removal ticket; this mock writes no file.
        pane.ticket.set(Some(19));
        pane.busy(false);
        pane.apply.emit_clicked();
        drive_until(|| {
            pane.loaded.get()
                && pane.gallery.generation.get() == 3
                && rows.row_at_index(1).is_some()
        });
        assert_eq!(service.reads.load(Ordering::SeqCst), 3);
        assert_eq!(
            contents(rows, 0),
            ("Picture 1 · Back cover".into(), true, "PNG · 2×2".into())
        );
        assert!(rows.row_at_index(2).is_none());
        assert!(!pane.has_cover.get());
        assert_eq!(pane.status.label(), "Front cover saved to the FLAC file.");
        pane.close();
        window.close();
    }
}
