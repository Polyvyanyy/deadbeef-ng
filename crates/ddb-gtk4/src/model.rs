use ddb_core::{
    LoopMode, PlaybackControls, PlaybackStatus, Playhead, ShuffleMode, Snapshot, StopAfter,
    TabSnapshot,
};
use ddb_plugin_api::{Entry, EntryId, PlaylistId};
use gtk::{gio, glib, prelude::*, subclass::prelude::*};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    fmt::Write,
    rc::Rc,
    sync::{Arc, OnceLock},
};

#[derive(Clone, Default)]
pub(crate) struct PlaylistSnapshot {
    pub tab: Option<PlaylistId>,
    pub revision: Option<u64>,
    pub entries: Arc<[Entry]>,
    pub name: Arc<str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlaybackMarker {
    Buffering,
    Playing,
    Paused,
}

impl PlaybackMarker {
    pub fn icon(self) -> (&'static str, &'static str) {
        match self {
            Self::Buffering => ("content-loading-symbolic", "Buffering"),
            Self::Playing => ("media-playback-start-symbolic", "Playing"),
            Self::Paused => ("media-playback-pause-symbolic", "Paused"),
        }
    }
}

const MAX_QUEUE_LABEL_BYTES: usize = 1024;
const QUEUE_LABEL_OVERFLOW: &str = ",…";

#[derive(Default)]
struct QueueMarkers {
    entries: Arc<[EntryId]>,
    labels: HashMap<EntryId, Rc<str>>,
}

impl QueueMarkers {
    fn reflect(&mut self, entries: &Arc<[EntryId]>) -> bool {
        if Arc::ptr_eq(&self.entries, entries) || self.entries == *entries {
            return false;
        }
        let mut labels = HashMap::<_, String>::new();
        for (index, entry) in entries.iter().enumerate() {
            let text = labels.entry(*entry).or_insert_with(|| "(".into());
            // Keep the legacy 1024-byte formatter's bound even when a queue
            // was populated through a route other than the row menu.
            if text.ends_with('…') {
                continue;
            }
            let before = text.len();
            if before > 1 {
                text.push(',');
            }
            let _ = write!(text, "{}", index + 1);
            if text.len() > MAX_QUEUE_LABEL_BYTES - QUEUE_LABEL_OVERFLOW.len() - 1 {
                text.truncate(before);
                text.push_str(QUEUE_LABEL_OVERFLOW);
            }
        }
        self.entries = entries.clone();
        self.labels = labels
            .into_iter()
            .map(|(id, mut label)| {
                label.push(')');
                (id, label.into())
            })
            .collect();
        true
    }
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct PlaylistModel {
        pub(super) source: RefCell<PlaylistSnapshot>,
        pub materialized: Cell<u64>,
        pub(super) playback: Cell<Option<(EntryId, PlaybackMarker)>>,
        pub(super) queue: RefCell<QueueMarkers>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for PlaylistModel {
        const NAME: &'static str = "DdbPlaylistModel";
        type Type = super::PlaylistModel;
        type Interfaces = (gio::ListModel,);
    }

    impl ObjectImpl for PlaylistModel {
        fn signals() -> &'static [glib::subclass::Signal] {
            static SIGNALS: OnceLock<Vec<glib::subclass::Signal>> = OnceLock::new();
            SIGNALS
                .get_or_init(|| vec![glib::subclass::Signal::builder("playback-changed").build()])
        }
    }

    impl gio::subclass::prelude::ListModelImpl for PlaylistModel {
        fn item_type(&self) -> glib::Type {
            glib::BoxedAnyObject::static_type()
        }

        fn n_items(&self) -> u32 {
            u32::try_from(self.source.borrow().entries.len()).unwrap_or(u32::MAX)
        }

        fn item(&self, position: u32) -> Option<glib::Object> {
            let entry = self.source.borrow().entries.get(position as usize)?.clone();
            self.materialized.set(self.materialized.get() + 1);
            Some(glib::BoxedAnyObject::new(entry).upcast())
        }
    }
}

glib::wrapper! {
    pub struct PlaylistModel(ObjectSubclass<imp::PlaylistModel>) @implements gio::ListModel;
}

impl Default for PlaylistModel {
    fn default() -> Self {
        glib::Object::new()
    }
}

impl PlaylistModel {
    pub fn replace(&self, rows: Arc<[Entry]>) {
        self.replace_named(rows, "");
    }

    pub fn replace_named(&self, rows: Arc<[Entry]>, name: &str) {
        self.replace_source(None, rows, name);
    }

    pub(crate) fn replace_tab(&self, tab: &TabSnapshot) {
        self.replace_source(
            Some((tab.id, tab.revision)),
            tab.entries.clone(),
            &tab.title,
        );
    }

    fn replace_source(&self, identity: Option<(PlaylistId, u64)>, rows: Arc<[Entry]>, name: &str) {
        let (tab, revision) = identity.unzip();
        let mut source = self.imp().source.borrow_mut();
        if tab == source.tab
            && revision == source.revision
            && (Arc::ptr_eq(&rows, &source.entries) || rows.is_empty() && source.entries.is_empty())
            && &*source.name == name
        {
            return;
        }
        let len = source.entries.len().try_into().unwrap_or(u32::MAX);
        *source = PlaylistSnapshot {
            tab,
            revision,
            entries: rows,
            name: name.into(),
        };
        drop(source);
        self.items_changed(0, len, self.n_items());
    }

    pub fn entry(&self, position: u32) -> Option<Entry> {
        self.imp()
            .source
            .borrow()
            .entries
            .get(position as usize)
            .cloned()
    }

    pub(crate) fn snapshot(&self) -> PlaylistSnapshot {
        self.imp().source.borrow().clone()
    }

    /// Update only the current row decorations, not the playlist projection.
    pub fn reflect_playhead(&self, head: &Playhead) {
        if self.update_playhead(head) {
            self.emit_by_name::<()>("playback-changed", &[]);
        }
    }

    /// Reflect one coherent playhead and queue snapshot.
    pub fn reflect_playback(&self, head: &Playhead, queue: &Arc<[EntryId]>) {
        let markers_changed = self.imp().queue.borrow_mut().reflect(queue);
        let playback_changed = self.update_playhead(head);
        if markers_changed || playback_changed {
            self.emit_by_name::<()>("playback-changed", &[]);
        }
    }

    fn update_playhead(&self, head: &Playhead) -> bool {
        let marker = match head.status {
            PlaybackStatus::Stopped => None,
            PlaybackStatus::Buffering => Some(PlaybackMarker::Buffering),
            PlaybackStatus::Playing => Some(PlaybackMarker::Playing),
            PlaybackStatus::Paused => Some(PlaybackMarker::Paused),
        };
        let next = head.entry.zip(marker);
        self.imp().playback.replace(next) != next
    }

    pub(crate) fn row_marker(&self, entry: EntryId) -> (Option<PlaybackMarker>, Option<Rc<str>>) {
        let marker = self
            .imp()
            .playback
            .get()
            .filter(|(id, _)| *id == entry)
            .map(|(_, marker)| marker);
        let queue = if marker.is_none() {
            self.imp().queue.borrow().labels.get(&entry).cloned()
        } else {
            None
        };
        (marker, queue)
    }

    pub(crate) fn connect_playback_changed(
        &self,
        changed: impl Fn(&Self) + 'static,
    ) -> glib::SignalHandlerId {
        self.connect_local("playback-changed", false, move |values| {
            if let Some(model) = values.first().and_then(|value| value.get::<Self>().ok()) {
                changed(&model);
            }
            None
        })
    }

    pub fn materialized(&self) -> u64 {
        self.imp().materialized.get()
    }
}

/// One coherent player snapshot for toolbar, status and seekbar rendering.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PlaybackControlsView {
    pub playhead: Playhead,
    pub repeat: LoopMode,
    pub shuffle: ShuffleMode,
    pub stop_after: StopAfter,
    pub controls: PlaybackControls,
}

impl From<&Snapshot> for PlaybackControlsView {
    fn from(snapshot: &Snapshot) -> Self {
        Self {
            playhead: snapshot.playhead,
            repeat: snapshot.loop_mode,
            shuffle: snapshot.shuffle,
            stop_after: snapshot.stop_after,
            controls: snapshot.playback_controls,
        }
    }
}

/// Queue rows are ordered occurrences; duplicate entry identities are meaningful.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PlaybackQueueView {
    pub ordered: std::sync::Arc<[EntryId]>,
    pub playing: Option<EntryId>,
}

impl From<&Snapshot> for PlaybackQueueView {
    fn from(snapshot: &Snapshot) -> Self {
        Self {
            ordered: snapshot.queue.clone(),
            playing: snapshot.playhead.entry,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_markers_follow_exact_occurrences_and_keep_bounded_text() {
        let (a, b, c) = (EntryId(1), EntryId(2), EntryId(3));
        let mut markers = QueueMarkers::default();
        assert!(markers.reflect(&Arc::from([a, b, a])));
        assert_eq!(markers.labels.get(&a).map(Rc::as_ref), Some("(1,3)"));
        assert_eq!(markers.labels.get(&b).map(Rc::as_ref), Some("(2)"));
        assert!(!markers.labels.contains_key(&c));
        let before = markers.labels[&a].clone();
        assert!(!markers.reflect(&Arc::from([a, b, a])));
        assert!(Rc::ptr_eq(&markers.labels[&a], &before));

        assert!(markers.reflect(&Arc::from([a; 100])));
        assert!(markers.labels[&a].ends_with(",99,100)"));
        assert!(!markers.labels.contains_key(&b));
        assert!(markers.reflect(&Arc::from([a; 1000])));
        assert!(markers.labels[&a].ends_with(",…)"));
        assert!(markers.labels[&a].len() <= MAX_QUEUE_LABEL_BYTES);

        assert!(markers.reflect(&Arc::from([])));
        assert!(markers.labels.is_empty());
    }
}
