//! Physical ReplayGain inspection and surgical edits for one native, whole FLAC file.
use crate::{
    flac_blocks::{
        block_bytes, visit_comments, Block, FlacBlocks, CUESHEET, MAX_BLOCK_BYTES, VORBIS_COMMENT,
    },
    guarded_audio::{LocalAudio, Stamp},
};
use std::{fs, io, path::Path};

const KEYS: [&str; 4] = [
    "REPLAYGAIN_TRACK_GAIN",
    "REPLAYGAIN_TRACK_PEAK",
    "REPLAYGAIN_ALBUM_GAIN",
    "REPLAYGAIN_ALBUM_PEAK",
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReplayGainValue {
    pub gain_db: f64,
    pub peak: f64,
}

impl ReplayGainValue {
    fn validate(self) -> io::Result<()> {
        if !self.gain_db.is_finite() || !self.peak.is_finite() || self.peak < 0.0 {
            return Err(invalid(
                "ReplayGain requires a finite gain and nonnegative finite peak",
            ));
        }
        Ok(())
    }
}

/// Capture from the actual open FLAC descriptor used by the analysis, not a
/// separate path lookup. Preview then verifies this stamp on its own held file.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct FlacSourceStamp(Stamp);

impl FlacSourceStamp {
    pub fn from_open_metadata(metadata: &fs::Metadata) -> io::Result<Self> {
        if !metadata.is_file() {
            return Err(invalid(
                "ReplayGain analysis stamp requires an open regular file",
            ));
        }
        Ok(Self(Stamp::from(metadata)))
    }
}

/// Physical presence, irrespective of case, duplicate fields, or value validity.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FlacReplayGainPresence {
    pub track_gain: bool,
    pub track_peak: bool,
    pub album_gain: bool,
    pub album_peak: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FlacReplayGainInspection {
    /// Bind any later removal or analysis to this source, not just its path.
    pub source: FlacSourceStamp,
    pub fields: FlacReplayGainPresence,
}

/// Decide which raw ReplayGain fields are present without parsing their values
/// or requiring the source to be writable. No generic tag fallback is used.
pub fn inspect(path: &Path) -> io::Result<FlacReplayGainInspection> {
    let Snapshot {
        source,
        blocks,
        comment,
    } = Snapshot::read(path, None)?;
    let mut seen = [false; 4];
    if let Some(block) = comment {
        visit_comments(blocks.body(block), |field| {
            if let Some(index) = replaygain_key(field)? {
                seen[index] = true;
            }
            Ok(())
        })?;
    }
    let [track_gain, track_peak, album_gain, album_peak] = seen;
    Ok(FlacReplayGainInspection {
        source: FlacSourceStamp(source.stamp()),
        fields: FlacReplayGainPresence {
            track_gain,
            track_peak,
            album_gain,
            album_peak,
        },
    })
}

pub struct FlacReplayGainPlan {
    source: LocalAudio,
    original: Vec<u8>,
    replacement: Option<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlacReplayGainCommit {
    Written,
    Unchanged,
}

impl FlacReplayGainPlan {
    pub fn would_write(&self) -> bool {
        self.replacement.is_some()
    }

    /// Recheck an entire reviewed batch before staging or replacing any file.
    pub fn verify_current(&mut self) -> io::Result<()> {
        self.source.ensure_writable()?;
        self.source.verify_metadata(&self.original)
    }

    /// Total metadata held by this preview, excluding media payload.
    pub fn retained_metadata_bytes(&self) -> usize {
        self.original.len() + self.replacement.as_ref().map_or(0, Vec::len)
    }

    /// Call only after explicit file-write approval.
    pub fn commit_checked(
        mut self,
        recheck: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<FlacReplayGainCommit> {
        if self.replacement.is_none() {
            recheck()?;
            self.source.verify_metadata(&self.original)?;
            return Ok(FlacReplayGainCommit::Unchanged);
        }
        self.commit_guarded(recheck)
    }

    /// Like commit_checked, but holds the scope guard returned by the caller
    /// from the final recheck through rename. Not an atomic compare-and-swap
    /// against external writers.
    pub fn commit_guarded<G>(
        mut self,
        recheck: impl FnOnce() -> io::Result<G>,
    ) -> io::Result<FlacReplayGainCommit> {
        if let Some(replacement) = self.replacement.take() {
            self.source
                .replace_metadata_checked(&self.original, &replacement, recheck)?;
            Ok(FlacReplayGainCommit::Written)
        } else {
            // No publication. Avoid verifying the metadata under the lock.
            self.verify_current()?;
            let _authorization = recheck()?;
            Ok(FlacReplayGainCommit::Unchanged)
        }
    }
}

/// Open only this exact native local FLAC, with no symlink or hard-link
/// targets. Rewrite only requested ReplayGain comments; preserve the existing
/// vendor, unrelated raw comment bytes, metadata blocks and audio frames.
/// Album values absent from the request are not cleared.
pub fn prepare(
    path: &Path,
    analyzed: FlacSourceStamp,
    track: ReplayGainValue,
    album: Option<ReplayGainValue>,
) -> io::Result<FlacReplayGainPlan> {
    prepare_write(path, analyzed, track, album, false)
}

/// Prepare track-only output for Scan If Not Scanned. Any physical TRACK_GAIN
/// field, including an empty or malformed value, prevents this edit. This
/// authority forbids replacing one even if the caller did not inspect first.
/// Album fields, with or without values, are left byte-for-byte intact.
pub fn prepare_if_track_gain_absent(
    path: &Path,
    analyzed: FlacSourceStamp,
    track: ReplayGainValue,
) -> io::Result<FlacReplayGainPlan> {
    prepare_write(path, analyzed, track, None, true)
}

/// Preview removing only the four standard ReplayGain fields (all physical
/// copies), for the exact previously inspected local source. Missing fields
/// are a no-op; in particular, no empty comment block is added.
pub fn prepare_remove(path: &Path, inspected: FlacSourceStamp) -> io::Result<FlacReplayGainPlan> {
    prepare_patch(path, inspected, Patch::Remove)
}

#[derive(Clone, Copy)]
enum Patch {
    Write {
        track: ReplayGainValue,
        album: Option<ReplayGainValue>,
        only_if_track_gain_absent: bool,
    },
    Remove,
}

fn prepare_write(
    path: &Path,
    analyzed: FlacSourceStamp,
    track: ReplayGainValue,
    album: Option<ReplayGainValue>,
    only_if_track_gain_absent: bool,
) -> io::Result<FlacReplayGainPlan> {
    track.validate()?;
    if let Some(album) = album {
        album.validate()?;
    }
    prepare_patch(
        path,
        analyzed,
        Patch::Write {
            track,
            album,
            only_if_track_gain_absent,
        },
    )
}

fn prepare_patch(
    path: &Path,
    stamp: FlacSourceStamp,
    patch: Patch,
) -> io::Result<FlacReplayGainPlan> {
    let Snapshot {
        source,
        blocks,
        comment,
    } = Snapshot::read(path, Some(stamp))?;
    let old = comment.map(|block| blocks.body(block));
    let replacement = if old.is_none() && matches!(patch, Patch::Remove) {
        None
    } else {
        let body = patch_comments(old, patch)?;
        if old == Some(body.as_slice()) {
            None
        } else if let Some(block) = comment {
            Some(blocks.splice(block, &block_bytes(VORBIS_COMMENT, block.last, body)?)?)
        } else {
            Some(blocks.add(block_bytes(VORBIS_COMMENT, false, body)?)?)
        }
    };
    Ok(FlacReplayGainPlan {
        source,
        original: blocks.bytes,
        replacement,
    })
}

struct Snapshot {
    source: LocalAudio,
    blocks: FlacBlocks,
    comment: Option<Block>,
}

impl Snapshot {
    fn read(path: &Path, expected: Option<FlacSourceStamp>) -> io::Result<Self> {
        if !path.is_absolute()
            || !path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("flac"))
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "ReplayGain requires a whole local FLAC",
            ));
        }
        let mut source = LocalAudio::open(path)?;
        if expected.is_some_and(|stamp| stamp.0 != source.stamp()) {
            return Err(io::Error::other(
                "FLAC source changed after ReplayGain inspection or analysis",
            ));
        }
        if expected.is_some() {
            source.ensure_writable()?;
        }
        let len = source.len();
        let blocks = FlacBlocks::read(&mut source.file, len)?;
        source.verify_metadata(&blocks.bytes)?;

        if blocks.blocks.iter().any(|block| block.kind == CUESHEET) {
            return Err(shared_cue());
        }
        let mut comments = blocks
            .blocks
            .iter()
            .copied()
            .filter(|block| block.kind == VORBIS_COMMENT);
        let comment = comments.next();
        if comments.next().is_some() {
            return Err(invalid(
                "multiple FLAC comment blocks make ReplayGain destination ambiguous",
            ));
        }
        Ok(Self {
            source,
            blocks,
            comment,
        })
    }
}

fn shared_cue() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "FLAC contains a shared embedded CUE",
    )
}

fn replaygain_key(field: &[u8]) -> io::Result<Option<usize>> {
    // For safety, a recognizable key with no separator also occupies the slot.
    let name = field
        .iter()
        .position(|&byte| byte == b'=')
        .map_or(field, |at| &field[..at]);
    if [b"CUESHEET".as_slice(), b"CUE_SHEET"]
        .iter()
        .any(|key| name.eq_ignore_ascii_case(key))
    {
        return Err(shared_cue());
    }
    Ok(KEYS
        .iter()
        .position(|key| name.eq_ignore_ascii_case(key.as_bytes())))
}

fn patch_comments(old: Option<&[u8]>, patch: Patch) -> io::Result<Vec<u8>> {
    let desired = match patch {
        Patch::Write { track, album, .. } => [
            Some(format!("{}={:+.2} dB", KEYS[0], track.gain_db)),
            Some(format!("{}={:.8}", KEYS[1], track.peak)),
            album.map(|value| format!("{}={:+.2} dB", KEYS[2], value.gain_db)),
            album.map(|value| format!("{}={:.8}", KEYS[3], value.peak)),
        ],
        Patch::Remove => [None, None, None, None],
    };
    let mut written = [false; 4];
    let mut comments = Vec::new();
    let mut count = 0u32;
    let mut write = |value: &[u8]| -> io::Result<()> {
        if comments.len() + 4 + value.len() > MAX_BLOCK_BYTES {
            return Err(invalid(
                "ReplayGain comments would exceed the FLAC metadata-block limit",
            ));
        }
        comments.extend_from_slice(&(value.len() as u32).to_le_bytes());
        comments.extend_from_slice(value);
        count += 1;
        Ok(())
    };
    let vendor = if let Some(old) = old {
        visit_comments(old, |field| {
            if let Some(idx) = replaygain_key(field)? {
                if matches!(patch, Patch::Remove) {
                    return Ok(());
                }
                if idx == 0
                    && matches!(
                        patch,
                        Patch::Write {
                            only_if_track_gain_absent: true,
                            ..
                        }
                    )
                {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "FLAC already contains a ReplayGain track gain field",
                    ));
                }
                if let Some(value) = &desired[idx] {
                    if !written[idx] {
                        write(value.as_bytes())?;
                        written[idx] = true;
                    }
                    return Ok(());
                }
            }
            write(field)
        })?
    } else {
        b"DeaDBeeF"
    };
    for (done, field) in written.into_iter().zip(desired) {
        if let (false, Some(value)) = (done, field) {
            write(value.as_bytes())?;
        }
    }
    let size = 8 + vendor.len() + comments.len();
    if size > MAX_BLOCK_BYTES {
        return Err(invalid(
            "ReplayGain comments would exceed the FLAC metadata-block limit",
        ));
    }
    let mut result = Vec::with_capacity(size);
    result.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    result.extend_from_slice(vendor);
    result.extend_from_slice(&count.to_le_bytes());
    result.extend(comments);
    Ok(result)
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

    const VENDOR: &[u8] = b"Original FLAC vendor";
    const AUDIO: &[u8] = b"generated audio fixture bytes after metadata";
    const TRACK: ReplayGainValue = ReplayGainValue {
        gain_db: -5.25,
        peak: 0.8125,
    };
    const ALBUM: ReplayGainValue = ReplayGainValue {
        gain_db: -3.0,
        peak: 0.95,
    };

    fn comments(fields: &[&[u8]]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&(VENDOR.len() as u32).to_le_bytes());
        body.extend_from_slice(VENDOR);
        body.extend_from_slice(&(fields.len() as u32).to_le_bytes());
        for field in fields {
            body.extend_from_slice(&(field.len() as u32).to_le_bytes());
            body.extend_from_slice(field);
        }
        body
    }

    fn fixture(blocks: &[(u8, Vec<u8>)]) -> Vec<u8> {
        let mut bytes = b"fLaC".to_vec();
        bytes.extend(
            block_bytes(
                crate::flac_blocks::STREAMINFO,
                blocks.is_empty(),
                vec![0; 34],
            )
            .unwrap(),
        );
        for (index, (id, body)) in blocks.iter().enumerate() {
            bytes.extend(block_bytes(*id, index + 1 == blocks.len(), body.clone()).unwrap());
        }
        bytes.extend_from_slice(AUDIO);
        bytes
    }

    fn observed(path: &Path) -> io::Result<FlacSourceStamp> {
        FlacSourceStamp::from_open_metadata(&fs::File::open(path)?.metadata()?)
    }

    #[test]
    fn only_requested_replaygain_comments_change_and_noop_keeps_inode() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sample.flac");
        let other = b"X-UNRELATED=raw\xff data";
        let picture = (crate::flac_blocks::PICTURE, vec![0, 0, 0, 4, 7, 9]);
        let padding = (1, vec![0, 0, 0, 0, 0]);
        let original = fixture(&[
            (
                VORBIS_COMMENT,
                comments(&[
                    b"TITLE=Track",
                    b"replaygain_track_gain=old",
                    other,
                    b"REPLAYGAIN_TRACK_GAIN=another old",
                    b"REPLAYGAIN_ALBUM_GAIN=-8.01 dB",
                    b"REPLAYGAIN_ALBUM_PEAK=1.01",
                ]),
            ),
            picture.clone(),
            padding.clone(),
        ]);
        fs::write(&path, &original)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640))?;
        let stamp = observed(&path)?;
        let original_id = fs::metadata(&path)?.ino();
        let plan = prepare(&path, stamp, TRACK, None)?;
        assert!(plan.would_write());
        assert_eq!(fs::read(&path)?, original);
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        assert_eq!(
            plan.commit_checked(|| Ok(()))?,
            FlacReplayGainCommit::Written
        );
        let expected = fixture(&[
            (
                VORBIS_COMMENT,
                comments(&[
                    b"TITLE=Track",
                    b"REPLAYGAIN_TRACK_GAIN=-5.25 dB",
                    other,
                    b"REPLAYGAIN_ALBUM_GAIN=-8.01 dB",
                    b"REPLAYGAIN_ALBUM_PEAK=1.01",
                    b"REPLAYGAIN_TRACK_PEAK=0.81250000",
                ]),
            ),
            picture.clone(),
            padding.clone(),
        ]);
        assert_eq!(fs::read(&path)?, expected);
        assert_eq!(fs::metadata(&path)?.mode() & 0o777, 0o640);
        let replaced_id = fs::metadata(&path)?.ino();
        assert_ne!(replaced_id, original_id);
        let noop = prepare(&path, observed(&path)?, TRACK, None)?;
        assert!(!noop.would_write());
        assert_eq!(
            noop.commit_checked(|| Ok(()))?,
            FlacReplayGainCommit::Unchanged
        );
        assert_eq!(fs::metadata(&path)?.ino(), replaced_id);
        assert!(prepare(&path, stamp, TRACK, None).is_err());

        let selected_album = prepare(&path, observed(&path)?, TRACK, Some(ALBUM))?;
        assert_eq!(
            selected_album.commit_checked(|| Ok(()))?,
            FlacReplayGainCommit::Written
        );
        assert_eq!(
            fs::read(&path)?,
            fixture(&[
                (
                    VORBIS_COMMENT,
                    comments(&[
                        b"TITLE=Track",
                        b"REPLAYGAIN_TRACK_GAIN=-5.25 dB",
                        other,
                        b"REPLAYGAIN_ALBUM_GAIN=-3.00 dB",
                        b"REPLAYGAIN_ALBUM_PEAK=0.95000000",
                        b"REPLAYGAIN_TRACK_PEAK=0.81250000",
                    ])
                ),
                picture,
                padding,
            ])
        );
        Ok(())
    }

    #[test]
    fn remove_preserves_raw_non_replaygain_fields_and_noop_keeps_inode() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("remove.flac");
        let picture = (crate::flac_blocks::PICTURE, vec![0, 0, 0, 4, 7, 9]);
        let padding = (1, vec![0; 17]);
        let opaque = b"X-OTHER=preserve \xff raw";
        let original = fixture(&[
            picture.clone(),
            (
                VORBIS_COMMENT,
                comments(&[
                    b"TITLE=Test",
                    b"rePlaYGaIN_track_gAIn",
                    b"REPLAYGAIN_TRACK_GAIN=",
                    b"ReplayGain_Track_Peak=no number",
                    opaque,
                    b"REPLAYGAIN_REFERENCE_LOUDNESS=89 dB",
                    b"replaygain_album_gain=-7.00 dB",
                    b"REPLAYGAIN_ALBUM_PEAK=1.015",
                    b"REPLAYGAIN_TRACK_GAIN_EXTRA=leave this alone",
                ]),
            ),
            padding.clone(),
        ]);
        fs::write(&path, &original)?;
        let inspected = inspect(&path)?;
        assert_eq!(
            inspected.fields,
            FlacReplayGainPresence {
                track_gain: true,
                track_peak: true,
                album_gain: true,
                album_peak: true,
            }
        );
        let before = fs::metadata(&path)?.ino();
        let refused = prepare_remove(&path, inspected.source)?
            .commit_guarded(|| Err::<(), _>(io::Error::other("selection changed")));
        assert!(refused.is_err());
        assert_eq!(fs::metadata(&path)?.ino(), before);
        assert_eq!(fs::read(&path)?, original);
        let plan = prepare_remove(&path, inspected.source)?;
        assert!(plan.would_write());
        assert_eq!(fs::read(&path)?, original);
        assert_eq!(
            plan.commit_guarded(|| Ok(()))?,
            FlacReplayGainCommit::Written
        );
        let expected = fixture(&[
            picture,
            (
                VORBIS_COMMENT,
                comments(&[
                    b"TITLE=Test",
                    opaque,
                    b"REPLAYGAIN_REFERENCE_LOUDNESS=89 dB",
                    b"REPLAYGAIN_TRACK_GAIN_EXTRA=leave this alone",
                ]),
            ),
            padding,
        ]);
        assert_eq!(fs::read(&path)?, expected);
        assert!(prepare_remove(&path, inspected.source).is_err());
        assert_eq!(inspect(&path)?.fields, FlacReplayGainPresence::default());
        for no_gain in [expected, fixture(&[])] {
            fs::write(&path, &no_gain)?;
            let inode = fs::metadata(&path)?.ino();
            let mut noop = prepare_remove(&path, inspect(&path)?.source)?;
            assert!(!noop.would_write());
            noop.verify_current()?;
            let mut authorized = false;
            assert_eq!(
                noop.commit_guarded(|| {
                    authorized = true;
                    Ok(())
                })?,
                FlacReplayGainCommit::Unchanged
            );
            assert!(authorized);
            assert_eq!(fs::metadata(&path)?.ino(), inode);
            assert_eq!(fs::read(&path)?, no_gain);
        }
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn conditional_track_gain_is_based_on_raw_presence_and_the_exact_snapshot() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("conditional.flac");
        let album_only = [
            b"TITLE=Album only".as_slice(),
            b"replaygain_album_gain=-1.000 dB",
            b"REPLAYGAIN_ALBUM_PEAK=0.87500",
        ];
        let original = fixture(&[(VORBIS_COMMENT, comments(&album_only))]);
        fs::write(&path, &original)?;
        let missing = inspect(&path)?;
        assert_eq!(
            missing.fields,
            FlacReplayGainPresence {
                track_gain: false,
                track_peak: false,
                album_gain: true,
                album_peak: true,
            }
        );
        let plan = prepare_if_track_gain_absent(&path, missing.source, TRACK)?;
        assert_eq!(fs::read(&path)?, original);
        assert_eq!(
            plan.commit_guarded(|| Ok(()))?,
            FlacReplayGainCommit::Written
        );
        let after = fixture(&[(
            VORBIS_COMMENT,
            comments(&[
                album_only[0],
                album_only[1],
                album_only[2],
                b"REPLAYGAIN_TRACK_GAIN=-5.25 dB",
                b"REPLAYGAIN_TRACK_PEAK=0.81250000",
            ]),
        )]);
        assert_eq!(fs::read(&path)?, after);
        let inode = fs::metadata(&path)?.ino();
        let already = prepare_if_track_gain_absent(&path, inspect(&path)?.source, TRACK)
            .err()
            .unwrap();
        assert_eq!(already.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::metadata(&path)?.ino(), inode);

        for existing in [
            b"rEpLaYgAiN_tRaCk_GaIn".as_slice(),
            b"ReplayGain_Track_Gain=",
            b"replaygain_track_gain=not a number",
        ] {
            fs::write(&path, &original)?;
            let before = inspect(&path)?;
            let planned = prepare_if_track_gain_absent(&path, before.source, TRACK)?;
            let newer = fixture(&[(
                VORBIS_COMMENT,
                comments(&[album_only[0], album_only[1], album_only[2], existing]),
            )]);
            // An independent editor adds a tag after the analysis was prepared.
            // Neither the already built plan nor reusing its analysis may write.
            fs::write(&path, &newer)?;
            assert!(planned.commit_guarded(|| Ok(())).is_err());
            assert!(prepare_if_track_gain_absent(&path, before.source, TRACK).is_err());
            let current = inspect(&path)?;
            assert!(current.fields.track_gain);
            let already = prepare_if_track_gain_absent(&path, current.source, TRACK)
                .err()
                .unwrap();
            assert_eq!(already.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read(&path)?, newer);
        }
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn unsafe_or_stale_flac_targets_and_failed_final_check_do_not_publish() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sample.flac");
        for bytes in [
            fixture(&[(CUESHEET, vec![0; 15])]),
            fixture(&[(VORBIS_COMMENT, comments(&[b"CUESHEET=FILE some.flac WAVE"]))]),
            fixture(&[
                (VORBIS_COMMENT, comments(&[])),
                (VORBIS_COMMENT, comments(&[])),
            ]),
        ] {
            fs::write(&path, &bytes)?;
            assert!(prepare(&path, observed(&path)?, TRACK, None).is_err());
            assert_eq!(fs::read(&path)?, bytes);
        }
        let original = fixture(&[]);
        fs::write(&path, &original)?;
        let stamp = observed(&path)?;
        let alias = dir.path().join("symlink.flac");
        symlink(&path, &alias)?;
        assert!(prepare(&alias, stamp, TRACK, None).is_err());
        let link = dir.path().join("hardlink.flac");
        fs::hard_link(&path, &link)?;
        assert!(prepare(&path, observed(&path)?, TRACK, None).is_err());
        fs::remove_file(link)?;

        let preview = prepare(&path, observed(&path)?, TRACK, None)?;
        let changed =
            preview.commit_checked(|| Err(io::Error::other("stale simulated playlist binding")));
        assert!(changed.is_err());
        assert_eq!(fs::read(&path)?, original);

        let preview = prepare(&path, observed(&path)?, TRACK, None)?;
        let newer = fixture(&[(VORBIS_COMMENT, comments(&[b"TITLE=Concurrent update"]))]);
        assert!(preview.commit_checked(|| fs::write(&path, &newer)).is_err());
        assert_eq!(fs::read(&path)?, newer);
        assert_eq!(fs::read_dir(dir.path())?.count(), 2); // Media and the test symlink.
        let preview = prepare(&path, observed(&path)?, TRACK, None)?;
        let replacement = dir.path().join("identical.flac");
        fs::write(&replacement, &newer)?;
        fs::rename(replacement, &path)?;
        assert!(preview.commit_checked(|| Ok(())).is_err());
        assert_eq!(fs::read(&path)?, newer);
        Ok(())
    }
}
