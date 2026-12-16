//! One owner for the final checkpoint. GTK must run attempts off-thread and
//! keep the application open during I/O. A written checkpoint is not a
//! producer seal; this module does not itself authorize closing the window.
use crate::session_startup::{Notice, SessionSaveError, SessionSaveTarget};
use ddb_core::Player;
use std::{
    io,
    sync::{Condvar, Mutex, MutexGuard},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FailureId(u64);

#[derive(Debug)]
pub(crate) enum ExitAttempt {
    InFlight,
    Rejected,
    /// Successful checkpoint at the checked Core/FS publication boundary.
    /// Not a promise that IPC, MPRIS, audio or background editors are closed.
    Saved,
    NoWrite {
        failure: FailureId,
        notice: Notice,
    },
    Stale {
        failure: FailureId,
    },
    Failed {
        failure: FailureId,
        error: SessionSaveError,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Ready,
    Staying,
    Working,
    Failure { id: FailureId, retryable: bool },
    Saved,
    Discarded,
    FinishedUnattended,
}

struct State {
    next_id: u64,
    phase: Phase,
}

pub(crate) struct SessionExit {
    target: Option<SessionSaveTarget>,
    disabled: Notice,
    state: Mutex<State>,
    finished: Condvar,
}

impl SessionExit {
    pub(crate) fn new(target: Option<SessionSaveTarget>, notice: Option<Notice>) -> Self {
        Self {
            target,
            disabled: notice.unwrap_or(Notice::LocationUnavailable),
            state: Mutex::new(State {
                next_id: 0,
                phase: Phase::Ready,
            }),
            finished: Condvar::new(),
        }
    }

    #[cfg(feature = "gtk4")]
    pub(crate) fn has_target(&self) -> bool {
        self.target.is_some()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// Run on a blocking worker, not the GTK main context.
    pub(crate) fn try_save(&self, player: &Player) -> ExitAttempt {
        self.attempt(player, None)
    }

    /// Only the still-displayed failure can authorize a retry. There is
    /// no retry for a deliberately disabled startup or a replaced target.
    pub(crate) fn retry(&self, player: &Player, failure: FailureId) -> ExitAttempt {
        self.attempt(player, Some(failure))
    }

    fn attempt(&self, player: &Player, retry: Option<FailureId>) -> ExitAttempt {
        let id = {
            let mut state = self.lock();
            match (state.phase, retry) {
                (Phase::Working, _) => return ExitAttempt::InFlight,
                (Phase::Ready | Phase::Staying, None) => {}
                (
                    Phase::Failure {
                        id,
                        retryable: true,
                    },
                    Some(requested),
                ) if id == requested => {}
                _ => return ExitAttempt::Rejected,
            }
            let Some(next) = state.next_id.checked_add(1) else {
                return ExitAttempt::Rejected;
            };
            state.next_id = next;
            state.phase = Phase::Working;
            FailureId(next)
        };

        let (reply, retryable) = match self
            .target
            .as_ref()
            .map(|target| target.save_checked(player))
        {
            None => (
                ExitAttempt::NoWrite {
                    failure: id,
                    notice: self.disabled,
                },
                false,
            ),
            Some(Ok(())) => (ExitAttempt::Saved, false),
            Some(Err(SessionSaveError::Stale)) => (ExitAttempt::Stale { failure: id }, true),
            #[cfg(target_os = "linux")]
            Some(Err(error @ SessionSaveError::TargetChanged(_))) => {
                (ExitAttempt::Failed { failure: id, error }, false)
            }
            Some(Err(error)) => (ExitAttempt::Failed { failure: id, error }, true),
        };

        self.lock().phase = if matches!(reply, ExitAttempt::Saved) {
            Phase::Saved
        } else {
            Phase::Failure { id, retryable }
        };
        self.finished.notify_all();
        reply
    }

    pub(crate) fn stay(&self, failure: FailureId) -> bool {
        self.answer(failure, Phase::Staying)
    }

    /// The frontend is responsible for an explicit affirmative confirmation.
    /// A stale dialog, success, pending attempt or exit request alone cannot
    /// discard this session.
    pub(crate) fn confirm_discard(&self, failure: FailureId) -> bool {
        self.answer(failure, Phase::Discarded)
    }

    fn answer(&self, failure: FailureId, next: Phase) -> bool {
        let mut state = self.lock();
        if !matches!(state.phase, Phase::Failure { id, .. } if id == failure) {
            return false;
        }
        state.phase = next;
        true
    }

    /// The process-exit fallback is used by headless/forced paths without a
    /// normal GTK attempt, after existing worker teardown. A normal attempt
    /// already saved/discarded, or left an issue for the user, so this cannot
    /// re-run or overwrite its decision.
    pub(crate) fn finish_unattended(&self, player: &Player) -> io::Result<()> {
        let mut state = self.lock();
        while state.phase == Phase::Working {
            state = self
                .finished
                .wait(state)
                .unwrap_or_else(|err| err.into_inner());
        }
        match state.phase {
            Phase::Ready => state.phase = Phase::FinishedUnattended,
            Phase::Saved | Phase::Discarded => return Ok(()),
            Phase::FinishedUnattended => {
                return Err(io::Error::other("session exit was already finalized"));
            }
            Phase::Failure { .. } | Phase::Staying => {
                return Err(io::Error::other(
                    "playback session was not saved; the pre-close issue was not resolved",
                ));
            }
            Phase::Working => unreachable!("the in-flight checkpoint was already awaited"),
        }
        drop(state);
        self.target
            .as_ref()
            .map_or(Ok(()), |target| target.save(player))
            .map_err(io::Error::other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use crate::session_startup::SessionStartup;

    #[test]
    fn disabled_startup_never_authorizes_implicit_discard_or_retry() {
        let player = Player::new();
        let exit = SessionExit::new(None, Some(Notice::Unreadable));
        let ExitAttempt::NoWrite {
            failure: first,
            notice: Notice::Unreadable,
        } = exit.try_save(&player)
        else {
            panic!("unreadable startup must remain explicitly write-disabled");
        };
        assert!(matches!(exit.retry(&player, first), ExitAttempt::Rejected));
        assert!(exit.stay(first));
        let ExitAttempt::NoWrite {
            failure: second, ..
        } = exit.try_save(&player)
        else {
            panic!("another explicit Quit must show the no-write decision again");
        };
        assert_ne!(first, second);
        assert!(!exit.confirm_discard(first));
        assert!(exit.confirm_discard(second));
        assert!(!exit.confirm_discard(second));
        assert!(exit.finish_unattended(&player).is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_saved_checkpoint_has_no_second_tail_writer() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("session.json");
        let SessionStartup {
            player,
            save_target,
            notice,
        } = SessionStartup::load(Some(path.clone()));
        let exit = SessionExit::new(save_target, notice);
        assert!(matches!(exit.try_save(&player), ExitAttempt::Saved));
        std::fs::write(&path, b"updated after the first checkpoint")?;
        exit.finish_unattended(&player)?;
        assert_eq!(std::fs::read(path)?, b"updated after the first checkpoint");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn external_replacement_is_a_permanent_failure_of_the_loaded_authority() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("session.json");
        Player::new().save_session(&path)?;
        let SessionStartup {
            player,
            save_target,
            notice,
        } = SessionStartup::load(Some(path.clone()));
        let exit = SessionExit::new(save_target, notice);
        std::fs::write(&path, b"external edits")?;
        let ExitAttempt::Failed {
            failure,
            error: SessionSaveError::TargetChanged(_),
        } = exit.try_save(&player)
        else {
            panic!("an external edit cannot be implicitly accepted");
        };
        assert!(matches!(
            exit.retry(&player, failure),
            ExitAttempt::Rejected
        ));
        assert!(exit.stay(failure));
        assert!(exit.finish_unattended(&player).is_err());
        assert_eq!(std::fs::read(path)?, b"external edits");
        Ok(())
    }
}
