//! Profile persistence and exact request scopes for custom library trees.
use super::{lock, stock, MediaLibrary};
use ddb_core::{
    config::Preferences,
    tf::{Context, ContextInput, Program},
};
use ddb_gtk4::files::{
    LibraryCustomEdit as Edit, LibraryCustomPreset as UiPreset, LibraryPresetKey as UiKey,
    LibraryPresetNode as UiNode, LibraryViewPreset as View,
};
use ddb_medialib::{
    CustomKey, CustomPath, CustomPreset, CustomPresets, CustomQuery, Library, MAX_CUSTOM_LEVELS,
    MAX_CUSTOM_PAGE, MAX_CUSTOM_PRESETS,
};
use ddb_plugin_api::Track;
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
const VERSION: u64 = 1;

#[derive(Clone)]
pub(super) struct Record {
    id: u64,
    generation: u64,
    definition: CustomPreset,
    programs: Arc<[Program]>,
}

impl Record {
    fn new(
        id: u64,
        generation: u64,
        name: impl Into<String>,
        expressions: Vec<String>,
    ) -> io::Result<Self> {
        if id == 0 || generation == 0 {
            return Err(invalid("Invalid library query preset identity"));
        }
        let definition = CustomPreset::new(name, expressions)?;
        let programs = compile(&definition)?;
        Ok(Self {
            id,
            generation,
            definition,
            programs: programs.into(),
        })
    }

    fn ui(&self) -> UiPreset {
        UiPreset {
            id: self.id,
            generation: self.generation,
            name: self.definition.name().into(),
            expressions: self.definition.expressions().to_vec(),
        }
    }

    fn wire(&self) -> Value {
        json!({
            "id": self.id,
            "generation": self.generation,
            "name": self.definition.name(),
            "expressions": self.definition.expressions(),
        })
    }

    fn render(&self, level: usize, track: &Track) -> io::Result<Option<String>> {
        render_level(&self.programs, level, track)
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
    next_id: u64,
    rows: Vec<Record>,
}

impl Catalog {
    fn load(prefs: &Preferences) -> io::Result<Self> {
        let Some(value) = item(prefs, CATALOG) else {
            return Ok(Self {
                next_id: 1,
                rows: Vec::new(),
            });
        };
        let malformed = || invalid("Invalid saved library query presets");
        if value.get("version").and_then(Value::as_u64) != Some(VERSION) {
            return Err(malformed());
        }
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
                let expressions = row
                    .get("expressions")
                    .and_then(Value::as_array)
                    .filter(|values| values.len() <= MAX_CUSTOM_LEVELS)
                    .ok_or_else(malformed)?
                    .iter()
                    .map(|value| value.as_str().map(str::to_owned).ok_or_else(malformed))
                    .collect::<io::Result<Vec<_>>>()?;
                Record::new(id, generation, name, expressions)
            })
            .collect::<io::Result<Vec<_>>>()?;
        Self::check_definitions(&rows)?;
        Ok(Self { next_id, rows })
    }

    fn check_definitions(rows: &[Record]) -> io::Result<()> {
        CustomPresets::new(rows.iter().map(|row| row.definition.clone()).collect()).map(|_| ())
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

    fn append(&mut self, name: String, expressions: Vec<String>) -> io::Result<()> {
        if self.rows.len() >= MAX_CUSTOM_PRESETS {
            return Err(invalid("Too many custom library query presets"));
        }
        let next = self
            .next_id
            .checked_add(1)
            .ok_or_else(|| invalid("Library query preset identifiers are exhausted"))?;
        self.rows
            .push(Record::new(self.next_id, 1, name, expressions)?);
        self.next_id = next;
        Ok(())
    }

    fn apply(&mut self, edit: Edit) -> io::Result<bool> {
        match edit {
            Edit::Add { name, expressions } => self.append(name, expressions)?,
            Edit::Replace {
                id,
                generation,
                name,
                expressions,
            } => {
                let index = self.exact(id, generation)?;
                let original = &self.rows[index];
                if original.definition.name() == name.as_str()
                    && original.definition.expressions() == expressions.as_slice()
                {
                    return Ok(false);
                }
                let next = generation
                    .checked_add(1)
                    .ok_or_else(|| invalid("Library query preset generation is exhausted"))?;
                self.rows[index] = Record::new(id, next, name, expressions)?;
            }
            Edit::Copy {
                id,
                generation,
                name,
            } => {
                let index = self.exact(id, generation)?;
                self.append(name, self.rows[index].definition.expressions().to_vec())?;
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
                "version": VERSION,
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
        .map(|row| row.definition.name().into())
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
            .any(|stock| stock.visible && stock.name.eq_ignore_ascii_case(row.definition.name()))
    }) {
        return Err(invalid("Duplicate library query preset name"));
    }
    Ok(())
}

pub(super) fn append_custom_duplicate(
    prefs: &mut Preferences,
    name: String,
    expressions: Vec<String>,
) -> io::Result<()> {
    let mut catalog = Catalog::load(prefs)?;
    catalog.apply(Edit::Add { name, expressions })?;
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
        if record.definition != expected.definition {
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
        if let Some(query) =
            self.cached_custom_tree(index, owner, record.generation, &record.definition, filter)
        {
            return Ok((record, query));
        }
        let query = Arc::new(index.query_custom(&record.definition, filter, |ix, track| {
            record.render(ix, track)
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

        let missing_or_literal = Record::new(
            1,
            1,
            "Labels",
            vec!["%nonexistent_library_fixture_tag%".into(), "'<?>'".into()],
        )?;
        let track = ddb_playlist::uri_track("/synthetic/row.flac");
        assert_eq!(missing_or_literal.render(0, &track)?, None);
        assert_eq!(missing_or_literal.render(1, &track)?, Some("<?>".into()));
        assert!(decode_key(UiKey::Custom {
            generation: 0,
            parts: vec![],
            track: None
        })
        .is_err());
        Ok(())
    }
}
