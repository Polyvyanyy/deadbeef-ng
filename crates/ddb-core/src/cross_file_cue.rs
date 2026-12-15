//! Structural proof for cross-FILE stored INDEX 00 ranges.

use super::{CueReloadPreview, SourceRevision};
use ddb_cue::{CueSheet, CueTrack};
use ddb_plugin_api::{EntryId, Track, TrackKey, TrackRange};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};

/// Physical continuation for one ordinary sequential CUE transition.
///
/// The incoming lead-in follows the existing CUE segment order: optional
/// authored silence in the incoming clock, then stored INDEX 00 audio in
/// the outgoing clock, then the incoming INDEX 01 program. These are
/// separate ranges; neither source's offsets are valid in the other.
/// This is a preflight, not a persistent authorization or replay mode.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CrossFileCuePrelude {
    pub from_epoch: u64,
    pub from: EntryId,
    pub to: EntryId,
    /// Exact finite nonempty source range on the outgoing file.
    pub stored_tail: TrackKey,
    pub tail_rate_hz: u32,
    /// Independent authored silence, counted at `program_rate_hz`.
    pub authored_pregap_frames: u64,
    /// Direct selection starts at this INDEX 01 range without the lead-in.
    pub program: TrackKey,
    pub program_rate_hz: u32,
}

type Candidate<'a> = (&'a Arc<Track>, &'a Arc<Track>, CrossFileCuePrelude);

impl CueReloadPreview {
    pub(crate) fn cross_file_candidate(
        &self,
        epoch: u64,
        from: EntryId,
        to: EntryId,
    ) -> Option<Candidate<'_>> {
        let previous = self.rows.iter().find(|row| row.entry == from)?;
        let next = self.rows.iter().find(|row| row.entry == to)?;
        let before = &previous.after.track;
        let after = &next.after.track;
        let numbers = (before.cue.as_ref()?.number, after.cue.as_ref()?.number);
        if !self.cross_file_pairs.contains(&numbers)
            || previous.before.key != before.key
            || next.before.key != after.key
            || previous.before.sample_rate != before.sample_rate
            || next.before.sample_rate != after.sample_rate
        {
            return None;
        }
        Some((
            &previous.before,
            &next.before,
            CrossFileCuePrelude {
                from_epoch: epoch,
                from,
                to,
                stored_tail: next.after.index00.clone()?,
                tail_rate_hz: before.sample_rate?,
                authored_pregap_frames: next.after.pregap_frames,
                program: after.key.clone(),
                program_rate_hz: after.sample_rate?,
            },
        ))
    }
}

pub(super) fn validated_pairs(
    sheet: &CueSheet,
    paths: &BTreeMap<String, (PathBuf, SourceRevision)>,
    resolved: &[CueTrack],
    selected: &BTreeSet<u32>,
) -> BTreeSet<(u32, u32)> {
    if selected.len() < 2 {
        return BTreeSet::new();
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
            Some(numbers)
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
        import_media_paths, preview_cue_reload, Command, Control, CueCharset, ImportOptions,
        Player, ProbedSource, StopAfter,
    };
    use ddb_cue::Segment;
    use ddb_plugin_api::Entry;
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
        for source in ["disc-a.wav", "disc-b.wav", "disc-c.wav"] {
            fs::write(path.join(source), b"synthetic source for the probe")?;
        }
        let cue = path.join("fixture.cue");
        fs::write(&cue, sheet)?;
        let imported = import_media_paths(
            std::slice::from_ref(&cue),
            &ImportOptions::default(),
            &probe,
        )?;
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
