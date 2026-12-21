//! Opt-in browser control for a single explicitly bound local address.

use base64::{engine::general_purpose::STANDARD, Engine};
use ddb_cli::{Invocation, PlaylistSelector, RepeatSetting, Request, ShuffleSetting, Volume};
use ddb_core::{
    tf::{Context, Program},
    Command, Control, LoopMode, PlaybackStatus, Player, QueueChange, SeekTarget, ShuffleMode,
};
use std::{
    io::{self, Read, Write},
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    os::unix::fs::{MetadataExt, PermissionsExt},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tungstenite::{
    protocol::{Role, WebSocketConfig},
    Message, WebSocket,
};

const MAX_CLIENTS: usize = 8;
const MAX_HEADER: usize = 8 * 1024;
const MAX_REQUEST_BYTES: usize = 256 * 1024;
const TICK: Duration = Duration::from_millis(200);
const INITIAL_TIMEOUT: Duration = Duration::from_secs(3);
const AUTH_TIME: Duration = Duration::from_secs(3);
const MAX_SESSION: Duration = Duration::from_secs(600);
const BASE: &str = include_str!("index.html");
const SCRIPT: &str = include_str!("control.js");

pub struct Prepared {
    listener: TcpListener,
    secret: [u8; 32],
}

fn input(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

fn allowed_bind(ip: IpAddr) -> bool {
    ip.is_loopback()
        || match ip {
            IpAddr::V4(v4) => v4.is_private(),
            IpAddr::V6(v6) => v6.segments()[0] & 0xfe00 == 0xfc00,
        }
}

impl Prepared {
    pub fn new(options: ddb_cli::RemoteOptions) -> io::Result<Self> {
        if !allowed_bind(options.bind.ip()) {
            return Err(input("remote bind requires one loopback or private LAN address; wildcard and public IPs are not allowed"));
        }
        let path = if options.token_file.is_absolute() {
            options.token_file
        } else {
            std::env::current_dir()?.join(options.token_file)
        };
        let file = ddb_vfs::GuardedLocalFile::read(&path, 66)?;
        let metadata = file.open_metadata()?;
        if metadata.permissions().mode() & 0o077 != 0 || metadata.nlink() != 1 {
            return Err(input(
                "remote token must be a regular, unshared private file (0600)",
            ));
        }
        let token = std::str::from_utf8(file.bytes())
            .map_err(|_| input("remote token must contain 64 hexadecimal digits"))?;
        let token = token
            .strip_suffix("\r\n")
            .or_else(|| token.strip_suffix('\n'))
            .unwrap_or(token);
        let mut secret = [0; 32];
        hex::decode_to_slice(token, &mut secret).map_err(|_| {
            input("remote token must contain 32 random bytes as 64 hexadecimal digits")
        })?;
        let listener = TcpListener::bind(options.bind)?;
        listener.set_nonblocking(true)?;
        Ok(Self { listener, secret })
    }

    pub fn start(self, player: Arc<Player>, stop: Arc<AtomicBool>) -> io::Result<JoinHandle<()>> {
        let address = self.listener.local_addr()?;
        eprintln!("deadbeef-ng: optional remote control listening at http://{address}/");
        if !address.ip().is_loopback() {
            eprintln!("deadbeef-ng: LAN remote is unencrypted; use only a trusted private network");
        }
        thread::Builder::new()
            .name("remote-control".into())
            .spawn(move || {
                let mut clients: Vec<JoinHandle<()>> = Vec::new();
                while !stop.load(Ordering::Acquire) {
                    clients.retain(|client| !client.is_finished());
                    match self.listener.accept() {
                        Ok((stream, _)) if clients.len() < MAX_CLIENTS => {
                            let player = player.clone();
                            let stop = stop.clone();
                            let secret = self.secret;
                            if let Ok(worker) = thread::Builder::new()
                                .name("remote-client".into())
                                .spawn(move || {
                                    let _ = serve(stream, address, secret, &player, stop);
                                })
                            {
                                clients.push(worker);
                            }
                        }
                        Ok(_) => thread::sleep(Duration::from_millis(100)),
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(100))
                        }
                        Err(_) => break,
                    }
                }
                drop(self.listener);
                for client in clients {
                    let _ = client.join();
                }
            })
    }
}

struct TimedIo {
    stream: TcpStream,
    stop: Arc<AtomicBool>,
    deadline: Instant,
    remaining: usize,
}

impl Read for TimedIo {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let timeout = self
            .deadline
            .saturating_duration_since(Instant::now())
            .min(TICK);
        if timeout.is_zero() || self.stop.load(Ordering::Acquire) || self.remaining == 0 {
            return Ok(0);
        }
        self.stream.set_read_timeout(Some(timeout))?;
        let limit = buf.len().min(self.remaining);
        let read = self.stream.read(&mut buf[..limit])?;
        self.remaining -= read;
        Ok(read)
    }
}

impl Write for TimedIo {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.stop.load(Ordering::Acquire) || Instant::now() >= self.deadline {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

fn transient(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    )
}

fn header<'a>(headers: &[httparse::Header<'a>], name: &str) -> io::Result<Option<&'a str>> {
    let mut values = headers.iter().filter(|h| h.name.eq_ignore_ascii_case(name));
    let value = values
        .next()
        .map(|header| std::str::from_utf8(header.value))
        .transpose()
        .map_err(|_| input("HTTP header is not text"))?;
    if values.next().is_some() {
        return Err(input("duplicate HTTP header"));
    }
    Ok(value)
}

enum Route<'a> {
    Page,
    Script,
    Socket(&'a str),
    NotFound,
}

fn route<'a>(req: &httparse::Request<'_, 'a>, host: &str, origin: &str) -> io::Result<Route<'a>> {
    let headers = &*req.headers;
    if req.method != Some("GET")
        || req.version != Some(1)
        || header(headers, "Host")? != Some(host)
        || header(headers, "Content-Length")?.is_some_and(|n| n != "0")
        || header(headers, "Transfer-Encoding")?.is_some()
        || header(headers, "Origin")?.is_some_and(|seen| seen != origin)
    {
        return Err(input("unapproved HTTP method, host, origin or body"));
    }
    Ok(match req.path {
        Some("/") => Route::Page,
        Some("/control.js") => Route::Script,
        Some("/control") => {
            let key = header(headers, "Sec-WebSocket-Key")?
                .ok_or_else(|| input("missing WebSocket key"))?;
            let mut decoded = [0; 16];
            if header(headers, "Origin")? != Some(origin)
                || !header(headers, "Upgrade")?.is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
                || !header(headers, "Connection")?.is_some_and(|v| {
                    v.split(',')
                        .any(|p| p.trim().eq_ignore_ascii_case("upgrade"))
                })
                || header(headers, "Sec-WebSocket-Version")? != Some("13")
                || STANDARD.decode_slice(key, &mut decoded).ok() != Some(decoded.len())
            {
                return Err(input("invalid WebSocket upgrade"));
            }
            Route::Socket(key)
        }
        _ => Route::NotFound,
    })
}

fn response(io: &mut TimedIo, status: &str, mime: &str, body: &str, host: &str) -> io::Result<()> {
    write!(io,
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nCross-Origin-Resource-Policy: same-origin\r\nContent-Security-Policy: default-src 'none'; script-src 'self'; connect-src ws://{host}; base-uri 'none'; form-action 'none'; frame-ancestors 'none'\r\n\r\n{body}",
        body.len()
    )
}

fn upgrade_key(key: &str) -> String {
    // RFC 6455 fixes SHA-1 here only for protocol compatibility, never authentication.
    let mut digest = ring::digest::Context::new(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY);
    digest.update(key.as_bytes());
    digest.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    STANDARD.encode(digest.finish())
}

fn serve(
    stream: TcpStream,
    address: SocketAddr,
    secret: [u8; 32],
    player: &Player,
    stop: Arc<AtomicBool>,
) -> io::Result<()> {
    stream.set_write_timeout(Some(TICK))?;
    let mut io = TimedIo {
        stream,
        stop,
        deadline: Instant::now() + INITIAL_TIMEOUT,
        remaining: MAX_REQUEST_BYTES,
    };
    let host = address.to_string();
    let origin = format!("http://{host}");
    let mut bytes = Vec::new();
    let mut chunk = [0; 1024];
    let header_end = loop {
        let n = match io.read(&mut chunk) {
            Err(err) if transient(&err) => continue,
            value => value?,
        };
        if n == 0 {
            return Ok(());
        }
        bytes.extend_from_slice(&chunk[..n]);
        if let Some(i) = bytes.windows(4).position(|p| p == b"\r\n\r\n") {
            if i + 4 <= MAX_HEADER {
                break i + 4;
            }
        }
        if bytes.len() >= MAX_HEADER {
            return response(
                &mut io,
                "431 Request Header Fields Too Large",
                "text/plain",
                "",
                &host,
            );
        }
    };
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut req = httparse::Request::new(&mut headers);
    if !matches!(req.parse(&bytes[..header_end]), Ok(httparse::Status::Complete(n)) if n == header_end)
    {
        return response(&mut io, "400 Bad Request", "text/plain", "", &host);
    }
    match route(&req, &host, &origin) {
        Ok(Route::Page) => response(&mut io, "200 OK", "text/html; charset=utf-8", BASE, &host),
        Ok(Route::Script) => response(
            &mut io,
            "200 OK",
            "text/javascript; charset=utf-8",
            SCRIPT,
            &host,
        ),
        Ok(Route::NotFound) => response(&mut io, "404 Not Found", "text/plain", "", &host),
        Err(_) => response(&mut io, "403 Forbidden", "text/plain", "", &host),
        Ok(Route::Socket(key)) => {
            let accept = upgrade_key(key);
            write!(io, "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n")?;
            let config = WebSocketConfig {
                max_message_size: Some(256),
                max_frame_size: Some(256),
                write_buffer_size: 0,
                max_write_buffer_size: 4096,
                ..Default::default()
            };
            io.deadline = Instant::now() + AUTH_TIME;
            let mut ws = WebSocket::from_partially_read(
                io,
                bytes[header_end..].to_vec(),
                Role::Server,
                Some(config),
            );
            control(&mut ws, player, &secret);
            Ok(())
        }
    }
}

fn authentic(message: &str, secret: &[u8; 32]) -> bool {
    let Some(token) = message.strip_prefix("auth ") else {
        return false;
    };
    let mut got = [0; 32];
    hex::decode_to_slice(token, &mut got).is_ok() && bool::from(got.ct_eq(secret))
}

fn control(ws: &mut WebSocket<TimedIo>, player: &Player, secret: &[u8; 32]) {
    let mut authorized = false;
    let mut last = None;
    loop {
        match ws.read() {
            Err(tungstenite::Error::Io(err)) if transient(&err) => continue,
            Ok(Message::Text(text)) if !authorized => {
                if !authentic(&text, secret) {
                    break;
                }
                authorized = true;
                ws.get_mut().deadline = Instant::now() + MAX_SESSION;
                if ws
                    .send(Message::Text("{\"authenticated\":true}".into()))
                    .is_err()
                {
                    break;
                }
            }
            Ok(Message::Text(text)) => {
                let now = Instant::now();
                const MIN_INTERVAL: Duration = Duration::from_millis(200);
                if let Some(remaining) = last.and_then(|at: Instant| MIN_INTERVAL.checked_sub(now.duration_since(at))).filter(|left| !left.is_zero()) {
                    let response = serde_json::json!({
                        "error": "Command rate limit exceeded; wait before trying again.",
                        "code": "rate_limit",
                        "retry_after_ms": remaining.as_millis().max(1),
                    });
                    if ws.send(Message::Text(response.to_string())).is_err() {
                        break;
                    }
                    // A throttled line neither executes nor resets the rate
                    // timer, auth deadline, or fixed maximum session lifetime.
                    continue;
                }
                last = Some(now);
                if ws
                    .send(Message::Text(command(player, &text).to_string()))
                    .is_err()
                {
                    break;
                }
            }
            Ok(Message::Ping(_)) if authorized => {
                if ws.flush().is_err() {
                    break;
                }
            }
            _ => break,
        }
    }
    let _ = ws.close(None);
}

fn cli(name: &str, argument: Option<&str>) -> io::Result<Request> {
    let args = std::iter::once(name.to_owned()).chain(argument.map(str::to_owned));
    match ddb_cli::parse(args) {
        Ok(Invocation::Client(request)) => Ok(request),
        _ => Err(input("invalid command argument")),
    }
}

fn pos(value: &str) -> io::Result<usize> {
    value
        .parse::<usize>()
        .ok()
        .and_then(|number| number.checked_sub(1))
        .ok_or_else(|| input("expected a positive one-based index"))
}

fn command(player: &Player, text: &str) -> serde_json::Value {
    run_command(player, text).unwrap_or_else(|error| serde_json::json!({"error":error.to_string()}))
}

fn run_command(player: &Player, text: &str) -> io::Result<serde_json::Value> {
    use serde_json::json;
    if text.len() > 4096 || text.chars().any(char::is_control) {
        return Err(input("remote command exceeds limits"));
    }
    let (name, raw) = text
        .split_once(' ')
        .map_or((text, ""), |(name, argument)| (name, argument.trim()));
    let snapshot = player.snapshot();
    let head = snapshot.playhead;
    let action = match (name, raw) {
        ("status", "") => None,
        ("play", "") => Some(Command::Play),
        ("pause", "") => Some(Command::Pause),
        ("toggle", "") => Some(Command::Toggle),
        ("stop", "") => Some(Command::Stop),
        ("next", "") => Some(Command::Next),
        ("prev", "") => Some(Command::Prev),
        ("seek", value) => {
            let seconds = value
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite() && n.abs() <= 86_400.0)
                .filter(|_| head.seekable && head.rate_hz != 0)
                .ok_or_else(|| input("not a valid seek"))?;
            let frames = (seconds * f64::from(head.rate_hz)).round();
            Some(Command::Seek {
                epoch: head.epoch,
                target: if value.starts_with(['+', '-']) {
                    SeekTarget::RelativeFrames(frames as i64)
                } else {
                    SeekTarget::AbsoluteFrames(frames as u64)
                },
            })
        }
        ("playlists", "") => {
            let playlists = snapshot.tabs.iter().take(256).enumerate().map(|(i, tab)|
                json!({"index":i+1,"name":tab.title.chars().take(256).collect::<String>(),"tracks":tab.entries.len(),"active":snapshot.active==Some(tab.id)})
            ).collect::<Vec<_>>();
            return Ok(json!({"playlists":playlists,"truncated":snapshot.tabs.len()>256}));
        }
        ("select-playlist", value) => {
            let Request::SelectPlaylist(selector) = cli("--select-playlist", Some(value))? else {
                return Err(input("invalid playlist"));
            };
            let target = match selector {
                PlaylistSelector::Index(i) => snapshot.tabs.get(i),
                PlaylistSelector::Name(name) => {
                    let mut matching = snapshot.tabs.iter().filter(|tab| tab.title == name);
                    let first = matching.next();
                    if matching.next().is_some() {
                        return Err(input("playlist name is ambiguous"));
                    }
                    first
                }
            }
            .ok_or_else(|| input("playlist does not exist"))?;
            player.activate_playlist(target.id)?;
            None
        }
        ("queue", "") => {
            return Ok(json!({"queue":snapshot.queue.iter().take(256).enumerate()
            .map(|(i,id)| json!({"index":i+1,"entry":id.0})).collect::<Vec<_>>(),
            "truncated":snapshot.queue.len()>256}))
        }
        ("queue-add", value) => {
            let index = pos(value)?;
            let tab = snapshot
                .tabs
                .iter()
                .find(|tab| snapshot.active == Some(tab.id))
                .ok_or_else(|| input("no active playlist"))?;
            let row = tab
                .entries
                .get(index)
                .ok_or_else(|| input("playlist row does not exist"))?;
            player.edit_playback_queue(
                tab.id,
                tab.revision,
                &[row.id],
                ddb_core::PlaybackQueueEdit::PlayLater,
            )?;
            None
        }
        ("queue-remove", value) => Some(Command::EditPlaybackQueue {
            expected: snapshot.queue.clone(),
            edit: QueueChange::Remove {
                positions: vec![pos(value)?],
            },
        }),
        ("queue-move", value) => {
            let mut fields = value.split_ascii_whitespace();
            let from = fields
                .next()
                .map(pos)
                .transpose()?
                .ok_or_else(|| input("expected two queue positions"))?;
            let to = fields
                .next()
                .map(pos)
                .transpose()?
                .ok_or_else(|| input("expected two queue positions"))?;
            if fields.next().is_some() {
                return Err(input("expected two queue positions"));
            }
            Some(Command::EditPlaybackQueue {
                expected: snapshot.queue.clone(),
                edit: QueueChange::Move { from, to },
            })
        }
        ("queue-clear", "") => Some(Command::EditPlaybackQueue {
            expected: snapshot.queue.clone(),
            edit: QueueChange::Clear,
        }),
        ("shuffle", value) => match cli("--shuffle", Some(value))? {
            Request::SetShuffle(value) => Some(Command::SetShuffle(match value {
                ShuffleSetting::Off => ShuffleMode::None,
                ShuffleSetting::Tracks => ShuffleMode::Tracks,
                ShuffleSetting::Albums => ShuffleMode::Albums,
                ShuffleSetting::Folders => ShuffleMode::Folders,
                ShuffleSetting::Random => ShuffleMode::RandomTracks,
                ShuffleSetting::AllPlaylists => ShuffleMode::AllPlaylists,
            })),
            _ => return Err(input("invalid shuffle mode")),
        },
        ("repeat", value) => match cli("--repeat", Some(value))? {
            Request::SetRepeat(value) => Some(Command::SetLoop(match value {
                RepeatSetting::Off => LoopMode::None,
                RepeatSetting::Track => LoopMode::Track,
                RepeatSetting::Album => LoopMode::Album,
                RepeatSetting::Playlist => LoopMode::Playlist,
            })),
            _ => return Err(input("invalid repeat mode")),
        },
        ("volume", value) => {
            let Request::Volume(volume) = cli("--volume", (!value.is_empty()).then_some(value))?
            else {
                return Err(input("invalid volume"));
            };
            volume
                .resolve(head.linear_gain)
                .map_err(io::Error::other)?
                .map(Command::SetGain)
        }
        ("nowplaying", expression) => {
            let track = snapshot.playing.as_deref().filter(|_| {
                matches!(
                    head.status,
                    PlaybackStatus::Playing | PlaybackStatus::Paused
                )
            });
            let text = if let Some(track) = track {
                let format = if expression.is_empty() {
                    "[%artist% - ]%title%"
                } else {
                    expression
                };
                Program::compile(format)?
                    .render_with_observed_media(
                        &Context {
                            track: Some(track),
                            statistics: Some(player.track_statistics(&track.key)),
                            playing: head.status == PlaybackStatus::Playing,
                            paused: head.status == PlaybackStatus::Paused,
                            position_frames: Some(head.position_frames),
                            rate: head.rate_hz,
                            channels: head.source_format.map(|format| format.channels),
                            playback_bitrate: head.source_file_kbps,
                            ..Context::default()
                        },
                        head.source_codec,
                    )?
                    .text
            } else {
                String::new()
            };
            return Ok(json!({"nowplaying":text}));
        }
        _ => return Err(input("unsupported command")),
    };
    if let Some(action) = action {
        player.apply(action)?;
    }
    let snapshot = player.snapshot();
    let head = snapshot.playhead;
    let scale = f64::from(head.rate_hz);
    let position = (scale > 0.0).then(|| head.position_frames as f64 / scale);
    let duration = head
        .length_frames
        .filter(|_| scale > 0.0)
        .map(|len| len as f64 / scale);
    Ok(json!({
        "state": format!("{:?}", head.status), "position":position, "duration":duration,
        "seekable":head.seekable, "volume":Volume::display_percent(head.linear_gain),
        "volume_writable":head.volume_writable, "shuffle":format!("{:?}",snapshot.shuffle),
        "repeat":format!("{:?}",snapshot.loop_mode), "queue_count":snapshot.queue.len()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authenticated_burst_gets_json_and_can_continue_on_the_same_socket() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let worker = thread::spawn(move || -> io::Result<()> {
            let (stream, _) = listener.accept()?;
            stream.set_write_timeout(Some(Duration::from_secs(2)))?;
            let io = TimedIo {
                stream,
                stop: Arc::new(AtomicBool::new(false)),
                deadline: Instant::now() + Duration::from_secs(3),
                remaining: 4096,
            };
            let mut peer = WebSocket::from_raw_socket(io, Role::Server, None);
            control(&mut peer, &Player::new(), &[0x45; 32]);
            Ok(())
        });
        let stream = TcpStream::connect(addr)?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        stream.set_write_timeout(Some(Duration::from_secs(3)))?;
        let mut peer = WebSocket::from_raw_socket(stream, Role::Client, None);
        let recv = |peer: &mut WebSocket<TcpStream>| -> io::Result<serde_json::Value> {
            let line = peer.read().map_err(io::Error::other)?.into_text().map_err(io::Error::other)?;
            serde_json::from_str(&line).map_err(io::Error::other)
        };
        peer.send(Message::Text(format!("auth {}", "45".repeat(32)))).map_err(io::Error::other)?;
        assert_eq!(recv(&mut peer)?["authenticated"], true);
        peer.send(Message::Text("status".into())).map_err(io::Error::other)?;
        peer.send(Message::Text("status".into())).map_err(io::Error::other)?;
        assert_eq!(recv(&mut peer)?["state"], "Stopped");
        assert_eq!(recv(&mut peer)?["code"], "rate_limit");
        thread::sleep(Duration::from_millis(210));
        peer.send(Message::Text("status".into())).map_err(io::Error::other)?;
        assert_eq!(recv(&mut peer)?["state"], "Stopped");
        let _ = peer.close(None);
        worker.join().unwrap()?;
        Ok(())
    }

    #[test]
    fn protocol_key_matches_the_rfc_and_token_is_required() {
        assert_eq!(
            upgrade_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
        assert!(authentic(&format!("auth {}", "18".repeat(32)), &[0x18; 32]));
        assert!(!authentic(
            &format!("auth {}", "19".repeat(32)),
            &[0x18; 32]
        ));
        assert!(!authentic("play", &[0x18; 32]));
    }

    #[test]
    fn binds_only_explicit_local_ips_and_exposes_no_file_commands() {
        for ip in ["127.0.0.1", "192.168.1.3", "::1", "fd00::3"] {
            assert!(allowed_bind(ip.parse().unwrap()));
        }
        for ip in ["0.0.0.0", "::", "8.8.8.8", "2001:4860:4860::8888"] {
            assert!(!allowed_bind(ip.parse().unwrap()));
        }
        let player = Player::new();
        assert_eq!(command(&player, "status")["state"], "Stopped");
        assert_eq!(
            command(&player, "open file:///tmp/secret")["error"],
            "unsupported command"
        );
        assert_eq!(command(&player, "seek NaN")["error"], "not a valid seek");
    }

    #[test]
    fn only_same_origin_exact_host_may_upgrade() {
        fn sockets(host: &str, origin: Option<&str>) -> bool {
            let origin_line = origin.map_or_else(String::new, |v| format!("Origin: {v}\r\n"));
            let raw = format!("GET /control HTTP/1.1\r\nHost: {host}\r\n{origin_line}Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n");
            let mut storage = [httparse::EMPTY_HEADER; 16];
            let mut request = httparse::Request::new(&mut storage);
            assert!(request.parse(raw.as_bytes()).unwrap().is_complete());
            matches!(
                route(&request, "127.0.0.1:8787", "http://127.0.0.1:8787"),
                Ok(Route::Socket(_))
            )
        }
        assert!(sockets("127.0.0.1:8787", Some("http://127.0.0.1:8787")));
        assert!(!sockets("127.0.0.1:8787", Some("https://other.example")));
        assert!(!sockets("127.0.0.1:8787", None));
        assert!(!sockets("other.example", Some("http://127.0.0.1:8787")));
    }
}
