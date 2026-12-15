//! Run the optional desktop inhibitor independently of GTK, MPRIS and audio.

use ddb_core::{Control, PlaybackStatus, Player};
use ddb_desktop::inhibit::SleepInhibitor;
use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

fn requested(enabled: bool, status: PlaybackStatus) -> bool {
    enabled && status == PlaybackStatus::Playing
}

pub fn start(
    player: Arc<Player>,
    stop: Arc<AtomicBool>,
    enabled: Arc<AtomicBool>,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("desktop-sleep-inhibitor".into())
        .spawn(move || {
            let events = player.subscribe(16);
            let mut lease = SleepInhibitor::new();
            let mut previously_requested = false;
            let mut retry = Instant::now();
            let mut reported_unavailable = false;
            while !stop.load(Ordering::Acquire) {
                let want = requested(
                    enabled.load(Ordering::Acquire),
                    player.snapshot().playhead.status,
                );
                let now = Instant::now();
                if want != previously_requested || (want && now >= retry) {
                    if want {
                        if lease.set_playing(true).is_none() && !reported_unavailable {
                            eprintln!(
                                "deadbeef-rs: no desktop service granted playback sleep inhibition"
                            );
                            reported_unavailable = true;
                        }
                        retry = Instant::now() + Duration::from_secs(2);
                    } else {
                        lease.release();
                        reported_unavailable = false;
                    }
                    previously_requested = want;
                }
                let _ = events.recv_timeout(Duration::from_millis(50));
                // Coalesce the playback position updates. The policy reads the current
                // snapshot on every cycle rather than depending on all transitions.
                let _ = events.try_iter().take(16).count();
            }
            lease.release();
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_awake_only_for_enabled_playing_not_buffering_or_paused() {
        for state in [
            PlaybackStatus::Stopped,
            PlaybackStatus::Buffering,
            PlaybackStatus::Paused,
        ] {
            assert!(!requested(true, state));
        }
        assert!(requested(true, PlaybackStatus::Playing));
        assert!(!requested(false, PlaybackStatus::Playing));
    }
}
