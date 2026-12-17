use super::{review_changed, review_local_path, reviewed_tags, validate_tag_edit, Edit, TagEditor};
use ddb_core::{
    tf::{Context, Program},
    Control, Player, Snapshot,
};
use ddb_gtk4::files::{
    ArtworkEdit, ArtworkKind, FileJob, FileProgress, MetadataEdit, MetadataPreviewRow,
    MetadataRequest, ReleaseReply, TrackActionTarget, TrackGainBatchTarget,
};
use ddb_plugin_api::{EntryId, PlaylistId, TagMap, Track};
use ddb_tags::{local_move::MovePlan, reviewed_tags::TagSourceStamp, Artwork, Options};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    sync::{atomic::Ordering, Arc},
};

#[derive(Default)]
pub(super) struct State {
    next: u64,
    pending: Option<Pending>,
}

struct Pending {
    playlist: TrackGainBatchTarget,
    before: Arc<Snapshot>,
    writes: Vec<TagWrite>,
    moves: Vec<MovePlan>,
}

struct TagWrite {
    path: PathBuf,
    stamp: TagSourceStamp,
    edit: Edit,
    rows: Vec<(EntryId, Arc<Track>)>,
}

fn progress(job: &FileJob, completed: usize, total: usize, path: &Path) -> io::Result<()> {
    if job.cancel.load(Ordering::Acquire) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Metadata operation cancelled",
        ));
    }
    job.publish(FileProgress {
        completed,
        total,
        current: Some(path.display().to_string()),
        item_permille: None,
    });
    Ok(())
}

pub(crate) fn target_rows(
    snapshot: &Snapshot,
    target: &TrackGainBatchTarget,
) -> io::Result<Vec<(EntryId, Arc<Track>)>> {
    let tab = snapshot
        .tabs
        .iter()
        .find(|tab| tab.id == target.tab && tab.revision == target.revision)
        .ok_or_else(review_changed)?;
    if target.tracks.is_empty() || target.tracks.len() > 256 {
        return Err(io::Error::other("Select between 1 and 256 tracks"));
    }
    let mut unique = HashSet::new();
    target
        .tracks
        .iter()
        .map(|target| {
            if !unique.insert(target.entry) {
                return Err(review_changed());
            }
            tab.entries
                .iter()
                .find(|row| row.id == target.entry && row.track.key == target.key)
                .map(|row| (row.id, row.track.clone()))
                .ok_or_else(review_changed)
        })
        .collect()
}

fn single(snapshot: &Snapshot, target: TrackActionTarget) -> io::Result<TrackGainBatchTarget> {
    let tab = snapshot
        .tabs
        .iter()
        .find(|tab| {
            tab.entries
                .iter()
                .any(|row| row.id == target.entry && row.track.key == target.key)
        })
        .ok_or_else(review_changed)?;
    Ok(TrackGainBatchTarget {
        tab: tab.id,
        revision: tab.revision,
        tracks: vec![target],
    })
}

fn kind_number(kind: ArtworkKind) -> u8 {
    match kind {
        ArtworkKind::Front => 3,
        ArtworkKind::Back => 4,
    }
}

const MAX_IMAGE: usize = 32 * 1024 * 1024;

fn read_image(path: &Path, kind: ArtworkKind) -> io::Result<Artwork> {
    let file = fs::File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("Choose a regular artwork file"));
    }
    let mut data = Vec::new();
    file.take((MAX_IMAGE + 1) as u64).read_to_end(&mut data)?;
    if data.len() > MAX_IMAGE {
        return Err(io::Error::other("Artwork is larger than 32 MiB"));
    }
    Ok(Artwork {
        bytes: data,
        mime: None,
        description: None,
        picture_type: kind_number(kind),
    })
}

fn output_name(
    source: &Path,
    root: Option<&Path>,
    template: &str,
    track: &Track,
) -> io::Result<PathBuf> {
    if template.is_empty() || template.len() > 1024 || template.chars().any(char::is_control) {
        return Err(io::Error::other(
            "Use a nonempty filename template of at most 1024 bytes",
        ));
    }
    let mut output = root
        .or_else(|| source.parent())
        .ok_or_else(review_changed)?
        .to_path_buf();
    if !output.is_absolute()
        || output
            .components()
            .any(|part| !matches!(part, Component::RootDir | Component::Normal(_)))
    {
        return Err(io::Error::other("Choose an absolute destination folder"));
    }
    // Only separators authored in the template can create a path component.
    for part in template.split('/') {
        if matches!(part, "" | "." | "..") {
            return Err(io::Error::other(
                "Filename template has an invalid path component",
            ));
        }
        let value = Program::compile(part)?
            .render(&Context {
                track: Some(track),
                suppress_dynamic: true,
                ..Context::default()
            })?
            .text;
        if value.trim().is_empty() {
            return Err(io::Error::other("A filename component rendered empty"));
        }
        output.push(ddb_converter::portable_component(&value));
    }
    if let Some(extension) = source.extension().and_then(|ext| ext.to_str()) {
        let name = output
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(review_changed)?;
        if !name
            .rsplit_once('.')
            .is_some_and(|(_, suffix)| suffix.eq_ignore_ascii_case(extension))
        {
            output.set_file_name(format!("{name}.{extension}"));
        }
    }
    Ok(output)
}

impl State {
    fn issue(&mut self) -> io::Result<u64> {
        self.pending = None;
        self.next = self.next.checked_add(1).ok_or_else(review_changed)?;
        Ok(self.next)
    }
}

impl TagEditor {
    pub(crate) fn release(
        &self,
        player: &Player,
        request: MetadataRequest,
    ) -> io::Result<ReleaseReply> {
        match request {
            MetadataRequest::Discard { ticket } => {
                let mut state = self.release.lock().map_err(|_| review_changed())?;
                if state.next == ticket {
                    state.pending = None;
                }
                Ok(ReleaseReply::Done)
            }
            MetadataRequest::Apply { ticket, job } => {
                let pending = {
                    let mut state = self.release.lock().map_err(|_| review_changed())?;
                    if state.next != ticket {
                        return Err(review_changed());
                    }
                    state.pending.take().ok_or_else(review_changed)?
                };
                pending.apply(player, &job)?;
                Ok(ReleaseReply::Done)
            }
            MetadataRequest::SaveArtwork {
                target,
                kind,
                output,
            } => {
                let snapshot = player.snapshot();
                let selection = single(&snapshot, target)?;
                let tracks = target_rows(&snapshot, &selection)?;
                let path = review_local_path(&tracks[0].1).ok_or_else(review_changed)?;
                let image =
                    ddb_tags::read_artwork_path(&path, kind_number(kind))?.ok_or_else(|| {
                        io::Error::other("This track does not have that embedded cover")
                    })?;
                target_rows(&player.snapshot(), &selection)?;
                let parent = output
                    .parent()
                    .filter(|p| p.is_absolute())
                    .ok_or_else(review_changed)?;
                let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
                tmp.write_all(&image.bytes)?;
                tmp.as_file().sync_all()?;
                tmp.persist_noclobber(&output)?;
                Ok(ReleaseReply::Done)
            }
            MetadataRequest::PreviewArtwork { target, edit } => {
                let ticket = self.release.lock().map_err(|_| review_changed())?.issue()?;
                let before = player.snapshot();
                let playlist = single(&before, target.clone())?;
                let rows = target_rows(&before, &playlist)?;
                let track = &rows[0].1;
                let path = review_local_path(track).ok_or_else(review_changed)?;
                let (meta, stamp) = reviewed_tags::inspect(
                    &path,
                    &Options {
                        include_artwork: true,
                        ..Options::default()
                    },
                )?;
                let stamp = stamp.ok_or_else(review_changed)?;
                let kind = match &edit {
                    ArtworkEdit::Import { kind, .. } | ArtworkEdit::Remove(kind) => *kind,
                };
                let mut pictures = meta.artwork;
                pictures.retain(|picture| picture.picture_type != kind_number(kind));
                if let ArtworkEdit::Import { image, .. } = edit {
                    pictures.push(read_image(&image, kind)?);
                }
                let edit = Edit {
                    artwork: Some(pictures),
                    ..Edit::default()
                };
                reviewed_tags::verify_edit(&path, stamp, &edit)?;
                player.confirm_tag_review(playlist.tab, playlist.revision, &rows)?;
                let visible = vec![MetadataPreviewRow {
                    target,
                    source: path.clone(),
                    destination: None,
                    tags: TagMap::new(),
                    problem: None,
                }];
                let writes = vec![TagWrite {
                    path,
                    stamp,
                    edit,
                    rows,
                }];
                self.finish_preview(
                    ticket,
                    Pending {
                        playlist,
                        before,
                        writes,
                        moves: vec![],
                    },
                    visible,
                )
            }
            MetadataRequest::Preview { target, edit, job } => {
                let ticket = self.release.lock().map_err(|_| review_changed())?.issue()?;
                let before = player.snapshot();
                let rows = target_rows(&before, &target)?;
                player.confirm_tag_review(target.tab, target.revision, &rows)?;
                let mut writes: Vec<TagWrite> = Vec::new();
                let mut moves = Vec::new();
                let mut write_paths = HashMap::<PathBuf, usize>::new();
                let mut move_paths = HashMap::<PathBuf, PathBuf>::new();
                let mut destinations = HashSet::new();
                let mut visible = Vec::new();
                for (index, ((id, track), row)) in rows.iter().zip(&target.tracks).enumerate() {
                    let path = review_local_path(track);
                    let mut view = MetadataPreviewRow {
                        target: row.clone(),
                        source: path
                            .clone()
                            .unwrap_or_else(|| PathBuf::from(&track.key.uri)),
                        destination: None,
                        tags: TagMap::new(),
                        problem: None,
                    };
                    progress(&job, index, rows.len(), &view.source)?;
                    let item = (|| -> io::Result<()> {
                        let path = path.ok_or_else(|| {
                            io::Error::other("Only whole direct local files can be edited")
                        })?;
                        match &edit {
                            MetadataEdit::FillFromFilename { pattern } => {
                                let tags = ddb_tags::guess_tags(&path, pattern)?;
                                validate_tag_edit(&tags)?;
                                view.tags = tags.clone();
                                if let Some(&slot) = write_paths.get(&path) {
                                    writes[slot].rows.push((*id, track.clone()));
                                } else {
                                    let (_, stamp) =
                                        reviewed_tags::inspect(&path, &Options::default())?;
                                    let stamp = stamp.ok_or_else(review_changed)?;
                                    let edit = Edit {
                                        tags,
                                        ..Edit::default()
                                    };
                                    reviewed_tags::verify_edit(&path, stamp, &edit)?;
                                    write_paths.insert(path.clone(), writes.len());
                                    writes.push(TagWrite {
                                        path,
                                        stamp,
                                        edit,
                                        rows: vec![(*id, track.clone())],
                                    });
                                }
                            }
                            MetadataEdit::RenameFromTags {
                                pattern,
                                destination_root,
                            } => {
                                let dest = output_name(
                                    &path,
                                    destination_root.as_deref(),
                                    pattern,
                                    track,
                                )?;
                                view.destination = Some(dest.clone());
                                if let Some(existing) = move_paths.get(&path) {
                                    if existing != &dest {
                                        return Err(io::Error::other(
                                            "One source generated two destinations",
                                        ));
                                    }
                                } else if dest != path {
                                    if !destinations.insert(dest.clone()) {
                                        return Err(io::Error::new(
                                            io::ErrorKind::AlreadyExists,
                                            "Two files generated the same destination",
                                        ));
                                    }
                                    moves.push(MovePlan::prepare(path.clone(), dest.clone())?);
                                    move_paths.insert(path, dest);
                                }
                            }
                        }
                        Ok(())
                    })();
                    if let Err(error) = item {
                        view.problem = Some(error.to_string());
                    }
                    visible.push(view);
                }
                if visible.iter().any(|row| row.problem.is_some()) {
                    moves.clear();
                    writes.clear();
                }
                self.finish_preview(
                    ticket,
                    Pending {
                        playlist: target,
                        before,
                        writes,
                        moves,
                    },
                    visible,
                )
            }
        }
    }

    fn finish_preview(
        &self,
        ticket: u64,
        pending: Pending,
        rows: Vec<MetadataPreviewRow>,
    ) -> io::Result<ReleaseReply> {
        let mut state = self.release.lock().map_err(|_| review_changed())?;
        if state.next != ticket {
            return Err(review_changed());
        }
        if rows.iter().all(|row| row.problem.is_none()) {
            state.pending = Some(pending);
        }
        Ok(ReleaseReply::MetadataPreview { ticket, rows })
    }
}

impl Pending {
    fn apply(self, player: &Player, job: &FileJob) -> io::Result<()> {
        let current = player.snapshot();
        let rows = target_rows(&self.before, &self.playlist)?;
        player.confirm_tag_review(self.playlist.tab, self.playlist.revision, &rows)?;
        if !self.moves.is_empty() {
            if current.playhead.status != ddb_core::PlaybackStatus::Stopped {
                return Err(io::Error::other("Stop playback before moving files"));
            }
            let moves = self
                .moves
                .iter()
                .map(|p| (p.source.clone(), p.destination.clone()))
                .collect::<Vec<_>>();
            for operation in &self.moves {
                operation.check()?;
            }
            let mut applied: Vec<&MovePlan> = Vec::new();
            let result = (|| -> io::Result<()> {
                for (index, operation) in self.moves.iter().enumerate() {
                    progress(job, index, self.moves.len(), &operation.source)?;
                    operation.apply()?;
                    applied.push(operation);
                }
                refresh_moved(player, &self.before, &moves)?;
                Ok(())
            })();
            if let Err(error) = result {
                let failures = applied
                    .into_iter()
                    .rev()
                    .filter_map(|item| {
                        item.rollback()
                            .err()
                            .map(|err| format!("{}: {err}", item.destination.display()))
                    })
                    .collect::<Vec<_>>();
                return if failures.is_empty() {
                    Err(error)
                } else {
                    Err(io::Error::other(format!(
                        "{error}; could not restore {}",
                        failures.join(", ")
                    )))
                };
            }
            return Ok(());
        }
        for file in &self.writes {
            reviewed_tags::verify_edit(&file.path, file.stamp, &file.edit)?;
        }
        apply_writes(
            player,
            self.playlist.tab,
            self.playlist.revision,
            &rows,
            self.writes,
            job,
        )
    }
}

fn refresh_moved(
    player: &Player,
    before: &Snapshot,
    moves: &[(PathBuf, PathBuf)],
) -> io::Result<usize> {
    player.refresh_moved_local_files(before, moves)
}

fn apply_writes(
    player: &Player,
    tab: PlaylistId,
    revision: u64,
    rows: &[(EntryId, Arc<Track>)],
    writes: Vec<TagWrite>,
    job: &FileJob,
) -> io::Result<()> {
    let mut refreshed = Vec::new();
    let len = writes.len();
    let result = (|| -> io::Result<()> {
        for (index, file) in writes.into_iter().enumerate() {
            progress(job, index, len, &file.path)?;
            let receipt = reviewed_tags::write(&file.path, file.stamp, &file.edit, || {
                if job.cancel.load(Ordering::Acquire) {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "Metadata operation cancelled",
                    ));
                }
                player.confirm_tag_review(tab, revision, rows)
            })?;
            let meta = receipt.refreshed?;
            for (id, track) in file.rows {
                let mut tags = meta.tags.clone();
                for field in ["duration", "duration_ms"] {
                    if let Some(value) = track.tags.get(field) {
                        tags.insert(field.to_owned(), value.clone());
                    }
                }
                refreshed.push((id, track, tags));
            }
        }
        Ok(())
    })();
    if !refreshed.is_empty() {
        player.refresh_tags_for_entries_checked(tab, revision, &refreshed)?;
    }
    result
}
