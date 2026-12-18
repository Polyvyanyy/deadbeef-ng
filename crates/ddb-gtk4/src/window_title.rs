//! Bounded Title Formatting for the main window's two transport contexts.
use crate::{
    files::{ask, FileControl, FileReply, FileRequest},
    DISPLAY_NAME,
};
use ddb_core::{
    tf::{Context, ContextInput, Diagnostic, Program},
    PlaybackStatus, Snapshot,
};
use ddb_plugin_api::{Track, TrackKey, TrackRange};
use gtk::{glib, prelude::*};
use std::{cell::RefCell, rc::Rc, sync::Arc};

pub const MAX_EXPRESSION_BYTES: usize = 1024;
const MAX_RENDER_CHARS: usize = 256;

/// An empty expression uses the application name for that context.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TitleFormats {
    pub playing: String,
    pub stopped: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowTitleMode {
    Playing,
    Stopped,
}

impl WindowTitleMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Playing => "Playing / paused window title",
            Self::Stopped => "Stopped window title",
        }
    }

    /// Validate a single migration input and show its actual formatter output on
    /// fixed sample data. Blank legacy expressions are not reset instructions.
    pub fn migration_example(self, text: &str) -> Result<String, String> {
        let program = compile(text, self)?
            .ok_or_else(|| "Blank expression; the current title is kept.".to_owned())?;
        let track = Track {
            key: TrackKey {
                uri: "/example/Sample Track.wav".into(),
                stream: None,
                range: TrackRange::default(),
            },
            tags: [
                ("artist".into(), vec!["Sample Artist".into()]),
                ("album".into(), vec!["Sample Album".into()]),
                ("title".into(), vec!["Sample Track".into()]),
                ("track".into(), vec!["3".into()]),
            ]
            .into_iter()
            .collect(),
            sample_rate: Some(48_000),
            cue: None,
        };
        let active = self == Self::Playing;
        let context = Context {
            track: active.then_some(&track),
            playlist: Some("Example Playlist"),
            list_total: Some(5),
            playing: active,
            position_frames: active.then_some(576_000),
            rate: if active { 48_000 } else { 0 },
            channels: active.then_some(2),
            playback_bitrate: active.then_some(986),
            ..Context::default()
        };
        let result = render(&program, &context)
            .map_err(|error| format!("Cannot render the example: {error}"))?;
        if active {
            let paused = render(
                &program,
                &Context {
                    playing: false,
                    paused: true,
                    ..context
                },
            )
            .map_err(|error| format!("Cannot render the paused example: {error}"))?;
            if paused != result {
                return Ok(format!("Playing: {result} · Paused: {paused}"));
            }
        }
        Ok(result)
    }
}

impl TitleFormats {
    /// Reject syntax and definite unsupported context inputs before changing prefs.
    pub fn validate(&self) -> Result<(), String> {
        compile(&self.playing, WindowTitleMode::Playing)?;
        compile(&self.stopped, WindowTitleMode::Stopped)?;
        Ok(())
    }
}

fn compile(text: &str, mode: WindowTitleMode) -> Result<Option<Program>, String> {
    let label = match mode {
        WindowTitleMode::Playing => "Playing window title",
        WindowTitleMode::Stopped => "Stopped window title",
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
        ContextInput::SelectionDuration,
    ];
    if matches!(mode, WindowTitleMode::Stopped) {
        unavailable.extend([
            ContextInput::Track,
            ContextInput::PlaybackClock,
            ContextInput::PlaybackBitrate,
        ]);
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
        self.replace_selected(
            settings,
            &[WindowTitleMode::Playing, WindowTitleMode::Stopped],
        );
    }

    fn replace_selected(&mut self, settings: &TitleFormats, modes: &[WindowTitleMode]) {
        if modes.is_empty() {
            return;
        }
        let initial = self.generation == 0;
        self.generation = self.generation.wrapping_add(1);
        self.painted = None;
        // Invalid values edited outside Preferences fall back independently.
        if initial || modes.contains(&WindowTitleMode::Playing) {
            self.playing = compile(&settings.playing, WindowTitleMode::Playing)
                .ok()
                .flatten();
        }
        if initial || modes.contains(&WindowTitleMode::Stopped) {
            self.stopped = compile(&settings.stopped, WindowTitleMode::Stopped)
                .ok()
                .flatten();
        }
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
            return DISPLAY_NAME.to_owned();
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
            playback_bitrate: active.then_some(head.source_file_kbps).flatten(),
            ..Context::default()
        };
        render(program, &context).unwrap_or_else(|_| DISPLAY_NAME.to_owned())
    }
}

fn render(program: &Program, context: &Context<'_>) -> std::io::Result<String> {
    let text: String = program
        .render(context)?
        .text
        .chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_RENDER_CHARS)
        .collect();
    let text = text.trim();
    Ok(if text.is_empty() { DISPLAY_NAME } else { text }.to_owned())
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

    pub(crate) fn migrated(&self, settings: &TitleFormats, changed: &[WindowTitleMode]) {
        // If startup is still loading, the durable result supplies both fields;
        // otherwise recompile only the modes explicitly imported by the user.
        self.0.borrow_mut().replace_selected(settings, changed);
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
        assert!(titles.validate().is_ok());
        titles.stopped = "%playback_bitrate%".into();
        assert!(titles.validate().unwrap_err().contains("bitrate"));
        titles.stopped.clear();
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
        assert_eq!(state.render(&snapshot), "DeaDBeeF-ng");
        state.replace(&TitleFormats {
            playing: "$unsupported()".into(),
            stopped: "Still valid".into(),
        });
        assert_eq!(state.render(&snapshot), "DeaDBeeF-ng");
        snapshot.playhead.status = PlaybackStatus::Stopped;
        assert_eq!(state.render(&snapshot), "Still valid");
        state.replace_selected(
            &TitleFormats {
                playing: "Imported".into(),
                stopped: "Unselected external edit".into(),
            },
            &[WindowTitleMode::Playing],
        );
        assert_eq!(state.render(&snapshot), "Still valid");
        snapshot.playhead.status = PlaybackStatus::Playing;
        assert_eq!(state.render(&snapshot), "Imported");

        let legacy = TitleFormats {
            playing: "DeaDBeeF".into(),
            stopped: "DeaDBeeF".into(),
        };
        for status in [
            PlaybackStatus::Stopped,
            PlaybackStatus::Playing,
            PlaybackStatus::Paused,
        ] {
            snapshot.playhead.status = status;
            state.replace(&TitleFormats::default());
            assert_eq!(state.render(&snapshot), "DeaDBeeF-ng");
            state.replace(&legacy);
            assert_eq!(state.render(&snapshot), "DeaDBeeF");
        }
        for mode in [WindowTitleMode::Playing, WindowTitleMode::Stopped] {
            assert_eq!(mode.migration_example("DeaDBeeF"), Ok("DeaDBeeF".into()));
        }
    }
}
