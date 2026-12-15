//! Read-only playlist captures for clipboard and export-copy consumers.
use crate::Snapshot;
use ddb_plugin_api::{Entry, EntryId, PlaylistFormat, PlaylistId, TrackRange};
use std::{collections::BTreeSet, fmt, io, path::Path, sync::Arc};

pub use ddb_playlist::Format as ExportFormat;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportScope {
    WholeTab,
    Selected,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportTarget<'a> {
    /// Standalone bytes; keep the stored locations rather than guessing a base.
    Clipboard,
    /// The destination only supplies a base for rewriting relative references.
    /// Encoding does not open or write this path.
    File { path: &'a Path, relative: bool },
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OmissionPolicy {
    #[default]
    Refuse,
    Omit,
}

/// An occurrence that the requested format cannot store as a complete source.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RowLoss {
    pub entry: EntryId,
    pub cue: bool,
    pub stream: bool,
    /// Includes bounded chapters starting at zero, not just nonzero starts.
    pub sample_range: bool,
}

#[derive(Debug)]
pub enum ExportError {
    MissingPlaylist,
    EmptySelection,
    InvalidSelection,
    ImportOnly,
    InvalidDestination,
    Unrepresentable {
        format: ExportFormat,
        rows: Vec<RowLoss>,
        remaining: usize,
    },
    Encode(io::Error),
}

impl fmt::Display for ExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingPlaylist => f.write_str("playlist no longer exists"),
            Self::EmptySelection => f.write_str("select one or more tracks to export"),
            Self::InvalidSelection => f.write_str("playlist selection no longer matches its rows"),
            Self::ImportOnly => f.write_str("DBPL is import only; choose JSON to export"),
            Self::InvalidDestination => f.write_str("choose an absolute UTF-8 destination path"),
            Self::Unrepresentable { format, rows, remaining } => write!(
                f,
                "{format:?} cannot store {} selected source occurrence(s) ({remaining} representable)",
                rows.len()
            ),
            Self::Encode(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ExportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Encode(error) => Some(error),
            _ => None,
        }
    }
}

pub struct ExportedPlaylist {
    pub bytes: Vec<u8>,
    pub omitted: Vec<RowLoss>,
}

/// An immutable capture, in the displayed playlist order, with row identity
/// intact. It never binds a Save As path or edits a live playlist.
#[derive(Clone)]
pub struct PlaylistExport {
    pub tab: PlaylistId,
    pub revision: u64,
    pub title: String,
    entries: Arc<[Entry]>,
}

impl PlaylistExport {
    /// Use the supplied tab, or the active tab from this exact snapshot.
    /// An explicitly empty selection is never treated as an entire-tab export.
    pub fn capture(
        snapshot: &Snapshot,
        tab: Option<PlaylistId>,
        scope: ExportScope,
    ) -> Result<Self, ExportError> {
        let id = tab
            .or(snapshot.active)
            .ok_or(ExportError::MissingPlaylist)?;
        let tab = snapshot
            .tabs
            .iter()
            .find(|row| row.id == id)
            .ok_or(ExportError::MissingPlaylist)?;
        let entries = match scope {
            ExportScope::WholeTab => tab.entries.clone(),
            ExportScope::Selected => {
                if tab.selected.is_empty() {
                    return Err(ExportError::EmptySelection);
                }
                let ids: BTreeSet<_> = tab.selected.iter().copied().collect();
                let entries: Arc<[_]> = tab
                    .entries
                    .iter()
                    .filter(|row| ids.contains(&row.id))
                    .cloned()
                    .collect();
                if entries.len() != ids.len() {
                    return Err(ExportError::InvalidSelection);
                }
                entries
            }
        };
        Ok(Self {
            tab: id,
            revision: tab.revision,
            title: tab.title.clone(),
            entries,
        })
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Describe dropped source occurrences, not the format's text tag limits.
    /// Use native JSON to retain full tags and source identity.
    pub fn losses(&self, format: ExportFormat) -> Result<Vec<RowLoss>, ExportError> {
        if !ExportFormat::WRITABLE.contains(&format) {
            return Err(ExportError::ImportOnly);
        }
        Ok(self
            .entries
            .iter()
            .filter_map(|row| {
                let track = &row.track;
                (!ddb_playlist::can_represent(format, track)).then_some(RowLoss {
                    entry: row.id,
                    cue: track.cue.is_some(),
                    stream: track.key.stream.is_some(),
                    sample_range: track.key.range != TrackRange::default(),
                })
            })
            .collect())
    }

    /// Encode only this capture, without reading or writing files. Refuse
    /// all-unrepresentable results even when omitting some rows is allowed.
    pub fn encode(
        &self,
        format: ExportFormat,
        target: ExportTarget<'_>,
        policy: OmissionPolicy,
    ) -> Result<ExportedPlaylist, ExportError> {
        let omitted = self.losses(format)?;
        let remaining = self.entries.len() - omitted.len();
        if !omitted.is_empty() && (policy == OmissionPolicy::Refuse || remaining == 0) {
            return Err(ExportError::Unrepresentable {
                format,
                rows: omitted,
                remaining,
            });
        }
        let (destination, relative) = match target {
            ExportTarget::Clipboard => ("", false),
            ExportTarget::File { path, relative } => (
                path.to_str()
                    .filter(|_| path.is_absolute())
                    .ok_or(ExportError::InvalidDestination)?,
                relative,
            ),
        };
        let tracks: Vec<_> = self
            .entries
            .iter()
            .filter(|row| ddb_playlist::can_represent(format, &row.track))
            .map(|row| row.track.as_ref().clone())
            .collect();
        let bytes = format
            .export(&tracks, destination, relative)
            .map_err(ExportError::Encode)?;
        Ok(ExportedPlaylist { bytes, omitted })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Command, Control, Player};
    use ddb_plugin_api::{CueRef, Track};

    fn sample_rows() -> [Track; 4] {
        let whole = ddb_playlist::uri_track("/synthetic/music/ordinary.flac");
        let mut cue = ddb_playlist::uri_track("/synthetic/music/image.flac");
        cue.cue = Some(CueRef {
            sheet_uri: "/synthetic/music/image.cue".into(),
            number: 3,
            embedded: false,
        });
        cue.key.range = TrackRange {
            start: 588,
            end: Some(176_400),
        };
        cue.sample_rate = Some(44_100);
        cue.tags
            .insert("artist".into(), vec!["Nora".into(), "Eve".into()]);
        let mut chapter = ddb_playlist::uri_track("/synthetic/music/concert.m4b");
        chapter.key.range = TrackRange {
            start: 0,
            end: Some(24_000),
        };
        chapter
            .tags
            .insert("title".into(), vec!["Opening chapter".into()]);
        let mut stream = ddb_playlist::uri_track("/synthetic/music/collection.mka");
        stream.key.stream = Some(2);
        [whole, cue, chapter, stream]
    }

    fn loaded() -> io::Result<(Player, PlaylistId, [Track; 4])> {
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let tracks = sample_rows();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: tracks.to_vec(),
        })?;
        Ok((player, tab, tracks))
    }

    #[test]
    fn native_clipboard_keeps_the_captured_subset_after_live_rows_change() -> io::Result<()> {
        let (player, tab, tracks) = loaded()?;
        let ids: Vec<_> = player.snapshot().tabs[0]
            .entries
            .iter()
            .map(|entry| entry.id)
            .collect();
        player.apply(Command::Select {
            tab,
            entries: vec![ids[3], ids[1], ids[0]],
        })?;
        let view = player.snapshot();
        let capture = PlaylistExport::capture(&view, None, ExportScope::Selected).unwrap();
        assert_eq!(capture.tab, tab);
        assert_eq!(capture.revision, view.tabs[0].revision);
        assert_eq!(
            capture
                .entries()
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            [ids[0], ids[1], ids[3]]
        );
        let other = player.create_tab("Empty")?;
        assert!(matches!(
            PlaylistExport::capture(&player.snapshot(), None, ExportScope::Selected),
            Err(ExportError::EmptySelection)
        ));
        assert!(matches!(
            PlaylistExport::capture(
                &player.snapshot(),
                Some(PlaylistId(u64::MAX)),
                ExportScope::WholeTab
            ),
            Err(ExportError::MissingPlaylist)
        ));
        assert!(
            PlaylistExport::capture(&player.snapshot(), Some(other), ExportScope::WholeTab)
                .unwrap()
                .entries()
                .is_empty()
        );
        player.remove_entries(tab, &[ids[1]])?;
        let before_export = player.snapshot();
        let export = capture
            .encode(
                ExportFormat::Json,
                ExportTarget::Clipboard,
                OmissionPolicy::default(),
            )
            .unwrap();
        assert!(export.omitted.is_empty());
        assert_eq!(
            ExportFormat::Json.import(&export.bytes, "")?,
            [tracks[0].clone(), tracks[1].clone(), tracks[3].clone()]
        );
        assert_eq!(player.snapshot(), before_export);
        Ok(())
    }

    #[test]
    fn text_formats_require_acknowledged_omissions_for_chapters_cue_and_streams() -> io::Result<()>
    {
        let (player, tab, tracks) = loaded()?;
        let view = player.snapshot();
        let ids: Vec<_> = view.tabs[0].entries.iter().map(|entry| entry.id).collect();
        let capture = PlaylistExport::capture(&view, None, ExportScope::WholeTab).unwrap();
        let expected = vec![
            RowLoss {
                entry: ids[1],
                cue: true,
                stream: false,
                sample_range: true,
            },
            RowLoss {
                entry: ids[2],
                cue: false,
                stream: false,
                sample_range: true,
            },
            RowLoss {
                entry: ids[3],
                cue: false,
                stream: true,
                sample_range: false,
            },
        ];
        for format in [
            ExportFormat::M3u,
            ExportFormat::M3u8,
            ExportFormat::Pls,
            ExportFormat::Xspf,
        ] {
            assert_eq!(capture.losses(format).unwrap(), expected);
            assert!(matches!(
                capture.encode(format, ExportTarget::Clipboard, OmissionPolicy::Refuse),
                Err(ExportError::Unrepresentable { rows, remaining: 1, .. }) if rows == expected
            ));
            let result = capture
                .encode(format, ExportTarget::Clipboard, OmissionPolicy::Omit)
                .unwrap();
            assert_eq!(result.omitted, expected);
            let decoded = format.import(&result.bytes, "")?;
            assert_eq!(decoded.len(), 1);
            if format == ExportFormat::Xspf {
                assert_eq!(decoded[0].key.uri, format!("file://{}", tracks[0].key.uri));
            } else {
                assert_eq!(decoded[0].key.uri, tracks[0].key.uri);
            }
        }
        assert_eq!(
            ExportFormat::Json.import(
                &capture
                    .encode(
                        ExportFormat::Json,
                        ExportTarget::Clipboard,
                        OmissionPolicy::Refuse
                    )
                    .unwrap()
                    .bytes,
                "",
            )?,
            tracks
        );
        assert!(matches!(
            capture.losses(ExportFormat::Dbpl),
            Err(ExportError::ImportOnly)
        ));

        player.apply(Command::Select {
            tab,
            entries: ids[1..].to_vec(),
        })?;
        let only_subtracks =
            PlaylistExport::capture(&player.snapshot(), None, ExportScope::Selected).unwrap();
        assert!(matches!(
            only_subtracks.encode(ExportFormat::M3u8, ExportTarget::Clipboard, OmissionPolicy::Omit),
            Err(ExportError::Unrepresentable { rows, remaining: 0, .. }) if rows == expected
        ));
        Ok(())
    }

    #[test]
    fn relative_export_copy_does_not_write_rebind_or_clear_the_dirty_session() -> io::Result<()> {
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let dir = tempfile::tempdir()?;
        let origin = dir.path().join("stored.json");
        let destination = dir.path().join("exports").join("copy.m3u8");
        let original =
            ddb_playlist::uri_track(dir.path().join("music/song.flac").to_str().unwrap());
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![original],
        })?;
        player.save_playlist(tab, Some(&origin), false, false)?;
        let original_bytes = std::fs::read(&origin)?;
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![ddb_playlist::uri_track("https://example.invalid/stream")],
        })?;
        let snapshot = player.snapshot();
        let capture = PlaylistExport::capture(&snapshot, None, ExportScope::WholeTab).unwrap();
        assert!(matches!(
            capture.encode(
                ExportFormat::M3u8,
                ExportTarget::File {
                    path: Path::new("copy.m3u8"),
                    relative: true
                },
                OmissionPolicy::Refuse
            ),
            Err(ExportError::InvalidDestination)
        ));
        let copy = capture
            .encode(
                ExportFormat::M3u8,
                ExportTarget::File {
                    path: &destination,
                    relative: true,
                },
                OmissionPolicy::Refuse,
            )
            .unwrap();
        let text = std::str::from_utf8(&copy.bytes).map_err(io::Error::other)?;
        assert!(text.lines().any(|line| line == "../music/song.flac"));
        assert!(text
            .lines()
            .any(|line| line == "https://example.invalid/stream"));
        assert!(!destination.parent().unwrap().exists());
        assert_eq!(std::fs::read(&origin)?, original_bytes);
        assert_eq!(player.snapshot(), snapshot);
        assert_eq!(player.playlist_path(tab).as_deref(), Some(origin.as_path()));
        assert!(player.playlist_dirty(tab)?);

        let session = dir.path().join("session.json");
        player.save_session(&session)?;
        let reopened = Player::load_session(&session)?;
        assert_eq!(
            reopened.playlist_path(tab).as_deref(),
            Some(origin.as_path())
        );
        assert!(reopened.playlist_dirty(tab)?);
        assert_eq!(
            reopened.snapshot().tabs[0].entries,
            snapshot.tabs[0].entries
        );
        Ok(())
    }
}
