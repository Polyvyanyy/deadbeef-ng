//! Synchronous VFS callers get a deadline; a kernel-blocked syscall retains
//! only one of a fixed number of worker slots. It is never cloned or retried
//! in a new detached thread. Stale queued work is discarded before I/O.
use std::{
    io::{self, ErrorKind},
    sync::{
        mpsc::{self, SyncSender, TrySendError},
        Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};

type Job = Box<dyn FnOnce() + Send + 'static>;
static FILES: OnceLock<io::Result<Pool>> = OnceLock::new();
static NETWORK: OnceLock<io::Result<Pool>> = OnceLock::new();

struct Pool(SyncSender<Job>);
impl Pool {
    fn new(name: &str, workers: usize) -> io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel::<Job>(workers);
        let rx = Arc::new(Mutex::new(rx));
        for i in 0..workers {
            let rx = Arc::clone(&rx);
            thread::Builder::new()
                .name(format!("{name}-{i}"))
                .spawn(move || loop {
                    let recv = rx.lock().unwrap_or_else(|p| p.into_inner()).recv();
                    match recv {
                        Ok(job) => job(),
                        Err(_) => break,
                    }
                })?;
        }
        Ok(Self(tx))
    }
}

fn run<T: Send + 'static>(
    pool: &OnceLock<io::Result<Pool>>,
    name: &str,
    timeout: Duration,
    operation: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let timeout_error = || {
        io::Error::new(
            ErrorKind::TimedOut,
            format!("{name} did not respond within {timeout:?}"),
        )
    };
    let start = Instant::now();
    let pool = pool
        .get_or_init(|| Pool::new(name, 4))
        .as_ref()
        .map_err(|error| io::Error::new(error.kind(), error.to_string()))?;
    let (tx, rx) = mpsc::sync_channel(1);
    let mut job: Job = Box::new(move || {
        if start.elapsed() < timeout {
            let result = operation();
            let _ = tx.send(result);
        }
    });
    loop {
        match pool.0.try_send(job) {
            Ok(()) => break,
            Err(TrySendError::Full(waiting)) => {
                let left = timeout.saturating_sub(start.elapsed());
                if left.is_zero() {
                    return Err(timeout_error());
                }
                job = waiting;
                // Short bursts of parallel imports should not be rejected
                // just because all four slots were momentarily occupied.
                thread::sleep(left.min(Duration::from_millis(5)));
            }
            Err(TrySendError::Disconnected(_)) => {
                return Err(io::Error::other(format!("{name} workers are unavailable")));
            }
        }
    }
    rx.recv_timeout(timeout.saturating_sub(start.elapsed()))
        .map_err(|e| match e {
            mpsc::RecvTimeoutError::Timeout => timeout_error(),
            mpsc::RecvTimeoutError::Disconnected if start.elapsed() >= timeout => timeout_error(),
            mpsc::RecvTimeoutError::Disconnected => {
                io::Error::other(format!("{name} operation was interrupted"))
            }
        })?
}
pub(super) fn file<T: Send + 'static>(
    timeout: Duration,
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    run(&FILES, "Media filesystem", timeout, f)
}
pub(super) fn network<T: Send + 'static>(
    timeout: Duration,
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    run(&NETWORK, "Media server", timeout, f)
}
