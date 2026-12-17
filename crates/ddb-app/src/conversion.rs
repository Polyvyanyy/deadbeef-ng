//! Authorized, no-overwrite WAVE export. A one-use preview binds exact playlist
//! entries, immutable source signatures, and the actual destination directory.
use ddb_converter::{Existing, Outcome, WavJob, WavOutputPlan, WavPreset};
use ddb_core::{
    tf::{Context, Program},
    Control, Player,
};
use ddb_gtk4::files::{ConversionNaming, CONVERSION_FILENAME_PATTERN_MAX_BYTES};
use ddb_plugin_api::{Decoder, EntryId, Track, TrackKey};
use ddb_vfs::GuardedLocalDirectory;
mod folders;
pub(crate) mod naming;
mod release;
use folders::{FolderPlan, OpenFolders, Output};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs::{self, File, Metadata},
    io,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

const MAX_ROWS: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Stamp {
    dev: u64,
    ino: u64,
    bytes: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl From<&Metadata> for Stamp {
    fn from(meta: &Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            bytes: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        }
    }
}

#[derive(Default)]
pub(crate) struct Converter {
    state: Mutex<State>,
    release: Mutex<release::State>,
}

#[derive(Default)]
struct State {
    ticket: u64,
    latest: Option<Prepared>,
}

struct Input {
    track: Arc<Track>,
    stamp: Stamp,
    canonical: Option<PathBuf>,
}

struct ResolvedRow {
    track: Arc<Track>,
    position: usize,
    total: usize,
    playlist: String,
}

fn filename_program(source: Option<&str>) -> io::Result<Option<Program>> {
    let Some(source) = source else {
        return Ok(None);
    };
    if source.len() > CONVERSION_FILENAME_PATTERN_MAX_BYTES {
        return Err(io::Error::other(format!(
            "Filename format is limited to {CONVERSION_FILENAME_PATTERN_MAX_BYTES} UTF-8 bytes"
        )));
    }
    if source.trim().is_empty() || source.chars().any(char::is_control) {
        return Err(io::Error::other(
            "Use a nonempty, single-line filename format, or clear it for automatic naming",
        ));
    }
    Program::compile(source)
        .map(Some)
        .map_err(|error| io::Error::other(format!("Invalid filename format: {error}")))
}

fn filename_stem(program: Option<&Program>, row: &ResolvedRow, path: &Path) -> io::Result<String> {
    let track = &row.track;
    if let Some(program) = program {
        let rendered = program
            .render(&Context {
                track: Some(track),
                playlist: Some(&row.playlist),
                list_index: Some(row.position),
                list_total: Some(row.total),
                rate: track.sample_rate.unwrap_or_default(),
                suppress_dynamic: true,
                ..Context::default()
            })
            .map_err(|error| {
                io::Error::other(format!("Could not render filename format: {error}"))
            })?;
        if rendered
            .text
            .trim_matches(|ch: char| ch.is_whitespace() || ch == '.')
            .is_empty()
        {
            return Err(io::Error::other(
                "Filename format produced no usable name for a selected track",
            ));
        }
        // Treat the entire result as text, even if the template or a tag
        // contains path separators. Only the existing pinned folder is writable.
        return Ok(ddb_converter::portable_component(&rendered.text));
    }
    let title = track
        .tags
        .get("title")
        .and_then(|values| values.first())
        .map(String::as_str)
        .filter(|title| !title.trim().is_empty())
        .or_else(|| path.file_stem().and_then(|stem| stem.to_str()))
        .unwrap_or("Track");
    Ok(ddb_converter::portable_component(title))
}

struct Prepared {
    rows: Vec<(EntryId, TrackKey)>,
    inputs: HashMap<TrackKey, Input>,
    folder: Dir,
    outputs: Vec<Output>,
    folders: Option<FolderPlan>,
    preset: WavPreset,
    naming: ConversionNaming,
}

struct Dir {
    display: PathBuf,
    open: File,
    node: (u64, u64),
}

impl Dir {
    fn read(path: &Path) -> io::Result<Self> {
        if !path.is_absolute() {
            return Err(io::Error::other(
                "Choose an existing absolute output folder",
            ));
        }
        let display = fs::canonicalize(path)?;
        let metadata = fs::symlink_metadata(&display)?;
        if !metadata.is_dir() {
            return Err(io::Error::other("The output destination must be a folder"));
        }
        let open = File::open(&display)?;
        let actual = open.metadata()?;
        if !actual.is_dir() || !same_node(&metadata, &actual) {
            return Err(io::Error::other("The output folder changed while opening"));
        }
        Ok(Self {
            display,
            open,
            node: (actual.dev(), actual.ino()),
        })
    }

    fn guarded(&self) -> io::Result<Arc<GuardedLocalDirectory>> {
        self.anchor()?;
        GuardedLocalDirectory::retain(&self.open).map(Arc::new)
    }

    fn explain(&self, error: io::Error) -> io::Error {
        let anchor = format!("/proc/self/fd/{}/", self.open.as_raw_fd());
        let display = format!("{}/", self.display.display());
        let message = error.to_string();
        if message.contains(&anchor) {
            io::Error::new(error.kind(), message.replace(&anchor, &display))
        } else {
            error
        }
    }

    fn anchor(&self) -> io::Result<PathBuf> {
        let actual = fs::symlink_metadata(&self.display)?;
        if !actual.is_dir() || (actual.dev(), actual.ino()) != self.node {
            return Err(io::Error::other(
                "The output folder changed after preview; choose it again",
            ));
        }
        let anchor = PathBuf::from(format!("/proc/self/fd/{}", self.open.as_raw_fd()));
        if !same_node(&actual, &fs::metadata(&anchor)?) {
            return Err(io::Error::other("Cannot pin the selected output folder"));
        }
        Ok(anchor)
    }
}

fn same_node(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

pub(crate) struct Summary {
    pub written: Vec<PathBuf>,
    pub failures: Vec<String>,
    pub cancelled: bool,
    pub completed_naming: Option<ConversionNaming>,
}

impl Converter {
    pub fn preview(
        &self,
        player: &Player,
        rows: Vec<(EntryId, TrackKey)>,
        folder: &Path,
        preset: WavPreset,
        filename_pattern: Option<&str>,
        preserve_structure: bool,
    ) -> io::Result<(u64, Vec<WavOutputPlan>)> {
        let ticket = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| io::Error::other("Converter unavailable"))?;
            state.latest = None;
            state.ticket = state
                .ticket
                .checked_add(1)
                .ok_or_else(|| io::Error::other("Conversion ticket limit reached"))?;
            state.ticket
        };
        if rows.is_empty() || rows.len() > MAX_ROWS {
            return Err(io::Error::other("Select between 1 and 256 playlist rows"));
        }
        let filename = filename_program(filename_pattern)?;
        let tracks = exact_tracks(player, &rows)?;
        let folder = Dir::read(folder)?;
        let paths = tracks
            .iter()
            .map(|row| {
                let path = ddb_vfs::local_path(&row.track.key.uri)?;
                if !path.is_absolute() {
                    return Err(io::Error::other(
                        "Only finite local PCM tracks can be exported",
                    ));
                }
                if preserve_structure {
                    fs::canonicalize(path)
                } else {
                    Ok(path)
                }
            })
            .collect::<io::Result<Vec<_>>>()?;
        let directories = if preserve_structure {
            folders::source_relatives(&paths)?
        } else {
            vec![PathBuf::new(); rows.len()]
        };
        let mut inputs = HashMap::with_capacity(rows.len());
        let mut used_names = HashMap::<PathBuf, HashSet<String>>::new();
        let mut outputs = Vec::with_capacity(rows.len());
        for ((row, path), directory) in tracks.into_iter().zip(paths).zip(directories) {
            let metadata = fs::metadata(&path)?;
            if !metadata.is_file() {
                return Err(io::Error::other(
                    "The converter requires a regular local media file",
                ));
            }
            let selected_path = ddb_vfs::local_path(&row.track.key.uri)?;
            let stem = filename_stem(filename.as_ref(), &row, &selected_path)?;
            let track = row.track;
            let used = used_names.entry(directory.clone()).or_default();
            let mut name = format!("{stem}.wav");
            let mut n = 2;
            while !used.insert(name.to_lowercase()) {
                name = format!("{stem} ({n}).wav");
                n += 1;
            }
            outputs.push(Output { directory, name });
            inputs.insert(
                track.key.clone(),
                Input {
                    track,
                    stamp: Stamp::from(&metadata),
                    canonical: preserve_structure.then_some(path),
                },
            );
        }
        let folders = if preserve_structure {
            Some(FolderPlan::capture(&folder.guarded()?, &outputs)?)
        } else {
            None
        };
        let prepared = Prepared {
            rows,
            inputs,
            folder,
            outputs,
            folders,
            preset,
            naming: ConversionNaming {
                filename_pattern: filename_pattern.map(str::to_owned),
                preserve_structure,
            },
        };
        let preview = prepared.preview()?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("Converter unavailable"))?;
        if state.ticket != ticket {
            return Err(io::Error::other("Converter options changed during preview"));
        }
        state.latest = Some(prepared);
        Ok((ticket, preview))
    }

    pub fn discard_preview(&self, ticket: u64) -> io::Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("Converter unavailable"))?;
        if state.ticket == ticket {
            state.latest = None;
        }
        Ok(())
    }

    pub fn run(&self, player: &Player, ticket: u64, cancel: &AtomicBool) -> io::Result<Summary> {
        let prepared = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| io::Error::other("Converter unavailable"))?;
            if state.ticket != ticket {
                return Err(io::Error::other(
                    "The preview is no longer current; preview again",
                ));
            }
            state
                .latest
                .take()
                .ok_or_else(|| io::Error::other("The preview was already used; preview again"))?
        };
        exact_tracks(player, &prepared.rows)?;
        if cancel.load(Ordering::Acquire) {
            return Ok(cancelled());
        }
        // Recheck every destination and source before creating any directories.
        // The actual source opens still validate the same exact signatures.
        let (jobs, opened) = if let Some(plan) = &prepared.folders {
            prepared.preview()?;
            if cancel.load(Ordering::Acquire) {
                return Ok(cancelled());
            }
            let opened =
                match plan.materialize(&prepared.folder.guarded()?, &prepared.outputs, cancel) {
                    Ok(opened) => opened,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                        return Ok(cancelled())
                    }
                    Err(error) => return Err(error),
                };
            (prepared.jobs(Some(&opened))?, Some(opened))
        } else {
            let jobs = prepared.jobs(None)?;
            ddb_converter::preflight_wav(&jobs, prepared.preset, &|key| prepared.open(key))
                .map_err(|error| prepared.folder.explain(error))?;
            (jobs, None)
        };
        let results = ddb_converter::batch_wav_with_preset_and_metadata(
            &jobs,
            prepared.preset,
            Some(2),
            |key| prepared.open(key),
            cancel,
            |_, _| {}, // Batch status is indeterminate; no fabricated percentage.
            |index, _| {
                // This operation does not attach metadata. Before publication,
                // ensure the already-pinned parent is still in the planned tree.
                if let (Some(plan), Some(opened)) = (&prepared.folders, &opened) {
                    plan.recheck_leaf(
                        &prepared.folder.guarded()?,
                        opened,
                        &prepared.outputs[index],
                    )?;
                }
                Ok(())
            },
        )
        .map_err(|error| prepared.explain_jobs(error, &jobs))?;
        let mut result = Summary {
            written: Vec::new(),
            failures: Vec::new(),
            cancelled: false,
            completed_naming: None,
        };
        for (outcome, output) in results.into_iter().zip(&prepared.outputs) {
            let name = output.relative_path();
            match outcome {
                Ok(Outcome::Written { .. }) => {
                    result.written.push(prepared.folder.display.join(&name))
                }
                Ok(Outcome::Skipped) => result
                    .failures
                    .push(format!("{}: output skipped", name.display())),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => result.cancelled = true,
                Err(err) => result.failures.push(format!(
                    "{}: {}",
                    name.display(),
                    prepared.explain_jobs(err, &jobs)
                )),
            }
        }
        if !result.cancelled
            && !cancel.load(Ordering::Acquire)
            && result.failures.is_empty()
            && result.written.len() == prepared.outputs.len()
        {
            result.completed_naming = Some(prepared.naming);
        }
        Ok(result)
    }
}

fn cancelled() -> Summary {
    Summary {
        written: Vec::new(),
        failures: Vec::new(),
        cancelled: true,
        completed_naming: None,
    }
}

impl Prepared {
    fn open(&self, key: &TrackKey) -> io::Result<Box<dyn Decoder>> {
        let input = self
            .inputs
            .get(key)
            .ok_or_else(|| io::Error::other("The source was not previewed"))?;
        if let Some(canonical) = &input.canonical {
            let incoming = fs::canonicalize(ddb_vfs::local_path(&key.uri)?)?;
            if &incoming != canonical {
                return Err(io::Error::other(
                    "An input folder changed after preview; preview again",
                ));
            }
        }
        let loaded = crate::playback::open_bookmark_source(&input.track)?;
        if Stamp::from(&loaded.metadata) != input.stamp {
            return Err(io::Error::other(
                "An input changed after preview; preview again",
            ));
        }
        Ok(loaded.decoder)
    }

    fn jobs(&self, opened: Option<&OpenFolders>) -> io::Result<Vec<WavJob>> {
        let dir = self.folder.anchor()?;
        self.rows
            .iter()
            .zip(&self.outputs)
            .map(|((_, key), output)| {
                let destination = match opened {
                    Some(opened) => opened
                        .directory(&output.directory)?
                        .child_path(OsStr::new(&output.name))?,
                    None if output.directory.as_os_str().is_empty() => dir.join(&output.name),
                    None => return Err(io::Error::other("The output directory was not pinned")),
                };
                Ok(WavJob {
                    sources: vec![key.clone()],
                    source_paths: vec![ddb_vfs::local_path(&key.uri)?],
                    destination,
                    existing: Existing::Error,
                })
            })
            .collect()
    }

    fn explain_jobs(&self, error: io::Error, jobs: &[WavJob]) -> io::Error {
        if self.folders.is_none() {
            return self.folder.explain(error);
        }
        let original = error.to_string();
        let mut display = original.clone();
        for (job, output) in jobs.iter().zip(&self.outputs) {
            if let Some(path) = job.destination.to_str() {
                display = display.replace(
                    path,
                    &self
                        .folder
                        .display
                        .join(output.relative_path())
                        .to_string_lossy(),
                );
            }
        }
        if display == original {
            error
        } else {
            io::Error::new(error.kind(), display)
        }
    }

    fn preview(&self) -> io::Result<Vec<WavOutputPlan>> {
        if let Some(plan) = &self.folders {
            plan.check_destinations(&self.folder.guarded()?, &self.outputs)?;
            return self
                .rows
                .iter()
                .zip(&self.outputs)
                .map(|((_, key), output)| {
                    let audio = ddb_converter::inspect_wav_audio(
                        std::slice::from_ref(key),
                        self.preset,
                        &|key| self.open(key),
                    )?;
                    Ok(WavOutputPlan::Ready {
                        destination: self.folder.display.join(output.relative_path()),
                        target: audio.target,
                        frames: audio.frames,
                        pcm_bytes: audio.pcm_bytes,
                    })
                })
                .collect();
        }
        let mut preview =
            ddb_converter::preflight_wav(&self.jobs(None)?, self.preset, &|key| self.open(key))
                .map_err(|error| self.folder.explain(error))?;
        for (row, output) in preview.iter_mut().zip(&self.outputs) {
            match row {
                WavOutputPlan::Ready { destination, .. }
                | WavOutputPlan::Skipped { destination } => {
                    *destination = self.folder.display.join(output.relative_path());
                }
            }
        }
        Ok(preview)
    }
}

fn exact_tracks(player: &Player, rows: &[(EntryId, TrackKey)]) -> io::Result<Vec<ResolvedRow>> {
    let snapshot = player.snapshot();
    let mut ids = HashSet::with_capacity(rows.len());
    rows.iter()
        .map(|(id, key)| {
            if !ids.insert(*id) {
                return Err(io::Error::other(
                    "A playlist row was selected more than once",
                ));
            }
            snapshot
                .tabs
                .iter()
                .find_map(|tab| {
                    tab.entries
                        .iter()
                        .enumerate()
                        .find(|(_, row)| row.id == *id && row.track.key == *key)
                        .map(|(index, row)| ResolvedRow {
                            track: row.track.clone(),
                            position: index + 1,
                            total: tab.entries.len(),
                            playlist: tab.title.clone(),
                        })
                })
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "A selected playlist entry changed")
                })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wave() -> Vec<u8> {
        let mut wav = b"RIFF".to_vec();
        wav.extend(52_u32.to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16_u32.to_le_bytes());
        wav.extend(1_u16.to_le_bytes());
        wav.extend(1_u16.to_le_bytes());
        wav.extend(8000_u32.to_le_bytes());
        wav.extend(16000_u32.to_le_bytes());
        wav.extend(2_u16.to_le_bytes());
        wav.extend(16_u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend(16_u32.to_le_bytes());
        for n in 1..=8_i16 {
            wav.extend(n.to_le_bytes());
        }
        wav
    }

    #[test]
    fn preview_is_read_only_and_explicit_run_exports_exact_distinct_local_ranges() -> io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("source.wav");
        let output = dir.path().join("output");
        fs::create_dir(&output)?;
        let bytes = wave();
        fs::write(&input, &bytes)?;
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let mut first = ddb_playlist::uri_track(input.to_str().unwrap());
        first.key.range = ddb_plugin_api::TrackRange::new(0, Some(3))?;
        let mut second = first.clone();
        second.key.range = ddb_plugin_api::TrackRange::new(3, Some(8))?;
        player.apply(ddb_core::Command::Insert {
            tab,
            at: None,
            tracks: vec![first, second],
        })?;
        let rows = player.snapshot().tabs[0]
            .entries
            .iter()
            .map(|row| (row.id, row.track.key.clone()))
            .collect::<Vec<_>>();
        let converter = Converter::default();
        let (ticket, preview) = converter.preview(
            &player,
            rows.clone(),
            &output,
            WavPreset::Preserve,
            None,
            false,
        )?;
        assert_eq!(fs::read_dir(&output)?.count(), 0);
        assert!(
            matches!(&preview[0], WavOutputPlan::Ready {destination,frames:3,pcm_bytes:6,..} if destination.ends_with("source.wav"))
        );
        assert!(
            matches!(&preview[1], WavOutputPlan::Ready {destination,frames:5,pcm_bytes:10,..} if destination.ends_with("source (2).wav"))
        );
        let result = converter.run(&player, ticket, &AtomicBool::new(false))?;
        assert!(result.failures.is_empty() && !result.cancelled);
        assert_eq!(&fs::read(&result.written[0])?[44..], &[1, 0, 2, 0, 3, 0]);
        assert_eq!(
            &fs::read(&result.written[1])?[44..],
            &[4, 0, 5, 0, 6, 0, 7, 0, 8, 0]
        );
        assert!(converter
            .run(&player, ticket, &AtomicBool::new(false))
            .is_err());
        let refused = converter
            .preview(&player, rows, &output, WavPreset::Preserve, None, false)
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains(output.to_str().unwrap()) && !refused.contains("/proc/self/fd/"),
            "{refused}"
        );
        assert_eq!(fs::read(input)?, bytes);
        Ok(())
    }

    #[test]
    fn filename_program_has_a_byte_limit_and_rejects_blank_or_malformed_patterns() {
        assert!(filename_program(None).unwrap().is_none());
        assert!(filename_program(Some("%title%")).unwrap().is_some());
        for malformed in ["", "  ", "part\nname", "%unterminated"] {
            assert!(filename_program(Some(malformed)).is_err(), "{malformed:?}");
        }
        let max = CONVERSION_FILENAME_PATTERN_MAX_BYTES;
        assert!(filename_program(Some(&"é".repeat(max / 2))).is_ok());
        assert!(filename_program(Some(&"é".repeat(max / 2 + 1))).is_err());
    }

    #[test]
    fn formatted_names_are_pinned_single_components_and_discard_is_ticket_scoped() -> io::Result<()>
    {
        use ddb_gtk4::files::CONVERSION_CLASSIC_FILENAME_PATTERN;
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("original.wav");
        let output = dir.path().join("output");
        fs::create_dir(&output)?;
        fs::write(&input, wave())?;
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let mut first = ddb_playlist::uri_track(input.to_str().unwrap());
        first.key.range = ddb_plugin_api::TrackRange::new(0, Some(3))?;
        first
            .tags
            .insert("artist".into(), vec!["Synth/Artist".into()]);
        first.tags.insert("title".into(), vec!["A/B".into()]);
        first.tags.insert("track".into(), vec!["7".into()]);
        let mut second = first.clone();
        second.key.range = ddb_plugin_api::TrackRange::new(3, Some(8))?;
        player.apply(ddb_core::Command::Insert {
            tab,
            at: None,
            tracks: vec![first, second],
        })?;
        let selected = player.snapshot().tabs[0]
            .entries
            .iter()
            .map(|row| (row.id, row.track.key.clone()))
            .collect::<Vec<_>>();
        let converter = Converter::default();
        let prepare = |pattern| {
            converter.preview(
                &player,
                selected.clone(),
                &output,
                WavPreset::Preserve,
                Some(pattern),
                false,
            )
        };
        let pattern = format!("../{CONVERSION_CLASSIC_FILENAME_PATTERN}");
        let abandoned = prepare(&pattern)?.0;
        assert!(prepare("%unterminated").is_err());
        let no_cancel = AtomicBool::new(false);
        assert!(converter.run(&player, abandoned, &no_cancel).is_err());
        assert!(prepare("...").is_err());
        assert_eq!(fs::read_dir(&output)?.count(), 0);

        let first_ticket = prepare(&pattern)?.0;
        let (ticket, preview) = prepare(&pattern)?;
        converter.discard_preview(first_ticket)?;
        let expected = [
            output.join("_07. Synth_Artist - A_B.wav"),
            output.join("_07. Synth_Artist - A_B (2).wav"),
        ];
        for (plan, name) in preview.iter().zip(&expected) {
            assert!(matches!(plan, WavOutputPlan::Ready {destination, ..} if destination == name));
        }
        assert_eq!(fs::read_dir(&output)?.count(), 0);
        let done = converter.run(&player, ticket, &no_cancel)?;
        assert!(done.failures.is_empty());
        assert_eq!(done.written, expected);
        assert_eq!(&fs::read(&expected[0])?[44..], &[1, 0, 2, 0, 3, 0]);
        assert_eq!(
            &fs::read(&expected[1])?[44..],
            &[4, 0, 5, 0, 6, 0, 7, 0, 8, 0],
        );
        assert!(
            prepare(&pattern).is_err(),
            "confirmed files must not be overwritten"
        );
        let (unused, _) = prepare("Never written %title%")?;
        converter.discard_preview(unused)?;
        assert!(converter.run(&player, unused, &no_cancel).is_err());
        assert_eq!(fs::read_dir(&output)?.count(), 2);
        assert_eq!(fs::read_dir(dir.path())?.count(), 2);
        assert_eq!(fs::read(input)?, wave());
        Ok(())
    }

    #[test]
    fn same_content_replacement_does_not_pass_an_older_preview() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("source.wav");
        let output = dir.path().join("output");
        fs::create_dir(&output)?;
        let bytes = wave();
        fs::write(&input, &bytes)?;
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        player.apply(ddb_core::Command::Insert {
            tab,
            at: None,
            tracks: vec![ddb_playlist::uri_track(input.to_str().unwrap())],
        })?;
        let row = &player.snapshot().tabs[0].entries[0];
        let converter = Converter::default();
        let (ticket, _) = converter.preview(
            &player,
            vec![(row.id, row.track.key.clone())],
            &output,
            WavPreset::Preserve,
            None,
            false,
        )?;
        fs::rename(&input, dir.path().join("old.wav"))?;
        fs::write(&input, bytes)?;
        assert!(converter
            .run(&player, ticket, &AtomicBool::new(false))
            .is_err());
        assert_eq!(fs::read_dir(&output)?.count(), 0);
        Ok(())
    }

    #[test]
    fn cancel_and_output_directory_replacement_leave_no_exported_file() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("source.wav");
        let output = dir.path().join("output");
        let prior_output = dir.path().join("renamed-output");
        fs::create_dir(&output)?;
        fs::write(&input, wave())?;
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        player.apply(ddb_core::Command::Insert {
            tab,
            at: None,
            tracks: vec![ddb_playlist::uri_track(input.to_str().unwrap())],
        })?;
        let row = &player.snapshot().tabs[0].entries[0];
        let selected = vec![(row.id, row.track.key.clone())];
        let converter = Converter::default();
        let (ticket, _) = converter.preview(
            &player,
            selected.clone(),
            &output,
            WavPreset::Preserve,
            None,
            false,
        )?;
        let cancelled = converter.run(&player, ticket, &AtomicBool::new(true))?;
        assert!(
            cancelled.cancelled && cancelled.written.is_empty() && cancelled.failures.is_empty()
        );
        assert_eq!(fs::read_dir(&output)?.count(), 0);

        let (ticket, _) =
            converter.preview(&player, selected, &output, WavPreset::Preserve, None, false)?;
        fs::rename(&output, &prior_output)?;
        fs::create_dir(&output)?;
        assert!(converter
            .run(&player, ticket, &AtomicBool::new(false))
            .is_err());
        assert_eq!(fs::read_dir(&output)?.count(), 0);
        assert_eq!(fs::read_dir(&prior_output)?.count(), 0);
        Ok(())
    }

    #[test]
    fn preserve_folders_mirrors_only_relative_source_parents_after_confirmation() -> io::Result<()>
    {
        use ddb_gtk4::files::{
            ConversionOptions, ConversionRow, DitherSetting, FileControl, FileReply, FileRequest,
            WavePreset,
        };
        let scratch = tempfile::tempdir()?;
        let left = scratch.path().join("inputs/A/Disc/image.wav");
        let right = scratch.path().join("inputs/B/image.wav");
        let output = scratch.path().join("output");
        fs::create_dir_all(left.parent().unwrap())?;
        fs::create_dir_all(right.parent().unwrap())?;
        fs::create_dir_all(output.join("A"))?;
        fs::write(&left, wave())?;
        fs::write(&right, wave())?;
        let player = Arc::new(Player::new());
        let tab = player.snapshot().active.unwrap();
        let mut first = ddb_playlist::uri_track(left.to_str().unwrap());
        first.key.range = ddb_plugin_api::TrackRange::new(0, Some(3))?;
        let mut second = first.clone();
        second.key.range = ddb_plugin_api::TrackRange::new(3, Some(8))?;
        player.apply(ddb_core::Command::Insert {
            tab,
            at: None,
            tracks: vec![
                first,
                ddb_playlist::uri_track(right.to_str().unwrap()),
                second,
            ],
        })?;
        let rows = player.snapshot().tabs[0]
            .entries
            .iter()
            .map(|row| ConversionRow {
                entry: row.id,
                key: row.track.key.clone(),
            })
            .collect();
        let options = ConversionOptions {
            rows,
            folder: output.clone(),
            preset: WavePreset::Preserve,
            dither: DitherSetting::Off,
            filename_pattern: Some("%filename%".into()),
            preserve_structure: true,
        };
        let prefs = scratch.path().join("private/preferences.json");
        let store = prefs.with_file_name("wave-naming");
        let settings = || crate::preferences::Settings::new(prefs.clone(), ddb_cli::Output::Null);
        let files = crate::files::GtkFiles::new(player.clone()).with_preferences(settings());
        assert!(matches!(
            files.execute(FileRequest::ConverterNaming).map_err(io::Error::other)?,
            FileReply::ConverterNaming { choices, problem: None }
                if choices == ConversionNaming::default()
        ));
        let mut invalid = options.clone();
        invalid.filename_pattern = Some("%unterminated".into());
        assert!(files
            .execute(FileRequest::ConverterPreview(invalid))
            .is_err());
        assert!(!store.exists());
        let expected = [
            output.join("A/Disc/image.wav"),
            output.join("B/image.wav"),
            output.join("A/Disc/image (2).wav"),
        ];
        let preview = || -> io::Result<u64> {
            let reply = files
                .execute(FileRequest::ConverterPreview(options.clone()))
                .map_err(io::Error::other)?;
            let FileReply::ConverterPreview { ticket, outputs } = reply else {
                panic!("expected typed preview");
            };
            assert!(outputs.iter().map(|row| &row.path).eq(&expected));
            assert!(outputs.iter().map(|row| row.frames).eq([3, 8, 5]));
            assert!(!output.join("A/Disc").exists() && !output.join("B").exists());
            assert!(!store.exists());
            Ok(ticket)
        };
        let ticket = preview()?;
        let cancelled = files
            .execute(FileRequest::ConverterRun {
                ticket,
                cancel: Arc::new(AtomicBool::new(true)),
            })
            .map_err(io::Error::other)?;
        assert!(matches!(
            cancelled,
            FileReply::ConverterDone { written, failures, cancelled: true, .. }
                if written.is_empty() && failures.is_empty()
        ));
        assert!(!output.join("A/Disc").exists() && !output.join("B").exists());
        assert!(!store.exists());

        let ticket = preview()?;
        let result = files
            .execute(FileRequest::ConverterRun {
                ticket,
                cancel: Arc::new(AtomicBool::new(false)),
            })
            .map_err(io::Error::other)?;
        let FileReply::ConverterDone {
            written,
            failures,
            cancelled,
            naming_warning,
        } = result
        else {
            panic!("expected typed completion");
        };
        assert!(!cancelled && failures.is_empty(), "{failures:?}");
        assert!(naming_warning.is_none(), "{naming_warning:?}");
        assert_eq!(written, expected);
        assert!(store.is_file());
        assert!(!prefs.exists(), "global preferences must not be written");
        let reopened = crate::files::GtkFiles::new(player).with_preferences(settings());
        assert!(matches!(
            reopened.execute(FileRequest::ConverterNaming).map_err(io::Error::other)?,
            FileReply::ConverterNaming { choices, problem: None }
                if choices.filename_pattern.as_deref() == Some("%filename%")
                    && choices.preserve_structure
        ));
        assert_eq!(&fs::read(&expected[0])?[44..], &[1, 0, 2, 0, 3, 0]);
        assert_eq!(fs::read(&expected[1])?, wave());
        assert_eq!(
            &fs::read(&expected[2])?[44..],
            &[4, 0, 5, 0, 6, 0, 7, 0, 8, 0],
        );
        assert_eq!(fs::read(left)?, wave());
        assert_eq!(fs::read(right)?, wave());
        Ok(())
    }

    #[test]
    fn gtk_file_control_exposes_only_real_wav_output_and_effective_dither() -> io::Result<()> {
        use ddb_gtk4::files::{
            ConversionOptions, ConversionRow, DitherSetting, FileControl, FileReply, FileRequest,
            WavePreset,
        };
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("source.wav");
        let output = dir.path().join("output");
        fs::create_dir(&output)?;
        fs::write(&input, wave())?;
        let player = Arc::new(Player::new());
        let tab = player.snapshot().active.unwrap();
        player.apply(ddb_core::Command::Insert {
            tab,
            at: None,
            tracks: vec![ddb_playlist::uri_track(input.to_str().unwrap())],
        })?;
        let snapshot = player.snapshot();
        let row = &snapshot.tabs[0].entries[0];
        let files = crate::files::GtkFiles::new(player);
        assert!(files.can_convert());
        let preview = files
            .execute(FileRequest::ConverterPreview(ConversionOptions {
                rows: vec![ConversionRow {
                    entry: row.id,
                    key: row.track.key.clone(),
                }],
                folder: output.clone(),
                preset: WavePreset::Pcm16,
                dither: DitherSetting::NoiseShaped,
                filename_pattern: None,
                preserve_structure: false,
            }))
            .map_err(io::Error::other)?;
        let FileReply::ConverterPreview { ticket, outputs } = preview else {
            panic!("expected typed preview");
        };
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].bits, Some(16));
        assert_eq!(outputs[0].rate_hz, 8_000);
        assert_eq!(outputs[0].frames, 8);
        assert_eq!(outputs[0].dither, DitherSetting::Off); // No real narrowing.
        assert_eq!(fs::read_dir(&output)?.count(), 0);
        let done = files
            .execute(FileRequest::ConverterRun {
                ticket,
                cancel: Arc::new(AtomicBool::new(false)),
            })
            .map_err(io::Error::other)?;
        let FileReply::ConverterDone {
            written,
            failures,
            cancelled,
            ..
        } = done
        else {
            panic!("expected typed completion");
        };
        assert_eq!(written, [output.join("source.wav")]);
        assert!(failures.is_empty() && !cancelled);
        assert_eq!(fs::read(&written[0])?, wave());
        Ok(())
    }
}
