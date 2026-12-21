//! Typed Media Library presentation. A mounted GTK view is not the authority
//! to start a scan or to use an old backend index.
use crate::files::{LibraryRuntimeMode as Mode, LibraryRuntimeStatus as Status};
use std::cell::Cell;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Change {
    Ignore,
    Controls,
    Refresh,
    Reset,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct OperationScope {
    mount: u64,
    generation: u64,
}

#[derive(Default)]
pub(super) struct Runtime {
    last: Cell<Option<Status>>,
    mount: Cell<u64>,
    checked_mount: Cell<Option<u64>>,
    pub(super) checking: Cell<bool>,
    pub(super) action_busy: Cell<bool>,
    pub(super) started_presets: Cell<bool>,
    pub(super) loaded_presets: Cell<bool>,
}

impl Runtime {
    pub(super) fn mount(&self) -> u64 {
        self.mount.get()
    }

    pub(super) fn unmap(&self) {
        self.mount.set(self.mount.get().wrapping_add(1));
        self.checked_mount.set(None);
    }

    pub(super) fn current(&self) -> Option<Status> {
        if self.checked_mount.get() == Some(self.mount()) {
            self.last.get()
        } else {
            None
        }
    }

    pub(super) fn revision(&self) -> Option<u64> {
        self.current()
            .filter(|status| matches!(status.mode, Mode::Ready | Mode::Scanning))
            .and_then(|status| status.revision)
    }

    pub(super) fn can_scan(&self) -> bool {
        self.current()
            .is_some_and(|status| matches!(status.mode, Mode::Ready | Mode::NeedsScan))
    }

    pub(super) fn operation_scope(&self) -> Option<OperationScope> {
        Some(OperationScope {
            mount: self.mount(),
            generation: self.current()?.generation,
        })
    }

    pub(super) fn accept(&self, mut status: Status) -> Change {
        if status.mode == Mode::Ready && status.revision.is_none() {
            status.mode = Mode::Unavailable;
        }
        if !matches!(status.mode, Mode::Ready | Mode::Scanning) {
            status.revision = None;
        }
        if status.mode != Mode::Scanning {
            status.progress = None;
        }
        if self
            .last
            .get()
            .is_some_and(|old| old.generation > status.generation)
        {
            return Change::Ignore;
        }
        let old = self.current();
        let before = self.last.replace(Some(status));
        self.checked_mount.set(Some(self.mount()));
        if old == Some(status) {
            Change::Ignore
        } else if before.is_some_and(|before| before.generation != status.generation) {
            Change::Reset
        } else if (status.revision.is_some()
            && old.is_some_and(|old| old.revision == status.revision))
            || (status.mode == Mode::Scanning
                && old.is_some_and(|old| {
                    old.mode == Mode::Scanning && old.revision == status.revision
                }))
        {
            // A current-scope rescan can keep serving the committed index.
            // Do not replace the view or collapse its rows just to show progress.
            Change::Controls
        } else {
            Change::Refresh
        }
    }

    pub(super) fn unavailable(&self) -> Status {
        Status {
            generation: self.last.get().map_or(0, |status| status.generation),
            mode: Mode::Unavailable,
            revision: None,
            progress: None,
        }
    }

    pub(super) fn message(&self) -> &'static str {
        match self.current().map(|status| status.mode) {
            None => "Checking Media Library…",
            Some(Mode::Disabled) => {
                "Media Library is disabled. Enable it in Preferences → Media Library."
            }
            Some(Mode::Stopping) => "Stopping Media Library…",
            Some(Mode::NeedsScan) => {
                "Media Library is enabled. Choose Refresh to scan the configured folders."
            }
            Some(Mode::Scanning) => "Scanning Media Library…",
            Some(Mode::Ready) => "Loading the Media Library view…",
            Some(Mode::Unavailable) => "Media Library is not available.",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(generation: u64, mode: Mode, revision: Option<u64>) -> Status {
        Status {
            generation,
            mode,
            revision,
            progress: None,
        }
    }

    #[test]
    fn reactivation_fences_old_library_and_same_scope_revisions_refresh() {
        let state = Runtime::default();
        assert!(!state.can_scan());
        assert_eq!(state.revision(), None);
        assert_eq!(
            state.accept(status(2, Mode::Disabled, None)),
            Change::Refresh
        );
        assert!(!state.can_scan());
        assert_eq!(
            state.accept(status(3, Mode::NeedsScan, None)),
            Change::Reset
        );
        assert!(state.can_scan());
        assert_eq!(state.revision(), None);
        let ticket = state.operation_scope().unwrap();
        assert_eq!(
            state.accept(status(3, Mode::Scanning, None)),
            Change::Refresh
        );
        assert!(!state.can_scan());
        assert_eq!(state.revision(), None);
        assert_eq!(state.operation_scope(), Some(ticket));
        assert_eq!(
            state.accept(status(3, Mode::Ready, Some(7))),
            Change::Refresh
        );
        assert_eq!(state.revision(), Some(7));
        assert_eq!(
            state.accept(status(3, Mode::Ready, Some(8))),
            Change::Refresh
        );
        assert_eq!(state.revision(), Some(8));
        assert_eq!(
            state.accept(status(3, Mode::Scanning, Some(8))),
            Change::Controls
        );
        assert_eq!(state.revision(), Some(8));
        assert!(!state.can_scan());
        assert_eq!(
            state.accept(status(3, Mode::Ready, Some(8))),
            Change::Controls
        );
        assert!(state.can_scan());
        assert_eq!(state.accept(status(4, Mode::Stopping, None)), Change::Reset);
        assert_eq!(
            state.accept(status(3, Mode::Ready, Some(9))),
            Change::Ignore
        );
        assert_ne!(state.operation_scope(), Some(ticket));
        assert_eq!(state.revision(), None);
        assert!(!state.can_scan());
    }

    #[test]
    fn hidden_mount_requires_fresh_status_and_malformed_ready_fails_closed() {
        let state = Runtime::default();
        let ready = status(1, Mode::Ready, Some(0));
        state.accept(ready);
        let scope = state.operation_scope().unwrap();
        state.unmap();
        assert_eq!(state.revision(), None);
        assert_eq!(state.operation_scope(), None);
        assert_eq!(state.accept(ready), Change::Refresh);
        assert_ne!(state.operation_scope(), Some(scope));
        assert_eq!(state.accept(ready), Change::Ignore);
        assert_eq!(state.accept(status(1, Mode::Ready, None)), Change::Refresh);
        assert_eq!(state.current().unwrap().mode, Mode::Unavailable);
        assert!(!state.can_scan());
    }
}
