//! Validation and routing facts for the built-in library preset catalog.
use super::PRESETS;
use crate::files::{LibraryStockCatalog, LibraryStockPreset, LibraryStockTree, LibraryViewPreset};
use std::collections::HashSet;

pub(super) fn has_folder_tree(expressions: &[String]) -> bool {
    expressions
        .iter()
        .any(|level| level.trim().eq_ignore_ascii_case("%folder_tree%"))
}

pub(super) fn folder_tree(row: &LibraryStockPreset) -> bool {
    matches!(
        row.tree,
        LibraryStockTree::Native(LibraryViewPreset::Folders) | LibraryStockTree::FolderTree
    )
}

pub(super) fn valid_folder_levels(expressions: &[String]) -> bool {
    expressions.len() <= 8
        && expressions
            .first()
            .is_some_and(|level| level == "%folder_tree%")
        && expressions.get(1..).is_some_and(|levels| {
            (levels.is_empty() || super::custom::valid_levels(levels))
                && levels
                    .iter()
                    .all(|level| !level.to_ascii_lowercase().contains("%folder_tree%"))
        })
}

pub(super) fn can_browse(row: &LibraryStockPreset) -> bool {
    row.visible
}

pub(super) fn valid_stock_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && name == name.trim()
        && !name.chars().any(char::is_control)
}

pub(super) fn valid_catalog(catalog: &LibraryStockCatalog) -> bool {
    let shipped = |view| PRESETS.iter().any(|&(_, slot)| slot == view);
    let mut views = Vec::new();
    let mut names = HashSet::new();
    if catalog.revision == 0 || catalog.rows.len() != PRESETS.len() {
        return false;
    }
    catalog.rows.iter().all(|row| {
        if row.generation == 0
            || row.generation > catalog.revision
            || !shipped(row.view)
            || views.contains(&row.view)
            || !valid_stock_name(&row.name)
            || (row.visible && !names.insert(row.name.to_ascii_lowercase()))
        {
            return false;
        }
        views.push(row.view);
        if folder_tree(row) {
            valid_folder_levels(&row.expressions)
        } else {
            match row.tree {
                LibraryStockTree::Native(source) => {
                    shipped(source) && super::custom::valid_levels(&row.expressions)
                }
                LibraryStockTree::TitleFormat => super::custom::valid_levels(&row.expressions),
                LibraryStockTree::FolderTree => false,
            }
        }
    })
}

pub(super) fn has_default(row: &LibraryStockPreset) -> bool {
    PRESETS.iter().any(|&(name, _)| name == row.name)
}

pub(super) fn reorder(
    catalog: &LibraryStockCatalog,
    view: LibraryViewPreset,
    direction: isize,
) -> Option<Vec<(LibraryViewPreset, u64)>> {
    let index = catalog.rows.iter().position(|row| row.view == view)?;
    let target = index
        .checked_add_signed(direction)
        .filter(|&target| target < catalog.rows.len())?;
    let mut rows: Vec<_> = catalog
        .rows
        .iter()
        .map(|row| (row.view, row.generation))
        .collect();
    rows.swap(index, target);
    Some(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stocked_views_have_stable_scope_and_reorder_hidden_slots_too() {
        let mut catalog = LibraryStockCatalog {
            revision: 5,
            rows: PRESETS
                .iter()
                .map(|&(name, view)| LibraryStockPreset {
                    view,
                    generation: 1,
                    name: name.into(),
                    expressions: if view == LibraryViewPreset::Folders {
                        vec!["%folder_tree%".into(), "%title%".into()]
                    } else {
                        vec!["%album%".into(), "%title%".into()]
                    },
                    visible: true,
                    tree: LibraryStockTree::Native(view),
                })
                .collect(),
        };
        assert!(valid_catalog(&catalog));
        assert!(has_default(&catalog.rows[0]));
        catalog.rows[2].visible = false;
        catalog.rows[0].generation = 4;
        assert!(!can_browse(&catalog.rows[2]));
        assert_eq!(
            reorder(&catalog, LibraryViewPreset::Artists, 1).unwrap(),
            vec![
                (LibraryViewPreset::Folders, 4),
                (LibraryViewPreset::Genres, 1),
                (LibraryViewPreset::Artists, 1),
                (LibraryViewPreset::Albums, 1)
            ]
        );
        assert!(reorder(&catalog, LibraryViewPreset::Folders, -1).is_none());
        catalog.rows[0].name = catalog.rows[2].name.clone();
        assert!(
            valid_catalog(&catalog),
            "a hidden name is not an active collision"
        );
        catalog.rows[2].visible = true;
        assert!(!valid_catalog(&catalog), "two visible names cannot collide");
    }

    #[test]
    fn structural_folder_recipe_requires_exact_marker_and_uses_folder_path() {
        let row = LibraryStockPreset {
            view: LibraryViewPreset::Folders,
            generation: 2,
            name: "My directory sort".into(),
            expressions: vec!["%folder_tree%".into(), "%title%".into()],
            visible: true,
            tree: LibraryStockTree::FolderTree,
        };
        assert!(has_folder_tree(&row.expressions));
        assert!(can_browse(&row));
        assert!(folder_tree(&row));
        assert!(valid_folder_levels(&row.expressions));
        assert!(valid_folder_levels(&["%folder_tree%".into()]));
        assert!(!valid_folder_levels(&[
            " %folder_tree%".into(),
            "%title%".into()
        ]));
        assert!(!valid_folder_levels(&[
            "%title%".into(),
            "%folder_tree%".into()
        ]));
        assert!(!valid_folder_levels(&[
            "%folder_tree%".into(),
            "$if2(%folder_tree%,%title%)".into()
        ]));
        assert!(!has_default(&row));
    }
}
