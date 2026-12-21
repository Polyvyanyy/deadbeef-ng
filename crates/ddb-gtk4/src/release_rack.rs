//! The ordered PCM DSP rack is edited as a versioned draft.
use crate::{
    equalizer::Launcher,
    files::{ask, FileControl, FileReply, FileRequest, ReleaseReply, ReleaseRequest},
    modal::Modal,
    release_ui::{report, request, selected_label},
};
use ddb_plugin_api::{CrossfadeCurve, PcmRackDither, PcmRackPreferences, PcmRackStage as Stage};
use gtk::{glib, prelude::*};
use std::{path::PathBuf, sync::Arc};

const STAGES: [&str; 10] = [
    "SuperEQ",
    "Parametric EQ / AutoEq",
    "BS2B Crossfeed",
    "FIR Convolver",
    "Limiter",
    "Mono / Channel Remap",
    "SoundTouch Tempo / Pitch / Rate",
    "Resampler",
    "Dither",
    "Crossfade",
];

fn slot(stage: &Stage) -> usize {
    match stage {
        Stage::GraphicEq => 0,
        Stage::ParametricEq => 1,
        Stage::Bs2b { .. } => 2,
        Stage::Fir { .. } => 3,
        Stage::Limiter { .. } => 4,
        Stage::ChannelMatrix { .. } => 5,
        Stage::Tempo { .. } => 6,
        Stage::Resampler { .. } => 7,
        Stage::Dither(_) => 8,
        Stage::Crossfade { .. } => 9,
    }
}

fn default_stage(slot: usize) -> Stage {
    match slot {
        0 => Stage::GraphicEq,
        1 => Stage::ParametricEq,
        2 => Stage::Bs2b {
            cutoff_hz: 700.0,
            feed_db: 4.5,
        },
        3 => Stage::Fir {
            impulse_wav: PathBuf::new(),
            wet: 1.0,
        },
        4 => Stage::Limiter {
            threshold_dbfs: -1.0,
            release_ms: 100.0,
        },
        5 => Stage::ChannelMatrix {
            input_channels: 2,
            output_channels: 1,
            coefficients: vec![0.5, 0.5],
        },
        6 => Stage::Tempo {
            tempo_percent: 100.0,
            pitch_semitones: 0.0,
            rate_percent: 100.0,
        },
        7 => Stage::Resampler { rate_hz: 48_000 },
        8 => Stage::Dither(PcmRackDither::Tpdf),
        _ => Stage::Crossfade {
            duration_ms: 3000,
            curve: CrossfadeCurve::EqualPower,
        },
    }
}

fn descriptor(stage: &Stage) -> String {
    match stage {
        Stage::GraphicEq | Stage::ParametricEq => String::new(),
        Stage::Bs2b { cutoff_hz, feed_db } => format!("{cutoff_hz:.0} Hz / {feed_db:.1} dB"),
        Stage::Fir { impulse_wav, wet } => {
            format!("{} / {:.0}% wet", impulse_wav.display(), wet * 100.0)
        }
        Stage::Limiter {
            threshold_dbfs,
            release_ms,
        } => format!("{threshold_dbfs:.1} dBFS / {release_ms:.0} ms release"),
        Stage::ChannelMatrix {
            input_channels,
            output_channels,
            ..
        } => format!("{input_channels} → {output_channels} channels"),
        Stage::Tempo {
            tempo_percent,
            pitch_semitones,
            rate_percent,
        } => format!(
            "tempo {tempo_percent:.0}%, pitch {pitch_semitones:+.1}, rate {rate_percent:.0}%"
        ),
        Stage::Resampler { rate_hz } => format!("{rate_hz} Hz"),
        Stage::Dither(mode) => if *mode == PcmRackDither::Tpdf {
            "TPDF"
        } else {
            "Noise-shaped"
        }
        .to_owned(),
        Stage::Crossfade { duration_ms, curve } => format!(
            "{:.1} s / {}",
            *duration_ms as f64 / 1000.0,
            if *curve == CrossfadeCurve::Linear {
                "linear"
            } else {
                "equal power"
            }
        ),
    }
}

fn spin(
    area: &gtk::Box,
    label: &str,
    value: f64,
    min: f64,
    max: f64,
    step: f64,
) -> gtk::SpinButton {
    let field = gtk::SpinButton::with_range(min, max, step);
    field.set_value(value);
    field.set_hexpand(true);
    field.update_property(&[gtk::accessible::Property::Label(label)]);
    area.append(&selected_label(label));
    area.append(&field);
    field
}

fn selector(area: &gtk::Box, label: &str, options: &[&str], active: u32) -> gtk::DropDown {
    let selection = gtk::DropDown::from_strings(options);
    selection.set_selected(active);
    selection.update_property(&[gtk::accessible::Property::Label(label)]);
    area.append(&selected_label(label));
    area.append(&selection);
    selection
}

async fn peq(parent: &gtk::Window, service: Arc<dyn FileControl>) {
    let result = ask(service.clone(), FileRequest::PreferencesOutputStatus).await;
    let (backend, device) = match result {
        Ok(FileReply::PreferencesOutputStatus(status)) => {
            let Some(device) = status.current_device else {
                report(
                    parent,
                    "Parametric EQ / AutoEq",
                    "Select a concrete output device in Sound Preferences first.".into(),
                )
                .await;
                return;
            };
            (status.current_backend, device)
        }
        Err(error) => {
            report(parent, "Parametric EQ / AutoEq", error).await;
            return;
        }
        _ => {
            report(
                parent,
                "Parametric EQ / AutoEq",
                "The output device could not be identified.".into(),
            )
            .await;
            return;
        }
    };
    match ask(
        service.clone(),
        FileRequest::DeviceProfileLoad {
            backend,
            device: device.clone(),
        },
    )
    .await
    {
        Ok(FileReply::DeviceProfile {
            profile,
            dop_confirmed,
            exists,
        }) => {
            crate::device_profile::dialog(
                parent,
                service,
                (backend, device),
                profile,
                dop_confirmed,
                exists,
                || {},
            )
            .present();
        }
        Err(error) => report(parent, "Parametric EQ / AutoEq", error).await,
        _ => {
            report(
                parent,
                "Parametric EQ / AutoEq",
                "The output device profile was not returned.".into(),
            )
            .await
        }
    }
}

fn decorate(area: &gtk::Box) {
    area.set_spacing(8);
    area.set_margin_start(12);
    area.set_margin_end(12);
    area.set_margin_top(12);
    area.set_margin_bottom(12);
}

async fn edit(parent: &gtk::Window, stage: Stage) -> Option<Stage> {
    if matches!(stage, Stage::GraphicEq | Stage::ParametricEq) {
        return Some(stage);
    }
    let dialog = Modal::new(parent, STAGES[slot(&stage)], 440, 260);
    dialog.add_button("Cancel", gtk::ResponseType::Cancel);
    dialog.add_button("Use Settings", gtk::ResponseType::Accept);
    let area = dialog.content_area();
    decorate(&area);
    let error = selected_label("");
    let collect: Box<dyn Fn() -> Result<Stage, &'static str>> = match stage {
        Stage::Bs2b { cutoff_hz, feed_db } => {
            let preset = selector(&area, "Preset", &["Custom", "Default", "CMoy", "Jmeier"], 0);
            let cutoff = spin(&area, "Cutoff (Hz)", cutoff_hz.into(), 300.0, 2000.0, 1.0);
            let feed = spin(&area, "Feed (dB)", feed_db.into(), 1.0, 15.0, 0.1);
            let (c, f) = (cutoff.clone(), feed.clone());
            preset.connect_selected_notify(move |preset| {
                if let Some((hz, db)) = [(700.0, 4.5), (700.0, 6.0), (650.0, 9.5)]
                    .get(preset.selected().wrapping_sub(1) as usize)
                {
                    c.set_value(*hz);
                    f.set_value(*db);
                }
            });
            Box::new(move || {
                Ok(Stage::Bs2b {
                    cutoff_hz: cutoff.value() as f32,
                    feed_db: feed.value() as f32,
                })
            })
        }
        Stage::Fir { impulse_wav, wet } => {
            let path = gtk::Entry::builder()
                .text(impulse_wav.to_string_lossy())
                .hexpand(true)
                .build();
            let pick = gtk::Button::with_label("Choose WAV Impulse…");
            area.append(&selected_label("Impulse response WAV"));
            area.append(&path);
            area.append(&pick);
            let weak = dialog.window().downgrade();
            let path_edit = path.clone();
            pick.connect_clicked(move |_| {
                let Some(window) = weak.upgrade() else { return };
                let path = path_edit.clone();
                glib::spawn_future_local(async move {
                    let chooser = gtk::FileDialog::builder()
                        .title("Choose WAV Impulse")
                        .modal(true)
                        .build();
                    if let Ok(file) = chooser.open_future(Some(&window)).await {
                        if let Some(file) = file.path() {
                            path.set_text(&file.to_string_lossy());
                        }
                    }
                });
            });
            let wet = spin(&area, "Wet mix (%)", (wet * 100.0).into(), 0.0, 100.0, 1.0);
            Box::new(move || {
                let impulse_wav = PathBuf::from(path.text().trim());
                if !impulse_wav.is_absolute() {
                    return Err("Choose a local WAV impulse response.");
                }
                Ok(Stage::Fir {
                    impulse_wav,
                    wet: wet.value() as f32 / 100.0,
                })
            })
        }
        Stage::Limiter {
            threshold_dbfs,
            release_ms,
        } => {
            let threshold = spin(
                &area,
                "Threshold (dBFS)",
                threshold_dbfs.into(),
                -60.0,
                0.0,
                0.1,
            );
            let release = spin(&area, "Release (ms)", release_ms.into(), 1.0, 2000.0, 1.0);
            Box::new(move || {
                Ok(Stage::Limiter {
                    threshold_dbfs: threshold.value() as f32,
                    release_ms: release.value() as f32,
                })
            })
        }
        Stage::ChannelMatrix {
            input_channels,
            output_channels,
            coefficients,
        } => {
            let preset = selector(
                &area,
                "Preset",
                &[
                    "Custom",
                    "Stereo to Mono",
                    "Left Only",
                    "Right Only",
                    "Swap L/R",
                    "Mono to Stereo",
                    "Mute Left",
                    "Mute Right",
                ],
                0,
            );
            let input = spin(&area, "Inputs", input_channels.into(), 1.0, 32.0, 1.0);
            let output = spin(&area, "Outputs", output_channels.into(), 1.0, 32.0, 1.0);
            let coefficients = gtk::Entry::builder()
                .text(
                    coefficients
                        .iter()
                        .map(f32::to_string)
                        .collect::<Vec<_>>()
                        .join(" "),
                )
                .build();
            area.append(&selected_label(
                "Matrix gains (space-separated; one row per output, one gain per input)",
            ));
            area.append(&coefficients);
            let (i, o, c) = (input.clone(), output.clone(), coefficients.clone());
            preset.connect_selected_notify(move |preset| {
                let choices = [
                    (2.0, 1.0, "0.5 0.5"),
                    (2.0, 1.0, "1 0"),
                    (2.0, 1.0, "0 1"),
                    (2.0, 2.0, "0 1 1 0"),
                    (1.0, 2.0, "1 1"),
                    (2.0, 2.0, "0 0 0 1"),
                    (2.0, 2.0, "1 0 0 0"),
                ];
                if let Some((inputs, outputs, coeffs)) =
                    choices.get(preset.selected().wrapping_sub(1) as usize)
                {
                    i.set_value(*inputs);
                    o.set_value(*outputs);
                    c.set_text(coeffs);
                }
            });
            Box::new(move || {
                let input_channels = input.value_as_int() as u16;
                let output_channels = output.value_as_int() as u16;
                let coefficients = coefficients
                    .text()
                    .split_whitespace()
                    .map(str::parse::<f32>)
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| "Enter a number for each matrix gain.")?;
                if coefficients.len() != usize::from(input_channels) * usize::from(output_channels)
                    || coefficients.iter().any(|v| !v.is_finite())
                {
                    return Err("Enter one finite gain per input/output pair.");
                }
                Ok(Stage::ChannelMatrix {
                    input_channels,
                    output_channels,
                    coefficients,
                })
            })
        }
        Stage::Tempo {
            tempo_percent,
            pitch_semitones,
            rate_percent,
        } => {
            let tempo = spin(&area, "Tempo (%)", tempo_percent.into(), 25.0, 400.0, 0.1);
            let pitch = spin(
                &area,
                "Pitch (semitones)",
                pitch_semitones.into(),
                -24.0,
                24.0,
                0.1,
            );
            let rate = spin(&area, "Rate (%)", rate_percent.into(), 25.0, 400.0, 0.1);
            Box::new(move || {
                Ok(Stage::Tempo {
                    tempo_percent: tempo.value() as f32,
                    pitch_semitones: pitch.value() as f32,
                    rate_percent: rate.value() as f32,
                })
            })
        }
        Stage::Resampler { rate_hz } => {
            let rate = spin(
                &area,
                "Sample rate (Hz)",
                rate_hz.into(),
                8000.0,
                768000.0,
                1.0,
            );
            Box::new(move || {
                Ok(Stage::Resampler {
                    rate_hz: rate.value_as_int() as u32,
                })
            })
        }
        Stage::Dither(mode) => {
            let mode = selector(
                &area,
                "Dither algorithm",
                &["TPDF", "Noise-shaped"],
                u32::from(mode == PcmRackDither::NoiseShaped),
            );
            Box::new(move || {
                Ok(Stage::Dither(if mode.selected() == 0 {
                    PcmRackDither::Tpdf
                } else {
                    PcmRackDither::NoiseShaped
                }))
            })
        }
        Stage::Crossfade { duration_ms, curve } => {
            let length = spin(
                &area,
                "Duration (seconds)",
                f64::from(duration_ms) / 1000.0,
                0.0,
                10.0,
                0.1,
            );
            let curve = selector(
                &area,
                "Curve",
                &["Equal power", "Linear"],
                u32::from(curve == CrossfadeCurve::Linear),
            );
            Box::new(move || {
                Ok(Stage::Crossfade {
                    duration_ms: (length.value() * 1000.0).round() as u32,
                    curve: if curve.selected() == 0 {
                        CrossfadeCurve::EqualPower
                    } else {
                        CrossfadeCurve::Linear
                    },
                })
            })
        }
        Stage::GraphicEq | Stage::ParametricEq => unreachable!(),
    };
    area.append(&error);
    let result = loop {
        if dialog.run_future().await != gtk::ResponseType::Accept {
            break None;
        }
        match collect() {
            Ok(stage) => break Some(stage),
            Err(message) => error.set_text(message),
        }
    };
    dialog.destroy();
    result
}

pub(crate) fn launcher(
    parent: &gtk::Window,
    service: Arc<dyn FileControl>,
    equalizer: Launcher,
) -> gtk::Button {
    let button = gtk::Button::with_label("Edit Live PCM DSP Rack…");
    button.set_halign(gtk::Align::Start);
    let parent = parent.downgrade();
    button.connect_clicked(move |button| {
        let Some(parent) = parent.upgrade() else {
            return;
        };
        let service = service.clone();
        let equalizer = equalizer.clone();
        let button = button.clone();
        button.set_sensitive(false);
        glib::spawn_future_local(async move {
            match request(service.clone(), ReleaseRequest::DspRackLoad).await {
                Ok(ReleaseReply::DspRack(rack)) => dialog(parent, service, equalizer, rack).await,
                Err(error) => report(&parent, "PCM DSP Rack", error).await,
                _ => {
                    report(
                        &parent,
                        "PCM DSP Rack",
                        "The file service did not return the rack.".into(),
                    )
                    .await
                }
            }
            button.set_sensitive(true);
        });
    });
    button
}

async fn dialog(
    parent: gtk::Window,
    service: Arc<dyn FileControl>,
    equalizer: Launcher,
    mut rack: PcmRackPreferences,
) {
    let dialog = Modal::new(&parent, "Live PCM DSP Rack", 560, 420);
    let owner = dialog.window();
    dialog.add_button("Close", gtk::ResponseType::Close);
    dialog.add_button("Apply Rack", gtk::ResponseType::Apply);
    let area = dialog.content_area();
    decorate(&area);
    let intro = selected_label(
        "Stages run from top to bottom. Native DSD and DoP bypass all PCM effects.",
    );
    intro.add_css_class("dim-label");
    area.append(&intro);
    let inventory = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .build();
    let scroll = gtk::ScrolledWindow::builder()
        .has_frame(true)
        .vexpand(true)
        .child(&inventory)
        .build();
    area.append(&scroll);
    let add_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let choice = gtk::DropDown::from_strings(&STAGES);
    choice.set_hexpand(true);
    let add_btn = gtk::Button::with_label("Add");
    add_btn.add_css_class("ddb-pill-btn");
    {
        let weak = dialog.downgrade();
        add_btn.connect_clicked(move |_| {
            if let Some(dialog) = weak.upgrade() {
                dialog.response(gtk::ResponseType::Other(1));
            }
        });
    }
    add_row.append(&choice);
    add_row.append(&add_btn);
    area.append(&add_row);

    let edit_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let mk_btn = |label: &str, id: u16| {
        let button = gtk::Button::with_label(label);
        button.add_css_class("ddb-pill-btn");
        let weak = dialog.downgrade();
        button.connect_clicked(move |_| {
            if let Some(dialog) = weak.upgrade() {
                dialog.response(gtk::ResponseType::Other(id));
            }
        });
        button
    };
    let configure_btn = mk_btn("Configure", 2);
    let remove_btn = mk_btn("Remove", 3);
    let move_group = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    move_group.add_css_class("linked");
    let up_btn = mk_btn("Move Up", 4);
    let down_btn = mk_btn("Move Down", 5);
    move_group.append(&up_btn);
    move_group.append(&down_btn);
    edit_row.append(&configure_btn);
    edit_row.append(&remove_btn);
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    edit_row.append(&spacer);
    edit_row.append(&move_group);
    area.append(&edit_row);

    let sync_btns = {
        let cfg = configure_btn.clone();
        let rem = remove_btn.clone();
        let up = up_btn.clone();
        let down = down_btn.clone();
        move |list: &gtk::ListBox, len: usize| {
            let sel = list.selected_row().map(|r| r.index());
            let has = sel.is_some_and(|i| i >= 0 && (i as usize) < len);
            cfg.set_sensitive(has);
            rem.set_sensitive(has);
            up.set_sensitive(sel.is_some_and(|i| i > 0));
            down.set_sensitive(sel.is_some_and(|i| i >= 0 && (i as usize) + 1 < len));
        }
    };
    let count_rc = std::rc::Rc::new(std::cell::Cell::new(rack.stages.len()));
    {
        let sync = sync_btns.clone();
        let c = count_rc.clone();
        inventory.connect_selected_rows_changed(move |list| {
            sync(list, c.get());
        });
    }
    let status = selected_label("");
    area.append(&status);
    let mut selected = 0;
    loop {
        while let Some(child) = inventory.first_child() {
            inventory.remove(&child);
        }
        for stage in &rack.stages {
            let name = STAGES[slot(stage)];
            let details = descriptor(stage);
            let row_lbl = selected_label(&if details.is_empty() {
                name.to_owned()
            } else {
                format!("{name}: {details}")
            });
            row_lbl.set_margin_top(6);
            row_lbl.set_margin_bottom(6);
            row_lbl.set_margin_start(10);
            row_lbl.set_margin_end(10);
            inventory.append(&row_lbl);
        }
        count_rc.set(rack.stages.len());
        inventory.select_row(inventory.row_at_index(selected).as_ref());
        sync_btns(&inventory, rack.stages.len());
        let answer = dialog.run_future().await;
        selected = inventory.selected_row().map_or(-1, |row| row.index());
        let index = usize::try_from(selected)
            .ok()
            .filter(|i| *i < rack.stages.len());
        match answer {
            gtk::ResponseType::Other(1) => {
                let chosen = choice.selected() as usize;
                if rack.stages.iter().any(|stage| slot(stage) == chosen) {
                    status.set_text("That stage is already in the rack.");
                } else if let Some(stage) = edit(&owner, default_stage(chosen)).await {
                    selected = rack.stages.len() as i32;
                    rack.stages.push(stage);
                    status.set_text("Changes not yet applied.");
                }
            }
            gtk::ResponseType::Other(2) => {
                if let Some(index) = index {
                    match &rack.stages[index] {
                        Stage::GraphicEq => equalizer.show(&owner),
                        Stage::ParametricEq => peq(&owner, service.clone()).await,
                        stage => {
                            if let Some(stage) = edit(&owner, stage.clone()).await {
                                rack.stages[index] = stage;
                                status.set_text("Changes not yet applied.");
                            }
                        }
                    }
                }
            }
            gtk::ResponseType::Other(3) => {
                if let Some(index) = index {
                    rack.stages.remove(index);
                    selected = index.min(rack.stages.len().saturating_sub(1)) as i32;
                    status.set_text("Changes not yet applied.");
                }
            }
            gtk::ResponseType::Other(4) => {
                if let Some(index) = index.filter(|i| *i > 0) {
                    rack.stages.swap(index - 1, index);
                    selected -= 1;
                    status.set_text("Changes not yet applied.");
                }
            }
            gtk::ResponseType::Other(5) => {
                if let Some(index) = index.filter(|i| *i + 1 < rack.stages.len()) {
                    rack.stages.swap(index, index + 1);
                    selected += 1;
                    status.set_text("Changes not yet applied.");
                }
            }
            gtk::ResponseType::Apply => {
                status.set_text("Applying rack…");
                match request(service.clone(), ReleaseRequest::DspRackSave(rack.clone())).await {
                    Ok(ReleaseReply::DspRack(updated)) => {
                        rack = updated;
                        status.set_text("Rack settings saved.");
                    }
                    Err(error) => status.set_text(&error),
                    _ => status.set_text("The file service did not confirm the updated rack."),
                }
            }
            _ => break,
        }
    }
    dialog.destroy();
}

thread_local! {
    static NAMED_RACK_MODAL: std::cell::RefCell<Option<crate::modal::WeakModal>> =
        const { std::cell::RefCell::new(None) };
    static NAMED_RACK_PENDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn show_named(parent: &gtk::Window, service: Arc<dyn FileControl>) {
    let existing = NAMED_RACK_MODAL.with(|slot| slot.borrow().as_ref().and_then(crate::modal::WeakModal::upgrade));
    if let Some(dialog) = existing {
        dialog.present();
        return;
    }
    if NAMED_RACK_PENDING.with(|p| p.replace(true)) {
        return;
    }
    let parent = parent.clone();
    glib::spawn_future_local(async move {
        named_dialog(parent, service).await;
        NAMED_RACK_MODAL.with(|slot| *slot.borrow_mut() = None);
        NAMED_RACK_PENDING.with(|p| p.set(false));
    });
}

pub(crate) fn named_launcher(parent: &gtk::Window, service: Arc<dyn FileControl>) -> gtk::Button {
    let button = gtk::Button::with_label("Named DSP Rack Presets…");
    let weak = parent.downgrade();
    button.connect_clicked(move |_| {
        if let Some(parent) = weak.upgrade() {
            show_named(&parent, service.clone());
        }
    });
    button
}

pub(crate) fn install_named(
    window: &gtk::ApplicationWindow,
    service: Arc<dyn FileControl>,
) -> gtk::Button {
    let parent = window.downgrade();
    crate::chrome::action(window, "named-dsp-racks", move || {
        if let Some(parent) = parent.upgrade() {
            show_named(parent.upcast_ref(), service.clone());
        }
    });
    gtk::Button::builder()
        .label("DSP Presets…")
        .action_name("win.named-dsp-racks")
        .build()
}

async fn named_dialog(
    parent: gtk::Window,
    service: Arc<dyn FileControl>,
) {
    use crate::batch_three_ui::ask as batch;
    use crate::files::{BatchThreeReply as Reply, BatchThreeRequest as Request};
    let mut presets = match batch(service.clone(), Request::RackPresets).await {
        Ok(Reply::RackPresets(items)) => items,
        Err(error) => {
            report(&parent, "Named DSP Racks", error).await;
            return;
        }
        _ => {
            report(
                &parent,
                "Named DSP Racks",
                "The current rack preset inventory was not returned.".into(),
            )
            .await;
            return;
        }
    };
    let dialog = Modal::new(&parent, "Named DSP Rack Presets", 470, 240);
    let child = dialog.window();
    NAMED_RACK_MODAL.with(|slot| *slot.borrow_mut() = Some(dialog.downgrade()));
    dialog.add_button("Close", gtk::ResponseType::Close);
    dialog.add_button("Apply Preset", gtk::ResponseType::Apply);
    dialog.add_button("Delete Preset…", gtk::ResponseType::Other(1));
    dialog.add_button("Save Current Rack…", gtk::ResponseType::Other(2));
    let area = dialog.content_area();
    decorate(&area);
    let names = gtk::StringList::new(&[]);
    let inventory = gtk::DropDown::new(Some(names.clone()), None::<gtk::Expression>);
    let heading = gtk::Label::builder()
        .label("Saved PCM DSP racks")
        .xalign(0.0)
        .build();
    area.append(&heading);
    area.append(&inventory);
    dialog.focus_widget(&inventory);
    let status = selected_label("");
    area.append(&status);
    let apply = dialog.downgrade();
    inventory.connect_selected_notify(move |list| {
        if let Some(dialog) = apply.upgrade() {
            let enabled = list.selected() != gtk::INVALID_LIST_POSITION;
            dialog.set_response_sensitive(gtk::ResponseType::Apply, enabled);
            dialog.set_response_sensitive(gtk::ResponseType::Other(1), enabled);
        }
    });
    let mut refill = true;
    loop {
        if refill {
            while names.n_items() > 0 {
                names.remove(0);
            }
            for item in &presets {
                names.append(&item.name);
            }
            inventory.set_selected(if presets.is_empty() {
                gtk::INVALID_LIST_POSITION
            } else {
                0
            });
            dialog.set_response_sensitive(gtk::ResponseType::Apply, !presets.is_empty());
            dialog.set_response_sensitive(gtk::ResponseType::Other(1), !presets.is_empty());
            refill = false;
        }
        let answer = dialog.run_future().await;
        let saved = presets
            .get(inventory.selected() as usize)
            .map(|preset| preset.name.clone());
        let request = match (answer, saved) {
            (gtk::ResponseType::Apply, Some(name)) => Request::ApplyRackPreset { name },
            (gtk::ResponseType::Other(1), Some(name)) => {
                if !crate::release_ui::table(
                    &child,
                    "Delete DSP Rack Preset?",
                    &[],
                    vec![vec![name.clone()]],
                    Some(("Delete Preset", true)),
                )
                .await
                {
                    continue;
                }
                Request::RemoveRackPreset { name }
            }
            (gtk::ResponseType::Other(2), _) => {
                let name_dialog = Modal::new(&child, "Save Current DSP Rack", 420, 140);
                name_dialog.add_button("Cancel", gtk::ResponseType::Cancel);
                name_dialog.add_button("Save", gtk::ResponseType::Accept);
                let name = gtk::Entry::builder()
                    .placeholder_text("Preset name")
                    .max_length(120)
                    .build();
                name_dialog.content_area().append(&name);
                let answer = name_dialog.run_future().await;
                name_dialog.destroy();
                if answer != gtk::ResponseType::Accept {
                    continue;
                }
                let name = name.text().trim().to_owned();
                if name.is_empty() || name.chars().any(char::is_control) {
                    status.set_text("Enter a non-empty preset name.");
                    continue;
                }
                let replace = presets.iter().any(|preset| preset.name == name);
                if replace
                    && !crate::release_ui::table(
                        &child,
                        "Replace DSP Rack Preset?",
                        &[],
                        vec![vec![name.clone()]],
                        Some(("Replace Preset", true)),
                    )
                    .await
                {
                    continue;
                }
                let rack =
                    match crate::release_ui::request(service.clone(), ReleaseRequest::DspRackLoad)
                        .await
                    {
                        Ok(ReleaseReply::DspRack(rack)) => rack,
                        Err(error) => {
                            status.set_text(&error);
                            continue;
                        }
                        _ => {
                            status.set_text("The active DSP rack was not returned.");
                            continue;
                        }
                    };
                Request::SaveRackPreset {
                    preset: ddb_plugin_api::NamedPcmRackPreset { name, rack },
                    replace,
                }
            }
            _ => break,
        };
        match batch(service.clone(), request).await {
            Ok(Reply::RackPresets(updated)) => {
                presets = updated;
                refill = true;
                status.set_text("Preset inventory updated.");
            }
            Ok(Reply::RackApplied(_)) => status.set_text("Preset selected for PCM playback."),
            Ok(Reply::Done) => match batch(service.clone(), Request::RackPresets).await {
                Ok(Reply::RackPresets(updated)) => {
                    presets = updated;
                    refill = true;
                    status.set_text("Preset inventory updated.");
                }
                Err(error) => status.set_text(&error),
                _ => status.set_text("The service did not return the updated presets."),
            },
            Err(error) => status.set_text(&error),
            _ => status.set_text("The DSP preset operation was not confirmed."),
        }
    }
    NAMED_RACK_MODAL.with(|slot| *slot.borrow_mut() = None);
    dialog.destroy();
}
