use ddb_core::{Command, Control, LoopMode, PlaybackStatus, SeekTarget, ShuffleMode, Snapshot};
use ddb_plugin_api::{EntryId, Track};
use std::{collections::HashMap, sync::Arc};
use zbus::{
    blocking, fdo,
    zvariant::{ObjectPath, OwnedObjectPath, Value},
};

pub const NAME: &str = "org.mpris.MediaPlayer2.deadbeef_rs";
pub const PATH: &str = "/org/mpris/MediaPlayer2";

struct Root {
    raise: Arc<dyn Fn() + Send + Sync>,
    quit: Arc<dyn Fn() + Send + Sync>,
    graphical: bool,
}
struct Player {
    control: Arc<dyn Control>,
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
        "DeaDBeeF"
    }
    #[zbus(property)]
    fn desktop_entry(&self) -> &str {
        "deadbeef-rs"
    }
    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<&str> {
        vec!["file", "http", "https"]
    }
    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<&str> {
        vec!["audio/flac", "audio/mpeg", "audio/ogg", "audio/wav"]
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
    let value = i128::from(time) * i128::from(hz) / 1_000_000;
    value.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

fn tags(track: &Track, key: &str) -> Option<Vec<String>> {
    track
        .tags
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))
        .map(|(_, values)| values.clone())
}

fn metadata(state: &Snapshot) -> HashMap<String, Value<'static>> {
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
    if let Some(n) =
        tags(track, "tracknumber").and_then(|v| v.first()?.split('/').next()?.parse::<i32>().ok())
    {
        values.insert("xesam:trackNumber".into(), Value::from(n));
    }
    values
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
        match self.control.snapshot().playhead.status {
            PlaybackStatus::Playing | PlaybackStatus::Buffering => "Playing",
            PlaybackStatus::Paused => "Paused",
            PlaybackStatus::Stopped => "Stopped",
        }
    }
    #[zbus(property)]
    fn loop_status(&self) -> &str {
        match self.control.snapshot().loop_mode {
            LoopMode::Track => "Track",
            LoopMode::Playlist | LoopMode::Album => "Playlist",
            LoopMode::None => "None",
        }
    }
    #[zbus(property)]
    fn set_loop_status(&self, value: &str) -> zbus::Result<()> {
        let mode = match value {
            "None" => LoopMode::None,
            "Track" => LoopMode::Track,
            "Playlist" => LoopMode::Playlist,
            _ => return Err(fdo::Error::InvalidArgs("unknown loop status".into()).into()),
        };
        Ok(self.submit(Command::SetLoop(mode))?)
    }
    #[zbus(property)]
    fn shuffle(&self) -> bool {
        self.control.snapshot().shuffle != ShuffleMode::None
    }
    #[zbus(property)]
    fn set_shuffle(&self, value: bool) -> zbus::Result<()> {
        Ok(self.submit(Command::SetShuffle(if value {
            ShuffleMode::Tracks
        } else {
            ShuffleMode::None
        }))?)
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
        metadata(&self.control.snapshot())
    }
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
    blocking::connection::Builder::session()?
        .serve_at(
            PATH,
            Root {
                raise,
                quit,
                graphical,
            },
        )?
        .serve_at(PATH, Player { control })?
        .name(NAME)?
        .build()
}

const PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";

pub fn publish(
    connection: &blocking::Connection,
    old: &Snapshot,
    new: &Snapshot,
) -> zbus::Result<()> {
    let mut changed = HashMap::<&str, Value<'static>>::new();
    if old.playhead.status != new.playhead.status {
        changed.insert(
            "PlaybackStatus",
            Value::from(match new.playhead.status {
                PlaybackStatus::Playing | PlaybackStatus::Buffering => "Playing",
                PlaybackStatus::Paused => "Paused",
                PlaybackStatus::Stopped => "Stopped",
            }),
        );
    }
    if old.playhead.entry != new.playhead.entry
        || old.playing != new.playing
        || old.playhead.length_frames != new.playhead.length_frames
    {
        changed.insert("Metadata", Value::from(metadata(new)));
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
    if old.loop_mode != new.loop_mode {
        changed.insert(
            "LoopStatus",
            Value::from(match new.loop_mode {
                LoopMode::Track => "Track",
                LoopMode::Album | LoopMode::Playlist => "Playlist",
                LoopMode::None => "None",
            }),
        );
    }
    if old.shuffle != new.shuffle {
        changed.insert("Shuffle", Value::from(new.shuffle != ShuffleMode::None));
    }
    let playable = |s: &Snapshot| s.tabs.iter().any(|tab| !tab.entries.is_empty());
    if playable(old) != playable(new) {
        for key in ["CanPlay", "CanGoNext", "CanGoPrevious"] {
            changed.insert(key, Value::from(playable(new)));
        }
    }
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
        let proxy = blocking::Proxy::new(&connection, NAME, PATH, PLAYER_INTERFACE).unwrap();
        assert_eq!(
            proxy.get_property::<String>("PlaybackStatus").unwrap(),
            "Stopped"
        );
        proxy.call::<_, _, ()>("PlayPause", &()).unwrap();
        assert_eq!(*player.commands.lock().unwrap(), vec![Command::Toggle]);
    }
}
