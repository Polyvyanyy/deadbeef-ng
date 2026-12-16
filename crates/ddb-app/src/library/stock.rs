//! Durable overlays for the four shipped library query slots.
use ddb_core::{
    config::Preferences,
    tf::{ContextInput, Program},
};
use ddb_gtk4::files::LibraryViewPreset as View;
use ddb_medialib::{CustomPreset, MAX_CUSTOM_LEVELS};
use serde_json::{json, Value};
use std::{collections::HashSet, io};

const COMPONENT: &str = "medialib";
const CATALOG: &str = "stock_query_overlays";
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
