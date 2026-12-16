//! One owner for the final checkpoint. GTK must run attempts off-thread and
//! keep the application open during I/O. The App caller holds its file
//! operation barrier; Core authorizes exit only after atomically sealing
//! further mutations or explicitly discarding the same reviewed state.
use crate::session_startup::{Notice, SessionSaveError, SessionSaveTarget};
use ddb_core::{Player, SessionExitReview};
use std::{
    io,
    sync::{Condvar, Mutex, MutexGuard},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FailureId(pub(crate) u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ExitPermit(pub(crate) u64);

#[derive(Debug)]
pub(crate) enum ExitAttempt {
    InFlight,
    Rejected,
    /// The checkpoint was published and mutations sealed (or the exact
    /// confirmed state was discarded). Acknowledge this permit before close.
    ExitAuthorized {
        permit: ExitPermit,
    },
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
enum AcceptedAction {
    Begin,
    Retry(FailureId),
    Discard(FailureId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Ready,
    Staying {
        failure: FailureId,
    },
    Working,
    Failure {
        id: FailureId,
        retryable: bool,
    },
    Authorized {
        permit: ExitPermit,
        action: AcceptedAction,
        acknowledged: bool,
    },
    FinishedUnattended,
}

impl Phase {
    /// Recover only an already authorized receipt for the identical request.
    /// No new ticket or mutation may follow a lost transport response.
    fn replay(self, requested: AcceptedAction) -> Option<ExitAttempt> {
        match self {
            Self::Authorized { permit, action, .. } if action == requested => {
                Some(ExitAttempt::ExitAuthorized { permit })
            }
            _ => None,
        }
    }
}

struct State {
    next_id: u64,
    phase: Phase,
    review: Option<SessionExitReview>,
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
                review: None,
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

    /// Run on a blocking worker while holding the App file-operation barrier,
    /// not on the GTK main context. The barrier must be held until this returns.
    pub(crate) fn try_save(&self, player: &Player) -> ExitAttempt {
        self.attempt(player, None)
    }

    /// Only the still-displayed failure can authorize a retry. There is
    /// no retry for a deliberately disabled startup or a replaced target.
    /// The caller owns the same file-operation barrier as for the first attempt.
    pub(crate) fn retry(&self, player: &Player, failure: FailureId) -> ExitAttempt {
        self.attempt(player, Some(failure))
    }

    fn attempt(&self, player: &Player, retry: Option<FailureId>) -> ExitAttempt {
        let action = retry.map_or(AcceptedAction::Begin, AcceptedAction::Retry);
        let (id, prior_review) = {
            let mut state = self.lock();
            if let Some(reply) = state.phase.replay(action) {
                return reply;
            }
            match (state.phase, retry) {
                (Phase::Working, _) => return ExitAttempt::InFlight,
                (Phase::Ready | Phase::Staying { .. }, None) => {}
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
            (FailureId(next), state.review.take())
        };
        drop(prior_review);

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
            Some(Ok(())) => (
                ExitAttempt::ExitAuthorized {
                    permit: ExitPermit(id.0),
                },
                false,
            ),
            Some(Err(SessionSaveError::Stale)) => (ExitAttempt::Stale { failure: id }, true),
            #[cfg(target_os = "linux")]
            Some(Err(error @ SessionSaveError::TargetChanged(_))) => {
                (ExitAttempt::Failed { failure: id, error }, false)
            }
            Some(Err(error)) => (ExitAttempt::Failed { failure: id, error }, true),
        };

        self.complete(player, id, action, reply, retryable)
    }

    fn complete(
        &self,
        player: &Player,
        id: FailureId,
        action: AcceptedAction,
        reply: ExitAttempt,
        retryable: bool,
    ) -> ExitAttempt {
        let phase = match &reply {
            ExitAttempt::ExitAuthorized { permit } => Phase::Authorized {
                permit: *permit,
                action,
                acknowledged: false,
            },
            _ => Phase::Failure { id, retryable },
        };
        let review = if matches!(phase, Phase::Failure { .. }) {
            Some(player.session_exit_review())
        } else {
            None
        };
        let mut state = self.lock();
        state.review = review;
        state.phase = phase;
        drop(state);
        self.finished.notify_all();
        reply
    }

    pub(crate) fn stay(&self, failure: FailureId) -> bool {
        let mut state = self.lock();
        if state.phase == (Phase::Staying { failure }) {
            return true;
        }
        if !matches!(state.phase, Phase::Failure { id, .. } if id == failure) {
            return false;
        }
        state.phase = Phase::Staying { failure };
        let review = state.review.take();
        drop(state);
        drop(review);
        true
    }

    /// Call off GTK with the App file-operation barrier after an explicit
    /// affirmative confirmation. Changes after the displayed failure make
    /// that confirmation stale; never implicitly discard a newer checkpoint.
    pub(crate) fn confirm_discard(&self, player: &Player, failure: FailureId) -> ExitAttempt {
        let action = AcceptedAction::Discard(failure);
        let (review, retryable) = {
            let mut state = self.lock();
            if let Some(reply) = state.phase.replay(action) {
                return reply;
            }
            if state.phase == Phase::Working {
                return ExitAttempt::InFlight;
            }
            let Phase::Failure { id, retryable } = state.phase else {
                return ExitAttempt::Rejected;
            };
            if id != failure {
                return ExitAttempt::Rejected;
            }
            let Some(review) = state.review.take() else {
                return ExitAttempt::Rejected;
            };
            state.phase = Phase::Working;
            (review, retryable)
        };

        let sealed = player.seal_discarded_session_exit(&review).is_ok();
        drop(review);
        if sealed {
            return self.complete(
                player,
                failure,
                action,
                ExitAttempt::ExitAuthorized {
                    permit: ExitPermit(failure.0),
                },
                false,
            );
        }

        let new_failure = {
            let mut state = self.lock();
            let Some(next) = state.next_id.checked_add(1) else {
                state.phase = Phase::Failure {
                    id: failure,
                    retryable: false,
                };
                drop(state);
                self.finished.notify_all();
                return ExitAttempt::Rejected;
            };
            state.next_id = next;
            FailureId(next)
        };
        self.complete(
            player,
            new_failure,
            action,
            ExitAttempt::Stale {
                failure: new_failure,
            },
            retryable,
        )
    }

    pub(crate) fn can_retry(&self, failure: FailureId) -> bool {
        matches!(self.lock().phase, Phase::Failure { id, retryable: true } if id == failure)
    }

    /// A success and the actual request to close are separate. Repeating
    /// exactly this Ack confirms a previous transition without a new permit.
    pub(crate) fn acknowledge(&self, permit: ExitPermit) -> bool {
        let mut state = self.lock();
        let Phase::Authorized {
            permit: issued,
            acknowledged,
            ..
        } = &mut state.phase
        else {
            return false;
        };
        if *issued != permit {
            return false;
        }
        *acknowledged = true;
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
            Phase::Authorized { .. } => return Ok(()),
            Phase::FinishedUnattended => {
                return Err(io::Error::other("session exit was already finalized"));
            }
            Phase::Failure { .. } | Phase::Staying { .. } => {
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
    fn a_successful_retry_can_recover_only_its_original_receipt() {
        let issued = ExitPermit(12);
        let original = FailureId(10);
        let phase = Phase::Authorized {
            permit: issued,
            action: AcceptedAction::Retry(original),
            acknowledged: true,
        };
        assert!(matches!(
            phase.replay(AcceptedAction::Retry(original)),
            Some(ExitAttempt::ExitAuthorized { permit }) if permit == issued
        ));
        assert!(phase.replay(AcceptedAction::Retry(FailureId(11))).is_none());
        assert!(phase.replay(AcceptedAction::Discard(original)).is_none());
        assert!(phase.replay(AcceptedAction::Begin).is_none());
    }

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
        assert!(exit.stay(first));
        let ExitAttempt::NoWrite {
            failure: second, ..
        } = exit.try_save(&player)
        else {
            panic!("another explicit Quit must show the no-write decision again");
        };
        assert_ne!(first, second);
        assert!(!exit.stay(first));
        assert!(matches!(
            exit.confirm_discard(&player, first),
            ExitAttempt::Rejected
        ));
        let ExitAttempt::ExitAuthorized { permit } = exit.confirm_discard(&player, second) else {
            panic!("the explicitly confirmed exact review should close admission");
        };
        assert!(matches!(
            exit.confirm_discard(&player, second),
            ExitAttempt::ExitAuthorized { permit: again } if again == permit
        ));
        assert!(matches!(exit.retry(&player, second), ExitAttempt::Rejected));
        assert!(matches!(exit.try_save(&player), ExitAttempt::Rejected));
        assert!(player.session_mutations_closed());
        assert!(exit.acknowledge(permit));
        assert!(exit.acknowledge(permit));
        assert!(!exit.acknowledge(ExitPermit(first.0)));
        assert!(exit.finish_unattended(&player).is_ok());
    }

    #[test]
    fn edits_after_the_failure_require_a_new_explicit_discard() -> io::Result<()> {
        let player = Player::new();
        let exit = SessionExit::new(None, Some(Notice::Unreadable));
        let ExitAttempt::NoWrite {
            failure: earlier, ..
        } = exit.try_save(&player)
        else {
            panic!("expected a write-disabled session review");
        };
        player.create_tab("newer work")?;
        let ExitAttempt::Stale { failure: current } = exit.confirm_discard(&player, earlier) else {
            panic!("can't discard newer work under a previous confirmation");
        };
        assert_ne!(earlier, current);
        assert!(!exit.can_retry(current));
        assert!(!player.session_mutations_closed());
        assert!(matches!(
            exit.confirm_discard(&player, earlier),
            ExitAttempt::Rejected
        ));
        assert!(matches!(
            exit.confirm_discard(&player, current),
            ExitAttempt::ExitAuthorized { .. }
        ));
        Ok(())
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
        let ExitAttempt::ExitAuthorized { permit } = exit.try_save(&player) else {
            panic!("a published checkpoint must seal the player");
        };
        assert!(player.session_mutations_closed());
        assert!(exit.acknowledge(permit));
        std::fs::write(&path, b"updated after the first checkpoint")?;
        assert!(matches!(
            exit.try_save(&player),
            ExitAttempt::ExitAuthorized { permit: again } if again == permit
        ));
        assert!(matches!(
            exit.retry(&player, FailureId(permit.0)),
            ExitAttempt::Rejected
        ));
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
