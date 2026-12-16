//! The FileControl worker owns its existing operation mutex during a normal
//! close checkpoint. Only the Core producer seal can authorize GTK to exit.

use crate::{
    session_exit::{
        BeginRequestId, ExitAttempt, ExitFailureReason, ExitFailureRequest, ExitPermit, FailureId,
        SessionExit,
    },
    session_startup::Notice,
};
use ddb_core::Player;
use ddb_gtk4::files::{FileReply, FileRequest, SessionExitAction, SessionExitResult};
use std::io;

pub(super) fn is_exit(request: &FileRequest) -> bool {
    matches!(
        request,
        FileRequest::BeginSessionExit { .. }
            | FileRequest::RetrySessionExit { .. }
            | FileRequest::StayAfterSessionExitFailure { .. }
            | FileRequest::DiscardSessionExit { .. }
            | FileRequest::AcknowledgeSessionExit { .. }
            | FileRequest::RecoverSessionExitFailure { .. }
    )
}

pub(super) fn try_barrier(request: &FileRequest) -> bool {
    matches!(
        request,
        FileRequest::BeginSessionExit { .. }
            | FileRequest::RetrySessionExit { .. }
            | FileRequest::DiscardSessionExit { .. }
    )
}

pub(super) fn execute(
    owner: Option<&SessionExit>,
    player: &Player,
    request: FileRequest,
) -> io::Result<FileReply> {
    let owner = owner.ok_or_else(|| io::Error::other("Session exit is unavailable."))?;
    let attempt =
        match request {
            FileRequest::BeginSessionExit { request } => {
                owner.try_save_request(player, BeginRequestId(request))
            }
            FileRequest::RecoverSessionExitFailure { action } => {
                let action = match action {
                    SessionExitAction::Begin { request } => {
                        ExitFailureRequest::Begin(BeginRequestId(request))
                    }
                    SessionExitAction::Retry { failure } => {
                        ExitFailureRequest::Retry(FailureId(failure))
                    }
                    SessionExitAction::Discard { failure } => {
                        ExitFailureRequest::Discard(FailureId(failure))
                    }
                };
                let result = owner.recover_failure(action).map_or(
                    SessionExitResult::Rejected,
                    |recovered| SessionExitResult::Failure {
                        id: recovered.failure.0,
                        can_retry: recovered.can_retry,
                        reason: match recovered.reason {
                            ExitFailureReason::NoWrite(notice) => notice_reason(notice).into(),
                            ExitFailureReason::Stale => stale_reason().into(),
                            ExitFailureReason::TargetChanged(reason)
                            | ExitFailureReason::Io(reason) => reason,
                        },
                    },
                );
                return Ok(FileReply::SessionExit(result));
            }
            FileRequest::RetrySessionExit { failure } => owner.retry(player, FailureId(failure)),
            FileRequest::DiscardSessionExit { failure } => {
                owner.confirm_discard(player, FailureId(failure))
            }
            FileRequest::StayAfterSessionExitFailure { failure } => {
                return answer(owner.stay(FailureId(failure)));
            }
            FileRequest::AcknowledgeSessionExit { permit } => {
                return answer(owner.acknowledge(ExitPermit(permit)));
            }
            _ => return Err(io::Error::other("Unexpected session exit request.")),
        };
    let result = match attempt {
        ExitAttempt::InFlight => SessionExitResult::Busy,
        ExitAttempt::Rejected => SessionExitResult::Rejected,
        ExitAttempt::ExitAuthorized { permit } => {
            SessionExitResult::Authorized { permit: permit.0 }
        }
        ExitAttempt::NoWrite { failure, notice } => SessionExitResult::Failure {
            id: failure.0,
            can_retry: owner.can_retry(failure),
            reason: notice_reason(notice).into(),
        },
        ExitAttempt::Stale { failure } => SessionExitResult::Failure {
            id: failure.0,
            can_retry: owner.can_retry(failure),
            reason: stale_reason().into(),
        },
        ExitAttempt::Failed { failure, error } => SessionExitResult::Failure {
            id: failure.0,
            can_retry: owner.can_retry(failure),
            reason: error.to_string(),
        },
    };
    Ok(FileReply::SessionExit(result))
}

fn notice_reason(notice: Notice) -> &'static str {
    match notice {
        Notice::Unreadable => "The session could not be loaded. It will not be overwritten. Stay open to save playlists separately.",
        Notice::LocationUnavailable => "The session location is unavailable. Stay open to save playlists separately.",
    }
}

fn stale_reason() -> &'static str {
    "The playback session changed while saving. Retry with the current session or stay open."
}

fn answer(accepted: bool) -> io::Result<FileReply> {
    if accepted {
        Ok(FileReply::Done)
    } else {
        Ok(FileReply::SessionExit(SessionExitResult::Rejected))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::{files::GtkFiles, session_startup::SessionStartup};
    use ddb_gtk4::files::FileControl;
    use std::sync::Arc;

    #[test]
    fn normal_exit_waits_for_file_operations_and_blocks_new_mutations_after_the_ack(
    ) -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("session.json");
        let startup = SessionStartup::load(Some(path.clone()));
        let player = Arc::new(startup.player);
        let store = Arc::new(SessionExit::new(startup.save_target, startup.notice));
        let front = GtkFiles::new(player.clone()).with_session_exit(store);
        let request = |request| front.execute(request).map_err(io::Error::other);

        let busy = front.files.lock().unwrap();
        assert!(matches!(
            request(FileRequest::BeginSessionExit { request: 1 })?,
            FileReply::SessionExit(SessionExitResult::Busy)
        ));
        assert!(!path.exists());
        assert!(!player.session_mutations_closed());
        drop(busy);

        let FileReply::SessionExit(SessionExitResult::Authorized { permit }) =
            request(FileRequest::BeginSessionExit { request: 1 })?
        else {
            panic!("the checkpoint did not authorize exit");
        };
        assert!(path.is_file());
        assert!(player.session_mutations_closed());
        assert!(request(FileRequest::NewTab).is_err());
        assert!(matches!(
            request(FileRequest::AcknowledgeSessionExit { permit })?,
            FileReply::Done
        ));
        assert!(matches!(
            request(FileRequest::AcknowledgeSessionExit { permit })?,
            FileReply::Done
        ));
        assert!(matches!(
            request(FileRequest::AcknowledgeSessionExit { permit: 0 })?,
            FileReply::SessionExit(SessionExitResult::Rejected)
        ));
        Ok(())
    }
}
