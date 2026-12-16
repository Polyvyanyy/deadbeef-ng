//! Profile persistence and exact request scopes for custom library trees.
mod recipe;

use super::{folders::FolderPath, lock, stock, MediaLibrary};
use ddb_core::{
    config::Preferences,
    tf::{Context, ContextInput, Program},
    Player,
};
use ddb_gtk4::files::{
    LibraryCustomEdit as Edit, LibraryCustomFolderScope as Scope, LibraryCustomPreset as UiPreset,
    LibraryCustomTree as UiTree, LibraryFolderTrack, LibraryGroupKey, LibraryPresetKey as UiKey,
    LibraryPresetNode as UiNode, LibraryViewPreset as View,
};
use ddb_medialib::{
    CustomKey, CustomPath, CustomPreset, CustomQuery, Library, MAX_CUSTOM_PAGE, MAX_CUSTOM_PRESETS,
};
use ddb_plugin_api::{Track, TrackKey};
use recipe::{FolderPlan, Recipe, ORDINARY_VERSION, STRUCTURAL_VERSION};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    io,
    path::Path,
    sync::{Arc, Weak},
};

const COMPONENT: &str = "medialib";
const CATALOG: &str = "custom_query_presets";
const VIEW: &str = "tree_preset";

#[derive(Clone)]
pub(super) struct Record {
    id: u64,
    generation: u64,
    name: String,
    recipe: Recipe,
}

impl Record {
    fn new(id: u64, generation: u64, name: String, recipe: Recipe) -> io::Result<Self> {
        if id == 0 || generation == 0 {
            return Err(invalid("Invalid library query preset identity"));
        }
        Ok(Self {
            id,
            generation,
            name,
            recipe,
        })
    }

    fn ui(&self) -> UiPreset {
        UiPreset {
            id: self.id,
            generation: self.generation,
            name: self.name.clone(),
            expressions: self.recipe.expressions(),
            tree: if self.recipe.wire_kind().is_some() {
                UiTree::FolderTree
            } else {
                UiTree::TitleFormat
            },
        }
    }

    fn wire(&self) -> Value {
        let mut row = json!({
            "id": self.id,
            "generation": self.generation,
            "name": self.name,
        });
        if let Some(kind) = self.recipe.wire_kind() {
            row["kind"] = kind.into();
        }
        if !matches!(self.recipe, Recipe::NativeFolder) {
            row["expressions"] = self.recipe.expressions().into();
        }
        row
    }

    fn same_definition(&self, expected: &Self) -> bool {
        self.name == expected.name
            && self.recipe.wire_kind() == expected.recipe.wire_kind()
            && self.recipe.expressions() == expected.recipe.expressions()
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum QueryOwner {
    Custom(u64),
    Stock(stock::Slot),
}

pub(super) struct CustomCache {
    index: Weak<Library>,
    owner: QueryOwner,
    generation: u64,
    query: Arc<CustomQuery>,
}

struct Catalog {
    version: u64,
    next_id: u64,
    rows: Vec<Record>,
}

impl Catalog {
    fn load(prefs: &Preferences) -> io::Result<Self> {
        let Some(value) = item(prefs, CATALOG) else {
            return Ok(Self {
                version: ORDINARY_VERSION,
                next_id: 1,
                rows: Vec::new(),
            });
        };
        let malformed = || invalid("Invalid saved library query presets");
        let version = value
            .get("version")
            .and_then(Value::as_u64)
            .filter(|&version| version == ORDINARY_VERSION || version == STRUCTURAL_VERSION)
            .ok_or_else(malformed)?;
        let next_id = value
            .get("next_id")
            .and_then(Value::as_u64)
            .filter(|&id| id != 0)
            .ok_or_else(malformed)?;
        let rows = value
            .get("presets")
            .and_then(Value::as_array)
            .filter(|rows| rows.len() <= MAX_CUSTOM_PRESETS)
            .ok_or_else(malformed)?;
        let mut ids = HashSet::new();
        let rows = rows
            .iter()
            .map(|row| {
                let id = row
                    .get("id")
                    .and_then(Value::as_u64)
                    .filter(|&id| id < next_id && ids.insert(id))
                    .ok_or_else(malformed)?;
                let generation = row
                    .get("generation")
                    .and_then(Value::as_u64)
                    .ok_or_else(malformed)?;
                let name = row
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(malformed)?;
                let recipe = Recipe::load(name, row, version)?;
                Record::new(id, generation, name.into(), recipe)
            })
            .collect::<io::Result<Vec<_>>>()?;
        Self::check_definitions(&rows)?;
        Ok(Self {
            version,
            next_id,
            rows,
        })
    }

    fn check_definitions(rows: &[Record]) -> io::Result<()> {
        let mut names = HashSet::new();
        if rows
            .iter()
            .any(|row| !names.insert(row.name.to_ascii_lowercase()))
        {
            return Err(invalid("Duplicate library query preset name"));
        }
        Ok(())
    }

    fn inventory(&self) -> Vec<UiPreset> {
        self.rows.iter().map(Record::ui).collect()
    }

    fn get(&self, id: u64) -> io::Result<&Record> {
        self.rows.iter().find(|row| row.id == id).ok_or_else(stale)
    }

    fn exact(&self, id: u64, generation: u64) -> io::Result<usize> {
        self.rows
            .iter()
            .position(|row| row.id == id && row.generation == generation)
            .ok_or_else(stale)
    }

    fn append(&mut self, name: String, recipe: Recipe) -> io::Result<()> {
        if self.rows.len() >= MAX_CUSTOM_PRESETS {
            return Err(invalid("Too many custom library query presets"));
        }
        let next = self
            .next_id
            .checked_add(1)
            .ok_or_else(|| invalid("Library query preset identifiers are exhausted"))?;
        self.promote(&recipe);
        self.rows.push(Record::new(self.next_id, 1, name, recipe)?);
        self.next_id = next;
        Ok(())
    }

    fn promote(&mut self, recipe: &Recipe) {
        if recipe.wire_kind().is_some() {
            self.version = STRUCTURAL_VERSION;
        }
    }

    fn apply(&mut self, edit: Edit) -> io::Result<bool> {
        match edit {
            Edit::Add { name, expressions } => {
                let recipe = Recipe::from_editor(&name, expressions)?;
                self.append(name, recipe)?;
            }
            Edit::Replace {
                id,
                generation,
                name,
                expressions,
            } => {
                let index = self.exact(id, generation)?;
                let original = &self.rows[index];
                let same_recipe = original.recipe.expressions() == expressions;
                if original.name == name && same_recipe {
                    return Ok(false);
                }
                let next = generation
                    .checked_add(1)
                    .ok_or_else(|| invalid("Library query preset generation is exhausted"))?;
                let recipe = if same_recipe {
                    original.recipe.renamed(&name)?
                } else {
                    Recipe::from_editor(&name, expressions)?
                };
                self.promote(&recipe);
                self.rows[index] = Record::new(id, next, name, recipe)?;
            }
            Edit::Copy {
                id,
                generation,
                name,
            } => {
                let index = self.exact(id, generation)?;
                let recipe = self.rows[index].recipe.renamed(&name)?;
                self.append(name, recipe)?;
            }
            Edit::Remove { id, generation } => {
                let index = self.exact(id, generation)?;
                self.rows.remove(index);
            }
            Edit::Reset { expected } => {
                if expected.len() > MAX_CUSTOM_PRESETS
                    || !self
                        .rows
                        .iter()
                        .map(|row| (row.id, row.generation))
                        .eq(expected)
                {
                    return Err(stale());
                }
                if self.rows.is_empty() {
                    return Ok(false);
                }
                self.rows.clear();
            }
        }
        Self::check_definitions(&self.rows)?;
        Ok(true)
    }

    fn store(&self, prefs: &mut Preferences) -> io::Result<()> {
        prefs.set(
            Some(COMPONENT),
            CATALOG,
            json!({
                "version": self.version,
                "next_id": self.next_id,
                "presets": self.rows.iter().map(Record::wire).collect::<Vec<_>>(),
            }),
        );
        if let View::Custom(id) = parse_view(prefs) {
            if self.get(id).is_err() {
                let view = stock::fallback_view(prefs)
                    .ok_or_else(|| invalid("Keep at least one visible library query preset"))?;
                prefs.set(Some(COMPONENT), VIEW, view_value(view));
            }
        }
        Ok(())
    }
}

fn compile(definition: &CustomPreset) -> io::Result<Vec<Program>> {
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
    definition
        .expressions()
        .iter()
        .enumerate()
        .map(|(level, expression)| {
            let prefix = |error| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Library query level {}: {error}", level + 1),
                )
            };
            let program =
                Program::compile(expression).map_err(|error| prefix(error.to_string()))?;
            if let Some(finding) = program.diagnostics(&unavailable).findings.first() {
                return Err(prefix(format!(
                    "unsupported or unavailable title formatting: {finding:?}"
                )));
            }
            Ok(program)
        })
        .collect()
}

fn item<'a>(prefs: &'a Preferences, key: &str) -> Option<&'a Value> {
    prefs.components.get(COMPONENT)?.get(key)
}

pub(super) fn parse_view(prefs: &Preferences) -> View {
    match item(prefs, VIEW) {
        Some(value) => match value.as_str() {
            Some("artists") => View::Artists,
            Some("genres") => View::Genres,
            Some("albums") => View::Albums,
            _ => value
                .get("custom")
                .and_then(Value::as_u64)
                .filter(|&id| id != 0)
                .map_or(View::Folders, View::Custom),
        },
        None => View::Folders,
    }
}

pub(super) fn view_value(view: View) -> Value {
    match view {
        View::Folders => "folders".into(),
        View::Artists => "artists".into(),
        View::Genres => "genres".into(),
        View::Albums => "albums".into(),
        View::Custom(id) => json!({"custom": id}),
    }
}

fn usable_view(prefs: &Preferences) -> View {
    let view = parse_view(prefs);
    let usable = match view {
        View::Custom(id) => Catalog::load(prefs).is_ok_and(|catalog| catalog.get(id).is_ok()),
        _ => stock::can_use_view(prefs, view).is_ok(),
    };
    if usable {
        view
    } else {
        stock::fallback_view(prefs).unwrap_or(View::Folders)
    }
}

pub(super) fn save_checked(
    path: &Path,
    previous: &Preferences,
    next: &Preferences,
) -> io::Result<()> {
    // Serialized App requests share one preferences update. Also refuse an
    // observed outside change; an atomic save is not an external writer CAS.
    if Preferences::load(path)? != *previous {
        return Err(stale());
    }
    next.save(path)
}

fn save_view(path: &Path, view: View) -> io::Result<View> {
    let previous = Preferences::load(path)?;
    if let View::Custom(id) = view {
        Catalog::load(&previous)?.get(id)?;
    } else {
        stock::can_use_view(&previous, view)?;
    }
    let value = view_value(view);
    if item(&previous, VIEW) != Some(&value) {
        let mut next = previous.clone();
        next.set(Some(COMPONENT), VIEW, value);
        save_checked(path, &previous, &next)?;
    }
    Ok(view)
}

fn edit_catalog(path: &Path, edit: Edit) -> io::Result<Vec<UiPreset>> {
    let previous = Preferences::load(path)?;
    let mut catalog = Catalog::load(&previous)?;
    if catalog.apply(edit)? {
        let mut next = previous.clone();
        check_stock_names(&previous, &catalog)?;
        catalog.store(&mut next)?;
        save_checked(path, &previous, &next)?;
    }
    Ok(catalog.inventory())
}

pub(super) fn custom_names(prefs: &Preferences) -> io::Result<Vec<String>> {
    Ok(Catalog::load(prefs)?
        .rows
        .into_iter()
        .map(|row| row.name)
        .collect())
}

pub(super) fn first_custom_view(prefs: &Preferences) -> Option<View> {
    Catalog::load(prefs)
        .ok()?
        .rows
        .first()
        .map(|row| View::Custom(row.id))
}

fn check_stock_names(prefs: &Preferences, catalog: &Catalog) -> io::Result<()> {
    let stock = stock::Catalog::load(prefs)?;
    if catalog.rows.iter().any(|row| {
        stock
            .rows()
            .iter()
            .any(|stock| stock.visible && stock.name.eq_ignore_ascii_case(&row.name))
    }) {
        return Err(invalid("Duplicate library query preset name"));
    }
    Ok(())
}

pub(super) fn append_custom_duplicate(
    prefs: &mut Preferences,
    name: String,
    stock_recipe: &stock::Recipe,
) -> io::Result<()> {
    let mut catalog = Catalog::load(prefs)?;
    let recipe = Recipe::from_stock(&name, stock_recipe)?;
    catalog.append(name, recipe)?;
    Catalog::check_definitions(&catalog.rows)?;
    check_stock_names(prefs, &catalog)?;
    catalog.store(prefs)
}

pub(super) fn render_level(
    programs: &[Program],
    level: usize,
    track: &Track,
) -> io::Result<Option<String>> {
    let program = programs
        .get(level)
        .ok_or_else(|| invalid("Missing library query title-format level"))?;
    let text = program
        .render(&Context {
            track: Some(track),
            ..Context::default()
        })?
        .text;
    Ok((!text.is_empty()).then_some(text))
}

impl MediaLibrary {
    pub(super) fn load_library_view(&self) -> io::Result<View> {
        let _guard = lock(&self.custom_access);
        Preferences::load(&self.paths.preferences).map(|prefs| usable_view(&prefs))
    }

    pub(super) fn save_library_view(&self, view: View) -> io::Result<View> {
        let _guard = lock(&self.custom_access);
        save_view(&self.paths.preferences, view)
    }

    pub(crate) fn custom_presets(&self) -> io::Result<Vec<UiPreset>> {
        let _guard = lock(&self.custom_access);
        Ok(Catalog::load(&Preferences::load(&self.paths.preferences)?)?.inventory())
    }

    pub(crate) fn edit_custom_presets(&self, edit: Edit) -> io::Result<Vec<UiPreset>> {
        let _guard = lock(&self.custom_access);
        edit_catalog(&self.paths.preferences, edit)
    }

    fn custom_record(&self, id: u64, generation: Option<u64>) -> io::Result<Record> {
        let catalog = Catalog::load(&Preferences::load(&self.paths.preferences)?)?;
        let record = catalog.get(id)?;
        if generation.is_some_and(|expected| expected != record.generation) {
            return Err(stale());
        }
        Ok(record.clone())
    }

    pub(super) fn with_custom_record<T>(
        &self,
        expected: &Record,
        run: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        let _guard = lock(&self.custom_access);
        let record = self.custom_record(expected.id, Some(expected.generation))?;
        if !record.same_definition(expected) {
            return Err(stale());
        }
        run()
    }

    fn custom_query(
        &self,
        index: &Arc<Library>,
        id: u64,
        generation: Option<u64>,
        filter: &str,
    ) -> io::Result<(Record, Arc<CustomQuery>)> {
        let record = {
            let _guard = lock(&self.custom_access);
            self.custom_record(id, generation)?
        };
        let owner = QueryOwner::Custom(record.id);
        let (definition, programs) = record.recipe.title_plan()?;
        if let Some(query) =
            self.cached_custom_tree(index, owner, record.generation, definition, filter)
        {
            return Ok((record, query));
        }
        let query = Arc::new(index.query_custom(definition, filter, |ix, track| {
            render_level(programs, ix, track)
        })?);
        self.with_current_index(index, || {
            self.with_custom_record(&record, || {
                self.remember_custom_tree(index, owner, record.generation, query.clone());
                Ok(())
            })
        })?;
        Ok((record, query))
    }

    pub(super) fn cached_custom_tree(
        &self,
        index: &Arc<Library>,
        owner: QueryOwner,
        generation: u64,
        definition: &CustomPreset,
        filter: &str,
    ) -> Option<Arc<CustomQuery>> {
        let weak = Arc::downgrade(index);
        lock(&self.custom_query)
            .as_ref()
            .filter(|cache| {
                Weak::ptr_eq(&cache.index, &weak)
                    && cache.owner == owner
                    && cache.generation == generation
                    && cache.query.scope().preset() == definition
                    && cache.query.scope().filter() == filter
            })
            .map(|cached| cached.query.clone())
    }

    pub(super) fn remember_custom_tree(
        &self,
        index: &Arc<Library>,
        owner: QueryOwner,
        generation: u64,
        query: Arc<CustomQuery>,
    ) {
        *lock(&self.custom_query) = Some(CustomCache {
            index: Arc::downgrade(index),
            owner,
            generation,
            query,
        });
    }

    fn custom_folder_record(&self, scope: Scope) -> io::Result<Record> {
        let _guard = lock(&self.custom_access);
        let record = self.custom_record(scope.id, Some(scope.generation))?;
        record.recipe.folder_plan()?;
        Ok(record)
    }

    pub(crate) fn custom_folder_tracks(
        &self,
        scope: Scope,
        root: &Path,
        path: &Path,
        filter: &str,
        revision: u64,
        offset: usize,
    ) -> io::Result<(u64, Vec<LibraryFolderTrack>)> {
        let record = self.custom_folder_record(scope)?;
        let index = self.ready_index()?;
        if index.revision() != revision {
            return Err(super::presets::library_changed());
        }
        let folder = FolderPath { root, path, filter };
        let tracks = match record.recipe.folder_plan()? {
            FolderPlan::Native => self.folder_tracks(root, path, filter, revision, offset)?.1,
            FolderPlan::Formatted(format) => {
                self.formatted_folder_tracks(&index, folder, format, offset)?
            }
        };
        self.with_folder_scope(folder, || {
            self.with_current_index(&index, || {
                self.with_custom_record(&record, || Ok((revision, tracks)))
            })
        })
    }

    pub(super) fn select_custom_folder(
        &self,
        player: &Player,
        index: &Arc<Library>,
        scope: Scope,
        node: LibraryGroupKey,
        filter: &str,
        play: bool,
    ) -> io::Result<()> {
        let record = self.custom_folder_record(scope)?;
        let (root, path, track): (_, _, Option<TrackKey>) = match node {
            LibraryGroupKey::Folder { root, path } => (root, path, None),
            LibraryGroupKey::FolderTrack { root, path, track } => (root, path, Some(track)),
            _ => return Err(invalid("This row is not part of the custom folder recipe")),
        };
        let folder = FolderPath {
            root: &root,
            path: &path,
            filter,
        };
        let tracks = match (record.recipe.folder_plan()?, track) {
            (FolderPlan::Native, None) => self.select_folder(index, &root, &path, filter)?,
            (FolderPlan::Native, Some(track)) => {
                self.select_folder_track(index, &root, &path, filter, &track)?
            }
            (FolderPlan::Formatted(format), None) => {
                self.select_formatted_folder(index, folder, format)?
            }
            (FolderPlan::Formatted(format), Some(track)) => {
                self.select_formatted_leaf(index, folder, format, &track)?
            }
        };
        self.with_folder_scope(folder, || {
            self.with_current_index(index, || {
                self.with_custom_record(&record, || self.publish_selection(player, tracks, play))
            })
        })
    }

    pub(super) fn custom_children(
        &self,
        index: &Arc<Library>,
        id: u64,
        filter: &str,
        parent: Option<UiKey>,
        offset: usize,
    ) -> io::Result<(u64, Vec<UiNode>)> {
        let (generation, path) = match parent {
            None => (None, CustomPath::root()),
            Some(key) => match decode_key(key)? {
                (generation, CustomKey::Branch(path)) => (Some(generation), path),
                (_, CustomKey::Track { .. }) => {
                    return Err(invalid("A library track has no child rows"))
                }
            },
        };
        let (record, query) = self.custom_query(index, id, generation, filter)?;
        let nodes = tree_nodes(&query, &path, offset, record.generation)?;
        self.with_current_index(index, || {
            self.with_custom_record(&record, || Ok((query.scope().revision(), nodes)))
        })
    }

    pub(super) fn select_custom_tree(
        &self,
        index: &Arc<Library>,
        id: u64,
        filter: &str,
        node: UiKey,
    ) -> io::Result<(Record, Vec<Arc<Track>>)> {
        let (generation, key) = decode_key(node)?;
        if matches!(&key, CustomKey::Branch(path) if path.parts().is_empty()) {
            return Err(invalid("Select a visible custom library branch"));
        }
        let (record, query) = self.custom_query(index, id, Some(generation), filter)?;
        let tracks = query.selection(query.scope(), &key)?;
        Ok((record, tracks))
    }
}

pub(super) fn tree_nodes(
    query: &CustomQuery,
    path: &CustomPath,
    offset: usize,
    generation: u64,
) -> io::Result<Vec<UiNode>> {
    let scope = query.scope();
    Ok(query
        .children(scope, path, offset, MAX_CUSTOM_PAGE)?
        .into_iter()
        .map(|node| {
            let (path, track) = match node.key {
                CustomKey::Branch(path) => (path, None),
                CustomKey::Track { parent, track } => (parent, Some(track)),
            };
            let expandable = track.is_none();
            UiNode {
                key: UiKey::Custom {
                    generation,
                    parts: path.parts().to_vec(),
                    track,
                },
                title: node.label.unwrap_or_else(|| "<?>".into()),
                track_count: node.track_count,
                expandable,
            }
        })
        .collect())
}

pub(super) fn decode_key(node: UiKey) -> io::Result<(u64, CustomKey)> {
    let UiKey::Custom {
        generation,
        parts,
        track,
    } = node
    else {
        return Err(invalid("Invalid custom library branch type"));
    };
    if generation == 0 {
        return Err(stale());
    }
    let path = CustomPath::from_parts(parts)?;
    let key = match track {
        Some(track) => CustomKey::Track {
            parent: path,
            track,
        },
        None => CustomKey::Branch(path),
    };
    Ok((generation, key))
}

fn stale() -> io::Error {
    io::Error::other("Library query presets changed; refresh them and try again")
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn add(name: &str, expressions: &[&str]) -> Edit {
        Edit::Add {
            name: name.into(),
            expressions: expressions.iter().copied().map(str::to_owned).collect(),
        }
    }

    #[test]
    fn custom_edits_and_active_fallback_commit_in_the_same_profile_document() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("preferences.json");
        let mut initial = Preferences::default();
        initial.set(Some(COMPONENT), "tree_preset", "artists".into());
        initial.set(Some(COMPONENT), "keep_other_setting", true.into());
        initial.save(&path)?;
        let mut presets = edit_catalog(&path, add("By genre", &["%genre%", "%title%"]))?;
        let first = presets.remove(0);
        assert_eq!((first.id, first.generation), (1, 1));
        assert_eq!(usable_view(&Preferences::load(&path)?), View::Artists);
        save_view(&path, View::Custom(first.id))?;

        let before = fs::read(&path)?;
        let result = edit_catalog(
            &path,
            Edit::Replace {
                id: first.id,
                generation: first.generation,
                name: first.name.clone(),
                expressions: first.expressions.clone(),
            },
        )?;
        assert_eq!(result[0].generation, first.generation);
        assert_eq!(fs::read(&path)?, before);

        let mut presets = edit_catalog(
            &path,
            Edit::Replace {
                id: first.id,
                generation: first.generation,
                name: "By album".into(),
                expressions: vec!["%album%".into(), "%title%".into()],
            },
        )?;
        let edited = presets.remove(0);
        assert_eq!((edited.id, edited.generation), (first.id, 2));
        assert_eq!(
            usable_view(&Preferences::load(&path)?),
            View::Custom(edited.id)
        );
        let mut presets = edit_catalog(
            &path,
            Edit::Copy {
                id: edited.id,
                generation: edited.generation,
                name: "Album copy".into(),
            },
        )?;
        let copy = presets.remove(1);
        assert_eq!((copy.id, copy.generation), (2, 1));
        assert_eq!(copy.expressions, edited.expressions);

        let before = fs::read(&path)?;
        for action in [
            Edit::Remove {
                id: edited.id,
                generation: first.generation,
            },
            Edit::Reset {
                expected: vec![(edited.id, edited.generation)],
            },
            Edit::Reset {
                expected: vec![(copy.id, copy.generation), (edited.id, edited.generation)],
            },
        ] {
            assert!(edit_catalog(&path, action).is_err());
            assert_eq!(fs::read(&path)?, before);
        }
        edit_catalog(
            &path,
            Edit::Remove {
                id: edited.id,
                generation: edited.generation,
            },
        )?;
        let saved = Preferences::load(&path)?;
        assert_eq!(usable_view(&saved), View::Folders);
        assert_eq!(item(&saved, VIEW).and_then(Value::as_str), Some("folders"));
        assert_eq!(
            Catalog::load(&saved)?.get(copy.id)?.generation,
            copy.generation
        );
        assert_eq!(item(&saved, "keep_other_setting"), Some(&Value::Bool(true)));
        assert!(save_view(&path, View::Custom(edited.id)).is_err());

        save_view(&path, View::Custom(copy.id))?;
        assert!(edit_catalog(
            &path,
            Edit::Reset {
                expected: vec![(copy.id, copy.generation)]
            }
        )?
        .is_empty());
        let saved = Preferences::load(&path)?;
        assert_eq!(item(&saved, VIEW).and_then(Value::as_str), Some("folders"));
        assert!(Catalog::load(&saved)?.rows.is_empty());
        let third = edit_catalog(&path, add("After reset", &["%title%"]))?;
        assert_eq!((third[0].id, third[0].generation), (3, 1));
        Ok(())
    }

    #[test]
    fn structural_duplicates_upgrade_once_and_keep_v1_title_rows_unchanged() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("preferences.json");
        let title = edit_catalog(&path, add("Normal", &["%artist%", "%title%"]))?.remove(0);
        let original = Preferences::load(&path)?;
        let original_catalog = item(&original, CATALOG).unwrap();
        assert_eq!(original_catalog["version"], ORDINARY_VERSION);
        assert_eq!(title.tree, UiTree::TitleFormat);

        let mut prefs = original.clone();
        append_custom_duplicate(
            &mut prefs,
            "Native folder copy".into(),
            &stock::Recipe::NativeDefault(stock::Slot::Folders),
        )?;
        let formatted = stock::Recipe::checked(vec![
            stock::FOLDER_MARKER.into(),
            "%tracknumber%".into(),
            "%title%".into(),
        ])?;
        append_custom_duplicate(&mut prefs, "Formatted folder copy".into(), &formatted)?;
        let updated = item(&prefs, CATALOG).unwrap();
        assert_eq!(updated["version"], STRUCTURAL_VERSION);
        assert_eq!(updated["presets"][0], original_catalog["presets"][0]);
        assert!(updated["presets"][1].get("expressions").is_none());
        assert_eq!(
            updated["presets"][2]["expressions"],
            json!(formatted.expressions())
        );
        prefs.save(&path)?;

        let inventory = Catalog::load(&Preferences::load(&path)?)?.inventory();
        assert_eq!(inventory[0], title);
        assert_eq!(inventory[1].tree, UiTree::FolderTree);
        assert_eq!(inventory[2].tree, UiTree::FolderTree);
        assert_eq!(inventory[2].expressions, formatted.expressions());
        let copied = edit_catalog(
            &path,
            Edit::Copy {
                id: inventory[1].id,
                generation: inventory[1].generation,
                name: "Second native copy".into(),
            },
        )?;
        let copied = copied.last().unwrap();
        let after = Preferences::load(&path)?;
        assert!(matches!(
            Catalog::load(&after)?
                .get(copied.id)?
                .recipe
                .folder_plan()?,
            FolderPlan::Native
        ));
        let kept = edit_catalog(
            &path,
            Edit::Reset {
                expected: Catalog::load(&after)?
                    .rows
                    .iter()
                    .map(|row| (row.id, row.generation))
                    .collect(),
            },
        )?;
        assert!(kept.is_empty());
        let cleared = Preferences::load(&path)?;
        assert_eq!(
            item(&cleared, CATALOG).unwrap()["version"],
            STRUCTURAL_VERSION
        );
        let next = edit_catalog(&path, add("New after reset", &["%title%"]))?.remove(0);
        assert_eq!(
            (next.id, next.generation, next.tree),
            (5, 1, UiTree::TitleFormat)
        );
        Ok(())
    }

    #[test]
    fn invalid_definitions_and_generation_overflow_do_not_mutate_the_profile() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("preferences.json");
        assert!(edit_catalog(&path, add("Invalid", &["$unsupported_library_expr()"])).is_err());
        assert!(!path.exists());
        let original = edit_catalog(&path, add("Valid", &["%title%"]))?;
        let mut prefs = Preferences::load(&path)?;
        let mut catalog = Catalog::load(&prefs)?;
        catalog.rows[0].generation = u64::MAX;
        catalog.store(&mut prefs)?;
        prefs.save(&path)?;
        let before = fs::read(&path)?;
        assert!(edit_catalog(
            &path,
            Edit::Replace {
                id: original[0].id,
                generation: u64::MAX,
                name: "Cannot roll over".into(),
                expressions: vec!["%title%".into()],
            }
        )
        .is_err());
        assert_eq!(fs::read(&path)?, before);

        prefs.set(Some(COMPONENT), CATALOG, json!({"version":99}));
        prefs.set(
            Some(COMPONENT),
            VIEW,
            view_value(View::Custom(original[0].id)),
        );
        prefs.save(&path)?;
        assert_eq!(usable_view(&Preferences::load(&path)?), View::Folders);
        assert!(Catalog::load(&Preferences::load(&path)?).is_err());
        assert_eq!(save_view(&path, View::Genres)?, View::Genres);
        assert_eq!(usable_view(&Preferences::load(&path)?), View::Genres);

        let missing_or_literal = Recipe::from_editor(
            "Labels",
            vec!["%nonexistent_library_fixture_tag%".into(), "'<?>'".into()],
        )?;
        let (_, programs) = missing_or_literal.title_plan()?;
        let track = ddb_playlist::uri_track("/synthetic/row.flac");
        assert_eq!(render_level(programs, 0, &track)?, None);
        assert_eq!(render_level(programs, 1, &track)?, Some("<?>".into()));
        assert!(decode_key(UiKey::Custom {
            generation: 0,
            parts: vec![],
            track: None
        })
        .is_err());
        Ok(())
    }
}
