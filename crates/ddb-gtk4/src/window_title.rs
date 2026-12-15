//! Bounded Title Formatting for the main window's two transport contexts.
use crate::files::{ask, FileControl, FileReply, FileRequest};
use ddb_core::{
    tf::{Context, ContextInput, Diagnostic, Program},
    PlaybackStatus, Snapshot,
};
use gtk::{glib, prelude::*};
use std::{cell::RefCell, rc::Rc, sync::Arc};

pub const MAX_EXPRESSION_BYTES: usize = 1024;
const MAX_RENDER_CHARS: usize = 256;
pub(crate) const DEFAULT: &str = "DeaDBeeF";

/// An empty expression uses the application name for that context.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TitleFormats {
    pub playing: String,
    pub stopped: String,
}

#[derive(Clone, Copy)]
enum Mode {
    Playing,
    Stopped,
}

impl TitleFormats {
    /// Reject syntax and definite unsupported context inputs before changing prefs.
    pub fn validate(&self) -> Result<(), String> {
        compile(&self.playing, Mode::Playing)?;
        compile(&self.stopped, Mode::Stopped)?;
        Ok(())
    }
}

fn compile(text: &str, mode: Mode) -> Result<Option<Program>, String> {
    let label = match mode {
        Mode::Playing => "Playing window title",
        Mode::Stopped => "Stopped window title",
    };
    if text.len() > MAX_EXPRESSION_BYTES || text.chars().any(char::is_control) {
        return Err(format!(
            "{label}: use at most {MAX_EXPRESSION_BYTES} UTF-8 bytes without control characters."
        ));
    }
    if text.trim().is_empty() {
        return Ok(None);
    }
    let program =
        Program::compile(text).map_err(|error| format!("{label}: invalid expression: {error}"))?;
    let mut unavailable = vec![
        ContextInput::RowIndex,
        ContextInput::Queue,
        ContextInput::PlaybackBitrate,
        ContextInput::SelectionDuration,
    ];
    if matches!(mode, Mode::Stopped) {
        unavailable.extend([ContextInput::Track, ContextInput::PlaybackClock]);
    }
    let report = program.diagnostics(&unavailable);
    if let Some(finding) = report.findings.first() {
        let reason = match finding {
            Diagnostic::UnsupportedFunction { name } => format!("unsupported function ${name}()"),
            Diagnostic::UnsupportedArgumentCount { name, provided } => {
                format!("unsupported argument count ({provided}) for ${name}()")
            }
            Diagnostic::UnavailableField { name, .. } => {
                format!("field %{name}% is unavailable here")
            }
        };
        return Err(format!("{label}: {reason}."));
    }
    Ok(Some(program))
}

#[derive(Default)]
struct Titles {
    generation: u64,
    painted: Option<(u64, u64)>,
    playing: Option<Program>,
    stopped: Option<Program>,
}

impl Titles {
    fn replace(&mut self, settings: &TitleFormats) {
        self.generation = self.generation.wrapping_add(1);
        self.painted = None;
        // Invalid values edited outside Preferences fall back independently.
        self.playing = compile(&settings.playing, Mode::Playing).ok().flatten();
        self.stopped = compile(&settings.stopped, Mode::Stopped).ok().flatten();
    }

    fn render(&self, snapshot: &Snapshot) -> String {
        let head = snapshot.playhead;
        let track = snapshot
            .playing
            .as_deref()
            .filter(|_| head.status != PlaybackStatus::Stopped);
        let active = track.is_some();
        let program = if active { &self.playing } else { &self.stopped };
        let Some(program) = program else {
            return DEFAULT.to_owned();
        };
        let tab = snapshot
            .tabs
            .iter()
            .find(|tab| Some(tab.id) == snapshot.active);
        let running = active && head.status == PlaybackStatus::Playing;
        let paused = active && head.status == PlaybackStatus::Paused;
        let context = Context {
            track,
            playlist: tab.map(|tab| tab.title.as_str()),
            list_total: tab.map(|tab| tab.entries.len()),
            playing: running,
            paused,
            position_frames: ((running || paused) && head.rate_hz != 0)
                .then_some(head.position_frames),
            rate: if active { head.rate_hz } else { 0 },
            channels: active
                .then_some(head.source_format)
                .flatten()
                .map(|format| format.channels),
            random_seed: if active { head.epoch } else { 0 },
            ..Context::default()
        };
        let rendered = program.render(&context).ok().map(|result| {
            result
                .text
                .chars()
                .filter(|ch| !ch.is_control())
                .take(MAX_RENDER_CHARS)
                .collect::<String>()
        });
        rendered
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .unwrap_or(DEFAULT)
            .to_owned()
    }
}

#[derive(Clone, Default)]
pub(crate) struct Runtime(Rc<RefCell<Titles>>);

impl Runtime {
    pub(crate) fn load(&self, files: Arc<dyn FileControl>) {
        let generation = self.0.borrow().generation;
        let weak = Rc::downgrade(&self.0);
        glib::MainContext::default().spawn_local(async move {
            if let Ok(FileReply::WindowTitles(settings)) =
                ask(files, FileRequest::WindowTitlesLoad).await
            {
                if let Some(titles) = weak.upgrade() {
                    let mut titles = titles.borrow_mut();
                    if titles.generation == generation {
                        titles.replace(&settings);
                    }
                }
            }
        });
    }

    pub(crate) fn saved(&self, settings: &TitleFormats) {
        self.0.borrow_mut().replace(settings);
    }

    pub(crate) fn refresh(&self, window: &gtk::ApplicationWindow, snapshot: &Snapshot) {
        let mut titles = self.0.borrow_mut();
        let revision = (titles.generation, snapshot.version);
        if titles.painted == Some(revision) {
            return;
        }
        titles.painted = Some(revision);
        // Do not spend render work or touch WM properties with default titles.
        let title = titles.render(snapshot);
        if window.title().as_deref() != Some(title.as_str()) {
            window.set_title(Some(&title));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_core::{Playhead, TabSnapshot};
    use ddb_plugin_api::{Entry, EntryId, PlaylistId, Track, TrackKey, TrackRange};

    #[test]
    fn window_title_validates_destination_without_rejecting_actual_running_inputs() {
        let mut titles = TitleFormats {
            playing: "%artist% - %title% - %playback_time%".into(),
            stopped: "%_playlist_name% - %list_total%".into(),
        };
        assert_eq!(titles.validate(), Ok(()));
        titles.stopped = "%title%".into();
        assert!(titles
            .validate()
            .unwrap_err()
            .contains("Stopped window title: field %title%"));
        titles.stopped = "%playback_time%".into();
        assert!(titles
            .validate()
            .unwrap_err()
            .contains("field %playback_time%"));
        titles.stopped.clear();
        titles.playing = "$unsupported(%title%)".into();
        assert!(titles
            .validate()
            .unwrap_err()
            .contains("unsupported function"));
        titles.playing = "$if(%title%)".into();
        assert!(titles.validate().unwrap_err().contains("argument count"));
        titles.playing = "$if(%title%,".into();
        assert!(titles
            .validate()
            .unwrap_err()
            .contains("invalid expression"));
        titles.playing = "%playback_bitrate%".into();
        assert!(titles.validate().unwrap_err().contains("bitrate"));
        titles.playing = "é".repeat(MAX_EXPRESSION_BYTES);
        assert!(titles.validate().unwrap_err().contains("UTF-8 bytes"));
    }

    #[test]
    fn titles_use_real_playhead_and_keep_the_other_valid_format_on_startup() {
        let track = Arc::new(Track {
            key: TrackKey {
                uri: "/synthetic/nothing.wav".into(),
                stream: None,
                range: TrackRange::default(),
            },
            sample_rate: Some(48_000),
            tags: [
                ("artist".into(), vec!["Aster".into()]),
                ("title".into(), vec!["Aurora".into()]),
            ]
            .into_iter()
            .collect(),
            cue: None,
        });
        let id = PlaylistId(41);
        let mut snapshot = Snapshot {
            tabs: vec![TabSnapshot {
                id,
                revision: 1,
                title: "North Skies".into(),
                entries: vec![Entry {
                    id: EntryId(42),
                    track: track.clone(),
                }]
                .into(),
                selected: Arc::from([]),
            }]
            .into(),
            active: Some(id),
            ..Snapshot::default()
        };
        let mut state = Titles::default();
        state.replace(&TitleFormats {
            playing: "$if(%ispaused%,PAUSED,PLAY) | %artist% | %title% | %playback_time%".into(),
            stopped: "Idle | %_playlist_name% | %list_total%".into(),
        });
        assert_eq!(state.render(&snapshot), "Idle | North Skies | 1");
        snapshot.playing = Some(track);
        snapshot.playhead = Playhead {
            entry: Some(EntryId(42)),
            status: PlaybackStatus::Playing,
            position_frames: 96_000,
            rate_hz: 48_000,
            ..Default::default()
        };
        assert_eq!(state.render(&snapshot), "PLAY | Aster | Aurora | 0:02");
        snapshot.playhead.status = PlaybackStatus::Paused;
        assert_eq!(state.render(&snapshot), "PAUSED | Aster | Aurora | 0:02");
        snapshot.playhead.status = PlaybackStatus::Stopped;
        assert_eq!(state.render(&snapshot), "Idle | North Skies | 1");
        state.replace(&TitleFormats {
            playing: "   [%missing%]   ".into(),
            stopped: "Saved stopped".into(),
        });
        snapshot.playhead.status = PlaybackStatus::Playing;
        assert_eq!(state.render(&snapshot), DEFAULT);
        state.replace(&TitleFormats {
            playing: "$unsupported()".into(),
            stopped: "Still valid".into(),
        });
        assert_eq!(state.render(&snapshot), DEFAULT);
        snapshot.playhead.status = PlaybackStatus::Stopped;
        assert_eq!(state.render(&snapshot), "Still valid");
    }
}
