//! One worker-owned A–B prefetch. The playback thread only polls and installs
//! a completed cache; it never waits for file I/O or a decoder read.
use ddb_audio::{Playback, PreparedPcmRepeat};
use ddb_core::CueSourceStamp;
use ddb_plugin_api::{EntryId, Track};
use std::{
    io,
    sync::{mpsc, Arc},
    thread,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Armed {
    pub epoch: u64,
    pub entry: EntryId,
    pub start: u64,
    pub end: u64,
}

pub(crate) struct Prefetch {
    pub candidate: Armed,
    track: Arc<Track>,
    result: mpsc::Receiver<io::Result<Option<PreparedPcmRepeat>>>,
}

impl Prefetch {
    /// Keep at most one outstanding job per playback owner. A superseded
    /// preparation is harvested and discarded, not replaced with more threads.
    pub(crate) fn start(
        epoch: u64,
        entry: EntryId,
        track: &Arc<Track>,
        expected: &std::fs::Metadata,
        relative_a: u64,
        relative_b: u64,
    ) -> io::Result<Option<Self>> {
        let base = track.key.range.start;
        let (Some(start), Some(end)) = (base.checked_add(relative_a), base.checked_add(relative_b))
        else {
            return Ok(None);
        };
        if start >= end || track.key.range.end.is_some_and(|limit| end > limit) {
            return Ok(None);
        }
        let Ok(path) = ddb_vfs::local_path(&track.key.uri) else {
            return Ok(None);
        };
        let stamp = CueSourceStamp::from_open_metadata(expected)?;
        let (send, result) = mpsc::sync_channel(1);
        let selected = track.clone();
        thread::Builder::new()
            .name("prepare-pcm-repeat".into())
            .spawn(move || {
                let prepared = (|| {
                    let (mut decoder, seekable, metadata) =
                        super::open_with_metadata(&selected, true)?;
                    if !seekable
                        || !metadata
                            .as_ref()
                            .and_then(|value| CueSourceStamp::from_open_metadata(value).ok())
                            .is_some_and(|actual| actual == stamp)
                    {
                        return Ok(None);
                    }
                    let prepared = PreparedPcmRepeat::prepare(decoder.as_mut(), start, end)?;
                    if CueSourceStamp::from_open_metadata(&std::fs::metadata(&path)?)? != stamp {
                        return Ok(None);
                    }
                    Ok(prepared)
                })();
                let _ = send.try_send(prepared);
            })?;
        Ok(Some(Self {
            candidate: Armed {
                epoch,
                entry,
                start,
                end,
            },
            track: track.clone(),
            result,
        }))
    }

    /// None means not ready. Some(false) covers a stale/unsupported cache.
    pub(crate) fn poll_install(
        &self,
        audio: &mut Playback,
        expected: Option<(Armed, &Arc<Track>)>,
    ) -> Option<io::Result<bool>> {
        match self.result.try_recv() {
            Ok(result) => Some(result.map(|prepared| {
                expected.is_some_and(|(candidate, track)| {
                    candidate == self.candidate && Arc::ptr_eq(track, &self.track)
                }) && prepared.is_some_and(|cache| audio.install_pcm_repeat_ab(cache))
            })),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Ok(false)),
        }
    }
}
