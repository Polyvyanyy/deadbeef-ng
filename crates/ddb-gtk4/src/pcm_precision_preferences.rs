//! PCM bit-depth choices for sound output.
use crate::{
    files::{PcmPrecisionOverride, PcmPrecisionSetting},
    preferences::{heading, note, picker, row, selected},
};
use gtk::prelude::*;

const OVERRIDES: [(Option<PcmPrecisionOverride>, &str); 4] = [
    (None, "Disabled (automatic)"),
    (Some(PcmPrecisionOverride::S16), "16-bit integer"),
    (Some(PcmPrecisionOverride::S24), "24-bit integer"),
    (Some(PcmPrecisionOverride::S32), "32-bit integer"),
];

pub(crate) struct PrecisionEditor {
    pub widget: gtk::Box,
    widen_8: gtk::CheckButton,
    widen_16: gtk::CheckButton,
    override_precision: gtk::DropDown,
    warning: gtk::Label,
}

impl PrecisionEditor {
    pub(crate) fn new(initial: PcmPrecisionSetting, warning: Option<&str>) -> Self {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 8);
        widget.set_widget_name("pcm-precision-settings");
        widget.append(&heading("PCM bit depth"));
        let widen_8 = gtk::CheckButton::with_label("Widen 8-bit PCM to 16-bit");
        let widen_16 = gtk::CheckButton::with_label("Widen 16-bit PCM to 24-bit");
        widen_8.set_active(initial.widen_8_to_16);
        widen_16.set_active(initial.widen_16_to_24);
        widget.append(&widen_8);
        widget.append(&widen_16);
        let grid = gtk::Grid::builder()
            .column_spacing(16)
            .row_spacing(8)
            .build();
        let override_precision = picker(&OVERRIDES, initial.override_precision);
        row(&grid, 0, "Override bit depth", &override_precision);
        widget.append(&grid);
        widget.append(&note(
            "An override takes precedence over widening. With override disabled, both widening options together turn 8-bit PCM into 24-bit PCM.",
        ));
        widget.append(&note(
            "The output must support the requested depth. An override needs a restart; widening can take effect on the next eligible PCM stream. Strict bit-perfect, Native DSD and DoP bypass these settings.",
        ));
        let warning_label = note(warning.unwrap_or_default());
        warning_label.remove_css_class("dim-label");
        warning_label.add_css_class("warning");
        warning_label.set_visible(warning.is_some_and(|text| !text.is_empty()));
        widget.append(&warning_label);
        let allow_widening = initial.override_precision.is_none();
        widen_8.set_sensitive(allow_widening);
        widen_16.set_sensitive(allow_widening);
        let weak_8 = widen_8.downgrade();
        let weak_16 = widen_16.downgrade();
        override_precision.connect_selected_notify(move |depth| {
            let allow_widening = selected(&OVERRIDES, depth).is_none();
            for toggle in [weak_8.upgrade(), weak_16.upgrade()].into_iter().flatten() {
                toggle.set_sensitive(allow_widening);
            }
        });
        Self {
            widget,
            widen_8,
            widen_16,
            override_precision,
            warning: warning_label,
        }
    }

    pub(crate) fn value(&self) -> PcmPrecisionSetting {
        PcmPrecisionSetting {
            widen_8_to_16: self.widen_8.is_active(),
            widen_16_to_24: self.widen_16.is_active(),
            override_precision: selected(&OVERRIDES, &self.override_precision),
        }
    }

    pub(crate) fn clear_warning(&self) {
        self.warning.set_visible(false);
    }
}
