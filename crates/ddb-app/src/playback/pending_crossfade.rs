//! Control-side crossfade admission. Never speculate on a radio or CUE source.
use ddb_audio::{Playback, ReplayGain};
use ddb_core::{Control, CueSourceStamp, Player};
use ddb_plugin_api::{EntryId, Format, SourceCodec, Track, TrackRange};
use std::{fs::Metadata, sync::Arc};

pub(crate) struct Transition {
    epoch: u64,
    outgoing: EntryId,
    incoming: EntryId,
    track: Arc<Track>,
    pub source: SourceInfo,
}

pub(crate) struct SourceInfo {
    pub format: Format,
    pub codec: Option<SourceCodec>,
    pub file_kbps: Option<u32>,
    pub metadata: Metadata,
    pub total: Option<u64>,
}

fn tag<'a>(track: &'a Track, name: &str) -> Option<&'a str> {
    track
        .tags
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .and_then(|(_, values)| values.first())
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
}

fn gapless_album(a: &Track, b: &Track) -> bool {
    if let (Some(a), Some(b)) = (tag(a, "musicbrainz_albumid"), tag(b, "musicbrainz_albumid")) {
        return a.eq_ignore_ascii_case(b);
    }
    let same_album = tag(a, "album")
        .zip(tag(b, "album"))
        .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b));
    fn artist(track: &Track) -> Option<&str> {
        tag(track, "albumartist")
            .or_else(|| tag(track, "album artist"))
            .or_else(|| tag(track, "artist"))
    }
    same_album
        && match (artist(a), artist(b)) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            _ => true,
        }
}

impl Transition {
    pub(crate) fn arm(
        audio: &mut Playback,
        player: &Player,
        epoch: u64,
        outgoing: EntryId,
        track: &Track,
        replaygain: Option<ReplayGain>,
    ) -> Option<Self> {
        if !audio.pcm_crossfade_enabled()
            || track.cue.is_some()
            || track.key.stream.is_some()
            || track.key.range != TrackRange::default()
            || ddb_vfs::local_path(&track.key.uri).is_err()
        {
            return None;
        }
        let next = player.continuous_next(outgoing)?;
        if next.track.cue.is_some()
            || next.track.key.stream.is_some()
            || next.track.key.range != TrackRange::default()
            || gapless_album(track, &next.track)
            || ddb_vfs::local_path(&next.track.key.uri).is_err()
        {
            return None;
        }
        let incoming = super::open_observed(&next.track, true, false).ok()?;
        if !incoming.seekable {
            return None;
        }
        let metadata = incoming.metadata?;
        let _ = CueSourceStamp::from_open_metadata(&metadata).ok()?;
        let source = SourceInfo {
            format: incoming.decoder.format(),
            codec: incoming.codec,
            file_kbps: incoming.file_kbps,
            total: incoming.decoder.total_frames(),
            metadata,
        };
        let transition = Self {
            epoch,
            outgoing,
            incoming: next.id,
            track: next.track,
            source,
        };
        if !transition.still_valid(player) {
            return None;
        }
        let replaygain = replaygain
            .map(|setting| setting.resolve(&transition.track.tags))
            .unwrap_or_default();
        if !audio
            .arm_pcm_crossfade_continuation(
                next.id,
                incoming.decoder,
                transition.track.key.range,
                replaygain,
            )
            .ok()?
        {
            return None;
        }
        Some(transition)
    }

    pub(crate) fn next_entry(&self) -> EntryId {
        self.incoming
    }

    pub(crate) fn still_valid(&self, player: &Player) -> bool {
        let head = player.snapshot().playhead;
        head.epoch == self.epoch
            && head.entry == Some(self.outgoing)
            && player.latest_seek(self.epoch).is_none()
            && player.continuous_next(self.outgoing).is_some_and(|entry| {
                entry.id == self.incoming && Arc::ptr_eq(&entry.track, &self.track)
            })
    }
}
