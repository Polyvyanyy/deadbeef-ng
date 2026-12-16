use ddb_core::{PlaybackStatus, Playhead, TabSnapshot};
use ddb_plugin_api::{Entry, EntryId, PlaylistId};
use gtk::{gio, glib, prelude::*, subclass::prelude::*};
use std::{
    cell::{Cell, RefCell},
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

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct PlaylistModel {
        pub(super) source: RefCell<PlaylistSnapshot>,
        pub materialized: Cell<u64>,
        pub(super) playback: Cell<Option<(EntryId, PlaybackMarker)>>,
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
        let marker = match head.status {
            PlaybackStatus::Stopped => None,
            PlaybackStatus::Buffering => Some(PlaybackMarker::Buffering),
            PlaybackStatus::Playing => Some(PlaybackMarker::Playing),
            PlaybackStatus::Paused => Some(PlaybackMarker::Paused),
        };
        let next = head.entry.zip(marker);
        if self.imp().playback.replace(next) != next {
            self.emit_by_name::<()>("playback-changed", &[]);
        }
    }

    pub(crate) fn playback_marker(&self) -> Option<(EntryId, PlaybackMarker)> {
        self.imp().playback.get()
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
