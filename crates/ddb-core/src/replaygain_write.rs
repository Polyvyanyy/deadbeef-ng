//! Bridge verified whole-FLAC analysis results to explicit tag writes.
use super::*;
use ddb_plugin_api::TrackRange;
use ddb_tags::flac_replaygain::{self, FlacReplayGainPlan};
pub use ddb_tags::flac_replaygain::{FlacReplayGainCommit, FlacSourceStamp, ReplayGainValue};

/// Supply an analyzed row, with the stamp captured from its actual open
/// source. Only include an album gain when the analysis associated it with
/// this row's explicitly selected album group.
#[derive(Clone, Debug)]
pub struct AnalyzedFlacReplayGain {
    pub entry: EntryId,
    pub key: TrackKey,
    pub source: FlacSourceStamp,
    pub track_gain: ReplayGainValue,
    pub album_gain: Option<ReplayGainValue>,
}

pub struct FlacReplayGainPreview {
    entry: Entry,
    path: PathBuf,
    track_gain: ReplayGainValue,
    album_gain: Option<ReplayGainValue>,
    plan: FlacReplayGainPlan,
}

impl FlacReplayGainPreview {
    pub fn entry(&self) -> EntryId {
        self.entry.id
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn track_gain(&self) -> ReplayGainValue {
        self.track_gain
    }

    pub fn album_gain(&self) -> Option<ReplayGainValue> {
        self.album_gain
    }

    pub fn would_write(&self) -> bool {
        self.plan.would_write()
    }
}

impl Player {
    /// Prepare one exact whole local FLAC from a completed analysis; preview
    /// does not write. Embedded or external CUE tracks require the dedicated
    /// sidecar authorization path, not an edit of their FLAC image.
    pub fn preview_flac_replaygain(
        &self,
        analyzed: &AnalyzedFlacReplayGain,
    ) -> io::Result<FlacReplayGainPreview> {
        let path = local_target(&analyzed.key)?;
        let entry = {
            let state = self.lock();
            Self::ensure_open(&state)?;
            let (_, entry) = state
                .entry_matching(analyzed.entry, &analyzed.key)
                .ok_or_else(|| bad("analyzed ReplayGain entry no longer matches its source"))?;
            validate_whole(&state, &entry, &path)?;
            entry
        };
        let plan = flac_replaygain::prepare(
            &path,
            analyzed.source,
            analyzed.track_gain,
            analyzed.album_gain,
        )?;
        self.check_flac_replaygain(&entry, &path)?;
        Ok(FlacReplayGainPreview {
            entry,
            path,
            plan,
            track_gain: analyzed.track_gain,
            album_gain: analyzed.album_gain,
        })
    }

    /// Commit only after this individual preview was confirmed. The core checks
    /// the exact entry again before staging and just before replacement, without
    /// holding its lock across media I/O. This is not a multi-file transaction.
    pub fn commit_flac_replaygain(
        &self,
        preview: FlacReplayGainPreview,
    ) -> io::Result<FlacReplayGainCommit> {
        let FlacReplayGainPreview {
            entry, path, plan, ..
        } = preview;
        self.check_flac_replaygain(&entry, &path)?;
        plan.commit_checked(|| self.check_flac_replaygain(&entry, &path))
    }

    fn check_flac_replaygain(&self, expected: &Entry, path: &Path) -> io::Result<()> {
        let state = self.lock();
        Self::ensure_open(&state)?;
        let (_, entry) = state
            .entry_matching(expected.id, &expected.track.key)
            .filter(|(_, row)| Arc::ptr_eq(&row.track, &expected.track))
            .ok_or_else(|| bad("ReplayGain entry changed after preview"))?;
        validate_whole(&state, &entry, path)
    }
}

fn local_target(key: &TrackKey) -> io::Result<PathBuf> {
    let uri = &key.uri;
    let file_url_has_suffix = uri
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("file:"))
        && uri.contains(['?', '#']);
    if uri.is_empty()
        || uri.len() > 8192
        || uri.chars().any(char::is_control)
        || file_url_has_suffix
    {
        return Err(bad("invalid local ReplayGain source location"));
    }
    let path = ddb_vfs::local_path(uri)?;
    if !path.is_absolute()
        || !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("flac"))
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "ReplayGain writes require a whole local FLAC",
        ));
    }
    Ok(path)
}

fn virtual_track(track: &Track) -> bool {
    track.cue.is_some() || track.key.stream.is_some() || track.key.range != TrackRange::default()
}

fn validate_whole(state: &State, entry: &Entry, path: &Path) -> io::Result<()> {
    if virtual_track(&entry.track)
        || state.tabs.values().any(|tab| {
            tab.data.entries.iter().any(|row| {
                virtual_track(&row.track)
                    && (row.track.key.uri == entry.track.key.uri
                        || ddb_vfs::local_path(&row.track.key.uri)
                            .is_ok_and(|source| source == path))
            })
        })
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "virtual ranges and known shared images require an explicit CUE write",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_plugin_api::CueRef;
    use std::fs;

    fn flac() -> Vec<u8> {
        let mut bytes = b"fLaC\x80\0\0\x22".to_vec();
        bytes.extend([0; 34]);
        bytes.extend_from_slice(b"untouched synthetic audio frames");
        bytes
    }

    fn track_gain() -> ReplayGainValue {
        ReplayGainValue {
            gain_db: -5.25,
            peak: 0.875,
        }
    }

    fn insert(player: &Player, track: Track) -> io::Result<Entry> {
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![track],
        })?;
        Ok(player
            .snapshot()
            .tabs
            .iter()
            .find(|row| row.id == tab)
            .unwrap()
            .entries
            .last()
            .unwrap()
            .clone())
    }

    fn analyzed(entry: Entry, path: &Path) -> io::Result<AnalyzedFlacReplayGain> {
        Ok(AnalyzedFlacReplayGain {
            entry: entry.id,
            key: entry.track.key.clone(),
            source: FlacSourceStamp::from_open_metadata(&fs::File::open(path)?.metadata()?)?,
            track_gain: track_gain(),
            album_gain: None,
        })
    }

    #[test]
    fn exact_playlist_and_physical_file_are_required_at_preview_and_write() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("audio.flac");
        fs::write(&path, flac())?;
        let player = Player::new();
        let entry = insert(&player, ddb_playlist::uri_track(path.to_str().unwrap()))?;
        let mut changed = analyzed(entry.clone(), &path)?;
        changed.key.range.end = Some(9);
        assert!(player.preview_flac_replaygain(&changed).is_err());
        let analyzed = analyzed(entry.clone(), &path)?;
        let preview = player.preview_flac_replaygain(&analyzed)?;
        assert_eq!(preview.entry(), entry.id);
        assert_eq!(preview.track_gain(), track_gain());
        assert_eq!(preview.path(), &path);
        assert!(preview.would_write());
        assert_eq!(fs::read(&path)?, flac());
        assert_eq!(
            player.refresh_tags_for_entries(&[(
                entry.id,
                ddb_plugin_api::TagMap::from([(
                    "title".to_owned(),
                    vec!["Edited preview row".to_owned()]
                )]),
            )]),
            1
        );
        assert_eq!(player.snapshot().tabs[0].entries[0].track.key, analyzed.key);
        assert!(player.commit_flac_replaygain(preview).is_err());
        assert_eq!(fs::read(&path)?, flac());

        let preview = player.preview_flac_replaygain(&analyzed)?;
        let tab = player.snapshot().active.unwrap();
        player.remove_entries(tab, &[entry.id])?;
        let lookalike = insert(&player, entry.track.as_ref().clone())?;
        assert_ne!(lookalike.id, entry.id);
        assert!(player.commit_flac_replaygain(preview).is_err());
        assert_eq!(fs::read(&path)?, flac());

        let new_analysis = self::analyzed(lookalike, &path)?;
        let plan = player.preview_flac_replaygain(&new_analysis)?;
        assert_eq!(
            player.commit_flac_replaygain(plan)?,
            FlacReplayGainCommit::Written
        );
        let after = fs::read(&path)?;
        assert!(after.ends_with(b"untouched synthetic audio frames"));
        assert!(after
            .windows(b"REPLAYGAIN_TRACK_GAIN=-5.25 dB".len())
            .any(|bytes| bytes == b"REPLAYGAIN_TRACK_GAIN=-5.25 dB"));
        assert!(player.preview_flac_replaygain(&new_analysis).is_err()); // Old analyzed descriptor stamp.
        Ok(())
    }

    #[test]
    fn virtual_and_other_destinations_never_fall_back_to_whole_file_write() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("image.flac");
        let wav = dir.path().join("not-flac.wav");
        let sheet = dir.path().join("image.cue");
        for file in [&path, &wav, &sheet] {
            fs::write(file, flac())?;
        }
        let player = Player::new();
        let whole = ddb_playlist::uri_track(path.to_str().unwrap());
        let whole_row = insert(&player, whole.clone())?;
        let whole_gain = analyzed(whole_row, &path)?;
        let approved = player.preview_flac_replaygain(&whole_gain)?;

        let mut cue = whole;
        cue.key.range = TrackRange::new(0, Some(441))?;
        cue.cue = Some(CueRef {
            number: 1,
            sheet_uri: sheet.to_str().unwrap().to_owned(),
            embedded: false,
        });
        let virtual_row = insert(&player, cue)?;
        let virtual_gain = analyzed(virtual_row, &path)?;
        assert!(player.preview_flac_replaygain(&virtual_gain).is_err());
        assert!(player.preview_flac_replaygain(&whole_gain).is_err());
        assert!(player.commit_flac_replaygain(approved).is_err());
        assert_eq!(fs::read(&sheet)?, flac());
        assert_eq!(fs::read(&path)?, flac());

        let wav_row = insert(&player, ddb_playlist::uri_track(wav.to_str().unwrap()))?;
        assert!(player
            .preview_flac_replaygain(&analyzed(wav_row, &wav)?)
            .is_err());
        assert_eq!(fs::read(&wav)?, flac());
        let remote = insert(
            &player,
            ddb_playlist::uri_track("https://example.invalid/other.flac"),
        )?;
        assert!(player
            .preview_flac_replaygain(&analyzed(remote, &path)?)
            .is_err());
        Ok(())
    }
}
