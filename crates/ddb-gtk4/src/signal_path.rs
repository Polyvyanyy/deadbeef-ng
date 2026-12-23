//! Read-only playback diagnostics with separate source, transport and graph observations.
use ddb_core::{
    PlaybackStatus, SignalBackend, SignalDither, SignalDsp, SignalDspStages, SignalPath,
    SignalPathFailure, SignalProcessing, SignalRackStage, SignalReplayGain, Snapshot,
};
use ddb_plugin_api::{AlsaRoute, BitOrder, DsdWord, Encoding, Format, WireEncoding, WireFormat};
use gtk::prelude::*;
use std::{cell::RefCell, rc::Rc};

const PIPEWIRE_HINT_PATH: &str = "~/.config/pipewire/pipewire.conf.d/deadbeef-hires.conf";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct GraphView {
    pub requested_sink: Option<String>,
    pub linked_sink: Option<String>,
    pub rate_hz: Option<u32>,
    pub sink_volume_unity: Option<bool>,
    pub raw_link_verified: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Readout {
    pub active: bool,
    pub source: Option<Format>,
    pub processing: Option<String>,
    pub accepted: Option<WireFormat>,
    pub expected_dop_rate: Option<u32>,
    pub graph: Option<GraphView>,
    pub output_route: Option<String>,
    pub warnings: Vec<String>,
    pub last_failure: Option<String>,
    pub suggested_carrier_rate: Option<u32>,
}

impl Readout {
    pub(crate) fn from_snapshot(snapshot: &Snapshot) -> Self {
        let head = snapshot.playhead;
        let active = head.entry.is_some() && head.status != PlaybackStatus::Stopped;
        let path = snapshot
            .signal_path
            .as_deref()
            .filter(|path| active && path.epoch == head.epoch);
        let failure = snapshot.signal_path_failure.as_deref();
        let mut warnings = path.map_or_else(Vec::new, dop_warnings);
        let suggested_carrier_rate = path
            .filter(|_| !warnings.is_empty())
            .and_then(|path| path.expected_dop_rate_hz)
            .or_else(|| failure.and_then(|failure| failure.attempted.expected_dop_rate_hz));
        if let Some(note) = path.and_then(pcm_clock_warning) {
            warnings.push(note);
        }
        Self {
            active,
            source: path
                .and_then(|path| path.source)
                .or_else(|| active.then_some(head.source_format).flatten()),
            processing: path.and_then(processing_text),
            accepted: path
                .and_then(|path| path.wire)
                .or_else(|| active.then_some(head.wire_format).flatten()),
            expected_dop_rate: path.and_then(|path| path.expected_dop_rate_hz),
            graph: path
                .filter(|path| path.backend == SignalBackend::PipeWire)
                .map(GraphView::from_path),
            output_route: path.and_then(non_pipewire_route),
            warnings,
            last_failure: failure.map(failure_text),
            suggested_carrier_rate,
        }
    }
}

fn stage_names(stages: SignalDspStages) -> Vec<&'static str> {
    let mut names = [
        (stages.parametric_eq, "Parametric EQ"),
        (stages.bs2b, "BS2B crossfeed"),
        (stages.fir_convolver, "FIR convolver"),
        (stages.pitch_tempo, "Pitch/tempo"),
        (stages.limiter, "Limiter"),
        (stages.channel_matrix, "Channel matrix / mono"),
        (stages.crossfade, "Crossfade"),
        (stages.resampler, "Player resampler"),
    ]
    .into_iter()
    .filter_map(|(reported, name)| reported.then_some(name))
    .collect::<Vec<_>>();
    if let Some(mode) = stages.dither {
        names.push(match mode {
            SignalDither::Tpdf => "TPDF dither",
            SignalDither::NoiseShaped => "Noise-shaped dither",
        });
    }
    names
}

fn dsp_text(mut dsp: SignalDsp, wire: WireFormat) -> String {
    // Dither is only evidence of application-side integer precision reduction.
    let floating = wire.encoding == WireEncoding::F32Le;
    if floating {
        dsp.prepared.dither = None;
        dsp.submitted.dither = None;
    }
    let reported = stage_names(dsp.submitted);
    let pending = stage_names(SignalDspStages {
        parametric_eq: dsp.prepared.parametric_eq && !dsp.submitted.parametric_eq,
        bs2b: dsp.prepared.bs2b && !dsp.submitted.bs2b,
        fir_convolver: dsp.prepared.fir_convolver && !dsp.submitted.fir_convolver,
        pitch_tempo: dsp.prepared.pitch_tempo && !dsp.submitted.pitch_tempo,
        limiter: dsp.prepared.limiter && !dsp.submitted.limiter,
        channel_matrix: dsp.prepared.channel_matrix && !dsp.submitted.channel_matrix,
        crossfade: dsp.prepared.crossfade && !dsp.submitted.crossfade,
        resampler: dsp.prepared.resampler && !dsp.submitted.resampler,
        dither: dsp
            .prepared
            .dither
            .filter(|mode| Some(*mode) != dsp.submitted.dither),
    });
    let mut lines = vec![if reported.is_empty() {
        "No listed stages reported in submitted PCM.".to_owned()
    } else {
        format!("Reported in submitted PCM: {}.", reported.join(", "))
    }];
    if !pending.is_empty() {
        lines.push(format!(
            "Prepared, not reported in submitted PCM: {}.",
            pending.join(", ")
        ));
    }
    if let Some(rack) = dsp.rack {
        let chain = |order: [Option<SignalRackStage>; 4]| {
            order
                .into_iter()
                .flatten()
                .map(|stage| match stage {
                    SignalRackStage::GraphicEq => "SuperEQ",
                    SignalRackStage::ParametricEq => "Parametric EQ",
                    SignalRackStage::Fir => "FIR convolver",
                    SignalRackStage::Bs2b => "BS2B crossfeed",
                })
                .collect::<Vec<_>>()
                .join(" → ")
        };
        let submitted = chain(rack.submitted);
        let prepared = chain(rack.prepared);
        if !submitted.is_empty() {
            lines.push(format!("PCM rack on submitted audio: {submitted}."));
        }
        if !prepared.is_empty() && prepared != submitted {
            lines.push(format!("PCM rack prepared: {prepared}."));
        }
    }
    if floating {
        lines.push("Dither is not used for this floating-point transport.".to_owned());
    } else if dsp.submitted.dither.is_none() {
        lines.push("No dither reported in submitted PCM.".to_owned());
    }
    lines.push(
        match dsp.replaygain {
            SignalReplayGain::Applied => "ReplayGain gain was observed in submitted PCM.",
            SignalReplayGain::NotObserved => "No ReplayGain gain was reported in submitted PCM.",
            SignalReplayGain::Untracked => {
                "ReplayGain contribution could not be isolated from other processing."
            }
        }
        .into(),
    );
    lines.push(
        "Only the listed player stages are tracked; this is not a complete DSP chain.".to_owned(),
    );
    lines.join("\n")
}

fn processing_text(path: &SignalPath) -> Option<String> {
    let summary = match path.processing {
        SignalProcessing::Unknown => return None,
        SignalProcessing::Bypassed => {
            return Some("Player DSP bypass reported; this does not verify later stages.".into())
        }
        SignalProcessing::Pcm => "PCM playback pipeline.",
        SignalProcessing::DsdToPcm => "DSD converted to PCM.",
    };
    let details = match (path.wire, path.dsp) {
        (Some(wire), Some(dsp)) if !wire.is_passthrough() => dsp_text(dsp, wire),
        _ => "Individual player DSP stages were not reported for this path.".to_owned(),
    };
    Some(format!("{summary}\n{details}"))
}

impl GraphView {
    fn from_path(path: &SignalPath) -> Self {
        Self {
            requested_sink: path.requested_sink.clone(),
            linked_sink: path.actual_sink.clone(),
            rate_hz: path.output.graph_rate_hz,
            sink_volume_unity: path.output.sink_volume_unity,
            raw_link_verified: path.output.raw_link_verified,
        }
    }
}

fn non_pipewire_route(path: &SignalPath) -> Option<String> {
    match path.backend {
        SignalBackend::Alsa => {
            let requested = path.requested_sink.as_deref().unwrap_or("not specified");
            let observed = match path.alsa_route {
                Some(AlsaRoute::KernelPcm) => {
                    "Direct ALSA kernel PCM observed on this handle. DAC not verified."
                }
                Some(AlsaRoute::SoftwarePlugin) => {
                    "An ALSA software PCM plugin was observed on this handle."
                }
                None => "No accepted ALSA PCM handle type was measured.",
            };
            Some(format!("Requested ALSA endpoint: {requested}\n{observed}"))
        }
        SignalBackend::Null => Some("Software Null output; no physical device.".into()),
        SignalBackend::Unknown | SignalBackend::PipeWire => None,
    }
}

fn pcm_clock_warning(path: &SignalPath) -> Option<String> {
    if path.backend != SignalBackend::PipeWire || path.expected_dop_rate_hz.is_some() {
        return None;
    }
    let wire = path.wire.filter(|wire| !wire.is_passthrough())?;
    let graph = path
        .output
        .graph_rate_hz
        .filter(|&rate| rate != 0 && rate != wire.rate)?;
    Some(format!(
        "Accepted PCM stream: {} Hz. Observed PipeWire graph clock: {graph} Hz. These rates differ; the downstream route is not verified bit-perfect.",
        wire.rate,
    ))
}

fn dop_warnings(path: &SignalPath) -> Vec<String> {
    if path.backend != SignalBackend::PipeWire {
        return Vec::new();
    }
    let Some(required) = path.expected_dop_rate_hz else {
        return Vec::new();
    };
    let mut notes = Vec::new();
    if let Some(graph) = path.output.graph_rate_hz.filter(|&rate| rate != required) {
        notes.push(format!(
            "Clock mismatch: DoP needs a {required} Hz carrier, but PipeWire reported {graph} Hz. Stop playback, confirm the endpoint supports DoP, and recheck the graph at the required rate. Forced DoP does not fall back to PCM."
        ));
    }
    if path.output.sink_volume_unity == Some(false) {
        notes.push(
            "Non-unity sink volume observed. Stop playback and check that the player and sink are at unity (0 dB / 100%) and that no volume or effects change the DoP carrier."
                .into(),
        );
    }
    if path.output.raw_link_verified == Some(false) {
        notes.push(
            "The linked transport did not pass the raw-link check. Verify the sink and its route before retrying DoP, or explicitly select the PCM conversion mode."
                .into(),
        );
    }
    notes
}

fn failure_text(failure: &SignalPathFailure) -> String {
    let attempt = &failure.attempted;
    let mut lines = vec![failure.reason.clone()];
    if let Some(source) = attempt.source {
        lines.push(format!("Attempted source: {}", source_format(source)));
    }
    if let Some(wire) = attempt.wire {
        lines.push(format!(
            "Output accepted during the attempt: {}",
            wire_format(wire)
        ));
    }
    if let Some(processing) = processing_text(attempt) {
        lines.push(format!(
            "Player processing during the attempt: {processing}"
        ));
    }
    if let Some(rate) = attempt.expected_dop_rate_hz {
        lines.push(format!("Required DoP carrier: {rate} Hz"));
    }
    if let Some(rate) = attempt.output.graph_rate_hz {
        lines.push(format!(
            "Graph clock observed during the attempt: {rate} Hz"
        ));
    }
    if let Some(sink) = &attempt.requested_sink {
        lines.push(format!("Requested sink during the attempt: {sink}"));
    }
    if let Some(sink) = &attempt.actual_sink {
        lines.push(format!("Linked sink during the attempt: {sink}"));
    }
    if let Some(route) = non_pipewire_route(attempt) {
        lines.push(route);
    }
    let warnings = dop_warnings(attempt);
    let mut text = lines.join("\n");
    if !warnings.is_empty() {
        text.push_str("\n\n");
        text.push_str(&warnings.join("\n\n"));
    }
    text
}

fn channels(channels: u16) -> String {
    match channels {
        1 => "mono".into(),
        2 => "stereo".into(),
        0 => "channels not reported".into(),
        count => format!("{count} channels"),
    }
}

fn source_format(format: Format) -> String {
    let rate_text = crate::adwaita_theme::format_sample_rate(format.rate);
    let (name, suffix) = match format.encoding {
        Encoding::S32 { valid_bits } => (format!("{valid_bits}-bit PCM"), ""),
        Encoding::F32 => ("Float PCM (decoded)".into(), ""),
        Encoding::DsdMsb => ("DSD".into(), " per channel"),
    };
    format!(
        "{name} · {rate_text}{suffix} · {}",
        channels(format.channels)
    )
}

fn wire_format(format: WireFormat) -> String {
    let (name, unit) = match format.encoding {
        WireEncoding::S16Le => ("PCM S16 LE".into(), "Hz"),
        WireEncoding::S24PackedLe => ("PCM S24 packed LE".into(), "Hz"),
        WireEncoding::S24Le => ("PCM S24 in 32-bit LE".into(), "Hz"),
        WireEncoding::S32Le => ("PCM S32 LE".into(), "Hz"),
        WireEncoding::F32Le => ("PCM F32 LE".into(), "Hz"),
        WireEncoding::Dop24PackedLe => ("DoP · 24-bit packed LE carrier".into(), "Hz carrier"),
        WireEncoding::DopS32Le => ("DoP · 32-bit LE carrier container".into(), "Hz carrier"),
        WireEncoding::NativeDsd { word, order } => {
            let word = match word {
                DsdWord::U8 => "U8",
                DsdWord::U16Be => "U16 BE",
                DsdWord::U16Le => "U16 LE",
                DsdWord::U32Be => "U32 BE",
                DsdWord::U32Le => "U32 LE",
            };
            let order = match order {
                BitOrder::MsbFirst => "MSB first",
                BitOrder::LsbFirst => "LSB first",
            };
            (
                format!("Native DSD · {word}, {order}"),
                "transport frames/s",
            )
        }
    };
    format!(
        "{name} · {} {unit} · {}",
        format.rate,
        channels(format.channels)
    )
}

fn graph_text(graph: &GraphView) -> String {
    let requested = graph.requested_sink.as_deref().unwrap_or("not specified");
    let linked = graph.linked_sink.as_deref().unwrap_or("not observed");
    let rate = graph
        .rate_hz
        .map_or_else(|| "not measured".into(), |rate| format!("{rate} Hz"));
    let gain = match graph.sink_volume_unity {
        Some(true) => "unity observed",
        Some(false) => "non-unity observed",
        None => "not measured",
    };
    let raw = match graph.raw_link_verified {
        Some(true) => "passed",
        Some(false) => "did not pass",
        None => "not measured",
    };
    format!(
        "Requested sink: {requested}\nLinked sink: {linked}\nPipeWire graph clock: {rate}\nSink volume: {gain}\nRaw-link check: {raw}"
    )
}

fn rate_hint(carrier: u32) -> Option<String> {
    if carrier == 0 {
        return None;
    }
    let mut rates = vec![44_100, 48_000, carrier];
    rates.sort_unstable();
    rates.dedup();
    let values = rates
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(" ");
    Some(format!(
        "context.properties = {{\n    default.clock.allowed-rates = [ {values} ]\n}}"
    ))
}

fn value_label() -> gtk::Label {
    gtk::Label::builder()
        .xalign(0.0)
        .selectable(true)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .build()
}

fn heading(title: &str) -> gtk::Label {
    let label = gtk::Label::builder().label(title).xalign(0.0).build();
    label.add_css_class("heading");
    label
}

fn section(body: &gtk::Box, title: &str) -> gtk::Label {
    body.append(&heading(title));
    let label = value_label();
    label.set_margin_bottom(5);
    body.append(&label);
    label
}

struct Dialog {
    sheet: crate::overlay_dialog::WeakSheet,
    current: gtk::Box,
    inactive: gtk::Label,
    source: gtk::Label,
    processing: gtk::Label,
    accepted: gtk::Label,
    graph: gtk::Label,
    warnings: gtk::Box,
    warning_text: gtk::Label,
    last_failure: gtk::Box,
    failure_text: gtk::Label,
    hint: gtk::Box,
    config: gtk::Label,
}

impl Dialog {
    fn new(owner: &gtk::ApplicationWindow, path: &Readout) -> (crate::overlay_dialog::Sheet, Self) {
        let (width, height) = crate::preferences::preference_size(owner);
        let compact = !path.active
            && path.last_failure.is_none()
            && path.warnings.is_empty()
            && path.suggested_carrier_rate.is_none();
        let (width, height) = if compact {
            (width.min(440), height.min(205))
        } else {
            (width.min(660), height.min(470))
        };
        let sheet = crate::overlay_dialog::Sheet::new(owner, "Signal Path", width, height, false);
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
        body.set_margin_top(13);
        body.set_margin_bottom(13);
        body.set_margin_start(15);
        body.set_margin_end(15);
        let current = gtk::Box::new(gtk::Orientation::Vertical, 8);
        if crate::adwaita_theme::is_modern() {
            current.add_css_class("ddb-pref-card");
        }
        let inactive = gtk::Label::builder()
            .label("No active playback path. Start playback to see the signal path.")
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .justify(gtk::Justification::Center)
            .wrap(true)
            .build();
        inactive.add_css_class("dim-label");
        body.set_vexpand(true);
        body.append(&inactive);
        body.append(&current);
        let source = section(&current, "Source reported by decoder");
        let processing = section(&current, "Processing");
        let accepted = section(&current, "Accepted output transport");
        let graph = section(&current, "Output route");
        let warning_note = value_label();
        warning_note.set_label(
            "A matching stream format does not verify that a physical DAC received unaltered audio.",
        );
        warning_note.add_css_class("dim-label");
        current.append(&warning_note);

        let warnings = gtk::Box::new(gtk::Orientation::Vertical, 5);
        let warning_text = section(&warnings, "Check the current path");
        body.append(&warnings);
        let last_failure = gtk::Box::new(gtk::Orientation::Vertical, 5);
        let failure_text = section(&last_failure, "Last rejected playback attempt");
        body.append(&last_failure);

        let hint = gtk::Box::new(gtk::Orientation::Vertical, 5);
        hint.append(&heading("Optional PipeWire configuration example"));
        let path = value_label();
        path.set_label(PIPEWIRE_HINT_PATH);
        hint.append(&path);
        let explain = value_label();
        explain.set_label("Add the required carrier rate to your existing list of rates. This only allows a switch when the graph is idle; it does not force the rate or verify hardware support. Nothing is written or restarted here.");
        hint.append(&explain);
        let config = value_label();
        config.add_css_class("monospace");
        let frame = gtk::Frame::new(None);
        if crate::adwaita_theme::is_modern() {
            frame.add_css_class("ddb-pref-card");
        }
        frame.set_child(Some(&config));
        hint.append(&frame);
        let copy = gtk::Button::with_label("Copy Example");
        if !crate::adwaita_theme::is_modern() {
            copy.add_css_class("ddb-pill-btn");
        }
        copy.set_halign(gtk::Align::Start);
        let text = config.downgrade();
        copy.connect_clicked(move |button| {
            if let Some(text) = text.upgrade() {
                gtk::prelude::WidgetExt::display(button)
                    .clipboard()
                    .set_text(&text.label());
                button.set_label("Copied!");
                let weak_btn = button.downgrade();
                gtk::glib::timeout_add_local_once(std::time::Duration::from_secs(2), move || {
                    if let Some(btn) = weak_btn.upgrade() {
                        btn.set_label("Copy Example");
                    }
                });
            }
        });
        hint.append(&copy);
        body.append(&hint);

        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .vexpand(true)
            .child(&body)
            .build();
        root.append(&scroller);
        let footer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        footer.add_css_class("ddb-prefs-footer");
        let close = gtk::Button::with_label("Close");
        if !crate::adwaita_theme::is_modern() {
            close.add_css_class("ddb-pill-btn");
        }
        close.set_hexpand(true);
        close.set_halign(gtk::Align::End);
        footer.append(&close);
        let owner = sheet.downgrade();
        close.connect_clicked(move |_| {
            if let Some(sheet) = owner.upgrade() {
                sheet.close();
            }
        });
        root.append(&footer);
        let owner = sheet.downgrade();
        sheet.on_escape(move || {
            if let Some(sheet) = owner.upgrade() {
                sheet.close();
            }
        });
        sheet.set_child(Some(&root));
        sheet.focus_widget(&close);
        (
            sheet.clone(),
            Self {
                sheet: sheet.downgrade(),
                current,
                inactive,
                source,
                processing,
                accepted,
                graph,
                warnings,
                warning_text,
                last_failure,
                failure_text,
                hint,
                config,
            },
        )
    }

    fn show(&self, path: &Readout) {
        self.current.set_visible(path.active);
        self.inactive.set_visible(!path.active);
        let only_idle = !path.active
            && path.last_failure.is_none()
            && path.warnings.is_empty()
            && path.suggested_carrier_rate.is_none();
        self.inactive.set_vexpand(only_idle);
        self.source.set_label(
            &path
                .source
                .map_or_else(|| "Not reported".into(), source_format),
        );
        self.processing
            .set_label(path.processing.as_deref().unwrap_or("Not reported"));
        let mut format = path
            .accepted
            .map_or_else(|| "No format reported as accepted".into(), wire_format);
        if let Some(rate) = path.expected_dop_rate {
            format.push_str(&format!("\nRequested DoP carrier: {rate} Hz"));
        }
        self.accepted.set_label(&format);
        let route = path
            .graph
            .as_ref()
            .map(graph_text)
            .or_else(|| path.output_route.clone())
            .unwrap_or_else(|| "Not measured for this path".into());
        self.graph.set_label(&route);

        self.warnings.set_visible(!path.warnings.is_empty());
        self.warning_text.set_label(&path.warnings.join("\n\n"));
        self.last_failure.set_visible(path.last_failure.is_some());
        self.failure_text
            .set_label(path.last_failure.as_deref().unwrap_or(""));
        let example = path.suggested_carrier_rate.and_then(rate_hint);
        self.hint.set_visible(example.is_some());
        self.config.set_label(example.as_deref().unwrap_or(""));
    }
}

#[derive(Default)]
struct State {
    readout: Readout,
    dialog: Option<Dialog>,
}

pub(crate) struct SignalPathView {
    pub button: gtk::Button,
    state: Rc<RefCell<State>>,
}

impl SignalPathView {
    pub(crate) fn new(owner: &gtk::ApplicationWindow) -> Self {
        let state = Rc::new(RefCell::new(State::default()));
        let button = gtk::Button::with_label("Signal Path…");
        button.add_css_class("flat");
        button.set_tooltip_text(Some(
            "Inspect the decoder, processing, output and measured graph",
        ));
        let weak_owner = owner.downgrade();
        let view = state.clone();
        button.connect_clicked(move |_| {
            let mut state = view.borrow_mut();
            if let Some(existing) = state
                .dialog
                .as_ref()
                .and_then(|dialog| dialog.sheet.upgrade())
                .filter(|s| s.is_visible())
            {
                existing.present();
            } else if let Some(owner) = weak_owner.upgrade() {
                let (sheet, dialog) = Dialog::new(&owner, &state.readout);
                dialog.show(&state.readout);
                state.dialog = Some(dialog);
                sheet.present();
            }
        });
        Self { button, state }
    }

    pub(crate) fn update(&self, readout: Readout) {
        let mut state = self.state.borrow_mut();
        if state.readout == readout {
            return;
        }
        if let Some(dialog) = &state.dialog {
            if dialog.sheet.upgrade().is_some_and(|s| s.is_visible()) {
                dialog.show(&readout);
            } else {
                state.dialog = None;
            }
        }
        state.readout = readout;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoded_format_dop_transport_and_graph_are_separate_observations() {
        let source = Format {
            rate: 2_822_400,
            channels: 2,
            channel_mask: 3,
            encoding: Encoding::DsdMsb,
        };
        let wire = WireFormat {
            rate: 176_400,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::DopS32Le,
        };
        assert_eq!(
            source_format(source),
            "DSD · 2.8 MHz per channel · stereo"
        );
        assert!(wire_format(wire).contains("176400 Hz carrier"));
        let graph = GraphView {
            requested_sink: Some("synthetic.requested".into()),
            rate_hz: Some(48_000),
            ..Default::default()
        };
        assert_eq!(
            graph_text(&graph),
            "Requested sink: synthetic.requested\nLinked sink: not observed\nPipeWire graph clock: 48000 Hz\nSink volume: not measured\nRaw-link check: not measured"
        );
        let example = rate_hint(wire.rate).unwrap();
        assert!(example.contains("default.clock.allowed-rates = [ 44100 48000 176400 ]"));
        assert!(!example.contains("force-rate"));
        assert_eq!(rate_hint(0), None);
    }

    fn pcm(encoding: WireEncoding, observed: SignalDsp) -> SignalPath {
        SignalPath {
            epoch: 7,
            backend: SignalBackend::PipeWire,
            source: Some(Format {
                rate: 48_000,
                channels: 2,
                channel_mask: 3,
                encoding: Encoding::S32 { valid_bits: 16 },
            }),
            wire: Some(WireFormat {
                rate: 48_000,
                channels: 2,
                channel_mask: 3,
                encoding,
            }),
            processing: SignalProcessing::Pcm,
            dsp: Some(observed),
            ..Default::default()
        }
    }

    #[test]
    fn alsa_handle_evidence_is_not_a_pipewire_graph_or_verified_dac() {
        let mut path = pcm(WireEncoding::S16Le, SignalDsp::default());
        path.backend = SignalBackend::Alsa;
        path.requested_sink = Some("synthetic.endpoint".into());
        path.alsa_route = Some(AlsaRoute::SoftwarePlugin);
        let readout = Readout::from_snapshot(&Snapshot {
            playhead: ddb_core::Playhead {
                entry: Some(ddb_plugin_api::EntryId(7)),
                epoch: 7,
                status: PlaybackStatus::Playing,
                ..Default::default()
            },
            signal_path: Some(std::sync::Arc::new(path.clone())),
            ..Default::default()
        });
        assert!(readout.graph.is_none());
        assert!(readout
            .output_route
            .unwrap()
            .contains("software PCM plugin"));
        path.alsa_route = Some(AlsaRoute::KernelPcm);
        assert!(non_pipewire_route(&path)
            .unwrap()
            .contains("DAC not verified"));
        path.alsa_route = None;
        assert!(non_pipewire_route(&path)
            .unwrap()
            .contains("No accepted ALSA PCM handle"));
        path.backend = SignalBackend::Null;
        assert_eq!(
            non_pipewire_route(&path).as_deref(),
            Some("Software Null output; no physical device.")
        );
    }

    #[test]
    fn observed_rack_order_is_not_inferred_from_prepare_or_settings() {
        use ddb_core::{SignalDspRack, SignalRackStage::*};
        let path = pcm(
            WireEncoding::F32Le,
            SignalDsp {
                rack: Some(SignalDspRack {
                    prepared: [Some(Fir), Some(GraphicEq), Some(Bs2b), None],
                    submitted: [Some(Fir), Some(Bs2b), None, None],
                }),
                ..Default::default()
            },
        );
        let processing = processing_text(&path).unwrap();
        assert!(processing.contains("PCM rack on submitted audio: FIR convolver → BS2B crossfeed."));
        assert!(processing.contains("PCM rack prepared: FIR convolver → SuperEQ → BS2B crossfeed."));
    }

    #[test]
    fn only_submitted_integer_dither_is_listed_as_applied() {
        let mut path = pcm(
            WireEncoding::S16Le,
            SignalDsp {
                prepared: SignalDspStages {
                    dither: Some(SignalDither::NoiseShaped),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let pending = processing_text(&path).unwrap();
        assert!(pending.contains("No listed stages reported in submitted PCM."));
        assert!(pending.contains("Prepared, not reported in submitted PCM: Noise-shaped dither."));
        assert!(pending.contains("No dither reported in submitted PCM."));
        assert!(!pending.contains("no effects"));

        path.dsp.as_mut().unwrap().submitted.dither = Some(SignalDither::NoiseShaped);
        let active = processing_text(&path).unwrap();
        assert!(active.contains("Reported in submitted PCM: Noise-shaped dither."));
        assert!(!active.contains("Prepared"));
        assert!(!active.contains("No dither"));

        // Float cannot claim integer dithering, even with stale stage metadata.
        path.wire.as_mut().unwrap().encoding = WireEncoding::F32Le;
        let float = processing_text(&path).unwrap();
        assert!(float.contains("Dither is not used for this floating-point transport."));
        assert!(!float.contains("Noise-shaped"));
    }

    #[test]
    fn actual_signal_path_dialog_keeps_submitted_prepared_and_rejected_separate() {
        use ddb_core::Playhead;
        use ddb_plugin_api::EntryId;
        use std::sync::Arc;

        if std::env::var("DDB_TEST_SIGNAL_DSP_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let app = gtk::Application::builder()
            .application_id("io.github.deadbeef_ng.signal_test")
            .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gtk::gio::Cancellable::NONE).unwrap();
        let owner = gtk::ApplicationWindow::new(&app);
        let initial = Readout {
            active: true,
            ..Readout::default()
        };
        let (sheet, dialog) = Dialog::new(&owner, &initial);
        let window = sheet.fallback_window().unwrap();
        window.present();
        if std::env::var("DDB_TEST_SIGNAL_DSP_HIDPI").as_deref() == Ok("1") {
            // This case uses a 1600×900 Xvfb screen at GDK_SCALE=2.
            assert_eq!(window.default_size(), (660, 394));
            let footer = window.child().unwrap().last_child().unwrap();
            let close = footer.first_child().unwrap();
            let context = gtk::glib::MainContext::default();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while !close.is_mapped() || close.height() == 0 {
                context.iteration(false);
                assert!(
                    std::time::Instant::now() < deadline,
                    "Close was not allocated"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let bounds = close.compute_bounds(window).unwrap();
            assert!(bounds.y() + bounds.height() <= window.height() as f32);
        }

        let submitted = SignalDspStages {
            bs2b: true,
            fir_convolver: true,
            ..Default::default()
        };
        let path = pcm(
            WireEncoding::F32Le,
            SignalDsp {
                prepared: SignalDspStages {
                    parametric_eq: true,
                    pitch_tempo: true,
                    resampler: true,
                    ..submitted
                },
                submitted,
                ..Default::default()
            },
        );
        let mut snapshot = Snapshot {
            playhead: Playhead {
                entry: Some(EntryId(3)),
                epoch: 7,
                status: PlaybackStatus::Playing,
                ..Default::default()
            },
            signal_path: Some(Arc::new(path.clone())),
            ..Default::default()
        };
        dialog.show(&Readout::from_snapshot(&snapshot));
        let text = dialog.processing.text();
        assert!(text.contains("Reported in submitted PCM: BS2B crossfeed, FIR convolver."));
        assert!(text.contains(
            "Prepared, not reported in submitted PCM: Parametric EQ, Pitch/tempo, Player resampler."
        ));
        assert!(text.contains("Dither is not used for this floating-point transport."));
        assert!(dialog.current.is_visible());
        assert!(!dialog.last_failure.is_visible());
        assert!(dialog
            .graph
            .text()
            .contains("PipeWire graph clock: not measured"));

        // The ordinary PCM warning compares observed graph clock with the
        // accepted stream, not the source clock or a DoP request.
        let mismatched = Arc::make_mut(snapshot.signal_path.as_mut().unwrap());
        mismatched.wire.as_mut().unwrap().rate = 96_000;
        mismatched.output.graph_rate_hz = Some(48_000);
        mismatched.output.raw_link_verified = Some(true);
        mismatched.output.sink_volume_unity = Some(true);
        let readout = Readout::from_snapshot(&snapshot);
        assert_eq!(readout.suggested_carrier_rate, None);
        dialog.show(&readout);
        assert!(dialog.warnings.is_visible());
        assert!(dialog
            .warning_text
            .text()
            .contains("Accepted PCM stream: 96000 Hz. Observed PipeWire graph clock: 48000 Hz."));
        assert!(dialog
            .warning_text
            .text()
            .contains("not verified bit-perfect"));
        Arc::make_mut(snapshot.signal_path.as_mut().unwrap())
            .output
            .graph_rate_hz = Some(96_000);
        dialog.show(&Readout::from_snapshot(&snapshot));
        assert!(!dialog.warnings.is_visible());

        // An output release or unobserved path cannot keep an applied stage.
        let stale = Arc::make_mut(snapshot.signal_path.as_mut().unwrap());
        stale.dsp = None;
        stale.wire = None;
        dialog.show(&Readout::from_snapshot(&snapshot));
        assert!(dialog.processing.text().contains("were not reported"));
        assert!(!dialog.processing.text().contains("BS2B"));

        let raw = Arc::make_mut(snapshot.signal_path.as_mut().unwrap());
        raw.processing = SignalProcessing::Bypassed;
        raw.wire = Some(WireFormat {
            encoding: WireEncoding::DopS32Le,
            ..path.wire.unwrap()
        });
        dialog.show(&Readout::from_snapshot(&snapshot));
        assert!(dialog
            .processing
            .text()
            .contains("Player DSP bypass reported"));
        assert!(!dialog.processing.text().contains("Dither"));

        snapshot.playhead.status = PlaybackStatus::Stopped;
        snapshot.playhead.epoch = 8;
        snapshot.signal_path_failure = Some(Arc::new(SignalPathFailure {
            attempted: path,
            reason: "Synthetic transport rejected".into(),
        }));
        dialog.show(&Readout::from_snapshot(&snapshot));
        assert!(!dialog.current.is_visible());
        assert!(dialog.inactive.is_visible());
        assert!(dialog.last_failure.is_visible());
        assert!(dialog
            .failure_text
            .text()
            .contains("Synthetic transport rejected"));
        assert!(dialog
            .failure_text
            .text()
            .contains("Player processing during the attempt"));
        assert!(dialog.failure_text.text().contains("BS2B crossfeed"));
        assert!(!dialog.processing.text().contains("BS2B"));
        window.close();
    }

    #[test]
    fn pcm_warning_requires_an_accepted_stream_and_a_different_measured_graph() {
        let mut path = pcm(WireEncoding::S32Le, SignalDsp::default());
        let wire_rate = path.wire.unwrap().rate;
        for rate in [None, Some(0), Some(wire_rate)] {
            path.output.graph_rate_hz = rate;
            assert_eq!(pcm_clock_warning(&path), None);
        }
        path.output.graph_rate_hz = Some(48_000);
        path.wire.as_mut().unwrap().rate = 96_000;
        assert!(pcm_clock_warning(&path).unwrap().contains("rates differ"));
        path.backend = SignalBackend::Alsa;
        assert_eq!(pcm_clock_warning(&path), None);
        path.backend = SignalBackend::PipeWire;
        path.wire.as_mut().unwrap().encoding = WireEncoding::DopS32Le;
        assert_eq!(pcm_clock_warning(&path), None);
        path.wire = None;
        assert_eq!(pcm_clock_warning(&path), None);
    }

    #[test]
    fn stale_diagnostics_are_never_treated_as_current_playback() {
        use ddb_core::Playhead;
        use ddb_plugin_api::{EntryId, OutputDiagnostics};
        use std::sync::Arc;

        let source = Format {
            rate: 2_822_400,
            channels: 2,
            channel_mask: 3,
            encoding: Encoding::DsdMsb,
        };
        let wire = WireFormat {
            rate: 176_400,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::DopS32Le,
        };
        let attempt = SignalPath {
            epoch: 7,
            backend: SignalBackend::PipeWire,
            alsa_route: None,
            source: Some(source),
            wire: Some(wire),
            output: OutputDiagnostics {
                graph_rate_hz: Some(48_000),
                sink_volume_unity: Some(false),
                raw_link_verified: Some(false),
            },
            requested_sink: Some("synthetic.target".into()),
            actual_sink: None,
            processing: SignalProcessing::Bypassed,
            dsp: None,
            expected_dop_rate_hz: Some(176_400),
        };
        let mut snapshot = Snapshot {
            playhead: Playhead {
                entry: Some(EntryId(3)),
                epoch: 7,
                status: PlaybackStatus::Playing,
                ..Default::default()
            },
            signal_path: Some(Arc::new(attempt.clone())),
            ..Default::default()
        };
        let observed = Readout::from_snapshot(&snapshot);
        assert!(observed.active);
        assert_eq!(observed.source, Some(source));
        assert_eq!(observed.accepted, Some(wire));
        assert_eq!(observed.warnings.len(), 3);
        assert_eq!(observed.suggested_carrier_rate, Some(wire.rate));
        assert!(observed.graph.unwrap().linked_sink.is_none());

        snapshot.playhead.status = PlaybackStatus::Stopped;
        snapshot.playhead.epoch = 8;
        snapshot.signal_path_failure = Some(Arc::new(SignalPathFailure {
            attempted: attempt,
            reason: "Synthetic rejected clock".into(),
        }));
        let rejected = Readout::from_snapshot(&snapshot);
        assert!(!rejected.active);
        assert_eq!(rejected.source, None);
        assert_eq!(rejected.accepted, None);
        assert_eq!(rejected.graph, None);
        assert!(rejected.warnings.is_empty());
        let failure = rejected.last_failure.unwrap();
        assert!(failure.contains("Synthetic rejected clock"));
        assert!(failure.contains("48000 Hz"));
        assert_eq!(rejected.suggested_carrier_rate, Some(176_400));
    }
}
