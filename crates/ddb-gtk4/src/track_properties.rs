//! Metadata and technical details for the selected playlist entry.
use crate::{
    chrome,
    files::{
        ask, FileControl, FileReply, FileRequest, TrackPropertiesSnapshot, TrackPropertyValues,
    },
    flac_verification,
};
use ddb_plugin_api::{EntryId, TagMap};
use gtk::{gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Intent {
    Unchanged,
    Replace,
    Remove,
}

fn field_change(
    original: &TrackPropertyValues,
    intent: Intent,
    values: Vec<String>,
) -> Result<Option<Vec<String>>, &'static str> {
    match intent {
        Intent::Unchanged => Ok(None),
        Intent::Remove => Ok(match original {
            TrackPropertyValues::Absent => None,
            TrackPropertyValues::Common(values) if values.is_empty() => None,
            _ => Some(Vec::new()),
        }),
        Intent::Replace => {
            if matches!(original, TrackPropertyValues::Common(old) if *old == values) {
                return Ok(None);
            }
            if values.is_empty() || values.iter().any(String::is_empty) {
                return Err("enter a value or explicitly remove it");
            }
            Ok(Some(values))
        }
    }
}

fn pending_removal(original: &TrackPropertyValues) -> Intent {
    match original {
        TrackPropertyValues::Absent => Intent::Unchanged,
        TrackPropertyValues::Common(values) if values.is_empty() => Intent::Unchanged,
        _ => Intent::Remove,
    }
}

fn note(text: &str) -> gtk::Label {
    let label = gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .wrap(true)
        .build();
    label.add_css_class("dim-label");
    label
}

fn icon(name: &str, label: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(name);
    button.add_css_class("flat");
    button.set_tooltip_text(Some(label));
    button.update_property(&[gtk::accessible::Property::Label(label)]);
    button
}

fn inset(widget: &impl IsA<gtk::Widget>, margin: i32) {
    widget.set_margin_start(margin);
    widget.set_margin_end(margin);
    widget.set_margin_top(margin);
    widget.set_margin_bottom(margin);
}

struct Value {
    widget: gtk::Box,
    buffer: gtk::TextBuffer,
}

struct Field {
    name: String,
    original: TrackPropertyValues,
    intent: Cell<Intent>,
    editable: bool,
    list: gtk::Box,
    empty: gtk::Label,
    values: RefCell<Vec<Value>>,
}

impl Field {
    fn new(name: String, original: TrackPropertyValues, editable: bool) -> (gtk::Box, Rc<Self>) {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.set_margin_top(5);
        row.set_margin_bottom(5);
        let label = gtk::Label::builder()
            .label(&name)
            .xalign(0.0)
            .valign(gtk::Align::Start)
            .width_chars(16)
            .max_width_chars(16)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        label.set_tooltip_text(Some(&name));
        label.set_margin_top(6);
        row.append(&label);
        let list = gtk::Box::new(gtk::Orientation::Vertical, 4);
        list.set_hexpand(true);
        let empty = note("");
        empty.set_margin_top(6);
        list.append(&empty);
        row.append(&list);
        let field = Rc::new(Self {
            name,
            original,
            intent: Cell::new(Intent::Unchanged),
            editable,
            list,
            empty,
            values: RefCell::new(Vec::new()),
        });
        if !editable {
            if let TrackPropertyValues::Common(values) = &field.original {
                if !values.is_empty() {
                    field.empty.set_visible(false);
                    for value in values {
                        let label = gtk::Label::builder()
                            .label(value)
                            .xalign(0.0)
                            .selectable(true)
                            .wrap(true)
                            .wrap_mode(gtk::pango::WrapMode::WordChar)
                            .margin_top(6)
                            .build();
                        field.list.append(&label);
                    }
                    return (row, field);
                }
            }
            field.refresh_note();
            return (row, field);
        }
        if let TrackPropertyValues::Common(values) = &field.original {
            for value in values {
                field.add_value(value);
            }
        }
        field.refresh_note();
        if editable {
            let actions = gtk::Box::new(gtk::Orientation::Horizontal, 2);
            actions.set_valign(gtk::Align::Start);
            let add = icon("list-add-symbolic", "Add a value");
            let clear = icon("edit-clear-symbolic", "Clear this field");
            let weak = Rc::downgrade(&field);
            add.connect_clicked(move |_| {
                if let Some(field) = weak.upgrade() {
                    field.intent.set(Intent::Replace);
                    field.add_value("").grab_focus();
                }
            });
            let weak = Rc::downgrade(&field);
            clear.connect_clicked(move |_| {
                if let Some(field) = weak.upgrade() {
                    field.clear();
                }
            });
            actions.append(&add);
            actions.append(&clear);
            row.append(&actions);
        }
        (row, field)
    }

    fn add_value(self: &Rc<Self>, text: &str) -> gtk::TextView {
        let holder = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let view = gtk::TextView::builder()
            .accepts_tab(false)
            .cursor_visible(self.editable)
            .editable(self.editable)
            .hexpand(true)
            .left_margin(6)
            .right_margin(6)
            .top_margin(4)
            .bottom_margin(4)
            .wrap_mode(gtk::WrapMode::WordChar)
            .build();
        view.update_property(&[gtk::accessible::Property::Label(&self.name)]);
        let buffer = view.buffer();
        buffer.set_text(text);
        let frame = gtk::Frame::new(None);
        if self.name.eq_ignore_ascii_case("comment")
            || self.name.eq_ignore_ascii_case("comments")
            || self.name.to_ascii_lowercase().contains("lyrics")
        {
            let scroll = gtk::ScrolledWindow::builder()
                .min_content_height(82)
                .max_content_height(140)
                .propagate_natural_height(true)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .child(&view)
                .build();
            frame.set_child(Some(&scroll));
        } else {
            frame.set_child(Some(&view));
        }
        frame.set_hexpand(true);
        holder.append(&frame);
        if self.editable {
            let weak = Rc::downgrade(self);
            buffer.connect_changed(move |_| {
                if let Some(field) = weak.upgrade() {
                    field.intent.set(Intent::Replace);
                }
            });
            let remove = icon("list-remove-symbolic", "Remove this value");
            let weak = Rc::downgrade(self);
            let own_row = holder.downgrade();
            remove.connect_clicked(move |_| {
                if let (Some(field), Some(row)) = (weak.upgrade(), own_row.upgrade()) {
                    field.remove_value(&row);
                }
            });
            holder.append(&remove);
        }
        self.list.append(&holder);
        self.values.borrow_mut().push(Value {
            widget: holder,
            buffer,
        });
        self.refresh_note();
        view
    }

    fn remove_value(&self, row: &gtk::Box) {
        let mut values = self.values.borrow_mut();
        let Some(index) = values.iter().position(|value| value.widget == *row) else {
            return;
        };
        self.list.remove(&values.remove(index).widget);
        // Deleting the last original value is an explicit deletion. Discarding
        // a new, unsaved value on a mixed field must not clear its source tags.
        self.intent.set(if values.is_empty() {
            match self.original {
                TrackPropertyValues::Common(_) => pending_removal(&self.original),
                _ => Intent::Unchanged,
            }
        } else {
            Intent::Replace
        });
        drop(values);
        self.refresh_note();
    }

    fn clear(&self) {
        for value in self.values.borrow_mut().drain(..) {
            self.list.remove(&value.widget);
        }
        self.intent.set(pending_removal(&self.original));
        self.refresh_note();
    }

    fn refresh_note(&self) {
        let empty = self.values.borrow().is_empty();
        self.empty.set_visible(empty);
        if empty {
            self.empty
                .set_label(if self.intent.get() == Intent::Remove {
                    "Will be removed when saved"
                } else if self.original == TrackPropertyValues::Mixed {
                    "Different values; adding a value replaces them"
                } else {
                    "Not set"
                });
        }
    }

    fn change(&self) -> Result<Option<Vec<String>>, &'static str> {
        if self.intent.get() != Intent::Replace {
            return field_change(&self.original, self.intent.get(), Vec::new());
        }
        let values = self
            .values
            .borrow()
            .iter()
            .map(|value| {
                let (start, end) = value.buffer.bounds();
                value.buffer.text(&start, &end, true).to_string()
            })
            .collect();
        field_change(&self.original, self.intent.get(), values)
    }
}

fn field_name(text: &str) -> Option<String> {
    let name = text.trim();
    (!name.is_empty()
        && name.len() <= 128
        && !name.contains('=')
        && !name.chars().any(char::is_control))
    .then(|| name.to_lowercase())
}

// Prioritize real metadata, not the alphabetical position of prefilled
// optional fields. A mixed value still carries information about the tracks.
fn field_priority(name: &str, values: &TrackPropertyValues) -> (u8, usize) {
    let preferred = [
        "artist",
        "title",
        "album",
        "track",
        "date",
        "genre",
        "album artist",
    ];
    let name = if name.eq_ignore_ascii_case("tracknumber") {
        "track"
    } else if name.eq_ignore_ascii_case("albumartist") || name.eq_ignore_ascii_case("album_artist")
    {
        "album artist"
    } else {
        name
    };
    let order = preferred
        .iter()
        .position(|field| name.eq_ignore_ascii_case(field));
    let populated = match values {
        TrackPropertyValues::Common(values) => values.iter().any(|value| !value.trim().is_empty()),
        TrackPropertyValues::Mixed => true,
        TrackPropertyValues::Absent => false,
    };
    let group = match (populated, order.is_some()) {
        (true, true) => 0,
        (true, false) => 1,
        (false, true) => 2,
        (false, false) => 3,
    };
    (group, order.unwrap_or(usize::MAX))
}

type Fields = Rc<RefCell<Vec<Rc<Field>>>>;

fn metadata(editable: bool, mut fields: Vec<(String, TrackPropertyValues)>) -> (gtk::Box, Fields) {
    fields.sort_by(|(left, a), (right, b)| {
        field_priority(left, a)
            .cmp(&field_priority(right, b))
            .then_with(|| left.cmp(right))
    });
    let panel = gtk::Box::new(gtk::Orientation::Vertical, 8);
    inset(&panel, 12);
    if editable {
        panel.append(&note(
            "Edit values individually. Only fields you change are written.",
        ));
    }
    let list = gtk::Box::new(gtk::Orientation::Vertical, 1);
    list.set_margin_bottom(6);
    let editors = Rc::new(RefCell::new(Vec::new()));
    for (name, values) in fields {
        let (row, field) = Field::new(name, values, editable);
        list.append(&row);
        editors.borrow_mut().push(field);
    }
    let scroll = gtk::ScrolledWindow::builder()
        .child(&list)
        .vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .build();
    panel.append(&scroll);
    if editable {
        panel.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let new = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let input = gtk::Entry::builder()
            .placeholder_text("Custom tag name")
            .hexpand(true)
            .build();
        input.update_property(&[gtk::accessible::Property::Label("Custom tag name")]);
        let add = gtk::Button::with_label("Add Field");
        let feedback = note("");
        new.append(&input);
        new.append(&add);
        panel.append(&new);
        panel.append(&feedback);

        let fields = editors.clone();
        let input_ref = input.downgrade();
        add.connect_clicked(move |_| {
            let Some(input) = input_ref.upgrade() else {
                return;
            };
            let Some(name) = field_name(&input.text()) else {
                feedback.set_label("Enter a valid tag name.");
                return;
            };
            if fields
                .borrow()
                .iter()
                .any(|field| field.name.to_lowercase() == name)
            {
                feedback.set_label("That field is already listed.");
                return;
            }
            let (row, field) = Field::new(name, TrackPropertyValues::Absent, true);
            list.append(&row);
            field.intent.set(Intent::Replace);
            field.add_value("").grab_focus();
            fields.borrow_mut().push(field);
            feedback.set_label("");
            input.set_text("");
        });
        let add_ref = add.downgrade();
        input.connect_activate(move |_| {
            if let Some(add) = add_ref.upgrade() {
                add.emit_clicked();
            }
        });
    }
    (panel, editors)
}

fn technical(
    details: Vec<(String, String)>,
    check: Option<&flac_verification::Checker>,
    analysis: Option<&crate::track_analysis::AnalysisPane>,
    stream_picker: Option<&gtk::Box>,
    usage: Option<&gtk::Label>,
) -> gtk::ScrolledWindow {
    let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
    inset(&content, 12);
    let grid = gtk::Grid::builder()
        .row_spacing(9)
        .column_spacing(18)
        .build();
    if details.is_empty() {
        grid.attach(
            &note("The player did not report any technical details."),
            0,
            0,
            2,
            1,
        );
    }
    for (i, (name, value)) in details.into_iter().enumerate() {
        let label = note(&name);
        label.set_valign(gtk::Align::Start);
        let value = gtk::Label::builder()
            .label(&value)
            .xalign(0.0)
            .selectable(true)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .hexpand(true)
            .build();
        grid.attach(&label, 0, i as i32, 1, 1);
        grid.attach(&value, 1, i as i32, 1, 1);
    }
    content.append(&grid);
    if let Some(usage) = usage {
        content.append(usage);
    }
    if let Some(check) = check {
        content.append(&check.widget);
    }
    if let Some(analysis) = analysis {
        content.append(&analysis.widget);
    }
    if let Some(stream_picker) = stream_picker {
        content.append(stream_picker);
    }
    gtk::ScrolledWindow::builder()
        .child(&content)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .build()
}

fn usage_statistics(
    service: Arc<dyn FileControl>,
    target: crate::files::TrackActionTarget,
) -> gtk::Label {
    use crate::files::{BatchTwoReply, BatchTwoRequest};
    let label = crate::release_ui::selected_label("");
    label.set_visible(false);
    let weak = label.downgrade();
    glib::spawn_future_local(async move {
        let Ok(BatchTwoReply::Statistics(result)) =
            crate::batch_two_ui::ask(service, BatchTwoRequest::Statistics(target)).await
        else {
            return;
        };
        let Some(label) = weak.upgrade() else {
            return;
        };
        let mut values = vec![format!("Play count: {}", result.play_count)];
        for (name, time) in [
            ("First played", result.first_played_unix_secs),
            ("Last played", result.last_played_unix_secs),
            ("Date added", result.added_unix_secs),
        ] {
            if let Some(date) = time
                .and_then(|value| i64::try_from(value).ok())
                .and_then(|time| glib::DateTime::from_unix_local(time).ok())
                .and_then(|time| time.format("%Y-%m-%d %H:%M").ok())
            {
                values.push(format!("{name}: {date}"));
            }
        }
        if let Some(rating) = result.rating {
            values.push(format!("Rating: {rating}/5"));
        }
        label.set_text(&values.join("\n"));
        label.set_visible(true);
    });
    label
}

fn stream_picker(
    parent: &gtk::Window,
    service: Arc<dyn FileControl>,
    target: crate::files::TrackActionTarget,
) -> gtk::Box {
    use crate::{
        files::{ReleaseReply, ReleaseRequest},
        modal::Modal,
        release_ui::request,
    };
    let panel = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let button = gtk::Button::with_label("Choose Audio Stream…");
    button.set_halign(gtk::Align::Start);
    panel.append(&button);
    let status = note("");
    panel.append(&status);
    let parent = parent.downgrade();
    button.connect_clicked(move |button| {
        let Some(parent) = parent.upgrade() else { return; };
        button.set_sensitive(false);
        status.set_text("Reading audio streams…");
        let (service, target, button, status) =
            (service.clone(), target.clone(), button.clone(), status.clone());
        glib::MainContext::default().spawn_local(async move {
            let streams = match request(service.clone(), ReleaseRequest::AudioStreams(target.clone())).await {
                Ok(ReleaseReply::AudioStreams(streams)) => streams,
                Ok(_) => {
                    status.set_text("The player did not return a list of audio streams.");
                    button.set_sensitive(true);
                    return;
                }
                Err(error) => {
                    status.set_text(&error);
                    button.set_sensitive(true);
                    return;
                }
            };
            if streams.len() < 2 {
                status.set_text("This file does not contain multiple supported audio streams.");
                button.set_sensitive(true);
                return;
            }
            status.set_text("");
            let dialog = Modal::new(&parent, "Choose Audio Stream", 420, 145);
            let descriptions: Vec<_> = streams.iter().map(|stream| {
                format!("Stream {}: {} ({} Hz, {} channels)", stream.index,
                    stream.codec.map_or("Unknown codec", |codec| codec.label()),
                    stream.format.rate, stream.format.channels)
            }).collect();
            let labels: Vec<_> = descriptions.iter().map(String::as_str).collect();
            let picker = gtk::DropDown::from_strings(&labels);
            picker.set_selected(streams.iter().position(|item| item.selected).unwrap_or(0) as u32);
            inset(&picker, 10);
            dialog.content_area().append(&picker);
            dialog.add_button("Cancel", gtk::ResponseType::Cancel);
            dialog.add_button("Use This Stream", gtk::ResponseType::Accept);
            let action = dialog.run_future().await;
            dialog.destroy();
            if action != gtk::ResponseType::Accept {
                button.set_sensitive(true);
                return;
            }
            if let Some(selected) = streams.get(picker.selected() as usize) {
                match request(service, ReleaseRequest::SetAudioStream { target, stream: selected.index }).await {
                    Ok(ReleaseReply::Done) => {
                        status.set_text("The selected stream will be used the next time this row plays. Reopen Properties to refresh its details.");
                        return;
                    }
                    Err(error) => status.set_text(&error),
                    Ok(_) => status.set_text("The player did not confirm the stream selection."),
                }
            }
            button.set_sensitive(true);
        });
    });
    panel
}

const REOPEN_TAGS: &str =
    "Close and reopen Track Properties to read the current tags before trying again.";

fn reviewed_ticket(snapshot: &TrackPropertiesSnapshot) -> Option<u64> {
    if snapshot.editable && !snapshot.entries.is_empty() {
        snapshot.write_ticket
    } else {
        None
    }
}

fn take_tag_write(ticket: &Cell<Option<u64>>, changes: TagMap) -> Option<FileRequest> {
    if changes.is_empty() {
        return None;
    }
    Some(FileRequest::TrackPropertiesSave {
        ticket: ticket.take()?,
        changes,
    })
}

#[derive(Debug, Eq, PartialEq)]
enum WriteFeedback {
    Complete(&'static str),
    Reopen(String),
}

fn write_feedback(result: Result<FileReply, String>, selected: usize) -> WriteFeedback {
    match result {
        Ok(FileReply::TrackPropertiesSaved {
            updated,
            files_written,
            failures,
        }) if selected > 0 && updated <= selected && files_written <= selected => {
            if updated == selected && failures.is_empty() {
                WriteFeedback::Complete(if files_written == 0 {
                    "No tag changes were needed."
                } else {
                    "Saved track properties."
                })
            } else {
                let written = match files_written {
                    0 => "No files were written.".to_owned(),
                    1 => "Tags were written to 1 file.".to_owned(),
                    count => format!("Tags were written to {count} files."),
                };
                let details = failures.join(" · ");
                let summary = format!(
                    "{written} Confirmed {updated} of {selected} selected tracks. {REOPEN_TAGS}"
                );
                WriteFeedback::Reopen(if details.is_empty() {
                    summary
                } else {
                    format!("{summary} {details}")
                })
            }
        }
        Err(reason) => WriteFeedback::Reopen(format!(
            "The player could not confirm the save result. {REOPEN_TAGS} {reason}"
        )),
        Ok(_) => WriteFeedback::Reopen(format!(
            "The player did not confirm the save. {REOPEN_TAGS}"
        )),
    }
}

fn artwork_tab(
    window: &gtk::Window,
    service: Arc<dyn FileControl>,
    target: crate::files::TrackActionTarget,
    flac: Option<&crate::artwork::CoverPane>,
) -> gtk::ScrolledWindow {
    let page = gtk::Box::new(gtk::Orientation::Vertical, 10);
    inset(&page, 12);
    let preview = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    let picture = gtk::Picture::builder()
        .alternative_text("Album artwork preview")
        .width_request(160)
        .height_request(152)
        .valign(gtk::Align::Start)
        .can_shrink(true)
        .build();
    preview.append(&picture);
    let caption = gtk::Box::new(gtk::Orientation::Vertical, 6);
    caption.set_hexpand(true);
    caption.append(&crate::preferences::heading("Album cover"));
    let status = note("");
    caption.append(&status);
    let reload = gtk::Button::with_label("Reload Preview");
    reload.set_halign(gtk::Align::Start);
    caption.append(&reload);
    preview.append(&caption);
    page.append(&preview);
    page.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    page.append(&crate::release_ui::artwork(
        window,
        service.clone(),
        target.clone(),
    ));

    // The original FLAC picture inventory and its guarded detailed editor
    // remain available without creating a second, near-identical main page.
    if let Some(flac) = flac {
        let gallery = gtk::Expander::new(Some("FLAC picture gallery and detailed review"));
        gallery.set_child(Some(&flac.widget));
        page.append(&gallery);
    }

    let generation = Rc::new(Cell::new(0u64));
    let load = Rc::new({
        let image = picture.downgrade();
        let status = status.downgrade();
        move || {
            use crate::files::{BatchThreeReply, BatchThreeRequest};
            let (Some(picture), Some(label)) = (image.upgrade(), status.upgrade()) else {
                return;
            };
            let serial = generation.get().wrapping_add(1);
            generation.set(serial);
            let size = (256 * picture.scale_factor().max(1)).min(1024);
            picture.set_paintable(None::<&gtk::gdk::Texture>);
            label.set_label("Loading album artwork…");
            let (service, target, image, status, generation) = (
                service.clone(),
                target.clone(),
                image.clone(),
                status.clone(),
                generation.clone(),
            );
            glib::spawn_future_local(async move {
                let (texture, detail) = match crate::batch_three_ui::ask(
                    service,
                    BatchThreeRequest::ResolveAlbumArtwork { target },
                )
                .await
                {
                    Ok(BatchThreeReply::AlbumArtwork(Some(bytes))) => {
                        let result = gio::spawn_blocking(move || {
                            let stream =
                                gio::MemoryInputStream::from_bytes(&glib::Bytes::from_owned(bytes));
                            gtk::gdk_pixbuf::Pixbuf::from_stream_at_scale(
                                &stream,
                                size,
                                size,
                                true,
                                None::<&gio::Cancellable>,
                            )
                            .map(|pixbuf| gtk::gdk::Texture::for_pixbuf(&pixbuf))
                        })
                        .await;
                        match result {
                            Ok(Ok(texture)) => (Some(texture), String::new()),
                            _ => (None, "The album artwork could not be decoded.".into()),
                        }
                    }
                    Ok(BatchThreeReply::AlbumArtwork(None)) => {
                        (None, "No album artwork was found.".into())
                    }
                    Err(error) => (None, error),
                    _ => (None, "The player did not return album artwork.".into()),
                };
                if generation.get() == serial {
                    if let (Some(picture), Some(label)) = (image.upgrade(), status.upgrade()) {
                        picture.set_paintable(texture.as_ref());
                        label.set_label(&detail);
                    }
                }
            });
        }
    });
    let on_show = load.clone();
    page.connect_map(move |_| on_show());
    reload.connect_clicked(move |_| load());
    gtk::ScrolledWindow::builder()
        .child(&page)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .build()
}

fn dialog(
    parent: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    snapshot: TrackPropertiesSnapshot,
    notice: glib::WeakRef<gtk::Label>,
    navigation: &Navigation,
) -> crate::overlay_dialog::Sheet {
    let source = navigation.source(&snapshot.entries);
    let title = source.as_ref().map_or_else(
        || "Track Properties".to_owned(),
        |source| format!("Track Properties: {source}"),
    );
    let window = crate::overlay_dialog::Sheet::new(parent, &title, 710, 545, false);
    let host_win = window
        .host_window()
        .unwrap_or_else(|| parent.clone().upcast());
    let owner = window.downgrade();
    window.on_escape(move || {
        if let Some(window) = owner.upgrade() {
            window.close();
        }
    });
    let write_in_flight = Rc::new(Cell::new(false));
    // Check before the close handlers that release the other panes.
    let close_guard = write_in_flight.clone();
    window.connect_close_request(move || {
        if close_guard.get() {
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let selected = snapshot.entries.len();
    let write_ticket = reviewed_ticket(&snapshot);
    let editable = write_ticket.is_some();
    let heading = note(if selected == 1 {
        "1 track"
    } else {
        "Selected tracks"
    });
    inset(&heading, 8);
    heading.set_selectable(true);
    if let Some(path) = source {
        heading.set_text(&path);
    }
    root.append(&heading);
    let tabs = gtk::Notebook::new();
    tabs.set_vexpand(true);
    let flac = flac_verification::target(&snapshot)
        .map(|entry| flac_verification::Checker::new(service.clone(), entry));
    if let Some(check) = flac.clone() {
        window.connect_close_request(move || {
            check.cancel();
            glib::Propagation::Proceed
        });
    }
    let stream_picker = snapshot
        .analysis_track
        .as_ref()
        .filter(|target| target.key.range == ddb_plugin_api::TrackRange::default())
        .map(|target| stream_picker(&host_win, service.clone(), target.clone()));
    let analysis = snapshot
        .analysis_track
        .map(|target| crate::track_analysis::AnalysisPane::new(service.clone(), target));
    if let Some(analysis) = analysis.clone() {
        window.connect_close_request(move || {
            analysis.close();
            glib::Propagation::Proceed
        });
    }

    let cue_reload = snapshot
        .cue_reload_track
        .map(|target| crate::cue_reload::ReloadPane::new(service.clone(), target));
    if let Some(pane) = cue_reload.clone() {
        window.connect_close_request(move || {
            pane.close();
            glib::Propagation::Proceed
        });
    }
    let artwork_target = snapshot.artwork_track;
    let artwork = artwork_target
        .as_ref()
        .filter(|_| snapshot.can_verify_flac)
        .map(|target| crate::artwork::CoverPane::new(&host_win, service.clone(), target.clone()));
    if let Some(artwork) = artwork.clone() {
        window.connect_close_request(move || {
            artwork.close();
            glib::Propagation::Proceed
        });
    }
    let usage = if let [entry] = snapshot.entries.as_slice() {
        let state = navigation.player.snapshot();
        state
            .tabs
            .iter()
            .flat_map(|tab| tab.entries.iter())
            .find(|row| row.id == *entry)
            .map(|row| {
                usage_statistics(
                    service.clone(),
                    crate::files::TrackActionTarget {
                        entry: *entry,
                        key: row.track.key.clone(),
                    },
                )
            })
    } else {
        None
    };
    let mut statistics = snapshot.technical;
    if let [entry] = snapshot.entries.as_slice() {
        let (label, names) = ("Encoder", ["encoder", "encoded by", "tenc"]);
        if !statistics
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case(label))
        {
            let value = snapshot
                .fields
                .iter()
                .find_map(|(key, values)| match values {
                    TrackPropertyValues::Common(values)
                        if names.iter().any(|name| key.eq_ignore_ascii_case(name))
                            && !values.is_empty() =>
                    {
                        Some(values.join("; "))
                    }
                    _ => None,
                });
            statistics.push((label.into(), value.unwrap_or_else(|| "Not reported".into())));
        }
        let head = navigation.player.snapshot().playhead;
        if head.entry == Some(*entry) {
            if !statistics.iter().any(|(name, _)| name == "Source format") {
                if let Some(codec) = head.source_codec {
                    statistics.push(("Source format".into(), codec.label().into()));
                }
            }
            if !statistics
                .iter()
                .any(|(name, _)| name.to_ascii_lowercase().contains("bitrate"))
            {
                if let Some(kbps) = head.source_file_kbps {
                    statistics.push(("Average whole-file bitrate".into(), format!("{kbps} kb/s")));
                }
            }
        }
    }
    let (metadata, fields) = metadata(editable, snapshot.fields);
    tabs.append_page(&metadata, Some(&gtk::Label::new(Some("Metadata"))));
    tabs.append_page(
        &technical(
            statistics,
            flac.as_deref(),
            analysis.as_deref(),
            stream_picker.as_ref(),
            usage.as_ref(),
        ),
        Some(&gtk::Label::new(Some("Properties / Statistics"))),
    );
    if let Some(target) = artwork_target {
        let page = artwork_tab(&host_win, service.clone(), target, artwork.as_deref());
        tabs.append_page(&page, Some(&gtk::Label::new(Some("Artwork"))));
    }
    if let Some(cue_reload) = cue_reload {
        let scroll = gtk::ScrolledWindow::builder()
            .child(&cue_reload.widget)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();
        tabs.append_page(&scroll, Some(&gtk::Label::new(Some("CUE Sheet"))));
    }
    root.append(&tabs);
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    footer.add_css_class("ddb-status");
    footer.add_css_class("ddb-prefs-footer");
    let feedback = note(if editable {
        ""
    } else {
        snapshot
            .read_only_reason
            .as_deref()
            .unwrap_or(if snapshot.editable {
                "A verified tag review was not available. Close and reopen Track Properties."
            } else {
                "These tags are read-only."
            })
    });
    feedback.set_hexpand(true);
    let close = gtk::Button::with_label("Close");
    close.add_css_class("ddb-pill-btn");
    for (label, offset) in [("Previous Track", -1), ("Next Track", 1)] {
        let button = gtk::Button::with_label(label);
        button.add_css_class("ddb-pill-btn");
        let next = navigation.neighbor(&snapshot.entries, offset);
        button.set_sensitive(next.is_some());
        let navigator = navigation.clone();
        let current = window.downgrade();
        let fields = fields.clone();
        let editing = write_in_flight.clone();
        let status = feedback.clone();
        button.connect_clicked(move |_| {
            let (Some(id), Some(current)) = (next, current.upgrade()) else {
                return;
            };
            if editing.get() {
                return;
            }
            if fields
                .borrow()
                .iter()
                .any(|field| !matches!(field.change(), Ok(None)))
            {
                status.set_text(
                    "Save your changes or close this dialog before moving to another track.",
                );
                return;
            }
            navigator.open(vec![id], Some(current));
        });
        footer.append(&button);
    }
    footer.append(&feedback);
    footer.append(&close);
    let weak = window.downgrade();
    close.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });

    if let Some(ticket) = write_ticket {
        let write_ticket = Cell::new(Some(ticket));
        let save = gtk::Button::with_label("Save Tags");
        save.add_css_class("suggested-action");
        save.add_css_class("ddb-pill-primary");
        footer.append(&save);
        let weak_save = save.downgrade();
        tabs.connect_switch_page(move |_, _, index| {
            if let Some(save) = weak_save.upgrade() {
                save.set_visible(index == 0);
            }
        });
        let owner = window.downgrade();
        save.connect_clicked(move |button| {
            if write_ticket.get().is_none() {
                return;
            }
            if flac.as_ref().is_some_and(|check| check.busy()) {
                feedback
                    .set_label("Wait for or cancel the FLAC checksum check before writing tags.");
                return;
            }
            let mut changes = TagMap::new();
            for field in fields.borrow().iter() {
                match field.change() {
                    Ok(Some(values)) => {
                        changes.insert(field.name.clone(), values);
                    }
                    Ok(None) => {}
                    Err(reason) => {
                        feedback.set_label(&format!("{}: {reason}.", field.name));
                        return;
                    }
                }
            }
            let Some(request) = take_tag_write(&write_ticket, changes) else {
                feedback.set_label("No changes to save.");
                return;
            };
            write_in_flight.set(true);
            close.set_sensitive(false);
            button.set_sensitive(false);
            tabs.set_sensitive(false);
            feedback.set_label("Saving tags…");
            let service = service.clone();
            let feedback = feedback.clone();
            let tabs = tabs.clone();
            let window = owner.clone();
            let notice = notice.clone();
            let close = close.clone();
            let write_in_flight = write_in_flight.clone();
            glib::MainContext::default().spawn_local(async move {
                let result = write_feedback(ask(service, request).await, selected);
                write_in_flight.set(false);
                close.set_sensitive(true);
                match result {
                    WriteFeedback::Complete(message) => {
                        if let Some(notice) = notice.upgrade() {
                            notice.set_label(message);
                        }
                        if let Some(window) = window.upgrade() {
                            window.close();
                        }
                    }
                    WriteFeedback::Reopen(message) => {
                        feedback.set_label(&message);
                        // The draft remains readable, but this reviewed ticket
                        // is spent even if no file was written or the reply was lost.
                        tabs.set_sensitive(true);
                    }
                }
            });
        });
    }
    root.append(&footer);
    window.set_child(Some(&root));
    window
}

#[derive(Clone)]
struct Navigation {
    parent: glib::WeakRef<gtk::ApplicationWindow>,
    notice: glib::WeakRef<gtk::Label>,
    service: Arc<dyn FileControl>,
    player: Arc<dyn ddb_core::Control>,
    pending: Rc<Cell<bool>>,
    opened: Rc<RefCell<crate::overlay_dialog::WeakSheet>>,
}

impl Navigation {
    fn source(&self, ids: &[EntryId]) -> Option<String> {
        let [id] = ids else { return None };
        let state = self.player.snapshot();
        let entry = state
            .tabs
            .iter()
            .flat_map(|tab| tab.entries.iter())
            .find(|entry| &entry.id == id)?;
        let uri = &entry.track.key.uri;
        Some(
            gio::File::for_uri(uri)
                .path()
                .map_or_else(|| uri.clone(), |path| path.display().to_string()),
        )
    }

    fn neighbor(&self, ids: &[EntryId], offset: isize) -> Option<EntryId> {
        let [id] = ids else { return None };
        let state = self.player.snapshot();
        let tab = state.tabs.iter().find(|tab| {
            Some(tab.id) == state.active && tab.entries.iter().any(|entry| &entry.id == id)
        })?;
        let at = tab.entries.iter().position(|entry| &entry.id == id)?;
        tab.entries
            .get(at.checked_add_signed(offset)?)
            .map(|entry| entry.id)
    }

    fn open(&self, entries: Vec<EntryId>, previous: Option<crate::overlay_dialog::Sheet>) {
        if self.pending.replace(true) {
            return;
        }
        let navigator = self.clone();
        glib::spawn_future_local(async move {
            let reply = ask(
                navigator.service.clone(),
                FileRequest::TrackPropertiesLoad {
                    entries: entries.clone(),
                },
            )
            .await;
            navigator.pending.set(false);
            match reply {
                Ok(FileReply::TrackProperties(snapshot)) if snapshot.entries == entries => {
                    if let Some(parent) = navigator.parent.upgrade() {
                        if previous.as_ref().is_some_and(|window| !window.is_visible()) {
                            return;
                        }
                        if let Some(notice) = navigator.notice.upgrade() {
                            notice.set_label("");
                        }
                        if let Some(previous) = previous {
                            previous.close();
                        }
                        let properties = dialog(
                            &parent,
                            navigator.service.clone(),
                            snapshot,
                            navigator.notice.clone(),
                            &navigator,
                        );
                        navigator.opened.replace(properties.downgrade());
                        properties.present();
                    }
                }
                other => {
                    let message = other.err().unwrap_or_else(|| {
                        "The player did not return properties for the selected tracks.".into()
                    });
                    if let Some(host) = previous.as_ref().and_then(|s| s.host_window()) {
                        crate::release_ui::report(&host, "Track Properties", message).await;
                    } else if let Some(notice) = navigator.notice.upgrade() {
                        notice.set_label(&message);
                    }
                }
            }
        });
    }
}

pub(crate) fn install(
    window: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
    player: Arc<dyn ddb_core::Control>,
    notice: &gtk::Label,
    selected: impl Fn() -> Result<Vec<EntryId>, String> + 'static,
) {
    let navigation = Navigation {
        parent: window.downgrade(),
        notice: notice.downgrade(),
        service,
        player,
        pending: Rc::new(Cell::new(false)),
        opened: Rc::new(RefCell::new(crate::overlay_dialog::WeakSheet::default())),
    };
    chrome::action(window, "track-properties", move || {
        if let Some(window) = navigation.opened.borrow().upgrade() {
            window.present();
            return;
        }
        match selected() {
            Ok(entries) => navigation.open(entries, None),
            Err(reason) => {
                if let Some(notice) = navigation.notice.upgrade() {
                    notice.set_label(&reason);
                }
            }
        }
    });
    if let Some(app) = window.application() {
        app.set_accels_for_action("win.track-properties", &["<Alt>Return", "<Alt>KP_Enter"]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn populated_track_tags_precede_empty_sort_fields() {
        let present = TrackPropertyValues::Common(vec!["A value".into()]);
        let absent = TrackPropertyValues::Absent;
        let mixed = TrackPropertyValues::Mixed;
        assert!(field_priority("artist", &present) < field_priority("title", &present));
        assert!(field_priority("title", &present) < field_priority("album sort", &absent));
        assert!(field_priority("genre", &mixed) < field_priority("title sort", &absent));
        assert!(field_priority("Comment", &present) < field_priority("genre", &absent));
        assert_eq!(
            field_priority("album_artist", &present),
            field_priority("album artist", &present)
        );
    }

    #[test]
    fn only_a_reviewed_edit_can_dispatch_a_single_ticket_without_ids() {
        let mut snapshot = TrackPropertiesSnapshot {
            entries: vec![EntryId(17), EntryId(25)],
            fields: Vec::new(),
            technical: Vec::new(),
            editable: true,
            write_ticket: None,
            read_only_reason: None,
            can_verify_flac: false,
            analysis_track: None,
            cue_reload_track: None,
            artwork_track: None,
        };
        assert_eq!(reviewed_ticket(&snapshot), None);
        snapshot.write_ticket = Some(9102);
        snapshot.editable = false;
        assert_eq!(reviewed_ticket(&snapshot), None);
        snapshot.editable = true;
        let ticket = Cell::new(reviewed_ticket(&snapshot));
        assert!(take_tag_write(&ticket, TagMap::new()).is_none());
        assert_eq!(
            ticket.get(),
            Some(9102),
            "validation/no changes do not spend a review"
        );

        let changed = TagMap::from([("title".into(), vec!["Synthetic".into()])]);
        let Some(FileRequest::TrackPropertiesSave {
            ticket: submitted,
            changes,
        }) = take_tag_write(&ticket, changed.clone())
        else {
            panic!("expected exactly one checked write request");
        };
        assert_eq!(submitted, 9102);
        assert_eq!(changes, changed);
        assert!(take_tag_write(&ticket, changed.clone()).is_none());
        assert!(take_tag_write(&Cell::new(None), changed).is_none());
        snapshot.entries.clear();
        assert_eq!(reviewed_ticket(&snapshot), None);
    }

    #[test]
    fn tag_receipts_distinguish_writes_readback_and_unknown_outcomes() {
        let saved = |updated, files_written, failures: Vec<String>| {
            Ok(FileReply::TrackPropertiesSaved {
                updated,
                files_written,
                failures,
            })
        };
        assert_eq!(
            write_feedback(saved(2, 1, vec![]), 2),
            WriteFeedback::Complete("Saved track properties.")
        );
        assert_eq!(
            write_feedback(saved(2, 0, vec![]), 2),
            WriteFeedback::Complete("No tag changes were needed.")
        );

        let reread = |receipt| {
            let WriteFeedback::Reopen(message) = write_feedback(receipt, 2) else {
                panic!("a new review is required");
            };
            assert!(message.contains(REOPEN_TAGS));
            message
        };
        let untouched = reread(saved(0, 0, vec!["Original file changed".into()]));
        assert!(untouched.contains("No files were written."));
        assert!(untouched.contains("Original file changed"));
        let partial = reread(saved(1, 1, vec!["Second file rejected".into()]));
        assert!(partial.contains("Tags were written to 1 file."));
        assert!(partial.contains("Confirmed 1 of 2 selected tracks."));
        let readback = reread(saved(2, 1, vec!["Could not refresh tag display".into()]));
        assert!(readback.contains("Tags were written to 1 file."));
        assert!(readback.contains("Could not refresh tag display"));
        let unconfirmed = reread(saved(0, 1, vec!["Could not confirm the edit".into()]));
        assert!(unconfirmed.contains("Tags were written to 1 file."));
        assert!(!unconfirmed.contains("No files were written"));
        for reply in [
            Err("The review expired".into()),
            Ok(FileReply::Done),
            saved(3, 0, vec![]),
        ] {
            let unknown = reread(reply);
            assert!(!unknown.contains("No files were written"));
            assert!(unknown.contains("not confirm"));
        }
    }

    #[test]
    fn unchanged_and_mixed_tags_are_distinct_from_explicit_removal() {
        let values = vec!["A".into(), "B\nsecond line".into()];
        let common = TrackPropertyValues::Common(values.clone());
        assert_eq!(
            field_change(&common, Intent::Unchanged, Vec::new()),
            Ok(None)
        );
        assert_eq!(field_change(&common, Intent::Replace, values), Ok(None));
        assert_eq!(
            field_change(&TrackPropertyValues::Mixed, Intent::Unchanged, Vec::new()),
            Ok(None)
        );
        assert_eq!(
            field_change(&TrackPropertyValues::Mixed, Intent::Remove, Vec::new()),
            Ok(Some(Vec::new()))
        );
        assert_eq!(
            field_change(&common, Intent::Remove, Vec::new()),
            Ok(Some(Vec::new()))
        );
        assert_eq!(
            field_change(&TrackPropertyValues::Absent, Intent::Remove, Vec::new()),
            Ok(None)
        );
        assert!(field_change(&TrackPropertyValues::Mixed, Intent::Replace, Vec::new()).is_err());
        assert!(field_change(&common, Intent::Replace, vec![String::new()]).is_err());
        let changed = vec!["B\nsecond line".into(), " A ".into()];
        assert_eq!(
            field_change(&common, Intent::Replace, changed.clone()),
            Ok(Some(changed))
        );
    }

    #[test]
    fn custom_names_are_normalized_without_allowing_control_characters() {
        assert_eq!(field_name(" Label "), Some("label".into()));
        assert_eq!(field_name("field\nname"), None);
        assert_eq!(field_name("field=name"), None);
    }
}
