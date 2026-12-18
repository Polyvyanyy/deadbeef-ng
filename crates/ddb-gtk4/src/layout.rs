use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub const VERSION: u32 = 1;
const MAX_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Layout {
    pub version: u32,
    pub root: Node,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Node {
    pub id: u32,
    pub kind: Kind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Kind {
    Split {
        vertical: bool,
        ratio: f32,
        children: Box<[Node; 2]>,
    },
    Tabs {
        children: Vec<Node>,
    },
    Playlist,
    PlaylistColumns {
        settings: crate::playlist::PlaylistSettings,
    },
    PlaylistBrowser,
    LibraryTree,
    CoverGrid,
    Cover,
    Lyrics,
    Spectrum,
    Oscilloscope,
    Spectrogram,
    Vectorscope,
    Waveform,
    WaveformSeekbar,
    LevelMeters,
    History,
    Log,
    Controls,
    TrackProperties,
    Equalizer,
    PlaybackQueue,
    FileBrowser,
}

#[derive(Clone, Copy, Debug)]
pub enum Preset {
    Classic,
    Compact,
    Library,
    Audiophile,
    Minimal,
}

impl Layout {
    pub fn preset(preset: Preset) -> Self {
        use Kind::*;
        let node = |id, kind| Node { id, kind };
        let split = |id, vertical, ratio, a, b| {
            node(
                id,
                Split {
                    vertical,
                    ratio,
                    children: Box::new([a, b]),
                },
            )
        };
        let playlist = || PlaylistColumns {
            settings: Default::default(),
        };
        let root = match preset {
            Preset::Classic => node(
                1,
                PlaylistColumns {
                    settings: crate::playlist::PlaylistSettings::classic(),
                },
            ),
            Preset::Compact => node(
                1,
                PlaylistColumns {
                    settings: crate::playlist::PlaylistSettings::compact(),
                },
            ),
            Preset::Minimal => {
                let mut settings = crate::playlist::PlaylistSettings::compact();
                settings.columns.retain(|column| column.title == "Title");
                node(1, PlaylistColumns { settings })
            }
            Preset::Library => split(
                1,
                false,
                0.28,
                node(2, LibraryTree),
                node(
                    3,
                    Tabs {
                        children: vec![node(4, playlist()), node(5, CoverGrid)],
                    },
                ),
            ),
            Preset::Audiophile => split(
                1,
                true,
                0.70,
                node(2, playlist()),
                node(
                    3,
                    Tabs {
                        children: vec![
                            node(10, WaveformSeekbar),
                            node(4, Spectrum),
                            node(5, Waveform),
                            node(6, LevelMeters),
                            node(7, Spectrogram),
                            node(8, Oscilloscope),
                            node(9, Vectorscope),
                        ],
                    },
                ),
            ),
        };
        Self {
            version: VERSION,
            root,
        }
    }
    pub fn from_json(bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.len() > MAX_BYTES {
            return Err("layout too large");
        }
        let layout: Self = serde_json::from_slice(bytes).map_err(|_| "invalid layout JSON")?;
        layout.validate()?;
        Ok(layout)
    }
    pub fn to_json(&self) -> Result<Vec<u8>, &'static str> {
        self.validate()?;
        serde_json::to_vec_pretty(self).map_err(|_| "cannot serialize layout")
    }
    pub fn validate(&self) -> Result<(), &'static str> {
        fn visit(node: &Node, depth: usize, ids: &mut HashSet<u32>) -> Result<(), &'static str> {
            if depth > 24 || ids.len() >= 512 || !ids.insert(node.id) {
                return Err("layout repeats an id or exceeds limits");
            }
            match &node.kind {
                Kind::Split {
                    ratio, children, ..
                } => {
                    if !(0.05..=0.95).contains(ratio) {
                        return Err("invalid split ratio");
                    }
                    for child in children.iter() {
                        visit(child, depth + 1, ids)?;
                    }
                }
                Kind::Tabs { children } => {
                    if children.is_empty() {
                        return Err("tabs must have at least one child");
                    }
                    for child in children {
                        visit(child, depth + 1, ids)?;
                    }
                }
                Kind::PlaylistColumns { settings } => settings.validate()?,
                _ => {}
            }
            Ok(())
        }
        if self.version != VERSION {
            return Err("unsupported layout version");
        }
        visit(&self.root, 1, &mut HashSet::new())
    }
}

const HISTORY_LIMIT: usize = 64;

pub(crate) enum ColumnChange {
    Replace(usize, crate::playlist::Column),
    Insert(usize, crate::playlist::Column),
    Remove(usize),
    Resize(usize, u8),
}

pub struct Editor {
    layout: Layout,
    undo: Vec<Layout>,
    redo: Vec<Layout>,
}

impl Editor {
    pub fn new(layout: Layout) -> Result<Self, &'static str> {
        layout.validate()?;
        Ok(Self {
            layout,
            undo: Vec::new(),
            redo: Vec::new(),
        })
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    pub fn apply(&mut self, next: Layout) -> Result<(), &'static str> {
        next.validate()?;
        if next == self.layout {
            return Ok(());
        }
        let previous = std::mem::replace(&mut self.layout, next);
        push_history(&mut self.undo, previous);
        self.redo.clear();
        Ok(())
    }

    pub fn undo(&mut self) -> bool {
        let Some(previous) = self.undo.pop() else {
            return false;
        };
        push_history(
            &mut self.redo,
            std::mem::replace(&mut self.layout, previous),
        );
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo.pop() else {
            return false;
        };
        push_history(&mut self.undo, std::mem::replace(&mut self.layout, next));
        true
    }

    pub fn replace(&mut self, id: u32, kind: Kind) -> Result<(), &'static str> {
        let mut next = self.layout.clone();
        let node = next.root.find_mut(id).ok_or("unknown panel")?;
        node.kind = kind;
        self.apply(next)
    }

    pub(crate) fn set_grouped(&mut self, id: u32, grouped: bool) -> Result<bool, &'static str> {
        let mut next = self.layout.clone();
        let node = next.root.find_mut(id).ok_or("unknown playlist panel")?;
        let mut settings = match &node.kind {
            Kind::Playlist => crate::playlist::PlaylistSettings::default(),
            Kind::PlaylistColumns { settings } => settings.clone(),
            _ => return Err("not a playlist panel"),
        };
        if settings.grouping.is_none() {
            return Err("this playlist has no grouping expression");
        }
        if settings.grouped == grouped {
            return Ok(false);
        }
        settings.grouped = grouped;
        node.kind = Kind::PlaylistColumns { settings };
        self.apply(next)?;
        Ok(true)
    }

    pub(crate) fn set_grouping(&mut self, id: u32, expression: String) -> Result<(), &'static str> {
        let mut next = self.layout.clone();
        let node = next.root.find_mut(id).ok_or("Unknown playlist panel.")?;
        let mut settings = match &node.kind {
            Kind::Playlist => crate::playlist::PlaylistSettings::default(),
            Kind::PlaylistColumns { settings } => settings.clone(),
            _ => return Err("Not a playlist panel."),
        };
        settings.grouping = Some(crate::playlist::Grouping {
            key: expression.clone(),
            label: expression,
        });
        settings.grouped = true;
        node.kind = Kind::PlaylistColumns { settings };
        self.apply(next)
    }

    pub(crate) fn change_columns(
        &mut self,
        id: u32,
        expected: &[crate::playlist::Column],
        change: ColumnChange,
    ) -> Result<bool, &'static str> {
        let mut next = self.layout.clone();
        let node = next.root.find_mut(id).ok_or("unknown playlist panel")?;
        let mut settings = match &node.kind {
            Kind::Playlist => crate::playlist::PlaylistSettings::default(),
            Kind::PlaylistColumns { settings } => settings.clone(),
            _ => return Err("not a playlist panel"),
        };
        let columns = &mut settings.columns;
        if columns.as_slice() != expected {
            return Err("The columns have changed. Open the menu again.");
        }
        match change {
            ColumnChange::Replace(index, replacement) => {
                let selected = columns.get_mut(index).ok_or("Unknown playlist column.")?;
                if selected.is_playback_marker() || replacement.is_playback_marker() {
                    return Err("The playback indicator is not a text column.");
                }
                if *selected == replacement {
                    return Ok(false);
                }
                *selected = replacement;
            }
            ColumnChange::Resize(index, chars) => {
                use crate::playlist::{MAX_WIDTH_CHARS, MIN_WIDTH_CHARS};
                if !(MIN_WIDTH_CHARS..=MAX_WIDTH_CHARS).contains(&chars) {
                    return Err("Playlist column width is outside the resize limits.");
                }
                let selected = columns.get_mut(index).ok_or("Unknown playlist column.")?;
                if selected.is_playback_marker() {
                    return Err("The playback indicator is not a text column.");
                }
                if selected.width_chars == Some(chars) && !selected.expand {
                    return Ok(false);
                }
                selected.width_chars = Some(chars);
                selected.expand = false;
            }
            ColumnChange::Insert(index, column) => {
                if index > columns.len() || columns.len() >= crate::playlist::MAX_COLUMNS {
                    return Err("There is no room for another playlist column.");
                }
                if column.is_playback_marker() {
                    return Err("Only a text column can be added here.");
                }
                columns.insert(index, column);
            }
            ColumnChange::Remove(index) => {
                let selected = columns.get(index).ok_or("Unknown playlist column.")?;
                if selected.is_playback_marker()
                    || columns.iter().filter(|c| !c.is_playback_marker()).count() <= 1
                {
                    return Err("Keep the playback indicator and at least one text column.");
                }
                columns.remove(index);
            }
        }
        node.kind = Kind::PlaylistColumns { settings };
        self.apply(next)?;
        Ok(true)
    }

    pub fn split(&mut self, id: u32, vertical: bool, panel: Kind) -> Result<(), &'static str> {
        let mut next = self.layout.clone();
        let [container, child] = fresh_ids(&next.root)?;
        let node = next.root.find_mut(id).ok_or("unknown panel")?;
        *node = Node {
            id: container,
            kind: Kind::Split {
                vertical,
                ratio: 0.5,
                children: Box::new([
                    node.clone(),
                    Node {
                        id: child,
                        kind: panel,
                    },
                ]),
            },
        };
        self.apply(next)
    }

    pub fn tabify(&mut self, id: u32, panel: Kind) -> Result<(), &'static str> {
        let mut next = self.layout.clone();
        let [container, child] = fresh_ids(&next.root)?;
        let node = next.root.find_mut(id).ok_or("unknown panel")?;
        let page = Node {
            id: child,
            kind: panel,
        };
        match &mut node.kind {
            Kind::Tabs { children } => children.push(page),
            _ => {
                *node = Node {
                    id: container,
                    kind: Kind::Tabs {
                        children: vec![node.clone(), page],
                    },
                }
            }
        }
        self.apply(next)
    }

    pub fn remove(&mut self, id: u32) -> Result<(), &'static str> {
        let mut next = self.layout.clone();
        if next.root.id == id {
            return Err("replace or split the root instead of removing it");
        }
        if !remove_child(&mut next.root, id) {
            return Err("unknown panel");
        }
        self.apply(next)
    }

    pub fn adjust_ratio(&mut self, id: u32, ratio: f32) {
        if !ratio.is_finite() {
            return;
        }
        if let Some(Node {
            kind: Kind::Split { ratio: current, .. },
            ..
        }) = self.layout.root.find_mut(id)
        {
            *current = ratio.clamp(0.05, 0.95);
        }
    }

    pub fn move_sibling(&mut self, id: u32, later: bool) -> Result<(), &'static str> {
        let mut next = self.layout.clone();
        if !move_child(&mut next.root, id, later) {
            return Err("no sibling in that direction");
        }
        self.apply(next)
    }
}

impl Node {
    pub fn children(&self) -> &[Node] {
        match &self.kind {
            Kind::Split { children, .. } => children.as_slice(),
            Kind::Tabs { children } => children,
            _ => &[],
        }
    }

    fn children_mut(&mut self) -> &mut [Node] {
        match &mut self.kind {
            Kind::Split { children, .. } => children.as_mut_slice(),
            Kind::Tabs { children } => children,
            _ => &mut [],
        }
    }

    fn find_mut(&mut self, id: u32) -> Option<&mut Node> {
        if self.id == id {
            return Some(self);
        }
        self.children_mut()
            .iter_mut()
            .find_map(|child| child.find_mut(id))
    }
}

impl Kind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Split { vertical: true, .. } => "Top / bottom split",
            Self::Split { .. } => "Left / right split",
            Self::Tabs { .. } => "Tabs",
            Self::Playlist | Self::PlaylistColumns { .. } => "Playlist",
            Self::PlaylistBrowser => "Playlist browser",
            Self::LibraryTree => "Library tree",
            Self::CoverGrid => "Album grid",
            Self::Cover => "Cover art",
            Self::Lyrics => "Lyrics",
            Self::Spectrum => "Spectrum",
            Self::Oscilloscope => "Oscilloscope",
            Self::Spectrogram => "Spectrogram",
            Self::Vectorscope => "Vectorscope",
            Self::Waveform => "Waveform (Live)",
            Self::WaveformSeekbar => "Waveform Seekbar",
            Self::LevelMeters => "Level meters",
            Self::History => "Last Played",
            Self::Log => "Log",
            Self::Controls => "Playback controls",
            Self::TrackProperties => "Track properties",
            Self::Equalizer => "Equalizer",
            Self::PlaybackQueue => "Playback Queue",
            Self::FileBrowser => "File Browser",
        }
    }
}

fn push_history(history: &mut Vec<Layout>, value: Layout) {
    if history.len() >= HISTORY_LIMIT {
        history.remove(0);
    }
    history.push(value);
}

fn fresh_ids(root: &Node) -> Result<[u32; 2], &'static str> {
    fn max_id(node: &Node) -> u32 {
        node.children()
            .iter()
            .map(max_id)
            .max()
            .unwrap_or(0)
            .max(node.id)
    }
    let maximum = max_id(root);
    let second = maximum.checked_add(2).ok_or("panel id limit reached")?;
    Ok([second - 1, second])
}

fn remove_child(parent: &mut Node, id: u32) -> bool {
    match &mut parent.kind {
        Kind::Split { children, .. } => {
            if let Some(pos) = children.iter().position(|child| child.id == id) {
                *parent = children[1 - pos].clone();
                return true;
            }
        }
        Kind::Tabs { children } => {
            if let Some(pos) = children.iter().position(|child| child.id == id) {
                children.remove(pos);
                if children.len() == 1 {
                    *parent = children.remove(0);
                } else if children.is_empty() {
                    parent.kind = Kind::Playlist;
                }
                return true;
            }
        }
        _ => {}
    }
    parent
        .children_mut()
        .iter_mut()
        .any(|child| remove_child(child, id))
}

fn move_child(parent: &mut Node, id: u32, later: bool) -> bool {
    let children = parent.children_mut();
    if let Some(i) = children.iter().position(|child| child.id == id) {
        let next = if later {
            i.checked_add(1)
        } else {
            i.checked_sub(1)
        };
        if let Some(j) = next.filter(|&j| j < children.len()) {
            children.swap(i, j);
            return true;
        }
        return false;
    }
    children
        .iter_mut()
        .any(|child| move_child(child, id, later))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn each_preset_round_trips() {
        for preset in [
            Preset::Classic,
            Preset::Compact,
            Preset::Library,
            Preset::Audiophile,
        ] {
            let layout = Layout::preset(preset);
            assert_eq!(
                Layout::from_json(&layout.to_json().unwrap()).unwrap(),
                layout
            );
        }
    }
    #[test]
    fn resized_column_preserves_custom_fields_and_other_panel_and_round_trips_v1() {
        fn columns(kind: &Kind) -> &[crate::playlist::Column] {
            let Kind::PlaylistColumns { settings } = kind else {
                panic!("expected playlist columns");
            };
            &settings.columns
        }

        let mut first = crate::playlist::PlaylistSettings::classic();
        let custom = &mut first.columns[3];
        custom.title = "Long custom column · テスト".into();
        custom.format = "%album%".into();
        custom.sort_format = Some("%artist%".into());
        custom.width_chars = Some(18);
        custom.expand = true;
        let baseline = first.columns.clone();
        let layout = Layout {
            version: VERSION,
            root: Node {
                id: 1,
                kind: Kind::Split {
                    vertical: false,
                    ratio: 0.5,
                    children: Box::new([
                        Node {
                            id: 2,
                            kind: Kind::PlaylistColumns {
                                settings: first.clone(),
                            },
                        },
                        Node {
                            id: 3,
                            kind: Kind::PlaylistColumns { settings: first },
                        },
                    ]),
                },
            },
        };
        let mut editor = Editor::new(layout.clone()).unwrap();
        for (index, width) in [(0, 20), (3, 3), (3, 65), (10, 20)] {
            assert!(editor
                .change_columns(2, &baseline, ColumnChange::Resize(index, width))
                .is_err());
        }
        assert_eq!(editor.layout(), &layout);
        assert_eq!(
            editor.change_columns(2, &baseline, ColumnChange::Resize(3, 29)),
            Ok(true)
        );
        assert!(editor
            .change_columns(2, &baseline, ColumnChange::Resize(3, 32))
            .is_err());

        let mut resized = baseline.clone();
        resized[3].width_chars = Some(29);
        resized[3].expand = false;
        assert_eq!(
            editor.change_columns(2, &resized, ColumnChange::Resize(3, 29)),
            Ok(false)
        );

        let restored = Layout::from_json(&editor.layout().to_json().unwrap()).unwrap();
        assert_eq!(restored.version, 1);
        let Kind::Split { children, .. } = &restored.root.kind else {
            panic!("expected split");
        };
        assert_eq!(columns(&children[0].kind), resized.as_slice());
        assert_eq!(columns(&children[1].kind), baseline.as_slice());
        assert!(editor.undo());
        assert_eq!(editor.layout(), &layout);
        assert!(
            !editor.undo(),
            "no invalid, stale or no-op resize created history"
        );
    }

    #[test]
    fn classic_uses_a_flat_compact_band_without_reinterpreting_existing_layouts() {
        let classic = Layout::preset(Preset::Classic);
        let Kind::PlaylistColumns { settings } = &classic.root.kind else {
            panic!("Classic must specify its own playlist settings");
        };
        assert!(!settings.grouped && settings.grouping.is_some());
        assert_eq!(
            settings
                .columns
                .iter()
                .map(|column| column.width_chars)
                .collect::<Vec<_>>(),
            [Some(5), Some(17), Some(6), Some(17), Some(10)]
        );
        assert_eq!(
            settings
                .columns
                .iter()
                .map(|column| column.expand)
                .collect::<Vec<_>>(),
            [false, false, false, true, false]
        );
        let normal = crate::playlist::PlaylistSettings::default();
        assert!(normal.grouped && normal.columns[3].expand);
        assert!(normal
            .columns
            .iter()
            .all(|column| column.width_chars.is_none()));
        for preset in [Preset::Library, Preset::Audiophile] {
            let json = String::from_utf8(Layout::preset(preset).to_json().unwrap()).unwrap();
            assert!(!json.contains("width_chars") && !json.contains("grouped"));
        }
        let legacy = Layout::from_json(
            br#"{
            "version":1,"root":{"id":1,"kind":{"type":"playlist_columns","settings":{
              "columns":[{"title":"My title","format":"%title%","expand":true}],
              "grouping":{"key":"%genre%","label":"%genre%"}
            }}}
        }"#,
        )
        .unwrap();
        let Kind::PlaylistColumns { settings } = &legacy.root.kind else {
            panic!()
        };
        assert!(settings.grouped);
        assert_eq!(settings.columns[0].width_chars, None);
        assert!(settings.columns[0].expand);
        assert_eq!(settings.grouping.as_ref().unwrap().key, "%genre%");
        let json = String::from_utf8(legacy.to_json().unwrap()).unwrap();
        assert!(!json.contains("width_chars") && !json.contains("grouped"));
    }

    #[test]
    fn column_edit_preserves_settings_and_rejects_stale_selection() {
        use crate::playlist::Alignment;

        let classic = Layout::preset(Preset::Classic);
        let Kind::PlaylistColumns { settings: before } = &classic.root.kind else {
            panic!()
        };
        let mut editor = Editor::new(classic.clone()).unwrap();
        let column = &before.columns[3];
        let replacement = column
            .edited("Credits", "%artist%", Alignment::Center)
            .unwrap()
            .with_sort_format("%album%")
            .unwrap();
        assert!(editor
            .change_columns(
                1,
                &before.columns,
                ColumnChange::Replace(3, replacement.clone())
            )
            .unwrap());
        assert!(editor
            .change_columns(
                1,
                &before.columns,
                ColumnChange::Replace(3, replacement.clone())
            )
            .is_err());
        let mut current = before.columns.clone();
        current[3] = replacement.clone();
        assert!(!editor
            .change_columns(1, &current, ColumnChange::Replace(3, replacement.clone()))
            .unwrap());
        let edited = Layout::from_json(&editor.layout().to_json().unwrap()).unwrap();
        let Kind::PlaylistColumns { settings: after } = &edited.root.kind else {
            panic!()
        };
        let mut expected = before.clone();
        expected.columns[3] = replacement;
        assert_eq!(after, &expected);
        assert_eq!(after.columns[3].width_chars, column.width_chars);
        assert_eq!(after.columns[3].expand, column.expand);
        assert_eq!(after.columns[3].alignment(), Alignment::Center);
        assert_eq!(after.columns[3].sort_expression(), Some("%album%"));
        assert_eq!(after.columns[4].alignment(), Alignment::Right);
        assert!(editor.undo());
        assert_eq!(editor.layout(), &classic);
        assert!(editor.redo());
        assert_eq!(editor.layout(), &edited);
    }

    #[test]
    fn column_membership_keeps_exact_slots_and_undo_without_removing_the_last_text() {
        let classic = Layout::preset(Preset::Classic);
        let settings = |layout: &Layout| {
            let Kind::PlaylistColumns { settings } = &layout.root.kind else {
                panic!()
            };
            settings.clone()
        };
        let original = settings(&classic);
        let mut editor = Editor::new(classic.clone()).unwrap();
        let extra = original.columns[3]
            .edited("Title", "%album%", crate::playlist::Alignment::Center)
            .unwrap();
        assert!(editor
            .change_columns(1, &original.columns, ColumnChange::Insert(3, extra.clone()))
            .unwrap());
        let mut added = original.clone();
        added.columns.insert(3, extra);
        assert_eq!(settings(editor.layout()), added);
        assert_eq!(added.columns[4].format, "%title%");
        assert!(
            editor
                .change_columns(1, &original.columns, ColumnChange::Remove(3))
                .is_err(),
            "stale menu must not remove the inserted occurrence"
        );
        assert!(
            editor
                .change_columns(1, &added.columns, ColumnChange::Remove(0))
                .is_err(),
            "playback indicator remains a distinct, reserved column"
        );
        assert!(editor
            .change_columns(1, &added.columns, ColumnChange::Remove(3))
            .unwrap());
        assert_eq!(editor.layout(), &classic);
        assert!(editor.undo());
        assert_eq!(settings(editor.layout()), added);
        let roundtrip = Layout::from_json(&editor.layout().to_json().unwrap()).unwrap();
        assert_eq!(settings(&roundtrip), added);
        assert!(editor.redo());
        assert_eq!(editor.layout(), &classic);

        let mut only = original.clone();
        only.columns
            .retain(|column| column.is_playback_marker() || column.title == "Title");
        editor
            .replace(
                1,
                Kind::PlaylistColumns {
                    settings: only.clone(),
                },
            )
            .unwrap();
        assert!(editor
            .change_columns(1, &only.columns, ColumnChange::Remove(1))
            .is_err());
        let title = only.columns[1].clone();
        assert!(editor
            .change_columns(1, &only.columns, ColumnChange::Insert(3, title.clone()))
            .is_err());
        only.columns
            .resize(crate::playlist::MAX_COLUMNS, title.clone());
        editor
            .replace(
                1,
                Kind::PlaylistColumns {
                    settings: only.clone(),
                },
            )
            .unwrap();
        assert!(editor
            .change_columns(1, &only.columns, ColumnChange::Insert(0, title))
            .is_err());
        assert_eq!(settings(editor.layout()), only);
    }

    #[test]
    fn an_explicit_group_toggle_keeps_columns_and_survives_roundtrip_and_undo() {
        let flat = Layout::preset(Preset::Classic);
        let mut editor = Editor::new(flat.clone()).unwrap();
        assert!(!editor.set_grouped(1, false).unwrap());
        assert!(!editor.undo());
        assert!(editor.set_grouped(1, true).unwrap());
        let grouped = editor.layout().clone();
        let (Kind::PlaylistColumns { settings: before }, Kind::PlaylistColumns { settings: after }) =
            (&flat.root.kind, &grouped.root.kind)
        else {
            panic!()
        };
        assert_eq!(before.grouping, after.grouping);
        assert_eq!(before.columns, after.columns);
        assert!(after.grouped);
        assert_eq!(
            Layout::from_json(&grouped.to_json().unwrap()).unwrap(),
            grouped
        );
        assert!(editor.undo());
        assert_eq!(editor.layout(), &flat);
        assert!(editor.redo());
        assert_eq!(editor.layout(), &grouped);

        let mut compact = Editor::new(Layout::preset(Preset::Compact)).unwrap();
        assert!(compact.set_grouped(1, true).is_err());
        let mut library = Editor::new(Layout::preset(Preset::Library)).unwrap();
        let old = library.layout().clone();
        assert!(library.set_grouped(4, false).unwrap());
        assert_eq!(library.layout().root.children()[0], old.root.children()[0]);
        let Kind::PlaylistColumns { settings } =
            &library.layout().root.children()[1].children()[0].kind
        else {
            panic!()
        };
        assert!(!settings.grouped);
    }

    #[test]
    fn repeated_nodes_do_not_replace_current_layout() {
        let mut layout = Layout::preset(Preset::Library);
        if let Kind::Split { children, .. } = &mut layout.root.kind {
            children[0].id = layout.root.id;
        }
        assert!(layout.validate().is_err());
    }

    #[test]
    fn design_edits_are_transactional_and_reversible() {
        let mut base = Editor::new(Layout::preset(Preset::Classic)).unwrap();
        base.split(1, true, Kind::Controls).unwrap();
        let original = base.layout().clone();
        let mut editor = Editor::new(original.clone()).unwrap();
        editor.split(3, false, Kind::LibraryTree).unwrap();
        editor.tabify(3, Kind::Lyrics).unwrap();
        let complex = editor.layout().clone();
        let [first, second] = complex.root.children() else {
            panic!("expected splitter");
        };
        assert_eq!(first.id, 1);
        let inner = &second.children()[0];
        let removed = inner.children()[1].id;
        editor.move_sibling(removed, false).unwrap();
        editor.remove(removed).unwrap();
        assert!(editor.remove(999).is_err());
        assert!(editor.undo());
        assert!(editor.undo());
        assert_eq!(editor.layout(), &complex);
        assert!(editor.redo());
        assert!(editor.undo());
        assert!(editor.undo());
        assert!(editor.undo());
        assert_eq!(editor.layout(), &original);
    }
}
