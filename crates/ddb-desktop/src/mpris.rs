use ddb_core::{Command, Control, LoopMode, PlaybackStatus, SeekTarget, ShuffleMode, Snapshot};
use ddb_plugin_api::{EntryId, Track, TrackKey};
use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};
use zbus::{
    blocking, fdo,
    zvariant::{ObjectPath, OwnedObjectPath, Value},
};

pub const NAME: &str = "org.mpris.MediaPlayer2.deadbeef_ng";
pub const PATH: &str = "/org/mpris/MediaPlayer2";

struct Root {
    raise: Arc<dyn Fn() + Send + Sync>,
    quit: Arc<dyn Fn() + Send + Sync>,
    graphical: bool,
}
struct Player {
    control: Arc<dyn Control>,
    art: ArtState,
}

#[derive(Clone, Default)]
pub struct ArtState(Arc<RwLock<Option<Art>>>);

#[derive(Clone, PartialEq)]
struct Art {
    epoch: u64,
    entry: EntryId,
    key: TrackKey,
    url: String,
}

impl ArtState {
    fn url(&self, state: &Snapshot) -> Option<String> {
        let art = self
            .0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let art = art.as_ref()?;
        (art.epoch == state.playhead.epoch
            && Some(art.entry) == state.playhead.entry
            && state
                .playing
                .as_ref()
                .is_some_and(|track| track.key == art.key))
        .then(|| art.url.clone())
    }
}

#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    fn raise(&self) {
        (self.raise)();
    }
    fn quit(&self) {
        (self.quit)();
    }
    #[zbus(property)]
    fn can_quit(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_raise(&self) -> bool {
        self.graphical
    }
    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn identity(&self) -> &str {
        crate::DISPLAY_NAME
    }
    #[zbus(property)]
    fn desktop_entry(&self) -> &str {
        "deadbeef-ng"
    }
    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<&str> {
        vec!["file", "http", "https"]
    }
    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<&str> {
        vec![
            "audio/flac",
            "audio/mpeg",
            "audio/ogg",
            "audio/opus",
            "audio/wav",
            "audio/mp4",
            "audio/aiff",
            "audio/x-wavpack",
            "audio/x-musepack",
            "audio/x-ms-wma",
            "audio/x-dts",
            "audio/midi",
            "audio/x-mod",
        ]
    }
}

fn object(entry: Option<EntryId>) -> OwnedObjectPath {
    let path = match entry {
        Some(id) => format!("/org/mpris/MediaPlayer2/Track/{:x}", id.0),
        None => "/org/mpris/MediaPlayer2/TrackList/NoTrack".into(),
    };
    OwnedObjectPath::try_from(path).expect("generated object path")
}

fn micros(frames: u64, hz: u32) -> i64 {
    if hz == 0 {
        return 0;
    }
    i64::try_from(u128::from(frames) * 1_000_000 / u128::from(hz)).unwrap_or(i64::MAX)
}

fn frames(time: i64, hz: u32) -> i64 {
    let ticks = i128::from(time) * i128::from(hz);
    let value = (ticks + ticks.signum() * 500_000) / 1_000_000;
    value.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

fn tags(track: &Track, key: &str) -> Option<Vec<String>> {
    track
        .tags
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))
        .map(|(_, values)| values.clone())
}

fn metadata(state: &Snapshot, art: &ArtState) -> HashMap<String, Value<'static>> {
    let mut values = HashMap::from([(
        "mpris:trackid".into(),
        Value::from(object(state.playhead.entry)),
    )]);
    let Some(track) = &state.playing else {
        return values;
    };
    if let Some(len) = state.playhead.length_frames {
        values.insert(
            "mpris:length".into(),
            Value::from(micros(len, state.playhead.rate_hz)),
        );
    }
    for (key, dest) in [("title", "xesam:title"), ("album", "xesam:album")] {
        if let Some(value) = tags(track, key).and_then(|list| list.into_iter().next()) {
            values.insert(dest.into(), Value::from(value));
        }
    }
    for (key, dest) in [
        ("artist", "xesam:artist"),
        ("album artist", "xesam:albumArtist"),
        ("genre", "xesam:genre"),
    ] {
        if let Some(list) = tags(track, key) {
            values.insert(dest.into(), Value::from(list));
        }
    }
    if let Some(url) = art.url(state) {
        values.insert("mpris:artUrl".into(), Value::from(url));
    }
    let uri = &track.key.uri;
    if uri.starts_with("http://") || uri.starts_with("https://") {
        values.insert("xesam:url".into(), Value::from(uri.clone()));
    } else {
        #[cfg(target_os = "linux")]
        if let Some(url) = crate::artwork::file_url(std::path::Path::new(uri)) {
            values.insert("xesam:url".into(), Value::from(url));
        }
    }
    for (keys, field) in [
        (["track", "tracknumber"], "xesam:trackNumber"),
        (["disc", "discnumber"], "xesam:discNumber"),
    ] {
        if let Some(n) = keys.into_iter().find_map(|key| {
            tags(track, key)?
                .first()?
                .split('/')
                .next()?
                .trim()
                .parse::<i32>()
                .ok()
                .filter(|n| *n > 0)
        }) {
            values.insert(field.into(), Value::from(n));
        }
    }
    if let Some(rating) = tags(track, "rating").and_then(|values| {
        values
            .first()?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|rating| (0.0..=5.0).contains(rating))
    }) {
        values.insert("xesam:userRating".into(), Value::from(rating / 5.0));
    }
    values
}

fn loop_value(mode: LoopMode) -> &'static str {
    match mode {
        LoopMode::Track => "Track",
        LoopMode::Playlist | LoopMode::Album => "Playlist",
        LoopMode::None => "None",
    }
}

fn playback_value(status: PlaybackStatus) -> &'static str {
    match status {
        PlaybackStatus::Playing | PlaybackStatus::Buffering => "Playing",
        PlaybackStatus::Paused => "Paused",
        PlaybackStatus::Stopped => "Stopped",
    }
}

impl Player {
    fn submit(&self, cmd: Command) -> fdo::Result<()> {
        self.control
            .try_command(cmd)
            .map(|_| ())
            .map_err(|_| fdo::Error::Failed("player is busy".into()))
    }
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl Player {
    fn next(&self) -> fdo::Result<()> {
        self.submit(Command::Next)
    }
    fn previous(&self) -> fdo::Result<()> {
        self.submit(Command::Prev)
    }
    fn pause(&self) -> fdo::Result<()> {
        self.submit(Command::Pause)
    }
    fn play_pause(&self) -> fdo::Result<()> {
        self.submit(Command::Toggle)
    }
    fn stop(&self) -> fdo::Result<()> {
        self.submit(Command::Stop)
    }
    fn play(&self) -> fdo::Result<()> {
        self.submit(Command::Play)
    }
    fn seek(&self, offset: i64) -> fdo::Result<()> {
        let head = self.control.snapshot().playhead;
        if !head.seekable || head.rate_hz == 0 {
            return Ok(());
        }
        self.submit(Command::Seek {
            epoch: head.epoch,
            target: SeekTarget::RelativeFrames(frames(offset, head.rate_hz)),
        })
    }
    fn set_position(&self, track_id: ObjectPath<'_>, position: i64) -> fdo::Result<()> {
        let head = self.control.snapshot().playhead;
        if !head.seekable
            || head.rate_hz == 0
            || position < 0
            || track_id.as_str() != object(head.entry).as_str()
        {
            return Ok(());
        }
        let position = frames(position, head.rate_hz) as u64;
        if head.length_frames.is_some_and(|len| position > len) {
            return Ok(());
        }
        self.submit(Command::Seek {
            epoch: head.epoch,
            target: SeekTarget::AbsoluteFrames(position),
        })
    }
    #[zbus(property)]
    fn playback_status(&self) -> &str {
        playback_value(self.control.snapshot().playhead.status)
    }
    #[zbus(property)]
    fn loop_status(&self) -> &str {
        loop_value(self.control.snapshot().loop_mode)
    }
    #[zbus(property)]
    fn set_loop_status(&self, value: &str) -> zbus::Result<()> {
        let mode = match value {
            "None" => LoopMode::None,
            "Track" => LoopMode::Track,
            "Playlist" => LoopMode::Playlist,
            _ => return Err(fdo::Error::InvalidArgs("unknown loop status".into()).into()),
        };
        if self.loop_status() != value {
            self.submit(Command::SetLoop(mode))?;
        }
        Ok(())
    }
    #[zbus(property)]
    fn shuffle(&self) -> bool {
        self.control.snapshot().shuffle != ShuffleMode::None
    }
    #[zbus(property)]
    fn set_shuffle(&self, value: bool) -> zbus::Result<()> {
        if self.shuffle() != value {
            self.submit(Command::SetShuffle(if value {
                ShuffleMode::Tracks
            } else {
                ShuffleMode::None
            }))?;
        }
        Ok(())
    }
    #[zbus(property)]
    fn volume(&self) -> f64 {
        self.control.snapshot().playhead.linear_gain
    }
    #[zbus(property)]
    fn set_volume(&self, value: f64) -> zbus::Result<()> {
        if !self.control.snapshot().playhead.volume_writable || !value.is_finite() {
            return Err(fdo::Error::NotSupported("gain is not writable".into()).into());
        }
        Ok(self.submit(Command::SetGain(value.clamp(0.0, 1.0)))?)
    }
    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, Value<'static>> {
        metadata(&self.control.snapshot(), &self.art)
    }
    #[zbus(signal)]
    async fn seeked(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        position: i64,
    ) -> zbus::Result<()>;

    #[zbus(property(emits_changed_signal = "false"))]
    fn position(&self) -> i64 {
        let head = self.control.snapshot().playhead;
        micros(head.position_frames, head.rate_hz)
    }
    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        self.can_play()
    }
    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        self.can_play()
    }
    #[zbus(property)]
    fn can_play(&self) -> bool {
        self.control
            .snapshot()
            .tabs
            .iter()
            .any(|tab| !tab.entries.is_empty())
    }
    #[zbus(property)]
    fn can_pause(&self) -> bool {
        self.control.snapshot().playhead.entry.is_some()
    }
    #[zbus(property)]
    fn can_seek(&self) -> bool {
        self.control.snapshot().playhead.seekable
    }
    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }
}

pub fn start(
    control: Arc<dyn Control>,
    raise: Arc<dyn Fn() + Send + Sync>,
    quit: Arc<dyn Fn() + Send + Sync>,
    graphical: bool,
) -> zbus::Result<blocking::Connection> {
    start_with_art(control, raise, quit, graphical, ArtState::default())
}

pub fn start_with_art(
    control: Arc<dyn Control>,
    raise: Arc<dyn Fn() + Send + Sync>,
    quit: Arc<dyn Fn() + Send + Sync>,
    graphical: bool,
    art: ArtState,
) -> zbus::Result<blocking::Connection> {
    blocking::connection::Builder::session()?
        .serve_at(
            PATH,
            Root {
                raise,
                quit,
                graphical,
            },
        )?
        .serve_at(PATH, Player { control, art })?
        .name(NAME)?
        .build()
}

const PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";

pub fn publish(
    connection: &blocking::Connection,
    old: &Snapshot,
    new: &Snapshot,
) -> zbus::Result<()> {
    publish_with_art(connection, old, new, &ArtState::default())
}

pub fn publish_with_art(
    connection: &blocking::Connection,
    old: &Snapshot,
    new: &Snapshot,
    art: &ArtState,
) -> zbus::Result<()> {
    let mut changed = HashMap::<&str, Value<'static>>::new();
    if playback_value(old.playhead.status) != playback_value(new.playhead.status) {
        changed.insert(
            "PlaybackStatus",
            Value::from(playback_value(new.playhead.status)),
        );
    }
    if old.playhead.entry != new.playhead.entry
        || old.playing != new.playing
        || old.playhead.epoch != new.playhead.epoch
        || micros(
            old.playhead.length_frames.unwrap_or(0),
            old.playhead.rate_hz,
        ) != micros(
            new.playhead.length_frames.unwrap_or(0),
            new.playhead.rate_hz,
        )
        || old.playhead.length_frames.is_some() != new.playhead.length_frames.is_some()
    {
        changed.insert("Metadata", Value::from(metadata(new, art)));
    }
    if old.playhead.linear_gain.to_bits() != new.playhead.linear_gain.to_bits() {
        changed.insert("Volume", Value::from(new.playhead.linear_gain));
    }
    if old.playhead.seekable != new.playhead.seekable {
        changed.insert("CanSeek", Value::from(new.playhead.seekable));
    }
    if old.playhead.entry.is_some() != new.playhead.entry.is_some() {
        changed.insert("CanPause", Value::from(new.playhead.entry.is_some()));
    }
    if loop_value(old.loop_mode) != loop_value(new.loop_mode) {
        changed.insert("LoopStatus", Value::from(loop_value(new.loop_mode)));
    }
    if (old.shuffle == ShuffleMode::None) != (new.shuffle == ShuffleMode::None) {
        changed.insert("Shuffle", Value::from(new.shuffle != ShuffleMode::None));
    }
    let playable = |s: &Snapshot| s.tabs.iter().any(|tab| !tab.entries.is_empty());
    if playable(old) != playable(new) {
        for key in ["CanPlay", "CanGoNext", "CanGoPrevious"] {
            changed.insert(key, Value::from(playable(new)));
        }
    }
    emit_properties(connection, changed)
}

/// Publish only after the owner checks the result's epoch, EntryId and TrackKey
/// against its current playback snapshot. Artwork I/O never runs in the getter.
pub fn publish_art(
    connection: &blocking::Connection,
    cache: &ArtState,
    current: &Snapshot,
    url: Option<String>,
) -> zbus::Result<()> {
    let next = match (url, current.playhead.entry, &current.playing) {
        (Some(url), Some(entry), Some(track)) if url.starts_with("file:///") => Some(Art {
            epoch: current.playhead.epoch,
            entry,
            key: track.key.clone(),
            url,
        }),
        _ => None,
    };
    let mut old = cache
        .0
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if *old == next {
        return Ok(());
    }
    *old = next;
    drop(old);
    emit_properties(
        connection,
        HashMap::from([("Metadata", Value::from(metadata(current, cache)))]),
    )
}

fn emit_properties(
    connection: &blocking::Connection,
    changed: HashMap<&str, Value<'static>>,
) -> zbus::Result<()> {
    if changed.is_empty() {
        return Ok(());
    }
    connection.emit_signal(
        None::<&str>,
        PATH,
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
        &(PLAYER_INTERFACE, changed, Vec::<&str>::new()),
    )
}

pub fn seeked(connection: &blocking::Connection, frames: u64, rate: u32) -> zbus::Result<()> {
    connection.emit_signal(
        None::<&str>,
        PATH,
        PLAYER_INTERFACE,
        "Seeked",
        &(micros(frames, rate),),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn frame_units_and_ids_are_stable() {
        assert_eq!(frames(1_500_000, 48_000), 72_000);
        assert_eq!(micros(72_000, 48_000), 1_500_000);
        assert_eq!(frames(-250_000, 48_000), -12_000);
        assert_eq!(
            object(Some(EntryId(42))).as_str(),
            "/org/mpris/MediaPlayer2/Track/2a"
        );
    }

    #[test]
    fn mpris_preserves_stream_uris_and_still_encodes_local_paths() {
        let get_url = |uri: &str| {
            let track = Track {
                key: TrackKey {
                    uri: uri.into(),
                    stream: None,
                    range: Default::default(),
                },
                sample_rate: None,
                tags: Default::default(),
                cue: None,
            };
            metadata(
                &Snapshot {
                    playing: Some(Arc::new(track)),
                    ..Snapshot::default()
                },
                &ArtState::default(),
            )
            .remove("xesam:url")
        };
        for stream in [
            "http://example.invalid/audio%20live?station=one&quality=2",
            "https://example.invalid/stream#channel",
        ] {
            assert_eq!(get_url(stream), Some(Value::from(stream.to_owned())));
        }
        #[cfg(target_os = "linux")]
        assert_eq!(
            get_url("/music/Some Song.flac"),
            Some(Value::from("file:///music/Some%20Song.flac"))
        );
        assert!(get_url("provider:station").is_none());
    }

    #[test]
    fn private_bus_routes_command_and_exports_metadata() {
        if std::env::var_os("DDB_TEST_DBUS").is_none() {
            return;
        }
        use ddb_core::{BusyOrClosed, Event, RequestId};
        use std::sync::{mpsc, Mutex};

        #[derive(Default)]
        struct Fake {
            commands: Mutex<Vec<Command>>,
        }

        impl Control for Fake {
            fn try_command(&self, cmd: Command) -> Result<RequestId, BusyOrClosed> {
                self.commands.lock().unwrap().push(cmd);
                Ok(RequestId(1))
            }
            fn snapshot(&self) -> Arc<Snapshot> {
                Arc::new(Snapshot::default())
            }
            fn subscribe(&self, cap: usize) -> mpsc::Receiver<Event> {
                mpsc::sync_channel(cap).1
            }
        }

        let player = Arc::new(Fake::default());
        let _service = start(player.clone(), Arc::new(|| {}), Arc::new(|| {}), false).unwrap();
        let connection = blocking::Connection::session().unwrap();
        let root = blocking::Proxy::new(&connection, NAME, PATH, "org.mpris.MediaPlayer2").unwrap();
        assert_eq!(
            root.get_property::<String>("Identity").unwrap(),
            "DeaDBeeF-ng"
        );
        let proxy = blocking::Proxy::new(&connection, NAME, PATH, PLAYER_INTERFACE).unwrap();
        assert_eq!(
            proxy.get_property::<String>("PlaybackStatus").unwrap(),
            "Stopped"
        );
        proxy.call::<_, _, ()>("PlayPause", &()).unwrap();
        assert_eq!(*player.commands.lock().unwrap(), vec![Command::Toggle]);
    }
}
