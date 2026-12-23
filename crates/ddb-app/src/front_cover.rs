//! Read-only embedded artwork and explicit, checked front-cover edits.
use ddb_core::{
    front_cover_write::{
        CoverFormat, CoverImage, FrontCoverChange, FrontCoverCommit, FrontCoverEdit,
        FrontCoverInfo, FrontCoverPreview, FrontCoverWritePlan, MAX_COVER_INPUT_BYTES,
    },
    Control, Player, Snapshot,
};
use ddb_gtk4::files::{
    EmbeddedArtworkItem, EmbeddedArtworkView, FrontCoverAction, FrontCoverDetails,
    FrontCoverEditRequest, FrontCoverSummary, FrontCoverThumbnail, FrontCoverView,
    TrackActionTarget,
};
use ddb_plugin_api::{PlaylistId, Track};
use std::{
    borrow::Cow,
    io::{self, Read},
    path::Path,
    sync::{Arc, Mutex},
};

#[derive(Default)]
struct State {
    issued: u64,
    pending: Option<(u64, FrontCoverWritePlan)>,
}

#[derive(Default)]
pub struct CoverEditor(Mutex<State>);

fn details(info: FrontCoverInfo) -> FrontCoverDetails {
    FrontCoverDetails {
        format: info.format.map(|format| match format {
            CoverFormat::Png => "PNG",
            CoverFormat::Jpeg => "JPEG",
        }),
        width: info.width,
        height: info.height,
        byte_len: info.byte_len,
    }
}

fn thumbnail(image: &CoverImage) -> Option<FrontCoverThumbnail> {
    let (width, height) = image.dimensions();
    let bytes = image.encoded_bytes();
    if width > 4096 || height > 4096 || bytes.len() > 4 * 1024 * 1024 {
        return None;
    }
    Some(FrontCoverThumbnail {
        mime: match image.format() {
            CoverFormat::Png => "image/png",
            CoverFormat::Jpeg => "image/jpeg",
        },
        width,
        height,
        bytes: Arc::from(bytes),
    })
}

struct GalleryScope {
    tab: PlaylistId,
    revision: u64,
    track: Arc<Track>,
    active_only: bool,
}

fn gallery_changed() -> io::Error {
    io::Error::other("The selected track or playlist changed; reopen Track Properties")
}

impl GalleryScope {
    fn capture(snapshot: &Snapshot, target: &TrackActionTarget) -> io::Result<Self> {
        Self::capture_with_policy(snapshot, target, true)
    }

    fn capture_any(snapshot: &Snapshot, target: &TrackActionTarget) -> io::Result<Self> {
        Self::capture_with_policy(snapshot, target, false)
    }

    fn capture_with_policy(
        snapshot: &Snapshot,
        target: &TrackActionTarget,
        active_only: bool,
    ) -> io::Result<Self> {
        let (tab, row) = snapshot
            .tabs
            .iter()
            .filter(|tab| !active_only || snapshot.active == Some(tab.id))
            .find_map(|tab| {
                tab.entries
                    .iter()
                    .find(|row| row.id == target.entry && row.track.key == target.key)
                    .map(|row| (tab, row))
            })
            .ok_or_else(gallery_changed)?;
        Ok(Self {
            tab: tab.id,
            revision: tab.revision,
            track: row.track.clone(),
            active_only,
        })
    }

    fn still_current(&self, snapshot: &Snapshot, target: &TrackActionTarget) -> bool {
        let Some(tab) = snapshot.tabs.iter().find(|tab| {
            tab.id == self.tab && (!self.active_only || snapshot.active == Some(self.tab))
        }) else {
            return false;
        };
        tab.revision == self.revision
            && tab.entries.iter().any(|row| {
                row.id == target.entry
                    && row.track.key == target.key
                    && Arc::ptr_eq(&row.track, &self.track)
            })
    }
}

fn gallery_path_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "Embedded artwork requires an unqualified absolute local file",
    )
}

fn normal_gallery_path(path: &str) -> bool {
    !path.chars().any(char::is_control)
        && path.strip_prefix('/').is_some_and(|path| {
            path.split('/')
                .all(|segment| !matches!(segment, "" | "." | ".."))
        })
}

fn plain_file_uri_segment(segment: &str) -> Option<()> {
    fn hex(byte: u8) -> Option<u8> {
        char::from(byte).to_digit(16).map(|value| value as u8)
    }

    // Validate components before URL parsing can normalize away a directory.
    // The actual decoded path still goes through the tags layer's nofollow guard.
    let mut bytes = segment.bytes();
    let mut len = 0;
    let mut all_dots = true;
    while let Some(byte) = bytes.next() {
        let decoded = match byte {
            b'%' => hex(bytes.next()?)? * 16 + hex(bytes.next()?)?,
            b if b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@".contains(&b) => b,
            _ => return None,
        };
        if decoded.is_ascii_control() || matches!(decoded, b'/' | b'\\') {
            return None;
        }
        len += 1;
        all_dots &= decoded == b'.';
    }
    (len > 2 || (len != 0 && !all_dots)).then_some(())
}

fn gallery_media(track: &Track) -> io::Result<Cow<'_, Track>> {
    let uri = &track.key.uri;
    if normal_gallery_path(uri) {
        return Ok(Cow::Borrowed(track));
    }
    let file_path = uri
        .get(..7)
        .filter(|prefix| prefix.eq_ignore_ascii_case("file://"))
        .and_then(|_| uri.get(7..))
        .and_then(|path| path.strip_prefix('/'))
        .ok_or_else(gallery_path_error)?;
    if uri.contains(['?', '#'])
        || !file_path
            .split('/')
            .all(|segment| plain_file_uri_segment(segment).is_some())
    {
        return Err(gallery_path_error());
    }
    let path = ddb_vfs::local_path(uri)?;
    let path = path
        .to_str()
        .filter(|path| normal_gallery_path(path))
        .ok_or_else(gallery_path_error)?;
    // Never canonicalize: retain the traversed directories for the file guard.
    let mut local = track.clone();
    local.key.uri = path.to_owned();
    Ok(Cow::Owned(local))
}

/// Read only the requested active occurrence; tags owns the guarded source
/// open and metadata limits. It does not check playback or lock the writer.
pub fn list_gallery(
    player: &Player,
    target: &TrackActionTarget,
) -> io::Result<EmbeddedArtworkView> {
    let scope = GalleryScope::capture(&player.snapshot(), target)?;
    let gallery = gallery_media(&scope.track)
        .and_then(|local| ddb_tags::front_cover::inspect_flac_artwork(&local));
    if !scope.still_current(&player.snapshot(), target) {
        return Err(gallery_changed());
    }
    let gallery = gallery?;
    Ok(EmbeddedArtworkView {
        pictures: gallery
            .pictures
            .into_iter()
            .map(|entry| EmbeddedArtworkItem {
                ordinal: entry.ordinal,
                picture_type: entry.picture_type,
                thumbnail: entry.preview.as_ref().and_then(thumbnail),
            })
            .collect(),
        truncated: gallery.truncated,
    })
}

fn current(preview: &FrontCoverPreview) -> FrontCoverView {
    let path = preview.path();
    FrontCoverView {
        file_name: path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .into_owned(),
        existing: preview.existing().map(details),
        thumbnail: preview.existing_image().as_ref().and_then(thumbnail),
    }
}

fn read_image(path: &Path) -> io::Result<CoverImage> {
    if !path.is_absolute() {
        return Err(io::Error::other("Choose a local PNG or JPEG file"));
    }
    let uri = path
        .to_str()
        .ok_or_else(|| io::Error::other("Image path is not valid UTF-8"))?;
    let (source, metadata) = ddb_vfs::open_local_with_metadata(uri)?;
    if metadata.len() > MAX_COVER_INPUT_BYTES as u64 {
        return Err(io::Error::other("Cover image exceeds 8 MiB"));
    }
    let mut bytes = Vec::new();
    source
        .take(MAX_COVER_INPUT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    CoverImage::from_bytes(bytes)
}

impl CoverEditor {
    pub fn load(&self, player: &Player, target: TrackActionTarget) -> io::Result<FrontCoverView> {
        let preview = player.preview_flac_front_cover(target.entry, &target.key)?;
        Ok(current(&preview))
    }

    pub fn preview(
        &self,
        player: &Player,
        target: TrackActionTarget,
        edit: FrontCoverEditRequest,
    ) -> io::Result<FrontCoverSummary> {
        let mut state = self
            .0
            .lock()
            .map_err(|_| io::Error::other("Front cover editing is unavailable"))?;
        state.pending = None;
        let preview = player.preview_flac_front_cover(target.entry, &target.key)?;
        let current = current(&preview);
        let (edit, proposed) = match edit {
            FrontCoverEditRequest::Image(path) => {
                let image = read_image(&path)?;
                let proposed = thumbnail(&image);
                let edit = if current.existing.is_some() {
                    FrontCoverEdit::Replace(image)
                } else {
                    FrontCoverEdit::Add(image)
                };
                (edit, proposed)
            }
            FrontCoverEditRequest::Remove => (FrontCoverEdit::Remove, None),
        };
        let plan = preview.plan(edit)?;
        let action = match plan.change() {
            FrontCoverChange::Add => FrontCoverAction::Add,
            FrontCoverChange::Replace => FrontCoverAction::Replace,
            FrontCoverChange::Remove => FrontCoverAction::Remove,
            FrontCoverChange::Unchanged => FrontCoverAction::Unchanged,
        };
        let ticket = state
            .issued
            .checked_add(1)
            .ok_or_else(|| io::Error::other("Cover preview tickets exhausted"))?;
        state.issued = ticket;
        if action != FrontCoverAction::Unchanged {
            state.pending = Some((ticket, plan));
        }
        Ok(FrontCoverSummary {
            ticket,
            action,
            current,
            proposed,
        })
    }

    pub fn apply(&self, player: &Player, ticket: u64) -> io::Result<bool> {
        let (_, plan) = self
            .0
            .lock()
            .map_err(|_| io::Error::other("Front cover editing is unavailable"))?
            .pending
            .take_if(|(issued, _)| *issued == ticket)
            .ok_or_else(|| {
                io::Error::other("This cover preview expired; preview the edit again")
            })?;
        Ok(player.commit_flac_front_cover(plan)? == FrontCoverCommit::Written)
    }

    pub fn discard(&self, ticket: u64) -> io::Result<()> {
        let mut state = self
            .0
            .lock()
            .map_err(|_| io::Error::other("Front cover editing is unavailable"))?;
        state.pending.take_if(|(issued, _)| *issued == ticket);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_core::{PlaybackStatus, TabSnapshot};
    use ddb_plugin_api::{Entry, EntryId};

    #[test]
    fn gallery_reads_plain_paths_and_unqualified_local_file_uris() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("a sample.flac");
        let mut flac = b"fLaC\0\0\0\x22".to_vec();
        flac.extend_from_slice(&[0; 34]);
        flac.extend_from_slice(&[0x86, 0, 0, 4, 0, 0, 0, 4]);
        std::fs::write(&file, flac)?;

        let file = file.to_str().unwrap();
        let plain = ddb_playlist::uri_track(file);
        let uri = format!("file://{}/a%20sample.flac", dir.path().display());
        let qualified = ddb_playlist::uri_track(&uri);
        assert!(matches!(gallery_media(&plain)?, Cow::Borrowed(_)));
        for row in [&plain, &qualified] {
            let media = gallery_media(row)?;
            assert_eq!(media.key.uri, file);
            let gallery = ddb_tags::front_cover::inspect_flac_artwork(&media)?;
            assert_eq!(gallery.pictures.len(), 1);
            assert_eq!(gallery.pictures[0].picture_type, 4);
        }
        assert_eq!(qualified.key.uri, uri);
        for invalid in [
            "file://external.example/music/test.flac",
            "file:///music/test.flac?query",
            "file:///music/test.flac#track",
            "file:///music/bad%2.flac",
            "file:///music/%2e%2e/test.flac",
            "file:///music/line%0Abreak.flac",
            "relative.flac",
            "/music/../test.flac",
        ] {
            assert!(gallery_media(&ddb_playlist::uri_track(invalid)).is_err());
        }
        Ok(())
    }

    #[test]
    fn gallery_scope_tracks_exact_active_revision_and_same_uri_occurrences() -> io::Result<()> {
        let track = Arc::new(ddb_playlist::uri_track("/fixture/two-pictures.flac"));
        let twin = Arc::new((*track).clone());
        let tab = PlaylistId(1);
        let target = TrackActionTarget {
            entry: EntryId(2),
            key: track.key.clone(),
        };
        let rows = [
            Entry {
                id: EntryId(3),
                track: twin.clone(),
            },
            Entry {
                id: target.entry,
                track: track.clone(),
            },
        ];
        let mut snapshot = Snapshot {
            active: Some(tab),
            tabs: Arc::from([TabSnapshot {
                id: tab,
                revision: 1,
                title: "Test".into(),
                entries: Arc::from(rows.clone()),
                selected: Arc::from([target.entry]),
            }]),
            ..Snapshot::default()
        };
        let scope = GalleryScope::capture(&snapshot, &target)?;
        assert!(Arc::ptr_eq(&scope.track, &track));

        snapshot.playhead.status = PlaybackStatus::Playing;
        snapshot.playhead.entry = Some(target.entry);
        snapshot.playing = Some(track.clone());
        assert!(scope.still_current(&snapshot, &target));

        let mut replace_with_same_key = rows.clone();
        replace_with_same_key[1].track = twin;
        Arc::make_mut(&mut snapshot.tabs)[0].entries = Arc::from(replace_with_same_key);
        assert!(!scope.still_current(&snapshot, &target));

        let updated = &mut Arc::make_mut(&mut snapshot.tabs)[0];
        updated.revision = 2;
        updated.entries = Arc::from(rows);
        assert!(!scope.still_current(&snapshot, &target));

        let current = GalleryScope::capture(&snapshot, &target)?;
        snapshot.active = Some(PlaylistId(11));
        assert!(!current.still_current(&snapshot, &target));
        assert!(GalleryScope::capture(&snapshot, &target).is_err());
        Ok(())
    }
}

const MAX_ALBUM_ART: usize = 16 * 1024 * 1024;

type AlbumImage = (Arc<[u8]>, &'static str);

/// One resolver for inline, exported and cached artwork. A corrupt local
/// candidate can never mask the next enabled source.
fn resolve_album_image(
    track: &Track,
    settings: &ddb_desktop::services::Settings,
) -> io::Result<Option<AlbumImage>> {
    let track = gallery_media(track)?;
    let path = Path::new(&track.key.uri);
    let root = ddb_desktop::artwork::album_root(path).ok_or_else(gallery_path_error)?;
    let priority = settings
        .cover_priority
        .map(ddb_desktop::artwork::Source::from);
    for source in priority {
        if let Some(art) = ddb_desktop::artwork::resolve(path, root, &[source], || {
            ddb_tags::read_artwork_path(path, 3).map(|art| art.map(|image| image.bytes))
        }) {
            if let Ok((bytes, extension)) = album_image(art) {
                return Ok(Some((Arc::from(bytes), extension)));
            }
        }
    }
    Ok(None)
}

fn no_art() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, "No album artwork was found")
}

pub(crate) fn album_artwork_preview_with_thumbs(
    player: &Player,
    target: &TrackActionTarget,
    settings: &ddb_desktop::services::Settings,
    thumb_dir: Option<&Path>,
) -> io::Result<Option<Arc<[u8]>>> {
    let scope = GalleryScope::capture_any(&player.snapshot(), target)?;
    let image = match resolve_album_preview_image(&scope.track, settings, thumb_dir) {
        Err(error) if error.kind() == io::ErrorKind::Unsupported => None,
        result => result?,
    };
    if !scope.still_current(&player.snapshot(), target) {
        return Err(gallery_changed());
    }
    Ok(image.map(|(bytes, _)| bytes))
}

fn resolve_album_preview_image(
    track: &Track,
    settings: &ddb_desktop::services::Settings,
    thumb_dir: Option<&Path>,
) -> io::Result<Option<AlbumImage>> {
    #[cfg(feature = "medialib")]
    if thumb_dir.is_some() {
        let track = gallery_media(track)?;
        let path = Path::new(&track.key.uri);
        let root = ddb_desktop::artwork::album_root(path).ok_or_else(gallery_path_error)?;
        let priority = settings
            .cover_priority
            .map(ddb_desktop::artwork::Source::from);
        for source in priority {
            if let Some(art) = ddb_desktop::artwork::resolve_with_limit(
                path,
                root,
                &[source],
                crate::library::MAX_PREVIEW_SOURCE_BYTES,
                || ddb_tags::read_artwork_path(path, 3).map(|art| art.map(|image| image.bytes)),
            ) {
                let candidate = match art {
                    ddb_desktop::artwork::Artwork::LocalFile(local_path) => {
                        match crate::library::ensure_preview_thumbnail(&local_path, thumb_dir) {
                            Some(preview) => ddb_desktop::artwork::Artwork::LocalFile(preview),
                            None => continue,
                        }
                    }
                    embedded @ ddb_desktop::artwork::Artwork::Embedded(_) => embedded,
                };
                if let Ok((bytes, extension)) = album_image(candidate) {
                    return Ok(Some((Arc::from(bytes), extension)));
                }
            }
        }
        return Ok(None);
    }
    let _ = thumb_dir;
    resolve_album_image(track, settings)
}

fn album_image(image: ddb_desktop::artwork::Artwork) -> io::Result<(Vec<u8>, &'static str)> {
    let bytes = match image {
        ddb_desktop::artwork::Artwork::LocalFile(path) => {
            ddb_vfs::GuardedLocalFile::read(&path, MAX_ALBUM_ART as u64)?
                .bytes()
                .to_vec()
        }
        ddb_desktop::artwork::Artwork::Embedded(image) => image,
    };
    if bytes.len() > MAX_ALBUM_ART {
        return Err(io::Error::other("Album artwork is too large"));
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        let Some((width, height)) = webp_dimensions(&bytes) else {
            return Err(io::Error::other(
                "Album artwork has unsupported WebP framing",
            ));
        };
        if width == 0
            || height == 0
            || width > 8192
            || height > 8192
            || width.saturating_mul(height) > 16 * 1024 * 1024
        {
            return Err(io::Error::other(
                "Album artwork dimensions exceed the supported limit",
            ));
        }
        return Ok((bytes, "webp"));
    }
    let checked = CoverImage::from_bytes(bytes)?;
    let extension = match checked.format() {
        CoverFormat::Png => "png",
        CoverFormat::Jpeg => "jpg",
    };
    Ok((checked.into_encoded_bytes(), extension))
}

// WebP cover images must have a bounded single-frame canvas before the
// encoded bytes reach a texture loader or notification server.
fn webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let riff_size = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?);
    if usize::try_from(riff_size).ok()?.checked_add(8)? != bytes.len() {
        return None;
    }
    let len = usize::try_from(u32::from_le_bytes(bytes.get(16..20)?.try_into().ok()?)).ok()?;
    let chunk = bytes.get(20..20usize.checked_add(len)?)?;
    match bytes.get(12..16)? {
        b"VP8X" if chunk.len() == 10 && chunk[0] & 0x02 == 0 => {
            let axis = |index| {
                u32::from_le_bytes([chunk[index], chunk[index + 1], chunk[index + 2], 0]) + 1
            };
            Some((axis(4), axis(7)))
        }
        b"VP8L" if chunk.first() == Some(&0x2f) => {
            let fields = u32::from_le_bytes(chunk.get(1..5)?.try_into().ok()?);
            (fields >> 29 == 0).then_some(((fields & 0x3fff) + 1, ((fields >> 14) & 0x3fff) + 1))
        }
        b"VP8 " if chunk.first()? & 1 == 0 && chunk.get(3..6) == Some(&[0x9d, 0x01, 0x2a]) => {
            let width = u16::from_le_bytes(chunk.get(6..8)?.try_into().ok()?) & 0x3fff;
            let height = u16::from_le_bytes(chunk.get(8..10)?.try_into().ok()?) & 0x3fff;
            Some((u32::from(width), u32::from(height)))
        }
        _ => None,
    }
}

fn publish_album_image(
    folder: &Path,
    name: &str,
    bytes: &[u8],
    recheck: impl FnOnce() -> bool,
) -> io::Result<std::path::PathBuf> {
    use std::{ffi::OsStr, io::Write};
    let directory = ddb_vfs::GuardedLocalDirectory::open_absolute(folder)?;
    let path = directory.child_path(OsStr::new(name))?;
    let mut staged =
        tempfile::NamedTempFile::new_in(path.parent().ok_or_else(gallery_path_error)?)?;
    staged.write_all(bytes)?;
    staged.as_file().sync_all()?;
    if !recheck()
        || ddb_vfs::GuardedLocalDirectory::open_absolute(folder)?.identity()?
            != directory.identity()?
    {
        return Err(gallery_changed());
    }
    staged.persist_noclobber(&path)?;
    Ok(folder.join(name))
}

pub(crate) fn save_album_artwork(
    player: &Player,
    target: &TrackActionTarget,
    folder: &Path,
    settings: &ddb_desktop::services::Settings,
) -> io::Result<std::path::PathBuf> {
    let scope = GalleryScope::capture_any(&player.snapshot(), target)?;
    let (image, extension) = resolve_album_image(&scope.track, settings)?.ok_or_else(no_art)?;
    publish_album_image(folder, &format!("cover.{extension}"), &image, || {
        scope.still_current(&player.snapshot(), target)
    })
}

/// Resolve a verified local image the GUI can open with the default viewer.
/// Cache embedded images separately; the source audio is never changed.
pub(crate) fn open_album_artwork(
    player: &Player,
    target: &TrackActionTarget,
    cache: &Path,
    settings: &ddb_desktop::services::Settings,
) -> io::Result<std::path::PathBuf> {
    let scope = GalleryScope::capture_any(&player.snapshot(), target)?;
    let (image, extension) = resolve_album_image(&scope.track, settings)?.ok_or_else(no_art)?;
    let path = cache_album_image(cache, &image, extension, || {
        scope.still_current(&player.snapshot(), target)
    })?;
    if !scope.still_current(&player.snapshot(), target) {
        return Err(gallery_changed());
    }
    Ok(path)
}

fn cache_album_image(
    cache: &Path,
    image: &[u8],
    extension: &str,
    recheck: impl FnOnce() -> bool,
) -> io::Result<std::path::PathBuf> {
    use std::{
        hash::{DefaultHasher, Hash, Hasher},
        os::unix::fs::DirBuilderExt,
    };
    let mut hash = DefaultHasher::new();
    image.hash(&mut hash);
    let name = format!("cover-{:016x}-{}.{extension}", hash.finish(), image.len());
    let path = cache.join(&name);
    match ddb_vfs::GuardedLocalFile::read(&path, MAX_ALBUM_ART as u64) {
        Ok(existing) => {
            if existing.bytes() != image {
                return Err(io::Error::other(
                    "The cover cache contains a conflicting image",
                ));
            }
            if !recheck() {
                return Err(gallery_changed());
            }
            return Ok(path);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(cache)?;
    match publish_album_image(cache, &name, image, recheck) {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let existing = ddb_vfs::GuardedLocalFile::read(&path, MAX_ALBUM_ART as u64)?;
            if existing.bytes() != image {
                return Err(io::Error::other(
                    "The cover cache contains a conflicting image",
                ));
            }
            Ok(path)
        }
        other => other,
    }
}

pub(crate) struct ArtworkUpdate {
    pub epoch: u64,
    pub entry: ddb_plugin_api::EntryId,
    pub key: ddb_plugin_api::TrackKey,
    pub path: Option<std::path::PathBuf>,
}

struct ArtworkWork {
    generation: u64,
    epoch: u64,
    entry: ddb_plugin_api::EntryId,
    track: Arc<Track>,
    settings: ddb_desktop::services::Settings,
    cache: std::path::PathBuf,
}

#[derive(Default)]
struct ArtworkQueue {
    generation: u64,
    stopped: bool,
    next: Option<ArtworkWork>,
    finished: Option<ArtworkUpdate>,
}

pub(crate) struct ArtworkWorker {
    queue: Arc<(Mutex<ArtworkQueue>, std::sync::Condvar)>,
}

impl ArtworkWorker {
    pub(crate) fn start() -> io::Result<Self> {
        let queue = Arc::new((
            Mutex::new(ArtworkQueue::default()),
            std::sync::Condvar::new(),
        ));
        let shared = queue.clone();
        std::thread::Builder::new()
            .name("desktop-artwork-resolver".into())
            .spawn(move || {
                let (lock, ready) = &*shared;
                loop {
                    let work = {
                        let state = lock
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let mut state = ready
                            .wait_while(state, |state| !state.stopped && state.next.is_none())
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if state.stopped {
                            return;
                        }
                        let Some(work) = state.next.take() else {
                            continue;
                        };
                        work
                    };
                    let current = || {
                        let state = lock
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        !state.stopped && state.generation == work.generation
                    };
                    let path = resolve_album_image(&work.track, &work.settings)
                        .ok()
                        .flatten()
                        .and_then(|(bytes, ext)| {
                            cache_album_image(&work.cache, &bytes, ext, current).ok()
                        });
                    let mut state = lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if !state.stopped && state.generation == work.generation {
                        state.finished = Some(ArtworkUpdate {
                            epoch: work.epoch,
                            entry: work.entry,
                            key: work.track.key.clone(),
                            path,
                        });
                    }
                }
            })?;
        Ok(Self { queue })
    }

    pub(crate) fn request(
        &self,
        epoch: u64,
        entry: ddb_plugin_api::EntryId,
        track: Arc<Track>,
        settings: ddb_desktop::services::Settings,
        cache: std::path::PathBuf,
    ) {
        let (lock, ready) = &*self.queue;
        let mut state = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.generation = state.generation.wrapping_add(1);
        state.finished = None;
        state.next = Some(ArtworkWork {
            generation: state.generation,
            epoch,
            entry,
            track,
            settings,
            cache,
        });
        ready.notify_one();
    }

    pub(crate) fn take(&self) -> Option<ArtworkUpdate> {
        self.queue
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .finished
            .take()
    }
}

impl Drop for ArtworkWorker {
    fn drop(&mut self) {
        let (lock, ready) = &*self.queue;
        if let Ok(mut state) = lock.lock() {
            state.stopped = true;
            state.next = None;
            ready.notify_one();
        }
        // Filesystem/decoder I/O can block on unavailable media. Never delay
        // GTK or app shutdown waiting for an obsolete artwork request.
    }
}
