//! A native selection model whose marks are positions, never materialized rows.
use super::{imp, Projection, Results};
use ddb_plugin_api::EntryId;
use gtk::{prelude::*, subclass::prelude::*};
use std::{cell::RefCell, rc::Rc};

type Commit = Rc<dyn Fn(&gtk::Bitset) -> bool>;

#[derive(Default)]
pub(super) struct Marks {
    selected: RefCell<Option<gtk::Bitset>>,
    selectable: RefCell<Option<gtk::Bitset>>,
    commit: RefCell<Option<Commit>>,
}

impl Marks {
    pub(super) fn replace_generation(&self, selected: Option<gtk::Bitset>) {
        self.selectable.take();
        self.selected.replace(selected);
    }

    fn selected_copy(&self) -> gtk::Bitset {
        self.selected
            .borrow()
            .as_ref()
            .map_or_else(gtk::Bitset::new_empty, gtk::Bitset::copy)
    }
}

impl Projection {
    pub(super) fn install_mark_commit(&self, commit: impl Fn(&gtk::Bitset) -> bool + 'static) {
        self.imp().marks.commit.replace(Some(Rc::new(commit)));
    }

    pub(super) fn selectable_positions(&self) -> gtk::Bitset {
        let mut cache = self.imp().marks.selectable.borrow_mut();
        let bitset = cache.get_or_insert_with(|| {
            let data = self.results();
            if data.rows.len() == data.tracks.len() {
                return gtk::Bitset::new_range(0, self.n_items());
            }
            let visible = gtk::Bitset::new_empty();
            for &position in &data.tracks {
                visible.add(position);
            }
            visible
        });
        // The boxed type is ref-counted and mutable. Never let a caller
        // mutate the generation's cached selectable positions.
        bitset.copy()
    }

    /// Accept a local intent once, before emitting any native GTK selection
    /// notifications. The caller owns the proposed bitset; a rejected Core
    /// compare does not flash a stale visual selection or require rollback.
    pub(super) fn apply_marks(&self, proposed: gtk::Bitset, force_compare: bool) -> bool {
        proposed.intersect(&self.selectable_positions());
        let imp = self.imp();
        let changed = imp.marks.selected_copy();
        changed.difference(&proposed);
        if changed.is_empty() && !force_compare {
            return true;
        }
        let commit = imp.marks.commit.borrow().clone();
        if !imp.writing_marks_muted.get() && commit.is_some_and(|commit| !commit(&proposed)) {
            return false;
        }
        if !changed.is_empty() {
            let first = changed.minimum();
            let count = changed.maximum() - first + 1;
            imp.marks.selected.replace(Some(proposed));
            self.selection_changed(first, count);
        }
        true
    }

    fn range_mask(&self, position: u32, count: u32) -> gtk::Bitset {
        let count = count.min(self.n_items().saturating_sub(position));
        if count == 0 {
            gtk::Bitset::new_empty()
        } else {
            gtk::Bitset::new_range(position, count)
        }
    }
}

impl SelectionModelImpl for imp::Projection {
    fn selection_in_range(&self, position: u32, n_items: u32) -> gtk::Bitset {
        let snapshot = self.marks.selected_copy();
        let obj = self.obj();
        if position != 0 || n_items < obj.n_items() {
            snapshot.intersect(&obj.range_mask(position, n_items));
        }
        snapshot
    }

    fn is_selected(&self, position: u32) -> bool {
        self.marks
            .selected
            .borrow()
            .as_ref()
            .is_some_and(|marks| marks.contains(position))
    }

    fn select_item(&self, position: u32, unselect_rest: bool) -> bool {
        let obj = self.obj();
        if obj.results().entry(position).is_none() {
            return false;
        }
        let selection = if unselect_rest {
            gtk::Bitset::new_empty()
        } else {
            self.marks.selected_copy()
        };
        selection.add(position);
        obj.apply_marks(selection, false)
    }

    fn unselect_item(&self, position: u32) -> bool {
        let obj = self.obj();
        if obj.results().entry(position).is_none() {
            return false;
        }
        let selection = self.marks.selected_copy();
        selection.remove(position);
        obj.apply_marks(selection, false)
    }

    fn select_range(&self, position: u32, n_items: u32, unselect_rest: bool) -> bool {
        let obj = self.obj();
        if n_items == 0 {
            return true;
        }
        if position >= obj.n_items() {
            return false;
        }
        let selection = obj.range_mask(position, n_items);
        if !unselect_rest {
            selection.union(&self.marks.selected_copy());
        }
        obj.apply_marks(selection, true)
    }

    fn unselect_range(&self, position: u32, n_items: u32) -> bool {
        let obj = self.obj();
        if n_items == 0 {
            return true;
        }
        if position >= obj.n_items() {
            return false;
        }
        let selection = self.marks.selected_copy();
        selection.subtract(&obj.range_mask(position, n_items));
        obj.apply_marks(selection, true)
    }

    fn select_all(&self) -> bool {
        let obj = self.obj();
        obj.apply_marks(obj.selectable_positions(), true)
    }

    fn unselect_all(&self) -> bool {
        self.obj().apply_marks(gtk::Bitset::new_empty(), true)
    }

    fn set_selection(&self, selected: &gtk::Bitset, mask: &gtk::Bitset) -> bool {
        let requested = selected.copy();
        requested.intersect(mask);
        let selection = self.marks.selected_copy();
        selection.subtract(mask);
        selection.union(&requested);
        self.obj().apply_marks(selection, true)
    }
}

pub(super) fn ids(
    data: &Results,
    selection: &gtk::Bitset,
    limit: usize,
) -> Result<Vec<EntryId>, ()> {
    let count = usize::try_from(selection.size()).map_err(|_| ())?;
    if count > limit {
        return Err(());
    }
    let mut selected = Vec::new();
    selected.try_reserve_exact(count).map_err(|_| ())?;
    if let Some((iter, first)) = gtk::BitsetIter::init_first(selection) {
        for position in std::iter::once(first).chain(iter) {
            selected.push(data.entry(position).ok_or(())?.id);
        }
    }
    Ok(selected)
}

pub(super) fn merge_hidden(
    data: &Results,
    selection: &gtk::Bitset,
    expected: &[EntryId],
    limit: usize,
) -> Result<Vec<EntryId>, ()> {
    if !data.filtered || expected.iter().all(|id| data.positions.contains_key(id)) {
        return ids(data, selection, limit);
    }
    let hidden = expected
        .iter()
        .filter(|id| !data.positions.contains_key(id))
        .count();
    let capacity = usize::try_from(selection.size())
        .ok()
        .and_then(|visible| visible.checked_add(hidden))
        .filter(|&total| total <= limit)
        .ok_or(())?;
    let mut selected = Vec::new();
    selected.try_reserve_exact(capacity).map_err(|_| ())?;
    // Core returns ordered marks and our immutable snapshot is the exact same
    // revision. Walk it once, retaining absent-filter marks without reordering.
    let mut old = expected.iter().copied().peekable();
    for entry in data.source.entries.iter() {
        let was_marked = old.peek() == Some(&entry.id);
        if was_marked {
            old.next();
        }
        if data
            .positions
            .get(&entry.id)
            .map_or(was_marked, |&position| selection.contains(position))
        {
            selected.push(entry.id);
        }
    }
    if old.peek().is_some() || selected.len() != capacity {
        return Err(());
    }
    Ok(selected)
}
