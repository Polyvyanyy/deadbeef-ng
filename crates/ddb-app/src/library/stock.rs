//! Durable overlays for the four shipped library query slots.
use super::{
    custom,
    folders::{FolderFormat, FolderPath},
    lock, MediaLibrary,
};
use ddb_core::{
    config::Preferences,
    tf::{ContextInput, Program},
    Player,
};
use ddb_gtk4::files::{
    LibraryFolderTrack, LibraryGroupKey, LibraryPresetKey, LibraryPresetNode,
    LibraryStockCatalog as UiCatalog, LibraryStockEdit as UiEdit, LibraryStockPreset as UiPreset,
    LibraryStockScope as Scope, LibraryStockTree as UiTree, LibraryViewPreset as View,
};
use ddb_medialib::{CustomKey, CustomPath, CustomPreset, CustomQuery, Library, MAX_CUSTOM_LEVELS};
use ddb_plugin_api::{Track, TrackKey};
use serde_json::{json, Value};
use std::{collections::HashSet, io, path::Path, sync::Arc};

const COMPONENT: &str = "medialib";
const CATALOG: &str = "stock_query_overlays";
const ACTIVE_VIEW: &str = "tree_preset";
const VERSION: u64 = 1;
const FOLDER_MARKER: &str = "%folder_tree%";
const FOLDER_DEFAULT_LEAF: &str = "[%tracknumber%. ]%title%";

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum Slot {
    Albums,
    Artists,
    Genres,
    Folders,
}

impl Slot {
    const DEFAULT_ORDER: [Self; 4] = [Self::Albums, Self::Artists, Self::Genres, Self::Folders];

    fn key(self) -> &'static str {
        match self {
            Self::Albums => "albums",
            Self::Artists => "artists",
            Self::Genres => "genres",
            Self::Folders => "folders",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Albums => "Albums",
            Self::Artists => "Artists",
            Self::Genres => "Genres",
            Self::Folders => "Folders",
        }
    }

    fn from_key(key: &str) -> io::Result<Self> {
        Self::DEFAULT_ORDER
            .into_iter()
            .find(|slot| slot.key() == key)
            .ok_or_else(malformed)
    }

    pub(super) fn from_view(view: View) -> Option<Self> {
        Some(match view {
            View::Albums => Self::Albums,
            View::Artists => Self::Artists,
            View::Genres => Self::Genres,
            View::Folders => Self::Folders,
            View::Custom(_) => return None,
        })
    }

    pub(super) fn view(self) -> View {
        match self {
            Self::Albums => View::Albums,
            Self::Artists => View::Artists,
            Self::Genres => View::Genres,
            Self::Folders => View::Folders,
        }
    }

    fn template(self) -> Vec<String> {
        // These are recipes for editing. An untouched preset keeps the native
        // indexed tree instead of being implicitly recompiled as a custom tree.
        let album = [
            "$if2(%album artist%,'<?>')",
            " - ['[Disc '%disc%'] ']",
            "$if2(%album%,'<?>')",
        ]
        .concat();
        let tracks = FOLDER_DEFAULT_LEAF.to_owned();
        match self {
            Self::Albums => vec![album, tracks],
            Self::Artists => vec!["$if2(%album artist%,'<?>')".into(), album, tracks],
            Self::Genres => vec!["$if2(%genre%,'<?>')".into(), album, tracks],
            Self::Folders => vec![
                FOLDER_MARKER.into(),
                ["[%album artist% - ]", "[%album% - ]", FOLDER_DEFAULT_LEAF].concat(),
            ],
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Recipe {
    NativeDefault(Slot),
    TitleFormat(Vec<String>),
    /// Folder components are structural. These expressions order tracks in
    /// each directory; only the final expression supplies the leaf caption.
    FolderTree(Vec<String>),
}

impl Recipe {
    fn checked(expressions: Vec<String>) -> io::Result<Self> {
        if expressions.is_empty() || expressions.len() > MAX_CUSTOM_LEVELS {
            return Err(invalid("Invalid library query level count"));
        }
        let folder = expressions
            .first()
            .is_some_and(|level| level == FOLDER_MARKER);
        let levels = &expressions[usize::from(folder)..];
        if levels
            .iter()
            .any(|level| level.to_ascii_lowercase().contains(FOLDER_MARKER))
        {
            return Err(invalid("Folder tree must be the exact first query level"));
        }
        if !levels.is_empty() {
            // Use the same bounded expression validation as the custom editor;
            // the fixed internal name is not a user-facing catalog entry.
            CustomPreset::new("Stock query validation", levels.to_vec())?;
        }
        let recipe = if folder {
            Self::FolderTree(levels.to_vec())
        } else {
            Self::TitleFormat(expressions)
        };
        recipe.programs()?;
        if let Self::FolderTree(levels) = &recipe {
            FolderFormat::compile(levels, FOLDER_DEFAULT_LEAF)?;
        }
        Ok(recipe)
    }

    pub(super) fn expressions(&self) -> Vec<String> {
        match self {
            Self::NativeDefault(slot) => slot.template(),
            Self::TitleFormat(levels) => levels.clone(),
            Self::FolderTree(levels) => std::iter::once(FOLDER_MARKER.to_owned())
                .chain(levels.iter().cloned())
                .collect(),
        }
    }

    pub(super) fn programs(&self) -> io::Result<Vec<Program>> {
        use ContextInput::*;
        let unavailable = [
            PlaylistName,
            RowIndex,
            ListTotal,
            Queue,
            PlaybackClock,
            PlaybackState,
            PlaybackBitrate,
            SelectionDuration,
        ];
        let levels: Vec<&str> = match self {
            Self::NativeDefault(_) => return Ok(Vec::new()),
            Self::TitleFormat(levels) => levels.iter().map(String::as_str).collect(),
            Self::FolderTree(levels) if levels.is_empty() => vec![FOLDER_DEFAULT_LEAF],
            Self::FolderTree(levels) => levels.iter().map(String::as_str).collect(),
        };
        levels
            .into_iter()
            .enumerate()
            .map(|(index, level)| {
                let prefix = |error| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("Library query level {}: {error}", index + 1),
                    )
                };
                let program = Program::compile(level).map_err(|error| prefix(error.to_string()))?;
                if let Some(finding) = program.diagnostics(&unavailable).findings.first() {
                    return Err(prefix(format!(
                        "unsupported or unavailable title formatting: {finding:?}"
                    )));
                }
                Ok(program)
            })
            .collect()
    }

    fn read(value: &Value) -> io::Result<Self> {
        match value.get("kind").and_then(Value::as_str) {
            Some("native") => value
                .get("source")
                .and_then(Value::as_str)
                .ok_or_else(malformed)
                .and_then(Slot::from_key)
                .map(Self::NativeDefault),
            Some("expressions") => {
                let levels = value
                    .get("levels")
                    .and_then(Value::as_array)
                    .filter(|levels| levels.len() <= MAX_CUSTOM_LEVELS)
                    .ok_or_else(malformed)?
                    .iter()
                    .map(|level| level.as_str().map(str::to_owned).ok_or_else(malformed))
                    .collect::<io::Result<Vec<_>>>()?;
                Self::checked(levels)
            }
            _ => Err(malformed()),
        }
    }

    fn write(&self) -> Value {
        match self {
            Self::NativeDefault(slot) => json!({"kind": "native", "source": slot.key()}),
            _ => json!({"kind": "expressions", "levels": self.expressions()}),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Row {
    pub(super) slot: Slot,
    pub(super) generation: u64,
    pub(super) name: String,
    pub(super) recipe: Recipe,
    pub(super) visible: bool,
}

impl Row {
    fn default_at(slot: Slot, generation: u64) -> Self {
        Self {
            slot,
            generation,
            name: slot.name().into(),
            recipe: Recipe::NativeDefault(slot),
            visible: true,
        }
    }

    fn read(value: &Value, revision: u64) -> io::Result<Self> {
        let slot = Slot::from_key(
            value
                .get("slot")
                .and_then(Value::as_str)
                .ok_or_else(malformed)?,
        )?;
        let generation = value
            .get("generation")
            .and_then(Value::as_u64)
            .filter(|&generation| (1..=revision).contains(&generation))
            .ok_or_else(malformed)?;
        let name = value
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(malformed)?;
        check_name(name)?;
        let recipe = Recipe::read(value.get("recipe").ok_or_else(malformed)?)?;
        let visible = value
            .get("visible")
            .and_then(Value::as_bool)
            .ok_or_else(malformed)?;
        Ok(Self {
            slot,
            generation,
            name: name.into(),
            recipe,
            visible,
        })
    }

    fn write(&self) -> Value {
        json!({
            "slot": self.slot.key(),
            "generation": self.generation,
            "name": self.name,
            "recipe": self.recipe.write(),
            "visible": self.visible,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Catalog {
    pub(super) revision: u64,
    rows: Vec<Row>,
}

pub(super) enum Edit {
    Replace {
        slot: Slot,
        generation: u64,
        name: String,
        expressions: Vec<String>,
    },
    Remove {
        slot: Slot,
        generation: u64,
    },
    RestoreDefault {
        slot: Slot,
        generation: u64,
    },
    Reorder {
        slots: Vec<Slot>,
    },
    ResetAll,
}

/// A duplicate is not a stored stock row. The caller must publish this
/// validated draft to the appropriate editable catalog using the same profile
/// transaction, or decline recipes that the destination cannot represent.
pub(super) struct Duplicate {
    pub(super) name: String,
    pub(super) recipe: Recipe,
}

impl Catalog {
    fn defaults_at(revision: u64) -> Self {
        Self {
            revision,
            rows: Slot::DEFAULT_ORDER
                .into_iter()
                .map(|slot| Row::default_at(slot, revision))
                .collect(),
        }
    }

    pub(super) fn load(prefs: &Preferences) -> io::Result<Self> {
        let Some(value) = prefs
            .components
            .get(COMPONENT)
            .and_then(|cfg| cfg.get(CATALOG))
        else {
            return Ok(Self::defaults_at(1));
        };
        if value.get("version").and_then(Value::as_u64) != Some(VERSION) {
            return Err(malformed());
        }
        let revision = value
            .get("revision")
            .and_then(Value::as_u64)
            .filter(|&revision| revision != 0)
            .ok_or_else(malformed)?;
        let rows = value
            .get("rows")
            .and_then(Value::as_array)
            .filter(|rows| rows.len() == Slot::DEFAULT_ORDER.len())
            .ok_or_else(malformed)?
            .iter()
            .map(|row| Row::read(row, revision))
            .collect::<io::Result<Vec<_>>>()?;
        Self::check_rows(&rows)?;
        Ok(Self { revision, rows })
    }

    pub(super) fn store(&self, prefs: &mut Preferences) {
        prefs.set(
            Some(COMPONENT),
            CATALOG,
            json!({
                "version": VERSION,
                "revision": self.revision,
                "rows": self.rows.iter().map(Row::write).collect::<Vec<_>>()
            }),
        );
    }

    pub(super) fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub(super) fn visible(&self, slot: Slot) -> Option<&Row> {
        self.rows.iter().find(|row| row.slot == slot && row.visible)
    }

    pub(super) fn duplicate(
        &self,
        revision: u64,
        slot: Slot,
        generation: u64,
        name: String,
    ) -> io::Result<Duplicate> {
        self.check_revision(revision)?;
        let row = &self.rows[self.exact(slot, generation)?];
        if !row.visible {
            return Err(stale());
        }
        check_name(&name)?;
        if self
            .rows
            .iter()
            .any(|row| row.visible && row.name.eq_ignore_ascii_case(&name))
        {
            return Err(invalid("Duplicate library query preset name"));
        }
        Ok(Duplicate {
            name,
            recipe: row.recipe.clone(),
        })
    }

    /// Returns a validated replacement but never modifies the current
    /// document itself. The caller commits selection fallback and the catalog
    /// together and checks the original document again immediately before save.
    pub(super) fn apply(&self, revision: u64, edit: Edit) -> io::Result<Option<Self>> {
        self.check_revision(revision)?;
        let mut next = self.clone();
        let index = match edit {
            Edit::Replace {
                slot,
                generation,
                name,
                expressions,
            } => {
                let index = self.exact(slot, generation)?;
                let row = &mut next.rows[index];
                if !row.visible {
                    return Err(stale());
                }
                check_name(&name)?;
                if row.recipe.expressions() != expressions {
                    row.recipe = Recipe::checked(expressions)?;
                }
                row.name = name;
                Some(index)
            }
            Edit::Remove { slot, generation } => {
                let index = self.exact(slot, generation)?;
                next.rows[index].visible = false;
                Some(index)
            }
            Edit::RestoreDefault { slot, generation } => {
                let index = self.exact(slot, generation)?;
                let row = &mut next.rows[index];
                // The old editor selects a per-row default by the currently
                // displayed name, not by origin. No matched name means there
                // is no individual default; resetting the catalog still works.
                let source = Slot::DEFAULT_ORDER
                    .into_iter()
                    .find(|source| source.name() == row.name)
                    .ok_or_else(|| invalid("This preset name has no shipped default"))?;
                row.recipe = Recipe::NativeDefault(source);
                row.visible = true;
                Some(index)
            }
            Edit::Reorder { slots } => {
                if slots.len() != self.rows.len()
                    || slots.iter().copied().collect::<HashSet<_>>().len() != self.rows.len()
                {
                    return Err(invalid("Stock preset order is not an exact permutation"));
                }
                next.rows = slots
                    .into_iter()
                    .map(|slot| {
                        self.rows
                            .iter()
                            .find(|row| row.slot == slot)
                            .cloned()
                            .ok_or_else(stale)
                    })
                    .collect::<io::Result<Vec<_>>>()?;
                None
            }
            Edit::ResetAll => {
                let mut reset = Self::defaults_at(revision);
                for original in &self.rows {
                    let row = reset
                        .rows
                        .iter_mut()
                        .find(|row| row.slot == original.slot)
                        .ok_or_else(stale)?;
                    row.generation = original.generation;
                }
                if reset == *self {
                    return Ok(None);
                }
                return Ok(Some(Self::defaults_at(next_revision(revision)?)));
            }
        };
        if next == *self {
            return Ok(None);
        }
        Self::check_rows(&next.rows)?;
        next.revision = next_revision(revision)?;
        if let Some(index) = index {
            next.rows[index].generation = next.revision;
        }
        Ok(Some(next))
    }

    fn check_revision(&self, revision: u64) -> io::Result<()> {
        if self.revision != revision {
            return Err(stale());
        }
        Ok(())
    }

    fn exact(&self, slot: Slot, generation: u64) -> io::Result<usize> {
        self.rows
            .iter()
            .position(|row| row.slot == slot && row.generation == generation)
            .ok_or_else(stale)
    }

    fn check_rows(rows: &[Row]) -> io::Result<()> {
        let mut slots = HashSet::new();
        let mut names = HashSet::new();
        if rows.iter().any(|row| !slots.insert(row.slot)) {
            return Err(malformed());
        }
        if rows
            .iter()
            .any(|row| row.visible && !names.insert(row.name.to_ascii_lowercase()))
        {
            return Err(invalid("Duplicate library query preset name"));
        }
        Ok(())
    }
}

fn next_revision(revision: u64) -> io::Result<u64> {
    revision
        .checked_add(1)
        .ok_or_else(|| invalid("Library preset revisions are exhausted"))
}

fn check_name(name: &str) -> io::Result<()> {
    if name.is_empty()
        || name.len() > 256
        || name.trim() != name
        || name.chars().any(char::is_control)
    {
        return Err(invalid("Invalid library query preset name"));
    }
    Ok(())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn malformed() -> io::Error {
    invalid("Invalid saved stock library query overlays")
}

fn stale() -> io::Error {
    io::Error::other("Stock library query presets changed; refresh them and try again")
}

/// Prefer Folders if present, then the first remaining stock row. An
/// independent valid custom preset can keep the chooser usable with no stock.
pub(super) fn fallback_view(prefs: &Preferences) -> Option<View> {
    let catalog = Catalog::load(prefs).ok()?;
    fallback(&catalog, prefs)
}

fn fallback(catalog: &Catalog, prefs: &Preferences) -> Option<View> {
    catalog
        .visible(Slot::Folders)
        .or_else(|| catalog.rows().iter().find(|row| row.visible))
        .map(|row| row.slot.view())
        .or_else(|| custom::first_custom_view(prefs))
}

pub(super) fn can_use_view(prefs: &Preferences, view: View) -> io::Result<()> {
    if let Some(slot) = Slot::from_view(view) {
        Catalog::load(prefs)?.visible(slot).ok_or_else(stale)?;
    }
    Ok(())
}

fn slot(view: View) -> io::Result<Slot> {
    Slot::from_view(view).ok_or_else(|| invalid("This is not a shipped library preset"))
}

fn unavailable_folder_duplicate() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "Folder-tree presets cannot be copied to the custom title-format catalog",
    )
}

fn ui_catalog(catalog: &Catalog) -> UiCatalog {
    UiCatalog {
        revision: catalog.revision,
        rows: catalog
            .rows()
            .iter()
            .map(|row| UiPreset {
                view: row.slot.view(),
                generation: row.generation,
                name: row.name.clone(),
                expressions: row.recipe.expressions(),
                visible: row.visible,
                tree: match &row.recipe {
                    Recipe::NativeDefault(source) => UiTree::Native(source.view()),
                    Recipe::TitleFormat(_) => UiTree::TitleFormat,
                    Recipe::FolderTree(_) => UiTree::FolderTree,
                },
            })
            .collect(),
    }
}

fn edit_prefs(path: &Path, revision: u64, edit: UiEdit) -> io::Result<UiCatalog> {
    let previous = Preferences::load(path)?;
    let saved = Catalog::load(&previous)?;
    saved.check_revision(revision)?;
    let edit = match edit {
        UiEdit::Replace {
            view,
            generation,
            name,
            expressions,
        } => Edit::Replace {
            slot: slot(view)?,
            generation,
            name,
            expressions,
        },
        UiEdit::Remove { view, generation } => Edit::Remove {
            slot: slot(view)?,
            generation,
        },
        UiEdit::RestoreDefault { view, generation } => Edit::RestoreDefault {
            slot: slot(view)?,
            generation,
        },
        UiEdit::Reorder { rows } => {
            if rows.len() != saved.rows().len() {
                return Err(stale());
            }
            let slots = rows
                .into_iter()
                .map(|(view, generation)| {
                    let slot = slot(view)?;
                    saved.exact(slot, generation)?;
                    Ok(slot)
                })
                .collect::<io::Result<Vec<_>>>()?;
            Edit::Reorder { slots }
        }
        UiEdit::Duplicate {
            view,
            generation,
            name,
        } => {
            let draft = saved.duplicate(revision, slot(view)?, generation, name)?;
            if matches!(
                draft.recipe,
                Recipe::FolderTree(_) | Recipe::NativeDefault(Slot::Folders)
            ) {
                return Err(unavailable_folder_duplicate());
            }
            let mut next = previous.clone();
            custom::append_custom_duplicate(&mut next, draft.name, draft.recipe.expressions())?;
            custom::save_checked(path, &previous, &next)?;
            return Ok(ui_catalog(&saved));
        }
        UiEdit::ResetAll => Edit::ResetAll,
    };
    let Some(next_catalog) = saved.apply(revision, edit)? else {
        return Ok(ui_catalog(&saved));
    };
    let names = custom::custom_names(&previous)?;
    if next_catalog.rows().iter().any(|row| {
        row.visible
            && names
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&row.name))
    }) {
        return Err(invalid("Duplicate library query preset name"));
    }
    let available = fallback(&next_catalog, &previous)
        .ok_or_else(|| invalid("Keep at least one visible library query preset"))?;
    let mut next = previous.clone();
    next_catalog.store(&mut next);
    if Slot::from_view(custom::parse_view(&previous))
        .is_some_and(|slot| next_catalog.visible(slot).is_none())
    {
        next.set(Some(COMPONENT), ACTIVE_VIEW, custom::view_value(available));
    }
    custom::save_checked(path, &previous, &next)?;
    Ok(ui_catalog(&next_catalog))
}

impl MediaLibrary {
    pub(crate) fn stock_catalog(&self) -> io::Result<UiCatalog> {
        let _guard = lock(&self.custom_access);
        Catalog::load(&Preferences::load(&self.paths.preferences)?)
            .map(|catalog| ui_catalog(&catalog))
    }

    pub(crate) fn edit_stock_catalog(&self, revision: u64, edit: UiEdit) -> io::Result<UiCatalog> {
        let _guard = lock(&self.custom_access);
        edit_prefs(&self.paths.preferences, revision, edit)
    }

    /// Old default-only callers did not publish a generation. They may use
    /// an unchanged native recipe, but cannot replay rows after edit or reset.
    pub(crate) fn check_unscoped_stock(&self, view: View) -> io::Result<()> {
        if let Some(slot) = Slot::from_view(view) {
            let row = self.stock_row(Scope {
                view,
                generation: 1,
            })?;
            if row.recipe != Recipe::NativeDefault(slot) {
                return Err(stale());
            }
        }
        Ok(())
    }

    fn load_stock_row(&self, scope: Scope) -> io::Result<Row> {
        let prefs = Preferences::load(&self.paths.preferences)?;
        let catalog = Catalog::load(&prefs)?;
        catalog
            .visible(slot(scope.view)?)
            .filter(|row| row.generation == scope.generation)
            .cloned()
            .ok_or_else(stale)
    }

    fn stock_row(&self, scope: Scope) -> io::Result<Row> {
        let _guard = lock(&self.custom_access);
        self.load_stock_row(scope)
    }

    fn with_stock_row<T>(&self, row: &Row, run: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let _guard = lock(&self.custom_access);
        let scope = Scope {
            view: row.slot.view(),
            generation: row.generation,
        };
        if self.load_stock_row(scope)? != *row {
            return Err(stale());
        }
        run()
    }

    fn stock_tree_query(
        &self,
        index: &Arc<Library>,
        row: &Row,
        filter: &str,
    ) -> io::Result<Arc<CustomQuery>> {
        let Recipe::TitleFormat(levels) = &row.recipe else {
            return Err(invalid("This library preset has no title-format tree"));
        };
        let definition = CustomPreset::new("Shipped library overlay", levels.clone())?;
        let key = custom::QueryOwner::Stock(row.slot);
        if let Some(query) =
            self.cached_custom_tree(index, key, row.generation, &definition, filter)
        {
            return Ok(query);
        }
        let programs = row.recipe.programs()?;
        let query = Arc::new(index.query_custom(&definition, filter, |level, track| {
            custom::render_level(&programs, level, track)
        })?);
        self.with_current_index(index, || {
            self.with_stock_row(row, || {
                self.remember_custom_tree(index, key, row.generation, query.clone());
                Ok(())
            })
        })?;
        Ok(query)
    }

    pub(crate) fn stock_children(
        &self,
        scope: Scope,
        filter: &str,
        parent: Option<LibraryPresetKey>,
        revision: Option<u64>,
        offset: usize,
    ) -> io::Result<(u64, Vec<LibraryPresetNode>)> {
        let row = self.stock_row(scope)?;
        let index = self.index();
        if revision.is_some_and(|expected| expected != index.revision()) {
            return Err(super::presets::library_changed());
        }
        let result = match &row.recipe {
            Recipe::NativeDefault(Slot::Folders) | Recipe::FolderTree(_) => {
                return Err(invalid("Browse this preset as a directory tree"));
            }
            Recipe::NativeDefault(source) => self.preset_children(
                source.view(),
                filter,
                parent,
                Some(index.revision()),
                offset,
            )?,
            Recipe::TitleFormat(_) => {
                let path = match parent {
                    None => CustomPath::root(),
                    Some(key) => match custom::decode_key(key)? {
                        (generation, CustomKey::Branch(path)) if generation == row.generation => {
                            path
                        }
                        _ => return Err(stale()),
                    },
                };
                let query = self.stock_tree_query(&index, &row, filter)?;
                (
                    query.scope().revision(),
                    custom::tree_nodes(&query, &path, offset, row.generation)?,
                )
            }
        };
        self.with_current_index(&index, || self.with_stock_row(&row, || Ok(result)))
    }

    pub(crate) fn stock_folder_tracks(
        &self,
        scope: Scope,
        root: &Path,
        path: &Path,
        filter: &str,
        revision: u64,
        offset: usize,
    ) -> io::Result<(u64, Vec<LibraryFolderTrack>)> {
        let row = self.stock_row(scope)?;
        match &row.recipe {
            Recipe::NativeDefault(Slot::Folders) => {
                let result = self.folder_tracks(root, path, filter, revision, offset)?;
                self.with_stock_row(&row, || Ok(result))
            }
            Recipe::FolderTree(levels) => {
                let index = self.index();
                if revision != index.revision() {
                    return Err(super::presets::library_changed());
                }
                let format = FolderFormat::compile(levels, FOLDER_DEFAULT_LEAF)?;
                let folder = FolderPath { root, path, filter };
                let tracks = self.formatted_folder_tracks(&index, folder, &format, offset)?;
                self.with_folder_scope(folder, || {
                    self.with_current_index(&index, || {
                        self.with_stock_row(&row, || Ok((revision, tracks)))
                    })
                })
            }
            _ => Err(invalid("This preset does not show a directory tree")),
        }
    }

    pub(super) fn select_stock(
        &self,
        player: &Player,
        index: &Arc<Library>,
        scope: Scope,
        node: LibraryGroupKey,
        filter: &str,
        play: bool,
    ) -> io::Result<()> {
        let row = self.stock_row(scope)?;
        let tracks: Vec<Arc<Track>> = match (&row.recipe, node) {
            (Recipe::TitleFormat(_), LibraryGroupKey::Preset { view, node })
                if view == scope.view =>
            {
                let (generation, key) = custom::decode_key(node)?;
                if generation != row.generation
                    || matches!(&key, CustomKey::Branch(path) if path.parts().is_empty())
                {
                    return Err(stale());
                }
                let query = self.stock_tree_query(index, &row, filter)?;
                query.selection(query.scope(), &key)?
            }
            (Recipe::FolderTree(_), LibraryGroupKey::Folder { root, path }) => {
                return self.select_stock_formatted_folder(
                    player,
                    index,
                    &row,
                    FolderPath {
                        root: &root,
                        path: &path,
                        filter,
                    },
                    None,
                    play,
                );
            }
            (Recipe::FolderTree(_), LibraryGroupKey::FolderTrack { root, path, track }) => {
                return self.select_stock_formatted_folder(
                    player,
                    index,
                    &row,
                    FolderPath {
                        root: &root,
                        path: &path,
                        filter,
                    },
                    Some(&track),
                    play,
                );
            }
            (Recipe::NativeDefault(Slot::Folders), LibraryGroupKey::Folder { root, path }) => {
                self.select_folder(index, &root, &path, filter)?
            }
            (
                Recipe::NativeDefault(Slot::Folders),
                LibraryGroupKey::FolderTrack { root, path, track },
            ) => self.select_folder_track(index, &root, &path, filter, &track)?,
            (Recipe::NativeDefault(source), LibraryGroupKey::Preset { view, node })
                if view == scope.view =>
            {
                self.select_tree_preset(index, source.view(), filter, node)?
            }
            _ => return Err(invalid("This row is not part of the selected stock recipe")),
        };
        self.with_current_index(index, || {
            self.with_stock_row(&row, || self.publish_selection(player, tracks, play))
        })
    }

    fn select_stock_formatted_folder(
        &self,
        player: &Player,
        index: &Arc<Library>,
        row: &Row,
        folder: FolderPath<'_>,
        track: Option<&TrackKey>,
        play: bool,
    ) -> io::Result<()> {
        let Recipe::FolderTree(levels) = &row.recipe else {
            return Err(invalid(
                "This preset does not show an edited directory tree",
            ));
        };
        let format = FolderFormat::compile(levels, FOLDER_DEFAULT_LEAF)?;
        let tracks = match track {
            Some(track) => self.select_formatted_leaf(index, folder, &format, track)?,
            None => self.select_formatted_folder(index, folder, &format)?,
        };
        self.with_folder_scope(folder, || {
            self.with_current_index(index, || {
                self.with_stock_row(row, || self.publish_selection(player, tracks, play))
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(catalog: &Catalog, edit: Edit) -> io::Result<Catalog> {
        catalog
            .apply(catalog.revision, edit)?
            .ok_or_else(|| io::Error::other("fixture expected a change"))
    }

    #[test]
    fn stock_overlay_orders_edits_and_resets_without_touching_the_custom_catalog() -> io::Result<()>
    {
        let mut prefs = Preferences::default();
        let custom = json!({"version": 1, "next_id": 77, "presets": []});
        prefs.set(Some(COMPONENT), "custom_query_presets", custom.clone());
        let catalog = Catalog::load(&prefs)?;
        assert_eq!(
            catalog
                .rows()
                .iter()
                .map(|row| row.slot)
                .collect::<Vec<_>>(),
            Slot::DEFAULT_ORDER
        );
        let edited = set(
            &catalog,
            Edit::Replace {
                slot: Slot::Artists,
                generation: 1,
                name: "Contributors".into(),
                expressions: vec!["%artist%".into(), "%title%".into()],
            },
        )?;
        assert_eq!(edited.visible(Slot::Artists).unwrap().generation, 2);
        let duplicate = edited.duplicate(2, Slot::Artists, 2, "People copy".into())?;
        assert_eq!(duplicate.name, "People copy");
        assert_eq!(
            duplicate.recipe,
            Recipe::TitleFormat(vec!["%artist%".into(), "%title%".into()])
        );
        assert!(edited.apply(1, Edit::ResetAll).is_err());
        assert!(edited
            .apply(
                2,
                Edit::RestoreDefault {
                    slot: Slot::Artists,
                    generation: 2
                }
            )
            .is_err());
        let removed = set(
            &edited,
            Edit::Remove {
                slot: Slot::Albums,
                generation: 1,
            },
        )?;
        assert!(removed.visible(Slot::Albums).is_none());
        let reordered = set(
            &removed,
            Edit::Reorder {
                slots: vec![Slot::Folders, Slot::Genres, Slot::Artists, Slot::Albums],
            },
        )?;
        assert_eq!(reordered.rows()[0].slot.view(), View::Folders);
        assert_eq!(Slot::from_view(View::Artists), Some(Slot::Artists));
        assert_eq!(reordered.visible(Slot::Artists).unwrap().generation, 2);
        reordered.store(&mut prefs);
        assert_eq!(Catalog::load(&prefs)?, reordered);
        let reset = set(&reordered, Edit::ResetAll)?;
        assert_eq!(reset, Catalog::defaults_at(5));
        assert!(reset.apply(5, Edit::ResetAll)?.is_none());
        assert!(reset
            .duplicate(5, Slot::Artists, 2, "Stale".into())
            .is_err());
        reset.store(&mut prefs);
        assert_eq!(prefs.components[COMPONENT]["custom_query_presets"], custom);
        assert_eq!(Catalog::load(&prefs)?, reset);
        Ok(())
    }

    #[test]
    fn stock_profile_changes_and_active_fallback_publish_together() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let path = scratch.path().join("preferences.json");
        let mut prefs = Preferences::default();
        prefs.set(Some(COMPONENT), ACTIVE_VIEW, "artists".into());
        prefs.set(Some(COMPONENT), "other", true.into());
        prefs.save(&path)?;

        let result = edit_prefs(
            &path,
            1,
            UiEdit::Replace {
                view: View::Artists,
                generation: 1,
                name: "People".into(),
                expressions: vec!["%artist%".into(), "%title%".into()],
            },
        )?;
        assert_eq!(result.revision, 2);
        assert_eq!(result.rows[1].tree, UiTree::TitleFormat);
        assert_eq!(
            custom::parse_view(&Preferences::load(&path)?),
            View::Artists
        );

        edit_prefs(
            &path,
            2,
            UiEdit::Duplicate {
                view: View::Artists,
                generation: 2,
                name: "People copy".into(),
            },
        )?;
        let saved = Preferences::load(&path)?;
        assert_eq!(custom::custom_names(&saved)?, ["People copy"]);
        let before = std::fs::read(&path)?;
        for bad in [
            UiEdit::Remove {
                view: View::Artists,
                generation: 1,
            },
            UiEdit::Replace {
                view: View::Genres,
                generation: 1,
                name: "People copy".into(),
                expressions: vec!["%genre%".into(), "%title%".into()],
            },
            UiEdit::Replace {
                view: View::Folders,
                generation: 1,
                name: "Folders".into(),
                expressions: vec![FOLDER_MARKER.into(), "$unsupported_library_expr()".into()],
            },
        ] {
            assert!(edit_prefs(&path, 2, bad).is_err());
            assert_eq!(std::fs::read(&path)?, before);
        }
        for (revision, view, generation) in [
            (2, View::Artists, 2),
            (3, View::Folders, 1),
            (4, View::Albums, 1),
            (5, View::Genres, 1),
        ] {
            edit_prefs(&path, revision, UiEdit::Remove { view, generation })?;
            let saved = Preferences::load(&path)?;
            assert_eq!(Catalog::load(&saved)?.revision, revision + 1);
            assert_eq!(Some(custom::parse_view(&saved)), fallback_view(&saved));
        }
        let saved = Preferences::load(&path)?;
        assert_eq!(custom::parse_view(&saved), View::Custom(1));
        assert_eq!(saved.components[COMPONENT]["other"], Value::Bool(true));
        edit_prefs(&path, 6, UiEdit::ResetAll)?;
        let saved = Preferences::load(&path)?;
        assert_eq!(Catalog::load(&saved)?, Catalog::defaults_at(7));
        assert_eq!(custom::parse_view(&saved), View::Custom(1));
        assert_eq!(custom::custom_names(&saved)?, ["People copy"]);
        Ok(())
    }

    #[test]
    fn stock_editor_separates_structural_folders_from_title_format_and_checks_exact_default(
    ) -> io::Result<()> {
        for slot in Slot::DEFAULT_ORDER {
            Recipe::checked(slot.template())?;
        }
        let marker = FOLDER_MARKER.to_owned();
        let title = "%title%".to_owned();
        let album = "%album%".to_owned();
        for broken in [
            vec![title.clone(), marker.clone()],
            vec![" %folder_tree%".into(), title.clone()],
            vec![marker.clone(), "$unsupported_library_expr()".into()],
        ] {
            assert!(Recipe::checked(broken).is_err());
        }
        assert_eq!(Recipe::checked(vec![marker.clone()])?.programs()?.len(), 1);
        let recipe = Recipe::checked(vec![marker.clone(), album.clone(), title.clone()])?;
        assert_eq!(recipe, Recipe::FolderTree(vec![album, title.clone()]));
        assert_eq!(recipe.programs()?.len(), 2);
        let initial = Catalog::defaults_at(1);
        let edited = set(
            &initial,
            Edit::Replace {
                slot: Slot::Folders,
                generation: 1,
                name: "Folders".into(),
                expressions: vec![marker, title],
            },
        )?;
        let restored = set(
            &edited,
            Edit::RestoreDefault {
                slot: Slot::Folders,
                generation: 2,
            },
        )?;
        assert_eq!(
            restored.visible(Slot::Folders).unwrap().recipe,
            Recipe::NativeDefault(Slot::Folders)
        );
        assert_eq!(restored.visible(Slot::Folders).unwrap().generation, 3);
        let max = Catalog::defaults_at(u64::MAX);
        assert!(max
            .apply(
                u64::MAX,
                Edit::Remove {
                    slot: Slot::Genres,
                    generation: u64::MAX
                }
            )
            .is_err());
        Ok(())
    }
}
