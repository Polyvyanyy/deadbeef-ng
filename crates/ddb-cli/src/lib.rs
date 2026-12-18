//! Command line and a versioned per-user control socket.
#![forbid(unsafe_code)]

pub mod audio_probe;
pub mod ipc;

pub use ddb_plugin_api::PortableSelection;
use serde::{Deserialize, Serialize};
use std::{fmt, path::PathBuf};

pub const HELP: &str =
    "Usage: deadbeef-ng [--headless|--daemon] [--portable[=DIR]] [--output pipewire|alsa|null] [--device ID] [FILE|URI ...]
       deadbeef-ng [--status|--play|--pause|--play-pause|--toggle-pause|--stop|--next|--prev|--quit]
       deadbeef-ng --queue|--enqueue [--playlist N|NAME] [--] FILE|URI ...
       deadbeef-ng --select-playlist N|NAME | --active-playlist | --remove-from-queue N
       deadbeef-ng --start-stop | --resume-if-paused | --raise | --hide | --toggle-window
       deadbeef-ng --shuffle off|tracks|albums|folders|random|all-playlists
       deadbeef-ng --repeat off|track|album|playlist
       deadbeef-ng --volume [PERCENT|+PERCENT|-PERCENT|DECIBELSdB]
       deadbeef-ng --seek [+|-]SECONDS
       deadbeef-ng --nowplaying [--nowplaying-tf FORMAT]
       deadbeef-ng --probe-audio
       deadbeef-ng --remote-api --remote-token-file FILE [--remote-bind IP:PORT] (optional build)
       deadbeef-ng --help | --version

With PipeWire, --device hw:CARD=NAME,DEV=N matches a single exact playback sink.
This does not enable DoP or choose another output if the match fails.
";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Volume {
    Read,
    Percent(f64),
    OffsetPercent(f64),
    Decibels(f64),
}

impl Volume {
    /// Apply the same perceptual volume curve as the other frontends.
    pub fn resolve(&self, current: f64) -> Result<Option<f64>, ParseError> {
        let gain = match *self {
            Self::Read => return Ok(None),
            Self::Percent(value) if value.is_finite() => {
                ddb_dsp::percent_to_linear(value.clamp(0.0, 100.0))
            }
            Self::OffsetPercent(value) if value.is_finite() && current.is_finite() => {
                ddb_dsp::percent_to_linear(
                    (ddb_dsp::linear_to_percent(current.max(0.0)) + value).clamp(0.0, 100.0),
                )
            }
            Self::Decibels(value) if value.is_finite() => {
                ddb_dsp::db_to_linear(value).clamp(0.0, 4.0)
            }
            _ => return Err(ParseError("invalid volume".into())),
        };
        Ok(Some(gain))
    }

    pub fn display_percent(gain: f64) -> f64 {
        ddb_dsp::linear_to_percent(gain.max(0.0))
    }

    pub fn display_db(gain: f64) -> f64 {
        ddb_dsp::linear_to_db(gain.max(0.0))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PlaylistSelector {
    /// Zero-based index after parsing a user-facing, one-based number.
    Index(usize),
    Name(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ShuffleSetting {
    Off,
    Tracks,
    Albums,
    Folders,
    Random,
    AllPlaylists,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RepeatSetting {
    Off,
    Track,
    Album,
    Playlist,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Request {
    Status,
    /// Scoped Unix IPC only. This does not change saved preferences.
    SelectOutput { backend: Option<Output>, device: String },
    Play,
    Pause,
    Toggle,
    Stop,
    Next,
    Previous,
    Quit,
    Raise,
    StartStop,
    ResumeIfPaused,
    Hide,
    ToggleWindow,
    RemoveFromQueue(usize),
    SelectPlaylist(PlaylistSelector),
    ActivePlaylist,
    QueuePlaylist {
        playlist: PlaylistSelector,
        items: Vec<String>,
    },
    SetShuffle(ShuffleSetting),
    SetRepeat(RepeatSetting),
    Seek {
        seconds: f64,
        relative: bool,
    },
    Volume(Volume),
    NowPlaying(String),
    Open {
        items: Vec<String>,
        enqueue: bool,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Output {
    PipeWire,
    Alsa,
    Null,
}

#[derive(Debug, PartialEq)]
pub struct RemoteOptions {
    pub bind: std::net::SocketAddr,
    pub token_file: PathBuf,
}

#[derive(Debug, PartialEq)]
pub enum Invocation {
    Help,
    Version,
    ProbeAudio,
    Client(Request),
    PortableClient {
        request: Request,
        portable: PortableSelection,
    },
    Start {
        headless: bool,
        portable: PortableSelection,
        output: Option<Output>,
        device: Option<String>,
        paths: Vec<String>,
        remote: Option<RemoteOptions>,
    },
}

#[derive(Debug, PartialEq)]
pub struct ParseError(pub String);

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ParseError {}

fn number(s: &str) -> Result<f64, ParseError> {
    s.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .ok_or_else(|| ParseError(format!("invalid number: {s}")))
}

fn volume(s: &str) -> Result<Volume, ParseError> {
    if let Some(db) = s.strip_suffix("dB") {
        return number(db).map(Volume::Decibels);
    }
    let sign = s.starts_with(['+', '-']);
    let value = number(s.strip_suffix('%').unwrap_or(s))?;
    Ok(if sign {
        Volume::OffsetPercent(value)
    } else {
        Volume::Percent(value)
    })
}

/// Resolve local paths in the caller's directory, not in the server's.
pub fn qualify_inputs(cwd: &std::path::Path, inputs: &mut [String]) -> Result<(), ParseError> {
    for item in inputs {
        if item.split_once(':').is_some_and(|(scheme, _)| {
            ["file", "http", "https", "zip"].iter().any(|known| scheme.eq_ignore_ascii_case(known))
        }) {
            continue;
        }
        let path = PathBuf::from(&*item);
        if !path.is_absolute() {
            *item = cwd
                .join(path)
                .into_os_string()
                .into_string()
                .map_err(|_| ParseError("local path is not valid UTF-8".into()))?;
        }
    }
    Ok(())
}

const DEFAULT_NOW_PLAYING: &str = "[%artist% - ]%title%";

fn one_based(value: &str, what: &str) -> Result<usize, ParseError> {
    value
        .parse::<usize>()
        .ok()
        .and_then(|number| number.checked_sub(1))
        .ok_or_else(|| ParseError(format!("{what} expects a positive one-based index")))
}

fn playlist_selector(arg: Option<String>) -> Result<PlaylistSelector, ParseError> {
    let value = arg
        .filter(|value| {
            !value.is_empty()
                && !value.starts_with("--")
                && value.len() <= 4096
                && !value.chars().any(char::is_control)
        })
        .ok_or_else(|| ParseError("playlist expects an index or exact name".into()))?;
    if value.bytes().all(|byte| byte.is_ascii_digit()) {
        one_based(&value, "playlist").map(PlaylistSelector::Index)
    } else {
        Ok(PlaylistSelector::Name(value))
    }
}

pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Invocation, ParseError> {
    let mut args = args.into_iter().peekable();
    let (mut headless, mut output, mut paths, mut positional) = (false, None, Vec::new(), false);
    let mut client = None;
    let mut portable = PortableSelection::DetectMarker;
    let mut nowplaying_plain = false;
    let mut device = None;
    let mut probe_audio = false;
    let mut remote_enabled = false;
    let mut remote_bind = None;
    let mut remote_token_file = None;
    while let Some(arg) = args.next() {
        if positional || !arg.starts_with('-') {
            paths.push(arg);
            continue;
        }
        let request = match arg.as_str() {
            "--" => {
                positional = true;
                continue;
            }
            "-h" | "--help" => return Ok(Invocation::Help),
            "--version" => return Ok(Invocation::Version),
            "--probe-audio" if !probe_audio => {
                probe_audio = true;
                continue;
            }
            "--probe-audio" => return Err(ParseError("specify --probe-audio once".into())),
            "--remote-api" if !remote_enabled => {
                remote_enabled = true;
                continue;
            }
            "--remote-bind" if remote_bind.is_none() => {
                let address = args
                    .next()
                    .ok_or_else(|| ParseError("--remote-bind expects IP:PORT".into()))?;
                remote_bind =
                    Some(address.parse().map_err(|_| {
                        ParseError("--remote-bind expects a numeric IP:PORT".into())
                    })?);
                continue;
            }
            "--remote-token-file" if remote_token_file.is_none() => {
                let file = args
                    .next()
                    .filter(|value| !value.is_empty() && !value.starts_with("--"))
                    .ok_or_else(|| ParseError("--remote-token-file expects a path".into()))?;
                remote_token_file = Some(PathBuf::from(file));
                continue;
            }
            "--portable" if portable == PortableSelection::DetectMarker => {
                portable = if args.peek().is_some_and(|value| !value.starts_with('-')) {
                    PortableSelection::Directory(PathBuf::from(args.next().unwrap()))
                } else {
                    PortableSelection::NextToExecutable
                };
                continue;
            }
            value
                if value.starts_with("--portable=")
                    && portable == PortableSelection::DetectMarker =>
            {
                let dir = &value["--portable=".len()..];
                if dir.is_empty() {
                    return Err(ParseError("--portable directory cannot be empty".into()));
                }
                portable = PortableSelection::Directory(PathBuf::from(dir));
                continue;
            }
            "--headless" | "--daemon" => {
                headless = true;
                continue;
            }
            "--output" => {
                output = Some(match args.next().as_deref() {
                    Some("pipewire") => Output::PipeWire,
                    Some("alsa") => Output::Alsa,
                    Some("null") => Output::Null,
                    _ => return Err(ParseError("--output expects pipewire, alsa or null".into())),
                });
                continue;
            }
            "--device" if device.is_none() => {
                let id = args
                    .next()
                    .filter(|id| {
                        !id.is_empty()
                            && id.len() <= 255
                            && !id.starts_with("--")
                            && id == id.trim()
                            && !id.chars().any(char::is_control)
                    })
                    .ok_or_else(|| {
                        ParseError("--device expects an exact output device ID".into())
                    })?;
                device = Some(id);
                continue;
            }
            "--device" | "--remote-bind" | "--remote-token-file" => {
                return Err(ParseError(format!("specify {arg} once")))
            }
            "--status" => Request::Status,
            "--play" => Request::Play,
            "--pause" => Request::Pause,
            "--play-pause" | "--toggle-pause" => Request::Toggle,
            "--stop" => Request::Stop,
            "--next" => Request::Next,
            "--prev" => Request::Previous,
            "--quit" => Request::Quit,
            "--raise" => Request::Raise,
            "--start-stop" => Request::StartStop,
            "--resume-if-paused" => Request::ResumeIfPaused,
            "--hide" => Request::Hide,
            "--toggle-window" => Request::ToggleWindow,
            "--active-playlist" => Request::ActivePlaylist,
            "--select-playlist" => Request::SelectPlaylist(playlist_selector(args.next())?),
            "--remove-from-queue" => Request::RemoveFromQueue(one_based(
                &args.next().unwrap_or_default(),
                "--remove-from-queue",
            )?),
            "--shuffle" => {
                Request::SetShuffle(match args.next().as_deref() {
                    Some("off" | "none") => ShuffleSetting::Off,
                    Some("tracks") => ShuffleSetting::Tracks,
                    Some("albums") => ShuffleSetting::Albums,
                    Some("folders") => ShuffleSetting::Folders,
                    Some("random") => ShuffleSetting::Random,
                    Some("all-playlists") => ShuffleSetting::AllPlaylists,
                    _ => return Err(ParseError(
                        "--shuffle expects off, tracks, albums, folders, random or all-playlists"
                            .into(),
                    )),
                })
            }
            "--repeat" => Request::SetRepeat(match args.next().as_deref() {
                Some("off" | "none") => RepeatSetting::Off,
                Some("track") => RepeatSetting::Track,
                Some("album") => RepeatSetting::Album,
                Some("playlist" | "all") => RepeatSetting::Playlist,
                _ => {
                    return Err(ParseError(
                        "--repeat expects off, track, album or playlist".into(),
                    ))
                }
            }),
            "--queue" | "--enqueue" => {
                let playlist = if args.peek().is_some_and(|arg| arg == "--playlist") {
                    args.next();
                    Some(playlist_selector(args.next())?)
                } else {
                    None
                };
                if args.peek().is_some_and(|arg| arg == "--") {
                    args.next();
                }
                let items: Vec<_> = args.by_ref().collect();
                if items.is_empty() {
                    return Err(ParseError("--queue requires at least one input".into()));
                }
                match playlist {
                    Some(playlist) => Request::QueuePlaylist { playlist, items },
                    None => Request::Open {
                        items,
                        enqueue: true,
                    },
                }
            }
            "--seek" => {
                let value = args
                    .next()
                    .ok_or_else(|| ParseError("--seek requires seconds".into()))?;
                Request::Seek {
                    seconds: number(&value)?,
                    relative: value.starts_with(['+', '-']),
                }
            }
            "--volume" => Request::Volume(match args.peek() {
                Some(value) if !value.starts_with("--") => {
                    let value = args.next().expect("volume argument is present");
                    volume(&value)?
                }
                _ => Volume::Read,
            }),
            "--nowplaying" => {
                if matches!(client, Some(Request::NowPlaying(_))) && !nowplaying_plain {
                    nowplaying_plain = true;
                    continue;
                }
                nowplaying_plain = true;
                Request::NowPlaying(DEFAULT_NOW_PLAYING.into())
            }
            "--nowplaying-tf" => Request::NowPlaying(
                args.next()
                    .ok_or_else(|| ParseError("--nowplaying-tf requires a format".into()))?,
            ),
            _ => return Err(ParseError(format!("unknown option: {arg}"))),
        };
        if arg == "--nowplaying-tf"
            && nowplaying_plain
            && client == Some(Request::NowPlaying(DEFAULT_NOW_PLAYING.into()))
        {
            client = Some(request);
            continue;
        }
        if client.replace(request).is_some() {
            return Err(ParseError("specify only one control action".into()));
        }
    }
    let has_remote_options = remote_bind.is_some() || remote_token_file.is_some();
    let remote = if remote_enabled {
        let token_file = remote_token_file
            .ok_or_else(|| ParseError("--remote-api requires --remote-token-file".into()))?;
        Some(RemoteOptions {
            bind: remote_bind.unwrap_or_else(|| std::net::SocketAddr::from(([127, 0, 0, 1], 8787))),
            token_file,
        })
    } else if has_remote_options {
        return Err(ParseError(
            "remote options require explicit --remote-api".into(),
        ));
    } else {
        None
    };
    if probe_audio {
        return if client.is_none()
            && !headless
            && portable == PortableSelection::DetectMarker
            && output.is_none()
            && device.is_none()
            && paths.is_empty()
            && remote.is_none()
        {
            Ok(Invocation::ProbeAudio)
        } else {
            Err(ParseError("--probe-audio is a standalone command".into()))
        };
    }
    match client {
        None => Ok(Invocation::Start {
            headless,
            portable,
            output,
            device,
            paths,
            remote,
        }),
        Some(request)
            if !headless
                && output.is_none()
                && device.is_none()
                && paths.is_empty()
                && remote.is_none() =>
        {
            Ok(if portable == PortableSelection::DetectMarker {
                Invocation::Client(request)
            } else {
                Invocation::PortableClient { request, portable }
            })
        }
        Some(_) => Err(ParseError(
            "control actions cannot be combined with startup options or extra inputs".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(values: &[&str]) -> Result<Invocation, ParseError> {
        parse(values.iter().map(|s| s.to_string()))
    }

    #[test]
    fn documented_aliases_and_duplicate_startup_flags_are_explicit() {
        assert!(HELP.contains("--raise") && HELP.contains("--toggle-pause"));
        for (flag, value) in [
            ("--device", "hw:2"),
            ("--remote-bind", "127.0.0.1:9999"),
            ("--remote-token-file", "/tmp/token"),
        ] {
            assert_eq!(p(&[flag, value, flag, value]).unwrap_err().0, format!("specify {flag} once"));
        }
    }

    #[test]
    fn queue_preserves_inputs_and_does_not_interpret_playlist_names_as_actions() {
        assert_eq!(
            p(&["--queue", "--", "--like-a-flag", "spaced song.wav"]).unwrap(),
            Invocation::Client(Request::Open {
                items: vec!["--like-a-flag".into(), "spaced song.wav".into()],
                enqueue: true
            })
        );
        assert!(p(&["--queue"]).is_err());
        assert!(p(&["--status", "--quit"]).is_err());
    }

    #[test]
    fn audio_probe_is_a_standalone_non_ipc_action() {
        assert_eq!(p(&["--probe-audio"]).unwrap(), Invocation::ProbeAudio);
        for extra in ["--probe-audio", "--play", "--headless", "track.flac"] {
            assert!(p(&["--probe-audio", extra]).is_err());
        }
        assert!(p(&["--output", "null", "--probe-audio"]).is_err());
        assert!(matches!(
            p(&["--", "--probe-audio"]),
            Ok(Invocation::Start { .. })
        ));
    }

    #[test]
    fn explicit_device_is_a_startup_selection_not_an_ipc_command() {
        assert!(matches!(
            p(&["--output", "pipewire", "--device", "named.id"]).unwrap(),
            Invocation::Start { device: Some(id), output: Some(Output::PipeWire), .. } if id == "named.id"
        ));
        assert!(p(&["--device"]).is_err());
        assert!(p(&["--device", "named.id", "--status"]).is_err());
        assert!(p(&["--device", "named.id", "--probe-audio"]).is_err());
    }

    #[test]
    fn remote_requires_explicit_opt_in_and_token_file() {
        assert!(p(&["--remote-api"]).is_err());
        assert!(p(&["--remote-token-file", "private"]).is_err());
        assert!(p(&[
            "--remote-bind",
            "localhost:8900",
            "--remote-api",
            "--remote-token-file",
            "private"
        ])
        .is_err());
        assert!(p(&["--status", "--remote-api", "--remote-token-file", "private"]).is_err());
        let Invocation::Start {
            remote: Some(remote),
            ..
        } = p(&["--remote-api", "--remote-token-file", "private"]).unwrap()
        else {
            panic!("explicit remote startup expected")
        };
        assert_eq!(remote.bind.to_string(), "127.0.0.1:8787");
    }

    #[test]
    fn targeted_queue_and_portable_ipc_keep_their_exact_scope() {
        assert_eq!(
            p(&[
                "--portable=/music-profile",
                "--queue",
                "--playlist",
                "2",
                "--",
                "--song.flac"
            ]),
            Ok(Invocation::PortableClient {
                portable: PortableSelection::Directory(PathBuf::from("/music-profile")),
                request: Request::QueuePlaylist {
                    playlist: PlaylistSelector::Index(1),
                    items: vec!["--song.flac".into()]
                },
            })
        );
        assert_eq!(
            p(&["--nowplaying", "--nowplaying-tf", "%artist%"]),
            Ok(Invocation::Client(Request::NowPlaying("%artist%".into())))
        );
    }

    #[test]
    fn numbers_have_unambiguous_units() {
        assert_eq!(
            p(&["--volume", "-20dB"]).unwrap(),
            Invocation::Client(Request::Volume(Volume::Decibels(-20.0)))
        );
        assert_eq!(
            p(&["--volume", "+10%"]).unwrap(),
            Invocation::Client(Request::Volume(Volume::OffsetPercent(10.0)))
        );
        assert!(p(&["--seek", "NaN"]).is_err());
    }
}
