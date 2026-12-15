use ddb_plugin_api::Entry;
use gtk::{gio, glib, prelude::*, subclass::prelude::*};
use std::{
    cell::{Cell, RefCell},
    sync::Arc,
};

#[derive(Clone, Default)]
pub(crate) struct PlaylistSnapshot {
    pub entries: Arc<[Entry]>,
    pub name: Arc<str>,
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct PlaylistModel {
        pub(super) source: RefCell<PlaylistSnapshot>,
        pub materialized: Cell<u64>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for PlaylistModel {
        const NAME: &'static str = "DdbPlaylistModel";
        type Type = super::PlaylistModel;
        type Interfaces = (gio::ListModel,);
    }

    impl ObjectImpl for PlaylistModel {}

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
        let mut source = self.imp().source.borrow_mut();
        if (Arc::ptr_eq(&rows, &source.entries) || rows.is_empty() && source.entries.is_empty())
            && &*source.name == name
        {
            return;
        }
        let len = source.entries.len().try_into().unwrap_or(u32::MAX);
        *source = PlaylistSnapshot {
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

    pub fn materialized(&self) -> u64 {
        self.imp().materialized.get()
    }
}
