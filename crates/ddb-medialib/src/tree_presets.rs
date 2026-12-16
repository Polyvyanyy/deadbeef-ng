//! Built-in artist and genre trees over the existing media index.
use super::{Arc, BTreeMap, Library, TagMap, Track, TrackKey};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TreePreset {
    Artists,
    Genres,
}

/// Separate album grouping fields, not a concatenated display label.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct PresetAlbumKey {
    pub artist: Option<String>,
    pub disc: Option<String>,
    pub title: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PresetKey {
    Category(Option<String>),
    Album {
        category: Option<String>,
        album: PresetAlbumKey,
    },
    Track {
        category: Option<String>,
        album: PresetAlbumKey,
        track: TrackKey,
    },
}

#[derive(Default)]
struct Category {
    label: Option<String>,
    albums: BTreeMap<PresetAlbumKey, Album>,
    track_count: usize,
}

struct Album {
    key: PresetAlbumKey,
    tracks: Vec<Arc<Track>>,
}

/// Immutable filtered tree for one library revision. Missing tags keep their
/// own identity (render as "<?>" if desired); labels are not selection paths.
pub struct PresetQuery {
    revision: u64,
    entries: BTreeMap<Option<String>, Category>,
}

impl PresetQuery {
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn categories(
        &self,
        offset: usize,
        limit: usize,
    ) -> impl Iterator<Item = (&Option<String>, usize)> {
        self.entries
            .values()
            .skip(offset)
            .take(limit)
            .map(|group| (&group.label, group.track_count))
    }

    pub fn albums<'a>(
        &'a self,
        category: &Option<String>,
        offset: usize,
        limit: usize,
    ) -> impl Iterator<Item = (&'a PresetAlbumKey, usize)> + 'a {
        self.entries
            .get(&fold(category))
            .into_iter()
            .flat_map(|group| group.albums.values())
            .skip(offset)
            .take(limit)
            .map(|album| (&album.key, album.tracks.len()))
    }

    pub fn tracks<'a>(
        &'a self,
        category: &Option<String>,
        album: &PresetAlbumKey,
        offset: usize,
        limit: usize,
    ) -> impl Iterator<Item = &'a Arc<Track>> + 'a {
        self.album(category, album)
            .into_iter()
            .flat_map(|album| album.tracks.iter())
            .skip(offset)
            .take(limit)
    }

    pub fn selection(&self, key: &PresetKey) -> Vec<Arc<Track>> {
        match key {
            PresetKey::Category(category) => self
                .entries
                .get(&fold(category))
                .into_iter()
                .flat_map(|group| group.albums.values())
                .flat_map(|album| album.tracks.iter().cloned())
                .collect(),
            PresetKey::Album { category, album } => self
                .album(category, album)
                .map_or_else(Vec::new, |album| album.tracks.clone()),
            PresetKey::Track {
                category,
                album,
                track,
            } => self
                .tracks(category, album, 0, usize::MAX)
                .find(|row| &row.key == track)
                .cloned()
                .into_iter()
                .collect(),
        }
    }

    fn album(&self, category: &Option<String>, album: &PresetAlbumKey) -> Option<&Album> {
        self.entries
            .get(&fold(category))?
            .albums
            .get(&album.folded())
    }
}

impl Library {
    /// Query a two-level built-in preset, with individually addressable track
    /// leaves. This does not rescan files or change the smart or flat views.
    pub fn query_preset(&self, preset: TreePreset, words: &str) -> PresetQuery {
        let mut entries = BTreeMap::<Option<String>, Category>::new();
        for file in self.matching_files(words) {
            let tags = &file.tags;
            let artist = album_artist(tags);
            let label = match preset {
                TreePreset::Artists => artist.clone(),
                TreePreset::Genres => first_values(tags, &["genre"]),
            };
            let group = entries.entry(fold(&label)).or_insert_with(|| Category {
                label,
                ..Category::default()
            });
            let album = PresetAlbumKey {
                artist,
                disc: first_values(tags, &["disc", "discnumber", "disc number"]),
                title: first_values(tags, &["album", "venue"]),
            };
            group.track_count += 1;
            group
                .albums
                .entry(album.folded())
                .or_insert_with(|| Album {
                    key: album,
                    tracks: Vec::new(),
                })
                .tracks
                .push(Arc::new(file.track()));
        }
        for group in entries.values_mut() {
            for album in group.albums.values_mut() {
                album.tracks.sort_by_cached_key(|track| track_order(track));
            }
        }
        PresetQuery {
            revision: self.revision(),
            entries,
        }
    }
}

impl PresetAlbumKey {
    fn folded(&self) -> Self {
        Self {
            artist: fold(&self.artist),
            disc: fold(&self.disc),
            title: fold(&self.title),
        }
    }
}

fn fold(text: &Option<String>) -> Option<String> {
    text.as_deref().map(str::to_ascii_lowercase)
}

fn album_artist(tags: &TagMap) -> Option<String> {
    first_values(
        tags,
        &[
            "album artist",
            "albumartist",
            "band",
            "artist",
            "composer",
            "performer",
        ],
    )
}

fn field_values<'a>(tags: &'a TagMap, key: &str) -> Option<&'a [String]> {
    tags.get(key)
        .or_else(|| {
            tags.iter()
                .find_map(|(name, values)| name.eq_ignore_ascii_case(key).then_some(values))
        })
        .map(Vec::as_slice)
}

// A multi-value title-format field contributes one label, in tag order.
fn first_values(tags: &TagMap, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        let mut values = field_values(tags, key)?
            .iter()
            .map(|s| s.trim())
            .filter(|value| !value.is_empty());
        let first = values.next()?;
        Some(values.fold(first.to_owned(), |mut output, next| {
            output.push_str(", ");
            output.push_str(next);
            output
        }))
    })
}

fn track_order(track: &Track) -> (Option<u64>, String) {
    let number = ["track", "tracknumber", "track number"]
        .iter()
        .filter_map(|key| field_values(&track.tags, key))
        .flatten()
        .find_map(|value| value.split('/').next()?.trim().parse().ok());
    let title = first_values(&track.tags, &["title"])
        .or_else(|| {
            std::path::Path::new(&track.key.uri)
                .file_stem()?
                .to_str()
                .map(str::to_owned)
        })
        .unwrap_or_default()
        .to_ascii_lowercase();
    (number, title)
}
