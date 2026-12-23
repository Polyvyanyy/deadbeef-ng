use super::View;
use crate::files::{
    ask, FileControl, FileReply, FileRequest, SessionExitAction, SessionExitResult,
};
use gtk::{glib, prelude::*};
use std::{cell::Cell, rc::Rc, sync::Arc};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Step {
    Begin(u64),
    Retry(u64),
    Discard(u64),
    Stay(u64),
    Ack(u64),
}

impl Step {
    fn request(self) -> FileRequest {
        match self {
            Self::Begin(request) => FileRequest::BeginSessionExit { request },
            Self::Retry(failure) => FileRequest::RetrySessionExit { failure },
            Self::Discard(failure) => FileRequest::DiscardSessionExit { failure },
            Self::Stay(failure) => FileRequest::StayAfterSessionExitFailure { failure },
            Self::Ack(permit) => FileRequest::AcknowledgeSessionExit { permit },
        }
    }

    fn recovery(self) -> Option<SessionExitAction> {
        Some(match self {
            Self::Begin(request) => SessionExitAction::Begin { request },
            Self::Retry(failure) => SessionExitAction::Retry { failure },
            Self::Discard(failure) => SessionExitAction::Discard { failure },
            _ => return None,
        })
    }

    fn checks_layout(self) -> bool {
        self.recovery().is_some()
    }

    fn decide(self, reply: Result<FileReply, String>) -> Observation {
        match (self, reply) {
            (Self::Stay(_), Ok(FileReply::Done)) => Observation::Stay,
            (Self::Ack(_), Ok(FileReply::Done)) => Observation::Close,
            (
                Self::Begin(_) | Self::Retry(_) | Self::Discard(_),
                Ok(FileReply::SessionExit(SessionExitResult::Authorized { permit })),
            ) => Observation::Next(Self::Ack(permit)),
            (
                Self::Begin(_) | Self::Retry(_) | Self::Discard(_),
                Ok(FileReply::SessionExit(SessionExitResult::Failure {
                    id,
                    can_retry,
                    reason,
                })),
            ) => Observation::Failure {
                id,
                can_retry,
                reason,
            },
            (_, Ok(FileReply::SessionExit(SessionExitResult::Busy))) => Observation::Busy,
            (_, Ok(FileReply::SessionExit(SessionExitResult::Rejected))) => Observation::Rejected,
            (_, Err(reason)) => Observation::Unconfirmed(reason),
            (_, Ok(_)) => {
                Observation::Unconfirmed("The player did not return the expected reply.".into())
            }
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
enum Observation {
    Next(Step),
    Failure {
        id: u64,
        can_retry: bool,
        reason: String,
    },
    Stay,
    Close,
    Busy,
    Rejected,
    Unconfirmed(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Decision {
    Stay,
    Close,
    Pending(Step),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Gate {
    Idle,
    Working,
    Pending(Step),
    PermitClose,
}

#[derive(Clone, Copy)]
enum Recovery {
    Stay,
    Retry,
    Discard,
}

fn owned_modal(parent: &gtk::ApplicationWindow) -> Option<gtk::Window> {
    let parent = parent.upcast_ref::<gtk::Window>();
    gtk::Window::list_toplevels()
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
        .find(|dialog| {
            if !dialog.is_visible() || !dialog.is_modal() {
                return false;
            }
            let mut owner = dialog.transient_for();
            while let Some(window) = owner {
                if &window == parent {
                    return true;
                }
                owner = window.transient_for();
            }
            false
        })
}

async fn choose(
    window: &gtk::ApplicationWindow,
    message: &str,
    detail: &str,
    buttons: &[&str],
) -> Option<usize> {
    let dialog = adw::AlertDialog::builder()
        .heading(message)
        .body(detail)
        .close_response("btn-0")
        .default_response("btn-0")
        .build();
    for (idx, label) in buttons.iter().enumerate() {
        let id = format!("btn-{idx}");
        adw::prelude::AlertDialogExt::add_response(&dialog, &id, label);
    }
    let chosen = adw::prelude::AlertDialogExtManual::choose_future(dialog, window).await;
    chosen
        .strip_prefix("btn-")
        .and_then(|s| s.parse::<usize>().ok())
}

async fn checkpoint_failure(
    window: &gtk::ApplicationWindow,
    can_retry: bool,
    reason: &str,
) -> Recovery {
    let mut buttons = vec!["Stay"];
    if can_retry {
        buttons.push("Retry");
    }
    buttons.push("Quit Without Saving…");
    match choose(window, "Could not save the session", reason, &buttons).await {
        Some(1) if can_retry => Recovery::Retry,
        Some(n) if n == buttons.len() - 1 => {
            if choose(
                window,
                "Quit without saving the session?",
                "Session changes not yet written to disk may be lost. This does not delete music files.",
                &["Stay", "Quit Without Saving"],
            )
            .await
                == Some(1)
            {
                Recovery::Discard
            } else {
                Recovery::Stay
            }
        }
        _ => Recovery::Stay,
    }
}

enum LayoutRecovery {
    Stay,
    Retry,
    ContinueWithoutLayout,
}

async fn layout_failure(window: &gtk::ApplicationWindow, reason: &str) -> LayoutRecovery {
    match choose(
        window,
        "Could not save the active layout",
        reason,
        &["Stay", "Retry", "Exit Without Saving Layout…"],
    )
    .await
    {
        Some(1) => LayoutRecovery::Retry,
        Some(2) => {
            if choose(
                window,
                "Exit without saving this layout?",
                "Unsaved layout changes may be lost. This only skips the layout write for this attempt; it does not authorize discarding your session.",
                &["Stay", "Exit Without Saving This Layout"],
            )
            .await
                == Some(1)
            {
                LayoutRecovery::ContinueWithoutLayout
            } else {
                LayoutRecovery::Stay
            }
        }
        _ => LayoutRecovery::Stay,
    }
}

async fn retry_confirmation(window: &gtk::ApplicationWindow, step: Step, reason: &str) -> bool {
    let action = match step {
        Step::Begin(_) => "Check Quit Again",
        Step::Retry(_) => "Check Retry Again",
        Step::Discard(_) => "Check Discard Again",
        Step::Stay(_) => "Check Stay Again",
        Step::Ack(_) => "Check Close Again",
    };
    let detail = format!(
        "{reason}\n\nThe player window is still open. You can check this same request again now, or close the main window later to check it again."
    );
    choose(
        window,
        "Quit not confirmed",
        &detail,
        &["Keep Window Open", action],
    )
    .await
        == Some(1)
}

async fn exit(
    window: &gtk::ApplicationWindow,
    view: &Rc<View>,
    service: Arc<dyn FileControl>,
    mut step: Step,
    mut checking_prior_request: bool,
) -> Decision {
    loop {
        // Fresh attempts flush the exact mapped viewport. A receipt check after
        // an unknown result is not a second mutation against a new snapshot.
        if step.checks_layout() && !checking_prior_request {
            let mut retry_layout = false;
            loop {
                view.flush_playlist_viewports();
                match view.wait_for_layout(retry_layout).await {
                    Ok(()) => break,
                    Err(reason) => match layout_failure(window, &reason).await {
                        LayoutRecovery::Retry => retry_layout = true,
                        // No acknowledgement or state change: the layout remains
                        // dirty, and the exact Core request still needs its own receipt.
                        LayoutRecovery::ContinueWithoutLayout => break,
                        LayoutRecovery::Stay => match step {
                            Step::Retry(failure) | Step::Discard(failure) => {
                                step = Step::Stay(failure);
                                break;
                            }
                            _ => return Decision::Stay,
                        },
                    },
                }
            }
        }
        let mut receipt = step.decide(ask(service.clone(), step.request()).await);
        if matches!(receipt, Observation::Unconfirmed(_))
            || (checking_prior_request && receipt == Observation::Rejected)
        {
            if let Some(action) = step.recovery() {
                // This read-only route cannot make a write, authorize close
                // or treat another operation's failure as ours.
                if let Ok(FileReply::SessionExit(SessionExitResult::Failure {
                    id,
                    can_retry,
                    reason,
                })) = ask(
                    service.clone(),
                    FileRequest::RecoverSessionExitFailure { action },
                )
                .await
                {
                    receipt = Observation::Failure {
                        id,
                        can_retry,
                        reason,
                    };
                }
            }
        }
        match receipt {
            Observation::Next(next) => {
                step = next;
                checking_prior_request = false;
            }
            Observation::Failure {
                id,
                can_retry,
                reason,
            } => {
                step = match checkpoint_failure(window, can_retry, &reason).await {
                    Recovery::Stay => Step::Stay(id),
                    Recovery::Retry => Step::Retry(id),
                    Recovery::Discard => Step::Discard(id),
                };
                checking_prior_request = false;
            }
            Observation::Close => return Decision::Close,
            Observation::Stay => return Decision::Stay,
            Observation::Rejected if matches!(step, Step::Begin(_)) && !checking_prior_request => {
                choose(
                    window,
                    "Quit not available",
                    "The player refused to start a session checkpoint. No close was confirmed.",
                    &["Stay"],
                )
                .await;
                return Decision::Stay;
            }
            observation => {
                let initial_busy = matches!(observation, Observation::Busy)
                    && matches!(step, Step::Begin(_))
                    && !checking_prior_request;
                let reason = match observation {
                    Observation::Unconfirmed(reason) => reason,
                    Observation::Busy => {
                        "The player is already handling a session operation.".into()
                    }
                    Observation::Rejected => "The player refused that exact request.".into(),
                    _ => unreachable!("all other replies already handled"),
                };
                if !retry_confirmation(window, step, &reason).await {
                    return if initial_busy {
                        Decision::Stay
                    } else {
                        Decision::Pending(step)
                    };
                }
                checking_prior_request = true;
            }
        }
    }
}

fn main_content(window: &gtk::ApplicationWindow) -> Option<gtk::Widget> {
    if let Some(adw_win) = window.downcast_ref::<adw::ApplicationWindow>() {
        adw::prelude::AdwApplicationWindowExt::content(adw_win)
    } else {
        window.child()
    }
}

pub(super) fn install(window: &gtk::ApplicationWindow, view: &Rc<View>) {
    let weak = Rc::downgrade(view);
    let service = view
        .files
        .as_ref()
        .filter(|service| service.supports_session_exit())
        .cloned();
    let gate = Rc::new(Cell::new(Gate::Idle));
    let explicit_exit = Rc::new(Cell::new(false));
    let route = explicit_exit.clone();
    let parent = window.downgrade();
    crate::chrome::action(window, "exit-player", move || {
        if let Some(window) = parent.upgrade() {
            route.set(true);
            window.close();
            route.set(false);
        }
    });
    let last_request = Cell::new(0_u64);
    window.connect_close_request(move |window| {
        if gate.get() == Gate::PermitClose {
            return glib::Propagation::Proceed;
        }
        let Some(view) = weak.upgrade() else {
            return glib::Propagation::Stop;
        };
        if gate.get() == Gate::Working {
            return glib::Propagation::Stop;
        }
        if let Some(modal) = owned_modal(window) {
            modal.present();
            return glib::Propagation::Stop;
        }
        if gate.get() == Gate::Idle
            && !explicit_exit.get()
            && view
                .files
                .as_ref()
                .is_some_and(|service| service.close_to_tray_available())
        {
            window.set_visible(false);
            return glib::Propagation::Stop;
        }
        let Some(service) = service.clone() else {
            // Standalone frontends have no authoritative profile checkpoint.
            view.flush_playlist_viewports();
            return glib::Propagation::Proceed;
        };
        let (step, checking) = match gate.get() {
            Gate::Pending(step) => (step, true),
            Gate::Idle => {
                let Some(request) = last_request.get().checked_add(1) else {
                    view.notice("The player cannot start another quit request.");
                    return glib::Propagation::Stop;
                };
                if !view.file_work.try_exit() {
                    view.notice("Finish or cancel the open file operation before quitting.");
                    return glib::Propagation::Stop;
                }
                last_request.set(request);
                (Step::Begin(request), false)
            }
            _ => return glib::Propagation::Stop,
        };
        gate.set(Gate::Working);
        // Keep the shell, WM close button, and AdwDialogHost available; only freeze
        // the app content while the checkpoint owner has not released the UI.
        if let Some(content) = main_content(window) {
            content.set_sensitive(false);
        }
        let window = window.clone();
        let gate = gate.clone();
        glib::MainContext::default().spawn_local(async move {
            if checking
                && !retry_confirmation(&window, step, "The last request has not been confirmed.")
                    .await
            {
                gate.set(Gate::Pending(step));
                return;
            }
            match exit(&window, &view, service, step, checking).await {
                Decision::Stay => {
                    view.file_work.stay();
                    gate.set(Gate::Idle);
                    if let Some(content) = main_content(&window) {
                        content.set_sensitive(true);
                    }
                }
                Decision::Pending(step) => gate.set(Gate::Pending(step)),
                Decision::Close => {
                    gate.set(Gate::PermitClose);
                    window.close();
                }
            }
        });
        glib::Propagation::Stop
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::WindowFileWork;

    #[test]
    fn only_exact_ack_may_proceed_to_close() {
        let authorized = |permit| FileReply::SessionExit(SessionExitResult::Authorized { permit });
        assert!(matches!(
            Step::Begin(4).request(),
            FileRequest::BeginSessionExit { request: 4 }
        ));
        assert_eq!(
            Step::Begin(4).recovery(),
            Some(SessionExitAction::Begin { request: 4 })
        );
        assert_eq!(Step::Ack(11).recovery(), None);
        assert_eq!(
            Step::Begin(4).decide(Ok(authorized(11))),
            Observation::Next(Step::Ack(11))
        );
        assert!(matches!(
            Step::Begin(4).decide(Ok(FileReply::Done)),
            Observation::Unconfirmed(_)
        ));
        assert!(matches!(
            Step::Ack(11).decide(Ok(authorized(12))),
            Observation::Unconfirmed(_)
        ));
        assert_eq!(
            Step::Ack(11).decide(Ok(FileReply::Done)),
            Observation::Close
        );
        assert_eq!(Step::Stay(9).decide(Ok(FileReply::Done)), Observation::Stay);
        assert!(matches!(
            Step::Ack(11).request(),
            FileRequest::AcknowledgeSessionExit { permit: 11 }
        ));
    }

    #[test]
    fn failure_actions_preserve_exact_id_and_wrong_replies_are_not_accepted() {
        let reply = Ok(FileReply::SessionExit(SessionExitResult::Failure {
            id: 7,
            can_retry: false,
            reason: "not writable".into(),
        }));
        assert_eq!(
            Step::Retry(3).decide(reply),
            Observation::Failure {
                id: 7,
                can_retry: false,
                reason: "not writable".into()
            }
        );
        assert!(matches!(
            Step::Retry(7).request(),
            FileRequest::RetrySessionExit { failure: 7 }
        ));
        assert!(matches!(
            Step::Stay(7).request(),
            FileRequest::StayAfterSessionExitFailure { failure: 7 }
        ));
        assert!(matches!(
            Step::Discard(7).request(),
            FileRequest::DiscardSessionExit { failure: 7 }
        ));
        assert_eq!(
            Step::Discard(7).decide(Ok(FileReply::SessionExit(SessionExitResult::Rejected))),
            Observation::Rejected
        );
        assert_eq!(
            Step::Stay(7).decide(Ok(FileReply::SessionExit(SessionExitResult::Busy))),
            Observation::Busy
        );
    }

    #[test]
    fn file_and_layout_producer_guard_spans_picker_and_continuation() {
        let activity = Rc::new(WindowFileWork::default());
        let first = activity.start().unwrap();
        let second = activity.start().unwrap();
        assert!(!activity.try_exit());
        drop(first);
        assert!(!activity.try_exit());
        drop(second);
        assert!(activity.try_exit());
        assert!(!activity.try_exit());
        assert!(activity.start().is_none());
        activity.stay();
        assert!(activity.start().is_some());
    }

    #[test]
    fn normal_close_waits_for_layout_and_exact_ack_and_defers_modal_work() {
        use gtk::glib::variant::ToVariant;
        use std::{
            sync::{
                atomic::{AtomicBool, Ordering},
                Mutex,
            },
            time::{Duration, Instant},
        };

        if std::env::var_os("DDB_TEST_SESSION_EXIT_GTK").is_none() {
            return;
        }

        #[derive(Default)]
        struct Probe {
            advance_layout: AtomicBool,
            acknowledge: AtomicBool,
            log: Mutex<Vec<String>>,
        }

        fn await_flag(flag: &AtomicBool) {
            let deadline = Instant::now() + Duration::from_secs(4);
            while !flag.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        impl FileControl for Probe {
            fn supports_session_exit(&self) -> bool {
                true
            }

            fn execute(&self, request: FileRequest) -> Result<FileReply, String> {
                let event = match request {
                    FileRequest::LoadActiveLayout => return Ok(FileReply::ActiveLayout(None)),
                    FileRequest::PlaybackFollowLoad => {
                        return Err("not used by this fixture".into())
                    }
                    FileRequest::SaveActiveLayout(_) => "layout",
                    FileRequest::BeginSessionExit { request: 1 } => "begin:1",
                    FileRequest::RecoverSessionExitFailure {
                        action: SessionExitAction::Begin { request: 1 },
                    } => "recover:1",
                    FileRequest::StayAfterSessionExitFailure { failure: 7 } => "stay:7",
                    FileRequest::BeginSessionExit { request: 2 } => "begin:2",
                    FileRequest::AcknowledgeSessionExit { permit: 19 } => "ack:19",
                    _ => return Err("unexpected request in session-exit fixture".into()),
                };
                self.log.lock().unwrap().push(event.into());
                match event {
                    "layout" => {
                        await_flag(&self.advance_layout);
                        self.advance_layout
                            .load(Ordering::Acquire)
                            .then_some(FileReply::Done)
                            .ok_or("layout timeout".into())
                    }
                    "begin:1" => Err("fixture lost the original checkpoint reply".into()),
                    "recover:1" => Ok(FileReply::SessionExit(SessionExitResult::Failure {
                        id: 7,
                        can_retry: false,
                        reason: "synthetic profile is read-only".into(),
                    })),
                    "begin:2" => Ok(FileReply::SessionExit(SessionExitResult::Authorized {
                        permit: 19,
                    })),
                    "ack:19" => {
                        await_flag(&self.acknowledge);
                        self.acknowledge
                            .load(Ordering::Acquire)
                            .then_some(FileReply::Done)
                            .ok_or("ack timeout".into())
                    }
                    _ => Ok(FileReply::Done),
                }
            }
        }

        fn drive(done: impl Fn() -> bool) {
            let context = glib::MainContext::default();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !done() {
                for _ in 0..16 {
                    if !context.pending() {
                        break;
                    }
                    context.iteration(false);
                }
                assert!(
                    Instant::now() < deadline,
                    "GTK session-exit fixture timed out"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn button(root: &gtk::Widget, label: &str) -> Option<gtk::Button> {
            if let Some(candidate) = root.downcast_ref::<gtk::Button>() {
                if candidate.label().as_deref() == Some(label) {
                    return Some(candidate.clone());
                }
            }
            let mut child = root.first_child();
            while let Some(widget) = child {
                if let Some(candidate) = button(&widget, label) {
                    return Some(candidate);
                }
                child = widget.next_sibling();
            }
            None
        }

        gtk::init().expect("run in private Xvfb");
        let parent = gtk::ApplicationWindow::builder().build();
        let work = Rc::new(WindowFileWork::default());
        let service = Arc::new(Probe::default());
        let player = Arc::new(ddb_core::Player::new());
        let notice = gtk::Label::new(None);
        let (layout, _playback_follow) = super::super::surface(
            &parent,
            &crate::model::PlaylistModel::default(),
            player,
            Some(service.clone()),
            &notice,
            Default::default(),
            (
                crate::live_visual::LivePaint::new(Default::default()),
                work.clone(),
            ),
        );
        parent.set_child(Some(&layout));
        parent.present();
        drive(|| parent.is_mapped());

        let modal = gtk::Window::builder()
            .transient_for(&parent)
            .modal(true)
            .build();
        modal.present();
        drive(|| modal.is_mapped());
        parent.close();
        assert!(parent.is_visible() && modal.is_visible());
        assert!(!work.is_exiting());
        modal.close();

        let file_operation = work.start().unwrap();
        parent.close();
        assert!(parent.is_visible() && !work.is_exiting());
        drop(file_operation);

        parent
            .lookup_action("layout-preset")
            .unwrap()
            .activate(Some(&"compact".to_variant()));
        drive(|| service.log.lock().unwrap().as_slice() == ["layout"]);
        parent.close();
        parent.close();
        assert!(parent.is_visible() && work.is_exiting());
        assert_eq!(*service.log.lock().unwrap(), ["layout"]);
        service.advance_layout.store(true, Ordering::Release);
        let stay = || {
            owned_modal(&parent)
                .and_then(|dialog| button(dialog.upcast_ref::<gtk::Widget>(), "Stay"))
        };
        drive(|| stay().is_some());
        stay().unwrap().emit_clicked();
        drive(|| !work.is_exiting());
        assert!(parent.is_visible() && layout.is_sensitive());
        assert_eq!(
            *service.log.lock().unwrap(),
            ["layout", "begin:1", "recover:1", "stay:7"]
        );

        parent.close();
        drive(|| {
            service
                .log
                .lock()
                .unwrap()
                .ends_with(&["begin:2".into(), "ack:19".into()])
        });
        parent.close();
        assert!(parent.is_visible());
        assert!(!layout.is_sensitive());
        service.acknowledge.store(true, Ordering::Release);
        drive(|| !parent.is_visible());
        assert_eq!(
            *service.log.lock().unwrap(),
            [
                "layout",
                "begin:1",
                "recover:1",
                "stay:7",
                "begin:2",
                "ack:19"
            ]
        );
    }

    #[test]
    fn adw_alert_dialog_remains_sensitive_while_main_content_is_frozen() {
        use adw::prelude::*;
        if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return;
        }
        let _ = adw::init();
        let adw_win = adw::ApplicationWindow::builder()
            .default_width(640)
            .default_height(480)
            .build();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        adw_win.set_content(Some(&body));
        let win: gtk::ApplicationWindow = adw_win.clone().upcast();
        win.present();

        let content = main_content(&win).expect("adw window content");
        content.set_sensitive(false);

        let dialog = adw::AlertDialog::builder()
            .heading("Could not save the session")
            .body("test")
            .close_response("stay")
            .default_response("stay")
            .build();
        dialog.add_response("stay", "Stay");
        dialog.add_response("quit", "Quit Without Saving…");
        dialog.present(Some(&win));

        let ctx = glib::MainContext::default();
        for _ in 0..20 {
            while ctx.iteration(false) {}
        }

        assert!(!content.is_sensitive());
        assert!(dialog.is_sensitive());
        dialog.force_close();
        win.destroy();
    }
}
