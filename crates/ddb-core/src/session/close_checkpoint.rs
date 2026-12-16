//! Immutable session image and exact in-process witness. Does not freeze
//! producers and does not itself give the UI permission to close.
use super::*;

#[derive(Debug)]
pub struct SessionCheckpointStale;

impl std::fmt::Display for SessionCheckpointStale {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("playback session changed while preparing the checkpoint")
    }
}

impl std::error::Error for SessionCheckpointStale {}

pub(super) struct SessionCapture {
    tabs: BTreeMap<PlaylistId, Tab>,
    active: PlaylistId,
    queue: VecDeque<EntryId>,
    playhead: Playhead,
    resume: Option<ResumePosition>,
    seek: Option<(u64, u64)>,
    shuffle: ShuffleMode,
    repeat: LoopMode,
    all_tabs: bool,
    recent: VecDeque<HistoryEntry>,
}

impl SessionCapture {
    pub(super) fn capture(state: &State) -> Self {
        Self {
            tabs: state.tabs.clone(),
            active: state.active,
            queue: state.queue.clone(),
            playhead: state.playhead,
            resume: state.resume,
            seek: state.latest_seek,
            shuffle: state.shuffle,
            repeat: state.loop_mode,
            all_tabs: state.all_tabs,
            recent: state.recent.clone(),
        }
    }

    fn check<'a>(&self, player: &'a Player) -> io::Result<MutexGuard<'a, State>> {
        // Never wait behind another writer after the filesystem check.
        // Busy means this final admission must be retried from a new image.
        let state = match player.state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::WouldBlock) => return Err(io::Error::other(SessionCheckpointStale)),
            Err(TryLockError::Poisoned(err)) => err.into_inner(),
        };
        if !state.closed && self.matches(&state) {
            Ok(state)
        } else {
            Err(io::Error::other(SessionCheckpointStale))
        }
    }

    fn matches(&self, state: &State) -> bool {
        // Natural position progress does not change the save intent. A true
        // transport transition, accepted seek, readiness or EOF is different.
        self.active == state.active
            && self.queue == state.queue
            && self.shuffle == state.shuffle
            && self.repeat == state.loop_mode
            && self.all_tabs == state.all_tabs
            && self.playhead.linear_gain.to_bits() == state.playhead.linear_gain.to_bits()
            && self.playhead.epoch == state.playhead.epoch
            && self.playhead.entry == state.playhead.entry
            && self.playhead.status == state.playhead.status
            && self.playhead.rate_hz == state.playhead.rate_hz
            && self.playhead.length_frames == state.playhead.length_frames
            && (self.playhead.position_frames == state.playhead.position_frames
                || (self.playhead.status == PlaybackStatus::Playing
                    && self.playhead.position_frames < state.playhead.position_frames))
            && self.seek == state.latest_seek
            && self.resume.map(resume_fields) == state.resume.map(resume_fields)
            && self.recent.len() == state.recent.len()
            && self.recent.iter().zip(&state.recent).all(|(a, b)| {
                a.timestamp == b.timestamp
                    && a.entry.id == b.entry.id
                    && Arc::ptr_eq(&a.entry.track, &b.entry.track)
            })
            && self.tabs.len() == state.tabs.len()
            && self
                .tabs
                .iter()
                .zip(&state.tabs)
                .all(|((id, a), (other_id, b))| id == other_id && same_tab(a, b))
    }

    pub(super) fn encode(&self) -> io::Result<Session> {
        let tabs = self
            .tabs
            .values()
            .map(|tab| -> io::Result<SaveTab> {
                let rows: Vec<_> = tab
                    .data
                    .entries
                    .iter()
                    .map(|row| (*row.track).clone())
                    .collect();
                Ok(SaveTab {
                    id: tab.data.id.0,
                    name: tab.data.title.clone(),
                    ids: tab.data.entries.iter().map(|row| row.id.0).collect(),
                    tracks: pack_tracks(&rows)?,
                    selected: tab.data.selected.iter().map(|id| id.0).collect(),
                    viewport: tab.checked_viewport().map(|viewport| SaveViewport {
                        anchor: viewport.anchor.0,
                        row_offset_per_mille: viewport.row_offset_per_mille,
                    }),
                    manual: tab.manual.iter().map(|id| id.0).collect(),
                    locked: tab.locked,
                    duplicate_filter: tab.duplicate_filter,
                    sort: tab.sort.as_ref().map(|s| (s.raw.clone(), s.ascending)),
                    smart: tab.smart.as_ref().map(|smart| smart.definition.clone()),
                    origin: tab.origin.as_ref().map(|origin| SaveOrigin {
                        path: origin.path.clone(),
                        entries: origin.signature.iter().map(Key::from).collect(),
                        tags_dirty: origin.tags_dirty,
                        file_version: origin.file_version.clone(),
                    }),
                })
            })
            .collect::<io::Result<_>>()?;
        let history = self
            .recent
            .iter()
            .map(|entry| -> io::Result<_> {
                let at = entry
                    .timestamp
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                Ok((
                    entry.entry.id.0,
                    at,
                    pack_tracks(std::slice::from_ref(&entry.entry.track))?,
                ))
            })
            .collect::<io::Result<_>>()?;
        let current = self
            .playhead
            .entry
            .map(|entry| ResumePosition {
                entry,
                position_frames: self.playhead.position_frames,
                length_frames: self.playhead.length_frames,
                rate_hz: self.playhead.rate_hz,
                paused: self.playhead.status == PlaybackStatus::Paused,
            })
            .or(self.resume);
        Ok(Session {
            version: 1,
            active: self.active.0,
            queue: self.queue.iter().map(|id| id.0).collect(),
            tabs,
            current: current.map(|saved| (saved.entry.0, saved.position_frames)),
            current_playback: current.map(|saved| PlaybackHint {
                rate_hz: saved.rate_hz,
                length_frames: saved.length_frames,
                paused: saved.paused,
            }),
            gain: self.playhead.linear_gain,
            shuffle: self.shuffle as u8,
            repeat: self.repeat as u8,
            all_tabs: self.all_tabs,
            history,
        })
    }
}

fn resume_fields(resume: ResumePosition) -> (EntryId, u64, Option<u64>, u32, bool) {
    (
        resume.entry,
        resume.position_frames,
        resume.length_frames,
        resume.rate_hz,
        resume.paused,
    )
}

fn same_tab(a: &Tab, b: &Tab) -> bool {
    a.data.revision == b.data.revision
        && a.data.title == b.data.title
        && Arc::ptr_eq(&a.data.entries, &b.data.entries)
        && Arc::ptr_eq(&a.data.selected, &b.data.selected)
        && a.viewport == b.viewport
        && a.manual == b.manual
        && a.locked == b.locked
        && a.duplicate_filter == b.duplicate_filter
        && a.sort.as_ref().map(|sort| (&sort.raw, sort.ascending))
            == b.sort.as_ref().map(|sort| (&sort.raw, sort.ascending))
        && a.smart.as_ref().map(|smart| &smart.definition)
            == b.smart.as_ref().map(|smart| &smart.definition)
        && match (&a.origin, &b.origin) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                // Save installs a fresh path/signature/version binding.
                // Tag refresh may dirty a baseline without rebinding.
                Arc::ptr_eq(&a.binding, &b.binding) && a.tags_dirty == b.tags_dirty
            }
            _ => false,
        }
}

impl Player {
    /// A successful write proves the exact Core checkpoint at publication,
    /// not that future producer mutations or outside filesystem writes stopped.
    #[cfg(target_os = "linux")]
    pub fn save_existing_session_checked(&self, slot: &ExistingSessionSlot) -> io::Result<()> {
        let capture = SessionCapture::capture(&self.lock());
        let session = capture.encode()?;
        slot.replace_checked(
            |file| stream_session_json(file, &session, SESSION_LIMIT),
            || capture.check(self),
        )
    }

    #[cfg(target_os = "linux")]
    pub fn save_fresh_session_checked(&self, slot: &FreshSessionSlot) -> io::Result<()> {
        let capture = SessionCapture::capture(&self.lock());
        let session = capture.encode()?;
        slot.create_checked(
            |file| stream_session_json(file, &session, SESSION_LIMIT),
            || capture.check(self),
        )
    }

    #[cfg(not(target_os = "linux"))]
    pub fn save_session_checked(&self, path: &Path) -> io::Result<()> {
        let capture = SessionCapture::capture(&self.lock());
        let session = capture.encode()?;
        write_atomic_checked(
            path,
            |file| stream_session_json(file, &session, SESSION_LIMIT),
            || capture.check(self),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insert(player: &Player) -> io::Result<(PlaylistId, EntryId)> {
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![ddb_playlist::uri_track("/fixture/exact.flac")],
        })?;
        Ok((tab, player.snapshot().tabs[0].entries[0].id))
    }

    #[test]
    fn playing_clock_progress_is_not_stale_but_an_explicit_same_epoch_seek_is() -> io::Result<()> {
        let player = Player::new();
        let (_, id) = insert(&player)?;
        player.apply(Command::PlayEntry(id))?;
        let epoch = player.snapshot().playhead.epoch;
        assert!(player.report_ready(epoch, 44_100, Some(99_999), true));
        assert!(player.report_position(epoch, 100));
        let checkpoint = SessionCapture::capture(&player.lock());
        assert!(player.report_position(epoch, 550));
        assert!(checkpoint.check(&player).is_ok());
        assert_eq!(checkpoint.encode()?.current, Some((id.0, 100)));
        player.apply(Command::Seek {
            epoch,
            target: SeekTarget::AbsoluteFrames(600),
        })?;
        assert_eq!(player.snapshot().playhead.epoch, epoch);
        assert!(matches!(
            checkpoint.check(&player),
            Err(err) if err.get_ref().is_some_and(|source| source.is::<SessionCheckpointStale>())
        ));
        Ok(())
    }

    #[test]
    fn viewport_change_is_not_hidden_by_unchanged_playlist_revision() -> io::Result<()> {
        let player = Player::new();
        let (tab, id) = insert(&player)?;
        let before = SessionCapture::capture(&player.lock());
        {
            let mut state = player.lock();
            let target = state.tabs.get_mut(&tab).unwrap();
            target.viewport = Some(PlaylistViewport {
                anchor: id,
                row_offset_per_mille: 47,
            });
        }
        assert!(before.check(&player).is_err());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn edit_during_staging_refuses_publication_and_keeps_original_file() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("session.json");
        Player::new().save_session(&path)?;
        let bytes = fs::read(&path)?;
        let (player, slot) = Player::load_existing_session_guarded(&path)?;
        let capture = SessionCapture::capture(&player.lock());
        let session = capture.encode()?;
        let result = slot.replace_checked(
            |file| {
                stream_session_json(file, &session, SESSION_LIMIT)?;
                insert(&player)?;
                Ok(())
            },
            || capture.check(&player),
        );
        assert!(matches!(
            result,
            Err(err) if err.get_ref().is_some_and(|source| source.is::<SessionCheckpointStale>())
        ));
        assert_eq!(fs::read(path)?, bytes);
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }
}
