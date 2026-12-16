//! Built-in library tree modes with scoped, immutable branch pages.
use super::{lock, MediaLibrary, PAGE};
use ddb_core::{
    config::Preferences,
    tf::{Context, Program},
};
use ddb_gtk4::files::{LibraryPresetKey as UiKey, LibraryPresetNode, LibraryViewPreset as View};
use ddb_medialib::{Library, PresetAlbumKey, PresetKey, PresetQuery, TreePreset};
use ddb_plugin_api::Track;
use std::{
    io,
    sync::{Arc, OnceLock, Weak},
};

pub(super) struct PresetCache {
    index: Weak<Library>,
    preset: TreePreset,
    filter: String,
    query: Arc<PresetQuery>,
}

fn tree_preset(view: View) -> io::Result<TreePreset> {
    match view {
        View::Artists => Ok(TreePreset::Artists),
        View::Genres => Ok(TreePreset::Genres),
        View::Albums => Ok(TreePreset::Albums),
        View::Folders => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Folder view does not have artist or genre nodes",
        )),
    }
}

fn preset_key(node: UiKey) -> PresetKey {
    match node {
        UiKey::Category(category) => PresetKey::Category(category),
        UiKey::Album {
            category,
            artist,
            title,
            disc,
        } => PresetKey::Album {
            category,
            album: PresetAlbumKey {
                artist,
                title,
                disc,
            },
        },
        UiKey::Track {
            category,
            artist,
            title,
            disc,
            track,
        } => PresetKey::Track {
            category,
            album: PresetAlbumKey {
                artist,
                title,
                disc,
            },
            track,
        },
    }
}

fn album_label(album: &PresetAlbumKey) -> String {
    let artist = album.artist.as_deref().unwrap_or("Unknown Artist");
    let title = album.title.as_deref().unwrap_or("Unknown Album");
    match &album.disc {
        Some(disc) => format!("{artist} · {title} (Disc {disc})"),
        None => format!("{artist} · {title}"),
    }
}

pub(super) fn track_label(track: &Track) -> String {
    let title = track
        .tags
        .get("title")
        .and_then(|values| values.first())
        .filter(|value| !value.is_empty())
        .cloned()
        .or_else(|| {
            let path = ddb_vfs::local_path(&track.key.uri).ok()?;
            Some(path.file_name()?.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "Untitled".into());
    static NUMBER: OnceLock<Option<Program>> = OnceLock::new();
    let number = NUMBER
        .get_or_init(|| Program::compile("%track number%").ok())
        .as_ref()
        .and_then(|program| {
            program
                .render(&Context {
                    track: Some(track),
                    ..Context::default()
                })
                .ok()
        })
        .map(|display| display.text)
        .filter(|text| !text.is_empty());
    match number {
        Some(number) => format!("{number}. {title}"),
        None => title,
    }
}

fn album_nodes(
    query: &PresetQuery,
    category: Option<String>,
    offset: usize,
) -> Vec<LibraryPresetNode> {
    query
        .albums(&category, offset, PAGE)
        .map(|(album, track_count)| LibraryPresetNode {
            key: UiKey::Album {
                category: category.clone(),
                artist: album.artist.clone(),
                title: album.title.clone(),
                disc: album.disc.clone(),
            },
            title: album_label(album),
            track_count,
            expandable: true,
        })
        .collect()
}

pub(super) fn library_changed() -> io::Error {
    io::Error::other("Library results changed; refresh before selecting")
}

impl MediaLibrary {
    pub(crate) fn load_view_preset(&self) -> io::Result<View> {
        let prefs = Preferences::load(&self.paths.preferences)?;
        Ok(
            match prefs
                .components
                .get("medialib")
                .and_then(|section| section.get("tree_preset"))
                .and_then(|value| value.as_str())
            {
                Some("artists") => View::Artists,
                Some("genres") => View::Genres,
                Some("albums") => View::Albums,
                _ => View::Folders,
            },
        )
    }

    pub(crate) fn save_view_preset(&self, view: View) -> io::Result<View> {
        let mut prefs = Preferences::load(&self.paths.preferences)?;
        let name = match view {
            View::Folders => "folders",
            View::Artists => "artists",
            View::Genres => "genres",
            View::Albums => "albums",
        };
        prefs.set(Some("medialib"), "tree_preset", name.into());
        prefs.save(&self.paths.preferences)?;
        Ok(view)
    }

    fn tree_query(
        &self,
        index: &Arc<Library>,
        view: View,
        filter: &str,
    ) -> io::Result<Arc<PresetQuery>> {
        if filter.len() > 2048 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Library filter exceeds 2048 bytes",
            ));
        }
        let preset = tree_preset(view)?;
        let weak = Arc::downgrade(index);
        if let Some(cached) = lock(&self.preset_query).as_ref().filter(|cached| {
            Weak::ptr_eq(&cached.index, &weak) && cached.preset == preset && cached.filter == filter
        }) {
            return Ok(cached.query.clone());
        }
        let query = Arc::new(index.query_preset(preset, filter));
        self.with_current_index(index, || {
            lock(&self.preset_query).replace(PresetCache {
                index: weak,
                preset,
                filter: filter.to_owned(),
                query: query.clone(),
            });
            Ok(query)
        })
    }

    pub(super) fn select_tree_preset(
        &self,
        index: &Arc<Library>,
        view: View,
        filter: &str,
        node: UiKey,
    ) -> io::Result<Vec<Arc<Track>>> {
        Ok(self
            .tree_query(index, view, filter)?
            .selection(&preset_key(node)))
    }

    pub(crate) fn preset_children(
        &self,
        view: View,
        filter: &str,
        parent: Option<UiKey>,
        revision: Option<u64>,
        offset: usize,
    ) -> io::Result<(u64, Vec<LibraryPresetNode>)> {
        let index = self.index();
        if revision.is_some_and(|revision| revision != index.revision()) {
            return Err(library_changed());
        }
        let query = self.tree_query(&index, view, filter)?;
        let nodes = match parent.map(preset_key) {
            None if view == View::Albums => album_nodes(&query, None, offset),
            None => query
                .categories(offset, PAGE)
                .map(|(category, track_count)| LibraryPresetNode {
                    key: UiKey::Category(category.clone()),
                    title: category
                        .as_deref()
                        .unwrap_or(match view {
                            View::Genres => "Unknown Genre",
                            _ => "Unknown Artist",
                        })
                        .into(),
                    track_count,
                    expandable: true,
                })
                .collect(),
            Some(PresetKey::Category(category)) => album_nodes(&query, category, offset),
            Some(PresetKey::Album { category, album }) => query
                .tracks(&category, &album, offset, PAGE)
                .map(|track| LibraryPresetNode {
                    key: UiKey::Track {
                        category: category.clone(),
                        artist: album.artist.clone(),
                        title: album.title.clone(),
                        disc: album.disc.clone(),
                        track: track.key.clone(),
                    },
                    title: track_label(track),
                    track_count: 1,
                    expandable: false,
                })
                .collect(),
            Some(PresetKey::Track { .. }) => Vec::new(),
        };
        self.with_current_index(&index, || Ok((query.revision(), nodes)))
    }
}
