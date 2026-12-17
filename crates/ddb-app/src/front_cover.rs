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

pub(crate) fn album_cover(
    track: &Track,
    settings: &ddb_desktop::services::Settings,
) -> io::Result<ddb_desktop::artwork::Artwork> {
    let track = gallery_media(track)?;
    let path = Path::new(&track.key.uri);
    let root = ddb_desktop::artwork::album_root(path).ok_or_else(gallery_path_error)?;
    let priority = settings
        .cover_priority
        .map(ddb_desktop::artwork::Source::from);
    ddb_desktop::artwork::resolve(path, root, &priority, || {
        ddb_tags::read_artwork_path(path, 3).map(|art| art.map(|image| image.bytes))
    })
    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "No album artwork was found"))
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
    let extension = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "png"
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        "jpg"
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        "webp"
    } else {
        return Err(io::Error::other(
            "Album artwork is not a supported JPEG, PNG or WebP image",
        ));
    };
    Ok((bytes, extension))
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
    let (image, extension) = album_image(album_cover(&scope.track, settings)?)?;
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
    let cover = album_cover(&scope.track, settings)?;
    let path = match cover {
        ddb_desktop::artwork::Artwork::LocalFile(path) => {
            let _ = album_image(ddb_desktop::artwork::Artwork::LocalFile(path.clone()))?;
            path
        }
        embedded => {
            use std::{
                hash::{DefaultHasher, Hash, Hasher},
                os::unix::fs::DirBuilderExt,
            };
            let (image, extension) = album_image(embedded)?;
            let mut hash = DefaultHasher::new();
            image.hash(&mut hash);
            let name = format!("cover-{:016x}-{}.{extension}", hash.finish(), image.len());
            std::fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(cache)?;
            let path = cache.join(&name);
            match publish_album_image(cache, &name, &image, || {
                scope.still_current(&player.snapshot(), target)
            }) {
                Ok(path) => path,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let existing = ddb_vfs::GuardedLocalFile::read(&path, MAX_ALBUM_ART as u64)?;
                    if existing.bytes() != image {
                        return Err(io::Error::other(
                            "The cover cache contains a conflicting image",
                        ));
                    }
                    path
                }
                Err(error) => return Err(error),
            }
        }
    };
    if !scope.still_current(&player.snapshot(), target) {
        return Err(gallery_changed());
    }
    Ok(path)
}
