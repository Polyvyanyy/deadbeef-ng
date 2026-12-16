//! Built-in album, artist and genre trees over the existing media index.
use super::{Arc, BTreeMap, Library, TagMap, Track, TrackKey};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TreePreset {
    /// Album and disc branches start directly at the root.
    Albums,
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
    preset: TreePreset,
    entries: BTreeMap<Option<String>, Category>,
}

impl PresetQuery {
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Albums has no visible category level. Start at albums instead.
    pub fn categories(
        &self,
        offset: usize,
        limit: usize,
    ) -> impl Iterator<Item = (&Option<String>, usize)> {
        self.entries
            .values()
            .filter(move |_| self.preset != TreePreset::Albums)
            .skip(offset)
            .take(limit)
            .map(|group| (&group.label, group.track_count))
    }

    /// Use category None for the root of the Albums preset.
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
            PresetKey::Category(_) if self.preset == TreePreset::Albums => Vec::new(),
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
    /// Query a built-in tree with individually addressable track leaves.
    /// Albums starts at the album level; Artists and Genres have a parent
    /// category level. No files are rescanned and other views are unaffected.
    pub fn query_preset(&self, preset: TreePreset, words: &str) -> PresetQuery {
        let mut entries = BTreeMap::<Option<String>, Category>::new();
        for file in self.matching_files(words) {
            let tags = &file.tags;
            let artist = album_artist(tags);
            let label = match preset {
                TreePreset::Albums => None,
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
            preset,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{File, RootIndex, TrackRange};

    fn indexed(uri: &str, artist: &str, disc: &str, number: &str, start: u64) -> File {
        File::new(
            uri.into(),
            Track {
                key: TrackKey {
                    uri: uri.into(),
                    stream: None,
                    range: TrackRange {
                        start,
                        end: Some(start + 40),
                    },
                },
                sample_rate: Some(44_100),
                tags: [
                    ("album", "Shared"),
                    ("albumartist", artist),
                    ("disc", disc),
                    ("tracknumber", number),
                    ("title", "Same Title"),
                ]
                .into_iter()
                .map(|(key, value)| (key.into(), vec![value.into()]))
                .collect(),
                cue: None,
            },
        )
    }

    #[test]
    fn albums_starts_at_distinct_album_discs_and_selects_exact_filtered_ranges() {
        let library = Library {
            files: BTreeMap::from([(
                "/synthetic".into(),
                RootIndex::Legacy(vec![
                    indexed("/synthetic/image.flac", "Aster", "1", "10/12", 0),
                    indexed("/synthetic/image.flac", "ASTER", "1", "2/12", 40),
                    indexed("/synthetic/disc-two.flac", "Aster", "2", "1", 0),
                    indexed("/synthetic/birch.flac", "Birch", "1", "1", 0),
                ]),
            )]),
            revision: 9,
            ..Library::default()
        };

        let query = library.query_preset(TreePreset::Albums, "shared");
        assert_eq!(query.revision(), 9);
        assert!(query.categories(0, 10).next().is_none());
        assert!(query.selection(&PresetKey::Category(None)).is_empty());
        let albums = query.albums(&None, 0, 10).collect::<Vec<_>>();
        assert_eq!(albums.len(), 3);
        let expected = [("Aster", "1", 2), ("Aster", "2", 1), ("Birch", "1", 1)];
        for ((album, tracks), (artist, disc, count)) in albums.iter().zip(expected) {
            assert_eq!(album.artist.as_deref(), Some(artist));
            assert_eq!(album.disc.as_deref(), Some(disc));
            assert_eq!(album.title.as_deref(), Some("Shared"));
            assert_eq!(*tracks, count);
        }
        assert_eq!(query.albums(&None, 1, 1).collect::<Vec<_>>(), [albums[1]]);
        assert!(query.albums(&Some("Aster".into()), 0, 10).next().is_none());

        let first_album = albums[0].0;
        let album_selection = PresetKey::Album {
            category: None,
            album: first_album.clone(),
        };
        let selected = query.selection(&album_selection);
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].key.uri, selected[1].key.uri);
        assert_eq!(selected[0].key.range.start, 40);
        assert_eq!(selected[1].key.range.start, 0);
        let first_leaf = query.tracks(&None, first_album, 0, 1).next().unwrap();
        let track_selection = PresetKey::Track {
            category: None,
            album: first_album.clone(),
            track: first_leaf.key.clone(),
        };
        assert_eq!(query.selection(&track_selection), [Arc::clone(first_leaf)]);
        assert!(query
            .selection(&PresetKey::Track {
                category: None,
                album: albums[1].0.clone(),
                track: first_leaf.key.clone(),
            })
            .is_empty());

        let filtered = library.query_preset(TreePreset::Albums, "BIRCH shared");
        assert_eq!(
            filtered.albums(&None, 0, 10).collect::<Vec<_>>(),
            [albums[2]]
        );
        assert!(filtered.selection(&track_selection).is_empty());
    }
}
