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
    History,
    Log,
    Controls,
    TrackProperties,
}

#[derive(Clone, Copy, Debug)]
pub enum Preset {
    Classic,
    Compact,
    Library,
    Audiophile,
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
        let root = match preset {
            Preset::Classic => split(1, true, 0.16, node(2, Controls), node(3, Playlist)),
            Preset::Compact => node(1, Controls),
            Preset::Library => split(
                1,
                false,
                0.28,
                node(2, LibraryTree),
                node(
                    3,
                    Tabs {
                        children: vec![node(4, Playlist), node(5, CoverGrid)],
                    },
                ),
            ),
            Preset::Audiophile => split(
                1,
                true,
                0.70,
                node(2, Playlist),
                node(
                    3,
                    Tabs {
                        children: vec![node(4, Spectrum), node(5, Waveform)],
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
    fn repeated_nodes_do_not_replace_current_layout() {
        let mut layout = Layout::preset(Preset::Classic);
        if let Kind::Split { children, .. } = &mut layout.root.kind {
            children[0].id = layout.root.id;
        }
        assert!(layout.validate().is_err());
    }
}
