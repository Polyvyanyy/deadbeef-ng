//! The ordered PCM effect rack is distinct from individual effect settings.
use crate::{
    files::{DspRackSetting, DspRackStage},
    preferences::{heading, note, picker, selected},
};
use gtk::prelude::*;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

const STAGES: [(DspRackStage, &str); 4] = [
    (DspRackStage::GraphicEq, "Graphic EQ"),
    (DspRackStage::ParametricEq, "Parametric EQ"),
    (DspRackStage::Fir, "FIR convolver"),
    (DspRackStage::Bs2b, "BS2B crossfeed"),
];
const MISSING_FIR: &str =
    "Choose a valid FIR WAV impulse or remove FIR from the rack before saving.";

#[derive(Clone, Copy, Default, Eq, PartialEq)]
struct Configuration {
    fir_ready: bool,
    fir_checking: bool,
    bs2b_on: bool,
}

pub(super) struct RackEditor {
    pub widget: gtk::Box,
    value: RefCell<DspRackSetting>,
    configuration: Cell<Configuration>,
    list: gtk::ListBox,
    mode: gtk::Label,
    warning: gtk::Label,
    message: gtk::Label,
    effect: gtk::DropDown,
    change: gtk::Button,
    restore: gtk::Button,
    add: gtk::Button,
    remove: gtk::Button,
    up: gtk::Button,
    down: gtk::Button,
    pub(super) mode_row: gtk::Box,
    choose_fir: gtk::glib::WeakRef<gtk::Button>,
}

#[derive(Clone, Copy)]
enum Edit {
    Customize,
    Restore,
    Add,
    Remove,
    Up,
    Down,
}

impl RackEditor {
    pub(super) fn new(initial: DspRackSetting, choose_fir: &gtk::Button) -> Rc<Self> {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 7);
        widget.set_widget_name("pcm-dsp-rack");
        widget.append(&heading("DSP Chain"));
        widget.append(&note("Effects run in list order. Changing the rack does not erase saved equalizer, impulse response or crossfeed settings."));
        let mode = note("");
        widget.append(&mode);
        let warning = note("");
        warning.add_css_class("warning");
        widget.append(&warning);
        let list = gtk::ListBox::new();
        list.set_widget_name("pcm-dsp-rack-list");
        list.add_css_class("boxed-list");
        list.set_selection_mode(gtk::SelectionMode::Single);
        widget.append(&list);
        let effect = picker(&STAGES, DspRackStage::GraphicEq);
        effect.update_property(&[gtk::accessible::Property::Label("Effect to add")]);
        effect.set_hexpand(true);
        let add = gtk::Button::with_label("Add");
        let add_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        add_row.append(&effect);
        add_row.append(&add);
        widget.append(&add_row);
        let [remove, up, down, change, restore] = [
            "Remove",
            "Move Up",
            "Move Down",
            "Customize Order",
            "Restore Automatic",
        ]
        .map(gtk::Button::with_label);
        let order_group = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        order_group.add_css_class("linked");
        order_group.append(&up);
        order_group.append(&down);
        let edit_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        edit_row.append(&remove);
        edit_row.append(&order_group);
        widget.append(&edit_row);
        let mode_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        mode_row.set_margin_top(2);
        mode_row.append(&change);
        mode_row.append(&restore);
        widget.append(&mode_row);
        let message = note("");
        message.add_css_class("warning");
        message.set_visible(false);
        widget.append(&message);

        let editor = Rc::new(Self {
            widget,
            value: RefCell::new(initial),
            configuration: Cell::new(Configuration::default()),
            list,
            mode,
            warning,
            message,
            effect,
            change,
            restore,
            add,
            remove,
            up,
            down,
            mode_row,
            choose_fir: choose_fir.downgrade(),
        });
        let weak = Rc::downgrade(&editor);
        editor.list.connect_row_selected(move |_, _| {
            if let Some(editor) = weak.upgrade() {
                editor.sync();
            }
        });
        let weak = Rc::downgrade(&editor);
        editor.effect.connect_selected_notify(move |_| {
            if let Some(editor) = weak.upgrade() {
                editor.sync();
            }
        });
        for (button, edit) in [
            (&editor.change, Edit::Customize),
            (&editor.restore, Edit::Restore),
            (&editor.add, Edit::Add),
            (&editor.remove, Edit::Remove),
            (&editor.up, Edit::Up),
            (&editor.down, Edit::Down),
        ] {
            let weak = Rc::downgrade(&editor);
            button.connect_clicked(move |_| {
                if let Some(editor) = weak.upgrade() {
                    editor.edit(edit);
                }
            });
        }
        editor.render(None);
        editor
    }

    pub(super) fn load_saved(&self, setting: DspRackSetting) {
        self.value.replace(setting);
        self.set_message("");
        self.render(None);
    }

    pub(super) fn value(&self) -> DspRackSetting {
        self.value.borrow().clone()
    }

    pub(super) fn set_configuration(&self, fir_ready: bool, fir_checking: bool, bs2b_on: bool) {
        let new = Configuration {
            fir_ready,
            fir_checking,
            bs2b_on,
        };
        if self.configuration.replace(new) != new {
            self.set_message("");
            self.render(self.selected_index());
        }
    }

    pub(super) fn save_problem(&self) -> Option<&'static str> {
        let has_fir = match &*self.value.borrow() {
            DspRackSetting::Custom(stages) => stages.contains(&DspRackStage::Fir),
            _ => false,
        };
        (has_fir && !self.configuration.get().fir_ready).then_some(MISSING_FIR)
    }

    fn selected_index(&self) -> Option<usize> {
        self.list
            .selected_row()
            .and_then(|row| usize::try_from(row.index()).ok())
    }

    fn render(&self, selected: Option<usize>) {
        self.mode.set_label(match &*self.value.borrow() {
            DspRackSetting::Automatic => "Automatic order. Only effects enabled in their own settings process audio.",
            DspRackSetting::Custom(stages) if stages.is_empty() => "Custom order is empty. The four rack effects are bypassed.",
            DspRackSetting::Custom(_) => "Custom order. Unlisted effects are bypassed; listed effects still need their own settings.",
            DspRackSetting::Invalid(_) => "The stored DSP order could not be loaded. Restore Automatic or create a new custom order, then Save.",
        });
        let configuration = self.configuration.get();
        let warning = match &*self.value.borrow() {
            DspRackSetting::Invalid(error) => error.clone(),
            _ => self.save_problem().unwrap_or_default().to_owned(),
        };
        self.warning.set_label(&warning);
        self.warning.set_visible(!warning.is_empty());
        while let Some(child) = self.list.first_child() {
            self.list.remove(&child);
        }
        let stages = match &*self.value.borrow() {
            DspRackSetting::Automatic => STAGES.iter().map(|&(stage, _)| stage).collect(),
            DspRackSetting::Custom(stages) => stages.clone(),
            DspRackSetting::Invalid(_) => Vec::new(),
        };
        self.list.set_visible(!stages.is_empty());
        for stage in stages {
            let title = match stage {
                DspRackStage::GraphicEq => "Graphic EQ · global and per-track SuperEQ",
                DspRackStage::ParametricEq => "Parametric EQ · from the active device profile",
                DspRackStage::Fir if configuration.fir_checking => "FIR convolver · checking WAV",
                DspRackStage::Fir if configuration.fir_ready => "FIR convolver · WAV configured",
                DspRackStage::Fir => "FIR convolver · no validated WAV",
                DspRackStage::Bs2b if configuration.bs2b_on => {
                    "BS2B crossfeed · configured for eligible stereo PCM"
                }
                DspRackStage::Bs2b => "BS2B crossfeed · off in Stereo crossfeed settings",
            };
            let label = gtk::Label::builder()
                .label(title)
                .xalign(0.0)
                .wrap(true)
                .margin_top(5)
                .margin_bottom(5)
                .margin_start(8)
                .margin_end(8)
                .build();
            self.list.append(&label);
        }
        if let Some(row) = selected.and_then(|index| self.list.row_at_index(index as i32)) {
            self.list.select_row(Some(&row));
        }
        self.sync();
    }

    fn sync(&self) {
        let state = self.value.borrow();
        let editable = matches!(&*state, DspRackSetting::Custom(_));
        let candidate = selected(&STAGES, &self.effect);
        self.change
            .set_sensitive(!editable && !self.configuration.get().fir_checking);
        self.restore
            .set_sensitive(!matches!(&*state, DspRackSetting::Automatic));
        self.effect.set_sensitive(editable);
        if let DspRackSetting::Custom(stages) = &*state {
            let index = self.selected_index().filter(|&index| index < stages.len());
            self.add.set_sensitive(!stages.contains(&candidate));
            self.remove.set_sensitive(index.is_some());
            self.up.set_sensitive(index.is_some_and(|index| index > 0));
            self.down
                .set_sensitive(index.is_some_and(|index| index + 1 < stages.len()));
        } else {
            for button in [&self.add, &self.remove, &self.up, &self.down] {
                button.set_sensitive(false);
            }
        }
    }

    fn set_message(&self, message: &str) {
        self.message.set_label(message);
        self.message.set_visible(!message.is_empty());
    }

    fn edit(&self, edit: Edit) {
        let current = self.value();
        let (value, selection) = match (edit, current) {
            (Edit::Restore, _) => (DspRackSetting::Automatic, None),
            (Edit::Customize, DspRackSetting::Automatic)
                if !self.configuration.get().fir_checking =>
            {
                let stages = STAGES
                    .iter()
                    .map(|&(stage, _)| stage)
                    .filter(|stage| {
                        *stage != DspRackStage::Fir || self.configuration.get().fir_ready
                    })
                    .collect();
                (DspRackSetting::Custom(stages), Some(0))
            }
            (Edit::Customize, DspRackSetting::Invalid(_)) => {
                (DspRackSetting::Custom(Vec::new()), None)
            }
            (Edit::Add, DspRackSetting::Custom(mut stages)) => {
                let candidate = selected(&STAGES, &self.effect);
                if stages.contains(&candidate) {
                    return;
                }
                if candidate == DspRackStage::Fir && !self.configuration.get().fir_ready {
                    if self.configuration.get().fir_checking {
                        self.set_message("Wait for WAV validation before adding FIR.");
                    } else {
                        self.set_message("Choose a valid WAV impulse under FIR convolver before adding this effect.");
                        if let Some(choose) = self.choose_fir.upgrade() {
                            choose.grab_focus();
                        }
                    }
                    return;
                }
                let index = stages.len();
                stages.push(candidate);
                (DspRackSetting::Custom(stages), Some(index))
            }
            (Edit::Remove | Edit::Up | Edit::Down, DspRackSetting::Custom(mut stages)) => {
                let Some(index) = self.selected_index().filter(|&index| index < stages.len())
                else {
                    return;
                };
                let next = match edit {
                    Edit::Remove => {
                        stages.remove(index);
                        stages.len().checked_sub(1).map(|last| last.min(index))
                    }
                    Edit::Up if index > 0 => {
                        stages.swap(index, index - 1);
                        Some(index - 1)
                    }
                    Edit::Down if index + 1 < stages.len() => {
                        stages.swap(index, index + 1);
                        Some(index + 1)
                    }
                    _ => return,
                };
                (DspRackSetting::Custom(stages), next)
            }
            _ => return,
        };
        self.value.replace(value);
        self.set_message("");
        self.render(selection);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use DspRackStage::{Bs2b, Fir, GraphicEq, ParametricEq};

    #[test]
    fn gtk_dsp_rack_keeps_explicit_empty_and_requires_valid_fir() {
        if std::env::var("DDB_TEST_DSP_RACK_GTK").as_deref() != Ok("1") {
            return;
        }
        gtk::init().unwrap();
        let choose = gtk::Button::with_label("Choose WAV");
        let rack = RackEditor::new(DspRackSetting::Automatic, &choose);
        let root = gtk::Box::new(gtk::Orientation::Vertical, 2);
        root.append(&rack.widget);
        root.append(&choose);
        let window = gtk::Window::builder().child(&root).build();
        window.present();
        assert_eq!(rack.value(), DspRackSetting::Automatic);
        assert!(!rack.add.is_sensitive());
        rack.change.emit_clicked();
        assert_eq!(
            rack.value(),
            DspRackSetting::Custom(vec![GraphicEq, ParametricEq, Bs2b])
        );
        rack.effect.set_selected(2);
        rack.add.emit_clicked();
        assert!(rack.message.label().contains("valid WAV impulse"));
        assert_eq!(
            rack.value(),
            DspRackSetting::Custom(vec![GraphicEq, ParametricEq, Bs2b])
        );
        rack.set_configuration(true, false, false);
        rack.add.emit_clicked();
        assert_eq!(
            rack.value(),
            DspRackSetting::Custom(vec![GraphicEq, ParametricEq, Bs2b, Fir])
        );
        assert!(!rack.add.is_sensitive());
        assert!(rack.save_problem().is_none());
        rack.up.emit_clicked();
        assert_eq!(
            rack.value(),
            DspRackSetting::Custom(vec![GraphicEq, ParametricEq, Fir, Bs2b])
        );
        rack.down.emit_clicked();
        assert_eq!(
            rack.value(),
            DspRackSetting::Custom(vec![GraphicEq, ParametricEq, Bs2b, Fir])
        );
        rack.set_configuration(false, false, false);
        assert_eq!(rack.save_problem(), Some(MISSING_FIR));
        rack.remove.emit_clicked();
        assert!(rack.save_problem().is_none());
        for _ in 0..3 {
            rack.remove.emit_clicked();
        }
        assert_eq!(rack.value(), DspRackSetting::Custom(Vec::new()));
        assert!(!rack.remove.is_sensitive());
        rack.restore.emit_clicked();
        assert_eq!(rack.value(), DspRackSetting::Automatic);
        window.close();

        let invalid = DspRackSetting::Invalid("Unknown saved effect".into());
        let repair = RackEditor::new(invalid.clone(), &choose);
        assert_eq!(repair.value(), invalid);
        assert!(repair.warning.label().contains("Unknown saved effect"));
        assert!(repair.save_problem().is_none());
        repair.change.emit_clicked();
        assert_eq!(repair.value(), DspRackSetting::Custom(Vec::new()));
        assert!(!repair.warning.is_visible());
    }
}
