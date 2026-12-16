//! Bounded named title-format trees over an immutable library index.
use super::{Arc, BTreeMap, HashSet, Library, Track, TrackKey};
use std::{cmp::Ordering, collections::btree_map, io};

pub const MAX_CUSTOM_LEVELS: usize = 8;
pub const MAX_CUSTOM_PRESETS: usize = 32;
pub const MAX_CUSTOM_PAGE: usize = 256;
const MAX_NAME_BYTES: usize = 256;
const MAX_EXPRESSION_BYTES: usize = 4096;
const MAX_FILTER_BYTES: usize = 4096;
const MAX_LABEL_BYTES: usize = 1024;
const MAX_QUERY_ROWS: usize = 100_000;
const MAX_QUERY_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CustomPreset {
    name: String,
    expressions: Vec<String>,
}

impl CustomPreset {
    /// The final expression labels tracks. Earlier expressions group each
    /// track into one ordered path. The caller compiles the expressions.
    pub fn new(name: impl Into<String>, expressions: Vec<String>) -> io::Result<Self> {
        let name = name.into();
        if name.is_empty()
            || name.len() > MAX_NAME_BYTES
            || name.trim() != name
            || name.chars().any(char::is_control)
            || ["Albums", "Artists", "Genres", "Folders"]
                .iter()
                .any(|builtin| builtin.eq_ignore_ascii_case(&name))
        {
            return Err(invalid("invalid or reserved custom library preset name"));
        }
        if expressions.is_empty()
            || expressions.len() > MAX_CUSTOM_LEVELS
            || expressions.iter().any(|expression| {
                expression.trim().is_empty()
                    || expression.len() > MAX_EXPRESSION_BYTES
                    || expression.contains('\0')
                    || expression.trim().eq_ignore_ascii_case("%folder_tree%")
            })
        {
            return Err(invalid("invalid custom library title-format levels"));
        }
        Ok(Self { name, expressions })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn expressions(&self) -> &[String] {
        &self.expressions
    }
}

/// Ordered editable definitions. The built-in presets are not stored here.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CustomPresets(Vec<CustomPreset>);

impl CustomPresets {
    pub fn new(presets: Vec<CustomPreset>) -> io::Result<Self> {
        if presets.len() > MAX_CUSTOM_PRESETS {
            return Err(invalid("too many custom library presets"));
        }
        let mut names = HashSet::new();
        if presets
            .iter()
            .any(|preset| !names.insert(preset.name.to_ascii_lowercase()))
        {
            return Err(invalid("duplicate custom library preset name"));
        }
        Ok(Self(presets))
    }

    pub fn presets(&self) -> &[CustomPreset] {
        &self.0
    }

    pub fn add(&mut self, preset: CustomPreset) -> io::Result<()> {
        if self.0.len() == MAX_CUSTOM_PRESETS {
            return Err(invalid("too many custom library presets"));
        }
        self.check_name(&preset.name, None)?;
        self.0.push(preset);
        Ok(())
    }

    pub fn replace(&mut self, old_name: &str, preset: CustomPreset) -> io::Result<()> {
        let index = self.index(old_name)?;
        self.check_name(&preset.name, Some(index))?;
        self.0[index] = preset;
        Ok(())
    }

    pub fn copy(&mut self, old_name: &str, new_name: impl Into<String>) -> io::Result<()> {
        let expressions = self.0[self.index(old_name)?].expressions.clone();
        self.add(CustomPreset::new(new_name, expressions)?)
    }

    pub fn remove(&mut self, name: &str) -> io::Result<()> {
        let index = self.index(name)?;
        self.0.remove(index);
        Ok(())
    }

    /// Reset only custom definitions; the separately provided built-ins
    /// remain unchanged.
    pub fn reset(&mut self) {
        self.0.clear();
    }

    fn index(&self, name: &str) -> io::Result<usize> {
        self.0
            .iter()
            .position(|preset| preset.name == name)
            .ok_or_else(|| missing("unknown custom library preset"))
    }

    fn check_name(&self, name: &str, except: Option<usize>) -> io::Result<()> {
        if self
            .0
            .iter()
            .enumerate()
            .any(|(index, preset)| Some(index) != except && preset.name.eq_ignore_ascii_case(name))
        {
            return Err(invalid("duplicate custom library preset name"));
        }
        Ok(())
    }
}

/// Canonical group components, not a concatenated display path. None is a
/// missing value, distinct from any literal including an empty string.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub struct CustomPath(Vec<Option<String>>);

impl CustomPath {
    pub fn root() -> Self {
        Self::default()
    }

    /// Restore an exact key from its components, as returned by `parts`.
    pub fn from_parts(parts: Vec<Option<String>>) -> io::Result<Self> {
        if parts.len() >= MAX_CUSTOM_LEVELS
            || parts
                .iter()
                .flatten()
                .any(|label| !valid_label(label) || label.bytes().any(|b| b.is_ascii_uppercase()))
        {
            return Err(invalid("invalid custom library branch key"));
        }
        Ok(Self(parts))
    }

    pub fn parts(&self) -> &[Option<String>] {
        &self.0
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum CustomKey {
    Branch(CustomPath),
    Track { parent: CustomPath, track: TrackKey },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CustomNode {
    pub key: CustomKey,
    pub label: Option<String>,
    pub track_count: usize,
}

/// Exact query identity within one library instance. An App replacing the
/// index must still check its own live instance identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CustomScope {
    revision: u64,
    preset: CustomPreset,
    filter: String,
}

impl CustomScope {
    pub fn new(revision: u64, preset: CustomPreset, filter: impl Into<String>) -> io::Result<Self> {
        let filter = filter.into();
        if filter.len() > MAX_FILTER_BYTES || filter.contains('\0') {
            return Err(invalid("invalid custom library search filter"));
        }
        Ok(Self {
            revision,
            preset,
            filter,
        })
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn preset(&self) -> &CustomPreset {
        &self.preset
    }

    pub fn filter(&self) -> &str {
        &self.filter
    }
}

pub struct CustomQuery {
    scope: CustomScope,
    root: Branch,
}

#[derive(Default)]
struct Branch {
    label: Option<String>,
    branches: BTreeMap<Part, Branch>,
    tracks: Vec<Leaf>,
    count: usize,
}

struct Leaf {
    label: Option<String>,
    folded: Part,
    track: Arc<Track>,
}

#[derive(Clone, Eq, PartialEq)]
struct Part(Option<String>);

impl Part {
    fn of(label: Option<&str>) -> Self {
        Self(label.map(str::to_ascii_lowercase))
    }
}

impl Ord for Part {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.0.as_deref(), other.0.as_deref()) {
            (Some(a), Some(b)) => leading_number_order(a, b).then_with(|| a.cmp(b)),
            (a, b) => a.cmp(&b),
        }
    }
}
impl PartialOrd for Part {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn leading_number_order(a: &str, b: &str) -> Ordering {
    fn split(s: &str) -> (&str, &str) {
        let end = s.bytes().take_while(u8::is_ascii_digit).count();
        s.split_at(end)
    }
    let (a_num, a_rest) = split(a);
    let (b_num, b_rest) = split(b);
    if a_num.is_empty() || b_num.is_empty() {
        return Ordering::Equal;
    }
    // Significant-digit length is numeric ordering without integer overflow.
    let a_num = a_num.trim_start_matches('0');
    let b_num = b_num.trim_start_matches('0');
    a_num
        .len()
        .cmp(&b_num.len())
        .then_with(|| a_num.cmp(b_num))
        .then_with(|| a_rest.cmp(b_rest))
}

impl Library {
    /// Build an immutable filtered tree, calling the supplied bounded,
    /// compiled title-format renderer for each level. Treat missing metadata
    /// as None, not a fallback label. Errors and limits publish no partial tree.
    pub fn query_custom(
        &self,
        preset: &CustomPreset,
        words: &str,
        mut render: impl FnMut(usize, &Track) -> io::Result<Option<String>>,
    ) -> io::Result<CustomQuery> {
        let scope = CustomScope::new(self.revision(), preset.clone(), words)?;
        let mut root = Branch::default();
        let mut used = 0_usize;
        for file in self.matching_files(words) {
            if root.count == MAX_QUERY_ROWS {
                return Err(invalid(
                    "custom library query is too large; narrow its filter",
                ));
            }
            let track = file.track();
            charge(&mut used, track_cost(&track))?;
            let mut branch = &mut root;
            branch.count += 1;
            let leaf = preset.expressions.len() - 1;
            for level in 0..leaf {
                let label = rendered(render(level, &track)?)?;
                let key = Part::of(label.as_deref());
                branch = match branch.branches.entry(key) {
                    btree_map::Entry::Occupied(existing) => existing.into_mut(),
                    btree_map::Entry::Vacant(new) => {
                        charge(&mut used, 2 * label_len(&label) + 192)?;
                        new.insert(Branch {
                            label,
                            ..Branch::default()
                        })
                    }
                };
                branch.count += 1;
            }
            let label = rendered(render(leaf, &track)?)?;
            charge(&mut used, 2 * label_len(&label) + 96)?;
            branch.tracks.push(Leaf {
                folded: Part::of(label.as_deref()),
                label,
                track: Arc::new(track),
            });
        }
        root.sort();
        Ok(CustomQuery { scope, root })
    }
}

impl CustomQuery {
    pub fn scope(&self) -> &CustomScope {
        &self.scope
    }

    pub fn children(
        &self,
        scope: &CustomScope,
        parent: &CustomPath,
        offset: usize,
        limit: usize,
    ) -> io::Result<Vec<CustomNode>> {
        self.check_scope(scope)?;
        if limit > MAX_CUSTOM_PAGE {
            return Err(invalid("custom library page exceeds its row limit"));
        }
        let branch = self.branch(parent)?;
        if parent.0.len() + 1 < self.scope.preset.expressions.len() {
            Ok(branch
                .branches
                .iter()
                .skip(offset)
                .take(limit)
                .map(|(part, child)| {
                    let mut path = parent.clone();
                    path.0.push(part.0.clone());
                    CustomNode {
                        key: CustomKey::Branch(path),
                        label: child.label.clone(),
                        track_count: child.count,
                    }
                })
                .collect())
        } else {
            Ok(branch
                .tracks
                .iter()
                .skip(offset)
                .take(limit)
                .map(|leaf| CustomNode {
                    key: CustomKey::Track {
                        parent: parent.clone(),
                        track: leaf.track.key.clone(),
                    },
                    label: leaf.label.clone(),
                    track_count: 1,
                })
                .collect())
        }
    }

    pub fn selection(&self, scope: &CustomScope, key: &CustomKey) -> io::Result<Vec<Arc<Track>>> {
        self.check_scope(scope)?;
        match key {
            CustomKey::Branch(path) => {
                let branch = self.branch(path)?;
                let mut selection = Vec::with_capacity(branch.count);
                branch.selected(&mut selection);
                Ok(selection)
            }
            CustomKey::Track { parent, track } => self
                .branch(parent)?
                .tracks
                .iter()
                .find(|leaf| &leaf.track.key == track)
                .map(|leaf| vec![leaf.track.clone()])
                .ok_or_else(|| missing("unknown track in the custom library branch")),
        }
    }

    fn check_scope(&self, scope: &CustomScope) -> io::Result<()> {
        if scope != &self.scope {
            return Err(invalid("custom library query changed; refresh its results"));
        }
        Ok(())
    }

    fn branch(&self, path: &CustomPath) -> io::Result<&Branch> {
        let mut current = &self.root;
        for part in &path.0 {
            current = current
                .branches
                .get(&Part(part.clone()))
                .ok_or_else(|| missing("unknown branch in the filtered custom library query"))?;
        }
        Ok(current)
    }
}

impl Branch {
    fn sort(&mut self) {
        self.tracks.sort_by(|a, b| {
            a.folded
                .cmp(&b.folded)
                .then_with(|| track_order(&a.track.key).cmp(&track_order(&b.track.key)))
        });
        for branch in self.branches.values_mut() {
            branch.sort();
        }
    }

    fn selected(&self, tracks: &mut Vec<Arc<Track>>) {
        tracks.extend(self.tracks.iter().map(|leaf| leaf.track.clone()));
        for branch in self.branches.values() {
            branch.selected(tracks);
        }
    }
}

fn track_order(key: &TrackKey) -> (&str, Option<u32>, u64, Option<u64>) {
    (&key.uri, key.stream, key.range.start, key.range.end)
}

fn valid_label(label: &str) -> bool {
    label.len() <= MAX_LABEL_BYTES && !label.chars().any(char::is_control)
}

fn rendered(label: Option<String>) -> io::Result<Option<String>> {
    if label.as_deref().is_some_and(|label| !valid_label(label)) {
        return Err(invalid(
            "custom library title-format label is invalid or too long",
        ));
    }
    Ok(label)
}

fn label_len(label: &Option<String>) -> usize {
    label.as_ref().map_or(0, String::len)
}

fn charge(used: &mut usize, cost: usize) -> io::Result<()> {
    *used = used.saturating_add(cost);
    if *used > MAX_QUERY_BYTES {
        return Err(invalid(
            "custom library query is too large; narrow its filter",
        ));
    }
    Ok(())
}

fn track_cost(track: &Track) -> usize {
    // Account for owned index text and per-field storage as well as tree keys.
    // Saturation makes a too-large input trip the budget, not wrap around it.
    let mut cost = track.key.uri.len().saturating_add(256);
    if let Some(cue) = &track.cue {
        cost = cost.saturating_add(cue.sheet_uri.len());
    }
    for (name, values) in &track.tags {
        cost = cost.saturating_add(name.len()).saturating_add(128);
        for value in values {
            cost = cost.saturating_add(value.len()).saturating_add(32);
        }
    }
    cost
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn missing(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{File, RootIndex, TrackRange};
    use std::path::PathBuf;

    fn fixture(uri: &str, start: u64, stream: u32, tags: &[(&str, &str)]) -> File {
        File::new(
            PathBuf::from(uri),
            Track {
                key: TrackKey {
                    uri: uri.into(),
                    stream: Some(stream),
                    range: TrackRange {
                        start,
                        end: Some(start + 10),
                    },
                },
                sample_rate: None,
                tags: tags
                    .iter()
                    .map(|(key, value)| ((*key).into(), vec![(*value).into()]))
                    .collect(),
                cue: None,
            },
        )
    }

    fn render(index: usize, track: &Track) -> io::Result<Option<String>> {
        Ok(track
            .tags
            .get(["first", "second", "title"][index])
            .and_then(|values| values.first())
            .cloned())
    }

    fn expressions(names: &[&str]) -> Vec<String> {
        names.iter().map(|&name| name.into()).collect()
    }

    fn test_library() -> Library {
        Library {
            files: BTreeMap::from([(
                PathBuf::from("/synthetic"),
                RootIndex::Legacy(vec![
                    fixture(
                        "/synthetic/album.wav",
                        10,
                        0,
                        &[
                            ("first", "A/B"),
                            ("second", "C"),
                            ("title", "2. Repeat"),
                            ("genre", "Green"),
                        ],
                    ),
                    fixture(
                        "/synthetic/album.wav",
                        20,
                        1,
                        &[
                            ("first", "a/b"),
                            ("second", "c"),
                            ("title", "2. Repeat"),
                            ("genre", "Blue"),
                        ],
                    ),
                    fixture(
                        "/synthetic/other.wav",
                        0,
                        0,
                        &[("first", "A/B"), ("second", "C"), ("title", "10. Other")],
                    ),
                    fixture(
                        "/synthetic/alternate.wav",
                        0,
                        0,
                        &[
                            ("first", "A"),
                            ("second", "B/C"),
                            ("title", "Same path glyphs"),
                        ],
                    ),
                    fixture(
                        "/synthetic/no-group.wav",
                        0,
                        0,
                        &[("second", "D"), ("title", "Missing")],
                    ),
                    fixture(
                        "/synthetic/literal.wav",
                        0,
                        0,
                        &[("first", "<?>"), ("second", "D"), ("title", "Literal")],
                    ),
                ]),
            )]),
            revision: 42,
            ..Library::default()
        }
    }

    #[test]
    fn ordered_title_formats_produce_paged_exact_branch_and_track_oracles() -> io::Result<()> {
        let library = test_library();
        let preset = CustomPreset::new("Demo", expressions(&["%first%", "%second%", "%title%"]))?;
        let query = library.query_custom(&preset, "", render)?;
        let scope = query.scope();
        let root = CustomPath::root();
        let roots = query.children(scope, &root, 0, 4)?;
        assert_eq!(
            roots
                .iter()
                .map(|node| (&node.label, node.track_count))
                .collect::<Vec<_>>(),
            [
                (&None, 1),
                (&Some("<?>".into()), 1),
                (&Some("A".into()), 1),
                (&Some("A/B".into()), 3)
            ]
        );
        assert_eq!(query.children(scope, &root, 3, 1)?, [roots[3].clone()]);
        assert!(query
            .children(scope, &root, 0, MAX_CUSTOM_PAGE + 1)
            .is_err());

        let missing = CustomKey::Branch(CustomPath::from_parts(vec![None, Some("d".into())])?);
        let literal = CustomKey::Branch(CustomPath::from_parts(vec![
            Some("<?>".into()),
            Some("d".into()),
        ])?);
        assert_ne!(missing, literal);
        assert!(query.selection(scope, &missing)?[0]
            .key
            .uri
            .ends_with("/no-group.wav"));
        assert!(query.selection(scope, &literal)?[0]
            .key
            .uri
            .ends_with("/literal.wav"));

        let in_album = CustomPath::from_parts(vec![Some("a/b".into()), Some("c".into())])?;
        let other_album = CustomPath::from_parts(vec![Some("a".into()), Some("b/c".into())])?;
        assert!(
            query.selection(scope, &CustomKey::Branch(other_album.clone()))?[0]
                .key
                .uri
                .ends_with("/alternate.wav")
        );
        let leaves = query.children(scope, &in_album, 0, 8)?;
        assert_eq!(
            leaves
                .iter()
                .map(|node| node.label.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["2. Repeat", "2. Repeat", "10. Other"]
        );
        let first = query.selection(scope, &leaves[0].key)?;
        let second = query.selection(scope, &leaves[1].key)?;
        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);
        assert_eq!(first[0].key.uri, second[0].key.uri);
        assert_eq!(
            (first[0].key.stream, first[0].key.range.start),
            (Some(0), 10)
        );
        assert_eq!(
            (second[0].key.stream, second[0].key.range.start),
            (Some(1), 20)
        );
        assert_eq!(
            query
                .selection(
                    scope,
                    &CustomKey::Track {
                        parent: other_album,
                        track: first[0].key.clone(),
                    }
                )
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );

        let filtered = library.query_custom(&preset, "GREEN", render)?;
        assert!(filtered.selection(scope, &leaves[0].key).is_err());
        assert!(filtered
            .selection(filtered.scope(), &leaves[1].key)
            .is_err());
        assert_eq!(filtered.selection(filtered.scope(), &leaves[0].key)?, first);
        let stale_rev = CustomScope::new(43, preset.clone(), "")?;
        let reordered =
            CustomPreset::new("Demo", expressions(&["%second%", "%first%", "%title%"]))?;
        assert!(query.children(&stale_rev, &root, 0, 1).is_err());
        assert!(query
            .children(&CustomScope::new(42, reordered, "")?, &root, 0, 1)
            .is_err());
        assert!(CustomPath::from_parts(vec![Some("Not canonical".into())]).is_err());
        assert!(CustomPath::from_parts(vec![None; MAX_CUSTOM_LEVELS]).is_err());
        let leaf_only = library.query_custom(
            &CustomPreset::new("Solo", expressions(&["%title%"]))?,
            "",
            |_, track| render(2, track),
        )?;
        assert_eq!(
            leaf_only.children(leaf_only.scope(), &root, 0, 256)?.len(),
            6
        );
        Ok(())
    }

    #[test]
    fn custom_editor_keeps_order_and_bounds_without_changing_failed_edits() -> io::Result<()> {
        fn named(name: &str) -> io::Result<CustomPreset> {
            CustomPreset::new(name, expressions(&["%title%"]))
        }

        let mut presets = CustomPresets::default();
        presets.add(named("First")?)?;
        presets.copy("First", "Copy")?;
        presets.replace("First", named("Renamed")?)?;
        assert_eq!(
            presets
                .presets()
                .iter()
                .map(CustomPreset::name)
                .collect::<Vec<_>>(),
            ["Renamed", "Copy"]
        );
        let unchanged = presets.clone();
        assert!(presets.add(named("copy")?).is_err());
        assert!(presets.replace("Renamed", named("copy")?).is_err());
        assert!(presets.copy("FIRST", "Unknown").is_err());
        assert_eq!(presets, unchanged);
        for prefix in ["Albums", "artists", "GE NRES\0", "Folders"] {
            assert!(named(prefix).is_err());
        }
        assert!(CustomPreset::new("Wrong", expressions(&["%FOLDER_TREE%", "%title%"])).is_err());
        assert!(CustomPreset::new("Wrong", vec!["%title%".into(); MAX_CUSTOM_LEVELS + 1]).is_err());
        assert!(CustomPreset::new("Wrong", vec![" ".into()]).is_err());
        presets.remove("Copy")?;
        for i in 1..MAX_CUSTOM_PRESETS {
            presets.add(named(&format!("Preset {i}"))?)?;
        }
        let full = presets.clone();
        assert!(presets.copy("Renamed", "Over limit").is_err());
        assert_eq!(presets, full);
        assert_eq!(CustomPresets::new(full.presets().to_vec())?, full);
        presets.reset();
        assert!(presets.presets().is_empty());

        let library = test_library();
        let preset = named("Bounded")?;
        assert!(library
            .query_custom(&preset, "", |_, _| Ok(Some(
                "x".repeat(MAX_LABEL_BYTES + 1)
            )))
            .is_err());
        assert!(library
            .query_custom(&preset, "", |_, _| Err(io::Error::other("bad expression")))
            .is_err());
        assert!(library
            .query_custom(&preset, "", |_, track| render(2, track))
            .is_ok());
        Ok(())
    }
}
