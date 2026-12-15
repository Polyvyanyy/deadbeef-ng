//! Bounded native playlist paste previews and exact destination snapshots.
use crate::TabSnapshot;
use ddb_plugin_api::{Entry, EntryId, PlaylistId, Track};
use std::{io, sync::Arc};

pub use ddb_playlist::{CLIPBOARD_MAX_BYTES, CLIPBOARD_MAX_TRACKS};

/// Offered for the native JSON variant of an exact playlist export.
pub const NATIVE_PLAYLIST_MIME: &str = "application/vnd.deadbeef-rs.playlist+json";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PastePosition {
    End,
    Before(EntryId),
}

#[derive(Clone)]
pub struct PasteTarget {
    pub(crate) tab: PlaylistId,
    pub(crate) revision: u64,
    pub(crate) rows: Arc<[Entry]>,
    pub(crate) position: PastePosition,
}

impl std::fmt::Debug for PasteTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PasteTarget")
            .field("tab", &self.tab)
            .field("revision", &self.revision)
            .field("position", &self.position)
            .finish_non_exhaustive()
    }
}

impl PasteTarget {
    /// Bind intent to a visible playlist and an exact occurrence or its end.
    /// It is not tied to which playlist or rows are later selected.
    pub fn capture(snapshot: &TabSnapshot, position: PastePosition) -> io::Result<Self> {
        if let PastePosition::Before(anchor) = position {
            if !snapshot.entries.iter().any(|row| row.id == anchor) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "paste anchor is not in this playlist",
                ));
            }
        }
        Ok(Self {
            tab: snapshot.id,
            revision: snapshot.revision,
            rows: snapshot.entries.clone(),
            position,
        })
    }

    pub fn tab(&self) -> PlaylistId {
        self.tab
    }

    pub fn position(&self) -> PastePosition {
        self.position
    }
}

/// Validated clipboard data. Occurrence IDs are assigned only at apply time.
#[derive(Clone)]
pub struct PastePreview {
    tracks: Arc<[Track]>,
}

impl PastePreview {
    /// Only the explicit native MIME is accepted; no inference, fallback to
    /// paths/text, metadata probing, or media access is performed.
    pub fn parse(mime: &str, data: &[u8]) -> io::Result<Self> {
        if mime != NATIVE_PLAYLIST_MIME {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "not a native DeaDBeeF playlist clipboard payload",
            ));
        }
        Ok(Self {
            tracks: ddb_playlist::import_native_clipboard(data)?.into(),
        })
    }

    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        playlist_export::{
            ExportFormat, ExportScope, ExportTarget, OmissionPolicy, PlaylistExport,
        },
        Command, Control, Event, Player, Snapshot,
    };
    use ddb_plugin_api::{CueRef, TrackRange};
    use std::collections::BTreeSet;

    fn tab(snapshot: &Snapshot, id: PlaylistId) -> &TabSnapshot {
        snapshot.tabs.iter().find(|tab| tab.id == id).unwrap()
    }

    fn native_copy() -> io::Result<(Player, PlaylistId, Vec<Track>, PastePreview)> {
        let player = Player::new();
        let id = player.snapshot().active.unwrap();
        let mut cue = ddb_playlist::uri_track("../music/Concert A.flac");
        cue.key.range = TrackRange::new(588, Some(12_936))?;
        cue.cue = Some(CueRef {
            sheet_uri: "../sheets/Concert A.cue".to_owned(),
            number: 2,
            embedded: false,
        });
        cue.sample_rate = Some(44_100);
        cue.tags.insert(
            "artist".to_owned(),
            vec!["Nora".into(), "Mika".into(), "Mika".into()],
        );
        let mut stream = ddb_playlist::uri_track("./lecture.mka");
        stream.key.stream = Some(2);
        stream.key.range = TrackRange::new(0, Some(100))?;
        let tracks = vec![cue.clone(), stream, cue];
        player.apply(Command::Insert {
            tab: id,
            at: None,
            tracks: tracks.clone(),
        })?;
        let view = player.snapshot();
        player.apply(Command::Select {
            tab: id,
            entries: view.tabs[0]
                .entries
                .iter()
                .rev()
                .map(|row| row.id)
                .collect(),
        })?;
        let captured =
            PlaylistExport::capture(&player.snapshot(), Some(id), ExportScope::Selected).unwrap();
        let encoded = captured
            .encode(
                ExportFormat::Json,
                ExportTarget::Clipboard,
                OmissionPolicy::Refuse,
            )
            .unwrap();
        let preview = PastePreview::parse(NATIVE_PLAYLIST_MIME, &encoded.bytes)?;
        assert!(PastePreview::parse("text/uri-list", &encoded.bytes).is_err());
        assert!(PastePreview::parse("application/json", &encoded.bytes).is_err());
        assert_eq!(preview.tracks(), tracks);
        Ok((player, id, tracks, preview))
    }

    #[test]
    fn native_paste_preserves_occurrences_selection_and_transport_in_one_undo() -> io::Result<()> {
        let (player, source, tracks, preview) = native_copy()?;
        let source_ids: Vec<_> = tab(&player.snapshot(), source)
            .entries
            .iter()
            .map(|row| row.id)
            .collect();
        let dst = player.create_tab("Destination")?;
        player.apply(Command::Insert {
            tab: dst,
            at: None,
            tracks: ["a.flac", "b.flac"]
                .into_iter()
                .map(ddb_playlist::uri_track)
                .collect(),
        })?;
        let target = player.snapshot();
        let initial = tab(&target, dst);
        let left = initial.entries[0].id;
        let anchor = initial.entries[1].id;
        assert!(PasteTarget::capture(initial, PastePosition::Before(source_ids[0])).is_err());
        let dest = PasteTarget::capture(initial, PastePosition::Before(anchor))?;

        player.apply(Command::Select {
            tab: dst,
            entries: vec![anchor],
        })?;
        player.apply(Command::PlayEntry(source_ids[0]))?;
        let epoch = player.snapshot().playhead.epoch;
        assert!(player.report_ready(epoch, 44_100, Some(12_348), true));
        assert!(player.report_position(epoch, 177));
        player.enqueue(&[source_ids[1], anchor])?;
        let before = player.snapshot();
        let events = player.subscribe(8);
        let inserted = player.paste_playlist(&dest, &preview)?;
        let after = player.snapshot();
        let got = tab(&after, dst);
        assert_eq!(after.active, before.active);
        assert_eq!(after.playhead, before.playhead);
        assert_eq!(after.playing, before.playing);
        assert_eq!(after.queue, before.queue);
        assert_eq!(tab(&after, source), tab(&before, source));
        assert_eq!(got.selected.as_ref(), &[anchor]);
        assert_eq!(
            got.entries.iter().map(|row| row.id).collect::<Vec<_>>(),
            [vec![left], inserted.clone(), vec![anchor]].concat()
        );
        assert_eq!(
            got.entries[1..4]
                .iter()
                .map(|row| row.track.as_ref().clone())
                .collect::<Vec<_>>(),
            tracks
        );
        assert_eq!(inserted.iter().collect::<BTreeSet<_>>().len(), 3);
        assert!(inserted.iter().all(|id| !source_ids.contains(id)));
        assert_eq!(
            events.try_recv(),
            Ok(Event::Changed {
                version: after.version
            })
        );
        assert!(events.try_recv().is_err());

        player.apply(Command::Undo)?;
        let undo = player.snapshot();
        assert_eq!(tab(&undo, dst).entries, tab(&before, dst).entries);
        assert_eq!(tab(&undo, dst).selected, tab(&before, dst).selected);
        assert_eq!(undo.playhead, before.playhead);
        assert!(player.paste_playlist(&dest, &preview).is_err());
        assert_eq!(player.snapshot(), undo);
        player.apply(Command::Redo)?;
        assert_eq!(tab(&player.snapshot(), dst).entries, got.entries);
        Ok(())
    }

    #[test]
    fn stale_moved_readonly_and_conflicting_destinations_do_not_paste() -> io::Result<()> {
        let (player, source, _, preview) = native_copy()?;
        let empty = player.create_tab("Empty")?;
        let cut = PasteTarget::capture(tab(&player.snapshot(), empty), PastePosition::End)?;
        let (another, _, _, _) = native_copy()?;
        let same_id = another.create_tab("Empty")?;
        assert_eq!(same_id, empty);
        assert_eq!(tab(&another.snapshot(), same_id).revision, cut.revision);
        assert!(another.paste_playlist(&cut, &preview).is_err());

        player.set_playlist_rules(empty, true, false)?;
        let locked = player.snapshot();
        assert!(player.paste_playlist(&cut, &preview).is_err());
        assert_eq!(player.snapshot(), locked);
        player.set_playlist_rules(empty, false, true)?;
        let dedup = player.snapshot();
        assert!(player.paste_playlist(&cut, &preview).is_err());
        assert_eq!(player.snapshot(), dedup);

        player.set_autosort(empty, Some("%title%"), true)?;
        let sorting = player.snapshot();
        let sort_target = PasteTarget::capture(tab(&sorting, empty), PastePosition::End)?;
        assert!(player.paste_playlist(&sort_target, &preview).is_err());
        assert_eq!(player.snapshot(), sorting);

        let smart = player.create_smart_tab(crate::smart_playlist::Definition::new(
            "Jazz",
            "genre HAS \"Jazz\"",
        )?)?;
        let view = player.snapshot();
        let smart_target = PasteTarget::capture(tab(&view, smart), PastePosition::End)?;
        assert!(player.paste_playlist(&smart_target, &preview).is_err());
        assert_eq!(player.snapshot(), view);

        let anchor = tab(&view, source).entries[0].id;
        let captured = PasteTarget::capture(tab(&view, source), PastePosition::Before(anchor))?;
        let moved_to = player.create_tab("Moved anchor")?;
        player.apply(Command::Move {
            src: source,
            dst: moved_to,
            entries: vec![anchor],
            before: None,
        })?;
        let stale = player.snapshot();
        assert_eq!(tab(&stale, moved_to).entries[0].id, anchor);
        let events = player.subscribe(4);
        assert!(player.paste_playlist(&captured, &preview).is_err());
        assert_eq!(player.snapshot(), stale);
        assert!(events.try_recv().is_err());
        Ok(())
    }
}
