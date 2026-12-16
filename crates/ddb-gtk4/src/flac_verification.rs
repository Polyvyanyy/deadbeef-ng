//! Read-only, cancellable FLAC STREAMINFO MD5 verification for Track Properties.
use crate::files::{
    ask, FileControl, FileReply, FileRequest, FlacVerification, TrackPropertiesSnapshot,
};
use ddb_plugin_api::EntryId;
use gtk::{glib, prelude::*};
use std::{
    cell::RefCell,
    fmt::Write,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

pub(crate) fn target(snapshot: &TrackPropertiesSnapshot) -> Option<EntryId> {
    match snapshot.entries.as_slice() {
        [entry] if snapshot.can_verify_flac => Some(*entry),
        _ => None,
    }
}

fn md5(value: [u8; 16]) -> String {
    let mut text = String::with_capacity(32);
    for byte in value {
        _ = write!(&mut text, "{byte:02x}");
    }
    text
}

fn result_text(result: FlacVerification) -> String {
    match result {
        FlacVerification::NotAvailable => {
            "No verifiable FLAC STREAMINFO MD5 checksum is available.".into()
        }
        FlacVerification::Match { digest, frames } => format!(
            "FLAC audio checksum matches STREAMINFO.\nMD5: {}\nDecoded frames: {frames}",
            md5(digest),
        ),
        FlacVerification::Mismatch { expected, actual, frames } => format!(
            "FLAC audio checksum differs from STREAMINFO.\nExpected MD5: {}\nDecoded MD5: {}\nDecoded frames: {frames}",
            md5(expected),
            md5(actual),
        ),
    }
}

pub(crate) struct Checker {
    pub widget: gtk::Box,
    entry: EntryId,
    service: Arc<dyn FileControl>,
    pending: RefCell<Option<Arc<AtomicBool>>>,
    verify: gtk::Button,
    cancel_button: gtk::Button,
    spinner: gtk::Spinner,
    result: gtk::Label,
}

impl Drop for Checker {
    fn drop(&mut self) {
        if let Some(cancel) = self.pending.get_mut().as_ref() {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

impl Checker {
    pub(crate) fn new(service: Arc<dyn FileControl>, entry: EntryId) -> Rc<Self> {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 8);
        widget.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let heading = gtk::Label::builder()
            .label("Audio integrity")
            .xalign(0.0)
            .build();
        heading.add_css_class("heading");
        widget.append(&heading);
        let note = gtk::Label::builder()
            .label("Compare the decoded audio with the MD5 in FLAC STREAMINFO. The file is not changed.")
            .wrap(true)
            .xalign(0.0)
            .build();
        note.add_css_class("dim-label");
        widget.append(&note);
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let verify = gtk::Button::with_label("Verify FLAC Checksum");
        let cancel_button = gtk::Button::with_label("Cancel Check");
        cancel_button.set_visible(false);
        let spinner = gtk::Spinner::new();
        spinner.set_visible(false);
        buttons.append(&verify);
        buttons.append(&cancel_button);
        buttons.append(&spinner);
        widget.append(&buttons);
        let result = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .selectable(true)
            .build();
        widget.append(&result);
        let checker = Rc::new(Self {
            widget,
            entry,
            service,
            pending: RefCell::new(None),
            verify,
            cancel_button,
            spinner,
            result,
        });
        let weak = Rc::downgrade(&checker);
        checker.verify.connect_clicked(move |_| {
            if let Some(checker) = weak.upgrade() {
                checker.start();
            }
        });
        let weak = Rc::downgrade(&checker);
        checker.cancel_button.connect_clicked(move |_| {
            if let Some(checker) = weak.upgrade() {
                checker.cancel();
            }
        });
        checker
    }

    pub(crate) fn busy(&self) -> bool {
        self.pending.borrow().is_some()
    }

    pub(crate) fn cancel(&self) {
        if let Some(cancel) = self.pending.borrow().as_ref() {
            cancel.store(true, Ordering::Relaxed);
            self.cancel_button.set_sensitive(false);
            self.result.set_label("Cancelling the checksum check…");
        }
    }

    fn start(self: &Rc<Self>) {
        if self.busy() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.pending.replace(Some(cancel.clone()));
        self.verify.set_sensitive(false);
        self.cancel_button.set_sensitive(true);
        self.cancel_button.set_visible(true);
        self.spinner.set_visible(true);
        self.spinner.start();
        self.result
            .set_label("Decoding audio and checking its checksum…");
        let weak = Rc::downgrade(self);
        let service = self.service.clone();
        let entry = self.entry;
        glib::MainContext::default().spawn_local(async move {
            let reply = ask(
                service,
                FileRequest::TrackVerifyFlac {
                    entry,
                    cancel: cancel.clone(),
                },
            )
            .await;
            let Some(checker) = weak.upgrade() else {
                return;
            };
            checker.pending.take();
            checker.spinner.stop();
            checker.spinner.set_visible(false);
            checker.cancel_button.set_visible(false);
            checker.verify.set_sensitive(true);
            let status = if cancel.load(Ordering::Relaxed) {
                "Verification cancelled.".into()
            } else {
                match reply {
                    Ok(FileReply::FlacVerification(result)) => result_text(result),
                    Err(reason) => format!("Could not verify the FLAC checksum: {reason}"),
                    _ => "The player did not return a checksum result.".into(),
                }
            };
            checker.result.set_label(&status);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(entries: Vec<EntryId>, can_verify_flac: bool) -> TrackPropertiesSnapshot {
        TrackPropertiesSnapshot {
            entries,
            fields: vec![],
            technical: vec![],
            editable: false,
            write_ticket: None,
            read_only_reason: Some("Tags are read-only".into()),
            can_verify_flac,
            analysis_track: None,
            cue_reload_track: None,
            artwork_track: None,
        }
    }

    #[test]
    fn only_a_backend_confirmed_single_entry_offers_the_read_only_check() {
        let entry = EntryId(3);
        assert_eq!(target(&snapshot(vec![entry], true)), Some(entry));
        assert_eq!(target(&snapshot(vec![entry], false)), None);
        assert_eq!(target(&snapshot(vec![entry, EntryId(4)], true)), None);
        assert_eq!(target(&snapshot(Vec::new(), true)), None);
    }

    #[test]
    fn absent_and_mismatching_checksums_have_distinct_results() {
        let expected = [0xfa; 16];
        let actual = [0x02; 16];
        let unavailable = result_text(FlacVerification::NotAvailable);
        assert!(unavailable.contains("No verifiable"));
        assert!(!unavailable.contains("differs"));
        let matched = result_text(FlacVerification::Match {
            digest: expected,
            frames: 2_000,
        });
        assert!(matched.contains("matches STREAMINFO"));
        assert!(matched.contains(&"fa".repeat(16)));
        assert!(matched.contains("2000"));
        let mismatch = result_text(FlacVerification::Mismatch {
            expected,
            actual,
            frames: 2_000,
        });
        assert!(mismatch.contains("differs from STREAMINFO"));
        assert!(mismatch.contains(&"fa".repeat(16)) && mismatch.contains(&"02".repeat(16)));
    }
}
