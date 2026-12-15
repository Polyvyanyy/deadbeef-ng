//! Explicit software DSD-to-PCM settings; Auto remains the existing decoder path.
use crate::{
    files::{DsdSetting, PcmFirSetting},
    preferences::{note, picker, row, selected},
};
use gtk::prelude::*;

const DIVISORS: [(u32, &str); 4] = [
    (0, "Auto"),
    (8, "DSD source rate ÷ 8"),
    (16, "DSD source rate ÷ 16"),
    (32, "DSD source rate ÷ 32"),
];

const CUTOFFS: [(u32, &str); 4] = [
    (24_000, "24 kHz"),
    (30_000, "30 kHz"),
    (40_000, "40 kHz"),
    (50_000, "50 kHz"),
];

pub(crate) struct FirPanel {
    pub widget: gtk::Expander,
    divisor: gtk::DropDown,
    cutoff: gtk::DropDown,
    gain: gtk::SpinButton,
}

impl FirPanel {
    pub(crate) fn new(initial: Option<PcmFirSetting>) -> Self {
        let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
        content.set_margin_top(8);
        content.append(&note("Changes take effect after restarting. These settings affect only DSD converted to PCM, not Native DSD or DoP."));
        let grid = gtk::Grid::builder()
            .column_spacing(14)
            .row_spacing(8)
            .build();
        let divisor = picker(&DIVISORS, initial.map_or(0, |value| value.divisor));
        let cutoff = picker(&CUTOFFS, initial.map_or(30_000, |value| value.cutoff_hz));
        let gain = gtk::SpinButton::with_range(0.0, 6.0, 0.1);
        gain.set_digits(1);
        gain.set_numeric(true);
        gain.set_value(initial.map_or(0.0, |value| value.gain_db));
        row(&grid, 0, "PCM sample rate", &divisor);
        row(&grid, 1, "FIR cutoff", &cutoff);
        row(&grid, 2, "Conversion gain (dB)", &gain);
        content.append(&grid);
        let guidance = note("");
        content.append(&guidance);
        let widget = gtk::Expander::builder()
            .label("DSD to PCM conversion (FIR)")
            .expanded(initial.is_some())
            .child(&content)
            .build();

        fn sync(
            divisor: &gtk::DropDown,
            cutoff: &gtk::DropDown,
            gain: &gtk::SpinButton,
            guidance: &gtk::Label,
        ) {
            let explicit = selected(&DIVISORS, divisor) != 0;
            cutoff.set_sensitive(explicit);
            gain.set_sensitive(explicit);
            guidance.set_label(if explicit {
                "The cutoff must be below 48% of the resulting PCM rate. Compatibility depends on the DSD source; unsupported combinations report an error instead of changing your settings. For example, DSD64 ÷ 32 cannot use 50 kHz."
            } else {
                "Auto uses the player’s standard DSD conversion. Select a divisor to set a custom cutoff and gain."
            });
        }

        sync(&divisor, &cutoff, &gain, &guidance);
        let fields = (cutoff.downgrade(), gain.downgrade(), guidance.downgrade());
        divisor.connect_selected_notify(move |divisor| {
            if let (Some(cutoff), Some(gain), Some(guidance)) =
                (fields.0.upgrade(), fields.1.upgrade(), fields.2.upgrade())
            {
                sync(divisor, &cutoff, &gain, &guidance);
            }
        });

        Self {
            widget,
            divisor,
            cutoff,
            gain,
        }
    }

    fn draft(&self) -> Option<PcmFirSetting> {
        let divisor = selected(&DIVISORS, &self.divisor);
        if divisor == 0 {
            return None;
        }
        self.gain.update();
        Some(PcmFirSetting {
            divisor,
            cutoff_hz: selected(&CUTOFFS, &self.cutoff),
            gain_db: self.gain.value(),
        })
    }

    pub(crate) fn set_route(&self, route: DsdSetting) {
        self.widget.set_visible(route == DsdSetting::Auto);
    }
}

pub(crate) fn saved_value(
    panel: Option<&FirPanel>,
    route: DsdSetting,
    original: Option<PcmFirSetting>,
) -> Option<PcmFirSetting> {
    if route == DsdSetting::Auto {
        if let Some(panel) = panel {
            return panel.draft();
        }
    }
    original
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_options_preserve_the_saved_value() {
        let original = Some(PcmFirSetting {
            divisor: 16,
            cutoff_hz: 30_000,
            gain_db: 2.0,
        });
        assert_eq!(saved_value(None, DsdSetting::Auto, original), original);
        assert_eq!(saved_value(None, DsdSetting::Native, original), original);
    }

    #[test]
    fn explicit_fir_draft_never_leaks_through_a_forced_dsd_route() {
        if std::env::var_os("DDB_TEST_FIR_GTK").is_none() {
            return;
        }
        gtk::init().expect("run FIR preferences inside private Xvfb");
        let panel = FirPanel::new(None);
        assert!(!panel.widget.is_expanded());
        assert!(!panel.cutoff.is_sensitive() && !panel.gain.is_sensitive());
        assert_eq!(panel.draft(), None);
        panel.divisor.set_selected(2);
        panel.cutoff.set_selected(2);
        panel.gain.set_value(3.5);
        assert!(panel.cutoff.is_sensitive() && panel.gain.is_sensitive());
        let chosen = Some(PcmFirSetting {
            divisor: 16,
            cutoff_hz: 40_000,
            gain_db: 3.5,
        });
        assert_eq!(saved_value(Some(&panel), DsdSetting::Auto, None), chosen);
        panel.set_route(DsdSetting::Dop);
        assert!(!panel.widget.is_visible());
        assert_eq!(saved_value(Some(&panel), DsdSetting::Dop, None), None);
        assert_eq!(
            saved_value(Some(&panel), DsdSetting::Native, chosen),
            chosen
        );
        panel.set_route(DsdSetting::Auto);
        assert!(panel.widget.is_visible());
        assert_eq!(saved_value(Some(&panel), DsdSetting::Auto, None), chosen);
        panel.divisor.set_selected(0);
        assert_eq!(saved_value(Some(&panel), DsdSetting::Auto, chosen), None);
    }
}
