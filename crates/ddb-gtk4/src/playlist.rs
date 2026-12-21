//! Lazy playlist columns and cancellable search projections.
#[path = "playlist_column_resize.rs"]
mod column_resize;
#[path = "playlist_selection.rs"]
mod playlist_selection;
#[path = "row_context_popup.rs"]
mod row_context_popup;
use crate::{
    files::{
        ask, AppearanceSettings, FileControl, FileReply, FileRequest, LegacyReplayGainScope,
        PlaybackFollowSettings, PlaylistRowsPalette, PlaylistSelectionPalette, TrackActionTarget,
        TrackMetadataReloadTarget,
    },
    model::{PlaybackMarker, PlaylistModel, PlaylistSnapshot},
};
use ddb_core::{
    search::{Mode, Query},
    tf::{Context, Program, Rendered},
    Control, PlaybackQueueEdit, PlaylistViewport, SessionFocus, MAX_EXPLICIT_PLAYLIST_MARKS,
    MAX_INTERACTIVE_PLAYBACK_QUEUE, MAX_PLAYLIST_SELECTION_MARKS,
};
use ddb_plugin_api::{Entry, EntryId, PlaylistId, Track};
use gtk::{gio, glib, pango, prelude::*, subclass::prelude::*};
use serde::{Deserialize, Serialize};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap, HashSet},
    rc::Rc,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlaylistSettings {
    pub columns: Vec<Column>,
    #[serde(default)]
    pub grouping: Option<Grouping>,
    /// A defined grouping can be temporarily hidden without losing its expressions.
    #[serde(
        default = "default_grouped",
        skip_serializing_if = "is_default_grouped"
    )]
    pub grouped: bool,
}

fn default_grouped() -> bool {
    true
}

fn is_default_grouped(value: &bool) -> bool {
    *value
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Column {
    pub title: String,
    pub format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_format: Option<String>,
    /// This column displays the playback state or queue positions.
    #[serde(default)]
    pub playback_marker: bool,
    #[serde(default)]
    pub right_aligned: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub center_aligned: bool,
    #[serde(default)]
    pub expand: bool,
    /// Optional font-relative width; absent fields retain the legacy layout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width_chars: Option<u8>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lock_width: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lock_sorting: bool,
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
            sort_format: None,
            playback_marker: false,
            right_aligned,
            center_aligned: false,
            expand,
            width_chars: None,
            lock_width: false,
            lock_sorting: false,
        };
        Self {
            columns: vec![
                Column {
                    playback_marker: true,
                    ..column("♪", "", true, false)
                },
                column("Artist / Album", ARTIST_ALBUM_FORMAT, false, false),
                column("Track", TRACK_NUMBER_FORMAT, true, false),
                column("Title", "%title%", false, true),
                column("Duration", "%length%", true, false),
            ],
            grouped: default_grouped(),
            grouping: Some(Grouping {
                key: "$if(%album%,%album artist%' | '%album%,)".into(),
                label: "$if(%album artist%,%album artist%' · ',)%album%[ '('%date%')']".into(),
            }),
        }
    }
}

pub(crate) const ARTIST_ALBUM_FORMAT: &str = "$if2(%artist%,'Unknown Artist')[' / '%album%]";
pub(crate) const TRACK_NUMBER_FORMAT: &str = "%tracknumber%";
pub(crate) const MAX_COLUMNS: usize = 16;
pub(crate) const COLUMN_TITLE_LIMIT: usize = 160;
pub(crate) const COLUMN_FORMAT_LIMIT: usize = 2048;
pub(crate) use column_resize::{MAX_WIDTH_CHARS, MIN_WIDTH_CHARS};

fn compile(source: &str) -> Result<Program, &'static str> {
    if source.len() > COLUMN_FORMAT_LIMIT {
        return Err("playlist format is too long");
    }
    Program::compile(source).map_err(|_| "invalid playlist title formatting")
}

impl PlaylistSettings {
    pub(crate) fn classic() -> Self {
        let mut settings = Self {
            grouped: false,
            ..Self::default()
        };
        // Retain the classic minimum widths, but let Title use the
        // available space until the user manually fixes its width.
        for (column, width) in settings.columns.iter_mut().zip([5, 28, 7, 18, 10]) {
            column.width_chars = Some(width);
        }
        settings
    }

    fn initially_grouped(&self) -> bool {
        self.grouping.is_some() && self.grouped
    }

    pub(crate) fn compact() -> Self {
        let mut options = Self::default();
        options
            .columns
            .retain(|column| matches!(column.title.as_str(), "Title" | "Duration"));
        options.grouping = None;
        options
    }

    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if self.columns.is_empty() || self.columns.len() > MAX_COLUMNS {
            return Err("expected one to sixteen playlist columns");
        }
        for column in &self.columns {
            if column
                .width_chars
                .is_some_and(|width| !(1..=MAX_WIDTH_CHARS).contains(&width))
            {
                return Err("playlist column width must be between 1 and 64 characters");
            }
            column.validate_content()?;
        }
        if let Some(grouping) = &self.grouping {
            compile(&grouping.key)?;
            compile(&grouping.label)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Alignment {
    Left,
    Right,
    Center,
}

impl Column {
    pub(crate) fn alignment(&self) -> Alignment {
        if self.center_aligned {
            Alignment::Center
        } else if self.right_aligned {
            Alignment::Right
        } else {
            Alignment::Left
        }
    }

    pub(crate) fn edited(
        &self,
        title: &str,
        format: &str,
        align: Alignment,
    ) -> Result<Self, &'static str> {
        if self.is_playback_marker() {
            return Err("The playback indicator is not a text column.");
        }
        let mut changed = self.clone();
        changed.title = title.into();
        changed.format = format.into();
        changed.right_aligned = align == Alignment::Right;
        changed.center_aligned = align == Alignment::Center;
        if changed.is_playback_marker() {
            return Err("This title and format are reserved for the playback indicator.");
        }
        changed.validate_content()?;
        Ok(changed)
    }

    pub(crate) fn with_sort_format(mut self, value: &str) -> Result<Self, &'static str> {
        self.sort_format = (!value.trim().is_empty()).then(|| value.to_owned());
        self.validate_content()?;
        Ok(self)
    }

    pub(crate) fn sort_expression(&self) -> Option<&str> {
        (!self.is_playback_marker() && !self.lock_sorting)
            .then(|| {
                self.sort_format
                    .as_deref()
                    .filter(|source| !source.trim().is_empty())
                    .unwrap_or(&self.format)
            })
            .filter(|source| !source.trim().is_empty())
    }

    fn validate_content(&self) -> Result<(), &'static str> {
        if self.title.trim().is_empty() {
            return Err("Enter a column title.");
        }
        if self.title.len() > COLUMN_TITLE_LIMIT || self.title.chars().any(char::is_control) {
            return Err("Use at most 160 bytes of single-line text for the column title.");
        }
        if self.center_aligned && self.right_aligned {
            return Err("Choose one alignment for the playlist column.");
        }
        if !self.is_playback_marker() {
            compile(&self.format)?;
            if let Some(format) = &self.sort_format {
                compile(format).map_err(|_| "Invalid or overlong column sort format.")?;
            }
        }
        Ok(())
    }

    pub(crate) fn is_playback_marker(&self) -> bool {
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
    positions: HashMap<EntryId, u32>,
    tracks: Vec<u32>,
    matched: usize,
    filtered: bool,
}

impl Results {
    fn row(&self, position: u32) -> Option<&Row> {
        self.rows.get(position as usize)
    }

    fn entry(&self, position: u32) -> Option<&Entry> {
        let Row::Track(index) = self.row(position)? else {
            return None;
        };
        self.source.entries.get(*index)
    }

    fn same_tab(&self, other: &Self) -> bool {
        match (self.source.tab, other.source.tab) {
            (Some(old), Some(new)) => old == new,
            (None, None) => self.source.name == other.source.name,
            _ => false,
        }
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
    let mut positions = HashMap::new();
    let mut tracks = Vec::new();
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
        let position = u32::try_from(rows.len()).ok()?;
        positions.insert(entry.id, position);
        tracks.push(position);
        rows.push(Row::Track(index));
        matched += 1;
    }
    if let Some(group) = group {
        group.finish(&mut rows);
    }
    Some(Results {
        source,
        rows,
        positions,
        tracks,
        matched,
        filtered: query.is_some(),
    })
}

#[derive(Clone)]
struct CellRow {
    row: Row,
    source: PlaylistSnapshot,
}

pub(crate) struct StartupSelection {
    pub(crate) target: SessionFocus,
    cancelled: Cell<bool>,
}

impl StartupSelection {
    pub(crate) fn new(target: SessionFocus) -> Self {
        Self {
            target,
            cancelled: Cell::new(false),
        }
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.set(true);
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.get()
    }
}

struct StartupMark {
    selection: Rc<StartupSelection>,
    marks: Arc<[EntryId]>,
}

#[cfg(test)]
#[derive(Default)]
struct MaterializationTrace {
    generation: u64,
    visited: Option<HashSet<(u64, u32)>>,
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Projection {
        pub(super) results: RefCell<Rc<Results>>,
        pub(super) live_objects: RefCell<HashMap<u32, glib::WeakRef<glib::BoxedAnyObject>>>,
        pub(super) marks: playlist_selection::Marks,
        pub(super) player: RefCell<Option<Arc<dyn Control>>>,
        pub(super) metadata_reload: RefCell<Option<Arc<dyn FileControl>>>,
        pub(super) trash: RefCell<Option<Rc<crate::trash::Actions>>>,
        pub(super) reloading_metadata: Cell<bool>,
        pub(super) primary: Cell<Option<EntryId>>,
        pub(super) anchor: Cell<Option<EntryId>>,
        pub(super) fresh: Cell<bool>,
        pub(super) startup: RefCell<Option<StartupMark>>,
        pub(super) startup_scrolled: Cell<bool>,
        pub(super) viewport: RefCell<Option<std::rc::Weak<Viewport>>>,
        pub(super) writing_marks_muted: Cell<bool>,
        pub(super) notice: glib::WeakRef<gtk::Label>,
        pub(super) bound: RefCell<Option<std::rc::Weak<RefCell<BoundRows>>>>,
        pub(super) materialized: Cell<u64>,
        #[cfg(test)]
        pub(super) materialization_trace: RefCell<MaterializationTrace>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Projection {
        const NAME: &'static str = "DdbPlaylistProjection";
        type Type = super::Projection;
        type Interfaces = (gio::ListModel, gtk::SelectionModel);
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
            let mut live = self.live_objects.borrow_mut();
            if let Some(existing) = live.get(&position).and_then(glib::WeakRef::upgrade) {
                return Some(existing.upcast());
            }
            let results = self.results.borrow();
            let row = results.row(position)?.clone();
            let item = glib::BoxedAnyObject::new(CellRow {
                row,
                source: results.source.clone(),
            });
            let count = self.materialized.get().saturating_add(1);
            self.materialized.set(count);
            #[cfg(test)]
            {
                let mut trace = self.materialization_trace.borrow_mut();
                let generation = trace.generation;
                if let Some(visited) = &mut trace.visited {
                    visited.insert((generation, position));
                }
            }
            // GListModel requires stable identity while any consumer still
            // holds the object. Do not evict live weak references, but sweep
            // dead entries so scrolling the whole playlist stays virtual.
            if count % 128 == 0 {
                live.retain(|_, existing| existing.upgrade().is_some());
            }
            live.insert(position, item.downgrade());
            Some(item.upcast())
        }
    }
}

glib::wrapper! {
    #[doc(hidden)]
    pub struct Projection(ObjectSubclass<imp::Projection>) @implements gio::ListModel, gtk::SelectionModel;
}

impl Projection {
    fn replace(&self, results: Results, marks: Option<gtk::Bitset>) {
        let old = self.n_items();
        self.imp().results.replace(Rc::new(results));
        self.imp().marks.replace_generation(marks);
        // This emits a full replacement. Previously held items still carry
        // their original snapshot; the new generation has its own identity.
        self.imp().live_objects.borrow_mut().clear();
        #[cfg(test)]
        {
            self.imp().materialization_trace.borrow_mut().generation += 1;
        }
        self.items_changed(0, old, self.n_items());
    }

    fn results(&self) -> Rc<Results> {
        self.imp().results.borrow().clone()
    }

    fn player(&self) -> Option<Arc<dyn Control>> {
        self.imp().player.borrow().clone()
    }

    fn entry(&self, position: u32) -> Option<Entry> {
        self.imp().results.borrow().entry(position).cloned()
    }

    fn primary(&self, id: EntryId, anchor: bool) {
        self.imp().primary.set(Some(id));
        if anchor {
            self.imp().anchor.set(Some(id));
        }
    }

    fn apply_startup_mark(&self, view: &gtk::ListView) {
        let data = self.results();
        if !self.imp().fresh.get() || data.source.tab.is_none() {
            return;
        }
        let Some(startup) = self.imp().startup.take() else {
            return;
        };
        let target = startup.selection.target;
        if startup.selection.is_cancelled()
            || data.source.tab != Some(target.tab)
            || startup.marks.len() > MAX_PLAYLIST_SELECTION_MARKS
            || startup.marks.len() == MAX_PLAYLIST_SELECTION_MARKS
                && !startup.marks.contains(&target.entry)
            || self.imp().primary.get().is_some()
        {
            return;
        }
        let Some(&position) = data.positions.get(&target.entry) else {
            return;
        };
        let restored = self.selection();
        if !restored.is_empty() && !restored.contains(position) {
            return;
        }
        let selected = gtk::Bitset::new_empty();
        for id in startup.marks.iter().filter(|&&id| id != target.entry) {
            if let Some(&position) = data.positions.get(id) {
                selected.add(position);
            }
        }
        selected.add(position);
        self.primary(target.entry, true);
        self.imp().startup_scrolled.set(true);
        let marks_muted = self.imp().writing_marks_muted.replace(true);
        self.apply_marks(selected, false);
        self.imp().writing_marks_muted.set(marks_muted);
        // GTK 4.10 exposes the virtual list scroll action without materializing
        // all rows. Wait for the exact projected occurrence to be bound.
        let _ = view.activate_action("list.scroll-to-item", Some(&position.to_variant()));
        let projection = self.downgrade();
        let frames = Cell::new(0_u8);
        view.add_tick_callback(move |view, _| {
            let Some(projection) = projection.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if startup.selection.is_cancelled()
                || !projection.imp().fresh.get()
                || projection.imp().primary.get() != Some(target.entry)
                || !Rc::ptr_eq(&projection.results(), &data)
            {
                return glib::ControlFlow::Break;
            }
            if let Some(row) = projection.bound_widget(target.entry) {
                row.grab_focus();
                return glib::ControlFlow::Break;
            }
            frames.set(frames.get() + 1);
            if frames.get() < 20 && view.is_mapped() {
                glib::ControlFlow::Continue
            } else {
                glib::ControlFlow::Break
            }
        });
    }

    fn observed_viewport(&self) -> Option<Rc<Viewport>> {
        self.imp().viewport.borrow().as_ref()?.upgrade()
    }

    fn bound_widget(&self, entry_id: EntryId) -> Option<gtk::Widget> {
        let bound = self.imp().bound.borrow().as_ref()?.upgrade()?;
        let row = bound
            .borrow()
            .0
            .values()
            .find(|(id, _)| *id == entry_id)
            .and_then(|(_, weak)| weak.upgrade());
        row?.parent()?.parent()
    }

    fn explain(&self, text: &str) {
        if let Some(notice) = self.imp().notice.upgrade() {
            if !text.is_empty()
                || matches!(
                    notice.text().as_str(),
                    MARKS_LIMIT_NOTICE
                        | MARKS_STALE_NOTICE
                        | TOOL_SELECTION_NOTICE
                        | FIND_MARKS_HINT
                )
            {
                notice.set_label(text);
            }
        }
    }

    fn selection_rejection(&self) -> String {
        self.imp().notice.upgrade().map_or_else(
            || MARKS_STALE_NOTICE.to_owned(),
            |notice| {
                if notice.text().as_str() == MARKS_LIMIT_NOTICE {
                    MARKS_LIMIT_NOTICE.to_owned()
                } else {
                    MARKS_STALE_NOTICE.to_owned()
                }
            },
        )
    }

    fn range(&self, target: u32, additive: bool) -> bool {
        if !self.imp().fresh.get() {
            return false;
        }
        let data = self.results();
        let Some(entry) = data.entry(target) else {
            return false;
        };
        let anchor = self
            .imp()
            .anchor
            .get()
            .or_else(|| self.imp().primary.get())
            .filter(|id| data.positions.contains_key(id))
            .unwrap_or(entry.id);
        let origin = data.positions[&anchor];
        let left = origin.min(target);
        let count = origin.max(target) - left + 1;
        let marks = gtk::Bitset::new_range(left, count);
        if additive {
            marks.union(&self.selection());
        }
        if !self.apply_marks(marks, true) {
            return false;
        }
        self.imp().anchor.set(Some(anchor));
        self.primary(entry.id, false);
        self.explain("");
        true
    }

    fn select_all_tracks(&self) -> bool {
        self.imp().fresh.get() && self.select_all()
    }

    fn visible_tracks(&self, list: &gtk::ListView) -> usize {
        let Some(scroll) = list
            .ancestor(gtk::ScrolledWindow::static_type())
            .and_downcast::<gtk::ScrolledWindow>()
        else {
            return 1;
        };
        let Some(bound) = self
            .imp()
            .bound
            .borrow()
            .as_ref()
            .and_then(std::rc::Weak::upgrade)
        else {
            return 1;
        };
        let height = scroll.vadjustment().page_size() as f32;
        let count = bound
            .borrow()
            .0
            .values()
            .filter_map(|(_, row)| row.upgrade())
            .filter_map(|row| row.compute_bounds(&scroll))
            .filter(|rect| rect.y() < height && rect.y() + rect.height() > 0.0)
            .count();
        count.max(1)
    }

    fn move_range(&self, list: &gtk::ListView, nav: gtk::gdk::Key, additive: bool) {
        let data = self.results();
        let current = self.imp().primary.get().or_else(|| self.focused_row(list));
        let current = current
            .and_then(|id| data.positions.get(&id))
            .copied()
            .unwrap_or(0);
        let index = data.tracks.partition_point(|&position| position < current);
        let last = data.tracks.len().saturating_sub(1);
        let start = index.min(last);
        let page = self.visible_tracks(list);
        let target = match nav {
            gtk::gdk::Key::Up => start.saturating_sub(1),
            gtk::gdk::Key::Down => start.saturating_add(1).min(last),
            gtk::gdk::Key::Home => 0,
            gtk::gdk::Key::End => last,
            gtk::gdk::Key::Page_Up => start.saturating_sub(page),
            gtk::gdk::Key::Page_Down => start.saturating_add(page).min(last),
            _ => start,
        };
        if let Some(&position) = data.tracks.get(target) {
            if self.range(position, additive) {
                if let Some(entry) = data.entry(position) {
                    if self
                        .bound_widget(entry.id)
                        .is_some_and(|row| row.grab_focus())
                    {
                        return;
                    }
                    let _ =
                        list.activate_action("list.scroll-to-item", Some(&position.to_variant()));
                }
            }
        }
    }

    fn focused_row(&self, list: &gtk::ListView) -> Option<EntryId> {
        let bound = self.imp().bound.borrow().as_ref()?.upgrade()?;
        let mut focus = list
            .root()
            .and_downcast::<gtk::Window>()
            .and_then(|window| gtk::prelude::GtkWindowExt::focus(&window));
        while let Some(widget) = focus.take() {
            if widget == *list.upcast_ref::<gtk::Widget>() {
                break;
            }
            if let Some(stack) = widget
                .clone()
                .downcast::<gtk::Stack>()
                .ok()
                .or_else(|| widget.first_child().and_downcast::<gtk::Stack>())
            {
                if let Some((id, _)) = bound.borrow().0.get(&(stack.as_ptr() as usize)) {
                    return Some(*id);
                }
            }
            focus = widget.parent();
        }
        None
    }
}

fn render(label: &gtk::Label, formatted: Rendered, custom_text: bool) {
    label.set_label(&formatted.text);
    if custom_text {
        // Pango foreground/alpha spans otherwise override the chosen row
        // CSS pair. Keep all Title Formatting text, not its colors, here.
        label.set_attributes(None);
        return;
    }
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

#[derive(Clone, Default)]
pub(crate) struct PlaybackTextPalette(Rc<TextPalette>);
type PaletteObserver = Rc<dyn Fn()>;

#[derive(Default)]
struct TextPalette {
    custom: Cell<(bool, bool)>,
    observers: RefCell<Vec<std::rc::Weak<dyn Fn()>>>,
}

impl PlaybackTextPalette {
    pub(crate) fn saved(&self, settings: AppearanceSettings) {
        let custom = (
            matches!(
                settings.selection_palette,
                PlaylistSelectionPalette::Custom(_)
            ),
            matches!(settings.row_palette, PlaylistRowsPalette::Custom(_)),
        );
        if self.0.custom.replace(custom) == custom {
            return;
        }
        let mut live = Vec::new();
        self.0.observers.borrow_mut().retain(|observer| {
            if let Some(observer) = observer.upgrade() {
                live.push(observer);
                true
            } else {
                false
            }
        });
        for observer in live {
            observer();
        }
    }

    fn subscribe(&self, observer: &PaletteObserver) {
        let mut observers = self.0.observers.borrow_mut();
        observers.retain(|observer| observer.strong_count() > 0);
        observers.push(Rc::downgrade(observer));
    }

    fn enabled(&self) -> bool {
        let (selected, unselected) = self.0.custom.get();
        selected || unselected
    }

    fn custom_for(&self, selected: bool) -> bool {
        let (custom_selected, custom_unselected) = self.0.custom.get();
        if selected {
            custom_selected
        } else {
            custom_unselected
        }
    }
}

type BoundPaletteItems = Rc<RefCell<BTreeMap<usize, glib::WeakRef<gtk::ListItem>>>>;

fn paint_track_text(
    item: &gtk::ListItem,
    row: &CellRow,
    index: usize,
    cells: &gtk::Box,
    programs: &[Option<Program>],
    palette: &PlaybackTextPalette,
) {
    let ctx = context(&row.source, index);
    let custom_text = palette.custom_for(item.is_selected()) && cells.is_sensitive();
    let mut child = cells.first_child();
    for program in programs {
        let Some(widget) = child.take() else {
            break;
        };
        child = widget.next_sibling();
        if let (Some(program), Some(label)) = (program, widget.downcast_ref::<gtk::Label>()) {
            render(label, program.render(&ctx).unwrap_or_default(), custom_text);
        }
    }
}

fn repaint_palette_text(
    item: &gtk::ListItem,
    programs: &[Option<Program>],
    palette: &PlaybackTextPalette,
) {
    let Some(stack) = item.child().and_downcast::<gtk::Stack>() else {
        return;
    };
    let Some(cells) = stack.child_by_name("track").and_downcast::<gtk::Box>() else {
        return;
    };
    if item.position() == gtk::INVALID_LIST_POSITION {
        return;
    }
    let Some(object) = item.item().and_downcast::<glib::BoxedAnyObject>() else {
        return;
    };
    let row = object.borrow::<CellRow>();
    if let Row::Track(index) = &row.row {
        paint_track_text(item, &row, *index, &cells, programs, palette);
    }
}

fn column_chars(column: &Column) -> i32 {
    if let Some(width) = column.width_chars {
        i32::from(width)
    } else {
        match column.title.as_str() {
            _ if column.is_playback_marker() => 6,
            "♪" => 3,
            "Track" => 7,
            "Artist / Album" => 31,
            _ if column.right_aligned => 9,
            _ if column.expand => 22,
            _ => 14,
        }
    }
}

fn column_label(column: &Column) -> gtk::Label {
    let chars = column_chars(column);
    let expand = column.expand && !column.lock_width;
    gtk::Label::builder()
        .xalign(match column.alignment() {
            Alignment::Left => 0.0,
            Alignment::Right => 1.0,
            Alignment::Center => 0.5,
        })
        .ellipsize(pango::EllipsizeMode::End)
        .width_chars(chars)
        .max_width_chars(if expand { -1 } else { chars })
        .hexpand(expand)
        .build()
}

fn playback_cell(column: &Column) -> gtk::Box {
    let cell = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    // The active child fills this cell, but must not make the column itself
    // expand when its header and other rows keep the configured width.
    cell.set_hexpand(column.expand && !column.lock_width);
    cell.add_css_class("ddb-playback-cell");
    let icon = gtk::Image::builder()
        .pixel_size(16)
        .hexpand(true)
        .halign(gtk::Align::Center)
        .build();
    icon.add_css_class("ddb-playback-marker");
    let label = column_label(column);
    label.add_css_class("ddb-queue-marker");
    label.set_hexpand(true);
    label.set_visible(false);
    cell.append(&icon);
    cell.append(&label);
    cell
}

#[derive(Default)]
struct BoundRows(BTreeMap<usize, (EntryId, glib::WeakRef<gtk::Box>)>);

impl BoundRows {
    fn paint(cells: &gtk::Box, marker: Option<PlaybackMarker>, queue: Option<&str>) {
        if marker.is_some() {
            cells.add_css_class("ddb-current-track");
        } else {
            cells.remove_css_class("ddb-current-track");
        }
        let mut child = cells.first_child();
        while let Some(widget) = child.take() {
            child = widget.next_sibling();
            if !widget.has_css_class("ddb-playback-cell") {
                continue;
            }
            if let Some(icon) = widget.first_child().and_downcast::<gtk::Image>() {
                let (name, label) = marker.map(PlaybackMarker::icon).unzip();
                if icon.icon_name().as_deref() != name {
                    icon.set_icon_name(name);
                    icon.set_tooltip_text(label);
                }
                icon.set_visible(queue.is_none());
            }
            if let Some(label) = widget.last_child().and_downcast::<gtk::Label>() {
                let text = queue.unwrap_or_default();
                if label.label() != text {
                    label.set_label(text);
                    label.set_tooltip_text(queue);
                }
                label.set_visible(queue.is_some());
            }
        }
    }

    fn refresh(&mut self, source: &PlaylistModel) {
        self.0.retain(|_, (id, cells)| {
            let Some(cells) = cells.upgrade() else {
                return false;
            };
            let (playback, queue) = source.row_marker(*id);
            Self::paint(&cells, playback, queue.as_deref());
            true
        });
    }
}

const STALE_QUEUE_NOTICE: &str = "The playlist or marked rows changed. Open the queue menu again.";

struct QueueMenu {
    projection: glib::WeakRef<Projection>,
    shown: std::rc::Weak<Results>,
    marks: gtk::Bitset,
    can_add: bool,
    can_remove: bool,
}

impl QueueMenu {
    fn eligible(projection: &Projection) -> Option<(Rc<Results>, Arc<ddb_core::Snapshot>)> {
        if !projection.imp().fresh.get() {
            return None;
        }
        let shown = projection.results();
        let (tab, revision) = shown.source.tab.zip(shown.source.revision)?;
        let player = projection.player()?;
        let snapshot = player.snapshot();
        checked_tab(&snapshot, tab, revision, &shown.source.entries)?;
        player
            .can_edit_playback_queue(tab, revision)
            .then_some((shown, snapshot))
    }

    fn capture(projection: &Projection, position: u32, entry: EntryId) -> Option<Self> {
        if !projection.is_selected(position) {
            return None;
        }
        let (shown, snapshot) = Self::eligible(projection)?;
        if shown.entry(position).is_none_or(|row| row.id != entry) {
            return None;
        }
        let marks = projection.selection();
        let remaining = MAX_INTERACTIVE_PLAYBACK_QUEUE.saturating_sub(snapshot.queue.len());
        let can_add = marks.size() <= remaining as u64;
        let can_remove = snapshot.queue.iter().any(|id| {
            shown
                .positions
                .get(id)
                .is_some_and(|&position| marks.contains(position))
        });
        Some(Self {
            projection: projection.downgrade(),
            shown: Rc::downgrade(&shown),
            marks,
            can_add,
            can_remove,
        })
    }

    fn append(self, menu: &gtk::Box, popup: &gtk::Popover) {
        if !self.can_add {
            menu.append(&crate::preferences::note(&format!(
                "Playback queue holds at most {MAX_INTERACTIVE_PLAYBACK_QUEUE} entries.",
            )));
        }
        let actions = [
            ("Play Next", PlaybackQueueEdit::PlayNext, self.can_add),
            ("Play Later", PlaybackQueueEdit::PlayLater, self.can_add),
            (
                "Remove from Playback Queue",
                PlaybackQueueEdit::Remove,
                self.can_remove,
            ),
        ];
        let target = Rc::new(self);
        for (label, edit, allowed) in actions {
            let button = gtk::Button::with_label(label);
            button.set_has_frame(false);
            button.set_sensitive(allowed);
            let target = target.clone();
            let popup = popup.downgrade();
            button.connect_clicked(move |_| {
                if let Some(projection) = target.projection.upgrade() {
                    let feedback = target
                        .invoke(&projection, edit)
                        .unwrap_or_else(|message| message);
                    projection.explain(&feedback);
                }
                if let Some(popup) = popup.upgrade() {
                    popup.popdown();
                }
            });
            menu.append(&button);
        }
    }

    fn invoke(&self, projection: &Projection, edit: PlaybackQueueEdit) -> Result<String, String> {
        let shown = self.shown.upgrade().ok_or(STALE_QUEUE_NOTICE)?;
        if !projection.imp().fresh.get()
            || !Rc::ptr_eq(&shown, &projection.results())
            || !self.marks.equals(&projection.selection())
        {
            return Err(STALE_QUEUE_NOTICE.into());
        }
        let (tab, revision) = shown
            .source
            .tab
            .zip(shown.source.revision)
            .ok_or(STALE_QUEUE_NOTICE)?;
        let player = projection
            .player()
            .ok_or("Playback queue controls are unavailable.")?;
        let snapshot = player.snapshot();
        checked_tab(&snapshot, tab, revision, &shown.source.entries).ok_or(STALE_QUEUE_NOTICE)?;
        if !player.can_edit_playback_queue(tab, revision) {
            return Err("Playback queue actions are unavailable for this playlist.".into());
        }
        let ids = match edit {
            PlaybackQueueEdit::PlayNext | PlaybackQueueEdit::PlayLater => {
                let remaining = MAX_INTERACTIVE_PLAYBACK_QUEUE.saturating_sub(snapshot.queue.len());
                playlist_selection::ids(&shown, &self.marks, remaining).map_err(|()| {
                    format!(
                        "Playback queue holds at most {MAX_INTERACTIVE_PLAYBACK_QUEUE} entries.",
                    )
                })?
            }
            PlaybackQueueEdit::Remove => {
                visible_queue_removals(&shown, &snapshot.queue, |position| {
                    self.marks.contains(position)
                })
            }
        };
        if ids.is_empty() {
            return Ok("No marked tracks are in the playback queue.".into());
        }
        let changed = player
            .edit_playback_queue(tab, revision, &ids, edit)
            .map_err(|error| format!("Playback queue: {error}"))?;
        Ok(match edit {
            PlaybackQueueEdit::PlayNext => format!("Added {changed} to play next."),
            PlaybackQueueEdit::PlayLater => format!("Added {changed} to play later."),
            PlaybackQueueEdit::Remove if changed == 0 => {
                "No marked tracks are in the playback queue.".into()
            }
            PlaybackQueueEdit::Remove => format!("Removed {changed} from the playback queue."),
        })
    }
}

fn visible_queue_removals(
    shown: &Results,
    queue: &[EntryId],
    is_marked: impl Fn(u32) -> bool,
) -> Vec<EntryId> {
    // Remove only the intersection of exact marked visible occurrences and
    // the queue. A position map deduplicates repeated queue entries and
    // restores projection order; no TrackKey or URI participates.
    queue
        .iter()
        .filter_map(|&id| {
            let &position = shown.positions.get(&id)?;
            is_marked(position).then_some((position, id))
        })
        .collect::<BTreeMap<_, _>>()
        .into_values()
        .collect()
}

const STALE_RELOAD_NOTICE: &str =
    "The playlist or marked rows changed. Open Reload Metadata again.";

struct MetadataReloadMenu {
    projection: glib::WeakRef<Projection>,
    shown: std::rc::Weak<Results>,
    marks: gtk::Bitset,
}

impl MetadataReloadMenu {
    fn available(projection: &Projection) -> bool {
        projection.imp().metadata_reload.borrow().is_some()
    }

    fn capture(projection: &Projection, position: u32, clicked: EntryId) -> Option<Self> {
        if !Self::available(projection)
            || !projection.imp().fresh.get()
            || !projection.is_selected(position)
        {
            return None;
        }
        let shown = projection.results();
        if shown.entry(position)?.id != clicked {
            return None;
        }
        Some(Self {
            projection: projection.downgrade(),
            shown: Rc::downgrade(&shown),
            marks: projection.selection(),
        })
    }

    fn append(self, menu: &gtk::Box, popup: &gtk::Popover) {
        let button = gtk::Button::with_label("Reload Metadata");
        button.set_has_frame(false);
        let popup = popup.downgrade();
        button.connect_clicked(move |_| {
            if let Some(projection) = self.projection.upgrade() {
                if let Err(error) = self.invoke(&projection) {
                    projection.explain(&error);
                }
            }
            if let Some(popup) = popup.upgrade() {
                popup.popdown();
            }
        });
        menu.append(&button);
    }

    fn invoke(&self, projection: &Projection) -> Result<(), String> {
        let shown = self.shown.upgrade().ok_or(STALE_RELOAD_NOTICE)?;
        if !projection.imp().fresh.get()
            || !Rc::ptr_eq(&shown, &projection.results())
            || !self.marks.equals(&projection.selection())
        {
            return Err(STALE_RELOAD_NOTICE.into());
        }
        let (tab, revision) = shown
            .source
            .tab
            .zip(shown.source.revision)
            .ok_or(STALE_RELOAD_NOTICE)?;
        let player = projection.player().ok_or(STALE_RELOAD_NOTICE)?;
        checked_tab(&player.snapshot(), tab, revision, &shown.source.entries)
            .ok_or(STALE_RELOAD_NOTICE)?;
        if self.marks.size() > MAX_PROPERTIES_SELECTION as u64 {
            return Err(format!(
                "Reload Metadata accepts at most {MAX_PROPERTIES_SELECTION} marked tracks."
            ));
        }
        let ids = playlist_selection::ids(&shown, &self.marks, MAX_PROPERTIES_SELECTION)
            .map_err(|()| STALE_RELOAD_NOTICE)?;
        let tracks = metadata_reload_tracks(&shown, ids)?;
        let Some(service) = projection.imp().metadata_reload.borrow().clone() else {
            return Err("Reload Metadata is unavailable.".into());
        };
        if projection.imp().reloading_metadata.replace(true) {
            return Err("Reload Metadata is already running.".into());
        }
        projection.explain("Reloading metadata…");
        let projection = projection.downgrade();
        glib::MainContext::default().spawn_local(async move {
            let result = ask(
                service,
                FileRequest::TrackMetadataReload(TrackMetadataReloadTarget {
                    tab,
                    revision,
                    tracks,
                }),
            )
            .await;
            let Some(projection) = projection.upgrade() else {
                return;
            };
            projection.imp().reloading_metadata.set(false);
            let notice = match result {
                Ok(FileReply::TrackMetadataReloaded { updated: 0 }) => {
                    "Track metadata is already current.".into()
                }
                Ok(FileReply::TrackMetadataReloaded { updated }) => format!(
                    "Reloaded metadata for {updated} {}.",
                    if updated == 1 { "track" } else { "tracks" }
                ),
                Ok(_) => "The player did not confirm the metadata reload.".into(),
                Err(error) => format!("Reload Metadata: {error}"),
            };
            projection.explain(&notice);
        });
        Ok(())
    }
}

fn metadata_reload_tracks(
    shown: &Results,
    ids: Vec<EntryId>,
) -> Result<Vec<TrackActionTarget>, String> {
    if ids.is_empty() {
        return Err("Mark one or more visible playlist tracks before reloading metadata.".into());
    }
    ids.into_iter()
        .map(|id| {
            let entry = shown
                .positions
                .get(&id)
                .and_then(|&position| shown.entry(position))
                .ok_or(STALE_RELOAD_NOTICE)?;
            let track = &entry.track;
            if track.cue.is_some()
                || track.key.stream.is_some()
                || track.key.range != Default::default()
            {
                return Err(concat!(
                    "Reload Metadata requires whole local FLAC or DSF files. ",
                    "CUE and other track ranges cannot be included."
                )
                .into());
            }
            Ok(TrackActionTarget {
                entry: id,
                key: track.key.clone(),
            })
        })
        .collect()
}

fn row_submenu(menu: &gtk::Box, name: &str) -> (gtk::Popover, gtk::Box) {
    let items = gtk::Box::new(gtk::Orientation::Vertical, 2);
    let scroll = gtk::ScrolledWindow::builder()
        .max_content_height(330)
        .propagate_natural_height(true)
        .propagate_natural_width(true)
        .child(&items)
        .build();
    let nested = gtk::Popover::builder()
        .position(gtk::PositionType::Right)
        .has_arrow(false)
        .child(&scroll)
        .build();
    nested.add_css_class("menu");
    nested.add_css_class("ddb-context-menu");
    nested.add_css_class("ddb-track-context");
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.set_valign(gtk::Align::Center);
    let label = gtk::Label::builder()
        .label(name)
        .xalign(0.0)
        .hexpand(true)
        .valign(gtk::Align::Center)
        .build();
    let arrow = gtk::Image::from_icon_name("pan-end-symbolic");
    arrow.set_valign(gtk::Align::Center);
    row.append(&label);
    row.append(&arrow);
    let button = gtk::MenuButton::builder()
        .child(&row)
        .has_frame(false)
        .focus_on_click(false)
        .popover(&nested)
        .build();
    button.add_css_class("ddb-menu-item");
    menu.append(&button);
    (nested, items)
}

fn add_to_playlist_submenu(
    menu: &gtk::Box,
    popup: &gtk::Popover,
    model: &Projection,
    entry: &Entry,
) -> bool {
    let Some(player) = model.player() else {
        return false;
    };
    let shown = model.results();
    let Some((source, revision)) = shown.source.tab.zip(shown.source.revision) else {
        return false;
    };
    let snapshot = player.snapshot();
    if checked_tab(&snapshot, source, revision, &shown.source.entries).is_none() {
        return false;
    }
    let source_rows = shown.source.entries.clone();
    let id = entry.id;
    let key = entry.track.key.clone();
    let (_, items) = row_submenu(menu, "Add to Playlist");
    for tab in snapshot.tabs.iter() {
        let item = gtk::Button::builder()
            .label(&tab.title)
            .has_frame(false)
            .focus_on_click(false)
            .sensitive(player.is_playlist_locked(tab.id) != Some(true))
            .build();
        item.add_css_class("ddb-menu-item");
        if let Some(lbl) = item.child().and_downcast::<gtk::Label>() {
            lbl.set_xalign(0.0);
        }
        let (destination, dest_revision) = (tab.id, tab.revision);
        let (player, source_rows, key, popup, model) = (
            player.clone(),
            source_rows.clone(),
            key.clone(),
            popup.downgrade(),
            model.downgrade(),
        );
        item.connect_clicked(move |_| {
            if let Some(popup) = popup.upgrade() {
                popup.popdown();
            }
            let Some(model) = model.upgrade() else {
                return;
            };
            let live = player.snapshot();
            let exact_source =
                checked_tab(&live, source, revision, &source_rows).is_some_and(|source| {
                    source
                        .entries
                        .iter()
                        .any(|entry| entry.id == id && entry.track.key == key)
                });
            let exact_destination = live
                .tabs
                .iter()
                .any(|tab| tab.id == destination && tab.revision == dest_revision);
            if !exact_source
                || !exact_destination
                || player.is_playlist_locked(destination) == Some(true)
            {
                model.explain("The source or destination playlist changed. Open the menu again.");
            } else if player
                .try_command(ddb_core::Command::AddEntriesToPlaylist {
                    tab: destination,
                    entries: vec![id],
                })
                .is_err()
            {
                model.explain("The player is busy. The track was not added.");
            }
        });
        items.append(&item);
    }
    true
}

fn shell_submenu(
    menu: &gtk::Box,
    popup: &gtk::Popover,
    parent: &gtk::ApplicationWindow,
    model: &Projection,
) -> bool {
    use crate::files::{BatchTwoReply, BatchTwoRequest};
    let Some(service) = model.imp().metadata_reload.borrow().clone() else {
        return false;
    };
    let Ok(target) = PlaylistPane::projected_release_target(model, &model.results()) else {
        return false;
    };
    let (nested, items) = row_submenu(menu, "ShellExec");
    let status = crate::release_ui::selected_label("Loading configured commands…");
    items.append(&status);
    let (items, status, parent, popup, model) = (
        items.downgrade(),
        status.downgrade(),
        parent.downgrade(),
        popup.downgrade(),
        model.downgrade(),
    );
    let started = Cell::new(false);
    nested.connect_show(move |_| {
        if started.replace(true) {
            return;
        }
        let (items, status, parent, popup, model, target, service) = (
            items.clone(),
            status.clone(),
            parent.clone(),
            popup.clone(),
            model.clone(),
            target.clone(),
            service.clone(),
        );
        glib::spawn_future_local(async move {
            let reply =
                crate::batch_two_ui::ask(service.clone(), BatchTwoRequest::DesktopLoad).await;
            let (Some(items), Some(status)) = (items.upgrade(), status.upgrade()) else {
                return;
            };
            let actions = match reply {
                Ok(BatchTwoReply::Desktop(settings)) if !settings.shell_actions.is_empty() => {
                    settings.shell_actions
                }
                Ok(BatchTwoReply::Desktop(_)) => {
                    status.set_text("No ShellExec commands are configured.");
                    return;
                }
                Err(error) => {
                    status.set_text(&error);
                    return;
                }
                _ => {
                    status.set_text("ShellExec commands are unavailable.");
                    return;
                }
            };
            items.remove(&status);
            for action in actions {
                let item = gtk::Button::builder()
                    .label(&action.label)
                    .has_frame(false)
                    .focus_on_click(false)
                    .build();
                item.add_css_class("ddb-menu-item");
                if let Some(label) = item.child().and_downcast::<gtk::Label>() {
                    label.set_xalign(0.0);
                    label.set_hexpand(true);
                }
                let (parent, popup, model, service, target) = (
                    parent.clone(),
                    popup.clone(),
                    model.clone(),
                    service.clone(),
                    target.clone(),
                );
                item.connect_clicked(move |_| {
                    if let Some(popup) = popup.upgrade() {
                        popup.popdown();
                    }
                    let (Some(parent), Some(model)) = (parent.upgrade(), model.upgrade()) else {
                        return;
                    };
                    let data = model.results();
                    let unchanged = model.imp().fresh.get()
                        && PlaylistPane::projected_release_target(&model, &data)
                            .is_ok_and(|live| live == target)
                        && model.player().is_some_and(|player| {
                            checked_tab(
                                &player.snapshot(),
                                target.tab,
                                target.revision,
                                &data.source.entries,
                            )
                            .is_some()
                        });
                    if !unchanged {
                        model.explain("The marked tracks changed. Open ShellExec again.");
                        return;
                    }
                    let (parent, service, action, tracks) = (
                        parent.upcast(),
                        service.clone(),
                        action.clone(),
                        target.tracks.clone(),
                    );
                    glib::spawn_future_local(crate::batch_two_ui::run_shell_action(
                        parent, service, action, tracks,
                    ));
                });
                items.append(&item);
            }
        });
    });
    true
}

fn row_context(
    cells: &gtk::Box,
    item: &gtk::ListItem,
    selection: glib::WeakRef<Projection>,
    bookmarks: Option<Rc<crate::bookmarks::Actions>>,
    abx: Option<Rc<crate::abx::Actions>>,
    gain_batch: Option<Rc<crate::track_gain_batch::Actions>>,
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
            ("Play", "context-play-entry", "win.context-play-entry"),
            (
                "Add to Playlist →",
                "context-add-to-playlist",
                "win.context-add-to-playlist",
            ),
            (
                "Open Containing Folder",
                "context-open-folder",
                "win.context-open-folder",
            ),
            ("SACD Area…", "context-sacd-area", "win.context-sacd-area"),
            (
                "Track Spectrogram…",
                "track-spectrogram-entry",
                "win.track-spectrogram-entry",
            ),
        ]
        .into_iter()
        .filter(|(_, name, _)| {
            window
                .as_ref()
                .is_some_and(|window| window.lookup_action(name).is_some())
        })
        .collect::<Vec<_>>();
        let can_convert = window
            .as_ref()
            .is_some_and(|window| window.lookup_action("convert-marked").is_some());
        let Some(list) = cells
            .ancestor(gtk::ListView::static_type())
            .and_downcast::<gtk::ListView>()
        else {
            return;
        };
        if row_context_popup::is_open(&list) {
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
        // A comparison clicked in a playlist menu uses exactly that pane's
        // existing marks. Right-clicking an unmarked row may select it for
        // ordinary context actions, but cannot silently redefine ABX.
        let compare = abx.as_ref().and_then(|abx| {
            let selection = selection.upgrade()?;
            if !selection.is_selected(item.position()) {
                return None;
            }
            let projection = &selection;
            if !projection.imp().fresh.get() {
                return None;
            }
            let targets =
                PlaylistPane::projected_comparison_targets(&selection, &projection.results())
                    .ok()?;
            Some((abx.clone(), targets))
        });
        let legacy_gain = gain_batch
            .as_ref()
            .filter(|actions| actions.has_legacy())
            .cloned();
        // The scan uses the existing marks in this exact pane. Opening an
        // ordinary context menu on an unmarked row must not redefine a batch.
        let gain_batch = gain_batch.as_ref().and_then(|actions| {
            let selection = selection.upgrade()?;
            if !selection.is_selected(item.position()) {
                return None;
            }
            let projection = &selection;
            if !projection.imp().fresh.get() {
                return None;
            }
            let data = projection.results();
            let target = PlaylistPane::projected_gain_batch(&selection, &data);
            let release = PlaylistPane::projected_release_target(&selection, &data);
            Some((actions.clone(), target, release))
        });
        let has_legacy_actions = !actions.is_empty()
            || can_convert
            || bookmarks.is_some()
            || compare.is_some()
            || gain_batch.is_some()
            || legacy_gain.is_some();
        let trash = selection
            .upgrade()
            .as_ref()
            .and_then(|model| model.imp().trash.borrow().clone());
        if !has_legacy_actions
            && trash.is_none()
            && selection.upgrade().is_none_or(|model| {
                !MetadataReloadMenu::available(&model) && QueueMenu::eligible(&model).is_none()
            })
        {
            return;
        }
        gesture.set_state(gtk::EventSequenceState::Claimed);
        if let Some(selection) = selection.upgrade() {
            if !selection.imp().fresh.get() {
                return;
            }
            selection.primary(entry.id, true);
            if !selection.is_selected(item.position()) {
                selection.select_item(item.position(), true);
            }
        }
        // Like the original row context, right-click first applies the
        // ordinary selection. Queue buttons then use those exact visible
        // marks and never edit the marks or start playback themselves.
        let queue = selection
            .upgrade()
            .and_then(|selection| QueueMenu::capture(&selection, item.position(), entry.id));
        let reload = selection.upgrade().and_then(|selection| {
            MetadataReloadMenu::capture(&selection, item.position(), entry.id)
        });
        if !has_legacy_actions && queue.is_none() && reload.is_none() && trash.is_none() {
            return;
        }
        let trash = trash.and_then(|actions| {
            let model = selection.upgrade()?;
            let data = model.results();
            if !model.imp().fresh.get()
                || !model.is_selected(item.position())
                || data
                    .entry(item.position())
                    .is_none_or(|row| row.id != entry.id)
            {
                return None;
            }
            Some((actions, PlaylistPane::projected_trash_target(&model, &data)))
        });
        let conversion = can_convert
            .then(|| {
                let selection = selection.upgrade()?;
                let projection = &selection;
                let data = projection.results();
                if !selection.is_selected(item.position())
                    || data
                        .entry(item.position())
                        .is_none_or(|row| row.id != entry.id)
                {
                    return None;
                }
                Some(PlaylistPane::projected_conversion_marks(&selection, &data))
            })
            .flatten();
        let popup = gtk::Popover::new();
        let menu = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let has_other_actions = !actions.is_empty()
            || conversion.is_some()
            || compare.is_some()
            || gain_batch.is_some()
            || legacy_gain.is_some()
            || trash.is_some()
            || reload.is_some();
        let has_track_actions = queue.is_some() || has_other_actions;
        if let Some(queue) = queue {
            queue.append(&menu, &popup);
            if has_other_actions {
                menu.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
            }
        }
        if let Some(reload) = reload {
            reload.append(&menu, &popup);
        }
        for (title, _, action) in actions {
            if action == "win.context-add-to-playlist"
                && selection.upgrade().is_some_and(|projection| {
                    add_to_playlist_submenu(&menu, &popup, &projection, &entry)
                })
            {
                continue;
            }
            if action == "win.context-sacd-area"
                && !entry.track.key.uri.to_ascii_lowercase().ends_with(".iso")
            {
                continue;
            }
            if action == "win.context-open-folder"
                && !(entry.track.key.uri.starts_with('/')
                    || entry.track.key.uri.starts_with("file:"))
            {
                continue;
            }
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
        if window
            .as_ref()
            .is_some_and(|window| window.lookup_action("context-shell-exec").is_some())
            && !window
                .as_ref()
                .zip(selection.upgrade())
                .is_some_and(|(window, projection)| {
                    shell_submenu(&menu, &popup, window, &projection)
                })
        {
            let item = gtk::Button::builder()
                .label("ShellExec →")
                .has_frame(false)
                .build();
            let anchor = cells.downgrade();
            let weak = popup.downgrade();
            item.connect_clicked(move |_| {
                if let Some(anchor) = anchor.upgrade() {
                    let _ = anchor.activate_action("win.context-shell-exec", None);
                }
                if let Some(popup) = weak.upgrade() {
                    popup.popdown();
                }
            });
            menu.append(&item);
        }
        if let Some(marks) = conversion {
            let item = gtk::Button::with_label("Convert…");
            item.set_has_frame(false);
            let anchor = cells.downgrade();
            let popup = popup.downgrade();
            let projection = selection.clone();
            let marks = marks.map(|marks| marks.to_variant());
            item.connect_clicked(move |_| {
                match &marks {
                    Ok(marks) => {
                        if let Some(anchor) = anchor.upgrade() {
                            let _ = anchor.activate_action("win.convert-marked", Some(marks));
                        }
                    }
                    Err(message) => {
                        if let Some(projection) = projection.upgrade() {
                            projection.explain(message);
                        }
                    }
                }
                if let Some(popup) = popup.upgrade() {
                    popup.popdown();
                }
            });
            menu.append(&item);
        }
        if let Some((actions, target)) = trash {
            actions.append_row(&menu, &popup, target);
        }
        if let Some((abx, targets)) = compare {
            let item = gtk::Button::with_label("Blind Comparison…");
            item.set_has_frame(false);
            let popup = popup.downgrade();
            item.connect_clicked(move |_| {
                if let Some(popup) = popup.upgrade() {
                    popup.popdown();
                }
                abx.open(Ok(targets.clone()));
            });
            menu.append(&item);
        }
        if let Some((batch, target, release)) = gain_batch {
            for (_, label, mode) in crate::release_ui::RG_ACTIONS {
                let item = gtk::Button::with_label(label);
                item.set_has_frame(false);
                let popup = popup.downgrade();
                let batch = batch.clone();
                let release = release.clone();
                item.connect_clicked(move |_| {
                    if let Some(popup) = popup.upgrade() {
                        popup.popdown();
                    }
                    batch.open_release(release.clone(), mode);
                });
                menu.append(&item);
            }
            let item = gtk::Button::with_label("Scan ReplayGain…");
            item.set_has_frame(false);
            let popup = popup.downgrade();
            item.connect_clicked(move |_| {
                if let Some(popup) = popup.upgrade() {
                    popup.popdown();
                }
                batch.open(target.clone());
            });
            menu.append(&item);
        }
        if let Some(actions) = legacy_gain {
            if let Some(model) = selection.upgrade() {
                let data = model.results();
                if model.imp().fresh.get()
                    && model.is_selected(item.position())
                    && data
                        .entry(item.position())
                        .is_some_and(|row| row.id == entry.id)
                {
                    if let Some((tab, revision)) = data.source.tab.zip(data.source.revision) {
                        actions.append_legacy_rows(
                            &menu,
                            &popup,
                            Ok(LegacyReplayGainScope::UnscannedPlaylist { tab, revision }),
                            PlaylistPane::projected_legacy_gain_remove(&model, &data),
                        );
                    }
                }
            }
        }
        if let Some(actions) = bookmarks {
            if has_track_actions {
                menu.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
            }
            actions.append_rows(&menu, &popup, &entry);
        }
        row_context_popup::place(&popup, &menu, &cells, &list, x, y);
        // A list-owned popover does not disappear automatically when its
        // original virtual row is recycled. Close it on that exact change.
        let popup_ref = popup.downgrade();
        let row_changed = Cell::new(Some(item.connect_item_notify(move |_| {
            if let Some(popup) = popup_ref.upgrade() {
                popup.popdown();
            }
        })));
        let original_row = item.downgrade();
        popup.connect_closed(move |popup| {
            if let (Some(row), Some(handler)) = (original_row.upgrade(), row_changed.take()) {
                row.disconnect(handler);
            }
            let popup = popup.downgrade();
            glib::idle_add_local_once(move || {
                if let Some(popup) = popup.upgrade().filter(|popup| popup.parent().is_some()) {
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

#[allow(clippy::too_many_arguments)]
fn make_columns(
    columns: &[Column],
    selection: &Projection,
    source: &PlaylistModel,
    bound: Rc<RefCell<BoundRows>>,
    bookmarks: Option<Rc<crate::bookmarks::Actions>>,
    abx: Option<Rc<crate::abx::Actions>>,
    gain_batch: Option<Rc<crate::track_gain_batch::Actions>>,
    palette: PlaybackTextPalette,
) -> Result<(column_resize::Header, gtk::ListView), &'static str> {
    let header = column_resize::Header::new(columns);
    let compiled: Vec<_> = columns
        .iter()
        .map(|column| {
            (!column.is_playback_marker())
                .then(|| compile(&column.format))
                .transpose()
        })
        .collect::<Result<_, _>>()?;
    let compiled = Rc::new(compiled);
    let palette_items = BoundPaletteItems::default();
    let columns = columns.to_vec();
    let sizes = header.sizes.clone();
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
                let cell = playback_cell(column);
                size.add_widget(&cell);
                cells.append(&cell);
            } else {
                let label = column_label(column);
                size.add_label(&label);
                cells.append(&label);
            }
        }
        // Match the narrow handle after the final header even when the list
        // is horizontally scrolled to the last column.
        cells.append(&column_resize::last_gap());
        row_context(
            &cells,
            item,
            select_for_context.clone(),
            bookmarks.clone(),
            abx.clone(),
            gain_batch.clone(),
        );
        let item_ref = item.downgrade();
        let selection_ref = select_for_context.clone();
        let click = gtk::GestureClick::builder()
            .button(1)
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        click.connect_pressed(move |gesture, _, _, _| {
            let (Some(item), Some(selection)) = (item_ref.upgrade(), selection_ref.upgrade())
            else {
                return;
            };
            let model = &selection;
            if !model.imp().fresh.get() {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                return;
            }
            let position = item.position();
            let Some(entry) = model.entry(position) else {
                return;
            };
            let modifiers = gesture.current_event_state();
            let ctrl = modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK);
            if modifiers.contains(gtk::gdk::ModifierType::SHIFT_MASK) {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                model.range(position, ctrl);
                return;
            }
            // GTK still performs ordinary click/Ctrl-click and double-click activation.
            model.primary(entry.id, true);
            model.explain("");
        });
        cells.add_controller(click);
        stack.add_named(&cells, Some("track"));
        item.set_child(Some(&stack));
    });
    let visible = bound.clone();
    let source = source.clone();
    let programs_for_bind = compiled.clone();
    let items_for_bind = palette_items.clone();
    let palette_for_bind = palette.clone();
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
                let (playback, queue) = source.row_marker(entry.id);
                BoundRows::paint(&cells, playback, queue.as_deref());
                items_for_bind
                    .borrow_mut()
                    .insert(stack.as_ptr() as usize, item.downgrade());
                paint_track_text(
                    item,
                    &row,
                    *index,
                    &cells,
                    &programs_for_bind,
                    &palette_for_bind,
                );
            }
        }
    });
    let palette_for_unbind = palette_items.clone();
    factory.connect_unbind(move |_, item| {
        if let Some(stack) = item
            .downcast_ref::<gtk::ListItem>()
            .and_then(|item| item.child())
            .and_downcast::<gtk::Stack>()
        {
            let key = stack.as_ptr() as usize;
            bound.borrow_mut().0.remove(&key);
            palette_for_unbind.borrow_mut().remove(&key);
            if let Some(cells) = stack.child_by_name("track").and_downcast::<gtk::Box>() {
                BoundRows::paint(&cells, None, None);
            }
        }
    });
    let view = gtk::ListView::new(Some(selection.clone()), Some(factory));
    // Factory binding and selection signals are part of GTK's row lifecycle.
    // Defer both kinds of repaint and consult only still-bound weak items.
    // Never walk the logical model to update text attributes.
    let palette_items = Rc::downgrade(&palette_items);
    let pending = Rc::new(Cell::new(false));
    let palette_for_repaint = palette.clone();
    let repaint: PaletteObserver = Rc::new(move || {
        if pending.replace(true) {
            return;
        }
        let pending = pending.clone();
        let palette_items = palette_items.clone();
        let compiled = compiled.clone();
        let palette = palette_for_repaint.clone();
        glib::idle_add_local_once(move || {
            pending.set(false);
            let Some(palette_items) = palette_items.upgrade() else {
                return;
            };
            let items = palette_items
                .borrow()
                .values()
                .filter_map(glib::WeakRef::upgrade)
                .collect::<Vec<_>>();
            for item in items {
                repaint_palette_text(&item, &compiled, &palette);
            }
        });
    });
    palette.subscribe(&repaint);
    selection.connect_selection_changed(move |_, _, _| {
        if palette.enabled() {
            repaint();
        }
    });
    view.add_css_class("ddb-playlist");
    Ok((header, view))
}

pub(crate) const MAX_PROPERTIES_SELECTION: usize = MAX_EXPLICIT_PLAYLIST_MARKS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SelectionEdit {
    All,
    None,
    Invert,
}

const TOOL_SELECTION_NOTICE: &str = "This tool accepts at most 128 marked tracks.";
const MARKS_LIMIT_NOTICE: &str =
    "Playlist marks exceed the supported limit or could not be allocated.";
const MARKS_STALE_NOTICE: &str = "Playlist changed before selection could be saved.";
const FIND_MARKS_HINT: &str = "Find marks the current results when you close the search.";

struct FindSelection {
    tab: PlaylistId,
    revision: u64,
    entries: Arc<[Entry]>,
    expected_marks: Arc<[EntryId]>,
    edited: bool,
    request: Option<u64>,
}

struct Live {
    source: PlaylistModel,
    model: Projection,
    view: glib::WeakRef<gtk::ListView>,
    generation: Arc<AtomicU64>,
    running: Cell<bool>,
    ready: Cell<Option<u64>>,
    connected: RefCell<Vec<glib::SignalHandlerId>>,
    query: RefCell<String>,
    mode: Cell<Mode>,
    active: Cell<bool>,
    find_selection: RefCell<Option<FindSelection>>,
    grouping: Option<GroupFormats>,
    grouped: Cell<bool>,
    status: glib::WeakRef<gtk::Label>,
    viewport: RefCell<Option<Rc<Viewport>>>,
}

impl Drop for Live {
    fn drop(&mut self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        for id in self.connected.get_mut().drain(..) {
            self.source.disconnect(id);
        }
    }
}

fn checked_tab<'a>(
    state: &'a ddb_core::Snapshot,
    tab: PlaylistId,
    revision: u64,
    entries: &Arc<[Entry]>,
) -> Option<&'a ddb_core::TabSnapshot> {
    (state.active == Some(tab)).then_some(())?;
    state.tabs.iter().find(|slot| {
        slot.id == tab && slot.revision == revision && Arc::ptr_eq(&slot.entries, entries)
    })
}

impl Live {
    fn first_search_hit(&self, text: &str) -> Option<(Rc<Results>, Entry)> {
        if text.trim().is_empty()
            || text != self.query.borrow().as_str()
            || !self.active.get()
            || self.ready.get() != Some(self.generation.load(Ordering::Relaxed))
            || !self.model.imp().fresh.get()
        {
            return None;
        }
        let results = self.model.results();
        if !results.filtered {
            return None;
        }
        let entry = results.rows.iter().find_map(|row| match row {
            Row::Track(index) => results.source.entries.get(*index).cloned(),
            _ => None,
        })?;
        if let Some(player) = self.model.player() {
            let (tab, revision) = results.source.tab.zip(results.source.revision)?;
            checked_tab(&player.snapshot(), tab, revision, &results.source.entries)?;
        }
        Some((results, entry))
    }

    fn enqueue_search_hit(&self, text: &str) {
        let Some((results, entry)) = self.first_search_hit(text) else {
            self.model
                .explain("Wait for the current search results, or enter a matching query.");
            return;
        };
        let Some((tab, revision)) = results.source.tab.zip(results.source.revision) else {
            return;
        };
        let Some(player) = self.model.player() else {
            return;
        };
        let response =
            player.edit_playback_queue(tab, revision, &[entry.id], PlaybackQueueEdit::PlayLater);
        match response {
            Ok(1) => self
                .model
                .explain("Added the first search result to the playback queue."),
            Ok(_) => self
                .model
                .explain("The playback queue did not accept the search result."),
            Err(error) => self.model.explain(&format!("Playback queue: {error}")),
        }
    }

    fn cancel_find_selection(&self) {
        if self.find_selection.take().is_some() {
            self.model.explain("");
        }
    }

    fn configure_find(&self, legacy: bool) -> bool {
        self.cancel_find_selection();
        if !legacy {
            return true;
        }
        if !self.model.imp().fresh.get() || self.view.upgrade().is_none_or(|view| !view.is_mapped())
        {
            return false;
        }
        let data = self.model.results();
        let Some((tab, revision)) = data.source.tab.zip(data.source.revision) else {
            return false;
        };
        let Some(expected_marks) = self.saved_marks(&data) else {
            return false;
        };
        self.find_selection.replace(Some(FindSelection {
            tab,
            revision,
            entries: data.source.entries.clone(),
            expected_marks,
            edited: false,
            request: None,
        }));
        self.model.explain(FIND_MARKS_HINT);
        true
    }

    fn finish_find_selection(&self, text: &str) {
        let Some(find) = self.find_selection.take() else {
            return;
        };
        self.model.explain("");
        if !find.edited || text.trim().is_empty() {
            return;
        }
        let show = self.model.results();
        let generation = self.generation.load(Ordering::Relaxed);
        if find.request != Some(generation)
            || self.ready.get() != Some(generation)
            || !self.active.get()
            || !self.model.imp().fresh.get()
            || self.view.upgrade().is_none_or(|view| !view.is_mapped())
            || text != self.query.borrow().as_str()
            || !show.filtered
            || show.source.tab != Some(find.tab)
            || show.source.revision != Some(find.revision)
            || !Arc::ptr_eq(&show.source.entries, &find.entries)
        {
            self.model
                .explain("Find did not change marks: the current results are not ready.");
            return;
        }
        let Some(player) = self.model.player() else {
            return;
        };
        let state = player.snapshot();
        if !checked_tab(&state, find.tab, find.revision, &find.entries)
            .is_some_and(|tab| tab.selected.as_ref() == find.expected_marks.as_ref())
        {
            self.model.explain(MARKS_STALE_NOTICE);
            return;
        }
        let positions = self.model.selectable_positions();
        let Ok(marks) = playlist_selection::ids(&show, &positions, MAX_PLAYLIST_SELECTION_MARKS)
        else {
            self.model.explain(MARKS_LIMIT_NOTICE);
            return;
        };

        // Explicit Find replaces this playlist's marks with its exact result
        // set, including a valid zero-result query. Ordinary filtered marking
        // continues to preserve old marks on rows hidden by its query.
        if player
            .replace_playlist_marks(find.tab, find.revision, &find.expected_marks, &marks)
            .is_err()
        {
            self.model.explain(MARKS_STALE_NOTICE);
            return;
        }

        // Seed this pane before hiding the bar. Its full projection will remap
        // exact occurrence IDs without changing another pane's filter.
        let muted = self.model.imp().writing_marks_muted.replace(true);
        self.model.apply_marks(positions, false);
        self.model.imp().writing_marks_muted.set(muted);
    }

    fn saved_marks(&self, data: &Results) -> Option<Arc<[EntryId]>> {
        let player = self.model.player()?;
        let state = player.snapshot();
        let (tab, revision) = data.source.tab.zip(data.source.revision)?;
        checked_tab(&state, tab, revision, &data.source.entries).map(|saved| saved.selected.clone())
    }

    fn accept_marks(&self, proposed: &gtk::Bitset) -> bool {
        self.cancel_find_selection();
        let Some(player) = self.model.player() else {
            // Unconnected previews and isolated tests use the same native model.
            return true;
        };
        if !self.model.imp().fresh.get() || self.view.upgrade().is_none_or(|view| !view.is_mapped())
        {
            return false;
        }
        let shown = self.model.results();
        let Some((tab, revision)) = shown.source.tab.zip(shown.source.revision) else {
            return false;
        };
        let state = player.snapshot();
        let Some(saved) = checked_tab(&state, tab, revision, &shown.source.entries) else {
            self.model.explain(MARKS_STALE_NOTICE);
            return false;
        };
        let Ok(new_marks) = playlist_selection::merge_hidden(
            &shown,
            proposed,
            &saved.selected,
            MAX_PLAYLIST_SELECTION_MARKS,
        ) else {
            self.model.explain(MARKS_LIMIT_NOTICE);
            return false;
        };
        if player
            .replace_playlist_marks(tab, revision, &saved.selected, &new_marks)
            .is_err()
        {
            self.model.explain(MARKS_STALE_NOTICE);
            return false;
        }
        self.model.explain("");
        true
    }

    fn refresh(self: &Rc<Self>) {
        self.flush_viewport();
        if let Some(viewport) = self.viewport.borrow().as_ref() {
            viewport.intent.take();
            viewport.dragging.set(false);
        }
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.model.imp().fresh.set(false);
        self.launch();
    }

    fn publish(self: &Rc<Self>, results: Results) {
        let Some(view) = self.view.upgrade() else {
            return;
        };
        let imp = self.model.imp();
        let old = self.model.results();
        let same_tab = old.same_tab(&results);
        let marks = self.model.selection();
        let restored = gtk::Bitset::new_empty();
        if same_tab {
            if let Some((iter, first)) = gtk::BitsetIter::init_first(&marks) {
                for position in std::iter::once(first).chain(iter) {
                    if let Some(target) = old
                        .entry(position)
                        .and_then(|entry| results.positions.get(&entry.id))
                    {
                        restored.add(*target);
                    }
                }
            }
        }
        if let Some(saved) = self.saved_marks(&results) {
            // Preserve this pane's marks that survived reprojection. Hydrate
            // newly visible saved occurrence IDs, not the neighboring duplicate.
            for id in saved
                .iter()
                .filter(|id| !same_tab || !old.positions.contains_key(id))
            {
                if let Some(&position) = results.positions.get(id) {
                    restored.add(position);
                }
            }
        }
        for reference in [&imp.primary, &imp.anchor] {
            if !same_tab
                || reference
                    .get()
                    .is_some_and(|id| !results.positions.contains_key(&id))
            {
                reference.set(None);
            }
        }
        // Detach GTK's viewport before the complete list replacement. New
        // positions and their selected state are installed before items-changed.
        let marks_muted = imp.writing_marks_muted.replace(true);
        view.set_model(None::<&gtk::SelectionModel>);
        self.model.replace(results, Some(restored));
        imp.startup_scrolled.set(false);
        view.set_model(Some(&self.model));
        imp.writing_marks_muted.set(marks_muted);
        imp.fresh.set(true);
        self.model.apply_startup_mark(&view);
        if let Some(viewport) = self.viewport.borrow().as_ref() {
            viewport.restore(self, &view);
        }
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
                    live.publish(results);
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

/// Capture only bound visible rows after real input. Search/view refreshes
/// and programmatic startup scrolls must not overwrite a tab's saved anchor.
struct Viewport {
    player: Arc<dyn Control>,
    scroll: glib::WeakRef<gtk::ScrolledWindow>,
    input: Cell<u64>,
    intent: RefCell<Option<ViewportIntent>>,
    dragging: Cell<bool>,
    pending: RefCell<Option<Rc<Results>>>,
}

struct ViewportIntent {
    projection: std::rc::Weak<Results>,
    at: Instant,
}

impl Viewport {
    fn install(player: Arc<dyn Control>, scroll: &gtk::ScrolledWindow, live: &Rc<Live>) {
        let viewport = Rc::new(Self {
            player,
            scroll: scroll.downgrade(),
            input: Cell::new(0),
            intent: RefCell::new(None),
            dragging: Cell::new(false),
            pending: RefCell::new(None),
        });
        let input = gtk::EventControllerLegacy::new();
        input.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(&viewport);
        let owner = Rc::downgrade(live);
        input.connect_event(move |_, event| {
            use gtk::gdk::EventType;
            if let (Some(viewport), Some(live)) = (weak.upgrade(), owner.upgrade()) {
                match event.event_type() {
                    EventType::ButtonPress | EventType::TouchBegin => viewport.dragging.set(true),
                    EventType::ButtonRelease | EventType::TouchEnd | EventType::TouchCancel => {
                        viewport.dragging.set(false);
                    }
                    EventType::MotionNotify if viewport.dragging.get() => {}
                    EventType::TouchUpdate | EventType::Scroll | EventType::KeyPress => {}
                    _ => return glib::Propagation::Proceed,
                }
                viewport.input.set(viewport.input.get().wrapping_add(1));
                let data = live.model.results();
                let intent =
                    (live.model.imp().fresh.get() && !data.filtered).then(|| ViewportIntent {
                        projection: Rc::downgrade(&data),
                        at: Instant::now(),
                    });
                viewport.intent.replace(intent);
            }
            glib::Propagation::Proceed
        });
        // Observe scroll on an ancestor before the ScrolledWindow's own
        // controller consumes it. The wrapper is dedicated to this view.
        let input_scope = scroll.parent().unwrap_or_else(|| scroll.clone().upcast());
        input_scope.add_controller(input);
        let weak = Rc::downgrade(live);
        scroll.vadjustment().connect_value_changed(move |_| {
            if let Some(live) = weak.upgrade() {
                if let Some(viewport) = live.viewport.borrow().as_ref() {
                    viewport.capture(&live);
                }
            }
        });
        live.model
            .imp()
            .viewport
            .replace(Some(Rc::downgrade(&viewport)));
        live.viewport.replace(Some(viewport));
    }

    fn capture(self: &Rc<Self>, live: &Rc<Live>) {
        let data = live.model.results();
        if !live.model.imp().fresh.get()
            || data.filtered
            || self.pending.borrow().is_some()
            || !self.intent.borrow().as_ref().is_some_and(|intent| {
                intent.projection.ptr_eq(&Rc::downgrade(&data))
                    && (self.dragging.get() || intent.at.elapsed() < Duration::from_millis(500))
            })
        {
            return;
        }
        let Some(view) = live.view.upgrade().filter(WidgetExt::is_mapped) else {
            return;
        };
        self.pending.replace(Some(data.clone()));
        let (owner, viewport) = (Rc::downgrade(live), Rc::downgrade(self));
        let wait_for_layout = Cell::new(true);
        view.add_tick_callback(move |_, _| {
            let (Some(live), Some(viewport)) = (owner.upgrade(), viewport.upgrade()) else {
                return glib::ControlFlow::Break;
            };
            if !viewport
                .pending
                .borrow()
                .as_ref()
                .is_some_and(|saved| Rc::ptr_eq(saved, &data))
            {
                return glib::ControlFlow::Break;
            }
            if wait_for_layout.replace(false) {
                return glib::ControlFlow::Continue;
            }
            viewport.flush(&live);
            glib::ControlFlow::Break
        });
    }

    fn flush(&self, live: &Live) {
        let Some(data) = self.pending.take() else {
            return;
        };
        if data.filtered
            || !live.model.imp().fresh.get()
            || !Rc::ptr_eq(&data, &live.model.results())
        {
            return;
        }
        let Some((tab, revision)) = data.source.tab.zip(data.source.revision) else {
            return;
        };
        let Some(scroll) = self.scroll.upgrade() else {
            return;
        };
        if let Some(anchor) = live.model.visible_viewport(&scroll, &data) {
            if self.player.playlist_viewport(tab, revision) != Some(anchor) {
                let _ = self
                    .player
                    .set_playlist_viewport(tab, revision, Some(anchor));
            }
        }
    }

    fn restore(self: &Rc<Self>, live: &Rc<Live>, view: &gtk::ListView) {
        let data = live.model.results();
        if data.filtered || !live.model.imp().fresh.get() || live.model.imp().startup_scrolled.get()
        {
            return;
        }
        let Some(saved) = data
            .source
            .tab
            .zip(data.source.revision)
            .and_then(|(tab, revision)| self.player.playlist_viewport(tab, revision))
        else {
            return;
        };
        let Some(&position) = data.positions.get(&saved.anchor) else {
            return;
        };
        let user_input = self.input.get();
        let (owner, viewport) = (Rc::downgrade(live), Rc::downgrade(self));
        let frames = Cell::new(0_u8);
        view.add_tick_callback(move |view, _| {
            let (Some(live), Some(viewport)) = (owner.upgrade(), viewport.upgrade()) else {
                return glib::ControlFlow::Break;
            };
            if viewport.input.get() != user_input
                || !live.model.imp().fresh.get()
                || !Rc::ptr_eq(&data, &live.model.results())
                || live.model.imp().startup_scrolled.get()
            {
                return glib::ControlFlow::Break;
            }
            if frames.get() == 0 {
                frames.set(1);
                let _ = view.activate_action("list.scroll-to-item", Some(&position.to_variant()));
                return glib::ControlFlow::Continue;
            }
            if let Some((scroll, bounds)) = viewport.scroll.upgrade().and_then(|scroll| {
                let bounds = live
                    .model
                    .bound_widget(saved.anchor)?
                    .compute_bounds(&scroll)?;
                (bounds.height() > 0.0).then_some((scroll, bounds))
            }) {
                let adjustment = scroll.vadjustment();
                let inset =
                    f64::from(bounds.height()) * f64::from(saved.row_offset_per_mille) / 1000.0;
                let offset = adjustment.value() + f64::from(bounds.y()) + inset;
                let upper = (adjustment.upper() - adjustment.page_size()).max(adjustment.lower());
                // No focus or selection change; index remains a GTK projection detail.
                adjustment.set_value(offset.clamp(adjustment.lower(), upper));
                return glib::ControlFlow::Break;
            }
            frames.set(frames.get() + 1);
            if frames.get() < 20 {
                glib::ControlFlow::Continue
            } else {
                glib::ControlFlow::Break
            }
        });
    }
}

impl Live {
    fn flush_viewport(&self) {
        if let Some(viewport) = self.viewport.borrow().as_ref() {
            viewport.flush(self);
        }
    }
}

impl Projection {
    fn visible_viewport(
        &self,
        scroll: &gtk::ScrolledWindow,
        data: &Results,
    ) -> Option<PlaylistViewport> {
        let bound = self.imp().bound.borrow().as_ref()?.upgrade()?;
        let rows = bound.borrow();
        let realized: HashMap<_, _> = rows
            .0
            .values()
            .filter_map(|(id, weak)| {
                let row = weak.upgrade()?.parent()?.parent()?;
                (row.is_mapped() && row.is_child_visible() && data.positions.contains_key(id))
                    .then(|| (row.as_ptr() as usize, (*id, row)))
            })
            .collect();
        if realized.is_empty() || scroll.width() <= 0 {
            return None;
        }

        // GtkListView may keep an offscreen row bound (including the first
        // row). Allocation alone cannot establish visibility. Use the same
        // clipped hit testing as input, and look up only an exact bound row.
        // Skip group headers and empty space without materializing more rows.
        let width = f64::from(scroll.width());
        let sample_columns = [width * 0.5, width * 0.125];
        let limit = scroll.height().min(4096);
        for y in 0..limit {
            let y = f64::from(y) + 0.5;
            for x in sample_columns {
                let mut picked = scroll.pick(x, y, gtk::PickFlags::NON_TARGETABLE);
                while let Some(widget) = picked {
                    if widget == *scroll.upcast_ref::<gtk::Widget>() {
                        break;
                    }
                    if let Some((anchor, row)) = realized.get(&(widget.as_ptr() as usize)) {
                        let bounds = row.compute_bounds(scroll)?;
                        let height = f64::from(bounds.height());
                        if height > 0.0 {
                            let inset =
                                (-f64::from(bounds.y()) * 1000.0 / height).clamp(0.0, 999.0);
                            return Some(PlaylistViewport {
                                anchor: *anchor,
                                row_offset_per_mille: inset as u16,
                            });
                        }
                        break;
                    }
                    picked = widget.parent();
                }
            }
        }
        None
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CurrentRowReveal {
    WaitingForProjection,
    HiddenBySearch,
    Missing,
    Revealed,
}

/// A concrete playlist panel with GTK widget handles for a window's focus actions.
pub struct PlaylistPane {
    pub widget: gtk::Box,
    pub view: gtk::ListView,
    pub search_bar: gtk::SearchBar,
    pub search: gtk::SearchEntry,
    pub(crate) grouping: gtk::CheckButton,
    header: column_resize::Header,
    scroll: gtk::ScrolledWindow,
    live: Rc<Live>,
}

impl PlaylistPane {
    pub fn new(
        source: &PlaylistModel,
        settings: &PlaylistSettings,
        activate: impl FnMut(Entry) + 'static,
    ) -> Result<Self, &'static str> {
        Self::with_bookmarks(
            source,
            settings,
            None,
            None,
            None,
            None,
            PlaybackTextPalette::default(),
            activate,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_bookmarks(
        source: &PlaylistModel,
        settings: &PlaylistSettings,
        bookmarks: Option<Rc<crate::bookmarks::Actions>>,
        abx: Option<Rc<crate::abx::Actions>>,
        gain_batch: Option<Rc<crate::track_gain_batch::Actions>>,
        notice: Option<&gtk::Label>,
        palette: PlaybackTextPalette,
        activate: impl FnMut(Entry) + 'static,
    ) -> Result<Self, &'static str> {
        settings.validate()?;
        let model: Projection = glib::Object::new();
        model.imp().notice.set(notice);
        let bound = Rc::new(RefCell::new(BoundRows::default()));
        model.imp().bound.replace(Some(Rc::downgrade(&bound)));
        let (header, view) = make_columns(
            &settings.columns,
            &model,
            source,
            bound.clone(),
            bookmarks,
            abx,
            gain_batch,
            palette,
        )?;
        let status = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::End)
            .visible(false)
            .build();
        status.add_css_class("dim-label");
        status.connect_notify_local(Some("label"), |lbl, _| {
            lbl.set_visible(!lbl.label().is_empty());
        });
        let search = gtk::SearchEntry::new();
        search.set_hexpand(true);
        search.set_placeholder_text(Some("Search tracks (for example artist:Evans)"));
        let mode =
            gtk::DropDown::from_strings(&["Text", "Fuzzy", "Wildcards", "Regular expression"]);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row.append(&search);
        row.append(&mode);
        row.append(&status);
        // The visibility notification also fires for programmatic hides.
        // Handle user dismissal explicitly instead of committing from it.
        let close_search = gtk::Button::from_icon_name("window-close-symbolic");
        close_search.add_css_class("flat");
        close_search.add_css_class("circular");
        close_search.set_tooltip_text(Some("Close search"));
        close_search.update_property(&[gtk::accessible::Property::Label("Close search")]);
        row.append(&close_search);
        let search_bar = gtk::SearchBar::builder()
            .show_close_button(false)
            .child(&row)
            .build();
        search_bar.connect_entry(&search);
        let group = gtk::CheckButton::with_label("Group tracks");
        group.set_sensitive(settings.grouping.is_some());
        group.set_active(settings.initially_grouped());
        let scroll = gtk::ScrolledWindow::builder()
            .hexpand(true)
            .vexpand(true)
            .child(&view)
            .build();
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 4);
        widget.append(&search_bar);
        widget.append(&header.scroller(&scroll));
        let horizontal = scroll.hadjustment();
        let wheel = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
        wheel.set_propagation_phase(gtk::PropagationPhase::Capture);
        wheel.connect_scroll(move |controller, dx, dy| {
            if !controller
                .current_event_state()
                .contains(gtk::gdk::ModifierType::SHIFT_MASK)
            {
                return glib::Propagation::Proceed;
            }
            let shift = if dy != 0.0 { dy } else { dx };
            let low = horizontal.lower();
            let high = (horizontal.upper() - horizontal.page_size()).max(low);
            horizontal.set_value((horizontal.value() + shift * 36.0).clamp(low, high));
            glib::Propagation::Stop
        });
        scroll.add_controller(wheel);
        let scroll_frame = gtk::Box::new(gtk::Orientation::Vertical, 0);
        scroll_frame.set_vexpand(true);
        scroll_frame.append(&scroll);
        widget.append(&scroll_frame);
        let live = Rc::new(Live {
            source: source.clone(),
            model: model.clone(),
            view: view.downgrade(),
            status: status.downgrade(),
            generation: Arc::new(AtomicU64::new(0)),
            running: Cell::new(false),
            ready: Cell::new(None),
            connected: RefCell::new(Vec::new()),
            query: RefCell::new(String::new()),
            mode: Cell::new(Mode::Text),
            active: Cell::new(false),
            find_selection: RefCell::new(None),
            grouped: Cell::new(settings.initially_grouped()),
            grouping: settings
                .grouping
                .as_ref()
                .map(GroupFormats::new)
                .transpose()?,
            viewport: RefCell::new(None),
        });
        let weak = Rc::downgrade(&live);
        model.install_mark_commit(move |proposed| {
            weak.upgrade()
                .is_some_and(|live| live.accept_marks(proposed))
        });
        let keyboard = gtk::EventControllerKey::new();
        keyboard.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak_model = model.downgrade();
        let weak_view = view.downgrade();
        keyboard.connect_key_pressed(move |_, key, _, modifiers| {
            use gtk::gdk::{Key, ModifierType as Mod};
            let (Some(model), Some(view)) = (weak_model.upgrade(), weak_view.upgrade()) else {
                return glib::Propagation::Proceed;
            };
            let mods = modifiers & gtk::accelerator_get_default_mod_mask();
            let ctrl = mods.contains(Mod::CONTROL_MASK);
            if mods.is_empty()
                && matches!(key, Key::j | Key::k | Key::Page_Up | Key::Page_Down)
                && model.imp().fresh.get()
            {
                let data = model.results();
                if !data.tracks.is_empty() {
                    let primary = model
                        .imp()
                        .primary
                        .get()
                        .or_else(|| model.focused_row(&view));
                    let index = primary
                        .and_then(|id| data.positions.get(&id))
                        .map_or(0, |position| {
                            data.tracks.partition_point(|value| value < position)
                        });
                    let page = model.visible_tracks(&view);
                    let index = match key {
                        Key::j => index.saturating_add(1),
                        Key::k => index.saturating_sub(1),
                        Key::Page_Up => index.saturating_sub(page),
                        _ => index.saturating_add(page),
                    }
                    .min(data.tracks.len() - 1);
                    let position = data.tracks[index];
                    if let Some(entry) = data.entry(position) {
                        model.select_item(position, true);
                        model.primary(entry.id, true);
                        if !model
                            .bound_widget(entry.id)
                            .is_some_and(|row| row.grab_focus())
                        {
                            let _ = view.activate_action(
                                "list.scroll-to-item",
                                Some(&position.to_variant()),
                            );
                        }
                    }
                }
                return glib::Propagation::Stop;
            }
            if mods == Mod::CONTROL_MASK && key.to_lower() == Key::a {
                model.select_all_tracks();
                return glib::Propagation::Stop;
            }
            if mods.contains(Mod::SHIFT_MASK)
                && (mods - (Mod::SHIFT_MASK | Mod::CONTROL_MASK)).is_empty()
                && matches!(
                    key,
                    Key::Up
                        | Key::Down
                        | Key::Home
                        | Key::End
                        | Key::Page_Up
                        | Key::Page_Down
                        | Key::space
                )
            {
                if model.imp().fresh.get() {
                    model.move_range(&view, key, ctrl);
                }
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        let weak_model = model.downgrade();
        let weak_view = view.downgrade();
        keyboard.connect_key_released(move |_, key, _, mods| {
            if !mods.contains(gtk::gdk::ModifierType::SHIFT_MASK)
                && matches!(
                    key,
                    gtk::gdk::Key::Up
                        | gtk::gdk::Key::Down
                        | gtk::gdk::Key::Home
                        | gtk::gdk::Key::End
                        | gtk::gdk::Key::Page_Up
                        | gtk::gdk::Key::Page_Down
                        | gtk::gdk::Key::space
                )
            {
                if let (Some(model), Some(view)) = (weak_model.upgrade(), weak_view.upgrade()) {
                    if let Some(id) = model.focused_row(&view) {
                        model.primary(id, !mods.contains(gtk::gdk::ModifierType::CONTROL_MASK));
                    }
                }
            }
        });
        view.add_controller(keyboard);
        let weak = Rc::downgrade(&live);
        let subscription = source.connect_items_changed(move |_, _, _, _| {
            if let Some(live) = weak.upgrade() {
                live.cancel_find_selection();
                live.refresh();
            }
        });
        let playback = source.connect_playback_changed(move |source| {
            bound.borrow_mut().refresh(source);
        });
        live.connected.replace(vec![subscription, playback]);
        let request = live.clone();
        search.connect_changed(move |_| {
            if let Some(find) = request.find_selection.borrow_mut().as_mut() {
                // search-changed is debounced. A close in that interval must
                // not transfer the previous query's results.
                find.edited = true;
                find.request = None;
            }
        });
        let request = live.clone();
        search.connect_search_changed(move |search| {
            let text = search.text();
            request.query.replace(text.to_string());
            request.refresh();
            if request.active.get() && !text.trim().is_empty() {
                if let Some(find) = request.find_selection.borrow_mut().as_mut() {
                    if find.edited {
                        find.request = Some(request.generation.load(Ordering::Relaxed));
                    }
                }
            }
        });
        let request = live.clone();
        search_bar.connect_search_mode_enabled_notify(move |bar| {
            let active = bar.is_search_mode();
            request.active.set(active);
            if !active {
                request.cancel_find_selection();
            }
            // An empty search has the same projection on either side of the
            // toggle. Keep any pending source or viewport update intact.
            let has_query = !request.query.borrow().trim().is_empty();
            if has_query {
                request.refresh();
            }
        });
        let weak = Rc::downgrade(&live);
        let bar = search_bar.downgrade();
        let entry = search.downgrade();
        close_search.connect_clicked(move |_| {
            if let (Some(live), Some(bar), Some(entry)) =
                (weak.upgrade(), bar.upgrade(), entry.upgrade())
            {
                if bar.is_search_mode() {
                    live.finish_find_selection(&entry.text());
                    bar.set_search_mode(false);
                }
            }
        });
        let weak = Rc::downgrade(&live);
        let bar = search_bar.downgrade();
        let entry = search.downgrade();
        let dismissal = gtk::EventControllerKey::new();
        dismissal.set_propagation_phase(gtk::PropagationPhase::Capture);
        dismissal.connect_key_pressed(move |_, key, _, modifiers| {
            use gtk::gdk::{Key, ModifierType as Mod};
            let mods = modifiers & gtk::accelerator_get_default_mod_mask();
            let enqueue = mods == Mod::SHIFT_MASK
                && matches!(key, Key::Return | Key::KP_Enter | Key::ISO_Enter);
            if key != Key::Escape && !enqueue {
                return glib::Propagation::Proceed;
            }
            let (Some(live), Some(bar), Some(entry)) =
                (weak.upgrade(), bar.upgrade(), entry.upgrade())
            else {
                return glib::Propagation::Proceed;
            };
            if !bar.is_search_mode() {
                return glib::Propagation::Proceed;
            }
            if enqueue {
                let focused = entry
                    .root()
                    .and_downcast::<gtk::Window>()
                    .and_then(|window| gtk::prelude::GtkWindowExt::focus(&window))
                    .is_some_and(|focus| {
                        focus == *entry.upcast_ref::<gtk::Widget>() || focus.is_ancestor(&entry)
                    });
                if !focused {
                    return glib::Propagation::Proceed;
                }
                live.enqueue_search_hit(&entry.text());
                return glib::Propagation::Stop;
            }
            let armed = live.find_selection.borrow().is_some();
            if armed {
                // Legacy Find still commits its explicitly reviewed marks.
                live.finish_find_selection(&entry.text());
                bar.set_search_mode(false);
            } else if entry.text().is_empty() {
                bar.set_search_mode(false);
            }
            entry.set_text("");
            live.query.replace(String::new());
            live.refresh();
            glib::Propagation::Stop
        });
        widget.add_controller(dismissal);

        let weak = Rc::downgrade(&live);
        let focus = gtk::EventControllerFocus::new();
        focus.connect_leave(move |_| {
            if let Some(live) = weak.upgrade() {
                live.cancel_find_selection();
            }
        });
        widget.add_controller(focus);

        let weak = Rc::downgrade(&live);
        let manual = gtk::EventControllerLegacy::new();
        manual.set_propagation_phase(gtk::PropagationPhase::Capture);
        manual.connect_event(move |_, event| {
            if matches!(
                event.event_type(),
                gtk::gdk::EventType::ButtonPress | gtk::gdk::EventType::TouchBegin
            ) {
                if let Some(live) = weak.upgrade() {
                    live.cancel_find_selection();
                }
            }
            glib::Propagation::Proceed
        });
        view.add_controller(manual);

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
        search.connect_activate(move |search| {
            if let Some((_, entry)) = weak
                .upgrade()
                .and_then(|live| live.first_search_hit(&search.text()))
            {
                from_search.borrow_mut()(entry);
            }
        });
        let weak = Rc::downgrade(&live);
        view.connect_activate(move |_, position| {
            if let Some(live) = weak.upgrade() {
                if live.ready.get() == Some(live.generation.load(Ordering::Relaxed)) {
                    if let Some(entry) = model.entry(position) {
                        model.primary(entry.id, true);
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
            header,
            scroll,
            live,
        })
    }

    pub(crate) fn header(&self) -> &gtk::Box {
        &self.header.widget
    }

    pub(crate) fn headings(&self) -> &[gtk::Label] {
        &self.header.labels
    }

    pub(crate) fn column_snapshot(&self) -> Rc<RefCell<Vec<Column>>> {
        self.header.columns.clone()
    }

    pub(crate) fn install_column_resize(
        &self,
        save: impl Fn(&[Column], usize, u8) -> Result<(), &'static str> + 'static,
    ) {
        self.header.install(save);
    }

    pub(crate) fn find_mode(&self) -> impl Fn(bool) -> bool + 'static {
        let weak = Rc::downgrade(&self.live);
        move |legacy| {
            weak.upgrade()
                .is_some_and(|live| live.configure_find(legacy))
        }
    }

    pub(crate) fn remember_marks(&self, player: Arc<dyn Control>) {
        self.live.model.imp().player.replace(Some(player));
    }

    pub(crate) fn enable_trash(&self, actions: Rc<crate::trash::Actions>) {
        self.live.model.imp().trash.replace(Some(actions));
    }

    pub(crate) fn enable_metadata_reload(&self, service: Arc<dyn FileControl>) {
        let service = service.can_reload_metadata().then_some(service);
        self.live.model.imp().metadata_reload.replace(service);
    }

    pub(crate) fn remember_viewport(&self, player: Arc<dyn Control>) -> impl Fn() + 'static {
        Viewport::install(player, &self.scroll, &self.live);
        let live = Rc::downgrade(&self.live);
        move || {
            if let Some(live) = live.upgrade() {
                live.flush_viewport();
            }
        }
    }

    pub(crate) fn restore_startup_selection(
        view: &gtk::ListView,
        startup: Rc<StartupSelection>,
        marks: Arc<[EntryId]>,
    ) {
        let Some(projection) = view.model().and_downcast::<Projection>() else {
            return;
        };
        projection.imp().startup.replace(Some(StartupMark {
            selection: startup,
            marks,
        }));
        projection.apply_startup_mark(view);
    }

    pub(crate) fn reveal_current(
        view: &gtk::ListView,
        tab: &ddb_core::TabSnapshot,
        entry: EntryId,
        still_current: impl Fn() -> bool + 'static,
    ) -> CurrentRowReveal {
        let Some(projection) = Self::visible_selection(view, &tab.entries) else {
            return CurrentRowReveal::WaitingForProjection;
        };
        let data = projection.results();
        if data.source.tab != Some(tab.id) || data.source.revision != Some(tab.revision) {
            return CurrentRowReveal::WaitingForProjection;
        }
        if !still_current() {
            return CurrentRowReveal::Missing;
        }
        let Some(&position) = data.positions.get(&entry) else {
            if !data.filtered {
                return CurrentRowReveal::Missing;
            }
            // Core marked this exact occurrence, not any currently shown row.
            // Keep the filter intact and never persist this visual deselection.
            let imp = projection.imp();
            let muted = imp.writing_marks_muted.replace(true);
            projection.unselect_all();
            imp.primary.set(None);
            imp.anchor.set(None);
            imp.writing_marks_muted.set(muted);
            return CurrentRowReveal::HiddenBySearch;
        };
        projection.primary(entry, true);
        let imp = projection.imp();
        let muted = imp.writing_marks_muted.replace(true);
        projection.select_item(position, true);
        imp.writing_marks_muted.set(muted);
        // The explicit reveal takes precedence over a pending saved viewport.
        imp.startup_scrolled.set(true);
        let _ = view.activate_action("list.scroll-to-item", Some(&position.to_variant()));
        let weak = projection.downgrade();
        let frames = Cell::new(0_u8);
        view.add_tick_callback(move |view, _| {
            let Some(projection) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if !view.is_mapped()
                || !still_current()
                || !projection.imp().fresh.get()
                || projection.imp().primary.get() != Some(entry)
                || !Rc::ptr_eq(&projection.results(), &data)
            {
                return glib::ControlFlow::Break;
            }
            // Let the virtual scroll allocate the exact row before focusing it.
            if frames.get() > 0 {
                if let Some(row) = projection.bound_widget(entry) {
                    if row.is_mapped() && row.grab_focus() {
                        return glib::ControlFlow::Break;
                    }
                }
            }
            frames.set(frames.get() + 1);
            if frames.get() < 20 {
                glib::ControlFlow::Continue
            } else {
                glib::ControlFlow::Break
            }
        });
        CurrentRowReveal::Revealed
    }

    pub(crate) fn is_interacting(view: &gtk::ListView) -> bool {
        view.model()
            .and_downcast::<Projection>()
            .and_then(|projection| projection.observed_viewport())
            .is_some_and(|viewport| viewport.dragging.get())
    }

    /// Mirror an already committed, exact playback-follow receipt without
    /// activating a track or moving GTK focus. Cursor and scroll are independent.
    pub(crate) fn follow_playback(
        view: &gtk::ListView,
        tab: &ddb_core::TabSnapshot,
        entry: EntryId,
        settings: PlaybackFollowSettings,
    ) -> CurrentRowReveal {
        let Some(projection) = Self::visible_selection(view, &tab.entries) else {
            return CurrentRowReveal::WaitingForProjection;
        };
        let data = projection.results();
        if data.source.tab != Some(tab.id) || data.source.revision != Some(tab.revision) {
            return CurrentRowReveal::WaitingForProjection;
        }
        let viewport = projection.observed_viewport();
        if !view.is_mapped() || viewport.as_ref().is_some_and(|state| state.dragging.get()) {
            return CurrentRowReveal::Missing;
        }
        let position = data.positions.get(&entry).copied();
        if position.is_none() && !data.filtered {
            return CurrentRowReveal::Missing;
        }
        if settings.cursor {
            let imp = projection.imp();
            let muted = imp.writing_marks_muted.replace(true);
            if let Some(position) = position {
                projection.primary(entry, true);
                projection.select_item(position, true);
            } else {
                // The Core-owned mark remains exact when not visible under search.
                imp.primary.set(None);
                imp.anchor.set(None);
                projection.unselect_all();
            }
            imp.writing_marks_muted.set(muted);
        }
        let Some(position) = position else {
            return CurrentRowReveal::HiddenBySearch;
        };
        if settings.scroll {
            // An explicit user scroll wins via the input guard. Do not write
            // this virtual scroll back as an older user viewport gesture.
            if let Some(viewport) = viewport {
                viewport.intent.take();
                viewport.pending.take();
            }
            projection.imp().startup_scrolled.set(true);
            let _ = view.activate_action("list.scroll-to-item", Some(&position.to_variant()));
        }
        CurrentRowReveal::Revealed
    }

    pub(crate) fn projects_snapshot(view: &gtk::ListView, source: &PlaylistSnapshot) -> bool {
        let Some(projection) = Self::visible_selection(view, &source.entries) else {
            return false;
        };
        let data = projection.results();
        source.tab == data.source.tab && source.revision == data.source.revision
    }

    fn visible_selection(
        view: &gtk::ListView,
        active_entries: &Arc<[Entry]>,
    ) -> Option<Projection> {
        let projection = view.model().and_downcast::<Projection>()?;
        if !projection.imp().fresh.get()
            || !Arc::ptr_eq(
                active_entries,
                &projection.imp().results.borrow().source.entries,
            )
        {
            return None;
        }
        Some(projection)
    }

    /// Apply a mark-only action to the same projected rows the menu was
    /// opened for. No command changes the active tab or starts playback.
    pub(crate) fn adjust_selection(
        view: &gtk::ListView,
        active_entries: &Arc<[Entry]>,
        edit: SelectionEdit,
    ) -> Result<(), String> {
        let projection = Self::visible_selection(view, active_entries)
            .ok_or("Wait for the active playlist selection to finish updating.")?;
        let accepted = match edit {
            SelectionEdit::All => projection.select_all_tracks(),
            SelectionEdit::None => projection.unselect_all(),
            SelectionEdit::Invert => {
                let marks = projection.selectable_positions();
                marks.subtract(&projection.selection());
                projection.apply_marks(marks, true)
            }
        };
        if accepted {
            projection.explain("");
            Ok(())
        } else {
            Err(projection.selection_rejection())
        }
    }

    fn bounded_selected(
        selection: &Projection,
        data: &Results,
        limit: usize,
    ) -> Result<Vec<EntryId>, ()> {
        playlist_selection::ids(data, &selection.selection(), limit)
    }

    fn projected_conversion_marks(
        selection: &Projection,
        data: &Results,
    ) -> Result<crate::converter::MarkedRows, String> {
        let (Some(tab), Some(revision)) = (data.source.tab, data.source.revision) else {
            return Err("Wait for the current playlist revision to finish updating.".into());
        };
        let ids = Self::bounded_selected(selection, data, crate::converter::MAX_ROWS)
            .map_err(|()| {
                format!(
                    "The converter accepts at most {} marked tracks.",
                    crate::converter::MAX_ROWS
                )
            })?
            .into_iter()
            .map(|id| id.0)
            .collect();
        Ok((tab.0, revision, ids))
    }

    pub(crate) fn conversion_selection(
        view: &gtk::ListView,
        tab: &ddb_core::TabSnapshot,
    ) -> Result<Vec<Entry>, String> {
        let projection = Self::visible_selection(view, &tab.entries)
            .ok_or("Wait for the active playlist selection to finish updating.")?;
        let marks = Self::projected_conversion_marks(&projection, &projection.results())?;
        crate::converter::resolve_marks(tab, marks)
    }

    pub(crate) fn release_target(
        view: &gtk::ListView,
        tab: &ddb_core::TabSnapshot,
    ) -> Result<crate::files::TrackGainBatchTarget, String> {
        let projection = Self::visible_selection(view, &tab.entries)
            .ok_or("Wait for the active playlist selection to finish updating.")?;
        let data = projection.results();
        if data.source.tab != Some(tab.id) || data.source.revision != Some(tab.revision) {
            return Err("Wait for the current playlist revision to finish updating.".into());
        }
        Self::projected_release_target(&projection, &data)
    }

    fn projected_release_target(
        selection: &Projection,
        data: &Results,
    ) -> Result<crate::files::TrackGainBatchTarget, String> {
        let (tab, revision) = data
            .source
            .tab
            .zip(data.source.revision)
            .ok_or("Wait for the active playlist selection to finish updating.")?;
        let entries = Self::bounded_selected(selection, data, MAX_PROPERTIES_SELECTION)
            .map_err(|()| TOOL_SELECTION_NOTICE.to_owned())?;
        if entries.is_empty() {
            return Err("Select at least one track.".into());
        }
        let tracks = entries
            .into_iter()
            .map(|entry| {
                let row = data
                    .positions
                    .get(&entry)
                    .and_then(|&position| data.entry(position))
                    .ok_or("A selected track is no longer in this playlist.")?;
                Ok(crate::files::TrackActionTarget {
                    entry,
                    key: row.track.key.clone(),
                })
            })
            .collect::<Result<_, String>>()?;
        Ok(crate::files::TrackGainBatchTarget {
            tab,
            revision,
            tracks,
        })
    }

    pub(crate) fn gain_batch_target(
        view: &gtk::ListView,
        tab: &ddb_core::TabSnapshot,
    ) -> Result<crate::files::TrackGainBatchTarget, String> {
        let projection = Self::visible_selection(view, &tab.entries)
            .ok_or("Wait for the active playlist selection to finish updating.")?;
        let data = projection.results();
        if data.source.tab != Some(tab.id) || data.source.revision != Some(tab.revision) {
            return Err("Wait for the current playlist revision to finish updating.".into());
        }
        Self::projected_gain_batch(&projection, &data)
    }

    pub(crate) fn legacy_gain_remove_target(
        view: &gtk::ListView,
        tab: &ddb_core::TabSnapshot,
    ) -> Result<LegacyReplayGainScope, String> {
        let projection = Self::visible_selection(view, &tab.entries)
            .ok_or("Wait for the active playlist selection to finish updating.")?;
        let data = projection.results();
        if data.source.tab != Some(tab.id) || data.source.revision != Some(tab.revision) {
            return Err("Wait for the current playlist revision to finish updating.".into());
        }
        Self::projected_legacy_gain_remove(&projection, &data)
    }

    fn projected_legacy_gain_remove(
        selection: &Projection,
        data: &Results,
    ) -> Result<LegacyReplayGainScope, String> {
        use crate::files::{TrackGainBatchTarget, MAX_LEGACY_REPLAYGAIN_ROWS};
        let (tab, revision) = data
            .source
            .tab
            .zip(data.source.revision)
            .ok_or("Wait for the active playlist selection to finish updating.")?;
        let ids = Self::bounded_selected(selection, data, MAX_LEGACY_REPLAYGAIN_ROWS)
            .map_err(|()| format!("Mark at most {MAX_LEGACY_REPLAYGAIN_ROWS} visible rows for ReplayGain removal."))?;
        if ids.is_empty() {
            return Err("Mark at least one visible playlist row for ReplayGain removal.".into());
        }
        let tracks = ids
            .into_iter()
            .map(|id| {
                let row = data
                    .positions
                    .get(&id)
                    .and_then(|&pos| data.entry(pos))
                    .ok_or("A marked row is no longer in this playlist projection.")?;
                Ok(TrackActionTarget {
                    entry: id,
                    key: row.track.key.clone(),
                })
            })
            .collect::<Result<_, String>>()?;
        Ok(LegacyReplayGainScope::RemoveMarked(TrackGainBatchTarget {
            tab,
            revision,
            tracks,
        }))
    }

    fn projected_gain_batch(
        selection: &Projection,
        data: &Results,
    ) -> Result<crate::files::TrackGainBatchTarget, String> {
        let ids = Self::bounded_selected(selection, data, MAX_PROPERTIES_SELECTION)
            .map_err(|()| TOOL_SELECTION_NOTICE.to_owned())?;
        Self::gain_batch_for_ids(data, ids)
    }

    fn gain_batch_for_ids(
        data: &Results,
        ids: Vec<EntryId>,
    ) -> Result<crate::files::TrackGainBatchTarget, String> {
        if ids.is_empty() {
            return Err("Mark at least one whole FLAC track first.".into());
        }
        let (Some(tab), Some(revision)) = (data.source.tab, data.source.revision) else {
            return Err("Wait for the active playlist selection to finish updating.".into());
        };
        let mut sources = HashSet::with_capacity(ids.len());
        let mut tracks = Vec::with_capacity(ids.len());
        for id in ids {
            let entry = data
                .positions
                .get(&id)
                .and_then(|&pos| data.entry(pos))
                .ok_or("A marked track is no longer in this playlist projection.")?;
            let track = &entry.track;
            if track.cue.is_some()
                || track.key.stream.is_some()
                || track.key.range != Default::default()
            {
                return Err(
                    "Select only whole FLAC files. CUE tracks and other ranges cannot be included."
                        .into(),
                );
            }
            if !sources.insert(track.key.uri.as_str()) {
                return Err(
                    "The marked rows include the same file more than once. No files were scanned."
                        .into(),
                );
            }
            tracks.push(crate::files::TrackActionTarget {
                entry: id,
                key: track.key.clone(),
            });
        }
        Ok(crate::files::TrackGainBatchTarget {
            tab,
            revision,
            tracks,
        })
    }

    /// The primary is an independently focused occurrence, not the first mark
    /// in a bitset. Clicking a new row or using the keyboard can move it.
    pub(crate) fn selected_entry(
        view: &gtk::ListView,
        active_entries: &Arc<[Entry]>,
    ) -> Option<Entry> {
        let projection = Self::visible_selection(view, active_entries)?;
        let data = projection.results();
        let primary = projection
            .imp()
            .primary
            .get()
            .and_then(|id| data.positions.get(&id))
            .and_then(|&position| data.entry(position));
        if let Some(entry) = primary {
            return Some(entry.clone());
        }
        let marks = projection.selection();
        let (iter, first) = gtk::BitsetIter::init_first(&marks)?;
        std::iter::once(first)
            .chain(iter)
            .take(2)
            .find_map(|position| data.entry(position).cloned())
    }

    /// Single-track clipboard scope: no implicit choice among marked rows.
    pub(crate) fn checked_selection(
        view: &gtk::ListView,
        active_entries: &Arc<[Entry]>,
    ) -> Option<Option<Entry>> {
        let projection = Self::visible_selection(view, active_entries)?;
        let data = projection.results();
        let entry = Self::bounded_selected(&projection, &data, 1)
            .ok()
            .and_then(|ids| ids.first().and_then(|id| data.positions.get(id)).copied())
            .and_then(|position| data.entry(position).cloned());
        Some(entry)
    }

    fn projected_comparison_targets(
        selection: &Projection,
        data: &Results,
    ) -> Result<Vec<crate::files::TrackActionTarget>, String> {
        let ids = Self::bounded_selected(selection, data, 2).map_err(|()| {
            "Mark just two tracks for comparison, or one to compare its EQ.".to_owned()
        })?;
        if ids.is_empty() {
            return Err("Mark two tracks for comparison, or one to compare its EQ.".to_owned());
        }
        ids.into_iter()
            .map(|id| {
                let entry = data
                    .positions
                    .get(&id)
                    .and_then(|position| data.entry(*position))
                    .ok_or_else(|| {
                        "Wait for the active playlist selection to finish updating.".to_owned()
                    })?;
                Ok(crate::files::TrackActionTarget {
                    entry: id,
                    key: entry.track.key.clone(),
                })
            })
            .collect()
    }

    pub(crate) fn comparison_targets(
        view: &gtk::ListView,
        active_entries: &Arc<[Entry]>,
    ) -> Result<Vec<crate::files::TrackActionTarget>, String> {
        let projection = Self::visible_selection(view, active_entries)
            .ok_or("Wait for the active playlist selection to finish updating.")?;
        Self::projected_comparison_targets(&projection, &projection.results())
    }

    pub(crate) fn trash_target(
        view: &gtk::ListView,
        tab: &ddb_core::TabSnapshot,
    ) -> Result<crate::files::TrackGainBatchTarget, String> {
        let projection = Self::visible_selection(view, &tab.entries)
            .ok_or("Wait for the active playlist selection to finish updating.")?;
        let data = projection.results();
        if data.source.tab != Some(tab.id) || data.source.revision != Some(tab.revision) {
            return Err("Wait for the active playlist revision to finish updating.".into());
        }
        Self::projected_trash_target(&projection, &data)
    }

    fn projected_trash_target(
        model: &Projection,
        data: &Results,
    ) -> Result<crate::files::TrackGainBatchTarget, String> {
        use crate::files::{TrackGainBatchTarget, MAX_TRASH_FILES};
        let (tab, revision) = data
            .source
            .tab
            .zip(data.source.revision)
            .ok_or("Wait for the active playlist selection to finish updating.")?;
        let ids = Self::bounded_selected(model, data, MAX_TRASH_FILES).map_err(|()| {
            format!("Mark at most {MAX_TRASH_FILES} visible rows to move their files to Trash.")
        })?;
        if ids.is_empty() {
            return Err(
                "Mark the playlist rows whose source files you want to move to Trash.".into(),
            );
        }
        let tracks = ids
            .into_iter()
            .map(|id| {
                let row = data
                    .positions
                    .get(&id)
                    .and_then(|&position| data.entry(position))
                    .ok_or("A marked row is no longer visible in this playlist.")?;
                if row.track.cue.is_some() || row.track.key.range != Default::default() {
                    return Err("This track belongs to a shared CUE image. Moving the source file would also remove the other tracks in that image; use Remove Marked Tracks to remove only playlist rows.");
                }
                Ok(TrackActionTarget {
                    entry: id,
                    key: row.track.key.clone(),
                })
            })
            .collect::<Result<_, &str>>()?;
        Ok(TrackGainBatchTarget {
            tab,
            revision,
            tracks,
        })
    }

    pub(crate) fn marked_for_edit(
        view: &gtk::ListView,
        active_entries: &Arc<[Entry]>,
    ) -> Result<Vec<EntryId>, String> {
        let projection = Self::visible_selection(view, active_entries)
            .ok_or("Wait for the active playlist selection to finish updating.")?;
        let marked = Self::bounded_selected(
            &projection,
            &projection.results(),
            MAX_PLAYLIST_SELECTION_MARKS,
        )
        .map_err(|()| MARKS_LIMIT_NOTICE.to_owned())?;
        if marked.is_empty() {
            return Err("Mark one or more visible playlist tracks first.".to_owned());
        }
        Ok(marked)
    }

    pub(crate) fn property_selection(
        view: &gtk::ListView,
        active_entries: &Arc<[Entry]>,
    ) -> Result<Vec<EntryId>, String> {
        let projection = Self::visible_selection(view, active_entries)
            .ok_or("Wait for the active playlist selection to finish updating.")?;
        let data = projection.results();
        let selected = Self::bounded_selected(&projection, &data, MAX_PROPERTIES_SELECTION)
            .map_err(|()| {
                format!("Select at most {MAX_PROPERTIES_SELECTION} tracks for Track Properties.")
            })?;
        if selected.is_empty() {
            return Err("Select one or more playlist tracks.".to_owned());
        }
        Ok(selected)
    }

    pub fn materialized_rows(&self) -> u64 {
        self.view
            .model()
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
    fn projected_gobjects_keep_identity_per_live_position_and_generation() {
        if std::env::var("DDB_TEST_PROJECTION_IDENTITY_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().expect("run in private Xvfb");
        let original = row(1, "Studio", "2010", None);
        let duplicate = Entry {
            id: EntryId(2),
            track: original.track.clone(),
        };
        let source = PlaylistSnapshot {
            tab: None,
            revision: None,
            entries: [original, duplicate]
                .into_iter()
                .chain((3..=640).map(|id| row(id, "Studio", "2010", None)))
                .collect(),
            name: "Synthetic".into(),
        };
        let projection: Projection = glib::Object::new();
        projection.replace(project(source.clone(), None, None, || false).unwrap(), None);
        assert_eq!(projection.n_items(), 640);
        assert_eq!(projection.imp().materialized.get(), 0);
        let first = projection.item(0).unwrap();
        let second = projection.item(1).unwrap();
        assert_eq!(projection.item(0).as_ref(), Some(&first));
        assert_eq!(projection.item(1).as_ref(), Some(&second));
        assert_ne!(
            first, second,
            "duplicate URI occurrences share no GTK identity"
        );
        assert_eq!(projection.imp().materialized.get(), 2);
        for position in 2..projection.n_items() {
            assert!(projection.item(position).is_some());
        }
        assert!(projection.item(640).is_none());
        assert_eq!(projection.item(0).as_ref(), Some(&first));
        assert_eq!(projection.item(1).as_ref(), Some(&second));
        assert!(projection.imp().live_objects.borrow().len() <= 130);

        let mut replacement = source;
        let mut reordered = replacement.entries.to_vec();
        reordered.swap(0, 1);
        replacement.entries = reordered.into();
        projection.replace(project(replacement, None, None, || false).unwrap(), None);
        let new_first = projection.item(0).unwrap();
        let new_row = new_first
            .downcast_ref::<glib::BoxedAnyObject>()
            .unwrap()
            .borrow::<CellRow>();
        let old_row = first
            .downcast_ref::<glib::BoxedAnyObject>()
            .unwrap()
            .borrow::<CellRow>();
        assert_ne!(new_first, first);
        assert_eq!(projection.item(0).as_ref(), Some(&new_first));
        assert_eq!(new_row.source.entries[0].id, EntryId(2));
        assert_eq!(old_row.source.entries[0].id, EntryId(1));
    }

    #[test]
    fn metadata_reload_keeps_distinct_visible_occurrences_and_refuses_ranges() {
        let whole = row(41, "Shown", "2010", None);
        let duplicate = Entry {
            id: EntryId(19),
            track: whole.track.clone(),
        };
        let mut range = row(17, "Shown", "2010", None);
        Arc::make_mut(&mut range.track).key.range.start = 1;
        let hidden = row(23, "Hidden", "2010", None);
        let source = PlaylistSnapshot {
            tab: Some(PlaylistId(1)),
            revision: Some(2),
            entries: Arc::from([whole, hidden, range, duplicate]),
            name: "Metadata fixture".into(),
        };
        let query = Query::compile("album:Shown", Mode::Text).unwrap();
        let shown = project(source, Some(query), None, || false).unwrap();
        let targets = metadata_reload_tracks(&shown, vec![EntryId(41), EntryId(19)]).unwrap();
        assert_eq!(targets[0].entry, EntryId(41));
        assert_eq!(targets[1].entry, EntryId(19));
        assert_eq!(targets[0].key, targets[1].key);
        assert!(metadata_reload_tracks(&shown, vec![EntryId(41), EntryId(17)]).is_err());
        assert!(metadata_reload_tracks(&shown, vec![EntryId(41), EntryId(23)]).is_err());
    }

    #[test]
    fn queue_removal_intersects_marked_visible_ids_in_view_order_not_uri_or_queue_order() {
        let first = row(41, "Shown", "2010", None);
        let last = Entry {
            id: EntryId(19),
            track: first.track.clone(),
        };
        let hidden = Entry {
            id: EntryId(63),
            track: {
                let mut track = (*first.track).clone();
                track.tags.insert("album".into(), vec!["Hidden".into()]);
                Arc::new(track)
            },
        };
        let unmarked = row(27, "Shown", "2010", None);
        let source = PlaylistSnapshot {
            tab: Some(PlaylistId(1)),
            revision: Some(2),
            entries: Arc::from([first, hidden, unmarked, last]),
            name: "Queue fixture".into(),
        };
        let query = Query::compile("album:Shown", Mode::Text).unwrap();
        let grouping =
            GroupFormats::new(PlaylistSettings::default().grouping.as_ref().unwrap()).unwrap();
        let shown = project(source, Some(query), Some(grouping), || false).unwrap();
        assert!(matches!(shown.row(0), Some(Row::Group(_))));
        assert_eq!(shown.entry(1).unwrap().id, EntryId(41));
        assert_eq!(shown.entry(3).unwrap().id, EntryId(19));
        assert_eq!(
            shown.entry(1).unwrap().track.key,
            shown.entry(3).unwrap().track.key
        );
        let queue = [
            EntryId(19),
            EntryId(27),
            EntryId(63),
            EntryId(41),
            EntryId(19),
            EntryId(999),
        ];
        assert_eq!(
            visible_queue_removals(&shown, &queue, |position| matches!(position, 1 | 3)),
            [EntryId(41), EntryId(19)],
        );
        assert_eq!(
            visible_queue_removals(&shown, &queue, |position| position == 3),
            [EntryId(19)],
        );
        assert!(visible_queue_removals(&shown, &queue, |position| position == 0).is_empty());
    }

    #[test]
    fn batch_gain_scope_does_not_drop_or_substitute_marked_occurrences() {
        use ddb_plugin_api::PlaylistId;

        let first = row(1, "Studio", "2010", None);
        let second = row(2, "Live", "2013", None);
        let duplicate = Entry {
            id: EntryId(3),
            track: first.track.clone(),
        };
        let mut range = row(4, "Concert", "2017", None);
        Arc::make_mut(&mut range.track).key.range.end = Some(1000);
        let source = PlaylistSnapshot {
            tab: Some(PlaylistId(18)),
            revision: Some(21),
            entries: Arc::from([first, second, duplicate, range]),
            name: Arc::from("Example"),
        };
        let data = project(source, None, None, || false).unwrap();
        let requested = [EntryId(2), EntryId(1)];
        let selection = PlaylistPane::gain_batch_for_ids(&data, requested.to_vec()).unwrap();
        assert_eq!(selection.tab, PlaylistId(18));
        assert_eq!(selection.revision, 21);
        assert!(selection.tracks.iter().map(|row| row.entry).eq(requested));
        assert!(PlaylistPane::gain_batch_for_ids(&data, vec![EntryId(1), EntryId(3)]).is_err());
        assert!(PlaylistPane::gain_batch_for_ids(&data, vec![EntryId(1), EntryId(4)]).is_err());
        assert!(PlaylistPane::gain_batch_for_ids(&data, vec![EntryId(1), EntryId(98)]).is_err());
    }

    #[test]
    fn groups_by_key_and_uses_majority_label_without_merging_separated_runs() {
        let source = PlaylistSnapshot {
            tab: None,
            revision: None,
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

    fn await_gtk(mut ready: impl FnMut() -> bool) {
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
        while !ready() {
            for _ in 0..20 {
                if !context.pending() {
                    break;
                }
                context.iteration(false);
            }
            assert!(
                std::time::Instant::now() < deadline,
                "selection projection did not settle"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn column_edit_validates_title_and_format_without_altering_special_columns() {
        let settings = PlaylistSettings::classic();
        let title = &settings.columns[3];
        let edit = |heading: &str, format: &str| title.edited(heading, format, Alignment::Center);
        assert!(edit(" ", "%album%").is_err());
        assert!(edit("line\nbreak", "%album%").is_err());
        assert!(edit(&"é".repeat(81), "%album%").is_err());
        assert!(edit("Title", &"é".repeat(COLUMN_FORMAT_LIMIT / 2 + 1)).is_err());
        assert!(edit("Title", "%album").is_err());
        assert!(edit("♪", "%list_index%").is_err());
        assert!(settings.columns[0]
            .edited("Title", "%title%", Alignment::Left)
            .is_err());
        assert_eq!(edit("Spacer", "").unwrap().format, "");
        assert_eq!(title.sort_expression(), Some("%title%"));
        let override_key = title.clone().with_sort_format("%album%").unwrap();
        assert_eq!(override_key.sort_expression(), Some("%album%"));
        assert_eq!(override_key.format, "%title%");
        assert!(override_key.clone().with_sort_format("%album").is_err());
        assert_eq!(
            override_key
                .with_sort_format(" ")
                .unwrap()
                .sort_expression(),
            Some("%title%")
        );
        assert_eq!(settings.columns[0].sort_expression(), None);

        assert!(edit("Title", &"x".repeat(COLUMN_FORMAT_LIMIT)).is_ok());
    }

    #[test]
    fn header_sort_receipt_tracks_published_order_and_preserves_exact_marks() {
        use ddb_core::{Command, Control, Player};

        if std::env::var("DDB_TEST_HEADER_SORT_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let player = Arc::new(Player::new());
        let tab = player.snapshot().active.unwrap();
        player
            .apply(Command::Insert {
                tab,
                at: None,
                tracks: [
                    row(1, "Gamma", "2010", None),
                    row(2, "Alpha", "2010", None),
                    row(1, "Gamma", "2010", None),
                    row(3, "Beta", "2010", None),
                ]
                .into_iter()
                .map(|entry| (*entry.track).clone())
                .collect(),
            })
            .unwrap();
        let snapshot = || {
            player
                .snapshot()
                .tabs
                .iter()
                .find(|item| item.id == tab)
                .unwrap()
                .clone()
        };
        let first = snapshot();
        let ids: Vec<_> = first.entries.iter().map(|entry| entry.id).collect();
        let ids_after = |order: [usize; 4]| order.map(|index| ids[index]);
        let ordered = |order| {
            snapshot()
                .entries
                .iter()
                .map(|entry| entry.id)
                .eq(ids_after(order))
        };
        let source = PlaylistModel::default();
        let mut settings = PlaylistSettings::classic();
        settings.columns[3].format = "%filename%".into();
        settings.columns[3].sort_format = Some("%album%".into());
        let pane =
            PlaylistPane::new(&source, &settings, |_| panic!("sorting is not playback")).unwrap();
        let notice = gtk::Label::new(None);
        crate::header_sort::install(
            &pane,
            &settings.columns,
            &source,
            player.clone(),
            Some(&notice),
        );
        let window = gtk::Window::builder()
            .default_width(950)
            .default_height(450)
            .child(&pane.widget)
            .build();
        window.present();
        source.replace_tab(&first);
        await_gtk(|| PlaylistPane::projects_snapshot(&pane.view, &source.snapshot()));

        let view = &pane.view;
        let selection = view.model().and_downcast::<Projection>().unwrap();
        let projection = selection.clone();
        selection.select_item(2, true);
        projection.primary(ids[2], true);
        let heading = &pane.headings()[3];
        let controllers = heading.observe_controllers();
        let gesture = (0..controllers.n_items())
            .find_map(|index| controllers.item(index).and_downcast::<gtk::GestureClick>())
            .unwrap();
        let click = || {
            gesture.emit_by_name::<()>("pressed", &[&1_i32, &10_f64, &8_f64]);
            gesture.emit_by_name::<()>("released", &[&1_i32, &10_f64, &8_f64]);
        };

        click();
        await_gtk(|| ordered([0, 2, 3, 1]));
        assert_eq!(
            heading.label(),
            "Title",
            "do not show the new order on its old projection"
        );
        let descending = snapshot();
        source.replace_tab(&descending);
        await_gtk(|| heading.label().ends_with('↓'));
        assert_eq!(
            PlaylistPane::property_selection(view, &descending.entries),
            Ok(vec![ids[2]])
        );
        assert_eq!(
            PlaylistPane::selected_entry(view, &descending.entries)
                .unwrap()
                .id,
            ids[2]
        );
        click();
        await_gtk(|| ordered([1, 3, 0, 2]));
        let ascending = snapshot();
        source.replace_tab(&ascending);
        await_gtk(|| heading.label().ends_with('↑'));

        player.apply(Command::Undo).unwrap();
        source.replace_tab(&snapshot());
        await_gtk(|| heading.label() == "Title");
        let revision = snapshot().revision;
        pane.search_bar.set_search_mode(true);
        pane.search.set_text("alpha");
        click();
        assert!(notice.label().contains("Clear the playlist search"));
        assert_eq!(snapshot().revision, revision);
        assert!(projection.imp().materialized.get() < 128);
        window.close();
    }

    #[test]
    fn startup_selection_finds_the_exact_duplicate_without_activating_or_materializing_the_list() {
        use ddb_core::TabSnapshot;
        use ddb_plugin_api::PlaylistId;

        if std::env::var("DDB_TEST_STARTUP_SELECTION_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let source = PlaylistModel::default();
        let activations = Rc::new(Cell::new(0));
        let pane = PlaylistPane::new(&source, &PlaylistSettings::default(), {
            let activations = activations.clone();
            move |_| activations.set(activations.get() + 1)
        })
        .unwrap();
        let window = gtk::Window::builder()
            .default_width(950)
            .default_height(450)
            .child(&pane.widget)
            .build();
        window.present();
        let selection = pane.view.model().and_downcast::<Projection>().unwrap();
        let projection = selection.clone();
        let mut entries: Vec<_> = (1..=10_000)
            .map(|id| row(id, "Studio", "2010", None))
            .collect();
        entries[9_998].track = entries[1].track.clone();
        entries[3] = row(4, "Encore", "2021", None);
        let mut tab = TabSnapshot {
            id: PlaylistId(77),
            revision: 1,
            title: "Restored duplicate".into(),
            entries: entries.into(),
            selected: Arc::from([EntryId(2), EntryId(9_999)]),
        };
        let is_current = |tab: &TabSnapshot| {
            projection.imp().fresh.get()
                && projection.results().source.tab == Some(tab.id)
                && Arc::ptr_eq(&projection.results().source.entries, &tab.entries)
        };
        let startup = |tab: PlaylistId, id| {
            Rc::new(StartupSelection::new(SessionFocus {
                tab,
                entry: EntryId(id),
            }))
        };
        PlaylistPane::restore_startup_selection(
            &pane.view,
            startup(tab.id, 9_999),
            tab.selected.clone(),
        );
        assert!(selection.selection().is_empty());
        source.replace_tab(&tab);
        await_gtk(|| is_current(&tab));
        assert_eq!(
            PlaylistPane::selected_entry(&pane.view, &tab.entries)
                .unwrap()
                .id,
            EntryId(9_999)
        );
        await_gtk(|| projection.focused_row(&pane.view) == Some(EntryId(9_999)));
        assert_eq!(
            PlaylistPane::property_selection(&pane.view, &tab.entries),
            Ok(vec![EntryId(2), EntryId(9_999)])
        );
        assert!(
            pane.view.vadjustment().unwrap().value() > 1000.0,
            "the far occurrence should be visible"
        );
        assert!(projection.imp().materialized.get() < 1024);
        assert_eq!(activations.get(), 0);

        pane.search_bar.set_search_mode(true);
        pane.search.set_text("album:Encore");
        await_gtk(|| projection.imp().fresh.get() && projection.results().matched == 1);
        assert!(selection.selection().is_empty());
        pane.search_bar.set_search_mode(false);
        await_gtk(|| projection.imp().fresh.get() && projection.results().matched == 10_000);
        assert!(
            selection.selection().is_empty(),
            "the one-shot mark cannot reappear when a filter closes"
        );

        let cancelled = startup(tab.id, 9_999);
        cancelled.cancel();
        PlaylistPane::restore_startup_selection(&pane.view, cancelled, tab.selected.clone());
        assert!(selection.selection().is_empty());
        PlaylistPane::restore_startup_selection(
            &pane.view,
            startup(PlaylistId(78), 9999),
            tab.selected.clone(),
        );
        assert!(
            selection.selection().is_empty(),
            "the same row ID in a different tab cannot be focused"
        );
        PlaylistPane::restore_startup_selection(
            &pane.view,
            startup(tab.id, 10_001),
            tab.selected.clone(),
        );
        assert!(
            selection.selection().is_empty(),
            "a missing occurrence must not fall back to a neighbor"
        );

        let records = projection.results();
        let user_pick = records.positions[&EntryId(4)];
        selection.select_item(user_pick, true);
        PlaylistPane::restore_startup_selection(
            &pane.view,
            startup(tab.id, 9999),
            tab.selected.clone(),
        );
        assert!(selection.is_selected(user_pick) && selection.selection().size() == 1);
        assert_eq!(activations.get(), 0);
        tab.id = PlaylistId(79);
        source.replace_tab(&tab);
        await_gtk(|| is_current(&tab));
        assert!(selection.selection().is_empty());
        window.close();
    }

    const NAVIGATION_MATERIALIZATION_LIMIT: u64 = 1024;

    struct MaterializationProbe<'a> {
        projection: &'a Projection,
        scenario: &'static str,
        over_limit: Vec<String>,
    }

    impl<'a> MaterializationProbe<'a> {
        fn new(projection: &'a Projection, scenario: &'static str) -> Self {
            Self {
                projection,
                scenario,
                over_limit: Vec::new(),
            }
        }

        fn stage(&mut self, name: &str, action_and_settle: impl FnOnce()) {
            let imp = self.projection.imp();
            let baseline = imp.materialized.get();
            let generation = {
                let mut trace = imp.materialization_trace.borrow_mut();
                assert!(trace.visited.replace(HashSet::new()).is_none());
                trace.generation
            };
            action_and_settle();
            let mut trace = imp.materialization_trace.borrow_mut();
            let distinct = trace.visited.take().unwrap().len() as u64;
            let delta = imp.materialized.get() - baseline;
            let live = imp
                .live_objects
                .borrow()
                .values()
                .filter(|weak| weak.upgrade().is_some())
                .count() as u64;
            let diagnostic = format!(
                "{} {name}: new={delta} distinct={distinct} live={live} total={} rows={} generations={generation}..{}",
                self.scenario,
                imp.materialized.get(),
                self.projection.n_items(),
                trace.generation
            );
            eprintln!("{diagnostic}");
            if [delta, distinct, live]
                .into_iter()
                .any(|value| value >= NAVIGATION_MATERIALIZATION_LIMIT)
            {
                self.over_limit.push(diagnostic);
            }
        }

        fn assert_bounded(self) {
            // Preserve the original lifetime check while diagnosing its failure.
            // Distinct allocations within each operation and currently live
            // objects provide independent evidence of full-list realization.
            let total = self.projection.imp().materialized.get();
            assert!(
                self.over_limit.is_empty() && total < NAVIGATION_MATERIALIZATION_LIMIT,
                "{} viewport materialized {total} objects in total; over-limit stages: {:?}",
                self.scenario,
                self.over_limit
            );
        }
    }

    fn row_clipped_into_view(pane: &PlaylistPane, id: EntryId) -> bool {
        let Some(row) = pane.live.model.bound_widget(id) else {
            return false;
        };
        row.is_mapped()
            && row.is_child_visible()
            && row.compute_bounds(&pane.scroll).is_some_and(|rect| {
                rect.height() > 0.0
                    && rect.y() < pane.scroll.height() as f32
                    && rect.y() + rect.height() > 0.0
            })
    }

    fn open_empty_search_in_place(pane: &PlaylistPane, ready: impl FnMut() -> bool) {
        let imp = pane.live.model.imp();
        let counters = || {
            (
                pane.live.generation.load(Ordering::Relaxed),
                imp.materialization_trace.borrow().generation,
                imp.materialized.get(),
            )
        };
        assert!(pane.live.query.borrow().trim().is_empty());
        let before = counters();
        pane.search_bar.set_search_mode(true);
        assert!(pane.live.active.get());
        await_gtk(ready);
        assert_eq!(
            counters(),
            before,
            "opening an empty search must not request, replace or materialize its projection"
        );
    }

    #[test]
    fn jump_reveals_only_the_exact_virtual_occurrence_in_the_target_pane() {
        use ddb_core::TabSnapshot;
        use ddb_plugin_api::PlaylistId;

        if std::env::var("DDB_TEST_JUMP_CURRENT_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let source = PlaylistModel::default();
        let activations = Rc::new(Cell::new(0));
        let make_pane = || {
            let activations = activations.clone();
            PlaylistPane::new(&source, &PlaylistSettings::default(), move |_| {
                activations.set(activations.get() + 1);
            })
            .unwrap()
        };
        let (left, right) = (make_pane(), make_pane());
        let split = gtk::Paned::new(gtk::Orientation::Horizontal);
        split.set_start_child(Some(&left.widget));
        split.set_end_child(Some(&right.widget));
        let window = gtk::Window::builder()
            .default_width(1350)
            .default_height(450)
            .child(&split)
            .build();
        window.present();
        let target = EntryId(9_999);
        let mut entries: Vec<_> = (1..=10_000)
            .map(|id| row(id, "Studio", "2010", None))
            .collect();
        entries[9_998].track = entries[1].track.clone();
        entries[3] = row(4, "Encore", "2021", None);
        let tab = TabSnapshot {
            id: PlaylistId(78),
            revision: 2,
            title: "Current tab".into(),
            entries: entries.into(),
            selected: Arc::from([target]),
        };
        let right_model = &right.live.model;
        let mut allocations = MaterializationProbe::new(right_model, "jump");
        // Identical entries under another tab are not sufficient to reveal.
        allocations.stage("initial-other-tab", || {
            source.replace_tab(&TabSnapshot {
                id: PlaylistId(77),
                ..tab.clone()
            });
            await_gtk(|| {
                right_model.imp().fresh.get()
                    && right_model.results().source.tab == Some(PlaylistId(77))
                    && row_clipped_into_view(&right, EntryId(4))
            });
        });
        allocations.stage("reject-other-tab", || {
            assert_eq!(
                PlaylistPane::reveal_current(&right.view, &tab, target, || true),
                CurrentRowReveal::WaitingForProjection
            );
        });
        allocations.stage("bind-target-tab", || {
            source.replace_tab(&tab);
            await_gtk(|| {
                [&left, &right].into_iter().all(|pane| {
                    pane.live.model.imp().fresh.get()
                        && pane.live.model.results().source.tab == Some(tab.id)
                        && row_clipped_into_view(pane, EntryId(4))
                })
            });
        });
        allocations.stage("open-empty-search", || {
            open_empty_search_in_place(&right, || {
                right_model.imp().fresh.get() && row_clipped_into_view(&right, EntryId(4))
            });
        });
        allocations.stage("query-single-row", || {
            right.search.set_text("album:Encore");
            await_gtk(|| {
                right_model.imp().fresh.get()
                    && right_model.results().matched == 1
                    && row_clipped_into_view(&right, EntryId(4))
            });
        });
        let select = right.view.model().and_downcast::<Projection>().unwrap();
        allocations.stage("reject-hidden-target", || {
            select.select_item(right_model.results().positions[&EntryId(4)], true);
            assert_eq!(
                PlaylistPane::reveal_current(&right.view, &tab, target, || true),
                CurrentRowReveal::HiddenBySearch
            );
            assert!(select.selection().is_empty());
            assert!(right.search_bar.is_search_mode());
        });
        allocations.stage("reset-query", || {
            right.search_bar.set_search_mode(false);
            await_gtk(|| {
                right_model.imp().fresh.get()
                    && right_model.results().matched == 10_000
                    && row_clipped_into_view(&right, EntryId(4))
            });
        });
        allocations.stage("reject-cancelled-reveal", || {
            assert_eq!(
                PlaylistPane::reveal_current(&right.view, &tab, target, || false),
                CurrentRowReveal::Missing
            );
            assert!(select.selection().is_empty());
        });
        allocations.stage("reveal-and-focus-exact-row", || {
            assert_eq!(
                PlaylistPane::reveal_current(&right.view, &tab, target, || true),
                CurrentRowReveal::Revealed
            );
            assert_eq!(
                PlaylistPane::property_selection(&right.view, &tab.entries),
                Ok(vec![target])
            );
            assert!(left
                .view
                .model()
                .and_downcast::<Projection>()
                .unwrap()
                .selection()
                .is_empty());
            await_gtk(|| {
                right_model.focused_row(&right.view) == Some(target)
                    && row_clipped_into_view(&right, target)
            });
            assert!(right.view.vadjustment().unwrap().value() > 1000.0);
            assert!(!row_clipped_into_view(&left, target));
        });
        assert_eq!(activations.get(), 0);
        allocations.assert_bounded();
        window.close();
    }

    #[test]
    fn playback_follow_can_mark_and_scroll_independently_without_taking_focus() {
        use ddb_core::TabSnapshot;
        use ddb_plugin_api::PlaylistId;

        if std::env::var("DDB_TEST_PLAYBACK_FOLLOW_VIEW_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let source = PlaylistModel::default();
        let activations = Rc::new(Cell::new(0));
        let pane = PlaylistPane::new(&source, &PlaylistSettings::default(), {
            let activations = activations.clone();
            move |_| activations.set(activations.get() + 1)
        })
        .unwrap();
        let toolbar = gtk::Button::with_label("Outside playlist");
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        body.append(&toolbar);
        body.append(&pane.widget);
        let window = gtk::Window::builder()
            .default_width(960)
            .default_height(500)
            .child(&body)
            .build();
        window.present();
        let model = &pane.live.model;
        let mut entries: Vec<_> = (1..=2_000)
            .map(|id| row(id, "Studio", "2010", None))
            .collect();
        let exact = EntryId(1_999);
        entries[1_998].track = entries[1].track.clone();
        entries[3] = row(4, "Encore", "2021", None);
        let tab = TabSnapshot {
            id: PlaylistId(44),
            revision: 5,
            title: "Follow".into(),
            entries: entries.into(),
            selected: Arc::from([exact]),
        };
        let mut allocations = MaterializationProbe::new(model, "follow");
        let top_id = EntryId(4);
        allocations.stage("initial-projection", || {
            source.replace_tab(&tab);
            await_gtk(|| {
                model.imp().fresh.get()
                    && model.results().source.tab == Some(tab.id)
                    && row_clipped_into_view(&pane, top_id)
            });
        });
        let top = model.results().positions[&top_id];
        let far = model.results().positions[&exact];
        let adjust = pane.view.vadjustment().unwrap();
        for (cursor, scroll) in [(false, false), (true, false), (false, true), (true, true)] {
            allocations.stage(
                &format!("reset-top cursor={cursor} scroll={scroll}"),
                || {
                    assert!(toolbar.grab_focus());
                    adjust.set_value(0.0);
                    await_gtk(|| row_clipped_into_view(&pane, top_id));
                    model.select_item(top, true);
                },
            );
            allocations.stage(&format!("apply cursor={cursor} scroll={scroll}"), || {
                assert_eq!(
                    PlaylistPane::follow_playback(
                        &pane.view,
                        &tab,
                        exact,
                        PlaybackFollowSettings { cursor, scroll },
                    ),
                    CurrentRowReveal::Revealed
                );
                if scroll {
                    await_gtk(|| adjust.value() > 1000.0 && row_clipped_into_view(&pane, exact));
                } else {
                    let context = glib::MainContext::default();
                    while context.pending() {
                        context.iteration(false);
                    }
                    assert!(adjust.value() < 1000.0);
                    assert!(row_clipped_into_view(&pane, top_id));
                    assert!(!row_clipped_into_view(&pane, exact));
                }
                assert_eq!(model.selection().size(), 1);
                assert!(model.selection().contains(if cursor { far } else { top }));
                assert_eq!(
                    gtk::prelude::GtkWindowExt::focus(&window).as_ref(),
                    Some(toolbar.upcast_ref::<gtk::Widget>())
                );
            });
        }
        allocations.stage("open-empty-search", || {
            open_empty_search_in_place(&pane, || {
                model.imp().fresh.get() && model.results().matched == 2_000
            });
        });
        allocations.stage("query-single-row", || {
            pane.search.set_text("album:Encore");
            await_gtk(|| {
                model.imp().fresh.get()
                    && model.results().matched == 1
                    && row_clipped_into_view(&pane, top_id)
            });
        });
        let visible = model.results().positions[&top_id];
        let before = adjust.value();
        allocations.stage("hidden-scroll-only", || {
            model.select_item(visible, true);
            assert_eq!(
                PlaylistPane::follow_playback(
                    &pane.view,
                    &tab,
                    exact,
                    PlaybackFollowSettings {
                        cursor: false,
                        scroll: true
                    },
                ),
                CurrentRowReveal::HiddenBySearch
            );
            assert!(model.is_selected(visible));
            assert_eq!(adjust.value(), before);
        });
        allocations.stage("hidden-cursor-and-scroll", || {
            assert_eq!(
                PlaylistPane::follow_playback(
                    &pane.view,
                    &tab,
                    exact,
                    PlaybackFollowSettings::default()
                ),
                CurrentRowReveal::HiddenBySearch
            );
            assert!(model.selection().is_empty() && pane.search_bar.is_search_mode());
            assert!(!row_clipped_into_view(&pane, exact));
        });
        assert_eq!(activations.get(), 0);
        allocations.assert_bounded();
        window.close();
    }

    #[test]
    fn legacy_find_marks_only_the_ready_scoped_results_on_user_dismissal() {
        use ddb_core::{Command, Control, PlaybackStatus, Player};

        if std::env::var("DDB_TEST_LEGACY_FIND_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let player = Arc::new(Player::new());
        let tab_id = player.snapshot().active.unwrap();
        let duplicate = row(1, "Encore", "2020", None).track;
        let decoy = row(2, "Elsewhere", "2020", None).track;
        player
            .apply(Command::Insert {
                tab: tab_id,
                at: None,
                tracks: vec![(*duplicate).clone(), (*duplicate).clone(), (*decoy).clone()],
            })
            .unwrap();
        let tab = || player.snapshot().tabs[0].clone();
        let entries = tab().entries;
        let [first, second, other] = [entries[0].id, entries[1].id, entries[2].id];
        assert_ne!(first, second);
        assert_eq!(entries[0].track.key, entries[1].track.key);
        player
            .replace_playlist_marks(tab_id, tab().revision, &[], &[other])
            .unwrap();

        let source = PlaylistModel::default();
        let pane = PlaylistPane::new(&source, &PlaylistSettings::classic(), |_| {
            panic!("finding tracks is not playback");
        })
        .unwrap();
        pane.remember_marks(player.clone());
        let window = gtk::Window::builder()
            .default_width(900)
            .default_height(440)
            .child(&pane.widget)
            .build();
        window.present();
        let live = &pane.live;
        let settle_unfiltered = || {
            await_gtk(|| live.model.imp().fresh.get() && !live.model.results().filtered);
        };
        source.replace_tab(&tab());
        await_gtk(|| pane.view.is_mapped());
        settle_unfiltered();
        let find = pane.find_mode();
        let close = pane
            .search_bar
            .child()
            .and_downcast::<gtk::Box>()
            .unwrap()
            .last_child()
            .and_downcast::<gtk::Button>()
            .unwrap();
        let escape = {
            let controllers = pane.widget.observe_controllers();
            let controller = (0..controllers.n_items())
                .find_map(|i| {
                    controllers
                        .item(i)
                        .and_downcast::<gtk::EventControllerKey>()
                })
                .unwrap();
            move || {
                assert!(controller.emit_by_name::<bool>(
                    "key-pressed",
                    &[
                        &gtk::gdk::Key::Escape,
                        &0_u32,
                        &gtk::gdk::ModifierType::empty(),
                    ],
                ));
            }
        };
        let open = |legacy, text: &str, count| {
            assert!(find(legacy));
            pane.search_bar.set_search_mode(true);
            assert!(pane.search.grab_focus());
            pane.search.set_text(text);
            await_gtk(|| {
                live.model.imp().fresh.get()
                    && live.query.borrow().as_str() == text
                    && live.model.results().filtered
                    && live.model.results().matched == count
            });
        };
        let marks = || tab().selected;

        assert!(find(true));
        pane.search_bar.set_search_mode(true);
        assert!(pane.search.grab_focus());
        escape();
        settle_unfiltered();
        assert_eq!(&*marks(), &[other], "empty Find leaves existing marks");

        open(false, "album:Encore", 2);
        close.emit_clicked();
        settle_unfiltered();
        assert_eq!(&*marks(), &[other]);

        open(true, "album:Encore ", 2);
        assert_eq!(&*marks(), &[other], "typing alone does not commit marks");
        escape();
        assert!(!pane.search_bar.is_search_mode());
        settle_unfiltered();
        assert_eq!(&*marks(), &[first, second]);
        assert_eq!(
            PlaylistPane::marked_for_edit(&pane.view, &entries).unwrap(),
            [first, second],
            "the Crop/Remove path gets only the exact matching occurrences"
        );

        open(true, "album:NoSuchAlbum", 0);
        close.emit_clicked();
        settle_unfiltered();
        assert!(marks().is_empty());
        assert!(PlaylistPane::marked_for_edit(&pane.view, &entries).is_err());

        open(true, "album:Encore", 2);
        pane.search_bar.set_search_mode(false);
        settle_unfiltered();
        assert!(
            marks().is_empty(),
            "native/programmatic hide is not consent"
        );

        open(true, "album:Encore ", 2);
        pane.search.set_text("album:StillPending");
        close.emit_clicked();
        settle_unfiltered();
        assert!(marks().is_empty(), "close must not use a superseded query");

        open(true, "album:Encore", 2);
        let selected = live.model.results().positions[&second];
        assert!(live.model.select_item(selected, true));
        close.emit_clicked();
        settle_unfiltered();
        assert_eq!(&*marks(), &[second], "manual result selection wins");

        assert!(find(true));
        pane.search_bar.set_search_mode(true);
        assert!(pane.search.grab_focus());
        let invalid = r#"album:"Unclosed"#;
        pane.search.set_text(invalid);
        await_gtk(|| {
            live.query.borrow().as_str() == invalid
                && live
                    .status
                    .upgrade()
                    .is_some_and(|status| status.label() == "unterminated search quote or escape")
        });
        close.emit_clicked();
        settle_unfiltered();
        assert_eq!(&*marks(), &[second], "invalid Find leaves existing marks");

        open(true, "album:Encore ", 2);
        player
            .replace_playlist_marks(tab_id, tab().revision, &[second], &[other])
            .unwrap();
        close.emit_clicked();
        settle_unfiltered();
        assert_eq!(
            &*marks(),
            &[other],
            "a stale marks receipt cannot overwrite"
        );

        open(true, "album:Encore", 2);
        window.close();
        assert_eq!(
            &*marks(),
            &[other],
            "closing the player is not Find dismissal"
        );
        assert_eq!(player.snapshot().playhead.status, PlaybackStatus::Stopped);
    }

    #[test]
    fn actual_multi_selection_keeps_visible_occurrence_ids_and_remaps_without_widgets() {
        use ddb_core::TabSnapshot;
        use ddb_plugin_api::PlaylistId;

        if std::env::var("DDB_TEST_MULTI_PLAYLIST_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let source = PlaylistModel::default();
        let pane = PlaylistPane::new(&source, &PlaylistSettings::default(), |_| {}).unwrap();
        let window = gtk::Window::builder()
            .default_width(950)
            .default_height(450)
            .child(&pane.widget)
            .build();
        window.present();
        let selection = pane.view.model().and_downcast::<Projection>().unwrap();
        let model = || selection.clone();
        let mut records = vec![
            row(10, "Studio", "2010", None),
            row(11, "Live", "2020", None),
            row(12, "Studio", "2010", None),
            row(13, "Encore", "2021", None),
        ];
        records[2].track = records[0].track.clone();
        let mut tab = TabSnapshot {
            id: PlaylistId(21),
            revision: 1,
            title: "Exact occurrence test".into(),
            entries: records.into(),
            selected: Arc::from([]),
        };
        let is_current = |tab: &TabSnapshot| {
            let projection = &selection;
            projection.imp().fresh.get()
                && Arc::ptr_eq(&projection.results().source.entries, &tab.entries)
        };
        source.replace_tab(&tab);
        await_gtk(|| is_current(&tab));
        let results = model().results();
        let first = results.positions[&EntryId(10)];
        let duplicate = results.positions[&EntryId(12)];
        let mask = gtk::Bitset::new_range(0, selection.n_items());
        let marked = gtk::Bitset::new_empty();
        marked.add(0); // a grouping header must never become a track
        marked.add(first);
        marked.add(duplicate);
        selection.set_selection(&marked, &mask);
        model().primary(EntryId(12), true);
        assert_eq!(
            PlaylistPane::property_selection(&pane.view, &tab.entries),
            Ok(vec![EntryId(10), EntryId(12)])
        );
        PlaylistPane::adjust_selection(&pane.view, &tab.entries, SelectionEdit::Invert).unwrap();
        assert_eq!(
            PlaylistPane::property_selection(&pane.view, &tab.entries),
            Ok(vec![EntryId(11), EntryId(13)])
        );
        assert!(!selection.is_selected(0), "group headings are not tracks");
        PlaylistPane::adjust_selection(&pane.view, &tab.entries, SelectionEdit::None).unwrap();
        assert!(selection.selection().is_empty());
        PlaylistPane::adjust_selection(&pane.view, &tab.entries, SelectionEdit::All).unwrap();
        assert_eq!(
            PlaylistPane::property_selection(&pane.view, &tab.entries),
            Ok(vec![EntryId(10), EntryId(11), EntryId(12), EntryId(13)])
        );
        assert!(!selection.is_selected(0));
        selection.set_selection(&marked, &mask);
        let before_comparison = pane.materialized_rows();
        let abx = PlaylistPane::comparison_targets(&pane.view, &tab.entries).unwrap();
        assert_eq!([abx[0].entry, abx[1].entry], [EntryId(10), EntryId(12)]);
        assert_eq!(
            abx[0].key, abx[1].key,
            "identical source, distinct occurrences"
        );
        assert_eq!(pane.materialized_rows(), before_comparison);
        marked.add(results.positions[&EntryId(11)]);
        selection.set_selection(&marked, &mask);
        assert!(PlaylistPane::comparison_targets(&pane.view, &tab.entries).is_err());
        marked.remove(results.positions[&EntryId(11)]);
        selection.set_selection(&marked, &mask);
        assert!(matches!(
            PlaylistPane::checked_selection(&pane.view, &tab.entries),
            Some(None)
        ));
        assert_eq!(
            PlaylistPane::selected_entry(&pane.view, &tab.entries)
                .unwrap()
                .id,
            EntryId(12)
        );
        tab.entries = tab.entries.iter().rev().cloned().collect::<Vec<_>>().into();
        tab.revision += 1;
        source.replace_tab(&tab);
        assert!(PlaylistPane::property_selection(&pane.view, &tab.entries).is_err());
        await_gtk(|| is_current(&tab));
        assert_eq!(
            PlaylistPane::property_selection(&pane.view, &tab.entries),
            Ok(vec![EntryId(12), EntryId(10)])
        );
        assert_eq!(
            PlaylistPane::selected_entry(&pane.view, &tab.entries)
                .unwrap()
                .id,
            EntryId(12)
        );

        // The same EntryIds in a different tab must not carry selection.
        tab.id = PlaylistId(22);
        source.replace_tab(&tab);
        await_gtk(|| model().results().source.tab == Some(tab.id) && is_current(&tab));
        assert!(selection.selection().is_empty());
        assert!(PlaylistPane::selected_entry(&pane.view, &tab.entries).is_none());

        // 100k rows are selected by marks only. Viewport widgets may repaint
        // but creating selection must not request any additional row objects.
        pane.grouping.set_active(false);
        let shared = row(1, "", "", None).track;
        tab.entries = (1_000..101_000)
            .map(|id| Entry {
                id: EntryId(id),
                track: shared.clone(),
            })
            .collect::<Vec<_>>()
            .into();
        tab.revision += 1;
        source.replace_tab(&tab);
        await_gtk(|| is_current(&tab));
        selection.select_item(0, true);
        model().primary(EntryId(1000), true);
        let before = pane.materialized_rows();
        assert!(model().select_all_tracks());
        assert_eq!(selection.selection().size(), 100_000);
        assert_eq!(
            PlaylistPane::marked_for_edit(&pane.view, &tab.entries)
                .unwrap()
                .len(),
            100_000
        );
        assert!(PlaylistPane::property_selection(&pane.view, &tab.entries).is_err());
        assert!(PlaylistPane::conversion_selection(&pane.view, &tab).is_err());
        assert!(PlaylistPane::comparison_targets(&pane.view, &tab.entries).is_err());
        assert_eq!(pane.materialized_rows(), before);
        PlaylistPane::adjust_selection(&pane.view, &tab.entries, SelectionEdit::Invert).unwrap();
        assert!(selection.selection().is_empty());
        assert!(model().range(99_999, false));
        assert_eq!(selection.selection().size(), 100_000);
        assert!(selection.is_selected(0) && selection.is_selected(99_999));
        assert_eq!(pane.materialized_rows(), before);

        assert!(model().range(128, false));
        assert_eq!(selection.selection().size(), 129);
        assert_eq!(pane.materialized_rows(), before);
        let before_reorder = pane.materialized_rows();
        tab.entries = tab.entries.iter().rev().cloned().collect::<Vec<_>>().into();
        tab.revision += 1;
        source.replace_tab(&tab);
        await_gtk(|| is_current(&tab));
        assert_eq!(selection.selection().size(), 129);
        let new = model().results();
        assert!(selection.is_selected(new.positions[&EntryId(1000)]));
        assert!(selection.is_selected(new.positions[&EntryId(1128)]));
        assert!(!selection.is_selected(new.positions[&EntryId(1129)]));
        assert!(pane.materialized_rows() - before_reorder < 1000);
        window.close();
    }

    #[test]
    fn virtual_selection_updates_native_state_without_instantiating_100k_items() {
        if std::env::var("DDB_TEST_VIRTUAL_SELECTION_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().expect("run in private Xvfb");
        let shared = row(1, "Studio", "2010", None).track;
        let source = PlaylistSnapshot {
            tab: None,
            revision: None,
            name: "Synthetic".into(),
            entries: (1..=100_000)
                .map(|id| Entry {
                    id: EntryId(id),
                    track: shared.clone(),
                })
                .collect(),
        };
        let grouping =
            GroupFormats::new(PlaylistSettings::default().grouping.as_ref().unwrap()).unwrap();
        let projection: Projection = glib::Object::new();
        projection.replace(
            project(source, None, Some(grouping), || false).unwrap(),
            None,
        );
        assert_eq!(projection.n_items(), 100_001);
        assert_eq!(projection.imp().materialized.get(), 0);
        let observed = Rc::new(RefCell::new(Vec::<(u32, u32)>::new()));
        let copy = observed.clone();
        projection.connect_selection_changed(move |model, start, len| {
            // The public signal sees the new selection, with no model borrow held.
            assert!(!model.is_selected(0), "heading must never be selected");
            copy.borrow_mut().push((start, len));
        });
        assert!(projection.select_all());
        assert_eq!(projection.selection().size(), 100_000);
        assert_eq!(observed.borrow().as_slice(), &[(1, 100_000)]);
        let current = projection.selection_in_range(87_012, 42);
        assert_eq!(current.size(), 42);
        current.remove_all();
        assert_eq!(
            projection.selection().size(),
            100_000,
            "returned bitmap is an independent copy"
        );
        assert!(!projection.select_item(0, true));
        assert!(projection.unselect_range(0, 100_001));
        assert_eq!(projection.selection().size(), 0);
        assert!(projection.select_range(0, 130, true));
        assert_eq!(projection.selection().size(), 129);
        assert!(projection.is_selected(1));
        assert!(!projection.is_selected(130));
        assert_eq!(projection.imp().materialized.get(), 0);
        assert_eq!(
            observed.borrow().as_slice(),
            &[(1, 100_000), (1, 100_000), (1, 129)]
        );
    }

    #[test]
    fn virtual_filtered_panes_commit_exact_core_marks_and_refuse_stale_revisions() {
        use ddb_core::{Command, PlaybackStatus, Player};

        if std::env::var("DDB_TEST_VIRTUAL_SELECTION_CORE_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().expect("run in private Xvfb");
        let player = Arc::new(Player::new());
        let tab_id = player.snapshot().active.unwrap();
        let visible_track = row(1, "Studio", "2010", None).track;
        let hidden_track = row(2, "Live", "2010", None).track;
        player
            .apply(Command::Insert {
                tab: tab_id,
                at: None,
                tracks: (0..140)
                    .map(|index| {
                        let track = if index % 20 == 0 {
                            &hidden_track
                        } else {
                            &visible_track
                        };
                        track.as_ref().clone()
                    })
                    .collect(),
            })
            .unwrap();
        let snapshot_tab = || {
            player
                .snapshot()
                .tabs
                .iter()
                .find(|tab| tab.id == tab_id)
                .unwrap()
                .clone()
        };
        let initial = snapshot_tab();
        let hidden = initial.entries[0].id;
        let first_visible = initial.entries[1].id;
        player
            .replace_playlist_marks(tab_id, initial.revision, &[], &[hidden, first_visible])
            .unwrap();
        let initial = snapshot_tab();
        let expected_all: Vec<_> = initial
            .entries
            .iter()
            .enumerate()
            .filter(|(index, entry)| index % 20 != 0 || entry.id == hidden)
            .map(|(_, entry)| entry.id)
            .collect();

        let source = PlaylistModel::default();
        let left = PlaylistPane::new(&source, &PlaylistSettings::default(), |_| {
            panic!("marks must not play")
        })
        .unwrap();
        let right = PlaylistPane::new(&source, &PlaylistSettings::default(), |_| {
            panic!("marks must not play")
        })
        .unwrap();
        left.remember_marks(player.clone());
        right.remember_marks(player.clone());
        let panes = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        left.widget.set_hexpand(true);
        right.widget.set_hexpand(true);
        panes.append(&left.widget);
        panes.append(&right.widget);
        let window = gtk::Window::builder()
            .default_width(1060)
            .default_height(430)
            .child(&panes)
            .build();
        window.present();
        source.replace_tab(&initial);
        await_gtk(|| {
            [&left, &right].into_iter().all(|pane| {
                pane.view.is_mapped()
                    && PlaylistPane::property_selection(&pane.view, &initial.entries)
                        == Ok(vec![hidden, first_visible])
            })
        });
        left.search_bar.set_search_mode(true);
        left.search.set_text("album:Studio");
        await_gtk(|| {
            let model = &left.live.model;
            model.imp().fresh.get() && model.results().matched == 133
        });
        assert_eq!(left.live.model.selection().size(), 1);
        let before = left.materialized_rows();
        PlaylistPane::adjust_selection(&left.view, &initial.entries, SelectionEdit::All).unwrap();
        assert_eq!(left.live.model.selection().size(), 133);
        assert_eq!(snapshot_tab().selected.as_ref(), expected_all.as_slice());
        assert_eq!(
            right.live.model.selection().size(),
            2,
            "the other pane remains independent"
        );
        assert!(PlaylistPane::property_selection(&left.view, &initial.entries).is_err());
        assert_eq!(left.materialized_rows(), before);
        PlaylistPane::adjust_selection(&left.view, &initial.entries, SelectionEdit::Invert)
            .unwrap();
        assert!(left.live.model.selection().is_empty());
        assert_eq!(snapshot_tab().selected.as_ref(), &[hidden]);
        assert_eq!(right.live.model.selection().size(), 2);
        left.search_bar.set_search_mode(false);
        await_gtk(|| {
            PlaylistPane::property_selection(&left.view, &initial.entries) == Ok(vec![hidden])
        });

        // Update Core membership without publishing the new Arc to GTK yet.
        // The old pane revision cannot change either the model or saved marks.
        let signals = Rc::new(Cell::new(0u32));
        let watch = signals.clone();
        left.live
            .model
            .connect_selection_changed(move |_, _, _| watch.set(watch.get() + 1));
        player
            .apply(Command::Insert {
                tab: tab_id,
                at: None,
                tracks: vec![(*visible_track).clone()],
            })
            .unwrap();
        assert!(
            PlaylistPane::adjust_selection(&left.view, &initial.entries, SelectionEdit::All)
                .is_err()
        );
        assert_eq!(signals.get(), 0);
        assert_eq!(
            PlaylistPane::property_selection(&left.view, &initial.entries),
            Ok(vec![hidden])
        );
        assert_eq!(snapshot_tab().selected.as_ref(), &[hidden]);
        assert_eq!(player.snapshot().active, Some(tab_id));
        assert_eq!(player.snapshot().playhead.status, PlaybackStatus::Stopped);
        assert!(player.snapshot().playhead.entry.is_none());
        window.close();
    }

    #[test]
    fn cancelled_search_never_publishes_a_partial_result() {
        let source = PlaylistSnapshot {
            tab: None,
            revision: None,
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
