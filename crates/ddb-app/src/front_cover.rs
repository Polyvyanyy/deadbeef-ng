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
}

fn gallery_changed() -> io::Error {
    io::Error::other("The selected track or playlist changed; reopen Track Properties")
}

impl GalleryScope {
    fn capture(snapshot: &Snapshot, target: &TrackActionTarget) -> io::Result<Self> {
        let tab = snapshot
            .tabs
            .iter()
            .find(|tab| snapshot.active == Some(tab.id))
            .ok_or_else(gallery_changed)?;
        let row = tab
            .entries
            .iter()
            .find(|row| row.id == target.entry && row.track.key == target.key)
            .ok_or_else(gallery_changed)?;
        Ok(Self {
            tab: tab.id,
            revision: tab.revision,
            track: row.track.clone(),
        })
    }

    fn still_current(&self, snapshot: &Snapshot, target: &TrackActionTarget) -> bool {
        let Some(tab) = snapshot
            .tabs
            .iter()
            .find(|tab| tab.id == self.tab && snapshot.active == Some(self.tab))
        else {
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

/// Read only the requested active occurrence; tags owns the guarded source
/// open and metadata limits. It does not check playback or lock the writer.
pub fn list_gallery(
    player: &Player,
    target: &TrackActionTarget,
) -> io::Result<EmbeddedArtworkView> {
    let scope = GalleryScope::capture(&player.snapshot(), target)?;
    let gallery = ddb_tags::front_cover::inspect_flac_artwork(&scope.track);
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
