//! Authorized, no-overwrite WAVE export. A one-use preview binds exact playlist
//! entries, immutable source signatures, and the actual destination directory.
use ddb_converter::{Existing, Outcome, WavJob, WavOutputPlan, WavPreset};
use ddb_core::{
    tf::{Context, Program},
    Control, Player,
};
use ddb_gtk4::files::CONVERSION_FILENAME_PATTERN_MAX_BYTES;
use ddb_plugin_api::{Decoder, EntryId, Track, TrackKey};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, Metadata},
    io,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, Arc, Mutex},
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
}

#[derive(Default)]
struct State {
    ticket: u64,
    latest: Option<Prepared>,
}

struct Input {
    track: Arc<Track>,
    stamp: Stamp,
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
    names: Vec<String>,
    preset: WavPreset,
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
}

impl Converter {
    pub fn preview(
        &self,
        player: &Player,
        rows: Vec<(EntryId, TrackKey)>,
        folder: &Path,
        preset: WavPreset,
        filename_pattern: Option<&str>,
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
        let mut inputs = HashMap::with_capacity(rows.len());
        let mut used_names = HashSet::new();
        let mut names = Vec::with_capacity(rows.len());
        for row in tracks {
            let path = ddb_vfs::local_path(&row.track.key.uri)?;
            if !path.is_absolute() {
                return Err(io::Error::other(
                    "Only finite local PCM tracks can be exported",
                ));
            }
            let metadata = fs::metadata(&path)?;
            if !metadata.is_file() {
                return Err(io::Error::other(
                    "The converter requires a regular local media file",
                ));
            }
            let stem = filename_stem(filename.as_ref(), &row, &path)?;
            let track = row.track;
            let mut name = format!("{stem}.wav");
            let mut n = 2;
            while !used_names.insert(name.to_lowercase()) {
                name = format!("{stem} ({n}).wav");
                n += 1;
            }
            names.push(name);
            inputs.insert(
                track.key.clone(),
                Input {
                    track,
                    stamp: Stamp::from(&metadata),
                },
            );
        }
        let prepared = Prepared {
            rows,
            inputs,
            folder,
            names,
            preset,
        };
        let mut preview = prepared.preview()?;
        for (row, name) in preview.iter_mut().zip(&prepared.names) {
            match row {
                WavOutputPlan::Ready { destination, .. }
                | WavOutputPlan::Skipped { destination } => {
                    *destination = prepared.folder.display.join(name);
                }
            }
        }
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
        let jobs = prepared.jobs()?;
        if cancel.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(Summary {
                written: Vec::new(),
                failures: Vec::new(),
                cancelled: true,
            });
        }
        // Recheck *all* inputs/destinations and the source signatures before
        // workers write anything; each actual open still checks its same FD.
        let _ = ddb_converter::preflight_wav(&jobs, prepared.preset, &|key| prepared.open(key))
            .map_err(|error| prepared.folder.explain(error))?;
        let results = ddb_converter::batch_wav_with_preset_and_metadata(
            &jobs,
            prepared.preset,
            Some(2),
            |key| prepared.open(key),
            cancel,
            |_, _| {},     // Batch status is indeterminate; no fabricated percentage.
            |_, _| Ok(()), // This UI scope exports audio, not tags or artwork.
        )
        .map_err(|error| prepared.folder.explain(error))?;
        let mut result = Summary {
            written: Vec::new(),
            failures: Vec::new(),
            cancelled: false,
        };
        for (outcome, name) in results.into_iter().zip(prepared.names) {
            match outcome {
                Ok(Outcome::Written { .. }) => {
                    result.written.push(prepared.folder.display.join(&name))
                }
                Ok(Outcome::Skipped) => result.failures.push(format!("{name}: output skipped")),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => result.cancelled = true,
                Err(err) => result
                    .failures
                    .push(format!("{name}: {}", prepared.folder.explain(err))),
            }
        }
        Ok(result)
    }
}

impl Prepared {
    fn open(&self, key: &TrackKey) -> io::Result<Box<dyn Decoder>> {
        let input = self
            .inputs
            .get(key)
            .ok_or_else(|| io::Error::other("The source was not previewed"))?;
        let loaded = crate::playback::open_bookmark_source(&input.track)?;
        if Stamp::from(&loaded.metadata) != input.stamp {
            return Err(io::Error::other(
                "An input changed after preview; preview again",
            ));
        }
        Ok(loaded.decoder)
    }

    fn jobs(&self) -> io::Result<Vec<WavJob>> {
        let dir = self.folder.anchor()?;
        self.rows
            .iter()
            .zip(&self.names)
            .map(|((_, key), name)| {
                Ok(WavJob {
                    sources: vec![key.clone()],
                    source_paths: vec![ddb_vfs::local_path(&key.uri)?],
                    destination: dir.join(name),
                    existing: Existing::Error,
                })
            })
            .collect()
    }

    fn preview(&self) -> io::Result<Vec<WavOutputPlan>> {
        ddb_converter::preflight_wav(&self.jobs()?, self.preset, &|key| self.open(key))
            .map_err(|error| self.folder.explain(error))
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
        let (ticket, preview) =
            converter.preview(&player, rows.clone(), &output, WavPreset::Preserve, None)?;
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
            .preview(&player, rows, &output, WavPreset::Preserve, None)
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
        )?;
        let cancelled = converter.run(&player, ticket, &AtomicBool::new(true))?;
        assert!(
            cancelled.cancelled && cancelled.written.is_empty() && cancelled.failures.is_empty()
        );
        assert_eq!(fs::read_dir(&output)?.count(), 0);

        let (ticket, _) =
            converter.preview(&player, selected, &output, WavPreset::Preserve, None)?;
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
