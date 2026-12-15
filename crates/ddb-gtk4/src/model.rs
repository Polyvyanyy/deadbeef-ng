use ddb_plugin_api::Entry;
use gtk::{gio, glib, prelude::*, subclass::prelude::*};
use std::{
    cell::{Cell, RefCell},
    sync::Arc,
};

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct PlaylistModel {
        pub rows: RefCell<Arc<[Entry]>>,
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
            u32::try_from(self.rows.borrow().len()).unwrap_or(u32::MAX)
        }

        fn item(&self, position: u32) -> Option<glib::Object> {
            let entry = self.rows.borrow().get(position as usize)?.clone();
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
        if Arc::ptr_eq(&rows, &self.imp().rows.borrow()) {
            return;
        }
        let len = self.n_items();
        *self.imp().rows.borrow_mut() = rows;
        self.items_changed(0, len, self.n_items());
    }

    pub fn entry(&self, position: u32) -> Option<Entry> {
        self.imp().rows.borrow().get(position as usize).cloned()
    }

    pub fn materialized(&self) -> u64 {
        self.imp().materialized.get()
    }
}
