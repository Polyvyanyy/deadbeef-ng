//! Lazy playlist columns and cancellable search projections.
use crate::model::{PlaybackMarker, PlaylistModel, PlaylistSnapshot};
use ddb_core::{
    search::{Mode, Query},
    tf::{Context, Program, Rendered},
};
use ddb_plugin_api::{Entry, EntryId, Track};
use gtk::{gio, glib, pango, prelude::*, subclass::prelude::*};
use serde::{Deserialize, Serialize};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlaylistSettings {
    pub columns: Vec<Column>,
    #[serde(default)]
    pub grouping: Option<Grouping>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Column {
    pub title: String,
    pub format: String,
    /// This column displays a playback icon instead of evaluating a title format.
    #[serde(default)]
    pub playback_marker: bool,
    #[serde(default)]
    pub right_aligned: bool,
    #[serde(default)]
    pub expand: bool,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Grouping {
    /// Consecutive tracks with the same nonempty key share a section.
    pub key: String,
    /// Independent display expression. The most common rendered label wins.
    pub label: String,
}

impl Default for PlaylistSettings {
    fn default() -> Self {
        let column = |title: &str, format: &str, right_aligned, expand| Column {
            title: title.into(),
            format: format.into(),
            playback_marker: false,
            right_aligned,
            expand,
        };
        Self {
            columns: vec![
                Column {
                    playback_marker: true,
                    ..column("♪", "", true, false)
                },
                column(
                    "Artist / Album",
                    "$if2(%artist%,'Unknown Artist')[ ' / '%album%]",
                    false,
                    false,
                ),
                column("Track", "%track number%", true, false),
                column("Title", "%title%", false, true),
                column("Duration", "%length%", true, false),
            ],
            grouping: Some(Grouping {
                key: "$if(%album%,%album artist%' | '%album%,)".into(),
                label: "$if(%album artist%,%album artist%' · ',)%album%[ '('%date%')']".into(),
            }),
        }
    }
}

fn compile(source: &str) -> Result<Program, &'static str> {
    if source.len() > 2048 {
        return Err("playlist format is too long");
    }
    Program::compile(source).map_err(|_| "invalid playlist title formatting")
}

impl PlaylistSettings {
    pub(crate) fn compact() -> Self {
        let mut options = Self::default();
        options
            .columns
            .retain(|column| matches!(column.title.as_str(), "Title" | "Duration"));
        options.grouping = None;
        options
    }

    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if self.columns.is_empty() || self.columns.len() > 16 {
            return Err("expected one to sixteen playlist columns");
        }
        for column in &self.columns {
            if column.title.trim().is_empty()
                || column.title.len() > 160
                || column.title.chars().any(char::is_control)
            {
                return Err("invalid playlist column title");
            }
            if !column.is_playback_marker() {
                compile(&column.format)?;
            }
        }
        if let Some(grouping) = &self.grouping {
            compile(&grouping.key)?;
            compile(&grouping.label)?;
        }
        Ok(())
    }
}

impl Column {
    fn is_playback_marker(&self) -> bool {
        // Existing Classic layouts may have the old built-in index placeholder.
        self.playback_marker || (self.title == "♪" && self.format == "%list_index%")
    }
}

#[derive(Clone)]
pub(crate) struct TrackLength(Program);

impl TrackLength {
    pub(crate) fn new() -> Self {
        Self(Program::compile("%length_seconds_fp%").expect("valid track length format"))
    }

    pub(crate) fn millis(&self, track: &Track) -> Option<u64> {
        // Use the same length fields and fallbacks as the Duration column.
        let ctx = Context {
            track: Some(track),
            ..Context::default()
        };
        self.0.render(&ctx).ok().and_then(|r| parse_millis(&r.text))
    }
}

#[derive(Clone)]
struct GroupFormats {
    key: Program,
    label: Program,
    length: TrackLength,
}

impl GroupFormats {
    fn new(group: &Grouping) -> Result<Self, &'static str> {
        Ok(Self {
            key: compile(&group.key)?,
            label: compile(&group.label)?,
            length: TrackLength::new(),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Row {
    Track(usize),
    Group(Arc<str>),
}

#[derive(Default)]
struct Results {
    source: PlaylistSnapshot,
    rows: Vec<Row>,
    matched: usize,
}

impl Results {
    fn row(&self, position: u32) -> Option<&Row> {
        self.rows.get(position as usize)
    }
}

fn context(source: &PlaylistSnapshot, index: usize) -> Context<'_> {
    Context {
        track: source.entries.get(index).map(|entry| entry.track.as_ref()),
        playlist: Some(&source.name),
        list_index: Some(index + 1),
        list_total: Some(source.entries.len()),
        ..Context::default()
    }
}

struct GroupStats {
    key: String,
    header: usize,
    count: usize,
    known: usize,
    millis: u64,
    labels: BTreeMap<String, (usize, usize)>,
}

impl GroupStats {
    fn update(&mut self, formats: &GroupFormats, ctx: &Context<'_>, index: usize) {
        self.count += 1;
        if let Some(title) = formats.label.render(ctx).ok().map(|r| r.text) {
            let title = title.chars().take(512).collect::<String>();
            if !title.trim().is_empty() {
                self.labels.entry(title).or_insert((0, index)).0 += 1;
            }
        }
        if let Some(known) = ctx.track.and_then(|track| formats.length.millis(track)) {
            self.known += 1;
            self.millis = self.millis.saturating_add(known);
        }
    }

    fn finish(self, rows: &mut [Row]) {
        let title = self
            .labels
            .into_iter()
            .max_by_key(|(_, (count, first))| (*count, std::cmp::Reverse(*first)))
            .map_or(self.key, |(label, _)| label);
        let secs = self.millis.saturating_add(500) / 1000;
        let duration = if secs >= 3600 {
            format!("{}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
        } else {
            format!("{}:{:02}", secs / 60, secs % 60)
        };
        let counts = if self.count == 1 {
            "1 track".to_owned()
        } else {
            format!("{} tracks", self.count)
        };
        let label = match self.known {
            0 => format!("{title} · {counts}"),
            n if n == self.count => format!("{title} · {counts} · {duration}"),
            _ => format!("{title} · {counts} · {duration} known"),
        };
        rows[self.header] = Row::Group(label.into());
    }
}

fn parse_millis(value: &str) -> Option<u64> {
    let (secs, fraction) = value.split_once('.').unwrap_or((value, ""));
    let millis = match fraction.len() {
        0 => 0,
        n @ 1..=3 => fraction
            .parse::<u64>()
            .ok()?
            .checked_mul(10_u64.pow(3 - n as u32))?,
        _ => return None,
    };
    secs.parse::<u64>()
        .ok()?
        .checked_mul(1000)?
        .checked_add(millis)
}

fn project(
    source: PlaylistSnapshot,
    query: Option<Query>,
    grouping: Option<GroupFormats>,
    cancelled: impl Fn() -> bool,
) -> Option<Results> {
    let mut rows = Vec::with_capacity(source.entries.len());
    let mut matched = 0;
    let mut group: Option<GroupStats> = None;
    for (index, entry) in source.entries.iter().enumerate() {
        if index % 128 == 0 && cancelled() {
            return None;
        }
        if query
            .as_ref()
            .is_some_and(|query| query.score(&entry.track).is_none())
        {
            continue;
        }
        if let Some(formats) = &grouping {
            let ctx = context(&source, index);
            let key = formats.key.render(&ctx).map(|r| r.text).unwrap_or_default();
            if group.as_ref().is_some_and(|old| old.key != key) {
                if let Some(old) = group.take() {
                    old.finish(&mut rows);
                }
            }
            if !key.trim().is_empty() {
                let stats = group.get_or_insert_with(|| {
                    let header = rows.len();
                    rows.push(Row::Group("".into()));
                    GroupStats {
                        key,
                        header,
                        count: 0,
                        known: 0,
                        millis: 0,
                        labels: BTreeMap::new(),
                    }
                });
                stats.update(formats, &ctx, index);
            }
        }
        rows.push(Row::Track(index));
        matched += 1;
    }
    if let Some(group) = group {
        group.finish(&mut rows);
    }
    Some(Results {
        source,
        rows,
        matched,
    })
}

#[derive(Clone)]
struct CellRow {
    row: Row,
    source: PlaylistSnapshot,
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Projection {
        pub(super) results: RefCell<Results>,
        pub(super) materialized: Cell<u64>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Projection {
        const NAME: &'static str = "DdbPlaylistProjection";
        type Type = super::Projection;
        type Interfaces = (gio::ListModel,);
    }
    impl ObjectImpl for Projection {}
    impl gio::subclass::prelude::ListModelImpl for Projection {
        fn item_type(&self) -> glib::Type {
            glib::BoxedAnyObject::static_type()
        }

        fn n_items(&self) -> u32 {
            self.results
                .borrow()
                .rows
                .len()
                .try_into()
                .unwrap_or(u32::MAX)
        }

        fn item(&self, position: u32) -> Option<glib::Object> {
            let results = self.results.borrow();
            let row = results.row(position)?.clone();
            self.materialized.set(self.materialized.get() + 1);
            Some(
                glib::BoxedAnyObject::new(CellRow {
                    row,
                    source: results.source.clone(),
                })
                .upcast(),
            )
        }
    }
}

glib::wrapper! {
    #[doc(hidden)]
    pub struct Projection(ObjectSubclass<imp::Projection>) @implements gio::ListModel;
}

impl Projection {
    fn replace(&self, results: Results) {
        let old = self.n_items();
        self.imp().results.replace(results);
        self.items_changed(0, old, self.n_items());
    }

    fn entry(&self, position: u32) -> Option<Entry> {
        let data = self.imp().results.borrow();
        let Row::Track(i) = data.row(position)? else {
            return None;
        };
        data.source.entries.get(*i).cloned()
    }
}

fn render(label: &gtk::Label, formatted: Rendered) {
    label.set_label(&formatted.text);
    let spans = pango::AttrList::new();
    for style in formatted.styles {
        if let Some([red, green, blue]) = style.style.rgb {
            let mut attr = pango::AttrColor::new_foreground(
                u16::from(red) * 257,
                u16::from(green) * 257,
                u16::from(blue) * 257,
            );
            attr.set_start_index(style.start.try_into().unwrap_or(u32::MAX));
            attr.set_end_index(style.end.try_into().unwrap_or(u32::MAX));
            spans.insert(attr);
        } else if style.style.tint != 0 {
            // Stay within the current theme's foreground color.
            let factor = (1.0f32 - 0.15 * f32::from(style.style.tint).abs()).clamp(0.4, 1.0);
            let mut attr = pango::AttrInt::new_foreground_alpha((factor * 65_535.0).round() as u16);
            attr.set_start_index(style.start.try_into().unwrap_or(u32::MAX));
            attr.set_end_index(style.end.try_into().unwrap_or(u32::MAX));
            spans.insert(attr);
        }
    }
    label.set_attributes(Some(&spans));
}

fn column_label(column: &Column, sizes: &gtk::SizeGroup) -> gtk::Label {
    let chars = match column.title.as_str() {
        "♪" => 3,
        "Track" => 6,
        "Artist / Album" => 23,
        _ if column.right_aligned => 9,
        _ if column.expand => 22,
        _ => 14,
    };
    let label = gtk::Label::builder()
        .xalign(if column.right_aligned { 1.0 } else { 0.0 })
        .ellipsize(pango::EllipsizeMode::End)
        .width_chars(chars)
        .max_width_chars(chars)
        .hexpand(column.expand)
        .build();
    sizes.add_widget(&label);
    label
}

#[derive(Default)]
struct BoundRows(BTreeMap<usize, (EntryId, glib::WeakRef<gtk::Box>)>);

impl BoundRows {
    fn paint(cells: &gtk::Box, marker: Option<PlaybackMarker>) {
        if marker.is_some() {
            cells.add_css_class("ddb-current-track");
        } else {
            cells.remove_css_class("ddb-current-track");
        }
        let mut child = cells.first_child();
        while let Some(widget) = child.take() {
            child = widget.next_sibling();
            if let Some(icon) = widget.downcast_ref::<gtk::Image>() {
                let (name, label) = marker.map(PlaybackMarker::icon).unzip();
                icon.set_icon_name(name);
                icon.set_tooltip_text(label);
            }
        }
    }

    fn refresh(&mut self, playback: Option<(EntryId, PlaybackMarker)>) {
        self.0.retain(|_, (id, cells)| {
            let Some(cells) = cells.upgrade() else {
                return false;
            };
            Self::paint(
                &cells,
                playback
                    .filter(|(active, _)| *id == *active)
                    .map(|(_, marker)| marker),
            );
            true
        });
    }
}

fn row_context(
    cells: &gtk::Box,
    item: &gtk::ListItem,
    selection: glib::WeakRef<gtk::SingleSelection>,
    bookmarks: Option<Rc<crate::bookmarks::Actions>>,
) {
    let cells_ref = cells.downgrade();
    let item = item.downgrade();
    let right = gtk::GestureClick::builder().button(3).build();
    right.connect_pressed(move |gesture, n_press, x, y| {
        if n_press != 1 {
            return;
        }
        let (Some(cells), Some(item)) = (cells_ref.upgrade(), item.upgrade()) else {
            return;
        };
        let window = cells.root().and_downcast::<gtk::ApplicationWindow>();
        let actions = [
            (
                "Track Spectrogram…",
                "track-spectrogram-entry",
                "win.track-spectrogram-entry",
            ),
            ("Convert to WAV…", "convert-entry", "win.convert-entry"),
        ]
        .into_iter()
        .filter(|(_, name, _)| {
            window
                .as_ref()
                .is_some_and(|window| window.lookup_action(name).is_some())
        })
        .collect::<Vec<_>>();
        if cells.last_child().is_some_and(|w| w.is::<gtk::Popover>()) {
            return;
        }
        let target = item.item().and_downcast::<glib::BoxedAnyObject>();
        let Some(entry) = target.as_ref().and_then(|target| {
            let row = target.borrow::<CellRow>();
            let Row::Track(index) = row.row else {
                return None;
            };
            row.source.entries.get(index).cloned()
        }) else {
            return;
        };
        let bookmarks = bookmarks.as_ref().filter(|actions| actions.for_row(&entry));
        if actions.is_empty() && bookmarks.is_none() {
            return;
        }
        gesture.set_state(gtk::EventSequenceState::Claimed);
        if let Some(selection) = selection.upgrade() {
            selection.set_selected(item.position());
        }
        let popup = gtk::Popover::new();
        popup.set_has_arrow(false);
        popup.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        let menu = gtk::Box::new(gtk::Orientation::Vertical, 3);
        let has_track_actions = !actions.is_empty();
        for (title, _, action) in actions {
            let item = gtk::Button::with_label(title);
            item.set_has_frame(false);
            let anchor = cells.downgrade();
            let weak = popup.downgrade();
            let id = entry.id;
            item.connect_clicked(move |_| {
                // Resolve the GTK action before its anchor becomes unparented.
                if let Some(anchor) = anchor.upgrade() {
                    let _ = anchor.activate_action(action, Some(&id.0.to_variant()));
                }
                if let Some(popup) = weak.upgrade() {
                    popup.popdown();
                }
            });
            menu.append(&item);
        }
        if let Some(actions) = bookmarks {
            if has_track_actions {
                menu.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
            }
            actions.append_rows(&menu, &popup, &entry);
        }
        popup.set_child(Some(&menu));
        popup.set_parent(&cells);
        popup.connect_closed(|popup| {
            let popup = popup.downgrade();
            glib::idle_add_local_once(move || {
                if let Some(popup) = popup.upgrade() {
                    popup.unparent();
                }
            });
        });
        popup.popup();
    });
    cells.add_controller(right);
}

fn paint_row_parity(cells: &gtk::Box, position: u32) {
    if position != gtk::INVALID_LIST_POSITION && position % 2 != 0 {
        cells.add_css_class("ddb-odd");
    } else {
        cells.remove_css_class("ddb-odd");
    }
}

fn make_columns(
    columns: &[Column],
    selection: &gtk::SingleSelection,
    source: &PlaylistModel,
    bound: Rc<RefCell<BoundRows>>,
    bookmarks: Option<Rc<crate::bookmarks::Actions>>,
) -> Result<(gtk::Box, gtk::ListView), &'static str> {
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    header.add_css_class("ddb-playlist-header");
    let sizes: Vec<_> = columns
        .iter()
        .map(|_| gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal))
        .collect();
    for (column, size) in columns.iter().zip(&sizes) {
        let label = column_label(column, size);
        label.set_label(&column.title);
        label.add_css_class("heading");
        header.append(&label);
    }
    let compiled: Vec<_> = columns
        .iter()
        .map(|column| {
            (!column.is_playback_marker())
                .then(|| compile(&column.format))
                .transpose()
        })
        .collect::<Result<_, _>>()?;
    let columns = columns.to_vec();
    let factory = gtk::SignalListItemFactory::new();
    let select_for_context = selection.downgrade();
    factory.connect_setup(move |_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        // Recycled rows can display either a track or a group header.
        // A hidden header must not set the minimum height of compact tracks.
        let stack = gtk::Stack::builder().vhomogeneous(false).build();
        let group = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        group.add_css_class("heading");
        group.add_css_class("ddb-playlist-group");
        stack.add_named(&group, Some("group"));
        let cells = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        cells.add_css_class("ddb-track-cells");
        let stripe = cells.downgrade();
        item.connect_position_notify(move |item| {
            if let Some(cells) = stripe.upgrade() {
                paint_row_parity(&cells, item.position());
            }
        });
        for (column, size) in columns.iter().zip(&sizes) {
            if column.is_playback_marker() {
                let icon = gtk::Image::builder().pixel_size(16).build();
                icon.add_css_class("ddb-playback-marker");
                size.add_widget(&icon);
                cells.append(&icon);
            } else {
                cells.append(&column_label(column, size));
            }
        }
        row_context(&cells, item, select_for_context.clone(), bookmarks.clone());
        stack.add_named(&cells, Some("track"));
        item.set_child(Some(&stack));
    });
    let visible = bound.clone();
    let source = source.clone();
    factory.connect_bind(move |_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let (Some(stack), Some(entry)) = (
            item.child().and_downcast::<gtk::Stack>(),
            item.item().and_downcast::<glib::BoxedAnyObject>(),
        ) else {
            return;
        };
        let row = entry.borrow::<CellRow>();
        match &row.row {
            Row::Group(title) => {
                item.set_activatable(false);
                item.set_selectable(false);
                stack.set_visible_child_name("group");
                if let Some(label) = stack.child_by_name("group").and_downcast::<gtk::Label>() {
                    label.set_label(title);
                    label.set_tooltip_text(Some(title));
                }
            }
            Row::Track(index) => {
                item.set_activatable(true);
                item.set_selectable(true);
                stack.set_visible_child_name("track");
                let (Some(cells), Some(entry)) = (
                    stack.child_by_name("track").and_downcast::<gtk::Box>(),
                    row.source.entries.get(*index),
                ) else {
                    return;
                };
                paint_row_parity(&cells, item.position());
                visible
                    .borrow_mut()
                    .0
                    .insert(stack.as_ptr() as usize, (entry.id, cells.downgrade()));
                BoundRows::paint(
                    &cells,
                    source
                        .playback_marker()
                        .filter(|(id, _)| *id == entry.id)
                        .map(|(_, marker)| marker),
                );
                let ctx = context(&row.source, *index);
                let mut child = cells.first_child();
                for program in &compiled {
                    let Some(widget) = child.take() else {
                        break;
                    };
                    child = widget.next_sibling();
                    if let (Some(program), Some(label)) =
                        (program, widget.downcast_ref::<gtk::Label>())
                    {
                        render(label, program.render(&ctx).unwrap_or_default());
                    }
                }
            }
        }
    });
    factory.connect_unbind(move |_, item| {
        if let Some(stack) = item
            .downcast_ref::<gtk::ListItem>()
            .and_then(|item| item.child())
            .and_downcast::<gtk::Stack>()
        {
            bound.borrow_mut().0.remove(&(stack.as_ptr() as usize));
            if let Some(cells) = stack.child_by_name("track").and_downcast::<gtk::Box>() {
                BoundRows::paint(&cells, None);
                if let Some(popup) = cells.last_child().and_downcast::<gtk::Popover>() {
                    popup.popdown();
                }
            }
        }
    });
    let view = gtk::ListView::new(Some(selection.clone()), Some(factory));
    view.add_css_class("ddb-playlist");
    Ok((header, view))
}

struct Live {
    source: PlaylistModel,
    model: Projection,
    view: glib::WeakRef<gtk::ListView>,
    selection: glib::WeakRef<gtk::SingleSelection>,
    generation: Arc<AtomicU64>,
    running: Cell<bool>,
    ready: Cell<Option<u64>>,
    connected: RefCell<Vec<glib::SignalHandlerId>>,
    query: RefCell<String>,
    mode: Cell<Mode>,
    active: Cell<bool>,
    grouping: Option<GroupFormats>,
    grouped: Cell<bool>,
    status: glib::WeakRef<gtk::Label>,
}

impl Drop for Live {
    fn drop(&mut self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        for id in self.connected.get_mut().drain(..) {
            self.source.disconnect(id);
        }
    }
}

impl Live {
    fn refresh(self: &Rc<Self>) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.launch();
    }

    fn launch(self: &Rc<Self>) {
        if self.running.get() {
            return;
        }
        let number = self.generation.load(Ordering::Relaxed);
        let active = self.active.get();
        let text = self.query.borrow().clone();
        let query = if active && !text.trim().is_empty() {
            match Query::compile(&text, self.mode.get()) {
                Ok(query) => Some(query),
                Err(err) => {
                    if let Some(status) = self.status.upgrade() {
                        status.set_label(&err.to_string());
                    }
                    return;
                }
            }
        } else {
            None
        };
        let source = self.source.snapshot();
        let grouping = if self.grouped.get() {
            self.grouping.clone()
        } else {
            None
        };
        let generation = self.generation.clone();
        let weak = Rc::downgrade(self);
        self.running.set(true);
        glib::MainContext::default().spawn_local(async move {
            let result = gio::spawn_blocking(move || {
                project(source, query, grouping, || {
                    generation.load(Ordering::Relaxed) != number
                })
            })
            .await;
            let Some(live) = weak.upgrade() else {
                return;
            };
            live.running.set(false);
            if live.generation.load(Ordering::Relaxed) != number {
                live.launch();
                return;
            }
            match result {
                Ok(Some(results)) => {
                    if let Some(status) = live.status.upgrade() {
                        status.set_label(&format!(
                            "{} of {} tracks",
                            results.matched,
                            results.source.entries.len()
                        ));
                    }
                    // A search result is a new view, not an in-place reorder.
                    // Detach the old viewport before publishing: GTK otherwise
                    // scans all added objects to recover the old scroll anchor.
                    if let (Some(view), Some(selection)) =
                        (live.view.upgrade(), live.selection.upgrade())
                    {
                        view.set_model(None::<&gtk::SelectionModel>);
                        selection.set_model(None::<&gio::ListModel>);
                        live.model.replace(results);
                        selection.set_model(Some(&live.model));
                        view.set_model(Some(&selection));
                    }
                    live.ready.set(Some(number));
                }
                Err(_) => {
                    if let Some(status) = live.status.upgrade() {
                        status.set_label("Playlist search failed");
                    }
                }
                _ => {}
            }
        });
    }
}

/// A concrete playlist panel with GTK widget handles for a window's focus actions.
pub struct PlaylistPane {
    pub widget: gtk::Box,
    pub view: gtk::ListView,
    pub search_bar: gtk::SearchBar,
    pub search: gtk::SearchEntry,
    pub(crate) grouping: gtk::CheckButton,
}

impl PlaylistPane {
    pub fn new(
        source: &PlaylistModel,
        settings: &PlaylistSettings,
        activate: impl FnMut(Entry) + 'static,
    ) -> Result<Self, &'static str> {
        Self::with_bookmarks(source, settings, None, activate)
    }

    pub(crate) fn with_bookmarks(
        source: &PlaylistModel,
        settings: &PlaylistSettings,
        bookmarks: Option<Rc<crate::bookmarks::Actions>>,
        activate: impl FnMut(Entry) + 'static,
    ) -> Result<Self, &'static str> {
        settings.validate()?;
        let model: Projection = glib::Object::new();
        let selection = gtk::SingleSelection::builder()
            .model(&model)
            .autoselect(false)
            .can_unselect(true)
            .build();
        let bound = Rc::new(RefCell::new(BoundRows::default()));
        let (header, view) = make_columns(
            &settings.columns,
            &selection,
            source,
            bound.clone(),
            bookmarks,
        )?;
        let status = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        let search = gtk::SearchEntry::new();
        search.set_hexpand(true);
        search.set_placeholder_text(Some("Search tracks (for example artist:Evans)"));
        let mode =
            gtk::DropDown::from_strings(&["Text", "Fuzzy", "Wildcards", "Regular expression"]);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        row.append(&search);
        row.append(&status);
        row.append(&mode);
        let search_bar = gtk::SearchBar::builder()
            .show_close_button(true)
            .child(&row)
            .build();
        search_bar.connect_entry(&search);
        let group = gtk::CheckButton::with_label("Group tracks");
        group.set_sensitive(settings.grouping.is_some());
        group.set_active(settings.grouping.is_some());
        let scroll = gtk::ScrolledWindow::builder()
            .hexpand(true)
            .vexpand(true)
            .child(&view)
            .build();
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 4);
        widget.append(&search_bar);
        widget.append(&header);
        widget.append(&scroll);
        let live = Rc::new(Live {
            source: source.clone(),
            model: model.clone(),
            view: view.downgrade(),
            selection: selection.downgrade(),
            status: status.downgrade(),
            generation: Arc::new(AtomicU64::new(0)),
            running: Cell::new(false),
            ready: Cell::new(None),
            connected: RefCell::new(Vec::new()),
            query: RefCell::new(String::new()),
            mode: Cell::new(Mode::Text),
            active: Cell::new(false),
            grouped: Cell::new(settings.grouping.is_some()),
            grouping: settings
                .grouping
                .as_ref()
                .map(GroupFormats::new)
                .transpose()?,
        });
        let weak = Rc::downgrade(&live);
        let subscription = source.connect_items_changed(move |_, _, _, _| {
            if let Some(live) = weak.upgrade() {
                live.refresh();
            }
        });
        let playback = source.connect_playback_changed(move |source| {
            bound.borrow_mut().refresh(source.playback_marker());
        });
        live.connected.replace(vec![subscription, playback]);
        let request = live.clone();
        search.connect_search_changed(move |search| {
            request.query.replace(search.text().to_string());
            request.refresh();
        });
        let request = live.clone();
        search_bar.connect_search_mode_enabled_notify(move |bar| {
            request.active.set(bar.is_search_mode());
            request.refresh();
        });
        let request = live.clone();
        mode.connect_selected_notify(move |picker| {
            let modes = [Mode::Text, Mode::Fuzzy, Mode::Glob, Mode::Regex];
            if let Some(&mode) = modes.get(picker.selected() as usize) {
                request.mode.set(mode);
                request.refresh();
            }
        });
        let request = live.clone();
        group.connect_toggled(move |check| {
            request.grouped.set(check.is_active());
            request.refresh();
        });
        let action = Rc::new(RefCell::new(activate));
        let weak = Rc::downgrade(&live);
        let from_search = action.clone();
        search.connect_activate(move |_| {
            let Some(live) = weak.upgrade() else {
                return;
            };
            if live.ready.get() != Some(live.generation.load(Ordering::Relaxed)) {
                return;
            }
            let first = {
                let results = live.model.imp().results.borrow();
                results.rows.iter().find_map(|row| match row {
                    Row::Track(index) => results.source.entries.get(*index).cloned(),
                    _ => None,
                })
            };
            if let Some(entry) = first {
                from_search.borrow_mut()(entry);
            }
        });
        let weak = Rc::downgrade(&live);
        view.connect_activate(move |_, position| {
            if let Some(live) = weak.upgrade() {
                if live.ready.get() == Some(live.generation.load(Ordering::Relaxed)) {
                    if let Some(entry) = model.entry(position) {
                        action.borrow_mut()(entry);
                    }
                }
            }
        });
        live.refresh();
        Ok(Self {
            widget,
            view,
            search_bar,
            search,
            grouping: group,
        })
    }

    pub(crate) fn selected_entry(
        view: &gtk::ListView,
        active_entries: &Arc<[Entry]>,
    ) -> Option<Entry> {
        Self::checked_selection(view, active_entries).flatten()
    }

    /// None means this view has not yet projected the captured active rows.
    /// Some(None) means this exact projection currently has no track selected.
    pub(crate) fn checked_selection(
        view: &gtk::ListView,
        active_entries: &Arc<[Entry]>,
    ) -> Option<Option<Entry>> {
        let selection = view.model().and_downcast::<gtk::SingleSelection>()?;
        let projection = selection.model().and_downcast::<Projection>()?;
        let data = projection.imp().results.borrow();
        if !Arc::ptr_eq(active_entries, &data.source.entries) {
            return None;
        }
        Some(match data.row(selection.selected()) {
            Some(Row::Track(index)) => data.source.entries.get(*index).cloned(),
            _ => None,
        })
    }

    pub fn materialized_rows(&self) -> u64 {
        self.view
            .model()
            .and_then(|model| model.downcast::<gtk::SingleSelection>().ok())
            .and_then(|selection| selection.model())
            .and_then(|model| model.downcast::<Projection>().ok())
            .map_or(0, |projection| projection.imp().materialized.get())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_plugin_api::TrackKey;

    fn row(id: u64, album: &str, year: &str, duration: Option<u64>) -> Entry {
        let mut tags = BTreeMap::from([
            ("album".into(), vec![album.into()]),
            ("date".into(), vec![year.into()]),
        ]);
        if let Some(duration) = duration {
            tags.insert("duration_ms".into(), vec![duration.to_string()]);
        }
        Entry {
            id: EntryId(id),
            track: Arc::new(Track {
                key: TrackKey {
                    uri: format!("/{id}.flac"),
                    stream: None,
                    range: Default::default(),
                },
                tags,
                sample_rate: None,
                cue: None,
            }),
        }
    }

    #[test]
    fn groups_by_key_and_uses_majority_label_without_merging_separated_runs() {
        let source = PlaylistSnapshot {
            name: "Testing".into(),
            entries: vec![
                row(1, "Studio", "2010", Some(1500)),
                row(2, "Studio", "2009", Some(2000)),
                row(3, "Studio", "2010", Some(1000)),
                row(4, "Live", "2011", None),
                row(5, "Studio", "2009", None),
            ]
            .into(),
        };
        let group = GroupFormats::new(&Grouping {
            key: "%album%".into(),
            label: "%date%".into(),
        })
        .unwrap();
        let original = project(source.clone(), None, Some(group.clone()), || false).unwrap();
        assert_eq!(original.matched, 5);
        assert_eq!(
            original.rows,
            [
                Row::Group("2010 · 3 tracks · 0:05".into()),
                Row::Track(0),
                Row::Track(1),
                Row::Track(2),
                Row::Group("2011 · 1 track".into()),
                Row::Track(3),
                Row::Group("2009 · 1 track".into()),
                Row::Track(4),
            ]
        );
        let query = Query::compile("date:2009", Mode::Text).unwrap();
        let projected = project(source, Some(query), Some(group), || false).unwrap();
        assert_eq!(
            projected.rows,
            [
                Row::Group("2009 · 2 tracks · 0:02 known".into()),
                Row::Track(1),
                Row::Track(4),
            ]
        );
        assert!(Arc::ptr_eq(
            &projected.source.entries,
            &original.source.entries
        ));
    }

    #[test]
    fn cancelled_search_never_publishes_a_partial_result() {
        let source = PlaylistSnapshot {
            name: "".into(),
            entries: vec![row(1, "Studio", "2010", None); 512].into(),
        };
        let checks = Cell::new(0);
        assert!(project(source, None, None, || {
            checks.set(checks.get() + 1);
            checks.get() == 2
        })
        .is_none());
    }
}
