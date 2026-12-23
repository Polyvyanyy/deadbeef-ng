//! Own the local library state and its background scans.
mod custom;
mod folders;
mod lifecycle;
mod presets;
mod scan_state;
mod stock;

use crate::{playback, smart_playlists::Drafts};
use ddb_core::{
    config::{Paths, Preferences},
    Command, Control, Player,
};
use ddb_gtk4::files::{
    LibraryArtwork, LibraryGroup, LibraryGroupKey, LibraryPage, LibrarySelection, LibraryViewPreset,
};
use ddb_medialib::{AlbumKey, Group, GroupKey, Library, ProbedTrack};
use ddb_plugin_api::{Format, PlaylistId};
pub(crate) use lifecycle::{LibraryMode, LibraryStatus};
use scan_state::{Publication, Scope};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64},
        Arc, Condvar, Mutex,
    },
};

const SELECTION: &str = "Media Library Selection";
const PAGE: usize = 512;
pub(crate) const MAX_PREVIEW_SOURCE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_RAW_PREVIEW_BYTES: u64 = 16 * 1024 * 1024;
const THUMB_THRESHOLD_BYTES: u64 = 1024 * 1024;
const THUMB_MAX_EDGE: i32 = 512;

pub struct MediaLibrary {
    paths: Paths,
    thumb_dir: Option<PathBuf>,
    roots: Mutex<Scope>,
    index: Mutex<Publication>,
    scanning: AtomicBool,
    scan_done: AtomicU64,
    scan_total: AtomicU64,
    cancellation: AtomicU64,
    lifecycle_wake: Condvar,
    selection: Mutex<Option<PlaylistId>>,
    pub drafts: Mutex<Drafts>,
    preset_query: Mutex<Option<presets::PresetCache>>,
    folder_query: Mutex<Option<folders::FolderCache>>,
    custom_access: Mutex<()>,
    custom_query: Mutex<Option<custom::CustomCache>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl MediaLibrary {
    pub fn start(
        paths: Paths,
        thumb_dir: Option<PathBuf>,
        prefs: &Preferences,
        stop: Arc<AtomicBool>,
        player: Arc<Player>,
    ) -> Arc<Self> {
        let settings = prefs.components.get("medialib");
        let follow_links = settings
            .and_then(|cfg| cfg.get("follow_links"))
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let roots = Scope::new(
            settings
                .and_then(|cfg| cfg.get("roots"))
                .and_then(|value| value.as_array())
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_str())
                .map(PathBuf::from)
                .filter(|path| path.is_absolute()),
            follow_links,
        );
        let selection = settings
            .and_then(|cfg| cfg.get("selection_tab"))
            .and_then(|value| value.as_u64())
            .map(PlaylistId);
        let startup = settings
            .and_then(|cfg| cfg.get("scan_on_startup"))
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let enabled = crate::preferences::library_enabled(prefs);
        let cached_index = if enabled {
            Library::load(&paths.session.with_file_name("library.json"))
                .ok()
                .map(|mut index| {
                    index.retain_roots(&roots);
                    index
                })
        } else {
            None
        };
        let scan_on_launch = enabled && startup && !roots.is_empty();
        let library = Arc::new(Self::with_lifecycle(
            paths,
            thumb_dir,
            roots,
            cached_index,
            selection,
            enabled,
            scan_on_launch,
        ));
        let worker = library.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("media-library".into())
            .spawn(move || worker.watch(stop, &player))
        {
            lock(&library.index).worker_available = false;
            eprintln!("deadbeef-ng: media library worker unavailable: {error}");
        }
        library
    }

    #[cfg(test)]
    fn from_snapshot(
        paths: Paths,
        roots: Scope,
        index: Library,
        selection: Option<PlaylistId>,
    ) -> Self {
        Self::with_lifecycle(paths, None, roots, Some(index), selection, true, false)
    }

    fn with_lifecycle(
        paths: Paths,
        thumb_dir: Option<PathBuf>,
        roots: Scope,
        index: Option<Library>,
        selection: Option<PlaylistId>,
        enabled: bool,
        scan_on_launch: bool,
    ) -> Self {
        Self {
            paths,
            thumb_dir,
            roots: Mutex::new(roots),
            index: Mutex::new(Publication::new(index, enabled, scan_on_launch)),
            scanning: AtomicBool::new(false),
            scan_done: AtomicU64::new(0),
            scan_total: AtomicU64::new(0),
            cancellation: AtomicU64::new(0),
            lifecycle_wake: Condvar::new(),
            selection: Mutex::new(selection),
            drafts: Mutex::default(),
            preset_query: Mutex::default(),
            folder_query: Mutex::default(),
            custom_access: Mutex::default(),
            custom_query: Mutex::default(),
        }
    }

    pub(crate) fn thumb_dir(&self) -> Option<&Path> {
        self.thumb_dir.as_deref()
    }

    pub fn add(&self, path: &Path) -> io::Result<()> {
        lock(&self.index).check_active()?;
        let mut prefs = Preferences::load(&self.paths.preferences)?;
        let saved = prefs.components.get("medialib");
        let flag = |key, default| {
            saved
                .and_then(|settings| settings.get(key))
                .map_or(Ok(default), |value| {
                    value
                        .as_bool()
                        .ok_or_else(|| io::Error::other("Media Library settings are invalid"))
                })
        };
        if !flag("enabled", true)? {
            return Err(io::Error::other(
                "Media Library is disabled in Preferences.",
            ));
        }
        let follow_links = flag("follow_links", false)?;
        let scope = lock(&self.roots).clone();
        let current: Vec<_> = scope.iter().map(|root| root.path.clone()).collect();
        let saved_roots: Vec<PathBuf> = saved
            .and_then(|settings| settings.get("roots"))
            .map_or_else(
                || Ok(Vec::new()),
                |value| serde_json::from_value(value.clone()).map_err(io::Error::other),
            )?;
        // A failed/pending reconfiguration or a disabled running facade
        // must not let this old scope overwrite newer saved preferences.
        if saved_roots != current || follow_links != scope.follow_links {
            return Err(io::Error::other(
                "Saved media folders or link settings changed. Apply them before adding a folder.",
            ));
        }
        let path = path.canonicalize()?;
        if !path.is_dir() {
            return Err(io::Error::other("select a music folder"));
        }
        if current.contains(&path) {
            return Ok(());
        }
        let mut roots = current;
        roots.push(path);
        prefs.set(Some("medialib"), "roots", serde_json::to_value(&roots)?);
        // The App serializes this Preferences write and the subsequent scope
        // publication with ordinary Preferences Save.
        prefs.save(&self.paths.preferences)?;
        self.apply_saved_scan_configuration(roots, scope.follow_links)?;
        Ok(())
    }

    pub fn index(&self) -> Arc<Library> {
        lock(&self.index).index.clone()
    }

    pub(crate) fn ready_index(&self) -> io::Result<Arc<Library>> {
        let publication = lock(&self.index);
        publication.check_active()?;
        if !publication.ready() {
            let reason = if publication.automatic_scan
                || self.scanning.load(std::sync::atomic::Ordering::Acquire)
            {
                "Media Library settings changed; wait for the rescan and refresh."
            } else {
                "Media Library needs a rescan before browsing these folders."
            };
            return Err(io::Error::other(reason));
        }
        Ok(publication.index.clone())
    }

    /// Commit a preview only while the matching index publication is current.
    pub fn with_current_index<T>(
        &self,
        expected: &Arc<Library>,
        run: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        let index = lock(&self.index);
        index.check_active()?;
        if !index.ready() || !Arc::ptr_eq(expected, &index.index) {
            return Err(io::Error::other(
                "The library changed after Preview. Preview again.",
            ));
        }
        run()
    }

    pub fn revision(&self) -> u64 {
        lock(&self.index).index.revision()
    }

    pub fn groups(&self, albums: bool, filter: &str, offset: usize) -> io::Result<LibraryPage> {
        let (roots, index) = {
            let roots = lock(&self.roots);
            (roots.clone(), self.ready_index()?)
        };
        let results = if albums {
            Arc::new(index.query(Group::Album, filter))
        } else {
            self.folder_query(&index, filter)
        };
        let mut groups: Vec<LibraryGroup> = results
            .groups(offset, PAGE + 1)
            .filter_map(|(key, track_count)| {
                let (ui_key, artwork) = match key {
                    // Images are resolved only for realized GTK tiles, not
                    // for every album in a possibly large filtered page.
                    GroupKey::Album(album) => (
                        LibraryGroupKey::Album {
                            artist: album.artist.clone(),
                            title: album.title.clone(),
                        },
                        None,
                    ),
                    GroupKey::Folder(path) => {
                        let root = roots
                            .iter()
                            .filter(|root| path.starts_with(&root.path))
                            .max_by_key(|root| root.path.components().count())?;
                        (
                            LibraryGroupKey::Folder {
                                root: root.path.clone(),
                                path: path.clone(),
                            },
                            None,
                        )
                    }
                    GroupKey::Name(_) => return None,
                };
                Some(LibraryGroup {
                    key: ui_key,
                    track_count,
                    artwork,
                })
            })
            .collect();
        let has_more = groups.len() > PAGE;
        groups.truncate(PAGE);
        self.with_current_index(&index, || {
            Ok(LibraryPage {
                revision: index.revision(),
                groups,
                has_more,
            })
        })
    }

    pub fn artwork(&self, selection: LibrarySelection) -> io::Result<Option<LibraryArtwork>> {
        let LibraryGroupKey::Album { artist, title } = selection.key else {
            return Ok(None);
        };
        let index = self.ready_index()?;
        if index.revision() != selection.revision {
            return Ok(None);
        }
        let selected = index
            .query(Group::Album, &selection.filter)
            .selection([&GroupKey::Album(AlbumKey { artist, title })]);
        let Some(track) = selected.first() else {
            return Ok(None);
        };
        let file = ddb_vfs::local_path(&track.key.uri)?.canonicalize()?;
        let roots = lock(&self.roots).clone();
        let Some(root) = roots
            .iter()
            .filter(|root| file.starts_with(&root.path))
            .max_by_key(|root| root.path.components().count())
        else {
            return Ok(None);
        };
        let artwork = album_artwork_with_thumbs(&file, &root.path, self.thumb_dir.as_deref());
        // A removed root or new revision cannot publish an old thumbnail.
        // The index pointer and its configured root scope are published
        // together; readiness also rejects an in-flight settings change.
        self.with_current_index(&index, || Ok(artwork))
    }

    pub fn select(
        &self,
        player: &Player,
        selection: LibrarySelection,
        play: bool,
    ) -> io::Result<()> {
        let index = self.ready_index()?;
        if index.revision() != selection.revision {
            return Err(io::Error::other(
                "Library results changed; refresh before selecting.",
            ));
        }
        let mut custom = None;
        let mut focus_key = None;
        let tracks = match selection.key {
            LibraryGroupKey::CustomFolder { scope, node } => {
                return self.select_custom_folder(
                    player,
                    &index,
                    scope,
                    *node,
                    &selection.filter,
                    play,
                );
            }
            LibraryGroupKey::Stock { scope, node } => {
                return self.select_stock(player, &index, scope, *node, &selection.filter, play);
            }
            LibraryGroupKey::Preset {
                view: LibraryViewPreset::Custom(id),
                node,
            } => {
                let (record, tracks) =
                    self.select_custom_tree(&index, id, &selection.filter, node)?;
                custom = Some(record);
                tracks
            }
            LibraryGroupKey::Album { artist, title } => {
                let key = GroupKey::Album(AlbumKey { artist, title });
                let full = index.query(Group::Album, "").selection([&key]);
                if !selection.filter.trim().is_empty() {
                    let filtered = index
                        .query(Group::Album, &selection.filter)
                        .selection([&key]);
                    if !filtered.is_empty() && filtered.len() < full.len() {
                        focus_key = Some(filtered[0].key.clone());
                    }
                }
                full
            }
            LibraryGroupKey::Folder { root, path } => {
                self.check_unscoped_stock(LibraryViewPreset::Folders)?;
                self.select_folder(&index, &root, &path, &selection.filter)?
            }
            LibraryGroupKey::FolderTrack { root, path, track } => {
                self.check_unscoped_stock(LibraryViewPreset::Folders)?;
                self.select_folder_track(&index, &root, &path, &selection.filter, &track)?
            }
            LibraryGroupKey::Preset { view, node } => {
                self.check_unscoped_stock(view)?;
                self.select_tree_preset(&index, view, &selection.filter, node)?
            }
        };
        if let Some(record) = custom {
            return self.with_current_index(&index, || {
                self.with_custom_record(&record, || self.publish_selection(player, tracks, play))
            });
        }
        self.with_current_index(&index, || {
            self.publish_selection_focus(player, tracks, focus_key, play)
        })
    }

    fn select_folder(
        &self,
        index: &Arc<Library>,
        root: &Path,
        parent: &Path,
        filter: &str,
    ) -> io::Result<Vec<Arc<ddb_plugin_api::Track>>> {
        if !parent.starts_with(root) || !lock(&self.roots).iter().any(|item| item.path == root) {
            return Err(io::Error::other(
                "This library folder is no longer configured.",
            ));
        }
        let query = index.query(Group::Folder, filter);
        Ok(
            query.selection(query.groups(0, usize::MAX).filter_map(|(key, _)| {
                matches!(key, GroupKey::Folder(path) if path.starts_with(parent)).then_some(key)
            })),
        )
    }

    fn publish_selection(
        &self,
        player: &Player,
        tracks: Vec<Arc<ddb_plugin_api::Track>>,
        play: bool,
    ) -> io::Result<()> {
        self.publish_selection_focus(player, tracks, None, play)
    }

    fn publish_selection_focus(
        &self,
        player: &Player,
        tracks: Vec<Arc<ddb_plugin_api::Track>>,
        focus_key: Option<ddb_plugin_api::TrackKey>,
        play: bool,
    ) -> io::Result<()> {
        if tracks.is_empty() {
            return Err(io::Error::other(
                "This library selection has no matching tracks.",
            ));
        }
        let tracks: Vec<_> = tracks.into_iter().map(|track| (*track).clone()).collect();
        let mut selection = lock(&self.selection);
        let state = player.snapshot();
        let same_playing_selection = matches!(
            state.playhead.status,
            ddb_core::PlaybackStatus::Playing
                | ddb_core::PlaybackStatus::Buffering
                | ddb_core::PlaybackStatus::Paused
        ) && state.playing.as_ref().is_some_and(|playing| match &focus_key {
            Some(key) => &playing.key == key,
            None => tracks.iter().any(|track| track.key == playing.key),
        });
        let tab = match selection.filter(|id| {
            state
                .tabs
                .iter()
                .any(|tab| tab.id == *id && tab.title == SELECTION)
        }) {
            Some(tab) => tab,
            None => {
                let tab = player.create_tab(SELECTION)?;
                *selection = Some(tab);
                let mut prefs = Preferences::load(&self.paths.preferences)?;
                prefs.set(Some("medialib"), "selection_tab", tab.0.into());
                prefs.save(&self.paths.preferences)?;
                tab
            }
        };
        if state
            .tabs
            .iter()
            .find(|old| old.id == tab)
            .is_none_or(|old| {
                old.entries.len() != tracks.len()
                    || old
                        .entries
                        .iter()
                        .zip(&tracks)
                        .any(|(a, b)| a.track.as_ref() != b)
            })
        {
            player.apply(Command::Replace { tab, tracks })?;
        }
        let state = player.snapshot();
        let tab_view = state.tabs.iter().find(|t| t.id == tab);
        let focus_entry = focus_key.as_ref().and_then(|key| {
            tab_view
                .and_then(|t| t.entries.iter().find(|entry| &entry.track.key == key))
                .map(|entry| entry.id)
        });
        player.apply(Command::Select {
            tab,
            entries: focus_entry.into_iter().collect(),
        })?;
        if play && !same_playing_selection {
            if let Some(target_id) =
                focus_entry.or_else(|| tab_view.and_then(|t| t.entries.first()).map(|e| e.id))
            {
                player.apply(Command::PlayEntry(target_id))?;
            }
        }
        Ok(())
    }

    pub fn scan(&self) -> io::Result<()> {
        self.scan_for(None)
    }

    fn scan_for(&self, expected: Option<lifecycle::WatchScope>) -> io::Result<()> {
        lock(&self.index).check_active()?;
        let options = crate::files::cue_options().map_err(|error| {
            io::Error::other(format!("Media Library scan was not changed: {error}"))
        })?;
        self.scan_with_for(expected, |path| probe_file(path, &options))
    }
}

/// Import and index the format from the same native decoder open. Each
/// imported image is probed once even when it yields several CUE ranges.
fn read_embedded_artwork(canonical: &Path) -> io::Result<Option<Vec<u8>>> {
    const MAX_EMBEDDED: usize = 4 * 1024 * 1024;
    let uri = canonical
        .to_str()
        .ok_or_else(|| io::Error::other("Non-UTF-8 artwork path"))?;
    let (source, _) = ddb_vfs::open_local_with_metadata(uri)?;
    let tags = ddb_tags::read(
        source,
        &ddb_tags::Options {
            include_artwork: true,
            ..Default::default()
        },
    )?;
    let raster = |pic: &ddb_tags::Artwork| {
        let bytes = &pic.bytes;
        bytes.len() <= MAX_EMBEDDED
            && (bytes.starts_with(b"\x89PNG\r\n\x1a\n")
                || bytes.starts_with(b"\xff\xd8\xff")
                || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP".as_slice())))
    };
    Ok(tags
        .artwork
        .into_iter()
        .filter(raster)
        .min_by_key(|pic| u8::from(pic.picture_type != 3))
        .map(|pic| pic.bytes))
}

fn thumb_cache_path(thumb_dir: &Path, source: &Path, meta: &std::fs::Metadata) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let fnv = |seed: u64, bytes: &[u8]| -> u64 {
        let mut h = seed;
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h
    };
    let mut key = Vec::new();
    key.extend_from_slice(source.as_os_str().as_bytes());
    key.extend_from_slice(&meta.len().to_le_bytes());
    key.extend_from_slice(&meta.mtime().to_le_bytes());
    key.extend_from_slice(&meta.mtime_nsec().to_le_bytes());
    let h1 = fnv(0xcbf2_9ce4_8422_2325, &key);
    let h2 = fnv(0x8422_2325_cbf2_9ce4, &key);
    thumb_dir.join(format!("{h1:016x}{h2:016x}.jpg"))
}

pub(crate) fn ensure_preview_thumbnail(source: &Path, thumb_dir: Option<&Path>) -> Option<PathBuf> {
    let meta = std::fs::metadata(source).ok()?;
    let len = meta.len();
    if len <= THUMB_THRESHOLD_BYTES {
        return Some(source.to_path_buf());
    }
    if let Some(dir) = thumb_dir {
        let dest = thumb_cache_path(dir, source, &meta);
        if dest.is_file() {
            return Some(dest);
        }
        match ddb_gtk4::write_preview_thumbnail(source, &dest, THUMB_MAX_EDGE) {
            Ok(()) => return Some(dest),
            Err(err) => {
                eprintln!(
                    "deadbeef-ng: preview thumbnail skipped for {}: {err}",
                    source.display()
                );
            }
        }
    }
    (len <= MAX_RAW_PREVIEW_BYTES).then(|| source.to_path_buf())
}

fn album_artwork_with_thumbs(
    file: &Path,
    root: &Path,
    thumb_dir: Option<&Path>,
) -> Option<LibraryArtwork> {
    use ddb_desktop::artwork::{self, Artwork};
    let canonical = file.canonicalize().ok()?;
    let root = root.canonicalize().ok()?;
    if !canonical.starts_with(&root) {
        return None;
    }
    artwork::resolve_with_limit(
        &canonical,
        &root,
        artwork::DEFAULT_PRIORITY,
        MAX_PREVIEW_SOURCE_BYTES,
        || read_embedded_artwork(&canonical),
    )
    .and_then(|found| match found {
        Artwork::LocalFile(path) => {
            ensure_preview_thumbnail(&path, thumb_dir).map(LibraryArtwork::LocalFile)
        }
        Artwork::Embedded(bytes) => Some(LibraryArtwork::Embedded(bytes.into())),
    })
}

/// Generate preview thumbnails during indexing, strictly for the single winning
/// oversized local cover image of each album directory (never side scans like
/// Back/Gatefold/Insert and never rewriting already-cached thumbnails).
fn warm_preview_thumbnails(
    index: &Library,
    scope: &Scope,
    thumb_dir: &Path,
    cancelled: &dyn Fn() -> bool,
) {
    use ddb_desktop::artwork::{self, Artwork};
    use std::collections::HashSet;
    let query = index.query(Group::Album, "");
    let mut seen_dirs = HashSet::new();
    for (group, _) in query.groups(0, usize::MAX) {
        if cancelled() {
            return;
        }
        let Some(track) = query.group_tracks(group).first() else {
            continue;
        };
        let Ok(raw_path) = ddb_vfs::local_path(&track.key.uri) else {
            continue;
        };
        let Ok(file) = raw_path.canonicalize() else {
            continue;
        };
        let Some(dir) = file.parent().map(Path::to_path_buf) else {
            continue;
        };
        if !seen_dirs.insert(dir) {
            continue;
        }
        let Some(root) = scope
            .iter()
            .filter(|root| file.starts_with(&root.path))
            .max_by_key(|root| root.path.components().count())
        else {
            continue;
        };
        // Fast path: skip directories whose winning local candidate isn't oversized
        // (or already has a cached thumbnail) without reading any audio tags.
        let Some(Artwork::LocalFile(candidate)) = artwork::resolve_with_limit(
            &file,
            &root.path,
            artwork::DEFAULT_PRIORITY,
            MAX_PREVIEW_SOURCE_BYTES,
            || Ok(None),
        ) else {
            continue;
        };
        let Ok(meta) = std::fs::metadata(&candidate) else {
            continue;
        };
        if meta.len() <= THUMB_THRESHOLD_BYTES {
            continue;
        }
        let dest = thumb_cache_path(thumb_dir, &candidate, &meta);
        if dest.is_file() {
            continue;
        }
        let _ = album_artwork_with_thumbs(&file, &root.path, Some(thumb_dir));
    }
}

fn probe_file(path: &Path, options: &ddb_core::ImportOptions) -> io::Result<Vec<ProbedTrack>> {
    let formats = RefCell::new(BTreeMap::<String, Format>::new());
    let imported = ddb_core::import_media_paths(&[path.to_path_buf()], options, &|uri| {
        // A library scan is local, including a local ZIP member, not a
        // reason to open a network URI passed by playlist or tag content.
        let source = ddb_vfs::local_path(uri).or_else(|_| {
            let (archive, _) = ddb_vfs::zip_parts(uri)?;
            Ok::<_, io::Error>(archive)
        })?;
        if !source.is_absolute() {
            return Err(io::Error::other("Library media must be local"));
        }
        let (decoder, _) = playback::open(&ddb_playlist::uri_track(uri))?;
        let format = decoder.format();
        if format.validate().is_ok() {
            formats.borrow_mut().insert(uri.to_owned(), format);
        }
        Ok(ddb_core::ProbedSource {
            sample_rate: format.rate,
            total_frames: decoder.total_frames(),
        })
    })?;
    let formats = formats.into_inner();
    Ok(imported
        .tracks
        .into_iter()
        .map(|track| ProbedTrack {
            // This path does not discover alternate streams. Don't apply a
            // default stream's observed format to another logical stream.
            source_format: track
                .key
                .stream
                .is_none()
                .then(|| formats.get(&track.key.uri).copied())
                .flatten(),
            track,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smart_playlists::Reconciler;
    use ddb_medialib::Root;

    #[test]
    fn adding_a_folder_cannot_overwrite_a_newer_or_disabled_saved_scope() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let root = scratch.path().join("active");
        let saved = scratch.path().join("newer");
        let extra = scratch.path().join("extra");
        for path in [&root, &saved, &extra] {
            std::fs::create_dir(path)?;
        }
        let paths = Paths {
            preferences: scratch.path().join("preferences.json"),
            session: scratch.path().join("session.json"),
        };
        let library = MediaLibrary::from_snapshot(
            paths.clone(),
            Scope::new([root], false),
            Library::default(),
            None,
        );
        let mut prefs = Preferences::default();
        prefs.set(Some("medialib"), "roots", serde_json::to_value([saved])?);
        for enabled in [false, true] {
            prefs.set(Some("medialib"), "enabled", enabled.into());
            prefs.save(&paths.preferences)?;
            let before = std::fs::read(&paths.preferences)?;
            assert!(library.add(&extra).is_err());
            assert_eq!(std::fs::read(&paths.preferences)?, before);
            assert!(!paths.session.with_file_name("library.json").exists());
        }
        Ok(())
    }

    #[test]
    fn selection_preserves_the_visible_album_filter_and_rejects_stale_results() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let media = scratch.path().join("media");
        std::fs::create_dir(&media)?;
        let fixtures = [
            ("01.flac", "Aster", "Obscured"),
            ("02.flac", "Birch", "Current"),
            ("03.flac", "Birch", "Other"),
        ];
        for (name, ..) in fixtures {
            std::fs::write(media.join(name), [])?;
        }
        let roots = vec![Root {
            path: media.clone(),
            follow_links: false,
        }];
        let probe = |path: &Path| {
            let (_, artist, title) = fixtures
                .into_iter()
                .find(|(file, ..)| path.file_name().is_some_and(|name| name == *file))
                .unwrap();
            let mut track = ddb_playlist::uri_track(path.to_str().unwrap());
            for (name, value) in [
                ("artist", artist),
                ("album", "Shared Skies"),
                ("title", title),
            ] {
                track.tags.insert(name.into(), vec![value.into()]);
            }
            Ok(vec![track])
        };
        let mut index = Library::default();
        index.refresh(&roots, &probe);
        let library = MediaLibrary::from_snapshot(
            Paths {
                preferences: scratch.path().join("preferences.json"),
                session: scratch.path().join("session.json"),
            },
            Scope::new([media.clone()], false),
            index.clone(),
            None,
        );
        let player = Player::new();
        let default = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab: default,
            at: None,
            tracks: vec![ddb_playlist::uri_track("unrelated.flac")],
        })?;
        let originals = player.snapshot().tabs[0].entries.clone();
        assert_eq!(library.groups(true, "", 0)?.groups.len(), 2);
        let filter = "birch current";
        let page = library.groups(true, filter, 0)?;
        assert_eq!(page.groups.len(), 1);
        assert_eq!(page.groups[0].track_count, 1);
        let selection = LibrarySelection {
            key: page.groups[0].key.clone(),
            filter: filter.into(),
            revision: page.revision,
        };
        library.select(&player, selection.clone(), false)?;
        let selected = player.snapshot();
        assert_eq!(selected.tabs[0].entries, originals);
        assert_eq!(selected.tabs[1].entries.len(), 2);
        assert_eq!(selected.tabs[1].entries[0].track.tags["title"], ["Current"]);
        assert_eq!(selected.tabs[1].entries[1].track.tags["title"], ["Other"]);
        assert_eq!(
            selected.tabs[1].selected.as_ref(),
            [selected.tabs[1].entries[0].id]
        );
        assert!(selected.playing.is_none());
        assert!(selected.queue.is_empty());

        std::fs::remove_file(media.join("02.flac"))?;
        index.refresh(&roots, &probe);
        lock(&library.index).index = Arc::new(index);
        assert!(library.select(&player, selection, true).is_err());
        assert_eq!(player.snapshot().tabs[1].entries, selected.tabs[1].entries);
        assert!(player.snapshot().playing.is_none());
        Ok(())
    }

    fn write_wave(path: &Path, rate: u32) -> io::Result<()> {
        let samples = 240u32;
        let size = samples * 2;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + size).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&rate.to_le_bytes());
        bytes.extend_from_slice(&(rate * 2).to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&size.to_le_bytes());
        bytes.resize(44 + size as usize, 0);
        std::fs::write(path, bytes)
    }

    #[test]
    fn smart_playlists_preview_apply_edit_reconcile_and_restore_confirmed_sources() -> io::Result<()>
    {
        use ddb_gtk4::files::{FileControl, FileReply, FileRequest};
        let scratch = tempfile::tempdir()?;
        let root = scratch.path().join("music");
        std::fs::create_dir(&root)?;
        let confirmed = root.join("this-is-actually-pcm.dsf");
        write_wave(&confirmed, 96_000)?;
        write_wave(&root.join("low.wav"), 44_100)?;
        std::fs::write(root.join("not-really-audio.dsf"), b"not a DSD file")?;

        let library = Arc::new(MediaLibrary::from_snapshot(
            Paths {
                preferences: scratch.path().join("preferences.json"),
                session: scratch.path().join("session.json"),
            },
            Scope::new([root.clone()], false),
            Library::default(),
            None,
        ));
        let player = Arc::new(Player::new());
        let service = crate::files::GtkFiles::new(player.clone()).with_library(library.clone());
        let ask = |request| service.execute(request).map_err(io::Error::other);
        assert!(service.can_edit_smart_playlists());
        ask(FileRequest::LibraryRescan)?;
        let state_path = library.paths.session.clone();
        let confirmed_on_disk = Library::load(&state_path.with_file_name("library.json"))?;
        assert_eq!(
            confirmed_on_disk
                .smart_entries(10, |facts| matches!(
                    facts.source_format,
                    Some(Format {
                        rate: 96_000,
                        encoding: ddb_plugin_api::Encoding::S32 { valid_bits: 16 },
                        ..
                    })
                ))
                .tracks
                .len(),
            1
        );

        let preview = |target, name: &str, query: &str| -> io::Result<_> {
            match ask(FileRequest::SmartPlaylistPreview {
                target,
                name: name.into(),
                expression: query.into(),
            })? {
                FileReply::SmartPlaylistPreview(preview) => Ok(preview),
                other => panic!("unexpected preview reply: {other:?}"),
            }
        };
        let apply = |ticket| ask(FileRequest::SmartPlaylistApply { ticket });
        let original = player.snapshot();
        assert!(preview(None, "Broken", "format IS \"WAV\"").is_err());
        assert_eq!(
            preview(None, "Not a suffix test", r#"format IS "DSD""#)?.matches,
            0
        );
        let draft = preview(
            None,
            "High Rate",
            r#"format IS "PCM" AND sample_rate >= 96000"#,
        )?;
        assert_eq!(draft.matches, 1);
        assert_eq!(
            player.snapshot(),
            original,
            "Preview must not change playback or tabs"
        );

        write_wave(&root.join("new.wav"), 192_000)?;
        ask(FileRequest::LibraryRescan)?;
        let error = apply(draft.ticket).unwrap_err();
        assert!(error.to_string().contains("library changed"));
        assert_eq!(player.snapshot(), original);

        let draft = preview(
            None,
            "High Rate",
            r#"format IS "PCM" AND sample_rate >= 96000"#,
        )?;
        let FileReply::SmartPlaylistApplied { tab, matches: 2 } = apply(draft.ticket)? else {
            panic!("the fresh preview must create the Smart Playlist");
        };
        assert!(
            apply(draft.ticket).is_err(),
            "a consumed ticket may not add a duplicate tab"
        );
        let first_view = player.snapshot();
        assert_eq!(first_view.active, Some(tab));
        let first_entry = first_view
            .tabs
            .iter()
            .find(|row| row.id == tab)
            .unwrap()
            .entries
            .iter()
            .find(|entry| Path::new(&entry.track.key.uri) == confirmed)
            .unwrap()
            .id;
        assert_eq!(first_view.tabs[0], original.tabs[0]);
        assert!(first_view.queue.is_empty());
        assert!(first_view.playing.is_none());
        assert!(player
            .apply(Command::Insert {
                tab,
                at: None,
                tracks: vec![ddb_playlist::uri_track("anything.wav")],
            })
            .is_err());

        let FileReply::SmartPlaylistDraft(current) = ask(FileRequest::SmartPlaylistEdit(tab))?
        else {
            panic!("the exact Smart Playlist should have an editable definition");
        };
        let draft = preview(
            Some(current.token.clone()),
            "High Rate Revised",
            "sample_rate >= 96000",
        )?;
        let FileReply::SmartPlaylistApplied {
            tab: same,
            matches: 2,
        } = apply(draft.ticket)?
        else {
            panic!("valid edit should succeed");
        };
        assert_eq!(same, tab);
        assert!(preview(Some(current.token), "Stale", "sample_rate >= 96000").is_err());

        std::fs::remove_file(root.join("new.wav"))?;
        ask(FileRequest::LibraryRescan)?;
        let mut refresh = Reconciler::default();
        refresh.update(&library, &player);
        let updated = player.snapshot();
        let smart = updated.tabs.iter().find(|row| row.id == tab).unwrap();
        assert_eq!(smart.title, "High Rate Revised");
        assert_eq!(smart.entries.len(), 1);
        assert_eq!(smart.entries[0].id, first_entry);
        assert!(updated.queue.is_empty());
        assert!(updated.playing.is_none());

        player.save_session(&state_path)?;
        let restored = Player::load_session(&state_path)?;
        assert_eq!(restored.smart_definition(tab), player.smart_definition(tab));
        let mut refresh = Reconciler::default();
        refresh.update(&library, &restored);
        let view = restored.snapshot();
        let rows = &view.tabs.iter().find(|row| row.id == tab).unwrap().entries;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, first_entry);
        assert!(view.playing.is_none());
        Ok(())
    }
}

#[cfg(test)]
mod artwork_tests {
    use super::*;
    use std::fs;

    #[test]
    fn embedded_front_cover_is_scoped_to_the_library_and_loses_to_a_local_cover() -> io::Result<()>
    {
        const PNG: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207,
            192, 240, 31, 0, 5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66,
            96, 130,
        ];
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("library");
        let album = root.join("album");
        fs::create_dir_all(&album)?;
        let media = album.join("track.flac");
        fs::write(&media, include_bytes!("../../../tests/fixtures/fixed.flac"))?;
        ddb_tags::write_path(
            &media,
            &ddb_tags::Edit {
                artwork: Some(vec![ddb_tags::Artwork {
                    bytes: PNG.to_vec(),
                    mime: Some("image/png".into()),
                    description: None,
                    picture_type: 3,
                }]),
                ..Default::default()
            },
        )?;
        assert!(
            matches!(album_artwork_with_thumbs(&media, &root, None), Some(LibraryArtwork::Embedded(found)) if found.as_ref() == PNG)
        );
        assert!(album_artwork_with_thumbs(&media, &album.join("other-root"), None).is_none());
        let local = album.join("cover.png");
        fs::write(&local, PNG)?;
        assert!(
            matches!(album_artwork_with_thumbs(&media, &root, None), Some(LibraryArtwork::LocalFile(found)) if found == local)
        );
        Ok(())
    }

    #[test]
    fn vinyl_stem_match_picks_shortest_clean_scan_and_respects_size_caps() -> io::Result<()> {
        use ddb_desktop::artwork::{self, Artwork};
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("music");
        let album = root
            .join("Billie Eilish [Vinyl]")
            .join("When We All Fall Asleep (2019)");
        fs::create_dir_all(&album)?;
        let media = album.join("Billie Eilish - When We All Fall Asleep, Where Do We Go.flac");
        fs::write(&media, b"stub")?;
        let front =
            album.join("Billie Eilish - When We All Fall Asleep, Where Do We Go [B0029729-01].png");
        fs::write(&front, b"stub")?;
        // Make the winning scan exceed the 16 MiB raw cap without allocating 17 MiB.
        fs::OpenOptions::new()
            .write(true)
            .open(&front)?
            .set_len(MAX_RAW_PREVIEW_BYTES + 1024)?;
        for noise in [
            "Billie Eilish - When We All Fall Asleep, Where Do We Go [B0029729-01]-Back.png",
            "Billie Eilish - When We All Fall Asleep, Where Do We Go [B0029729-01]-Gatefold.png",
            "Billie Eilish - When We All Fall Asleep, Where Do We Go [B0029729-01]-Insert.png",
            "Jolly Roger.png",
        ] {
            fs::write(album.join(noise), b"noise")?;
        }
        // Default `artwork::resolve` keeps its 16 MiB cap so raw callers skip huge scans.
        assert!(artwork::resolve(&media, &root, artwork::DEFAULT_PRIORITY, || Ok(None)).is_none());
        // Preview resolver selects only the shortest clean stem match even above 16 MiB.
        assert!(matches!(
            artwork::resolve_with_limit(
                &media,
                &root,
                artwork::DEFAULT_PRIORITY,
                MAX_PREVIEW_SOURCE_BYTES,
                || Ok(None),
            ),
            Some(Artwork::LocalFile(found)) if found == front
        ));
        // If thumbnail generation is unavailable, an oversized scan is never returned raw.
        assert!(ensure_preview_thumbnail(&front, None).is_none());
        Ok(())
    }
}
