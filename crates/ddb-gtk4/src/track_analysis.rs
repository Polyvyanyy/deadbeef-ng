use crate::files::{
    ask, FileControl, FileReply, FileRequest, ReplayGainDestination, TrackActionTarget,
    TrackAnalysis,
};
use gtk::{glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

pub struct AnalysisPane {
    pub widget: gtk::Box,
    start: gtk::Button,
    stop: gtk::Button,
    status: gtk::Label,
    results: gtk::Label,
    tag_preview: gtk::Button,
    tag_apply: gtk::Button,
    tag_details: gtk::Label,
    ticket: Cell<Option<u64>>,
    reviewed: Cell<bool>,
    closed: Cell<bool>,
    service: Arc<dyn FileControl>,
    running: RefCell<Option<Arc<AtomicBool>>>,
}

fn label(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .wrap(true)
        .build()
}

fn value(metric: Option<f64>, unit: &str) -> String {
    metric.filter(|value| value.is_finite()).map_or_else(
        || "Unavailable".into(),
        |value| format!("{value:.2} {unit}"),
    )
}

fn describe(result: TrackAnalysis) -> String {
    let sample_peak = (result.sample_peak > 0.0).then(|| 20.0 * result.sample_peak.log10());
    format!(
        "Integrated loudness: {}\nTrue peak: {}\nSample peak: {}\nDynamic range estimate: {}\nTrack gain at −18 LUFS: {}\nAnalyzed frames: {}–{} (end excluded), {} Hz",
        value(result.integrated_lufs, "LUFS"),
        value(result.true_peak_dbtp, "dBTP"),
        value(sample_peak, "dBFS"),
        value(result.dynamic_range_db, "dB"),
        value(result.track_gain_db, "dB"),
        result.start,
        result.end,
        result.rate_hz
    )
}

fn discard(service: Arc<dyn FileControl>, ticket: u64) {
    glib::MainContext::default().spawn_local(async move {
        let _ = ask(service, FileRequest::DiscardTrackReplayGain { ticket }).await;
    });
}

impl AnalysisPane {
    pub fn new(service: Arc<dyn FileControl>, target: TrackActionTarget) -> Rc<Self> {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 10);
        widget.set_margin_top(12);
        widget.set_margin_bottom(12);
        widget.set_margin_start(12);
        widget.set_margin_end(12);
        widget.append(&label(
            "Analyze seekable local PCM tracks and supported CUE ranges without starting playback \
             or writing tags. With DSD support enabled, whole local DSF files are decoded to PCM \
             for analysis only. DSF subtracks are not supported.",
        ));
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let start = gtk::Button::with_label("Analyze Track");
        let stop = gtk::Button::with_label("Cancel Analysis");
        stop.set_sensitive(false);
        actions.append(&start);
        actions.append(&stop);
        widget.append(&actions);

        let status = label("");
        let results = label("");
        results.set_selectable(true);
        widget.append(&status);
        widget.append(&results);

        let tags = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let tag_preview = gtk::Button::with_label("Preview ReplayGain Tags");
        let tag_apply = gtk::Button::with_label("Write Track Gain to File");
        tag_preview.set_visible(false);
        tag_apply.set_visible(false);
        tags.append(&tag_preview);
        tags.append(&tag_apply);
        widget.append(&tags);
        let tag_details = label("");
        widget.append(&tag_details);

        let pane = Rc::new(Self {
            widget,
            start,
            stop,
            status,
            results,
            tag_preview,
            tag_apply,
            tag_details,
            ticket: Cell::new(None),
            reviewed: Cell::new(false),
            closed: Cell::new(false),
            service: service.clone(),
            running: RefCell::new(None),
        });
        let weak = Rc::downgrade(&pane);
        pane.start.connect_clicked(move |_| {
            let Some(pane) = weak.upgrade() else {
                return;
            };
            if pane.running.borrow().is_some() {
                return;
            }
            pane.clear_edit();
            let cancel = Arc::new(AtomicBool::new(false));
            *pane.running.borrow_mut() = Some(cancel.clone());
            pane.start.set_sensitive(false);
            pane.stop.set_sensitive(true);
            pane.results.set_label("");
            pane.status.set_label("Analyzing track…");

            let service = service.clone();
            let target = target.clone();
            let weak = Rc::downgrade(&pane);
            glib::MainContext::default().spawn_local(async move {
                let response = ask(
                    service.clone(),
                    FileRequest::AnalyzeTrack {
                        target,
                        cancel: cancel.clone(),
                    },
                )
                .await;
                let Some(pane) = weak.upgrade().filter(|pane| !pane.closed.get()) else {
                    if let Ok(FileReply::TrackAnalysis {
                        replaygain_ticket: Some(ticket),
                        ..
                    }) = response
                    {
                        discard(service, ticket);
                    }
                    return;
                };
                pane.running.borrow_mut().take();
                pane.start.set_sensitive(true);
                pane.stop.set_sensitive(false);
                if cancel.load(Ordering::Acquire) {
                    if let Ok(FileReply::TrackAnalysis {
                        replaygain_ticket: Some(ticket),
                        ..
                    }) = response
                    {
                        discard(service, ticket);
                    }
                    pane.status.set_label("Analysis cancelled.");
                    return;
                }
                match response {
                    Ok(FileReply::TrackAnalysis {
                        values,
                        replaygain_ticket,
                    }) => {
                        pane.status
                            .set_label("Analysis complete. No files changed.");
                        pane.results.set_label(&describe(values));
                        if let Some(ticket) = replaygain_ticket {
                            if cancel.load(Ordering::Acquire) {
                                discard(service, ticket);
                            } else {
                                pane.ticket.set(Some(ticket));
                                pane.tag_preview.set_visible(true);
                                pane.tag_preview.set_sensitive(true);
                            }
                        }
                    }
                    Ok(_) => pane
                        .status
                        .set_label("Analysis did not return a track result."),
                    Err(reason) => pane.status.set_label(&reason),
                }
            });
        });
        let weak = Rc::downgrade(&pane);
        pane.stop.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.cancel();
                pane.stop.set_sensitive(false);
                pane.status.set_label("Cancelling analysis…");
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.tag_preview.connect_clicked(move |_| {
            let Some(pane) = weak.upgrade() else {
                return;
            };
            let Some(ticket) = pane.ticket.get() else {
                return;
            };
            pane.tag_preview.set_sensitive(false);
            pane.start.set_sensitive(false);
            let service = pane.service.clone();
            let weak = Rc::downgrade(&pane);
            glib::MainContext::default().spawn_local(async move {
                let result = ask(service.clone(), FileRequest::PreviewTrackReplayGain { ticket }).await;
                let Some(pane) = weak.upgrade().filter(|pane| !pane.closed.get()) else {
                    discard(service, ticket);
                    return;
                };
                pane.start.set_sensitive(true);
                match result {
                    Ok(FileReply::TrackReplayGainPreview(revision)) if revision.will_write => {
                        pane.reviewed.set(true);
                        pane.tag_preview.set_visible(false);
                        pane.tag_apply.set_visible(true);
                        pane.tag_apply.set_sensitive(true);
                        let (file, action) = match revision.destination {
                            ReplayGainDestination::Flac => ("FLAC", "Write Track Gain to FLAC"),
                            ReplayGainDestination::CueSheet => {
                                ("external CUE sheet only", "Write Track Gain to CUE Sheet")
                            }
                        };
                        pane.tag_apply.set_label(action);
                        pane.tag_details.set_label(&format!(
                            "Preview for {} ({}): track gain {:+.2} dB, peak {:.8}. Album values are unchanged. Stop playback before writing.",
                            revision.file_name, file, revision.gain_db, revision.peak,
                        ));
                    }
                    Ok(FileReply::TrackReplayGainPreview(_)) => {
                        pane.clear_edit();
                        pane.tag_details.set_label("The file already has these Track ReplayGain values.");
                    }
                    other => {
                        pane.clear_edit();
                        pane.tag_details.set_label(other.err().as_deref().unwrap_or("No tag preview was returned."));
                    }
                }
            });
        });
        let weak = Rc::downgrade(&pane);
        pane.tag_apply.connect_clicked(move |_| {
            let Some(pane) = weak.upgrade() else {
                return;
            };
            let Some(ticket) = pane.ticket.get().filter(|_| pane.reviewed.get()) else {
                return;
            };
            pane.tag_apply.set_sensitive(false);
            pane.start.set_sensitive(false);
            let service = pane.service.clone();
            let weak = Rc::downgrade(&pane);
            glib::MainContext::default().spawn_local(async move {
                let result = ask(service.clone(), FileRequest::ApplyTrackReplayGain { ticket }).await;
                let Some(pane) = weak.upgrade().filter(|pane| !pane.closed.get()) else {
                    discard(service, ticket);
                    return;
                };
                pane.start.set_sensitive(true);
                match result {
                    Ok(FileReply::TrackReplayGainSaved { destination, changed, refreshed }) => {
                        pane.clear_edit();
                        pane.tag_details.set_label(if !changed {
                            "Track ReplayGain tags already matched."
                        } else if destination == ReplayGainDestination::CueSheet {
                            "Saved Track ReplayGain in the CUE sheet only. Reload the CUE track to refresh the playlist."
                        } else if refreshed {
                            "Saved Track ReplayGain tags. The selected playlist track was refreshed."
                        } else {
                            "Saved Track ReplayGain tags. Reopen or re-import the track to refresh it."
                        });
                    }
                    other => {
                        pane.clear_edit();
                        pane.tag_details.set_label(other.err().as_deref().unwrap_or("No tag write result was returned."));
                    }
                }
            });
        });
        pane
    }

    fn clear_edit(&self) {
        if let Some(ticket) = self.ticket.take() {
            discard(self.service.clone(), ticket);
        }
        self.reviewed.set(false);
        self.tag_preview.set_visible(false);
        self.tag_apply.set_visible(false);
        self.tag_details.set_label("");
    }

    pub fn close(&self) {
        self.closed.set(true);
        self.cancel();
        self.clear_edit();
    }

    fn cancel(&self) {
        if let Some(cancel) = self.running.borrow().as_ref() {
            cancel.store(true, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_integrated_value_is_not_a_numeric_floor_or_negative_infinity() {
        let summary = describe(TrackAnalysis {
            start: 9600,
            end: 19_200,
            rate_hz: 48_000,
            integrated_lufs: None,
            true_peak_dbtp: None,
            dynamic_range_db: None,
            sample_peak: 0.0,
            track_gain_db: None,
        });
        assert!(summary.contains("Integrated loudness: Unavailable"));
        assert!(summary.contains("Sample peak: Unavailable"));
        assert!(summary.contains("9600–19200 (end excluded)"));
        assert!(!summary.contains("-inf"));
    }
}
