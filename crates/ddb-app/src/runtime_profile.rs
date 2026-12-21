//! Resolve the same profile before startup and local IPC; checkpoint stats off RT.
use ddb_cli::ipc::Address;
use ddb_core::Player;
use ddb_plugin_api::PortableSelection;
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    sync::{mpsc, Arc},
    thread::{self, JoinHandle},
    time::Duration,
};

pub(crate) fn portable_root(
    selection: &PortableSelection,
    start: bool,
) -> io::Result<Option<PathBuf>> {
    let executable = env::current_exe()?;
    let Some(path) = ddb_vfs::resolve_portable_directory(selection, &executable)? else {
        return Ok(None);
    };
    if start {
        fs::create_dir_all(&path)?;
    }
    let canonical = ddb_vfs::canonicalize_local_path(&path)?;
    if !ddb_vfs::local_metadata(&canonical)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "The portable profile must be a directory.",
        ));
    }
    Ok(Some(canonical))
}

pub(crate) fn address(portable_root: Option<&Path>) -> io::Result<Address> {
    portable_root.map_or_else(Address::current, Address::for_profile)
}

pub(crate) struct StatisticsWriter {
    finish: mpsc::Sender<()>,
    worker: Option<JoinHandle<io::Result<()>>>,
}

impl StatisticsWriter {
    pub(crate) fn start(player: Arc<Player>, path: PathBuf) -> io::Result<Self> {
        // A broken file remains untouched. Do not start a checkpoint writer
        // if the existing durable state is unreadable.
        player.load_track_statistics(&path)?;
        let mut written = player.statistics_revision();
        let (finish, pending) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("play-statistics".into())
            .spawn(move || loop {
                let finishing = !matches!(
                    pending.recv_timeout(Duration::from_secs(300)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );
                let changed = player.statistics_revision();
                if changed != written {
                    match player.save_track_statistics(&path) {
                        Ok(()) => written = changed,
                        Err(error) if finishing => return Err(error),
                        Err(error) => {
                            eprintln!("deadbeef-ng: could not checkpoint play statistics: {error}")
                        }
                    }
                }
                if finishing {
                    return Ok(());
                }
            })?;
        Ok(Self {
            finish,
            worker: Some(worker),
        })
    }

    pub(crate) fn finish(mut self) -> io::Result<()> {
        let _ = self.finish.send(());
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| io::Error::other("The play statistics worker stopped unexpectedly."))?
        } else {
            Ok(())
        }
    }
}

impl Drop for StatisticsWriter {
    fn drop(&mut self) {
        let _ = self.finish.send(());
    }
}
