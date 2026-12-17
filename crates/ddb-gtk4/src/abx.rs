use crate::{
    abx_control::{
        AbxAction, AbxCapabilities, AbxControl, AbxExcerptRequest, AbxLane, AbxSource, AbxState,
        AbxView,
    },
    files::TrackActionTarget,
};
use gtk::{gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

pub(crate) struct Actions {
    window: glib::WeakRef<gtk::ApplicationWindow>,
    notice: glib::WeakRef<gtk::Label>,
    service: Arc<dyn AbxControl>,
    shown: glib::WeakRef<gtk::Window>,
    choosing: Cell<bool>,
}

fn source(rows: Result<Vec<TrackActionTarget>, String>) -> Result<AbxSource, String> {
    let marks = rows?;
    match marks.len() {
        1 => marks
            .into_iter()
            .next()
            .map(AbxSource::Peq)
            .ok_or_else(|| "Mark one playlist track to compare EQ.".to_owned()),
        2 => {
            let [a, b]: [TrackActionTarget; 2] = marks
                .try_into()
                .map_err(|_| "Mark two distinct playlist rows.".to_owned())?;
            if a.entry == b.entry {
                return Err("Mark two distinct playlist rows.".to_owned());
            }
            Ok(AbxSource::Tracks([a, b]))
        }
        _ => Err("Mark two tracks for comparison, or one to compare its EQ.".to_owned()),
    }
}

impl Actions {
    pub(crate) fn new(
        window: &gtk::ApplicationWindow,
        notice: &gtk::Label,
        service: Arc<dyn AbxControl>,
    ) -> Rc<Self> {
        Rc::new(Self {
            window: window.downgrade(),
            notice: notice.downgrade(),
            service,
            shown: glib::WeakRef::new(),
            choosing: Cell::new(false),
        })
    }

    pub(crate) fn open(self: &Rc<Self>, rows: Result<Vec<TrackActionTarget>, String>) {
        if let Some(window) = self.shown.upgrade().filter(|window| window.is_visible()) {
            window.present();
            return;
        }
        let Ok(source) = source(rows).map_err(|error| {
            if let Some(notice) = self.notice.upgrade() {
                notice.set_label(&error);
            }
        }) else {
            return;
        };
        let Some(parent) = self.window.upgrade() else {
            return;
        };
        if let AbxSource::Peq(target) = &source {
            if self.choosing.replace(true) {
                return;
            }
            let service = self.service.clone();
            let (owner, target) = (Rc::downgrade(self), target.clone());
            glib::spawn_future_local(async move {
                let options = gio::spawn_blocking(move || service.preset_names()).await;
                let chosen = match options {
                    Ok(Ok((peq, racks))) if peq.len() >= 2 || racks.len() >= 2 => {
                        choose_source(parent.upcast_ref(), target, peq, racks).await
                    }
                    _ => Some(source),
                };
                if let Some(owner) = owner.upgrade() {
                    owner.choosing.set(false);
                    if let Some(source) = chosen {
                        owner.show(&parent, source);
                    }
                }
            });
        } else {
            self.show(&parent, source);
        }
    }

    fn show(&self, parent: &gtk::ApplicationWindow, source: AbxSource) {
        let (window, body) = Dialog::build(Some(parent.upcast_ref()), self.service.clone(), source);
        self.shown.set(Some(&window));
        window.present();
        body.check_capabilities();
    }
}

async fn choose_source(
    parent: &gtk::Window,
    target: TrackActionTarget,
    peq: Vec<String>,
    racks: Vec<String>,
) -> Option<AbxSource> {
    let dialog = crate::modal::Modal::new(parent, "Blind Comparison Sources", 480, 310);
    dialog.add_button("Cancel", gtk::ResponseType::Cancel);
    dialog.add_button("Continue", gtk::ResponseType::Accept);
    let form = dialog.content_area();
    form.set_margin_start(12);
    form.set_margin_end(12);
    form.set_margin_top(12);
    let mut modes = vec![("Active Parametric EQ vs Bypass", 0)];
    if peq.len() >= 2 {
        modes.push(("Two Parametric EQ Presets", 1));
    }
    if racks.len() >= 2 {
        modes.push(("Two DSP Rack Presets", 2));
    }
    let chooser =
        gtk::DropDown::from_strings(&modes.iter().map(|(label, _)| *label).collect::<Vec<_>>());
    form.append(&chooser);
    let presets = gtk::StringList::new(&[]);
    let a = gtk::DropDown::new(Some(presets.clone()), None::<gtk::Expression>);
    let b = gtk::DropDown::new(Some(presets.clone()), None::<gtk::Expression>);
    let fields = gtk::Box::new(gtk::Orientation::Vertical, 6);
    fields.set_visible(false);
    fields.append(&note("Preset A"));
    fields.append(&a);
    fields.append(&note("Preset B"));
    fields.append(&b);
    form.append(&fields);
    let feedback = note("");
    form.append(&feedback);
    let mode_data = (modes.clone(), peq.clone(), racks.clone());
    let (first, second) = (a.clone(), b.clone());
    chooser.connect_selected_notify(move |chooser| {
        let mode = mode_data
            .0
            .get(chooser.selected() as usize)
            .map_or(0, |(_, id)| *id);
        fields.set_visible(mode != 0);
        while presets.n_items() != 0 {
            presets.remove(0);
        }
        for label in if mode == 1 {
            &mode_data.1
        } else {
            &mode_data.2
        } {
            presets.append(label);
        }
        first.set_selected(0);
        second.set_selected(1);
    });
    let chosen = loop {
        if dialog.run_future().await != gtk::ResponseType::Accept {
            break None;
        }
        let mode = modes
            .get(chooser.selected() as usize)
            .map_or(0, |(_, mode)| *mode);
        if mode == 0 {
            break Some(AbxSource::Peq(target));
        }
        let source = if mode == 1 { &peq } else { &racks };
        let [left, right] = [
            source.get(a.selected() as usize),
            source.get(b.selected() as usize),
        ];
        let (Some(left), Some(right)) = (left, right) else {
            continue;
        };
        if left == right {
            feedback.set_label("Choose two different presets.");
            continue;
        }
        let presets = [left.clone(), right.clone()];
        break Some(if mode == 1 {
            AbxSource::PeqPresets { target, presets }
        } else {
            AbxSource::DspRacks { target, presets }
        });
    };
    dialog.destroy();
    chosen
}

fn note(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .build()
}

fn group_text(title: &str) -> gtk::Label {
    let label = note(title);
    label.add_css_class("heading");
    label
}

fn field(row: &gtk::Box, name: &str, value: &gtk::SpinButton) {
    let block = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let heading = note(name);
    heading.set_mnemonic_widget(Some(value));
    block.append(&heading);
    block.append(value);
    row.append(&block);
}

struct Dialog {
    service: Arc<dyn AbxControl>,
    source: AbxSource,
    content: gtk::Box,
    setup: gtk::Box,
    output: gtk::Label,
    setup_status: gtk::Label,
    offset: gtk::SpinButton,
    length: gtk::SpinButton,
    trials: gtk::SpinButton,
    start: gtk::Button,
    ready: Cell<bool>,
    busy: Cell<bool>,
    closed: Cell<bool>,
    token: RefCell<Option<Arc<AtomicBool>>>,
    listening: RefCell<Option<Listening>>,
    observed: Cell<Option<AbxView>>,
    pending_seek: Cell<Option<u64>>,
}

struct Listening {
    container: gtk::Box,
    trial: gtk::Label,
    state: gtk::Label,
    eligibility: gtk::Label,
    score: gtk::Label,
    copy: gtk::Button,
    report: Rc<RefCell<Option<String>>>,
    status: gtk::Label,
    elapsed: gtk::Label,
    lanes: [(AbxLane, gtk::Button); 4],
    pause: gtk::Button,
    replay: gtk::Button,
    answer_a: gtk::Button,
    answer_b: gtk::Button,
    seek: gtk::Scale,
}

impl Dialog {
    fn build(
        parent: Option<&gtk::Window>,
        service: Arc<dyn AbxControl>,
        source: AbxSource,
    ) -> (gtk::Window, Rc<Self>) {
        let setup = gtk::Box::new(gtk::Orientation::Vertical, 8);
        setup.append(&group_text(match &source {
            AbxSource::Tracks(_) => "Compare two marked tracks",
            AbxSource::Peq(_) => "Compare active parametric EQ with bypass",
            AbxSource::PeqPresets { .. } => "Compare two parametric EQ presets",
            AbxSource::DspRacks { .. } => "Compare two DSP rack presets",
        }));
        setup.append(&note(
            "The comparison uses the same excerpt length and a common listening position. It requires local, seekable mono or stereo PCM at matching native sample rates and channel layouts. No conversion or resampling is performed.",
        ));
        setup.append(&note(
            "The excerpts are loudness-matched. Stop ordinary playback before starting. Closing this comparison leaves playback stopped.",
        ));
        let output = note("Checking the configured output…");
        setup.append(&output);
        let offset = gtk::SpinButton::with_range(0.0, 86_400.0, 0.1);
        offset.set_digits(1);
        let length = gtk::SpinButton::with_range(1.0, 30.0, 0.1);
        length.set_digits(1);
        length.set_value(10.0);
        let trials = gtk::SpinButton::with_range(1.0, 256.0, 1.0);
        trials.set_value(10.0);
        let size = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        field(&size, "Start (s)", &offset);
        field(&size, "Excerpt length (s)", &length);
        field(&size, "Trials", &trials);
        setup.append(&size);
        let setup_status = note("No comparison has been started.");
        setup.append(&setup_status);

        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.set_margin_top(12);
        content.set_margin_bottom(12);
        content.set_margin_start(12);
        content.set_margin_end(12);
        content.append(&setup);
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        body.append(
            &gtk::ScrolledWindow::builder()
                .vexpand(true)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .child(&content)
                .build(),
        );
        body.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        footer.set_halign(gtk::Align::End);
        footer.set_margin_top(8);
        footer.set_margin_bottom(8);
        footer.set_margin_end(12);
        let close = gtk::Button::with_label("Close");
        let start = gtk::Button::with_label("Start Blind Comparison");
        start.add_css_class("suggested-action");
        start.set_sensitive(false);
        footer.append(&close);
        footer.append(&start);
        body.append(&footer);
        let window = gtk::Window::builder()
            .title("Blind Comparison")
            .modal(true)
            .default_width(600)
            .default_height(400)
            .child(&body)
            .build();
        window.set_transient_for(parent);
        let this = Rc::new(Self {
            service,
            source,
            content,
            setup,
            output,
            setup_status,
            offset,
            length,
            trials,
            start: start.clone(),
            ready: Cell::new(false),
            busy: Cell::new(false),
            closed: Cell::new(false),
            token: RefCell::default(),
            listening: RefCell::default(),
            observed: Cell::default(),
            pending_seek: Cell::default(),
        });
        let weak = Rc::downgrade(&this);
        start.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.start();
            }
        });
        let weak = window.downgrade();
        close.connect_clicked(move |_| {
            if let Some(window) = weak.upgrade() {
                window.close();
            }
        });
        let weak = window.downgrade();
        let key = gtk::EventControllerKey::new();
        key.set_propagation_phase(gtk::PropagationPhase::Capture);
        key.connect_key_pressed(move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape {
                if let Some(window) = weak.upgrade() {
                    window.close();
                }
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        window.add_controller(key);
        let session = this.clone();
        window.connect_close_request(move |_| {
            session.cancel();
            glib::Propagation::Proceed
        });
        let weak = Rc::downgrade(&this);
        window.connect_destroy(move |_| {
            if let Some(this) = weak.upgrade() {
                this.cancel();
            }
        });
        (window, this)
    }

    fn update_setup(&self) {
        let editable = !self.busy.get() && !self.closed.get();
        self.start.set_sensitive(editable && self.ready.get());
        for control in [&self.offset, &self.length, &self.trials] {
            control.set_sensitive(editable);
        }
    }

    fn check_capabilities(self: &Rc<Self>) {
        let service = self.service.clone();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let response = gio::spawn_blocking(move || service.capabilities())
                .await
                .unwrap_or_else(|_| Err("Could not check the configured output.".into()));
            let Some(this) = weak.upgrade().filter(|this| !this.closed.get()) else {
                return;
            };
            this.paint_capabilities(response);
        });
    }

    fn paint_capabilities(&self, response: Result<AbxCapabilities, String>) {
        match response {
            Ok(caps) if !caps.device_label.trim().is_empty() => {
                self.output.set_label(&format!(
                    "Output: {}{}",
                    caps.device_label,
                    if caps.null_output {
                        " (silent; no hardware playback)"
                    } else {
                        ""
                    }
                ));
                if matches!(&self.source, AbxSource::Peq(_)) && !caps.peq_comparison {
                    self.setup_status.set_label("One track requires an active parametric EQ profile. Mark two tracks for an ordinary comparison.");
                } else {
                    self.ready.set(true);
                    self.setup_status
                        .set_label("Choose an excerpt and start when ready.");
                }
            }
            Ok(_) => self
                .output
                .set_label("No exact output is available for a blind comparison."),
            Err(reason) => self.output.set_label(&reason),
        }
        self.update_setup();
    }

    fn request(&self) -> AbxExcerptRequest {
        // Typed input may still be in the spinbutton editor when Start is clicked.
        self.offset.update();
        self.length.update();
        self.trials.update();
        AbxExcerptRequest {
            offset_ms: (self.offset.value() * 1000.0).round() as u32,
            length_ms: (self.length.value() * 1000.0).round() as u32,
            trials: self.trials.value_as_int() as u16,
        }
    }

    fn start(self: &Rc<Self>) {
        if self.closed.get() || !self.ready.get() || self.busy.replace(true) {
            return;
        }
        let excerpt = self.request();
        let cancel = Arc::new(AtomicBool::new(false));
        self.token.replace(Some(cancel.clone()));
        self.setup_status
            .set_label("Preparing and loudness-matching the comparison. Close to cancel.");
        self.update_setup();
        let source = self.source.clone();
        let service = self.service.clone();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let running = cancel.clone();
            let response = gio::spawn_blocking(move || service.start(source, excerpt, running))
                .await
                .unwrap_or_else(|_| Err("Could not prepare the comparison.".into()));
            // A backend refusal may mark the request cancelled before replying.
            // Only losing ownership (for example, Close) discards its error.
            let Some(this) = weak.upgrade().filter(|this| this.owns(&cancel)) else {
                return;
            };
            this.busy.set(false);
            match response {
                Ok(view) if !cancel.load(Ordering::Acquire) => this.listen(view),
                response => {
                    cancel.store(true, Ordering::Release);
                    this.token.take();
                    let reason = response
                        .err()
                        .unwrap_or_else(|| "The comparison was cancelled before starting.".into());
                    this.setup_status.set_label(&reason);
                    this.update_setup();
                }
            }
        });
    }

    fn owns(&self, token: &Arc<AtomicBool>) -> bool {
        !self.closed.get()
            && self
                .token
                .borrow()
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, token))
    }

    fn still_current(&self, token: &Arc<AtomicBool>) -> bool {
        self.owns(token) && !token.load(Ordering::Acquire)
    }

    fn terminal(&self, token: &Arc<AtomicBool>) {
        token.store(true, Ordering::Release);
        self.pending_seek.set(None);
        if let Some(panel) = self.listening.borrow().as_ref() {
            panel
                .status
                .set_label("The comparison stopped. Close this window before starting another.");
            panel.disable();
        }
    }

    fn cancel(&self) {
        self.closed.set(true);
        if let Some(cancel) = self.token.take() {
            cancel.store(true, Ordering::Release);
        }
    }

    fn listen(self: &Rc<Self>, view: AbxView) {
        let panel = Listening::new(self);
        self.content.remove(&self.setup);
        self.content.append(&panel.container);
        self.start.set_visible(false);
        self.listening.replace(Some(panel));
        self.render(view);
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(80), move || {
            let Some(this) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let Some(token) = this.token.borrow().clone() else {
                return glib::ControlFlow::Break;
            };
            if !this.owns(&token)
                || this
                    .observed
                    .get()
                    .is_some_and(|view| view.state == AbxState::Complete)
            {
                return glib::ControlFlow::Break;
            }
            if token.load(Ordering::Acquire) {
                this.terminal(&token);
                return glib::ControlFlow::Break;
            }
            if !this.busy.get() {
                match this.service.latest(&token) {
                    Ok(Some(view)) => this.render(view),
                    Ok(None) => {}
                    Err(_) => {
                        this.terminal(&token);
                        return glib::ControlFlow::Break;
                    }
                }
            }
            glib::ControlFlow::Continue
        });
    }

    fn render(&self, view: AbxView) {
        self.observed.set(Some(view));
        if let Some(panel) = self.listening.borrow().as_ref() {
            panel.paint(view, !self.busy.get(), self.pending_seek.get().is_none());
        }
    }

    fn act(self: &Rc<Self>, action: AbxAction) {
        let Some(token) = self
            .token
            .borrow()
            .clone()
            .filter(|token| self.still_current(token))
        else {
            return;
        };
        let Some(view) = self.observed.get() else {
            return;
        };
        if !permitted(view, action) || self.busy.replace(true) {
            return;
        }
        self.render(view);
        let service = self.service.clone();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let running = token.clone();
            let response = gio::spawn_blocking(move || service.act(running, action)).await;
            let Some(this) = weak.upgrade().filter(|this| this.owns(&token)) else {
                return;
            };
            this.busy.set(false);
            if token.load(Ordering::Acquire) {
                this.terminal(&token);
                return;
            }
            match response {
                Ok(Ok(view)) => {
                    if let Some(panel) = this.listening.borrow().as_ref() {
                        panel.status.set_label("");
                    }
                    this.render(view);
                }
                _ => {
                    // Once blinded, an error string supplied by the lower observer
                    // must not disclose source, processing, or lane information.
                    if let Some(panel) = this.listening.borrow().as_ref() {
                        panel.status.set_label(
                            "That action did not complete. To answer, listen to X first.",
                        );
                    }
                    if let Some(view) = this.observed.get() {
                        this.render(view);
                    }
                }
            }
        });
    }

    fn seek(self: &Rc<Self>, frame: f64) {
        let Some(view) = self.observed.get().filter(|view| view.length_frames > 0) else {
            return;
        };
        let value = (frame.round() as u64).min(view.length_frames - 1);
        if self.pending_seek.replace(Some(value)).is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(Duration::from_millis(100), move || {
            if let Some(this) = weak.upgrade() {
                if let Some(frame) = this.pending_seek.take() {
                    this.act(AbxAction::Seek(frame));
                }
            }
        });
    }
}

impl Drop for Dialog {
    fn drop(&mut self) {
        if let Some(cancel) = self.token.take() {
            cancel.store(true, Ordering::Release);
        }
    }
}

fn permitted(view: AbxView, action: AbxAction) -> bool {
    if view.state == AbxState::Complete || view.trials == 0 || view.answered >= view.trials {
        return false;
    }
    match action {
        AbxAction::AnswerA | AbxAction::AnswerB => view.can_answer,
        AbxAction::Seek(frame) => frame < view.length_frames,
        AbxAction::Pause => view.state == AbxState::Playing,
        AbxAction::Resume => view.state == AbxState::Paused,
        AbxAction::Replay | AbxAction::Listen(_) => true,
    }
}

impl Listening {
    fn new(dialog: &Rc<Dialog>) -> Self {
        let container = gtk::Box::new(gtk::Orientation::Vertical, 8);
        container.append(&group_text("Blind Listening"));
        let trial = note("");
        container.append(&trial);
        let state = note("");
        container.append(&state);
        let group = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let lanes = [
            (AbxLane::A, "Listen A"),
            (AbxLane::B, "Listen B"),
            (AbxLane::X, "Listen X"),
            (AbxLane::Y, "Listen Y"),
        ]
        .map(|(lane, name)| {
            let button = gtk::Button::with_label(name);
            let weak = Rc::downgrade(dialog);
            button.connect_clicked(move |_| {
                if let Some(dialog) = weak.upgrade() {
                    dialog.act(AbxAction::Listen(lane));
                }
            });
            group.append(&button);
            (lane, button)
        });
        container.append(&group);
        let elapsed = note("");
        container.append(&elapsed);
        let seek = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 1.0);
        seek.set_draw_value(false);
        seek.set_hexpand(true);
        seek.set_tooltip_text(Some("Common listening position"));
        let weak = Rc::downgrade(dialog);
        seek.connect_change_value(move |_, _, value| {
            if let Some(dialog) = weak.upgrade() {
                dialog.seek(value);
            }
            glib::Propagation::Proceed
        });
        container.append(&seek);
        let playback = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let pause = gtk::Button::with_label("Pause");
        let weak = Rc::downgrade(dialog);
        pause.connect_clicked(move |_| {
            if let Some(dialog) = weak.upgrade() {
                if let Some(view) = dialog.observed.get() {
                    dialog.act(if view.state == AbxState::Paused {
                        AbxAction::Resume
                    } else {
                        AbxAction::Pause
                    });
                }
            }
        });
        let replay = gtk::Button::with_label("Replay from Start");
        let weak = Rc::downgrade(dialog);
        replay.connect_clicked(move |_| {
            if let Some(dialog) = weak.upgrade() {
                dialog.act(AbxAction::Replay);
            }
        });
        playback.append(&pause);
        playback.append(&replay);
        container.append(&playback);
        let eligibility = note("");
        container.append(&eligibility);
        let answers = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let [(answer_a, _), (answer_b, _)] = [
            ("X is A", AbxAction::AnswerA),
            ("X is B", AbxAction::AnswerB),
        ]
        .map(|(label, action)| {
            let button = gtk::Button::with_label(label);
            let weak = Rc::downgrade(dialog);
            button.connect_clicked(move |_| {
                if let Some(dialog) = weak.upgrade() {
                    dialog.act(action);
                }
            });
            answers.append(&button);
            (button, action)
        });
        container.append(&answers);
        let score = note("");
        score.set_visible(false);
        container.append(&score);
        let copy = gtk::Button::builder()
            .label("Copy Report")
            .halign(gtk::Align::Start)
            .visible(false)
            .build();
        let report = Rc::new(RefCell::new(None::<String>));
        let text = report.clone();
        copy.connect_clicked(move |button| {
            if let Some(report) = text.borrow().as_deref() {
                button.clipboard().set_text(report);
            }
        });
        container.append(&copy);
        let status = note("");
        container.append(&status);
        Self {
            container,
            trial,
            state,
            eligibility,
            score,
            copy,
            report,
            status,
            elapsed,
            lanes,
            pause,
            replay,
            answer_a,
            answer_b,
            seek,
        }
    }

    fn disable(&self) {
        for (_, lane) in &self.lanes {
            lane.set_sensitive(false);
        }
        for button in [&self.pause, &self.replay, &self.answer_a, &self.answer_b] {
            button.set_sensitive(false);
        }
        self.seek.set_sensitive(false);
    }

    fn paint(&self, view: AbxView, idle: bool, update_seek: bool) {
        let active = idle && view.state != AbxState::Complete && view.answered < view.trials;
        for (lane, button) in &self.lanes {
            button.set_sensitive(active);
            if *lane == view.lane {
                button.add_css_class("suggested-action");
            } else {
                button.remove_css_class("suggested-action");
            }
        }
        self.trial.set_label(&format!(
            "{} of {} trials answered",
            view.answered, view.trials
        ));
        let state = match view.state {
            AbxState::Playing => "Playing",
            AbxState::Paused => "Paused",
            AbxState::Exhausted => "Excerpt ended. Replay to listen again.",
            AbxState::Complete => "Comparison complete",
        };
        if view.state == AbxState::Complete {
            self.state.set_label(state);
        } else {
            let lane = match view.lane {
                AbxLane::A => "A",
                AbxLane::B => "B",
                AbxLane::X => "X",
                AbxLane::Y => "Y",
            };
            self.state.set_label(&format!("{state} · Listening {lane}"));
        }
        self.pause.set_label(if view.state == AbxState::Paused {
            "Resume"
        } else {
            "Pause"
        });
        self.pause
            .set_sensitive(active && matches!(view.state, AbxState::Playing | AbxState::Paused));
        self.replay.set_sensitive(active);
        self.seek.set_sensitive(active && view.length_frames > 1);
        if view.rate_hz != 0 {
            let seconds = |frames| frames as f64 / f64::from(view.rate_hz);
            self.elapsed.set_label(&format!(
                "Common position {:.2} / {:.2} s",
                seconds(view.position_frames),
                seconds(view.length_frames),
            ));
            if update_seek {
                let upper = view.length_frames.saturating_sub(1).max(1) as f64;
                self.seek.set_range(0.0, upper);
                self.seek
                    .set_increments(f64::from(view.rate_hz) / 10.0, f64::from(view.rate_hz));
                self.seek
                    .set_value((view.position_frames as f64).min(upper));
            }
        }
        let answerable = active && view.can_answer;
        self.answer_a.set_sensitive(answerable);
        self.answer_b.set_sensitive(answerable);
        self.eligibility
            .set_visible(view.state != AbxState::Complete);
        self.eligibility.set_label(if view.can_answer {
            "Choose whether X matches A or B. Y can also be heard, but is not an answer."
        } else {
            "Listen to X before answering. Scores are withheld until all trials are complete."
        });
        let score = view.result.filter(|score| {
            view.state == AbxState::Complete
                && view.trials != 0
                && view.answered == view.trials
                && score.trials == view.trials
                && score.correct <= score.trials
                && score.p_value.is_finite()
                && (0.0..=1.0).contains(&score.p_value)
        });
        self.score.set_visible(score.is_some());
        self.copy.set_visible(score.is_some());
        self.report.replace(score.map(|score| {
            format!(
                "ABX Test\nTrials: {}\nCorrect: {}\nExact binomial p-value: {:.12e}",
                score.trials, score.correct, score.p_value,
            )
        }));
        if let Some(score) = score {
            let probability = if score.p_value < 0.0001 {
                format!("{:.3e}", score.p_value)
            } else {
                format!("{:.4}", score.p_value)
            };
            self.score.set_label(&format!(
                "Correct: {}/{}. p = {} (chance of this score or better by guessing).",
                score.correct, score.trials, probability,
            ));
        } else {
            self.score.set_label("");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abx_control::AbxScore;
    use ddb_plugin_api::{EntryId, TrackKey, TrackRange};
    use std::{sync::Mutex, time::Instant};

    fn target(id: u64) -> TrackActionTarget {
        TrackActionTarget {
            entry: EntryId(id),
            key: TrackKey {
                uri: "/synthetic/shared-image.flac".into(),
                stream: Some(2),
                range: TrackRange::new(id, Some(id + 32_000)).unwrap(),
            },
        }
    }

    #[test]
    fn source_is_exact_and_never_guesses_from_empty_or_ambiguous_marks() {
        assert!(source(Ok(vec![])).is_err());
        assert!(source(Ok(vec![target(1), target(2), target(3)])).is_err());
        assert!(source(Ok(vec![target(1), target(1)])).is_err());
        assert!(
            matches!(source(Ok(vec![target(2)])), Ok(AbxSource::Peq(item)) if item == target(2))
        );
        assert!(
            matches!(source(Ok(vec![target(2), target(1)])), Ok(AbxSource::Tracks([a,b]))
            if a == target(2) && b == target(1))
        );
    }

    fn report() -> AbxView {
        AbxView {
            state: AbxState::Playing,
            lane: AbxLane::A,
            position_frames: 123,
            length_frames: 48_000,
            rate_hz: 48_000,
            answered: 0,
            trials: 2,
            can_answer: false,
            result: None,
        }
    }

    struct Fake {
        pending: bool,
        reject: bool,
        started: Mutex<Option<(AbxSource, AbxExcerptRequest, Arc<AtomicBool>)>>,
        calls: Mutex<Vec<AbxAction>>,
        view: Mutex<AbxView>,
        observed_cancel: AtomicBool,
    }

    impl Fake {
        fn new(pending: bool) -> Arc<Self> {
            Self::with_rejection(pending, false)
        }

        fn with_rejection(pending: bool, reject: bool) -> Arc<Self> {
            Arc::new(Self {
                pending,
                reject,
                started: Mutex::default(),
                calls: Mutex::default(),
                view: Mutex::new(report()),
                observed_cancel: AtomicBool::new(false),
            })
        }
    }

    impl AbxControl for Fake {
        fn capabilities(&self) -> Result<AbxCapabilities, String> {
            Ok(AbxCapabilities {
                device_label: "Null".into(),
                null_output: true,
                peq_comparison: false,
            })
        }

        fn start(
            &self,
            source: AbxSource,
            request: AbxExcerptRequest,
            cancel: Arc<AtomicBool>,
        ) -> Result<AbxView, String> {
            self.started
                .lock()
                .unwrap()
                .replace((source, request, cancel.clone()));
            if self.reject {
                cancel.store(true, Ordering::Release);
                return Err("Selected tracks have different native PCM rates.".into());
            }
            if self.pending {
                let limit = Instant::now() + Duration::from_secs(4);
                while Instant::now() < limit && !cancel.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                self.observed_cancel
                    .store(cancel.load(Ordering::Acquire), Ordering::Release);
                return Err("Test preparation cancelled".into());
            }
            Ok(*self.view.lock().unwrap())
        }

        fn act(&self, cancel: Arc<AtomicBool>, action: AbxAction) -> Result<AbxView, String> {
            assert!(!cancel.load(Ordering::Acquire));
            self.calls.lock().unwrap().push(action);
            let mut view = self.view.lock().unwrap();
            match action {
                AbxAction::Listen(lane) => {
                    view.lane = lane;
                    view.can_answer |= lane == AbxLane::X;
                }
                AbxAction::Pause => view.state = AbxState::Paused,
                AbxAction::Resume | AbxAction::Replay => view.state = AbxState::Playing,
                AbxAction::Seek(frame) => view.position_frames = frame,
                AbxAction::AnswerA | AbxAction::AnswerB => {
                    assert!(view.can_answer, "an answer leaked through without X");
                    view.answered += 1;
                    view.can_answer = false;
                    if view.answered == view.trials {
                        view.state = AbxState::Complete;
                        view.result = Some(AbxScore {
                            correct: 1,
                            trials: 2,
                            p_value: 0.75,
                        });
                    }
                }
            }
            Ok(*view)
        }

        fn latest(&self, _cancel: &Arc<AtomicBool>) -> Result<Option<AbxView>, String> {
            Ok(Some(*self.view.lock().unwrap()))
        }
    }

    fn await_gtk(mut ready: impl FnMut() -> bool) {
        let main = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(4);
        while !ready() {
            while main.pending() {
                main.iteration(false);
            }
            assert!(
                Instant::now() < deadline,
                "blind comparison GTK state did not settle"
            );
            std::thread::sleep(Duration::from_millis(3));
        }
    }

    #[test]
    fn actual_gtk_blind_controls_gate_answers_withhold_score_and_cancel_preparation() {
        if std::env::var("DDB_TEST_ABX_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let fake = Fake::new(false);
        let (window, dialog) = Dialog::build(
            None,
            fake.clone(),
            AbxSource::Tracks([target(2), target(1)]),
        );
        window.present();
        assert!(!dialog.start.is_sensitive());
        dialog.check_capabilities();
        await_gtk(|| dialog.start.is_sensitive());
        assert!(dialog.output.label().contains("silent; no hardware"));
        dialog.length.set_value(1.0);
        dialog.offset.set_value(0.5);
        dialog.trials.set_value(2.0);
        dialog.start.emit_clicked();
        await_gtk(|| dialog.listening.borrow().is_some());
        {
            let started = fake.started.lock().unwrap();
            let (source, request, token) = started.as_ref().unwrap();
            assert!(
                matches!(source, AbxSource::Tracks([a,b]) if *a == target(2) && *b == target(1))
            );
            assert_eq!(
                *request,
                AbxExcerptRequest {
                    offset_ms: 500,
                    length_ms: 1000,
                    trials: 2
                }
            );
            assert!(!token.load(Ordering::Acquire));
        }
        let answer_a = dialog.listening.borrow().as_ref().unwrap().answer_a.clone();
        let answer_b = dialog.listening.borrow().as_ref().unwrap().answer_b.clone();
        let score = dialog.listening.borrow().as_ref().unwrap().score.clone();
        assert!(!answer_a.is_sensitive() && !answer_b.is_sensitive() && !score.is_visible());
        assert!(dialog.setup.parent().is_none());
        dialog.act(AbxAction::AnswerA);
        assert!(fake.calls.lock().unwrap().is_empty());
        dialog.act(AbxAction::Listen(AbxLane::Y));
        await_gtk(|| !dialog.busy.get());
        assert!(!answer_a.is_sensitive() && !score.is_visible());

        dialog.act(AbxAction::Listen(AbxLane::X));
        await_gtk(|| answer_a.is_sensitive());
        assert!(!score.is_visible());
        answer_a.emit_clicked();
        await_gtk(|| dialog.observed.get().unwrap().answered == 1);
        assert!(!answer_a.is_sensitive() && !score.is_visible());
        // Even a malformed/cached service response cannot expose a partial result.
        let mut partial = dialog.observed.get().unwrap();
        partial.result = Some(AbxScore {
            correct: 1,
            trials: 2,
            p_value: 0.75,
        });
        dialog.render(partial);
        assert!(!score.is_visible() && score.label().is_empty());
        dialog.act(AbxAction::Listen(AbxLane::X));
        await_gtk(|| answer_b.is_sensitive());
        answer_b.emit_clicked();
        await_gtk(|| score.is_visible());
        assert!(score.label().contains("Correct: 1/2"));
        assert!(!answer_b.is_sensitive());
        let finished = fake.started.lock().unwrap().as_ref().unwrap().2.clone();
        window.close();
        assert!(finished.load(Ordering::Acquire));

        let waiting = Fake::new(true);
        let (window, dialog) = Dialog::build(
            None,
            waiting.clone(),
            AbxSource::Tracks([target(1), target(2)]),
        );
        window.present();
        dialog.check_capabilities();
        await_gtk(|| dialog.start.is_sensitive());
        dialog.start.emit_clicked();
        await_gtk(|| waiting.started.lock().unwrap().is_some());
        let cancelled = waiting.started.lock().unwrap().as_ref().unwrap().2.clone();
        assert!(dialog.busy.get());
        window.close();
        assert!(
            cancelled.load(Ordering::Acquire),
            "close must signal immediately, not wait for worker"
        );
        await_gtk(|| waiting.observed_cancel.load(Ordering::Acquire));
        assert!(dialog.listening.borrow().is_none());

        let stopped = Fake::new(false);
        let (window, active) = Dialog::build(
            None,
            stopped.clone(),
            AbxSource::Tracks([target(1), target(2)]),
        );
        window.present();
        active.check_capabilities();
        await_gtk(|| active.start.is_sensitive());
        active.start.emit_clicked();
        await_gtk(|| active.listening.borrow().is_some());
        let external = stopped.started.lock().unwrap().as_ref().unwrap().2.clone();
        external.store(true, Ordering::Release);
        await_gtk(|| {
            active
                .listening
                .borrow()
                .as_ref()
                .unwrap()
                .status
                .label()
                .contains("comparison stopped")
        });
        assert!(!active
            .listening
            .borrow()
            .as_ref()
            .unwrap()
            .replay
            .is_sensitive());
        window.close();

        let refused = Fake::with_rejection(false, true);
        let (window, rejected) =
            Dialog::build(None, refused, AbxSource::Tracks([target(1), target(2)]));
        window.present();
        rejected.check_capabilities();
        await_gtk(|| rejected.start.is_sensitive());
        rejected.start.emit_clicked();
        await_gtk(|| {
            rejected
                .setup_status
                .label()
                .contains("different native PCM rates")
        });
        assert!(
            rejected.start.is_sensitive()
                && !rejected.busy.get()
                && rejected.listening.borrow().is_none()
        );
        window.close();

        let (window, single) = Dialog::build(None, waiting, AbxSource::Peq(target(1)));
        window.present();
        single.paint_capabilities(Err("No exact output endpoint is selected.".into()));
        assert!(!single.start.is_sensitive());
        assert!(single.output.label().contains("No exact output"));
        single.paint_capabilities(Ok(AbxCapabilities {
            device_label: "Null".into(),
            null_output: true,
            peq_comparison: false,
        }));
        assert!(!single.start.is_sensitive());
        assert!(single.setup_status.label().contains("active parametric EQ"));
        window.close();
    }
}
