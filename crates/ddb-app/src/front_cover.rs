//! One explicit, checked embedded front cover edit at a time.
use ddb_core::{
    front_cover_write::{
        CoverFormat, CoverImage, FrontCoverChange, FrontCoverCommit, FrontCoverEdit,
        FrontCoverInfo, FrontCoverPreview, FrontCoverWritePlan, MAX_COVER_INPUT_BYTES,
    },
    Player,
};
use ddb_gtk4::files::{
    FrontCoverAction, FrontCoverDetails, FrontCoverEditRequest, FrontCoverSummary,
    FrontCoverThumbnail, FrontCoverView, TrackActionTarget,
};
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
