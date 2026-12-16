//! Sample-rate override drafts for PCM playback.
use crate::{
    files::PcmRateSetting,
    preferences::{heading, note, row},
};
use gtk::prelude::*;

const MIN_HZ: u32 = 8_000;
const MAX_HZ: u32 = 768_000;
const FIXED_LABEL: &str = "Fixed target (Hz)";
const FALLBACK_LABEL: &str = "Fallback target (Hz)";
const FAMILY_44_LABEL: &str = "44.1 kHz family target (Hz)";
const FAMILY_48_LABEL: &str = "48 kHz family target (Hz)";

#[derive(Clone, Copy, Eq, PartialEq)]
enum Mode {
    Original,
    Fixed,
    Family,
}

impl Mode {
    fn index(self) -> u32 {
        match self {
            Self::Original => 0,
            Self::Fixed => 1,
            Self::Family => 2,
        }
    }

    fn read(mode: &gtk::DropDown) -> Self {
        match mode.selected() {
            1 => Self::Fixed,
            2 => Self::Family,
            _ => Self::Original,
        }
    }
}

pub(crate) struct RateError {
    field: gtk::Entry,
    label: &'static str,
}

impl RateError {
    pub(crate) fn reveal(self) -> String {
        self.field.add_css_class("error");
        self.field.grab_focus();
        format!(
            "{}: enter a whole number from {MIN_HZ} to {MAX_HZ}.",
            self.label
        )
    }
}

pub(crate) struct RateEditor {
    pub widget: gtk::Box,
    mode: gtk::DropDown,
    warning: gtk::Label,
    fixed: gtk::Entry,
    fallback: gtk::Entry,
    family_44: gtk::Entry,
    family_48: gtk::Entry,
}

impl RateEditor {
    pub(crate) fn new(initial: PcmRateSetting, warning: Option<&str>) -> Self {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 8);
        widget.set_widget_name("pcm-rate-settings");
        widget.append(&heading("PCM sample rate"));
        let grid = gtk::Grid::builder()
            .column_spacing(16)
            .row_spacing(8)
            .build();
        let (initial_mode, direct, hz44, hz48) = match initial {
            PcmRateSetting::Original => (Mode::Original, 48_000, 44_100, 48_000),
            PcmRateSetting::Fixed(hz) => (Mode::Fixed, hz, 44_100, 48_000),
            PcmRateSetting::Family {
                fallback_hz,
                hz_44100_family,
                hz_48000_family,
            } => (Mode::Family, fallback_hz, hz_44100_family, hz_48000_family),
        };
        let mode =
            gtk::DropDown::from_strings(&["Original (no override)", "Fixed", "By Source Family"]);
        mode.set_selected(initial_mode.index());
        let fixed = field(direct);
        let fallback = field(direct);
        let family_44 = field(hz44);
        let family_48 = field(hz48);
        row(&grid, 0, "Output rate policy", &mode);
        row(&grid, 1, FIXED_LABEL, &fixed);
        row(&grid, 2, FALLBACK_LABEL, &fallback);
        row(&grid, 3, FAMILY_44_LABEL, &family_44);
        row(&grid, 4, FAMILY_48_LABEL, &family_48);
        widget.append(&grid);
        let guidance = note("");
        widget.append(&guidance);
        widget.append(&note(
            "Save and restart to apply. The policy also applies after DSD is converted to PCM. Strict bit-perfect, Native DSD and DoP bypass this override.",
        ));
        let warning_label = note(warning.unwrap_or_default());
        warning_label.remove_css_class("dim-label");
        warning_label.add_css_class("warning");
        warning_label.set_visible(warning.is_some_and(|text| !text.is_empty()));
        widget.append(&warning_label);
        sync(initial_mode, &grid, &guidance);
        let grid = grid.downgrade();
        let guidance = guidance.downgrade();
        mode.connect_selected_notify(move |mode| {
            if let (Some(grid), Some(guidance)) = (grid.upgrade(), guidance.upgrade()) {
                sync(Mode::read(mode), &grid, &guidance);
            }
        });
        Self {
            widget,
            mode,
            warning: warning_label,
            fixed,
            fallback,
            family_44,
            family_48,
        }
    }

    pub(crate) fn clear_warning(&self) {
        self.warning.set_visible(false);
    }

    pub(crate) fn value(&self) -> Result<PcmRateSetting, RateError> {
        match Mode::read(&self.mode) {
            Mode::Original => Ok(PcmRateSetting::Original),
            Mode::Fixed => Ok(PcmRateSetting::Fixed(read_rate(&self.fixed, FIXED_LABEL)?)),
            Mode::Family => Ok(PcmRateSetting::Family {
                fallback_hz: read_rate(&self.fallback, FALLBACK_LABEL)?,
                hz_44100_family: read_rate(&self.family_44, FAMILY_44_LABEL)?,
                hz_48000_family: read_rate(&self.family_48, FAMILY_48_LABEL)?,
            }),
        }
    }
}

fn field(hz: u32) -> gtk::Entry {
    let entry = gtk::Entry::builder()
        .input_purpose(gtk::InputPurpose::Digits)
        .width_chars(8)
        .build();
    entry.set_text(&hz.to_string());
    entry.connect_changed(|entry| entry.remove_css_class("error"));
    entry
}

fn parsed_rate(text: &str) -> Option<u32> {
    let text = text.trim();
    if !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse()
        .ok()
        .filter(|hz| (MIN_HZ..=MAX_HZ).contains(hz))
}

fn read_rate(field: &gtk::Entry, label: &'static str) -> Result<u32, RateError> {
    parsed_rate(&field.text()).ok_or_else(|| RateError {
        field: field.clone(),
        label,
    })
}

fn sync(mode: Mode, grid: &gtk::Grid, guidance: &gtk::Label) {
    for pos in 1..=4 {
        let visible = (pos == 1 && mode == Mode::Fixed) || (pos >= 2 && mode == Mode::Family);
        for column in 0..2 {
            if let Some(widget) = grid.child_at(column, pos) {
                widget.set_visible(visible);
            }
        }
    }
    guidance.set_label(match mode {
        Mode::Original => "No resampling is requested here. The output device or audio server can still negotiate its own format.",
        Mode::Fixed => "Use one target rate for all PCM playback. The output device must support the rate.",
        Mode::Family => "Input multiples of 48 kHz select the 48 kHz target first, then multiples of 44.1 kHz select the 44.1 kHz target. Other inputs use the fallback. Each target is an independent rate; for example, 48 kHz input can target 44.1 kHz.",
    });
}

#[cfg(test)]
mod tests {
    use super::parsed_rate;

    #[test]
    fn accepts_whole_hertz_within_legacy_bounds() {
        for hz in [8_000, 22_050, 44_100, 48_000, 192_000, 768_000] {
            assert_eq!(parsed_rate(&hz.to_string()), Some(hz));
        }
        assert_eq!(parsed_rate(" 44100 "), Some(44_100));
        for bad in [
            "",
            "7999",
            "768001",
            "42949672960",
            "-48000",
            "48 kHz",
            "44.1",
            "+44100",
            "４４１００",
        ] {
            assert_eq!(parsed_rate(bad), None, "{bad:?}");
        }
    }
}
