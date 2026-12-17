//! Plain text for a track-start notification. No bus or media access is needed
//! to check the draft or render the Preferences example.
use ddb_core::{
    config::Preferences,
    tf::{Context, ContextInput, Diagnostic, Program},
    Playhead,
};
use ddb_plugin_api::{Encoding, Format, Track, TrackKey};

const TITLE: &str = "notification_title";
const BODY: &str = "notification_body";
const MAX_BYTES: usize = 1024;
pub(crate) const TITLE_CHARS: usize = 160;
pub(crate) const BODY_CHARS: usize = 512;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Templates {
    pub title: String,
    pub body: String,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Text {
    pub title: String,
    pub body: String,
}

pub struct Formatter {
    title: Option<Program>,
    body: Option<Program>,
}

fn compile(label: &str, expression: &str) -> Result<Option<Program>, String> {
    if expression.len() > MAX_BYTES || expression.chars().any(char::is_control) {
        return Err(format!(
            "{label}: use at most {MAX_BYTES} UTF-8 bytes without control characters."
        ));
    }
    if expression.trim().is_empty() {
        return Ok(None);
    }
    let program = Program::compile(expression)
        .map_err(|err| format!("{label}: invalid expression: {err}"))?;
    let report = program.diagnostics(&[
        ContextInput::PlaylistName,
        ContextInput::RowIndex,
        ContextInput::ListTotal,
        ContextInput::Queue,
        ContextInput::SelectionDuration,
        ContextInput::PlaybackClock,
        ContextInput::PlaybackBitrate,
    ]);
    if let Some(finding) = report.findings.first() {
        let reason = match finding {
            Diagnostic::UnsupportedFunction { name } => format!("unsupported function ${name}()"),
            Diagnostic::UnsupportedArgumentCount { name, provided } => {
                format!("unsupported argument count ({provided}) for ${name}()")
            }
            Diagnostic::UnavailableField { name, .. } => {
                format!("field %{name}% is unavailable at track start")
            }
        };
        return Err(format!("{label}: {reason}."));
    }
    Ok(Some(program))
}

impl Templates {
    pub fn load(prefs: &Preferences) -> Self {
        let read = |key| {
            prefs
                .components
                .get("desktop")
                .and_then(|values| values.get(key))
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_owned()
        };
        Self {
            title: read(TITLE),
            body: read(BODY),
        }
    }

    /// Never infer permission to send notifications from a format change.
    pub fn save(&self, prefs: &mut Preferences) -> Result<(), String> {
        self.preview()?;
        if self != &Self::load(prefs) {
            prefs.set(Some("desktop"), TITLE, self.title.clone().into());
            prefs.set(Some("desktop"), BODY, self.body.clone().into());
        }
        Ok(())
    }

    /// Bad values edited outside the application don't disable the other field.
    pub fn formatter(&self) -> Formatter {
        Formatter {
            title: compile("Notification title", &self.title).ok().flatten(),
            body: compile("Notification body", &self.body).ok().flatten(),
        }
    }

    pub fn preview(&self) -> Result<Text, String> {
        let formatter = Formatter {
            title: compile("Notification title", &self.title)?,
            body: compile("Notification body", &self.body)?,
        };
        let sample = Track {
            key: TrackKey {
                uri: "Sample Track.flac".into(),
                range: Default::default(),
                stream: None,
            },
            tags: [
                ("artist".to_owned(), vec!["Sample Artist".into()]),
                ("album".to_owned(), vec!["Sample Album".into()]),
                ("title".to_owned(), vec!["Sample Track".into()]),
            ]
            .into_iter()
            .collect(),
            sample_rate: Some(48_000),
            cue: None,
        };
        let head = Playhead {
            source_format: Some(Format {
                rate: 48_000,
                channels: 2,
                channel_mask: 0,
                encoding: Encoding::F32,
            }),
            ..Default::default()
        };
        formatter.render_checked(&sample, head, true)
    }
}

// Never send a source directory, remote address or URI credentials through
// a path-derived field, including the implicit title fallback.
fn display_name(uri: &str) -> &str {
    if uri.contains("://") && !uri.starts_with("file://") {
        return "Stream";
    }
    uri.split(['?', '#'])
        .next()
        .unwrap_or_default()
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(crate::DISPLAY_NAME)
}

fn clean(value: &str, limit: usize, multiline: bool) -> String {
    value
        .trim()
        .chars()
        .filter(|ch| !ch.is_control() || (multiline && *ch == '\n'))
        .take(limit)
        .collect()
}

impl Formatter {
    pub fn render(&self, track: &Track, head: Playhead) -> Text {
        self.render_checked(track, head, false)
            .expect("playback uses per-field fallbacks")
    }

    fn render_checked(&self, track: &Track, head: Playhead, strict: bool) -> Result<Text, String> {
        let mut safe = track.clone();
        safe.key.uri = display_name(&track.key.uri).into();
        let ctx = Context {
            track: Some(&safe),
            playing: true,
            rate: head.source_format.map_or(0, |format| format.rate),
            channels: head.source_format.map(|format| format.channels),
            suppress_dynamic: true,
            multiline: true,
            ..Context::default()
        };
        let tag = |name| {
            track
                .tags
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .and_then(|(_, values)| values.first())
                .map(String::as_str)
                .filter(|value| !value.trim().is_empty())
        };
        let render = |program: &Option<Program>, label: &str, limit, multiline| match program
            .as_ref()
            .map(|p| p.render_with_observed_channels(&ctx))
            .transpose()
        {
            Ok(value) => Ok(value
                .map(|v| clean(&v.text, limit, multiline))
                .filter(|s| !s.is_empty())),
            Err(e) if strict => Err(format!("{label}: cannot render the sample: {e}")),
            Err(_) => Ok(None),
        };
        let title = render(&self.title, "Notification title", TITLE_CHARS, false)?
            .unwrap_or_else(|| clean(tag("title").unwrap_or(&safe.key.uri), TITLE_CHARS, false));
        let body =
            render(&self.body, "Notification body", BODY_CHARS, true)?.unwrap_or_else(|| {
                clean(
                    &[tag("artist"), tag("album")]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" · "),
                    BODY_CHARS,
                    true,
                )
            });
        Ok(Text { title, body })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_both_slots_before_writing_and_never_enables_notifications() {
        let mut prefs = Preferences::default();
        let mut draft = Templates {
            title: "Playing %title%".into(),
            body: "%artist%$crlf()%album%".into(),
        };
        let text = draft.preview().unwrap();
        assert_eq!(text.title, "Playing Sample Track");
        assert_eq!(text.body, "Sample Artist\nSample Album");
        draft.save(&mut prefs).unwrap();
        assert!(!prefs.components["desktop"].contains_key("notifications"));
        let saved = draft.clone();
        draft.title = "Other".into();
        for bad in [
            "$if(%title%,%album%,%queue_index%)",
            "%list_index%",
            "%playback_time%",
            "%_playlist_name%",
            "%playback_bitrate%",
            "$unknown()",
            "$if(%artist%)",
            "$if(",
            "new\nline",
            &"é".repeat(513),
        ] {
            draft.body = bad.into();
            assert!(draft.save(&mut prefs).is_err(), "{bad}");
            assert_eq!(Templates::load(&prefs), saved);
        }
    }

    #[test]
    fn legacy_content_conditions_and_independent_fallbacks() {
        let mut templates = Templates {
            title: "%title%".into(),
            body: "%artist%$if($and(%artist%,%album%), - ,)%album%".into(),
        };
        assert_eq!(
            templates.preview().unwrap().body,
            "Sample Artist - Sample Album"
        );
        let mut track = Track {
            key: TrackKey {
                uri: "/private/place/clip.wav".into(),
                range: Default::default(),
                stream: None,
            },
            tags: [("ARTIST".into(), vec!["A&B".into()])]
                .into_iter()
                .collect(),
            sample_rate: None,
            cue: None,
        };
        let render = |templates: &Templates, track: &Track| {
            templates.formatter().render(track, Playhead::default())
        };
        assert_eq!(render(&templates, &track).body, "A&B");
        templates.title = "$broken()".into();
        templates.body = "Artist: %artist%".into();
        assert_eq!(
            render(&templates, &track),
            Text {
                title: "clip.wav".into(),
                body: "Artist: A&B".into()
            }
        );
        templates.title = "File: %path%".into();
        templates.body = "  ".into();
        assert_eq!(
            render(&templates, &track),
            Text {
                title: "File: clip.wav".into(),
                body: "A&B".into()
            }
        );
        track.key.uri = "https://user:pass@host.example/secret?token=private".into();
        assert_eq!(render(&templates, &track).title, "File: Stream");
        track.tags.insert("TITLE".into(), vec!["🌠".repeat(300)]);
        templates.title = "%title%".into();
        templates.body = "$repeat(α,900)".into();
        let text = render(&templates, &track);
        assert_eq!(text.title, "🌠".repeat(TITLE_CHARS));
        assert_eq!(text.body, "α".repeat(BODY_CHARS));
    }
}
