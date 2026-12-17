//! GTK bridge for desktop settings and explicit user actions.
use ddb_core::{config::Preferences, Control, Player};
use ddb_desktop::{lyrics::Lyrics, services::Settings, shell};
use ddb_gtk4::files::{
    DesktopPreferences, FileJob, FileProgress, LyricLine, ScrobbleStatus, ShellAction,
    ShellSelectionMode, TrackActionTarget,
};
use ddb_plugin_api::{ScrobbleProvider, Track, TrackRange};
use std::{
    collections::{HashMap, HashSet},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc},
};

pub(crate) fn load(
    prefs: &Preferences,
    state: &Path,
    portable_root: Option<PathBuf>,
) -> io::Result<DesktopPreferences> {
    let settings = Settings::load(prefs)?;
    let status = |provider| {
        #[cfg(feature = "scrobbling")]
        {
            let status = ddb_desktop::scrobble::status(state, provider);
            ScrobbleStatus {
                enabled: settings.enabled(provider),
                has_credential: status.has_credential,
                pending: status.pending,
                issue: status.issue,
            }
        }
        #[cfg(not(feature = "scrobbling"))]
        {
            let _ = (state, provider);
            ScrobbleStatus {
                issue: Some("This build does not include scrobbling".into()),
                ..Default::default()
            }
        }
    };
    let last_fm = status(ScrobbleProvider::LastFm);
    let listen_brainz = status(ScrobbleProvider::ListenBrainz);
    Ok(DesktopPreferences {
        shell_actions: settings
            .shell_actions
            .into_iter()
            .map(|action| ShellAction {
                id: action.id,
                label: action.label,
                executable: action.executable,
                argument_templates: action.arguments,
                selection: match action.selection {
                    shell::Selection::PerFile => ShellSelectionMode::PerFile,
                    shell::Selection::List => ShellSelectionMode::SingleArgumentList,
                },
                reload_metadata: action.reload_metadata,
            })
            .collect(),
        last_fm,
        listen_brainz,
        close_to_tray: settings.close_to_tray,
        tray_scroll: settings.tray_scroll,
        pause_on_lock: settings.pause_on_lock,
        resume_on_unlock: settings.resume_on_unlock,
        cover_priority: settings.cover_priority,
        portable_root,
    })
}

pub(crate) fn save(prefs: &mut Preferences, model: DesktopPreferences) -> io::Result<()> {
    #[cfg(not(feature = "scrobbling"))]
    if model.last_fm.enabled || model.listen_brainz.enabled {
        return Err(io::Error::other("This build does not include scrobbling"));
    }
    Settings {
        shell_actions: model
            .shell_actions
            .into_iter()
            .map(|action| shell::ShellAction {
                id: action.id,
                label: action.label,
                executable: action.executable,
                arguments: action.argument_templates,
                selection: match action.selection {
                    ShellSelectionMode::PerFile => shell::Selection::PerFile,
                    ShellSelectionMode::SingleArgumentList => shell::Selection::List,
                },
                reload_metadata: action.reload_metadata,
            })
            .collect(),
        last_fm: model.last_fm.enabled,
        listen_brainz: model.listen_brainz.enabled,
        close_to_tray: model.close_to_tray,
        tray_scroll: model.tray_scroll,
        pause_on_lock: model.pause_on_lock,
        resume_on_unlock: model.resume_on_unlock,
        cover_priority: model.cover_priority,
    }
    .save(prefs)
}

fn changed() -> io::Error {
    io::Error::other("The selected track or file changed. Select it again.")
}

fn local(track: &Track) -> io::Result<PathBuf> {
    let path = ddb_vfs::local_path(&track.key.uri)?;
    if !path.is_absolute() || !path.is_file() {
        return Err(io::Error::other("Choose an existing local audio file"));
    }
    Ok(path)
}

fn open_media(path: &Path) -> io::Result<std::fs::File> {
    use ddb_vfs::GuardedLocalDirectory;
    let folder = GuardedLocalDirectory::open_absolute(path.parent().ok_or_else(changed)?)?;
    folder.open_regular(path.file_name().ok_or_else(changed)?)
}

pub(crate) fn run_shell(
    player: &Player,
    prefs: &Preferences,
    id: &str,
    targets: Vec<TrackActionTarget>,
    job: &FileJob,
) -> io::Result<()> {
    let settings = Settings::load(prefs)?;
    let action = settings
        .shell_actions
        .iter()
        .find(|action| action.id == id)
        .ok_or_else(|| io::Error::other("This shell action is no longer configured"))?;
    if targets.is_empty() || targets.len() > 256 {
        return Err(io::Error::other("Select 1–256 local tracks"));
    }
    let snapshot = player.snapshot();
    let tab = snapshot
        .tabs
        .iter()
        .find(|tab| Some(tab.id) == snapshot.active)
        .ok_or_else(changed)?;
    let mut unique = HashSet::new();
    let mut paths = Vec::new();
    let mut captured = Vec::new();
    for target in targets {
        if !unique.insert(target.entry) {
            return Err(changed());
        }
        let row = tab
            .entries
            .iter()
            .find(|row| row.id == target.entry && row.track.key == target.key)
            .ok_or_else(changed)?;
        // ShellExec works on a physical audio file (possibly referenced by
        // a CUE/subtrack); only whole standalone rows can reload disk tags.
        let path = local(&row.track)?;
        if action.reload_metadata
            && (row.track.cue.is_some()
                || row.track.key.stream.is_some()
                || row.track.key.range != TrackRange::default())
        {
            return Err(io::Error::other(
                "Reload Metadata requires whole standalone audio files",
            ));
        }
        paths.push(path);
        captured.push((row.id, row.track.clone()));
    }
    if action.reload_metadata {
        player.confirm_tag_review(tab.id, tab.revision, &captured)?;
    }
    let selection = captured
        .iter()
        .zip(&paths)
        .map(|((_, track), path)| (track.as_ref(), path.as_path()))
        .collect::<Vec<_>>();
    action.run(&selection, &job.cancel, |completed, total| {
        job.publish(FileProgress {
            completed,
            total,
            current: Some(action.label.clone()),
            item_permille: None,
        });
    })?;
    if action.reload_metadata {
        const MAX_TAG_READ: usize = 16 * 1024 * 1024;
        let options = crate::track_properties::configured_tag_options(prefs)?;
        let mut files = HashMap::new();
        let mut changes = Vec::new();
        let mut budget = MAX_TAG_READ;
        for ((entry, track), path) in captured.iter().zip(&paths) {
            if job.cancel.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Reload Metadata cancelled",
                ));
            }
            let tags = if let Some(cached) = files.get(path) {
                Arc::clone(cached)
            } else {
                let mut open = read_budget(path, &mut budget)?;
                let stamp = ddb_core::CueSourceStamp::from_open_metadata(&open.file.metadata()?)?;
                let meta = ddb_tags::read(&mut open, &options)?;
                if ddb_core::CueSourceStamp::from_open_metadata(&open.file.metadata()?)? != stamp
                    || ddb_core::CueSourceStamp::from_open_metadata(&open_media(path)?.metadata()?)?
                        != stamp
                {
                    return Err(changed());
                }
                let tags = Arc::new(meta.tags);
                files.insert(path.clone(), tags.clone());
                tags
            };
            let mut tags = (*tags).clone();
            for field in ["duration", "duration_ms"] {
                if let Some(value) = track.tags.get(field) {
                    tags.insert(field.into(), value.clone());
                }
            }
            changes.push((*entry, track.clone(), tags));
        }
        player.refresh_tags_for_entries_checked(tab.id, tab.revision, &changes)?;
    }
    Ok(())
}

struct Budget<'a> {
    file: std::fs::File,
    remaining: &'a mut usize,
}

fn read_budget<'a>(path: &Path, remaining: &'a mut usize) -> io::Result<Budget<'a>> {
    Ok(Budget {
        file: open_media(path)?,
        remaining,
    })
}
impl Read for Budget<'_> {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        if into.is_empty() {
            return Ok(0);
        }
        let available = into.len().min(*self.remaining);
        if available == 0 {
            return Err(io::Error::other("Tag reading exceeded its size limit"));
        }
        let bytes = self.file.read(&mut into[..available])?;
        *self.remaining -= bytes;
        Ok(bytes)
    }
}
impl Seek for Budget<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

fn parse_lyric_bytes(bytes: &[u8]) -> io::Result<String> {
    if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
        let little = bytes[0] == 0xff;
        let bytes = &bytes[2..];
        if bytes.len() % 2 != 0 {
            return Err(io::Error::other("Invalid UTF-16 lyrics"));
        }
        let units = bytes
            .chunks_exact(2)
            .map(|pair| {
                if little {
                    u16::from_le_bytes([pair[0], pair[1]])
                } else {
                    u16::from_be_bytes([pair[0], pair[1]])
                }
            })
            .collect::<Vec<_>>();
        return String::from_utf16(&units).map_err(|_| io::Error::other("Invalid UTF-16 lyrics"));
    }
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|_| io::Error::other("Lyrics must be UTF-8 or UTF-16 with a BOM"))
}

pub(crate) fn lyrics(player: &Player, target: TrackActionTarget) -> io::Result<Vec<LyricLine>> {
    let snapshot = player.snapshot();
    let current = snapshot
        .tabs
        .iter()
        .flat_map(|tab| tab.entries.iter())
        .find(|row| row.id == target.entry && row.track.key == target.key)
        .ok_or_else(changed)?;
    let select = |tags: &ddb_plugin_api::TagMap| {
        for key in ["synchronized lyrics", "lyrics", "unsyncedlyrics", "uslt"] {
            if let Some(text) = tags
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(key))
                .and_then(|(_, list)| list.iter().find(|text| !text.trim().is_empty()))
            {
                return Some(text.clone());
            }
        }
        None
    };
    let mut text = select(&current.track.tags);
    if let Ok(path) = local(&current.track) {
        let sidecar = path.with_extension("lrc");
        match ddb_vfs::GuardedLocalFile::read(&sidecar, 1024 * 1024) {
            Ok(file) => text = Some(parse_lyric_bytes(file.bytes())?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut budget = 4 * 1024 * 1024;
                if let Ok(source) = read_budget(&path, &mut budget) {
                    if let Ok(metadata) = ddb_tags::read(source, &Default::default()) {
                        text = select(&metadata.tags).or(text);
                    }
                }
            }
            Err(error) => return Err(error),
        }
    }
    let Some(text) = text else {
        return Ok(vec![]);
    };
    if text.len() > 1024 * 1024 {
        return Err(io::Error::other("Lyrics exceed the size limit"));
    }
    let result = match Lyrics::parse(&text) {
        Lyrics::Timed(lines) => lines
            .into_iter()
            .take(8192)
            .map(|line| LyricLine {
                start_ms: Some(line.time_ms),
                text: line.text,
            })
            .collect(),
        Lyrics::Plain(text) => text
            .lines()
            .take(8192)
            .map(|line| LyricLine {
                start_ms: None,
                text: line.to_owned(),
            })
            .collect(),
    };
    Ok(result)
}
