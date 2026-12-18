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
const GALLERY_VISIBLE_ROWS: usize = 2;
const GALLERY_THUMBNAIL_SIDE: i32 = 48;
const GALLERY_ROW_MARGIN: i32 = 5;
const GALLERY_ROW_HEIGHT: i32 = GALLERY_THUMBNAIL_SIDE + 2 * GALLERY_ROW_MARGIN;
const GALLERY_FRAME_PADDING: i32 = 8;
const MAX_GALLERY_HEIGHT: i32 =
    GALLERY_VISIBLE_ROWS as i32 * GALLERY_ROW_HEIGHT + GALLERY_FRAME_PADDING;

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
            .max_content_height(MAX_GALLERY_HEIGHT)
            .propagate_natural_height(true)
            .overlay_scrolling(false)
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
        let shown = view.pictures.len().min(MAX_GALLERY_ROWS);
        let truncated = view.truncated || shown < view.pictures.len();
        let scroll = shown > GALLERY_VISIBLE_ROWS;
        let mut summary = match shown {
            0 if truncated => "No identifiable pictures to show.".into(),
            0 => "No embedded pictures.".into(),
            1 => "1 embedded picture.".into(),
            count => format!("{count} embedded pictures."),
        };
        if truncated {
            summary.push_str(" Some embedded pictures are not listed.");
        }
        if scroll {
            summary.push_str(" Scroll for more pictures.");
        }
        self.status.set_label(&summary);
        // The outer Artwork scroller can otherwise shrink this inner list
        // to one thumbnail even when the Properties window has room for two.
        self.scroller.set_min_content_height(
            shown.min(GALLERY_VISIBLE_ROWS) as i32 * GALLERY_ROW_HEIGHT + GALLERY_FRAME_PADDING,
        );
        self.scroller.set_policy(
            gtk::PolicyType::Never,
            if scroll {
                gtk::PolicyType::Always
            } else {
                gtk::PolicyType::Automatic
            },
        );

        for item in view.pictures.iter().take(shown) {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            row.set_margin_top(GALLERY_ROW_MARGIN);
            row.set_margin_bottom(GALLERY_ROW_MARGIN);
            row.set_margin_start(8);
            row.set_margin_end(8);

            let caption = picture_caption(item.ordinal, item.picture_type);
            let details = gtk::Box::new(gtk::Orientation::Vertical, 2);
            details.set_valign(gtk::Align::Center);
            details.append(&label(&caption));

            if let Some((sample, paintable)) = item.thumbnail.as_ref().and_then(|sample| {
                bounded_texture(sample, f64::from(GALLERY_THUMBNAIL_SIDE))
                    .map(|paintable| (sample, paintable))
            }) {
                let image = gtk::Picture::builder()
                    .alternative_text(&caption)
                    .width_request(GALLERY_THUMBNAIL_SIDE + 4)
                    .height_request(GALLERY_THUMBNAIL_SIDE)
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
        self.scroller.set_visible(shown != 0);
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
        let status = label("");
        widget.append(&status);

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

        let description = label("");
        widget.append(&description);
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
                    let mut pictures = vec![EmbeddedArtworkItem {
                        ordinal: 1,
                        picture_type: 4,
                        thumbnail: Some(self.back.clone()),
                    }];
                    if !removed {
                        pictures.push(EmbeddedArtworkItem {
                            ordinal: 2,
                            picture_type: 3,
                            thumbnail: Some(self.front.clone()),
                        });
                    }
                    pictures.push(EmbeddedArtworkItem {
                        ordinal: if removed { 3 } else { 4 },
                        picture_type: 18,
                        thumbnail: None,
                    });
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

    fn fully_visible(widget: &gtk::Widget, viewport: &gtk::Widget) -> bool {
        widget.is_mapped()
            && widget.compute_bounds(viewport).is_some_and(|bounds| {
                let (width, height) = (bounds.width(), bounds.height());
                width > 0.0
                    && height > 0.0
                    && bounds.x() >= -1.0
                    && bounds.y() >= -1.0
                    && bounds.x() + width <= viewport.width() as f32 + 1.0
                    && bounds.y() + height <= viewport.height() as f32 + 1.0
            })
    }

    fn picture_widgets(rows: &gtk::ListBox, position: i32) -> [gtk::Widget; 2] {
        let row = rows.row_at_index(position).unwrap().child().unwrap();
        let image = row.first_child().and_downcast::<gtk::Picture>().unwrap();
        let caption = row
            .last_child()
            .unwrap()
            .first_child()
            .and_downcast::<gtk::Label>()
            .unwrap();
        [image.upcast(), caption.upcast()]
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
        let window = gtk::Window::builder()
            .default_width(850)
            .default_height(600)
            .build();
        let pane = CoverPane::new(&window, service.clone(), target);
        let tabs = gtk::Notebook::new();
        tabs.set_vexpand(true);
        tabs.append_page(&label("Test metadata"), Some(&label("Metadata")));
        let outer = gtk::ScrolledWindow::builder()
            .child(&pane.widget)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();
        tabs.append_page(&outer, Some(&label("Artwork")));
        tabs.set_current_page(Some(0));
        // Match the Properties notebook's real outer scroller, heading and footer.
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let heading = label("1 track");
        heading.set_margin_top(8);
        heading.set_margin_bottom(8);
        body.append(&heading);
        body.append(&tabs);
        let close = gtk::Button::with_label("Close");
        close.set_halign(gtk::Align::End);
        close.set_margin_top(6);
        close.set_margin_bottom(6);
        body.append(&close);
        window.set_child(Some(&body));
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
        let adjustment = pane.gallery.scroller.vadjustment();
        drive_until(|| {
            adjustment.page_size() > 0.0 && rows.row_at_index(2).is_some_and(|row| row.height() > 0)
        });
        assert_eq!((window.width(), window.height()), (850, 600));
        let inner_clip = rows
            .ancestor(gtk::Viewport::static_type())
            .expect("inner gallery viewport");
        let outer_clip = pane
            .widget
            .ancestor(gtk::Viewport::static_type())
            .expect("outer Artwork viewport");
        for position in [0, 1] {
            for item in picture_widgets(rows, position) {
                assert!(
                    fully_visible(&item, &inner_clip) && fully_visible(&item, &outer_clip),
                    "picture {position}: both real thumbnail and caption must fit before any scroll"
                );
            }
        }
        assert!(
            adjustment.upper() > adjustment.page_size(),
            "extra pictures must remain scrollable"
        );
        let extra = rows.row_at_index(2).unwrap().upcast::<gtk::Widget>();
        adjustment.set_value(adjustment.upper() - adjustment.page_size());
        drive_until(|| fully_visible(&extra, &inner_clip));
        adjustment.set_value(0.0);
        assert_eq!(service.reads.load(Ordering::SeqCst), 2);
        assert_eq!(
            contents(rows, 0),
            ("Picture 1 · Back cover".into(), true, "PNG · 2×2".into())
        );
        assert_eq!(
            contents(rows, 1),
            ("Picture 2 · Front cover".into(), true, "PNG · 2×2".into())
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
            "3 embedded pictures. Some embedded pictures are not listed. Scroll for more pictures."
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

static ARTWORK_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn invalidate_album_cover() {
    ARTWORK_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn generation() -> u64 {
    ARTWORK_GENERATION.load(std::sync::atomic::Ordering::Relaxed)
}

fn album_target(snapshot: &ddb_core::Snapshot) -> Option<TrackActionTarget> {
    if let Some((entry, track)) = snapshot
        .tabs
        .iter()
        .find(|tab| Some(tab.id) == snapshot.active)
        .and_then(|tab| {
            let [id] = tab.selected.as_ref() else {
                return None;
            };
            Some((
                *id,
                &tab.entries.iter().find(|entry| entry.id == *id)?.track,
            ))
        })
    {
        return Some(TrackActionTarget {
            entry,
            key: track.key.clone(),
        });
    }
    snapshot
        .playhead
        .entry
        .zip(snapshot.playing.as_ref())
        .map(|(entry, track)| TrackActionTarget {
            entry,
            key: track.key.clone(),
        })
}

/// Exact selected occurrence first; fall back to the playing track only if no single row is selected.
pub(crate) fn album_panel(
    window: &gtk::ApplicationWindow,
    player: Arc<dyn ddb_core::Control>,
    service: Arc<dyn FileControl>,
) -> gtk::Box {
    use crate::{
        batch_two_ui,
        files::{BatchTwoReply, BatchTwoRequest},
        release_ui,
    };
    let root = gtk::Box::new(gtk::Orientation::Vertical, 5);
    let cover = gtk::Picture::builder()
        .height_request(116)
        .width_request(116)
        .can_shrink(true)
        .hexpand(true)
        .vexpand(true)
        .alternative_text("Current album cover")
        .build();
    root.append(&cover);
    let status = release_ui::selected_label("Select a track to show its album artwork.");
    root.append(&status);
    let export = gtk::Button::with_label("Save Album Art to Folder…");
    export.set_sensitive(false);
    root.append(&export);
    let target = Rc::new(std::cell::RefCell::new(None::<TrackActionTarget>));
    let weak = cover.downgrade();
    let live = target.clone();
    let loader = service.clone();
    let caption = status.downgrade();
    let save = export.downgrade();
    let mut last = None;
    let commands_player = player.clone();
    let owner = player.clone();
    glib::timeout_add_local(std::time::Duration::from_millis(220), move || {
        let Some(image) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        let current = album_target(&player.snapshot());
        let state = (
            current.clone(),
            image.scale_factor(),
            ARTWORK_GENERATION.load(std::sync::atomic::Ordering::Relaxed),
        );
        if last.as_ref() == Some(&state) {
            return glib::ControlFlow::Continue;
        }
        last = Some(state);
        live.replace(current.clone());
        image.set_paintable(None::<&gdk::Texture>);
        if let Some(save) = save.upgrade() {
            save.set_sensitive(current.is_some());
        }
        let Some(track) = current else {
            if let Some(label) = caption.upgrade() {
                label.set_text("Select a track to show its album artwork.");
            }
            return glib::ControlFlow::Continue;
        };
        if let Some(label) = caption.upgrade() {
            label.set_text("Loading cover…");
        }
        let generation = ARTWORK_GENERATION.load(std::sync::atomic::Ordering::Relaxed);
        let (live, image, caption, loader) =
            (live.clone(), weak.clone(), caption.clone(), loader.clone());
        let player = player.clone();
        glib::spawn_future_local(async move {
            use crate::files::{BatchThreeReply, BatchThreeRequest};
            let size = image
                .upgrade()
                .map_or(256, |picture| 256 * picture.scale_factor().max(1))
                .min(1024);
            let result = crate::batch_three_ui::ask(
                loader,
                BatchThreeRequest::ResolveAlbumArtwork {
                    target: track.clone(),
                },
            )
            .await;
            let (decoded, detail) = match result {
                Ok(BatchThreeReply::AlbumArtwork(Some(bytes))) => {
                    let decoded = gio::spawn_blocking(move || {
                        let stream =
                            gio::MemoryInputStream::from_bytes(&glib::Bytes::from_owned(bytes));
                        gdk_pixbuf::Pixbuf::from_stream_at_scale(
                            &stream,
                            size,
                            size,
                            true,
                            None::<&gio::Cancellable>,
                        )
                        .map(|image| gdk::Texture::for_pixbuf(&image))
                    })
                    .await;
                    match decoded {
                        Ok(Ok(image)) => (Some(image), String::new()),
                        _ => (None, "The album artwork image could not be decoded.".into()),
                    }
                }
                Ok(BatchThreeReply::AlbumArtwork(None)) => {
                    (None, "No album artwork was found.".into())
                }
                Err(message) => (None, message),
                _ => (
                    None,
                    "The file service did not return album artwork.".into(),
                ),
            };
            let (Some(image), Some(label)) = (image.upgrade(), caption.upgrade()) else {
                return;
            };
            if live.borrow().as_ref() != Some(&track)
                || album_target(&player.snapshot()).as_ref() != Some(&track)
                || (256 * image.scale_factor().max(1)).min(1024) != size
                || generation != ARTWORK_GENERATION.load(std::sync::atomic::Ordering::Relaxed)
            {
                return;
            }
            image.set_paintable(decoded.as_ref());
            label.set_text(&detail);
        });
        glib::ControlFlow::Continue
    });
    let click = gtk::GestureClick::builder().button(2).build();
    let (copy, parent, note, commands) = (
        commands_player,
        window.downgrade(),
        status.downgrade(),
        service.clone(),
    );
    click.connect_released(move |_, _, _, _| {
        let (Some(parent), Some(note), Some(target)) = (
            parent.upgrade(),
            note.upgrade(),
            album_target(&copy.snapshot()),
        ) else {
            return;
        };
        let commands = commands.clone();
        glib::spawn_future_local(async move {
            match batch_two_ui::ask(commands, BatchTwoRequest::OpenAlbumArtwork { target }).await {
                Ok(BatchTwoReply::Done) => note.set_text(""),
                Err(error) => {
                    release_ui::report(parent.upcast_ref(), "Open Album Artwork", error).await
                }
                _ => note.set_text("Opening the album artwork was not confirmed."),
            }
        });
    });
    cover.add_controller(click);
    let parent = window.downgrade();
    export.connect_clicked(move |_| {
        let (Some(parent), Some(target)) = (parent.upgrade(), album_target(&owner.snapshot()))
        else {
            return;
        };
        let service = service.clone();
        glib::spawn_future_local(async move {
            let Some(folder) =
                release_ui::folder(parent.upcast_ref(), "Save Album Art to Folder").await
            else {
                return;
            };
            match batch_two_ui::ask(
                service,
                BatchTwoRequest::SaveAlbumArtwork { target, folder },
            )
            .await
            {
                Ok(BatchTwoReply::Done) => {
                    release_ui::report(
                        parent.upcast_ref(),
                        "Album Artwork",
                        "Album artwork saved.".into(),
                    )
                    .await
                }
                Err(error) => release_ui::report(parent.upcast_ref(), "Album Artwork", error).await,
                _ => {
                    release_ui::report(
                        parent.upcast_ref(),
                        "Album Artwork",
                        "The export was not confirmed.".into(),
                    )
                    .await
                }
            }
        });
    });
    root
}

#[cfg(test)]
mod selected_cover_regression {
    use super::*;
    use crate::files::{BatchThreeReply, BatchThreeRequest, ReleaseReply, ReleaseRequest};
    use ddb_core::{BusyOrClosed, Command, Control, Event, RequestId, Snapshot, TabSnapshot};
    use ddb_plugin_api::{Entry, EntryId, PlaylistId, Track, TrackKey, TrackRange};
    use std::{
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc, Mutex,
        },
        time::{Duration, Instant},
    };

    struct Selection(Mutex<Arc<Snapshot>>);

    impl Selection {
        fn select(&self, entry: EntryId) {
            let current = self.snapshot();
            let mut next = (*current).clone();
            let mut tab = next.tabs[0].clone();
            tab.selected = vec![entry].into();
            next.tabs = vec![tab].into();
            next.version += 1;
            *self.0.lock().unwrap() = Arc::new(next);
        }
    }

    impl Control for Selection {
        fn try_command(&self, _: Command) -> Result<RequestId, BusyOrClosed> {
            Err(BusyOrClosed::Closed)
        }
        fn snapshot(&self) -> Arc<Snapshot> {
            self.0.lock().unwrap().clone()
        }
        fn subscribe(&self, _: usize) -> mpsc::Receiver<Event> {
            mpsc::channel().1
        }
    }

    struct ResolvedFixtures {
        preset: AtomicUsize,
        artwork: [Arc<[u8]>; 4],
        defer_original: AtomicBool,
        old_started: AtomicBool,
        old_returned: AtomicBool,
        unblock: AtomicBool,
    }

    impl FileControl for ResolvedFixtures {
        fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
            let FileRequest::Release(ReleaseRequest::BatchThree(
                BatchThreeRequest::ResolveAlbumArtwork { target },
            )) = request
            else {
                return Err("Expected an exact album artwork request.".into());
            };
            assert_eq!(
                target.key.uri,
                format!("/test/song-{}.flac", target.entry.0)
            );
            let choice = if target.entry == EntryId(1) {
                self.preset.load(Ordering::Acquire)
            } else {
                3
            };
            if target.entry == EntryId(1) && self.defer_original.swap(false, Ordering::AcqRel) {
                self.old_started.store(true, Ordering::Release);
                let deadline = Instant::now() + Duration::from_secs(4);
                while !self.unblock.load(Ordering::Acquire) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                self.old_returned.store(true, Ordering::Release);
            }
            Ok(FileReply::Release(ReleaseReply::BatchThree(
                BatchThreeReply::AlbumArtwork(Some(self.artwork[choice].clone())),
            )))
        }
    }

    fn png(color: u32) -> Arc<[u8]> {
        let pixbuf = gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, true, 8, 24, 24).unwrap();
        pixbuf.fill(color);
        pixbuf.save_to_bufferv("png", &[]).unwrap().into()
    }

    fn rendered_pixel(
        window: &gtk::ApplicationWindow,
        root: &gtk::Box,
        picture: &gtk::Picture,
    ) -> Option<[u8; 4]> {
        if !root.is_mapped() || !picture.is_mapped() || picture.paintable().is_none() {
            return None;
        }
        let renderer = window.renderer()?;
        let viewport =
            gtk::graphene::Rect::new(0.0, 0.0, root.width() as f32, root.height() as f32);
        let snapshot = gtk::Snapshot::new();
        gtk::WidgetPaintable::new(Some(root)).snapshot(
            &snapshot,
            f64::from(root.width()),
            f64::from(root.height()),
        );
        let image = renderer.render_texture(snapshot.to_node()?, Some(&viewport));
        let mut pixels = gdk::TextureDownloader::new(&image);
        pixels.set_format(gdk::MemoryFormat::R8g8b8a8);
        let (pixels, stride) = pixels.download_bytes();
        let area = picture.compute_bounds(root)?;
        let x = (area.x() + area.width() * 0.5).floor().max(0.0) as usize;
        let y = (area.y() + area.height() * 0.5).floor().max(0.0) as usize;
        let at = y * stride + x * 4;
        pixels.as_ref().get(at..at + 4)?.try_into().ok()
    }

    fn drive(mut ready: impl FnMut() -> bool) {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(7);
        while Instant::now() < deadline {
            while context.pending() {
                context.iteration(false);
            }
            if ready() {
                return;
            }
            std::thread::sleep(Duration::from_millis(12));
        }
        panic!("The GTK cover did not reach the expected rendered state.");
    }

    #[test]
    fn selected_album_cover_renders_resolved_priority_without_stale_pixels() {
        if std::env::var_os("DDB_TEST_GTK").is_none() {
            return;
        }
        gtk::init().expect("run the GTK regression under Xvfb");
        let tab = TabSnapshot {
            id: PlaylistId(1),
            revision: 1,
            title: "Art test".into(),
            entries: [EntryId(1), EntryId(2)]
                .into_iter()
                .map(|id| Entry {
                    id,
                    track: Arc::new(Track {
                        key: TrackKey {
                            uri: format!("/test/song-{}.flac", id.0),
                            stream: None,
                            range: TrackRange::default(),
                        },
                        sample_rate: None,
                        tags: Default::default(),
                        cue: None,
                    }),
                })
                .collect::<Vec<_>>()
                .into(),
            selected: vec![EntryId(1)].into(),
        };
        let selection = Arc::new(Selection(Mutex::new(Arc::new(Snapshot {
            active: Some(tab.id),
            tabs: vec![tab].into(),
            ..Snapshot::default()
        }))));
        // The integrated resolver independently verifies actual embedded,
        // directory, and parent lookup; here distinct fixtures verify that
        // the resolved bytes reach the mapped GTK surface in the same order.
        let (embedded, directory, parent, other) = (0xf02020ff, 0x20e020ff, 0x2020f0ff, 0xf0d020ff);
        let service = Arc::new(ResolvedFixtures {
            preset: AtomicUsize::new(0),
            artwork: [embedded, directory, parent, other].map(png),
            defer_original: AtomicBool::new(false),
            old_started: AtomicBool::new(false),
            old_returned: AtomicBool::new(false),
            unblock: AtomicBool::new(false),
        });
        let window = gtk::ApplicationWindow::builder()
            .default_width(420)
            .default_height(330)
            .build();
        let panel = album_panel(&window, selection.clone(), service.clone());
        let picture = panel
            .first_child()
            .and_downcast::<gtk::Picture>()
            .expect("the album picture");
        window.set_child(Some(&panel));
        window.present();
        for (index, expected) in [embedded, directory, parent].into_iter().enumerate() {
            service.preset.store(index, Ordering::Release);
            invalidate_album_cover();
            drive(|| rendered_pixel(&window, &panel, &picture) == Some(expected.to_be_bytes()));
        }
        service.preset.store(0, Ordering::Release);
        service.defer_original.store(true, Ordering::Release);
        invalidate_album_cover();
        drive(|| service.old_started.load(Ordering::Acquire));
        selection.select(EntryId(2));
        drive(|| rendered_pixel(&window, &panel, &picture) == Some(other.to_be_bytes()));
        service.unblock.store(true, Ordering::Release);
        drive(|| service.old_returned.load(Ordering::Acquire));
        let through = Instant::now() + Duration::from_millis(420);
        drive(|| Instant::now() >= through);
        assert_eq!(
            rendered_pixel(&window, &panel, &picture),
            Some(other.to_be_bytes())
        );
        window.close();
    }
}
