//! Command line and a versioned per-user control socket.
#![forbid(unsafe_code)]

pub mod audio_probe;
pub mod ipc;

use serde::{Deserialize, Serialize};
use std::{fmt, path::PathBuf};

pub const HELP: &str =
    "Usage: deadbeef-rs [--headless] [--output pipewire|alsa|null] [FILE|URI ...]
       deadbeef-rs [--status|--play|--pause|--play-pause|--stop|--next|--prev|--quit]
       deadbeef-rs --queue [--] FILE|URI ...
       deadbeef-rs --volume [PERCENT|+PERCENT|-PERCENT|DECIBELSdB]
       deadbeef-rs --seek [+|-]SECONDS
       deadbeef-rs --nowplaying-tf FORMAT
       deadbeef-rs --probe-audio
       deadbeef-rs --help | --version
";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Volume {
    Read,
    Percent(f64),
    OffsetPercent(f64),
    Decibels(f64),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Request {
    Status,
    Play,
    Pause,
    Toggle,
    Stop,
    Next,
    Previous,
    Quit,
    Raise,
    Seek { seconds: f64, relative: bool },
    Volume(Volume),
    NowPlaying(String),
    Open { items: Vec<String>, enqueue: bool },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Output {
    PipeWire,
    Alsa,
    Null,
}

#[derive(Debug, PartialEq)]
pub enum Invocation {
    Help,
    Version,
    ProbeAudio,
    Client(Request),
    Start {
        headless: bool,
        output: Option<Output>,
        paths: Vec<String>,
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
        if item.starts_with("file:")
            || item.starts_with("http:")
            || item.starts_with("https:")
            || item.starts_with("zip:")
        {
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

pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Invocation, ParseError> {
    let mut args = args.into_iter().peekable();
    let (mut headless, mut output, mut paths, mut positional) = (false, None, Vec::new(), false);
    let mut client = None;
    let mut probe_audio = false;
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
            "--headless" => {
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
            "--status" => Request::Status,
            "--play" => Request::Play,
            "--pause" => Request::Pause,
            "--play-pause" | "--toggle-pause" => Request::Toggle,
            "--stop" => Request::Stop,
            "--next" => Request::Next,
            "--prev" => Request::Previous,
            "--quit" => Request::Quit,
            "--raise" => Request::Raise,
            "--queue" => {
                let rest: Vec<_> = args.by_ref().collect();
                let values = rest.strip_prefix(&["--".to_owned()]).unwrap_or(&rest);
                if values.is_empty() {
                    return Err(ParseError("--queue requires at least one input".into()));
                }
                Request::Open {
                    items: values.to_vec(),
                    enqueue: true,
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
            "--nowplaying-tf" => Request::NowPlaying(
                args.next()
                    .ok_or_else(|| ParseError("--nowplaying-tf requires a format".into()))?,
            ),
            _ => return Err(ParseError(format!("unknown option: {arg}"))),
        };
        if client.replace(request).is_some() {
            return Err(ParseError("specify only one control action".into()));
        }
    }
    if probe_audio {
        return if client.is_none() && !headless && output.is_none() && paths.is_empty() {
            Ok(Invocation::ProbeAudio)
        } else {
            Err(ParseError("--probe-audio is a standalone command".into()))
        };
    }
    match client {
        None => Ok(Invocation::Start {
            headless,
            output,
            paths,
        }),
        Some(request) if !headless && output.is_none() && paths.is_empty() => {
            Ok(Invocation::Client(request))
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
