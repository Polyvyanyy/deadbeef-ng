//! Private Unix listener with a bounded request and response per connection.

use crate::Request;
use nix::{
    fcntl::{Flock, FlockArg},
    sys::socket::{getsockopt, sockopt::PeerCredentials},
    unistd::geteuid,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    time::Duration,
};

const VERSION: u8 = 1;
const LIMIT: usize = 1024 * 1024;
const TIMEOUT: Duration = Duration::from_millis(600);
// A bulk media import can take tens of seconds. Only its reply gets a
// larger budget; authentication and input framing retain the short timeout.
const IMPORT_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Serialize, Deserialize)]
struct Envelope<T> {
    version: u8,
    value: T,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Reply {
    Text(String),
    Error(String),
}

#[derive(Clone, Debug)]
pub struct Address {
    socket: PathBuf,
    lock: PathBuf,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

impl Address {
    pub fn current() -> io::Result<Self> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "XDG_RUNTIME_DIR is not set"))?;
        Self::under(Path::new(&runtime))
    }

    pub fn under(runtime: &Path) -> io::Result<Self> {
        Self::under_name(runtime, "deadbeef-ng")
    }

    /// Isolate a canonical portable profile from all other instances while
    /// keeping its socket under the caller's private XDG runtime directory.
    pub fn for_profile(profile: &Path) -> io::Result<Self> {
        if !profile.is_absolute() {
            return Err(invalid("portable profile must be an absolute directory"));
        }
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "XDG_RUNTIME_DIR is not set"))?;
        let mut hasher = DefaultHasher::new();
        profile.hash(&mut hasher);
        let name = format!("deadbeef-ng-p-{:016x}", hasher.finish());
        Self::under_name(Path::new(&runtime), &name)
    }

    fn under_name(runtime: &Path, name: &str) -> io::Result<Self> {
        if !runtime.is_absolute() {
            return Err(invalid("runtime directory must be absolute"));
        }
        ensure_private_directory(runtime)?;
        let preferred = runtime.join(name);
        let fallback = !socket_path_fits(&preferred.join("control.sock"));
        let directory = if fallback {
            let mut key = DefaultHasher::new();
            (runtime, name).hash(&mut key);
            Path::new("/tmp").join(format!(
                "ddb-rs-{}-{:016x}", geteuid().as_raw(), key.finish()
            ))
        } else {
            preferred
        };
        match DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        ensure_private_directory(&directory)?;
        if fallback && fs::symlink_metadata(&directory)?.mode() & 0o777 != 0o700 {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "unsafe IPC fallback directory mode"));
        }
        Ok(Self {
            socket: directory.join("control.sock"),
            lock: directory.join("instance.lock"),
        })
    }

    pub fn path(&self) -> &Path {
        &self.socket
    }

    pub fn send(&self, request: Request) -> io::Result<Reply> {
        let mut stream = UnixStream::connect(&self.socket)?;
        prepare(&stream)?;
        let timeout = match request {
            Request::SelectOutput { .. } => Duration::from_secs(15),
            Request::Open { .. } | Request::QueuePlaylist { .. } => IMPORT_TIMEOUT,
            _ => TIMEOUT,
        };
        write_frame(&mut stream, request)?;
        read_frame_timeout(&mut stream, timeout)
    }

    pub fn listen(&self) -> io::Result<Server> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(&self.lock)?;
        let meta = lock.metadata()?;
        if !meta.is_file()
            || meta.uid() != geteuid().as_raw()
            || meta.mode() & 0o077 != 0
            || meta.nlink() != 1
        {
            return Err(invalid("unsafe instance lock"));
        }
        let lock = Flock::lock(lock, FlockArg::LockExclusiveNonblock).map_err(|(_, err)| {
            if err == nix::errno::Errno::EWOULDBLOCK {
                io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "another instance is starting or running",
                )
            } else {
                io::Error::from_raw_os_error(err as i32)
            }
        })?;
        match fs::symlink_metadata(&self.socket) {
            Ok(meta) if meta.file_type().is_socket() && meta.uid() == geteuid().as_raw() => {
                match UnixStream::connect(&self.socket) {
                    Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                        fs::remove_file(&self.socket)?
                    }
                    Ok(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::AddrInUse,
                            "another control socket is active",
                        ))
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(_) => return Err(invalid("unsafe control socket path")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let listener = UnixListener::bind(&self.socket)?;
        let server = Server {
            listener,
            socket: self.socket.clone(),
            _lock: lock,
        };
        fs::set_permissions(&server.socket, fs::Permissions::from_mode(0o600))?;
        server.listener.set_nonblocking(true)?;
        Ok(server)
    }
}

fn socket_path_fits(path: &Path) -> bool {
    // sockaddr_un::sun_path also needs its terminating NUL. Byte length,
    // not Unicode character count, is the kernel's relevant bound.
    const SIZE: usize = std::mem::size_of::<nix::libc::sockaddr_un>()
        - std::mem::offset_of!(nix::libc::sockaddr_un, sun_path);
    path.as_os_str().as_bytes().len() < SIZE
}

fn ensure_private_directory(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.uid() != geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe runtime directory",
        ));
    }
    Ok(())
}

fn prepare(stream: &UnixStream) -> io::Result<()> {
    let peer =
        getsockopt(stream, PeerCredentials).map_err(|e| io::Error::from_raw_os_error(e as i32))?;
    if peer.uid() != geteuid().as_raw() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unexpected peer",
        ));
    }
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))
}

fn write_frame<T: Serialize>(stream: &mut UnixStream, value: T) -> io::Result<()> {
    let payload = serde_json::to_vec(&Envelope {
        version: VERSION,
        value,
    })?;
    if payload.len() > LIMIT {
        return Err(invalid("control frame too large"));
    }
    stream.write_all(&(payload.len() as u32).to_be_bytes())?;
    stream.write_all(&payload)
}

fn read_frame<T: DeserializeOwned>(stream: &mut UnixStream) -> io::Result<T> {
    read_frame_timeout(stream, TIMEOUT)
}

fn read_frame_timeout<T: DeserializeOwned>(stream: &mut UnixStream, timeout: Duration) -> io::Result<T> {
    let deadline = std::time::Instant::now() + timeout;
    let mut header = [0u8; 4];
    read_bounded(stream, &mut header, deadline)?;
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > LIMIT {
        return Err(invalid("invalid control frame length"));
    }
    let mut bytes = vec![0; len];
    read_bounded(stream, &mut bytes, deadline)?;
    let frame: Envelope<T> = serde_json::from_slice(&bytes)?;
    if frame.version != VERSION {
        return Err(invalid("unsupported control protocol version"));
    }
    Ok(frame.value)
}

fn read_bounded(stream: &mut UnixStream, mut buf: &mut [u8], deadline: std::time::Instant) -> io::Result<()> {
    while !buf.is_empty() {
        let remaining = deadline
            .checked_duration_since(std::time::Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "control frame timed out"))?;
        stream.set_read_timeout(Some(remaining))?;
        match stream.read(buf) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub struct Server {
    listener: UnixListener,
    socket: PathBuf,
    _lock: Flock<File>,
}

impl Server {
    pub fn accept(&self) -> io::Result<Option<Connection>> {
        match self.listener.accept() {
            Ok((stream, _)) => {
                prepare(&stream)?;
                Ok(Some(Connection(stream)))
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket);
    }
}

pub struct Connection(UnixStream);

impl Connection {
    pub fn request(&mut self) -> io::Result<Request> {
        read_frame(&mut self.0)
    }
    pub fn reply(&mut self, reply: Reply) -> io::Result<()> {
        write_frame(&mut self.0, reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn release_commands_round_trip_without_losing_targeted_input() -> io::Result<()> {
        use crate::{PlaylistSelector, RepeatSetting, ShuffleSetting};
        let (mut caller, mut server) = UnixStream::pair()?;
        for request in [
            Request::QueuePlaylist {
                playlist: PlaylistSelector::Name("A: music".into()),
                items: vec![
                    "/Music/--same song.flac".into(),
                    "/Music/--same song.flac".into(),
                ],
            },
            Request::RemoveFromQueue(5),
            Request::SelectPlaylist(PlaylistSelector::Index(9)),
            Request::SetShuffle(ShuffleSetting::AllPlaylists),
            Request::SetRepeat(RepeatSetting::Album),
            Request::NowPlaying("%artist% - %title%".into()),
            Request::StartStop,
            Request::ResumeIfPaused,
            Request::ToggleWindow,
            Request::SelectOutput { backend: Some(crate::Output::Alsa), device: "hw:CARD=USB,DEV=0".into() },
        ] {
            write_frame(&mut caller, &request)?;
            assert_eq!(read_frame::<Request>(&mut server)?, request);
        }
        Ok(())
    }

    #[test]
    fn long_runtime_uses_private_short_socket_and_refuses_symlink_fallback() -> io::Result<()> {
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("ddb-long-ipc-{}-{nonce}", std::process::id()));
        DirBuilder::new().mode(0o700).create(&root)?;
        let runtime = root.join("д".repeat(70));
        DirBuilder::new().mode(0o700).create(&runtime)?;
        let server_address = Address::under(&runtime)?;
        let client_address = Address::under(&runtime)?;
        assert_eq!(server_address.path(), client_address.path());
        assert!(socket_path_fits(server_address.path()));
        let directory = server_address.path().parent().unwrap().to_owned();
        assert_eq!(fs::symlink_metadata(&directory)?.mode() & 0o777, 0o700);
        let server = server_address.listen()?;
        let recv = std::thread::spawn(move || -> io::Result<()> {
            loop {
                if let Some(mut client) = server.accept()? {
                    assert_eq!(client.request()?, Request::Status);
                    return client.reply(Reply::Text("short".into()));
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        assert_eq!(client_address.send(Request::Status)?, Reply::Text("short".into()));
        recv.join().unwrap()?;
        fs::remove_dir_all(&directory)?;
        std::os::unix::fs::symlink(&root, &directory)?;
        assert!(matches!(Address::under(&runtime), Err(error) if error.kind() == io::ErrorKind::PermissionDenied));
        fs::remove_file(directory)?;
        fs::remove_dir_all(root)
    }

    #[test]
    fn socket_round_trip_and_single_owner() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!("ddb-ipc-{}", std::process::id()));
        DirBuilder::new().mode(0o700).create(&dir)?;
        let address = Address::under(&dir)?;
        let server = address.listen()?;
        assert!(matches!(address.listen(), Err(e) if e.kind() == io::ErrorKind::AddrInUse));
        let thread = std::thread::spawn(move || -> io::Result<()> {
            for _ in 0..100 {
                if let Some(mut client) = server.accept()? {
                    assert_eq!(client.request()?, Request::Status);
                    client.reply(Reply::Text("stopped".into()))?;
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(io::Error::other("no request arrived"))
        });
        assert_eq!(
            address.send(Request::Status)?,
            Reply::Text("stopped".into())
        );
        thread.join().unwrap()?;
        assert!(!address.path().exists());
        drop(address.listen()?);
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
