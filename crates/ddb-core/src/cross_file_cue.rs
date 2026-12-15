//! Structural proof for cross-FILE stored INDEX 00 ranges.

use super::{CueReloadPreview, CueSourceStamp, SourceRevision};
use ddb_cue::{CueSheet, CueTrack};
use ddb_plugin_api::{Entry, EntryId, TrackKey, TrackRange};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};

/// Physical continuation for one ordinary sequential CUE transition.
///
/// The incoming lead-in follows the existing CUE segment order: optional
/// authored silence, then stored INDEX 00 audio in the outgoing clock, then
/// the incoming INDEX 01 program. Use the outgoing clock for silence played
/// before the stored tail. Neither source's offsets are valid in the other.
/// This is a preflight, not a persistent authorization or replay mode.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CrossFileCuePrelude {
    pub from_epoch: u64,
    pub from: EntryId,
    pub to: EntryId,
    /// Exact finite nonempty source range on the outgoing file.
    pub stored_tail: TrackKey,
    pub tail_rate_hz: u32,
    /// Authored silence at `program_rate_hz` for incoming-clock diagnostics.
    pub authored_pregap_frames: u64,
    /// Direct selection starts at this INDEX 01 range without the lead-in.
    pub program: TrackKey,
    pub program_rate_hz: u32,
    proof: CrossFilePairProof,
    // Keep the original identities separate from public diagnostic fields.
    epoch: u64,
    generation: u64,
    outgoing: Entry,
    incoming: Entry,
}

impl CrossFileCuePrelude {
    /// Authored silence at `tail_rate_hz`, rounded directly from CUE time.
    /// Do not rescale `authored_pregap_frames` or add it to a source offset.
    pub fn authored_pregap_tail_frames(&self) -> u64 {
        self.proof.authored_pregap_tail_frames
    }

    /// Check the stamp from the same open regular descriptor used to decode
    /// the outgoing tail. A separate path lookup cannot validate that open.
    /// The comparison is an observation, not a content hash or file lock.
    /// Comparison requires Unix file identity; other platforms fail closed.
    pub fn matches_open_tail_source(&self, opened: &CueSourceStamp) -> bool {
        cfg!(unix) && &self.proof.tail_source == opened
    }

    /// Check the incoming decoder's own open descriptor before suppressing
    /// its authored silence. A natural transition alone does not prove that
    /// this path still identifies the reviewed FILE.
    pub fn matches_open_program_source(&self, opened: &CueSourceStamp) -> bool {
        cfg!(unix) && &self.proof.program_source == opened
    }

    pub(crate) fn matches_intent(&self, epoch: u64, generation: u64) -> bool {
        self.epoch == epoch
            && self.from_epoch == epoch
            && self.generation == generation
            && self.from == self.outgoing.id
            && self.to == self.incoming.id
    }

    pub(crate) fn matches_rows(&self, playing: &Entry, current: &Entry, next: &Entry) -> bool {
        let same = |a: &Entry, b: &Entry| a.id == b.id && Arc::ptr_eq(&a.track, &b.track);
        same(&self.outgoing, playing)
            && same(&self.outgoing, current)
            && self.matches_program(next)
            && self.stored_tail.uri == current.track.key.uri
            && self.stored_tail.stream == current.track.key.stream
            && self.stored_tail.range == self.proof.tail_range
            && Some(self.tail_rate_hz) == current.track.sample_rate
    }

    pub(crate) fn matches_program(&self, row: &Entry) -> bool {
        self.incoming.id == row.id
            && Arc::ptr_eq(&self.incoming.track, &row.track)
            && self.program == row.track.key
            && Some(self.program_rate_hz) == row.track.sample_rate
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct CrossFilePairProof {
    tail_source: CueSourceStamp,
    program_source: CueSourceStamp,
    tail_range: TrackRange,
    authored_pregap_tail_frames: u64,
}

impl CueReloadPreview {
    pub(crate) fn cross_file_candidate(
        &self,
        epoch: u64,
        generation: u64,
        from: EntryId,
        to: EntryId,
    ) -> Option<CrossFileCuePrelude> {
        let previous = self.rows.iter().find(|row| row.entry == from)?;
        let next = self.rows.iter().find(|row| row.entry == to)?;
        let before = &previous.after.track;
        let after = &next.after.track;
        let numbers = (before.cue.as_ref()?.number, after.cue.as_ref()?.number);
        let proof = self.cross_file_pairs.get(&numbers)?;
        if previous.before.key != before.key
            || next.before.key != after.key
            || previous.before.sample_rate != before.sample_rate
            || next.before.sample_rate != after.sample_rate
        {
            return None;
        }
        Some(CrossFileCuePrelude {
            from_epoch: epoch,
            from,
            to,
            stored_tail: next.after.index00.clone()?,
            tail_rate_hz: before.sample_rate?,
            authored_pregap_frames: next.after.pregap_frames,
            program: after.key.clone(),
            program_rate_hz: after.sample_rate?,
            proof: proof.clone(),
            epoch,
            generation,
            outgoing: Entry {
                id: from,
                track: previous.before.clone(),
            },
            incoming: Entry {
                id: to,
                track: next.before.clone(),
            },
        })
    }
}

pub(super) fn validated_pairs(
    sheet: &CueSheet,
    paths: &BTreeMap<String, (PathBuf, SourceRevision)>,
    resolved: &[CueTrack],
    selected: &BTreeSet<u32>,
) -> BTreeMap<(u32, u32), CrossFilePairProof> {
    if selected.len() < 2 {
        return BTreeMap::new();
    }
    let tracks: BTreeMap<_, _> = resolved
        .iter()
        .filter_map(|cue| Some((cue.track.cue.as_ref()?.number, cue)))
        .collect();
    let revisions: BTreeMap<_, _> = paths
        .values()
        .map(|(_, file)| (file.uri.as_str(), file))
        .collect();
    let same_source = |a: &TrackKey, b: &TrackKey| {
        if a.uri == b.uri {
            return true;
        }
        #[cfg(unix)]
        {
            if let (Some(a), Some(b)) =
                (revisions.get(a.uri.as_str()), revisions.get(b.uri.as_str()))
            {
                let (a_dev, a_inode, _, _) = a.stamp.identity;
                let (b_dev, b_inode, _, _) = b.stamp.identity;
                return (a_dev, a_inode) == (b_dev, b_inode);
            }
        }
        false
    };
    sheet
        .entries
        .windows(2)
        .filter_map(|pair| {
            let (left, right) = (&pair[0], &pair[1]);
            let numbers = (left.number, right.number);
            if left.number.checked_add(1) != Some(right.number)
                || left.kind != "AUDIO"
                || right.kind != "AUDIO"
                || !selected.contains(&left.number)
                || !selected.contains(&right.number)
            {
                return None;
            }
            let previous_index = left.indices.get(&1)?;
            let gap_index = right.indices.get(&0)?;
            let program_index = right.indices.get(&1)?;
            if previous_index.file != gap_index.file
                || gap_index.file == program_index.file
                || left
                    .indices
                    .range(1..)
                    .any(|(_, index)| index.file != previous_index.file)
                || right
                    .indices
                    .range(1..)
                    .any(|(_, index)| index.file != program_index.file)
            {
                return None;
            }
            let previous = tracks.get(&left.number)?;
            let next = tracks.get(&right.number)?;
            let tail = next.index00.as_ref()?;
            // A previous authored postgap is not expressible by this lead-in.
            // Do not attach an unproven ordering to that combination.
            if previous.postgap_frames != 0
                || same_source(tail, &next.track.key)
                || tail.uri != previous.track.key.uri
                || tail.stream != previous.track.key.stream
                || previous.track.key.range.end != Some(tail.range.start)
                || !tail.range.len().is_some_and(|length| length != 0)
            {
                return None;
            }
            // The resolver computes this tail through physical EOF. Reject reused
            // FILEs/aliases if another declared program or lead-in already covers
            // any of the tail, even when that row was not chosen for this preview.
            let overlaps_tail =
                |key: &TrackKey| same_source(key, tail) && overlap(key.range, tail.range);
            if tracks.iter().any(|(&number, track)| {
                overlaps_tail(&track.track.key)
                    || (number != right.number && track.index00.as_ref().is_some_and(overlaps_tail))
            }) {
                return None;
            }
            let (_, outgoing) = paths.get(&gap_index.file)?;
            let (_, incoming) = paths.get(&program_index.file)?;
            if outgoing.uri != tail.uri || incoming.uri != next.track.key.uri {
                return None;
            }
            let authored_pregap_tail_frames =
                ddb_cue::sample_offset(right.pregap, previous.track.sample_rate?).ok()?;
            Some((
                numbers,
                CrossFilePairProof {
                    tail_source: outgoing.stamp.clone(),
                    program_source: incoming.stamp.clone(),
                    tail_range: tail.range,
                    authored_pregap_tail_frames,
                },
            ))
        })
        .collect()
}

fn overlap(a: TrackRange, b: TrackRange) -> bool {
    !a.is_empty()
        && !b.is_empty()
        && a.end.is_some_and(|end| b.start < end)
        && b.end.is_some_and(|end| a.start < end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        import_media_paths, preview_cue_reload, Command, Control, CrossFileCueCompletion,
        CueCharset, Event, ImportOptions, Player, ProbeSource, ProbedSource, SeekTarget, StopAfter,
    };
    use ddb_cue::Segment;
    use std::{fs, io, path::Path};

    const SPLIT: &str = "\
FILE disc-a.wav WAVE
 TRACK 01 AUDIO
  INDEX 01 00:00:00
 TRACK 02 AUDIO
  PREGAP 00:00:03
  INDEX 00 00:00:73
FILE disc-b.wav WAVE
  INDEX 01 00:00:02
";

    fn probe(uri: &str) -> io::Result<ProbedSource> {
        Ok(if uri.ends_with("disc-a.wav") {
            ProbedSource {
                sample_rate: 44_100,
                total_frames: Some(88_200),
            }
        } else {
            ProbedSource {
                sample_rate: 48_000,
                total_frames: Some(144_000),
            }
        })
    }

    fn fixture(path: &Path, sheet: &str) -> io::Result<(PathBuf, Player, Vec<Entry>)> {
        fixture_with_probe(path, sheet, &probe)
    }

    fn fixture_with_probe(
        path: &Path,
        sheet: &str,
        probe: &ProbeSource<'_>,
    ) -> io::Result<(PathBuf, Player, Vec<Entry>)> {
        for source in ["disc-a.wav", "disc-b.wav", "disc-c.wav"] {
            fs::write(path.join(source), b"synthetic source for the probe")?;
        }
        let cue = path.join("fixture.cue");
        fs::write(&cue, sheet)?;
        let imported =
            import_media_paths(std::slice::from_ref(&cue), &ImportOptions::default(), probe)?;
        assert!(imported.tracks.len() >= 2, "{:?}", imported.warnings);
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: imported.tracks,
        })?;
        let rows = player.snapshot().tabs[0].entries.to_vec();
        Ok((cue, player, rows))
    }

    #[test]
    fn natural_cross_file_prelude_keeps_two_clocks_and_does_not_retarget_stale_rows(
    ) -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (cue, player, rows) = fixture(dir.path(), SPLIT)?;
        let (a, b) = (rows[0].id, rows[1].id);
        let preview = preview_cue_reload(&rows, CueCharset::AUTO, &probe)?;
        player.apply(Command::PlayEntry(a))?;
        let before = player.snapshot();
        let epoch = before.playhead.epoch;
        let plan = player
            .preflight_cross_file_cue_prelude(&preview, epoch, a, b)?
            .unwrap();
        assert_eq!((plan.from_epoch, plan.from, plan.to), (epoch, a, b));
        assert_eq!((plan.tail_rate_hz, plan.program_rate_hz), (44_100, 48_000));
        assert_eq!(plan.authored_pregap_frames, 1_920);
        assert_eq!(plan.authored_pregap_tail_frames(), 1_764);
        assert_eq!(
            plan.stored_tail.range,
            TrackRange::new(42_924, Some(88_200))?
        );
        assert_eq!(
            rows[0].track.key.range.end,
            Some(plan.stored_tail.range.start)
        );
        assert_eq!(plan.stored_tail.uri, rows[0].track.key.uri);
        assert_eq!(plan.stored_tail.stream, rows[0].track.key.stream);
        assert_eq!(plan.program, rows[1].track.key);
        assert_eq!(plan.program.range, TrackRange::new(1_280, Some(144_000))?);
        assert_eq!(
            preview.rows()[1].replacement().segments(true),
            [
                Segment::Silence(1_920),
                Segment::Source(plan.stored_tail.clone()),
                Segment::Source(plan.program.clone()),
            ]
        );
        assert_eq!(
            preview.rows()[1].replacement().segments(false),
            [Segment::Source(plan.program)]
        );
        assert_eq!(player.snapshot(), before);

        player.apply(Command::SetStopAfter(StopAfter::Track))?;
        assert!(player
            .preflight_cross_file_cue_prelude(&preview, epoch, a, b)?
            .is_none());
        player.apply(Command::SetStopAfter(StopAfter::Off))?;
        player.enqueue(&[b])?;
        assert!(player
            .preflight_cross_file_cue_prelude(&preview, epoch, a, b)?
            .is_none());
        assert!(player.remove_queue_position(0));

        let other = player.create_tab("Another tab")?;
        player.apply(Command::Move {
            src: before.active.unwrap(),
            dst: other,
            entries: vec![b],
            before: None,
        })?;
        assert!(player
            .preflight_cross_file_cue_prelude(&preview, epoch, a, b)?
            .is_none());
        player.apply(Command::Undo)?;
        assert!(player
            .preflight_cross_file_cue_prelude(&preview, epoch, a, b)?
            .is_some());

        let mutation = SPLIT.replace("00:00:02", "00:00:04");
        fs::write(&cue, &mutation)?;
        assert!(player
            .preflight_cross_file_cue_prelude(&preview, epoch, a, b)
            .is_err());
        let changed = preview_cue_reload(&rows, CueCharset::AUTO, &probe)?;
        assert!(player
            .preflight_cross_file_cue_prelude(&changed, epoch, a, b)?
            .is_none());
        fs::write(&cue, SPLIT)?;
        let restored = preview_cue_reload(&rows, CueCharset::AUTO, &probe)?;
        let source = &rows[0].track.key.uri;
        let replacement = dir.path().join("same-bytes.wav");
        fs::copy(source, &replacement)?;
        fs::rename(replacement, source)?;
        assert!(player
            .preflight_cross_file_cue_prelude(&restored, epoch, a, b)
            .is_err());

        let fresh = preview_cue_reload(&rows, CueCharset::AUTO, &probe)?;
        player.apply(Command::PlayEntry(b))?;
        assert!(player
            .preflight_cross_file_cue_prelude(&fresh, epoch, a, b)?
            .is_none());
        assert_eq!(
            player.snapshot().playing.as_ref().unwrap().key.range.start,
            1_280
        );
        Ok(())
    }

    #[test]
    fn cross_file_authored_pregap_is_rounded_once_in_each_source_clock() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let sheet = SPLIT.replace("PREGAP 00:00:03", "PREGAP 00:00:01");
        let probe = |uri: &str| {
            let rate = if uri.ends_with("disc-a.wav") {
                48_000
            } else {
                32_000
            };
            Ok(ProbedSource {
                sample_rate: rate,
                total_frames: Some(u64::from(rate) * 2),
            })
        };
        let (_, player, rows) = fixture_with_probe(dir.path(), &sheet, &probe)?;
        let [a, b] = [rows[0].id, rows[1].id];
        let review = preview_cue_reload(&rows, CueCharset::AUTO, &probe)?;
        let epoch = player.play_entry_matching(a, &rows[0].track.key)?;
        let plan = player
            .preflight_cross_file_cue_prelude(&review, epoch, a, b)?
            .unwrap();

        assert_eq!((plan.tail_rate_hz, plan.program_rate_hz), (48_000, 32_000));
        assert_eq!(plan.authored_pregap_frames, 427);
        assert_eq!(plan.authored_pregap_tail_frames(), 640);
        let double_rounded = (plan.authored_pregap_frames * 48_000 + 16_000) / 32_000;
        assert_eq!(double_rounded, 641);
        assert_eq!(
            plan.stored_tail.range,
            TrackRange::new(46_720, Some(96_000))?
        );
        assert_eq!(plan.program.range, TrackRange::new(853, Some(64_000))?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn cross_file_tail_requires_the_reviewed_open_file_identity() -> io::Result<()> {
        use std::{io::Read, os::unix::fs::MetadataExt};

        let dir = tempfile::tempdir()?;
        let (_, player, rows) = fixture(dir.path(), SPLIT)?;
        let [a, b] = [rows[0].id, rows[1].id];
        let review = preview_cue_reload(&rows, CueCharset::AUTO, &probe)?;
        let epoch = player.play_entry_matching(a, &rows[0].track.key)?;
        let plan = player
            .preflight_cross_file_cue_prelude(&review, epoch, a, b)?
            .unwrap();

        let (mut opened_a, metadata_a) = ddb_vfs::open_local_with_metadata(&plan.stored_tail.uri)?;
        let (_, metadata_b) = ddb_vfs::open_local_with_metadata(&plan.program.uri)?;
        assert!(plan.matches_open_tail_source(&CueSourceStamp::from_open_metadata(&metadata_a)?));
        assert!(!plan.matches_open_tail_source(&CueSourceStamp::from_open_metadata(&metadata_b)?));
        let mut original = Vec::new();
        opened_a.read_to_end(&mut original)?;

        let replacement_path = dir.path().join("replacement.wav");
        fs::write(&replacement_path, &original)?;
        fs::OpenOptions::new()
            .write(true)
            .open(&replacement_path)?
            .set_times(fs::FileTimes::new().set_modified(metadata_a.modified()?))?;
        fs::rename(replacement_path, &plan.stored_tail.uri)?;

        let (mut opened_replacement, metadata_replacement) =
            ddb_vfs::open_local_with_metadata(&plan.stored_tail.uri)?;
        let mut replacement = Vec::new();
        opened_replacement.read_to_end(&mut replacement)?;
        assert_eq!(original, replacement);
        assert_eq!(metadata_a.modified()?, metadata_replacement.modified()?);
        assert_ne!(metadata_a.ino(), metadata_replacement.ino());
        let replacement_stamp = CueSourceStamp::from_open_metadata(&metadata_replacement)?;
        assert!(!plan.matches_open_tail_source(&replacement_stamp));
        assert!(player
            .preflight_cross_file_cue_prelude(&review, epoch, a, b)
            .is_err());

        let reviewed_again = preview_cue_reload(&rows, CueCharset::AUTO, &probe)?;
        let refreshed = player
            .preflight_cross_file_cue_prelude(&reviewed_again, epoch, a, b)?
            .unwrap();
        assert!(refreshed.matches_open_tail_source(&replacement_stamp));
        assert!(
            !refreshed.matches_open_tail_source(&CueSourceStamp::from_open_metadata(&metadata_a)?)
        );
        Ok(())
    }

    fn started(path: &Path) -> io::Result<(Player, CrossFileCuePrelude)> {
        let (_, player, rows) = fixture(path, SPLIT)?;
        let preview = preview_cue_reload(&rows, CueCharset::AUTO, &probe)?;
        let epoch = player.play_entry_matching(rows[0].id, &rows[0].track.key)?;
        assert!(player.report_ready(epoch, 44_100, rows[0].track.key.range.len(), true));
        let plan = player
            .preflight_cross_file_cue_prelude(&preview, epoch, rows[0].id, rows[1].id)?
            .unwrap();
        assert!(player.allows_cross_file_cue(&plan));
        Ok((player, plan))
    }

    #[test]
    fn a_lost_seek_event_invalidates_the_old_drain_even_at_the_same_position() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (player, plan) = started(dir.path())?;
        let epoch = plan.from_epoch;
        let seek = |epoch, target| player.apply(Command::Seek { epoch, target });
        assert!(seek(epoch + 1, SeekTarget::AbsoluteFrames(12)).is_err());
        assert_eq!(player.latest_seek(epoch), None);
        assert!(player.allows_cross_file_cue(&plan));

        let full = player.subscribe(1);
        assert!(player.report_position(epoch, 123));
        seek(epoch, SeekTarget::RelativeFrames(0))?;
        assert!(matches!(full.try_recv(), Ok(Event::Changed { .. })));
        assert!(full.try_recv().is_err());
        assert_eq!(player.latest_seek(epoch), Some((1, 123)));
        assert!(!player.allows_cross_file_cue(&plan));
        let before = player.snapshot();
        assert_eq!(
            player.complete_cross_file_cue(&plan),
            CrossFileCueCompletion::Stale
        );
        assert_eq!(before, player.snapshot());

        let preview = preview_cue_reload(&before.tabs[0].entries, CueCharset::AUTO, &probe)?;
        let fresh = player
            .preflight_cross_file_cue_prelude(&preview, epoch, plan.from, plan.to)?
            .unwrap();
        assert!(player.allows_cross_file_cue(&fresh));
        let events = player.subscribe(4);
        seek(epoch, SeekTarget::AbsoluteFrames(u64::MAX))?;
        let end = before.playhead.length_frames.unwrap();
        assert_eq!(
            events.try_recv().unwrap(),
            Event::Seeked {
                epoch,
                position_frames: end
            }
        );
        assert!(player.report_position(epoch, 100));
        assert_eq!(player.latest_seek(epoch), Some((2, end)));
        assert!(!player.allows_cross_file_cue(&fresh));
        assert_eq!(
            player.complete_cross_file_cue(&fresh),
            CrossFileCueCompletion::Stale
        );
        player.apply(Command::PlayEntry(plan.from))?;
        assert_eq!(player.latest_seek(epoch), None);
        assert_eq!(player.latest_seek(player.snapshot().playhead.epoch), None);
        assert_eq!(
            player.complete_cross_file_cue(&plan),
            CrossFileCueCompletion::Stale
        );
        Ok(())
    }

    #[test]
    fn defer_paused_eof_and_distinguish_a_queued_copy_of_the_same_successor() -> io::Result<()> {
        for queued in [false, true] {
            let dir = tempfile::tempdir()?;
            let (player, plan) = started(dir.path())?;
            player.apply(Command::Pause)?;
            if queued {
                player.enqueue(&[plan.to, plan.from])?;
            }
            let events = player.subscribe(10);
            let paused = player.snapshot();
            assert!(!player.allows_cross_file_cue(&plan));
            assert_eq!(
                player.complete_cross_file_cue(&plan),
                CrossFileCueCompletion::Paused
            );
            assert_eq!(paused, player.snapshot());
            assert!(events.try_recv().is_err());
            assert!(player.recent_history(10).is_empty());

            player.apply(Command::Play)?;
            assert_eq!(player.allows_cross_file_cue(&plan), !queued);
            let epoch = plan.from_epoch + 1;
            let expected = if queued {
                CrossFileCueCompletion::Other { epoch }
            } else {
                CrossFileCueCompletion::Natural { epoch }
            };
            assert_eq!(player.complete_cross_file_cue(&plan), expected);
            let after = player.snapshot();
            assert_eq!(after.playhead.entry, Some(plan.to));
            assert_eq!(after.playhead.epoch, epoch);
            assert!(Arc::ptr_eq(
                after.playing.as_ref().unwrap(),
                &plan.incoming.track
            ));
            assert_eq!(
                after.queue.as_ref(),
                if queued {
                    std::slice::from_ref(&plan.from)
                } else {
                    &[]
                }
            );
            assert_eq!(player.recent_history(10).len(), 1);
            assert_eq!(
                player.complete_cross_file_cue(&plan),
                CrossFileCueCompletion::Stale
            );
            assert_eq!(after, player.snapshot());
            assert_eq!(
                events
                    .try_iter()
                    .filter(|event| matches!(event, Event::Ended { .. }))
                    .count(),
                1
            );
        }
        Ok(())
    }

    #[test]
    fn replacing_either_row_even_with_equal_values_disallows_a_natural_receipt() -> io::Result<()> {
        for outgoing in [false, true] {
            let dir = tempfile::tempdir()?;
            let (player, plan) = started(dir.path())?;
            let row = if outgoing {
                &plan.outgoing
            } else {
                &plan.incoming
            };
            let mut tags = row.track.tags.clone();
            tags.insert("title".into(), vec!["changed".into()]);
            assert_eq!(player.refresh_tags_for_entries(&[(row.id, tags)]), 1);
            assert_eq!(
                player.refresh_tags_for_entries(&[(row.id, row.track.tags.clone())]),
                1
            );
            assert!(!player.allows_cross_file_cue(&plan));
            assert_eq!(
                player.complete_cross_file_cue(&plan),
                CrossFileCueCompletion::Other {
                    epoch: plan.from_epoch + 1
                }
            );
            assert_eq!(player.snapshot().playhead.entry, Some(plan.to));
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn natural_receipt_cannot_authorize_a_replaced_program_descriptor() -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir()?;
        let (player, plan) = started(dir.path())?;
        let (_original, before) = ddb_vfs::open_local_with_metadata(&plan.program.uri)?;
        let stamp = CueSourceStamp::from_open_metadata(&before)?;
        assert!(plan.matches_open_program_source(&stamp));
        assert!(!plan.matches_open_tail_source(&stamp));
        assert!(matches!(
            player.complete_cross_file_cue(&plan),
            CrossFileCueCompletion::Natural { .. }
        ));

        let replacement = dir.path().join("new-program.wav");
        fs::copy(&plan.program.uri, &replacement)?;
        fs::OpenOptions::new()
            .write(true)
            .open(&replacement)?
            .set_times(fs::FileTimes::new().set_modified(before.modified()?))?;
        fs::rename(&replacement, &plan.program.uri)?;
        let (_, after) = ddb_vfs::open_local_with_metadata(&plan.program.uri)?;
        assert_eq!(before.modified()?, after.modified()?);
        assert_eq!(before.len(), after.len());
        assert_ne!(before.ino(), after.ino());
        assert!(!plan.matches_open_program_source(&CueSourceStamp::from_open_metadata(&after)?));
        Ok(())
    }

    #[test]
    fn same_file_and_ambiguous_cross_file_cue_pairs_are_not_reconstructed() -> io::Result<()> {
        let cases = [
            SPLIT.replace(
                "FILE disc-b.wav WAVE\n  INDEX 01 00:00:02",
                "  INDEX 01 00:01:01",
            ),
            SPLIT.replace("  INDEX 00", "FILE disc-c.wav WAVE\n  INDEX 00"),
            SPLIT.replace("TRACK 02", "TRACK 03"),
            SPLIT.replace(
                "TRACK 02 AUDIO",
                "TRACK 02 MODE1/2352\n  INDEX 01 00:00:70\n TRACK 03 AUDIO",
            ),
            SPLIT.replace("00:00:73", "00:02:00"),
            SPLIT.replace(" TRACK 02 AUDIO", "  POSTGAP 00:00:01\n TRACK 02 AUDIO"),
            format!("{SPLIT}FILE disc-a.wav WAVE\n TRACK 03 AUDIO\n  INDEX 01 00:01:00\n"),
            format!("{SPLIT}FILE disc-c.wav WAVE\n  INDEX 02 00:00:04\n"),
        ];
        for sheet in cases {
            let dir = tempfile::tempdir()?;
            let (_, player, rows) = fixture(dir.path(), &sheet)?;
            let (a, b) = (rows[0].id, rows[1].id);
            let preview = preview_cue_reload(&rows[..2], CueCharset::AUTO, &probe)?;
            player.apply(Command::PlayEntry(a))?;
            let epoch = player.snapshot().playhead.epoch;
            assert!(
                player
                    .preflight_cross_file_cue_prelude(&preview, epoch, a, b)?
                    .is_none(),
                "{sheet}"
            );
        }
        Ok(())
    }
}
