//! Resolve durable audio preferences and serve the GTK preferences window.
use crate::{error, output_binding::OutputBinding, output_kind};
use ddb_audio::{DsdMode, PcmPrecision, PcmPrecisionPolicy, PcmRatePolicy, PlaybackOptions};
use ddb_cli::Output;
use ddb_core::{
    config::Preferences,
    device_profiles::{self, DeviceProfiles, DsdOutputMode, OutputBackend, ResolvedProfile},
    ShuffleMode,
};
use std::io;

/// Shared by the persisted Settings writer and the non-RT playback owner.
#[cfg(feature = "gtk4")]
#[derive(Clone)]
pub(crate) struct NextPcmWidening(std::sync::Arc<std::sync::Mutex<WideningState>>);

#[cfg(feature = "gtk4")]
struct WideningState {
    installed: PcmPrecisionPolicy,
    pending: Option<PcmPrecisionPolicy>,
}

#[cfg(feature = "gtk4")]
impl NextPcmWidening {
    pub(crate) fn new(initial: PcmPrecisionPolicy) -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new(WideningState {
            installed: initial,
            pending: None,
        })))
    }

    // None or a reverted choice cancels a pending edit. A hard precision
    // override is deliberately never delivered through this mailbox.
    pub(crate) fn publish(&self, policy: Option<PcmPrecisionPolicy>) -> Option<bool> {
        let mut state = self.0.lock().ok()?;
        let installed = state.installed;
        state.pending =
            policy.filter(|next| next.override_precision.is_none() && *next != installed);
        Some(state.pending.is_some())
    }

    // Only call after the normal transport stopped for an unrelated, genuinely
    // new PCM plan. This configuration setter does not open or probe output.
    pub(crate) fn configure(
        &self,
        audio: &mut ddb_audio::Playback,
    ) -> Result<(), ddb_audio::PlaybackError> {
        let Ok(mut state) = self.0.lock() else {
            return Ok(());
        };
        if let Some(policy) = state.pending {
            audio.configure_pcm_precision_policy(policy)?;
            state.installed = policy;
            state.pending = None;
        }
        Ok(())
    }
}

fn parse_backend(name: &str) -> Option<Output> {
    match name {
        "pipewire" => Some(Output::PipeWire),
        "alsa" => Some(Output::Alsa),
        "null" => Some(Output::Null),
        _ => None,
    }
}

#[cfg(all(test, feature = "gtk4"))]
mod pcm_rate_tests {
    use super::*;

    #[test]
    fn saved_pcm_rate_policy_round_trips_and_rejects_invalid_values_atomically() -> io::Result<()> {
        let mut prefs = Preferences::default();
        assert_eq!(pcm_rate_policy(&prefs)?, PcmRatePolicy::Original);
        let family = PcmRatePolicy::Family {
            fallback_hz: 48_000,
            hz_44100_family: 176_400,
            hz_48000_family: 192_000,
        };
        store_pcm_rate_policy(&mut prefs, family)?;
        assert_eq!(pcm_rate_policy(&prefs)?, family);
        let old = prefs.clone();
        assert!(store_pcm_rate_policy(&mut prefs, PcmRatePolicy::Fixed(999)).is_err());
        assert_eq!(prefs, old);

        prefs.set(Some(PCM_RATE_COMPONENT), "hz_48000_family", "not Hz".into());
        assert!(pcm_rate_policy(&prefs).is_err());
        store_pcm_rate_policy(&mut prefs, PcmRatePolicy::Fixed(96_000))?;
        assert_eq!(pcm_rate_policy(&prefs)?, PcmRatePolicy::Fixed(96_000));
        assert!(!prefs.components[PCM_RATE_COMPONENT].contains_key("hz_48000_family"));
        store_pcm_rate_policy(&mut prefs, PcmRatePolicy::Original)?;
        assert_eq!(pcm_rate_policy(&prefs)?, PcmRatePolicy::Original);
        assert!(!prefs.components.contains_key(PCM_RATE_COMPONENT));
        Ok(())
    }
}

fn configured_output(prefs: &Preferences) -> Option<Output> {
    prefs
        .components
        .get("output")?
        .get("backend")?
        .as_str()
        .and_then(parse_backend)
}

fn saved_options(prefs: &Preferences) -> PlaybackOptions {
    let mut options = PlaybackOptions::default();
    if let Some(output) = prefs.components.get("output") {
        options.device = output
            .get("device")
            .and_then(|v| v.as_str())
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        options.dsd_mode = match output.get("dsd_mode").and_then(|v| v.as_str()) {
            Some("native") => DsdMode::Native,
            Some("dop") => DsdMode::Dop,
            _ => DsdMode::Auto,
        };
    }
    options
}

const PCM_RATE_COMPONENT: &str = "pcm_rate_v1";

/// Missing settings preserve the original PCM rate; malformed explicit settings
/// remain an error, not an implicit permission to play at another rate.
pub(crate) fn pcm_rate_policy(prefs: &Preferences) -> io::Result<PcmRatePolicy> {
    let Some(values) = prefs.components.get(PCM_RATE_COMPONENT) else {
        return Ok(PcmRatePolicy::Original);
    };
    let number = |name| {
        values
            .get(name)
            .and_then(|value| value.as_u64())
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| error(format!("Invalid PCM rate override value: {name}")))
    };
    let policy = match values.get("mode").and_then(|mode| mode.as_str()) {
        Some("original") => PcmRatePolicy::Original,
        Some("fixed") => PcmRatePolicy::Fixed(number("fixed_hz")?),
        Some("family") => PcmRatePolicy::Family {
            fallback_hz: number("fallback_hz")?,
            hz_44100_family: number("hz_44100_family")?,
            hz_48000_family: number("hz_48000_family")?,
        },
        _ => return Err(error("Invalid PCM rate override mode")),
    };
    policy.validate()?;
    Ok(policy)
}

#[cfg(feature = "gtk4")]
fn store_pcm_rate_policy(prefs: &mut Preferences, policy: PcmRatePolicy) -> io::Result<()> {
    policy.validate()?;
    prefs.components.remove(PCM_RATE_COMPONENT);
    let mode = match policy {
        PcmRatePolicy::Original => return Ok(()),
        PcmRatePolicy::Fixed(rate) => {
            prefs.set(Some(PCM_RATE_COMPONENT), "fixed_hz", rate.into());
            "fixed"
        }
        PcmRatePolicy::Family {
            fallback_hz,
            hz_44100_family,
            hz_48000_family,
        } => {
            for (name, rate) in [
                ("fallback_hz", fallback_hz),
                ("hz_44100_family", hz_44100_family),
                ("hz_48000_family", hz_48000_family),
            ] {
                prefs.set(Some(PCM_RATE_COMPONENT), name, rate.into());
            }
            "family"
        }
    };
    prefs.set(Some(PCM_RATE_COMPONENT), "mode", mode.into());
    Ok(())
}

const PCM_PRECISION_COMPONENT: &str = "pcm_precision_v1";
// Pinned DeaDBeeF streamer.8_to_16 defaults to on. This is an ordinary
// PCM preference; the lower-layer transport-neutral Default stays unchanged.
const LEGACY_PCM_PRECISION_DEFAULT: PcmPrecisionPolicy = PcmPrecisionPolicy {
    widen_8_to_16: true,
    widen_16_to_24: false,
    override_precision: None,
};

pub(crate) fn pcm_precision_policy(prefs: &Preferences) -> io::Result<PcmPrecisionPolicy> {
    let Some(values) = prefs.components.get(PCM_PRECISION_COMPONENT) else {
        return Ok(LEGACY_PCM_PRECISION_DEFAULT);
    };
    let boolean = |name, default| match values.get(name) {
        Some(value) => value
            .as_bool()
            .ok_or_else(|| error(format!("Invalid PCM precision setting: {name}"))),
        None => Ok(default),
    };
    let override_precision = match values.get("override") {
        None => None,
        Some(value) => match value.as_str() {
            Some("s16") => Some(PcmPrecision::S16),
            Some("s24") => Some(PcmPrecision::S24),
            Some("s32") => Some(PcmPrecision::S32),
            _ => return Err(error("Unsupported PCM precision override")),
        },
    };
    Ok(PcmPrecisionPolicy {
        widen_8_to_16: boolean("widen_8_to_16", LEGACY_PCM_PRECISION_DEFAULT.widen_8_to_16)?,
        widen_16_to_24: boolean(
            "widen_16_to_24",
            LEGACY_PCM_PRECISION_DEFAULT.widen_16_to_24,
        )?,
        override_precision,
    })
}

#[cfg(feature = "gtk4")]
fn store_pcm_precision_policy(prefs: &mut Preferences, policy: PcmPrecisionPolicy) {
    prefs.components.remove(PCM_PRECISION_COMPONENT);
    if policy == LEGACY_PCM_PRECISION_DEFAULT {
        return;
    }
    prefs.set(
        Some(PCM_PRECISION_COMPONENT),
        "widen_8_to_16",
        policy.widen_8_to_16.into(),
    );
    prefs.set(
        Some(PCM_PRECISION_COMPONENT),
        "widen_16_to_24",
        policy.widen_16_to_24.into(),
    );
    let name = match policy.override_precision {
        Some(PcmPrecision::S16) => "s16",
        Some(PcmPrecision::S24) => "s24",
        Some(PcmPrecision::S32) => "s32",
        None => return,
    };
    prefs.set(Some(PCM_PRECISION_COMPONENT), "override", name.into());
}

#[cfg(all(test, feature = "gtk4"))]
#[test]
fn saved_precision_preferences_round_trip_and_fail_closed_for_unsupported_override(
) -> io::Result<()> {
    let mut prefs = Preferences::default();
    assert_eq!(pcm_precision_policy(&prefs)?, LEGACY_PCM_PRECISION_DEFAULT);
    let chosen = PcmPrecisionPolicy {
        widen_8_to_16: true,
        widen_16_to_24: true,
        override_precision: Some(PcmPrecision::S24),
    };
    store_pcm_precision_policy(&mut prefs, chosen);
    assert_eq!(pcm_precision_policy(&prefs)?, chosen);
    prefs.set(Some(PCM_PRECISION_COMPONENT), "override", "s8".into());
    assert!(pcm_precision_policy(&prefs).is_err());
    // Saving an explicit Off must not be optimized back to the new
    // default (enabled), and storing the legacy default needs no override.
    store_pcm_precision_policy(&mut prefs, PcmPrecisionPolicy::default());
    assert_eq!(pcm_precision_policy(&prefs)?, PcmPrecisionPolicy::default());
    assert_eq!(
        prefs.components[PCM_PRECISION_COMPONENT]["widen_8_to_16"].as_bool(),
        Some(false)
    );
    store_pcm_precision_policy(&mut prefs, LEGACY_PCM_PRECISION_DEFAULT);
    assert!(!prefs.components.contains_key(PCM_PRECISION_COMPONENT));
    assert_eq!(pcm_precision_policy(&prefs)?, LEGACY_PCM_PRECISION_DEFAULT);
    Ok(())
}

pub(crate) fn named_pipewire_sink(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name.trim() == name
        && !name.chars().any(char::is_control)
        && !name.starts_with('@')
        && !name.bytes().all(|byte| byte.is_ascii_digit())
        && !["default", "auto", "sysdefault"]
            .iter()
            .any(|alias| name.eq_ignore_ascii_case(alias))
}

#[cfg(feature = "gtk4")]
fn confirmed_dop_sink(prefs: &Preferences) -> Option<&str> {
    prefs
        .components
        .get("output")?
        .get("pipewire_dop_device")?
        .as_str()
        .filter(|id| named_pipewire_sink(id))
}

fn validate_dsd_choice(
    backend: Output,
    mode: DsdMode,
    device: Option<&str>,
    confirmed: bool,
) -> io::Result<()> {
    if mode == DsdMode::Auto {
        return Ok(());
    }
    let device =
        device.ok_or_else(|| error("Native DSD and DoP require an explicit output device"))?;
    match backend {
        Output::PipeWire if !named_pipewire_sink(device) => Err(error("Select a named PipeWire sink, not a default or transient ID, for Native DSD or DoP")),
        Output::PipeWire if mode == DsdMode::Dop && !confirmed => Err(error("DoP is not enabled for this PipeWire sink. Confirm that this exact endpoint supports DoP in Sound preferences")),
        Output::Alsa if !device.starts_with("hw:") || device.len() <= 3 => Err(error("Native DSD and DoP require a direct ALSA hw: device")),
        _ => Ok(()),
    }
}

pub(crate) fn configured_soundfont(prefs: &Preferences) -> Option<std::path::PathBuf> {
    prefs
        .components
        .get("decoders")
        .and_then(|values| values.get("soundfont"))
        .and_then(|value| value.as_str())
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute())
}

pub fn resume_requested(prefs: &Preferences) -> Option<bool> {
    let force_paused = prefs
        .core
        .get("resume_paused")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let resume = prefs
        .core
        .get("resume_previous_session")
        .and_then(|v| v.as_bool())
        .unwrap_or(force_paused);
    resume.then_some(force_paused)
}

#[cfg(any(feature = "gtk4", feature = "sleep-inhibition"))]
pub fn prevent_sleep(prefs: &Preferences) -> bool {
    prefs
        .components
        .get("desktop")
        .and_then(|desktop| desktop.get("prevent_sleep_while_playing"))
        .and_then(|value| value.as_bool())
        .unwrap_or(true)
}

#[cfg(feature = "dsd")]
const DSD_PCM_COMPONENT: &str = "dsd_pcm";

#[cfg(feature = "dsd")]
fn checked_fir_options(
    divisor: u32,
    cutoff_hz: u32,
    gain_db: f64,
) -> io::Result<ddb_dsd::PcmPlaybackOptions> {
    if !matches!(divisor, 8 | 16 | 32)
        || !ddb_dsd::PcmPlaybackOptions::CUTOFF_PRESETS_HZ.contains(&cutoff_hz)
        || !(0.0..=6.0).contains(&gain_db)
    {
        return Err(error(
            "Invalid DSD→PCM FIR settings. Choose Auto or a supported divisor, cutoff and gain in Sound preferences",
        ));
    }
    Ok(ddb_dsd::PcmPlaybackOptions {
        divisor,
        cutoff_hz,
        gain_db,
    })
}

#[cfg(feature = "dsd")]
pub fn dsd_pcm_fir(prefs: &Preferences) -> io::Result<Option<ddb_dsd::PcmPlaybackOptions>> {
    let Some(fir) = prefs.components.get(DSD_PCM_COMPONENT) else {
        return Ok(None);
    };
    match fir.get("mode") {
        None => Ok(None),
        Some(mode) if mode.as_str() == Some("auto") => Ok(None),
        Some(mode) if mode.as_str() == Some("explicit") => {
            let int = |key| {
                fir.get(key)
                    .and_then(|v| v.as_u64())
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or_default()
            };
            let gain = fir
                .get("gain_db")
                .and_then(|v| v.as_f64())
                .unwrap_or(f64::NAN);
            checked_fir_options(int("divisor"), int("cutoff_hz"), gain).map(Some)
        }
        Some(_) => Err(error(
            "Unknown DSD→PCM FIR mode; choose Auto in Sound preferences",
        )),
    }
}

#[cfg(all(feature = "dsd", feature = "gtk4"))]
fn save_dsd_pcm_fir(
    prefs: &mut Preferences,
    choice: Option<ddb_gtk4::files::PcmFirSetting>,
) -> io::Result<()> {
    if let Some(value) = choice {
        let validated = checked_fir_options(value.divisor, value.cutoff_hz, value.gain_db)?;
        prefs.set(Some(DSD_PCM_COMPONENT), "mode", "explicit".into());
        prefs.set(Some(DSD_PCM_COMPONENT), "divisor", validated.divisor.into());
        prefs.set(
            Some(DSD_PCM_COMPONENT),
            "cutoff_hz",
            validated.cutoff_hz.into(),
        );
        prefs.set(Some(DSD_PCM_COMPONENT), "gain_db", validated.gain_db.into());
    } else {
        prefs.set(Some(DSD_PCM_COMPONENT), "mode", "auto".into());
    }
    Ok(())
}

#[cfg(all(feature = "dsd", test))]
mod fir_tests {
    use super::*;

    #[test]
    fn only_exact_supported_pref_values_enter_the_explicit_fir_path() {
        let mut prefs = Preferences::default();
        assert_eq!(dsd_pcm_fir(&prefs).unwrap(), None);
        prefs.set(Some(DSD_PCM_COMPONENT), "mode", "explicit".into());
        assert!(dsd_pcm_fir(&prefs).is_err());
        prefs.set(Some(DSD_PCM_COMPONENT), "divisor", 32.into());
        prefs.set(Some(DSD_PCM_COMPONENT), "gain_db", 4.5.into());
        prefs.set(Some(DSD_PCM_COMPONENT), "cutoff_hz", 50_000.into());
        assert_eq!(
            dsd_pcm_fir(&prefs).unwrap(),
            Some(ddb_dsd::PcmPlaybackOptions {
                divisor: 32,
                cutoff_hz: 50_000,
                gain_db: 4.5
            }),
        );
        prefs.set(Some(DSD_PCM_COMPONENT), "cutoff_hz", 42_000.into());
        assert!(dsd_pcm_fir(&prefs).is_err());
        prefs.set(Some(DSD_PCM_COMPONENT), "mode", "auto".into());
        assert_eq!(dsd_pcm_fir(&prefs).unwrap(), None);
    }

    #[cfg(feature = "gtk4")]
    #[test]
    fn fir_gui_save_is_typed_durable_and_rejects_invalid_value() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("preferences.json");
        let mut prefs = Preferences::default();
        prefs.set(Some("unrelated"), "keep", true.into());
        let setting = ddb_gtk4::files::PcmFirSetting {
            divisor: 16,
            cutoff_hz: 50_000,
            gain_db: 3.4,
        };
        save_dsd_pcm_fir(&mut prefs, Some(setting)).unwrap();
        assert!(save_dsd_pcm_fir(
            &mut prefs,
            Some(ddb_gtk4::files::PcmFirSetting {
                gain_db: 6.1,
                ..setting
            }),
        )
        .is_err());
        prefs.save(&path).unwrap();
        let read = Preferences::load(&path).unwrap();
        assert_eq!(read, prefs);
        assert_eq!(
            dsd_pcm_fir(&read).unwrap(),
            Some(ddb_dsd::PcmPlaybackOptions {
                divisor: 16,
                cutoff_hz: 50_000,
                gain_db: 3.4,
            })
        );
        save_dsd_pcm_fir(&mut prefs, None).unwrap();
        assert_eq!(dsd_pcm_fir(&prefs).unwrap(), None);
        assert_eq!(prefs.components["unrelated"]["keep"].as_bool(), Some(true));
    }
}

pub fn dither_mode(prefs: &Preferences) -> ddb_audio::DitherMode {
    use ddb_audio::DitherMode;
    match prefs
        .components
        .get("output")
        .and_then(|out| out.get("dither"))
        .and_then(|choice| choice.as_str())
    {
        Some("tpdf") => DitherMode::Tpdf,
        Some("noise_shaped") => DitherMode::NoiseShaped,
        _ => DitherMode::Off,
    }
}

#[cfg(test)]
mod dither_tests {
    use super::*;
    #[test]
    fn only_explicit_known_dither_choices_are_enabled() {
        let mut prefs = Preferences::default();
        assert_eq!(dither_mode(&prefs), ddb_audio::DitherMode::Off);
        prefs.set(Some("output"), "dither", "tpdf".into());
        assert_eq!(dither_mode(&prefs), ddb_audio::DitherMode::Tpdf);
        prefs.set(Some("output"), "dither", "noise_shaped".into());
        assert_eq!(dither_mode(&prefs), ddb_audio::DitherMode::NoiseShaped);
        prefs.set(Some("output"), "dither", "invalid".into());
        assert_eq!(dither_mode(&prefs), ddb_audio::DitherMode::Off);
    }
}

pub fn stop_after_policy(prefs: &Preferences) -> ddb_core::StopAfterPolicy {
    let once = |key| {
        prefs
            .core
            .get(key)
            .and_then(|v| v.as_bool())
            .unwrap_or(true)
    };
    ddb_core::StopAfterPolicy {
        track_once: once("stop_after_track_once"),
        queue_once: once("stop_after_queue_once"),
        album_once: once("stop_after_album_once"),
    }
}

#[cfg(feature = "medialib")]
pub fn library_enabled(prefs: &Preferences) -> bool {
    prefs
        .components
        .get("medialib")
        .and_then(|values| values.get("enabled"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReplayPreferences {
    source: ReplaySource,
    processing: Option<ddb_audio::ReplayGainProcessing>,
    protection: ddb_audio::ReplayGainProtection,
    preamp_db: f64,
    missing_preamp_db: f64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReplaySource {
    PlaybackOrder,
    Track,
    Album,
}

impl From<device_profiles::ReplayGainProfile> for ReplayPreferences {
    fn from(profile: device_profiles::ReplayGainProfile) -> Self {
        use ddb_audio::ReplayGainProcessing as OutputProcessing;
        use device_profiles::{ReplayGainProcessing, ReplayGainSource};
        Self {
            source: match profile.source {
                ReplayGainSource::PlaybackOrder => ReplaySource::PlaybackOrder,
                ReplayGainSource::Track => ReplaySource::Track,
                ReplayGainSource::Album => ReplaySource::Album,
            },
            processing: match profile.processing {
                ReplayGainProcessing::Disabled => None,
                ReplayGainProcessing::Gain => Some(OutputProcessing::Gain),
                ReplayGainProcessing::PreventClipping | ReplayGainProcessing::PreventClippingWithLimiter => {
                    Some(OutputProcessing::PreventClipping)
                }
                ReplayGainProcessing::GainAndPreventClipping | ReplayGainProcessing::GainAndPreventClippingWithLimiter => {
                    Some(OutputProcessing::GainAndPreventClipping)
                }
            },
            protection: if matches!(profile.processing,
                ReplayGainProcessing::PreventClippingWithLimiter
                    | ReplayGainProcessing::GainAndPreventClippingWithLimiter
            ) {
                ddb_audio::ReplayGainProtection::Limiter
            } else {
                ddb_audio::ReplayGainProtection::Peak
            },
            preamp_db: profile.preamp_db,
            missing_preamp_db: profile.missing_preamp_db,
        }
    }
}

impl ReplayPreferences {
    #[cfg(feature = "gtk4")]
    pub fn load(prefs: &Preferences) -> Self {
        let settings = prefs.components.get("replaygain");
        let name = |key| {
            settings
                .and_then(|settings| settings.get(key))
                .and_then(|v| v.as_str())
        };
        let db = |key| {
            settings
                .and_then(|settings| settings.get(key))
                .and_then(|v| v.as_f64())
                .filter(|v| v.is_finite())
                .unwrap_or(0.0)
                .clamp(-12.0, 12.0)
        };
        use ddb_audio::ReplayGainProcessing::*;
        Self {
            source: match name("source") {
                Some("track") => ReplaySource::Track,
                Some("album") => ReplaySource::Album,
                _ => ReplaySource::PlaybackOrder,
            },
            processing: match name("processing") {
                Some("gain") => Some(Gain),
                Some("prevent_clipping" | "prevent_clipping_with_limiter") => Some(PreventClipping),
                Some("gain_and_prevent_clipping" | "gain_and_prevent_clipping_with_limiter") => Some(GainAndPreventClipping),
                _ => None,
            },
            protection: if matches!(name("processing"),
                Some("prevent_clipping_with_limiter" | "gain_and_prevent_clipping_with_limiter")
            ) {
                ddb_audio::ReplayGainProtection::Limiter
            } else {
                ddb_audio::ReplayGainProtection::Peak
            },
            preamp_db: db("preamp_db"),
            missing_preamp_db: db("missing_preamp_db"),
        }
    }

    pub fn protection(self) -> ddb_audio::ReplayGainProtection {
        self.protection
    }

    pub fn for_plan(self, shuffle: ShuffleMode, limiter_active: bool) -> Option<ddb_audio::ReplayGain> {
        use ddb_audio::ReplayGainProcessing::*;
        let mut settings = self.for_playback(shuffle)?;
        if limiter_active && self.protection() == ddb_audio::ReplayGainProtection::Limiter {
            settings.processing = match settings.processing {
                PreventClipping => return None,
                GainAndPreventClipping | Gain => Gain,
            };
        }
        Some(settings)
    }

    pub fn for_playback(self, shuffle: ShuffleMode) -> Option<ddb_audio::ReplayGain> {
        use ddb_audio::ReplayGainMode as Mode;
        Some(ddb_audio::ReplayGain {
            mode: match self.source {
                ReplaySource::Track => Mode::Track,
                ReplaySource::Album => Mode::Album,
                ReplaySource::PlaybackOrder
                    if matches!(shuffle, ShuffleMode::None | ShuffleMode::Albums) =>
                {
                    Mode::Album
                }
                ReplaySource::PlaybackOrder => Mode::Track,
            },
            processing: self.processing?,
            preamp_db: self.preamp_db,
            missing_preamp_db: self.missing_preamp_db,
        })
    }
}

fn requested_audio(
    selection: Option<Output>,
    device: Option<&str>,
    prefs: &Preferences,
) -> io::Result<(Output, PlaybackOptions)> {
    let backend = output_kind(selection.or(configured_output(prefs)))?;
    let bound_to = prefs
        .components
        .get("output")
        .and_then(|values| values.get("device_backend"))
        .and_then(|value| value.as_str())
        .and_then(parse_backend)
        .or(configured_output(prefs));
    let mut options = if bound_to.is_some_and(|value| value != backend) {
        PlaybackOptions::default()
    } else {
        saved_options(prefs)
    };
    if let Some(device) = device {
        options.device = Some(device.to_owned());
    }
    Ok((backend, options))
}

fn profile_audio(
    backend: Output,
    mut options: PlaybackOptions,
    prefs: &Preferences,
) -> io::Result<(PlaybackOptions, ResolvedProfile)> {
    let profile_backend = match backend {
        Output::PipeWire => OutputBackend::PipeWire,
        Output::Alsa => OutputBackend::Alsa,
        Output::Null => OutputBackend::Null,
    };
    let profile = DeviceProfiles::from_preferences(prefs)?
        .resolve(profile_backend, options.device.as_deref(), prefs)
        .map_err(io::Error::other)?;
    options.dsd_mode = match profile.profile().dsd_mode {
        DsdOutputMode::Auto | DsdOutputMode::Pcm => DsdMode::Auto,
        DsdOutputMode::Native => DsdMode::Native,
        DsdOutputMode::Dop => DsdMode::Dop,
    };
    validate_dsd_choice(
        backend,
        options.dsd_mode,
        options.device.as_deref(),
        profile.dop_allowed(),
    )?;
    Ok((options, profile))
}

#[cfg(test)]
pub(crate) fn audio_setup(
    selection: Option<Output>,
    device: Option<&str>,
    prefs: &Preferences,
) -> io::Result<(Output, PlaybackOptions, ResolvedProfile)> {
    let (backend, options) = requested_audio(selection, device, prefs)?;
    let (options, profile) = profile_audio(backend, options, prefs)?;
    Ok((backend, options, profile))
}

/// Move the selected legacy mode to the resolved node, not the DoP grant.
/// The latter already has to name the exact PipeWire sink independently.
#[cfg(feature = "pipewire")]
fn alias_profile(prefs: &Preferences, requested: &str, node: &str) -> Preferences {
    let mut effective = prefs.clone();
    if saved_options(prefs).device.as_deref() == Some(requested) {
        effective.set(Some("output"), "device", node.into());
    }
    effective
}

pub(crate) fn runtime_audio_setup(
    selection: Option<Output>,
    device: Option<&str>,
    prefs: &Preferences,
) -> io::Result<(Output, PlaybackOptions, ResolvedProfile, OutputBinding)> {
    let (backend, options) = requested_audio(selection, device, prefs)?;
    #[cfg(feature = "pipewire")]
    let mut options = options;
    let binding = OutputBinding::resolve(backend, options.device.as_deref());
    #[cfg(feature = "pipewire")]
    let mut binding = binding;
    #[cfg(feature = "pipewire")]
    {
        let named = options.device.as_deref().zip(binding.node_name());
        let effective = named.map(|(requested, node)| alias_profile(prefs, requested, node));
        let wanted_raw = named
            .filter(|(requested, _)| saved_options(prefs).device.as_deref() == Some(*requested))
            .and_then(|_| {
                matches!(options.dsd_mode, DsdMode::Native | DsdMode::Dop)
                    .then_some(options.dsd_mode)
            });
        if let Some(node) = binding.node_name() {
            options.device = Some(node.to_owned());
        }
        if binding.is_alias() {
            let (resolved_options, profile) = match profile_audio(
                backend,
                options.clone(),
                effective.as_ref().unwrap_or(prefs),
            ) {
                Ok((mut resolved, profile)) => {
                    if let Some(mode) = wanted_raw.filter(|mode| *mode != resolved.dsd_mode) {
                        if binding.node_name().is_some() {
                            binding.refuse("The named PipeWire profile conflicts with the explicit DSD mode for this ALSA ID");
                        }
                        resolved.dsd_mode = mode;
                    }
                    (resolved, profile)
                }
                Err(reason) => {
                    if binding.node_name().is_some() {
                        binding.refuse(&reason.to_string());
                    }
                    // Keep the GUI available for fixing an unavailable
                    // route or an unconfirmed DoP setting. This profile is
                    // inert: the rejected binding cannot open any output.
                    let profile = profile_audio(
                        backend,
                        PlaybackOptions::default(),
                        &Preferences::default(),
                    )?
                    .1;
                    (options, profile)
                }
            };
            return Ok((backend, resolved_options, profile, binding));
        }
    }
    let (options, profile) = profile_audio(backend, options, prefs)?;
    Ok((backend, options, profile, binding))
}

#[cfg(feature = "gtk4")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DspApplyEffect {
    ApplyAfterStop,
    CurrentUnchanged,
    StoredOnly,
}

#[cfg(feature = "gtk4")]
mod gtk_settings {
    use super::*;
    use crate::output_handoff::OutputHandoff;
    use ddb_core::{device_profiles::DeviceKey, Control, PlaybackStatus, Player};
    use ddb_gtk4::files::OutputApplyStatus;
    use ddb_gtk4::files::{
        AppearanceSettings, AudioBackend, Bs2bSetting, DeviceChoice, DitherSetting, DsdSetting,
        DspSettings, PcmRateSetting, PlaylistDensity, PreferencesSnapshot, PreferencesValues,
        ReplayGainProcessingSetting, ReplayGainSourceSetting,
    };
    use ddb_gtk4::files::{
        DspPresetInfo, DspRackSetting, DspRackStage, PcmPrecisionOverride, PcmPrecisionSetting,
        UiAccentColor, UiChromeSettings, UiColorScheme, UiThemePalette,
    };
    use ddb_gtk4::hotkeys::{self, HotkeyBinding, HotkeysSnapshot};
    use ddb_gtk4::window_title::{TitleFormats, WindowTitleMode};
    #[cfg(feature = "alsa")]
    use std::path::Path;
    use std::path::PathBuf;

    fn dsp_rack_model(prefs: &Preferences) -> DspRackSetting {
        use crate::dsp_settings::{Rack, RackStage};
        match Rack::load(prefs) {
            Ok(None) => DspRackSetting::Automatic,
            Ok(Some(rack)) => DspRackSetting::Custom(
                rack.stages()
                    .iter()
                    .map(|stage| match stage {
                        RackStage::GraphicEq => DspRackStage::GraphicEq,
                        RackStage::ParametricEq => DspRackStage::ParametricEq,
                        RackStage::Fir => DspRackStage::Fir,
                        RackStage::Bs2b => DspRackStage::Bs2b,
                    })
                    .collect(),
            ),
            Err(error) => DspRackSetting::Invalid(error.to_string()),
        }
    }

    fn store_dsp_rack(
        prefs: &mut Preferences,
        choice: &DspRackSetting,
        previous_wav: Option<&std::path::Path>,
        selected_wav: Option<&std::path::Path>,
    ) -> io::Result<()> {
        use crate::dsp_settings::{Rack, RackStage};
        let original = dsp_rack_model(prefs);
        let draft = match choice {
            DspRackSetting::Automatic => None,
            DspRackSetting::Invalid(_) if *choice == original => return Ok(()),
            DspRackSetting::Invalid(_) => {
                return Err(error("Replace or reset the invalid saved DSP chain"));
            }
            DspRackSetting::Custom(stages) => Some(Rack::new(
                stages
                    .iter()
                    .map(|stage| match stage {
                        DspRackStage::GraphicEq => RackStage::GraphicEq,
                        DspRackStage::ParametricEq => RackStage::ParametricEq,
                        DspRackStage::Fir => RackStage::Fir,
                        DspRackStage::Bs2b => RackStage::Bs2b,
                    })
                    .collect(),
            )?),
        };
        if draft
            .as_ref()
            .is_some_and(|rack| rack.stages().contains(&RackStage::Fir))
            && (*choice != original || previous_wav != selected_wav)
        {
            let wav = selected_wav.ok_or_else(|| {
                error("Select a valid local WAV impulse, or remove FIR from the DSP chain")
            })?;
            // The caller checks a newly chosen WAV as part of the existing
            // FIR preferences. Validate unchanged payload when adding FIR.
            if selected_wav == previous_wav {
                crate::dsp_settings::parse_impulse(wav)?;
            }
        }
        Rack::store(prefs, draft.as_ref());
        Ok(())
    }

    fn pcm_precision_model(policy: PcmPrecisionPolicy) -> PcmPrecisionSetting {
        PcmPrecisionSetting {
            widen_8_to_16: policy.widen_8_to_16,
            widen_16_to_24: policy.widen_16_to_24,
            override_precision: policy.override_precision.map(|value| match value {
                PcmPrecision::S16 => PcmPrecisionOverride::S16,
                PcmPrecision::S24 => PcmPrecisionOverride::S24,
                PcmPrecision::S32 => PcmPrecisionOverride::S32,
            }),
        }
    }

    fn configured_pcm_precision(values: PcmPrecisionSetting) -> PcmPrecisionPolicy {
        PcmPrecisionPolicy {
            widen_8_to_16: values.widen_8_to_16,
            widen_16_to_24: values.widen_16_to_24,
            override_precision: values.override_precision.map(|value| match value {
                PcmPrecisionOverride::S16 => PcmPrecision::S16,
                PcmPrecisionOverride::S24 => PcmPrecision::S24,
                PcmPrecisionOverride::S32 => PcmPrecision::S32,
            }),
        }
    }

    fn pcm_rate_model(policy: PcmRatePolicy) -> PcmRateSetting {
        match policy {
            PcmRatePolicy::Original => PcmRateSetting::Original,
            PcmRatePolicy::Fixed(rate) => PcmRateSetting::Fixed(rate),
            PcmRatePolicy::Family {
                fallback_hz,
                hz_44100_family,
                hz_48000_family,
            } => PcmRateSetting::Family {
                fallback_hz,
                hz_44100_family,
                hz_48000_family,
            },
        }
    }

    fn configured_pcm_rate(values: PcmRateSetting) -> PcmRatePolicy {
        match values {
            PcmRateSetting::Original => PcmRatePolicy::Original,
            PcmRateSetting::Fixed(rate) => PcmRatePolicy::Fixed(rate),
            PcmRateSetting::Family {
                fallback_hz,
                hz_44100_family,
                hz_48000_family,
            } => PcmRatePolicy::Family {
                fallback_hz,
                hz_44100_family,
                hz_48000_family,
            },
        }
    }

    pub fn shortcut_settings(prefs: &Preferences) -> HotkeysSnapshot {
        let value = prefs
            .components
            .get("hotkeys")
            .and_then(|values| values.get("local_bindings"));
        let mut snapshot = HotkeysSnapshot {
            bindings: hotkeys::defaults(),
            warning: None,
        };
        if let Some(value) = value {
            match hotkeys::decode(value) {
                Ok(bindings) => snapshot.bindings = bindings,
                Err(reason) => {
                    snapshot.warning = Some(format!(
                    "Saved local shortcuts are invalid. Using defaults until you Apply: {reason}"
                ))
                }
            }
        }
        snapshot
    }

    const SELECTION_PALETTE: &str = "selection_palette";

    fn selection_palette(prefs: &Preferences) -> ddb_gtk4::files::PlaylistSelectionPalette {
        use ddb_gtk4::files::PlaylistSelectionPalette as Palette;
        let Some(saved) = prefs
            .components
            .get("appearance")
            .and_then(|values| values.get(SELECTION_PALETTE))
        else {
            return Palette::ThemeDefault;
        };
        let Some(pair) = saved.as_array().filter(|pair| pair.len() == 2) else {
            return Palette::InvalidSaved;
        };
        let (Some(foreground), Some(background)) = (pair[0].as_str(), pair[1].as_str()) else {
            return Palette::InvalidSaved;
        };
        match Palette::parse_pair(foreground, background) {
            Ok(value @ Palette::Custom(_)) => value,
            _ => Palette::InvalidSaved,
        }
    }

    fn store_selection_palette(
        prefs: &mut Preferences,
        value: ddb_gtk4::files::PlaylistSelectionPalette,
    ) -> io::Result<()> {
        use ddb_gtk4::files::PlaylistSelectionPalette as Palette;
        match value {
            Palette::ThemeDefault => {
                if let Some(settings) = prefs.components.get_mut("appearance") {
                    settings.remove(SELECTION_PALETTE);
                }
            }
            Palette::InvalidSaved if selection_palette(prefs) == Palette::InvalidSaved => {}
            Palette::InvalidSaved => return Err(error("Reload changed playlist colors")),
            Palette::Custom(colors) => prefs.set(
                Some("appearance"),
                SELECTION_PALETTE,
                vec![
                    colors.foreground().canonical_hex(),
                    colors.background().canonical_hex(),
                ]
                .into(),
            ),
        }
        Ok(())
    }

    const ROW_PALETTE: &str = "row_palette";

    fn row_palette(prefs: &Preferences) -> ddb_gtk4::files::PlaylistRowsPalette {
        use ddb_gtk4::files::PlaylistRowsPalette as Palette;
        let Some(saved) = prefs
            .components
            .get("appearance")
            .and_then(|values| values.get(ROW_PALETTE))
        else {
            return Palette::ThemeDefault;
        };
        let Some(group) = saved.as_array().filter(|items| items.len() == 4) else {
            return Palette::InvalidSaved;
        };
        let values = [
            group[0].as_str(),
            group[1].as_str(),
            group[2].as_str(),
            group[3].as_str(),
        ];
        let [Some(even), Some(odd), Some(text), Some(playing)] = values else {
            return Palette::InvalidSaved;
        };
        match Palette::parse_group(even, odd, text, playing) {
            Ok(value @ Palette::Custom(_)) => value,
            _ => Palette::InvalidSaved,
        }
    }

    fn store_row_palette(
        prefs: &mut Preferences,
        value: ddb_gtk4::files::PlaylistRowsPalette,
    ) -> io::Result<()> {
        use ddb_gtk4::files::PlaylistRowsPalette as Palette;
        match value {
            Palette::ThemeDefault => {
                if let Some(settings) = prefs.components.get_mut("appearance") {
                    settings.remove(ROW_PALETTE);
                }
            }
            Palette::InvalidSaved if row_palette(prefs) == Palette::InvalidSaved => {}
            Palette::InvalidSaved => return Err(error("Reload changed playlist row colors")),
            Palette::Custom(colors) => prefs.set(
                Some("appearance"),
                ROW_PALETTE,
                vec![
                    colors.even_background().canonical_hex(),
                    colors.odd_background().canonical_hex(),
                    colors.foreground().canonical_hex(),
                    colors
                        .playing_foreground()
                        .map(|color| color.canonical_hex())
                        .unwrap_or_default(),
                ]
                .into(),
            ),
        }
        Ok(())
    }

    const BAR_PALETTE: &str = "bar_palette";

    fn bar_palette(prefs: &Preferences) -> ddb_gtk4::files::PlaybackBarsPalette {
        use ddb_gtk4::files::PlaybackBarsPalette as Palette;
        let Some(saved) = prefs
            .components
            .get("appearance")
            .and_then(|values| values.get(BAR_PALETTE))
        else {
            return Palette::ThemeDefault;
        };
        let Some(pair) = saved.as_array().filter(|pair| pair.len() == 2) else {
            return Palette::InvalidSaved;
        };
        let (Some(foreground), Some(background)) = (pair[0].as_str(), pair[1].as_str()) else {
            return Palette::InvalidSaved;
        };
        match Palette::parse_pair(foreground, background) {
            Ok(value @ Palette::Custom(_)) => value,
            _ => Palette::InvalidSaved,
        }
    }

    fn store_bar_palette(
        prefs: &mut Preferences,
        value: ddb_gtk4::files::PlaybackBarsPalette,
    ) -> io::Result<()> {
        use ddb_gtk4::files::PlaybackBarsPalette as Palette;
        match value {
            Palette::ThemeDefault => {
                if let Some(settings) = prefs.components.get_mut("appearance") {
                    settings.remove(BAR_PALETTE);
                }
            }
            Palette::InvalidSaved if bar_palette(prefs) == Palette::InvalidSaved => {}
            Palette::InvalidSaved => {
                return Err(error("Reload changed seek and volume bar colors"))
            }
            Palette::Custom(colors) => prefs.set(
                Some("appearance"),
                BAR_PALETTE,
                vec![
                    colors.foreground().canonical_hex(),
                    colors.background().canonical_hex(),
                ]
                .into(),
            ),
        }
        Ok(())
    }

    const VISUALIZATION_PALETTE: &str = "visualization_palette";

    fn visualization_palette(prefs: &Preferences) -> ddb_gtk4::files::VisualizationPalette {
        use ddb_gtk4::files::{VisualizationColor as Color, VisualizationPalette as Palette};
        let Some(value) = prefs
            .components
            .get("appearance")
            .and_then(|values| values.get(VISUALIZATION_PALETTE))
        else {
            return Palette {
                base: Color::ThemeDefault,
                background: Color::ThemeDefault,
            };
        };
        let Some(pair) = value.as_array().filter(|pair| pair.len() == 2) else {
            return Palette {
                base: Color::InvalidSaved,
                background: Color::InvalidSaved,
            };
        };
        match (pair[0].as_str(), pair[1].as_str()) {
            (Some(base), Some(background)) => Palette::parse_saved(base, background),
            (base, background) => Palette {
                base: base.map_or(Color::InvalidSaved, Color::parse_saved),
                background: background.map_or(Color::InvalidSaved, Color::parse_saved),
            },
        }
    }

    fn store_visualization_palette(
        prefs: &mut Preferences,
        desired: ddb_gtk4::files::VisualizationPalette,
    ) -> io::Result<()> {
        use ddb_gtk4::files::VisualizationColor as Color;
        let previous = visualization_palette(prefs);
        if previous == desired {
            return Ok(()); // keep any malformed raw settings until deliberate repair
        }
        desired.validate().map_err(io::Error::other)?;
        if desired.base == Color::ThemeDefault && desired.background == Color::ThemeDefault {
            if let Some(appearance) = prefs.components.get_mut("appearance") {
                appearance.remove(VISUALIZATION_PALETTE);
            }
            return Ok(());
        }
        let original = prefs
            .components
            .get("appearance")
            .and_then(|values| values.get(VISUALIZATION_PALETTE));
        let pair = original
            .and_then(serde_json::Value::as_array)
            .filter(|pair| pair.len() == 2);
        let encode = |index: usize, before, color| -> io::Result<serde_json::Value> {
            match color {
                Color::ThemeDefault => Ok("".into()),
                Color::Custom(color) => Ok(color.canonical_hex().into()),
                Color::InvalidSaved if before == Color::InvalidSaved => {
                    let raw = pair
                        .and_then(|pair| pair.get(index))
                        .or(original)
                        .ok_or_else(|| error("Reload changed visualization colors"))?;
                    // Keep a malformed counterpart. A formerly contrast-invalid
                    // text must not become active simply because the other changed.
                    Ok(if raw.as_str().is_some() || pair.is_none() {
                        serde_json::json!({ "ignored_previous_color": raw })
                    } else {
                        raw.clone()
                    })
                }
                Color::InvalidSaved => Err(error("Reload changed visualization colors")),
            }
        };
        let colors = vec![
            encode(0, previous.base, desired.base)?,
            encode(1, previous.background, desired.background)?,
        ];
        prefs.set(Some("appearance"), VISUALIZATION_PALETTE, colors.into());
        Ok(())
    }

    const TAB_PALETTE: &str = "tab_palette";

    fn tab_palette(prefs: &Preferences) -> ddb_gtk4::files::PlaylistTabsPalette {
        use ddb_gtk4::files::PlaylistTabsPalette as Palette;
        let Some(saved) = prefs
            .components
            .get("appearance")
            .and_then(|values| values.get(TAB_PALETTE))
        else {
            return Palette::ThemeDefault;
        };
        let Some(group) = saved.as_array().filter(|values| values.len() == 5) else {
            return Palette::InvalidSaved;
        };
        let [Some(bg), Some(selected_bg), Some(fg), Some(selected_fg), Some(playing_fg)] = [
            group[0].as_str(),
            group[1].as_str(),
            group[2].as_str(),
            group[3].as_str(),
            group[4].as_str(),
        ] else {
            return Palette::InvalidSaved;
        };
        match Palette::parse_group(bg, selected_bg, fg, selected_fg, playing_fg) {
            Ok(palette @ Palette::Custom(_)) => palette,
            _ => Palette::InvalidSaved,
        }
    }

    fn store_tab_palette(
        prefs: &mut Preferences,
        palette: ddb_gtk4::files::PlaylistTabsPalette,
    ) -> io::Result<()> {
        use ddb_gtk4::files::PlaylistTabsPalette as Palette;
        match palette {
            Palette::ThemeDefault => {
                if let Some(appearance) = prefs.components.get_mut("appearance") {
                    appearance.remove(TAB_PALETTE);
                }
            }
            Palette::InvalidSaved if tab_palette(prefs) == Palette::InvalidSaved => {}
            Palette::InvalidSaved => return Err(error("Reload changed playlist tab colors")),
            Palette::Custom(colors) => prefs.set(
                Some("appearance"),
                TAB_PALETTE,
                vec![
                    colors.background().canonical_hex(),
                    colors.selected_background().canonical_hex(),
                    colors.foreground().canonical_hex(),
                    colors.selected_foreground().canonical_hex(),
                    colors
                        .playing_foreground()
                        .map(|value| value.canonical_hex())
                        .unwrap_or_default(),
                ]
                .into(),
            ),
        }
        Ok(())
    }

    const PLAYLIST_DETAIL_PALETTE: &str = "playlist_detail_palette";

    fn playlist_detail_palette(prefs: &Preferences) -> ddb_gtk4::files::PlaylistDetailPalette {
        use ddb_gtk4::files::{PlaylistDetailColor as Color, PlaylistDetailPalette as Palette};
        let Some(raw) = prefs
            .components
            .get("appearance")
            .and_then(|values| values.get(PLAYLIST_DETAIL_PALETTE))
        else {
            return Palette::default();
        };
        let read = |index: usize| {
            raw.as_array()
                .filter(|values| values.len() == 3)
                .and_then(|values| values[index].as_str())
                .map_or(Color::InvalidSaved, Color::parse_saved)
        };
        Palette {
            group_text: read(0),
            column_text: read(1),
            cursor: read(2),
        }
    }

    fn store_playlist_detail_palette(
        prefs: &mut Preferences,
        palette: ddb_gtk4::files::PlaylistDetailPalette,
    ) -> io::Result<()> {
        use ddb_gtk4::files::{PlaylistDetailColor as Color, PlaylistDetailPalette as Palette};
        let previous = playlist_detail_palette(prefs);
        if previous == palette {
            return Ok(());
        }
        if palette == Palette::default() {
            if let Some(appearance) = prefs.components.get_mut("appearance") {
                appearance.remove(PLAYLIST_DETAIL_PALETTE);
            }
            return Ok(());
        }
        let raw = prefs
            .components
            .get("appearance")
            .and_then(|values| values.get(PLAYLIST_DETAIL_PALETTE));
        let fields = raw
            .and_then(serde_json::Value::as_array)
            .filter(|values| values.len() == 3);
        let encode = |index: usize, prior, wanted| -> io::Result<serde_json::Value> {
            match wanted {
                Color::ThemeDefault => Ok("".into()),
                Color::Custom(value) => {
                    let text = value.canonical_hex();
                    if Color::parse_saved(&text) != wanted {
                        return Err(error("Use opaque playlist text and cursor colors"));
                    }
                    Ok(text.into())
                }
                Color::InvalidSaved if prior == Color::InvalidSaved => {
                    if let Some(fields) = fields {
                        Ok(fields[index].clone())
                    } else if let Some(raw) = raw {
                        Ok(serde_json::json!({ "ignored_previous_color": raw }))
                    } else {
                        Err(error("Reload changed playlist detail colors"))
                    }
                }
                Color::InvalidSaved => Err(error("Reload changed playlist detail colors")),
            }
        };
        let settings = vec![
            encode(0, previous.group_text, palette.group_text)?,
            encode(1, previous.column_text, palette.column_text)?,
            encode(2, previous.cursor, palette.cursor)?,
        ];
        prefs.set(Some("appearance"), PLAYLIST_DETAIL_PALETTE, settings.into());
        Ok(())
    }

    pub fn appearance_settings(prefs: &Preferences) -> AppearanceSettings {
        let settings = prefs.components.get("appearance");
        let playlist_density = settings
            .and_then(|values| values.get("playlist_density"))
            .and_then(|value| value.as_str());
        let alternating_rows = settings
            .and_then(|values| values.get("alternating_rows"))
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        AppearanceSettings {
            playlist_density: match playlist_density {
                Some("compact") => PlaylistDensity::Compact,
                Some("relaxed") => PlaylistDensity::Relaxed,
                _ => PlaylistDensity::Normal,
            },
            alternating_rows,
            selection_palette: selection_palette(prefs),
            row_palette: row_palette(prefs),
            bar_palette: bar_palette(prefs),
            visualization_palette: visualization_palette(prefs),
            tab_palette: tab_palette(prefs),
            playlist_detail_palette: playlist_detail_palette(prefs),
        }
    }

    fn dsp_settings_snapshot(prefs: &Preferences) -> DspSettings {
        let dsp = crate::dsp_settings::Settings::load(prefs);
        DspSettings {
            bs2b: match dsp.bs2b {
                None => Bs2bSetting::Off,
                Some(ddb_audio::Bs2bPreset::Default) => Bs2bSetting::Default,
                Some(ddb_audio::Bs2bPreset::ChuMoy) => Bs2bSetting::ChuMoy,
                Some(ddb_audio::Bs2bPreset::JanMeier) => Bs2bSetting::JanMeier,
            },
            fir_wav: dsp.fir_wav,
            rack: dsp_rack_model(prefs),
            dither: match dither_mode(prefs) {
                ddb_audio::DitherMode::Off => DitherSetting::Off,
                ddb_audio::DitherMode::Tpdf => DitherSetting::Tpdf,
                ddb_audio::DitherMode::NoiseShaped => DitherSetting::NoiseShaped,
            },
        }
    }

    fn dsp_preset_rows(catalog: &crate::dsp_settings::named::Catalog) -> Vec<DspPresetInfo> {
        catalog
            .entries()
            .iter()
            .map(|preset| DspPresetInfo {
                name: preset.name.clone(),
                generation: preset.generation,
            })
            .collect()
    }

    pub(crate) enum SavedRack {
        NotChanged,
        ClearPending,
        RestartRequired,
        Eligible(crate::dsp_live::Replacement),
    }

    pub(crate) struct SavedPreferences {
        pub rack: SavedRack,
        pub effects: SaveEffects,
    }

    #[cfg(feature = "medialib")]
    pub(crate) struct SavedLibraryConfiguration {
        pub(crate) enabled: bool,
        pub(crate) activation_changed: bool,
        pub(crate) roots: Vec<PathBuf>,
        pub(crate) follow_links: bool,
    }

    #[derive(Default)]
    pub(crate) struct SaveEffects {
        immediate: Vec<&'static str>,
        pub(crate) bookmark_policy_changed: bool,
        pub(crate) bookmark_policy: Option<crate::bookmarks::PolicyApply>,
        #[cfg(feature = "notifications")]
        pub(crate) notification_policy_changed: bool,
        incoming: bool,
        #[cfg(feature = "medialib")]
        pub(crate) library_configuration: Option<SavedLibraryConfiguration>,
        #[cfg(feature = "medialib")]
        pub(crate) library_refresh_notice: Option<String>,
        #[cfg(feature = "medialib")]
        library_startup_scan_changed: bool,
        next_network_open: bool,
        resume: bool,
        next_widening: bool,
        next_pcm_format: bool,
        replaygain_note: Option<&'static str>,
        dither_note: Option<&'static str>,
        pcm_format_unavailable: bool,
        #[cfg(feature = "dsd")]
        next_dsd_fir: bool,
        #[cfg(feature = "dsd")]
        dsd_fir_unavailable: bool,
        forced_depth: bool,
        output_offered: bool,
        output_offer_unavailable: bool,
        restart: Vec<&'static str>,
    }

    impl SaveEffects {
        pub(crate) fn footer(&self, dsp: Option<&str>) -> String {
            let mut text = String::from("Saved.");
            let mut append = |sentence: &str| {
                text.push(' ');
                text.push_str(sentence);
            };
            if let Some(dsp) = dsp {
                append(dsp);
            }
            if !self.immediate.is_empty() {
                append(&format!("Applied now: {}.", self.immediate.join(", ")));
            }
            if self.incoming {
                append("Incoming files settings apply to future opens.");
            }
            #[cfg(feature = "medialib")]
            {
                if let Some(notice) = &self.library_refresh_notice {
                    append(notice);
                }
                if self.library_startup_scan_changed {
                    append("The automatic startup scan preference is saved for a future launch.");
                }
            }
            if self.next_network_open {
                append("Network settings apply to the next newly opened media source. Existing streams are unchanged.");
            }
            #[cfg(feature = "notifications")]
            if self.notification_policy_changed {
                append("Notification settings apply to upcoming tracks when the desktop service is available.");
            }
            if self.next_widening {
                append("PCM widening will apply to the next eligible new PCM stream. The current stream is unchanged.");
            }
            if self.next_pcm_format {
                append("Sample rate and bit depth apply to the next eligible new PCM stream. The current stream is unchanged.");
            }
            if self.pcm_format_unavailable {
                append("The PCM format was saved, but cannot be applied to the selected output in this session.");
            }
            #[cfg(feature = "dsd")]
            {
                if self.next_dsd_fir {
                    append("DSD-to-PCM filter settings apply to the next eligible new DSD-to-PCM stream. The current stream is unchanged.");
                }
                if self.dsd_fir_unavailable {
                    append("The DSD-to-PCM filter was saved, but cannot be applied to the selected output in this session.");
                }
            }
            if self.forced_depth {
                append("A forced PCM bit depth takes precedence over widening.");
            }
            if self.output_offered {
                append("Stop playback if needed, then use Apply Saved Output in Sound. Saving does not switch the running output.");
            }
            if self.output_offer_unavailable {
                append("The output settings were saved, but Apply Saved Output is unavailable. The running output was not switched.");
            }
            if let Some(note) = self.replaygain_note {
                append(note);
            }
            if let Some(note) = self.dither_note {
                append(note);
            }
            use crate::bookmarks::PolicyApply;
            match self.bookmark_policy {
                Some(PolicyApply::Disabled) => {
                    append("Automatic bookmarks are off. Existing bookmarks are kept.");
                }
                Some(PolicyApply::NextEligible) => {
                    append(
                        "Automatic bookmarks will use these settings on the next eligible track.",
                    );
                }
                Some(PolicyApply::Unavailable) => {
                    append("Automatic bookmark settings were saved, but bookmark storage is unavailable.");
                }
                Some(PolicyApply::Unchanged) | None => {}
            }
            if self.resume {
                append("Resume settings apply on the next launch.");
            }
            if !self.restart.is_empty() {
                append(&format!(
                    "Restart the player to apply: {}.",
                    self.restart.join(", ")
                ));
            }
            text
        }
    }

    type LiveFields = std::collections::BTreeMap<String, serde_json::Value>;

    /// A semantic comparison key, not a new source of playback settings or
    /// authorization to reopen/resolve a device. The running owner keeps its
    /// actual pinned route; aliases, device names and grants stay literal.
    #[derive(Clone, Debug, PartialEq)]
    struct LiveContext {
        backend: Output,
        backend_choice: Option<Output>,
        device_backend: Output,
        device: Option<String>,
        dsd: DsdMode,
        legacy_dop_grant: Option<String>,
        dither: ddb_audio::DitherMode,
        replaygain: ReplayPreferences,
        profiles: DeviceProfiles,
        pcm_rate: PcmRatePolicy,
        pcm_precision: PcmPrecisionPolicy,
        #[cfg(feature = "dsd")]
        dsd_to_pcm: Option<ddb_dsd::PcmPlaybackOptions>,
        // Compare unmodelled/inactive values exactly. Reading a new or
        // dormant field as "the same default" could mask a context change.
        other: [LiveFields; 6],
    }

    impl LiveContext {
        fn for_current_profile(&self, backend: Output, device: Option<&str>) -> Self {
            let mut result = self.clone();
            let kind = match backend {
                Output::PipeWire => OutputBackend::PipeWire,
                Output::Alsa => OutputBackend::Alsa,
                Output::Null => return result,
            };
            if self.backend != backend
                || self.device_backend != backend
                || self.device.as_deref() != device
                || self.dsd != DsdMode::Auto
            {
                return result;
            }
            let Some(key) = device.and_then(|id| DeviceKey::new(kind, id).ok()) else {
                return result;
            };
            let mut scoped = DeviceProfiles::default();
            if let Some(profile) = self.profiles.get(&key) {
                if scoped.set_profile(key.clone(), profile.clone()).is_err()
                    || scoped
                        .set_dop_confirmed(&key, self.profiles.dop_confirmed(&key))
                        .is_err()
                {
                    return result;
                }
            }
            // An inactive device's independently saved profile cannot affect
            // this exact ordinary owner; grants on the active key stay exact.
            result.profiles = scoped;
            result
        }

        fn without_widening(&self) -> Self {
            let mut copy = self.clone();
            copy.pcm_precision.widen_8_to_16 = false;
            copy.pcm_precision.widen_16_to_24 = false;
            copy
        }

        fn without_pcm_format(&self) -> Self {
            let mut copy = self.clone();
            copy.pcm_rate = PcmRatePolicy::Original;
            copy.pcm_precision = PcmPrecisionPolicy::default();
            // Only the controls comprising the validated ordinary PCM
            // request are ignored for the route compatibility comparison.
            copy.other[4].retain(|name, _| {
                !matches!(
                    name.as_str(),
                    "fixed_hz" | "fallback_hz" | "hz_44100_family" | "hz_48000_family"
                )
            });
            copy
        }

        #[cfg(feature = "dsd")]
        fn without_dsd_fir(mut self) -> Self {
            self.dsd_to_pcm = None;
            self.other[3].retain(|name, _| {
                !matches!(name.as_str(), "mode" | "divisor" | "cutoff_hz" | "gain_db")
            });
            self
        }
    }

    fn live_context(prefs: &Preferences) -> io::Result<LiveContext> {
        let field = |component, name| prefs.components.get(component).and_then(|m| m.get(name));
        let text = |component, name| {
            field(component, name)
                .map(|value| {
                    value.as_str().ok_or_else(|| {
                        error(format!("Invalid live audio setting {component}.{name}"))
                    })
                })
                .transpose()
        };
        let backend_choice = match text("output", "backend")? {
            None | Some("auto") => None,
            Some(name) => Some(parse_backend(name).ok_or_else(|| error("Unknown audio backend"))?),
        };
        let backend = output_kind(backend_choice)?;
        let device_backend = match text("output", "device_backend")? {
            None => backend,
            Some(name) => {
                parse_backend(name).ok_or_else(|| error("Unknown bound audio backend"))?
            }
        };
        // Wrong JSON types may be tolerated by saved_options to open Sound
        // preferences, but they cannot establish live edit authority.
        let _ = text("output", "device")?;
        let options = saved_options(prefs);
        if options.device.as_deref().is_some_and(|name| {
            name.len() > 255 || name.trim() != name || name.chars().any(char::is_control)
        }) {
            return Err(error("Invalid saved output device identifier"));
        }
        let legacy_dop_grant = text("output", "pipewire_dop_device")?.filter(|id| !id.is_empty());
        if legacy_dop_grant.is_some_and(|id| !named_pipewire_sink(id) || id.starts_with("hw:")) {
            return Err(error("Invalid saved canonical PipeWire DoP grant"));
        }
        // The runtime's tolerant defaults are suitable for opening the
        // settings editor, not for admitting a live update against bad data.
        for (component, name, accepted) in [
            ("output", "dsd_mode", &["auto", "native", "dop"][..]),
            ("output", "dither", &["off", "tpdf", "noise_shaped"][..]),
            (
                "replaygain",
                "source",
                &["playback_order", "track", "album"][..],
            ),
            (
                "replaygain",
                "processing",
                &[
                    "none",
                    "gain",
                    "prevent_clipping",
                    "gain_and_prevent_clipping",
                ][..],
            ),
        ] {
            if text(component, name)?.is_some_and(|choice| !accepted.contains(&choice)) {
                return Err(error(format!(
                    "Unknown live audio setting {component}.{name}"
                )));
            }
        }
        for name in ["preamp_db", "missing_preamp_db"] {
            if field("replaygain", name).is_some_and(|value| {
                !value
                    .as_f64()
                    .is_some_and(|db| (-12.0..=12.0).contains(&db))
            }) {
                return Err(error(format!("Invalid saved ReplayGain {name}")));
            }
        }
        let pcm_rate = pcm_rate_policy(prefs)?;
        let pcm_precision = pcm_precision_policy(prefs)?;
        let profiles = DeviceProfiles::from_preferences(prefs)?;
        #[cfg(feature = "dsd")]
        let dsd_to_pcm = dsd_pcm_fir(prefs)?;
        #[cfg(feature = "dsd")]
        let fir_fields: &[&str] = if dsd_to_pcm.is_some() {
            &["mode", "divisor", "cutoff_hz", "gain_db"]
        } else {
            &["mode"]
        };
        #[cfg(not(feature = "dsd"))]
        let fir_fields: &[&str] = &[];
        let rate_fields: &[&str] = match pcm_rate {
            PcmRatePolicy::Original => &["mode"],
            PcmRatePolicy::Fixed(_) => &["mode", "fixed_hz"],
            PcmRatePolicy::Family { .. } => {
                &["mode", "fallback_hz", "hz_44100_family", "hz_48000_family"]
            }
        };
        let fields: [(&str, &[&str]); 6] = [
            (
                "output",
                &[
                    "backend",
                    "device_backend",
                    "device",
                    "dsd_mode",
                    "pipewire_dop_device",
                    "dither",
                ],
            ),
            (
                "replaygain",
                &["source", "processing", "preamp_db", "missing_preamp_db"],
            ),
            ("device_profiles", &["entries_v1"]),
            ("dsd_pcm", fir_fields),
            (PCM_RATE_COMPONENT, rate_fields),
            (
                PCM_PRECISION_COMPONENT,
                &["widen_8_to_16", "widen_16_to_24", "override"],
            ),
        ];
        let other = fields.map(|(component, known)| {
            prefs
                .components
                .get(component)
                .into_iter()
                .flatten()
                .filter(|(key, _)| !known.contains(&key.as_str()))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        });
        Ok(LiveContext {
            backend,
            backend_choice,
            device_backend,
            device: options.device,
            dsd: options.dsd_mode,
            legacy_dop_grant: legacy_dop_grant.map(str::to_owned),
            dither: dither_mode(prefs),
            replaygain: ReplayPreferences::load(prefs),
            profiles,
            pcm_rate,
            pcm_precision,
            #[cfg(feature = "dsd")]
            dsd_to_pcm,
            other,
        })
    }

    /// A literal ordinary endpoint from the durable document. Never resolve an
    /// ALSA alias, look up a default sink, open a device, or mint DoP consent here.
    pub(crate) struct SavedSoundTarget {
        pub backend: Output,
        pub device: String,
        pub options: PlaybackOptions,
        pub profile: ResolvedProfile,
    }

    pub(crate) fn saved_sound_target(prefs: &Preferences) -> io::Result<Option<SavedSoundTarget>> {
        let saved = live_context(prefs)?;
        let Some(backend) = saved.backend_choice else {
            return Ok(None);
        };
        let binding = prefs
            .components
            .get("output")
            .and_then(|values| values.get("device_backend"))
            .and_then(|value| value.as_str())
            .and_then(parse_backend);
        if binding != Some(backend) || saved.dsd != DsdMode::Auto {
            return Ok(None);
        }
        let Some(device) = (match (backend, saved.device) {
            (Output::Null, None) => Some("null".to_owned()),
            (Output::Null, Some(id)) if id == "null" => Some(id),
            (Output::PipeWire, Some(id))
                if named_pipewire_sink(&id) && !id.starts_with("hw:") && !id.ends_with('/') =>
            {
                Some(id)
            }
            (Output::Alsa, Some(id))
                if device_profiles::DeviceKey::new(OutputBackend::Alsa, id.as_str()).is_ok() =>
            {
                Some(id)
            }
            _ => None,
        }) else {
            return Ok(None);
        };
        let (_, options) = requested_audio(Some(backend), Some(&device), prefs)?;
        let (options, profile) = profile_audio(backend, options, prefs)?;
        if options.dsd_mode != DsdMode::Auto
            || profile.profile().bit_perfect
            || !matches!(
                profile.profile().dsd_mode,
                DsdOutputMode::Auto | DsdOutputMode::Pcm
            )
        {
            return Ok(None);
        }
        Ok(Some(SavedSoundTarget {
            backend,
            device,
            options,
            profile,
        }))
    }

    const PLAYBACK_FOLLOW: &str = "playback_follow_v1";

    fn playback_follow(prefs: &Preferences) -> ddb_gtk4::files::PlaybackFollowSettings {
        let config = prefs.components.get(PLAYBACK_FOLLOW);
        let read = |key| {
            config
                .and_then(|map| map.get(key))
                .and_then(|value| value.as_bool())
        };
        ddb_gtk4::files::PlaybackFollowSettings {
            cursor: read("cursor").unwrap_or(true),
            scroll: read("scroll").unwrap_or(true),
        }
    }

    fn valid_custom_sort(expression: &str) -> io::Result<()> {
        if expression.trim().is_empty() || expression.len() > 4_096 {
            return Err(error("Enter a title format of 1 to 4096 bytes"));
        }
        ddb_core::tf::Program::compile(expression)?;
        Ok(())
    }

    pub struct Settings {
        path: PathBuf,
        current: Output,
        bookmarks_available: bool,
        live_startup_context: Option<LiveContext>,
        output_handoff: Option<std::sync::Arc<OutputHandoff>>,
        next_pcm_widening: Option<NextPcmWidening>,
        next_pcm_plan: Option<crate::playback::pending_pcm_plan::NextPcmPlan>,
        #[cfg(feature = "dsd")]
        next_dsd_fir: Option<crate::playback::pending_dsd_fir::NextDsdFir>,
    }

    fn model(backend: Option<Output>) -> AudioBackend {
        match backend {
            Some(Output::PipeWire) => AudioBackend::PipeWire,
            Some(Output::Alsa) => AudioBackend::Alsa,
            Some(Output::Null) => AudioBackend::Null,
            None => AudioBackend::Auto,
        }
    }

    fn requested(model: AudioBackend) -> Option<Output> {
        match model {
            AudioBackend::Auto => None,
            AudioBackend::PipeWire => Some(Output::PipeWire),
            AudioBackend::Alsa => Some(Output::Alsa),
            AudioBackend::Null => Some(Output::Null),
        }
    }

    fn key(backend: Output) -> &'static str {
        match backend {
            Output::PipeWire => "pipewire",
            Output::Alsa => "alsa",
            Output::Null => "null",
        }
    }

    fn profile_key(
        backend: AudioBackend,
        device: String,
    ) -> io::Result<device_profiles::DeviceKey> {
        let (output, backend) = match backend {
            AudioBackend::PipeWire => (Output::PipeWire, OutputBackend::PipeWire),
            AudioBackend::Alsa => (Output::Alsa, OutputBackend::Alsa),
            AudioBackend::Auto | AudioBackend::Null => {
                return Err(error(
                    "Select an explicit PipeWire sink or direct ALSA device",
                ));
            }
        };
        if output == Output::PipeWire && device.starts_with("hw:") {
            return Err(error(
                "Select the named PipeWire sink itself to view or edit its device profile",
            ));
        }
        device_profiles::DeviceKey::new(backend, device)
    }

    fn window_title_key(mode: WindowTitleMode) -> &'static str {
        match mode {
            WindowTitleMode::Playing => "playing",
            WindowTitleMode::Stopped => "stopped",
        }
    }

    pub(crate) fn window_title_value(
        prefs: &Preferences,
        mode: WindowTitleMode,
    ) -> Option<&serde_json::Value> {
        prefs
            .components
            .get("window_titles")
            .and_then(|values| values.get(window_title_key(mode)))
    }

    pub(crate) fn set_window_title(prefs: &mut Preferences, mode: WindowTitleMode, text: String) {
        prefs.set(Some("window_titles"), window_title_key(mode), text.into());
    }

    pub(crate) fn window_titles(prefs: &Preferences) -> TitleFormats {
        let entry = |mode| {
            window_title_value(prefs, mode)
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_owned()
        };
        TitleFormats {
            playing: entry(WindowTitleMode::Playing),
            stopped: entry(WindowTitleMode::Stopped),
        }
    }

    impl Settings {
        pub fn new(path: PathBuf, current: Output) -> Self {
            Self {
                path,
                current,
                bookmarks_available: false,
                live_startup_context: None,
                output_handoff: None,
                next_pcm_widening: None,
                next_pcm_plan: None,
                #[cfg(feature = "dsd")]
                next_dsd_fir: None,
            }
        }

        pub fn with_dsp_startup_context(
            mut self,
            prefs: &Preferences,
            no_cli_output: bool,
        ) -> Self {
            self.live_startup_context = if no_cli_output {
                live_context(prefs)
                    .ok()
                    .filter(|live| live.backend == self.current)
            } else {
                None
            };
            self
        }

        pub(crate) fn with_next_pcm_widening(mut self, next: Option<NextPcmWidening>) -> Self {
            self.next_pcm_widening = next;
            self
        }

        pub(crate) fn with_next_pcm_plan(
            mut self,
            next: Option<crate::playback::pending_pcm_plan::NextPcmPlan>,
            no_cli_output: bool,
        ) -> Self {
            if no_cli_output && self.live_startup_context.is_some() && next.is_some() {
                self.next_pcm_plan = next;
                // A single publisher must own both parts of the new
                // ordinary PCM policy for one running playback owner.
                self.next_pcm_widening = None;
            }
            self
        }

        #[cfg(feature = "dsd")]
        pub(crate) fn with_next_dsd_fir(
            mut self,
            next: Option<crate::playback::pending_dsd_fir::NextDsdFir>,
            no_cli_output: bool,
        ) -> Self {
            if no_cli_output && self.live_startup_context.is_some() {
                self.next_dsd_fir = next;
            }
            self
        }

        pub(crate) fn with_output_handoff(mut self, handoff: Option<std::sync::Arc<OutputHandoff>>) -> Self {
            self.output_handoff = handoff;
            self
        }

        pub(crate) fn output_status(&self, player: &Player) -> io::Result<OutputApplyStatus> {
            if let Some(handoff) = &self.output_handoff {
                let head = player.snapshot().playhead;
                let stopped = head.status == PlaybackStatus::Stopped && head.entry.is_none();
                let candidate = head.seekable
                    && head.source_format.is_some_and(|format| {
                        format.encoding != ddb_plugin_api::Encoding::DsdMsb
                    })
                    && player.capture_live_route_intent().is_some();
                handoff.status(stopped || candidate)
            } else {
                Ok(OutputApplyStatus {
                    current_backend: model(Some(self.current)),
                    current_device: None,
                    pending: None,
                })
            }
        }

        pub(crate) fn device_profile_save_effect(
            &self,
            backend: AudioBackend,
            device: &str,
        ) -> ddb_gtk4::files::DeviceProfileSaveEffect {
            use ddb_gtk4::files::DeviceProfileSaveEffect;
            let Some(handoff) = &self.output_handoff else {
                return DeviceProfileSaveEffect::StoredOnly;
            };
            Preferences::load(&self.path)
                .and_then(|prefs| handoff.offer_profile(&prefs, backend, device))
                .unwrap_or(DeviceProfileSaveEffect::StoredOnly)
        }

        pub(crate) fn apply_saved_output(
            &self,
            player: &Player,
            ticket: u64,
        ) -> io::Result<OutputApplyStatus> {
            self.output_handoff
                .as_ref()
                .ok_or_else(|| error("Applying the saved output is unavailable in this session."))?
                .apply(player, &self.path, ticket)
        }

        // Other writers that affect a prepared output must call this before
        // their durable write; it never operates on the current device.
        pub(crate) fn invalidate_saved_output(&self) -> io::Result<()> {
            self.output_handoff
                .as_ref()
                .map_or(Ok(()), |handoff| handoff.invalidate())
        }

        fn invalidate_pending_audio_preferences(&self) {
            if let Some(handoff) = &self.output_handoff {
                // In particular, a failed receipt is not authorization to use
                // a cached startup sender for a potentially retired owner.
                let Ok((owner, _)) = handoff.live_selection() else {
                    return;
                };
                #[cfg(feature = "dsd")]
                if let Some(mailbox) = &owner.dsd_fir {
                    let _ = mailbox.cancel_pending();
                }
                if let Some(mailbox) = &owner.pcm {
                    let _ = mailbox.publish(None);
                } else if let Some(mailbox) = self
                    .next_pcm_widening
                    .as_ref()
                    .filter(|_| handoff.is_initial())
                {
                    let _ = mailbox.publish(None);
                }
                return;
            }
            #[cfg(feature = "dsd")]
            if let Some(mailbox) = &self.next_dsd_fir {
                let _ = mailbox.cancel_pending();
            }
            if let Some(mailbox) = &self.next_pcm_plan {
                let _ = mailbox.publish(None);
            } else if let Some(mailbox) = &self.next_pcm_widening {
                let _ = mailbox.publish(None);
            }
        }

        pub fn with_bookmarks_available(mut self, available: bool) -> Self {
            self.bookmarks_available = available;
            self
        }

        pub fn load(&self) -> io::Result<PreferencesSnapshot> {
            let prefs = Preferences::load(&self.path)?;
            let mut view = self.snapshot(&prefs, true);
            if let Some(handoff) = &self.output_handoff {
                let (owner, _) = handoff.live_selection()?;
                view.current_backend = model(Some(owner.backend));
            }
            Ok(view)
        }

        // Classifying a successful Save does not need to re-resolve an alias.
        // The persisted grant and identity are compared by LiveContext.
        fn snapshot(&self, prefs: &Preferences, resolve_grant: bool) -> PreferencesSnapshot {
            let audio = saved_options(prefs);
            let pipewire_dop_confirmed = resolve_grant
                && confirmed_dop_sink(prefs).is_some_and(|id| {
                    audio.device.as_deref().is_some_and(|device| {
                        crate::output_binding::preference_endpoint(Output::PipeWire, device)
                            .is_ok_and(|effective| effective == id)
                    })
                });
            let replay = ReplayPreferences::load(prefs);
            let dsp = dsp_settings_snapshot(prefs);
            let (bookmark_autosave, bookmark_min_duration_seconds) =
                crate::bookmarks::settings(prefs);
            let enabled = |component: &str, name: &str, default: bool| {
                prefs
                    .components
                    .get(component)
                    .and_then(|values| values.get(name))
                    .and_then(|value| value.as_bool())
                    .unwrap_or(default)
            };
            let network_string = |name: &str| {
                prefs
                    .components
                    .get("network")
                    .and_then(|values| values.get(name))
                    .and_then(|value| value.as_str())
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
            };
            let mut backends = vec![AudioBackend::Auto];
            backends.extend(
                [Output::PipeWire, Output::Alsa, Output::Null]
                    .into_iter()
                    .filter(|backend| output_kind(Some(*backend)).is_ok())
                    .map(|backend| model(Some(backend))),
            );
            let pcm_rate = pcm_rate_policy(prefs);
            let pcm_rate_warning = pcm_rate.as_ref().err().map(|error| {
                format!("{error}. Select a valid PCM rate policy and save to repair it.")
            });
            let pcm_precision = pcm_precision_policy(prefs);
            let pcm_precision_warning = pcm_precision.as_ref().err().map(|error| {
                format!("{error}. Select a supported PCM bit depth policy and save to repair it.")
            });
            let incoming = crate::incoming::Settings::load(prefs);
            let incoming_files_warning = incoming.as_ref().err().map(ToString::to_string);
            PreferencesSnapshot {
                values: PreferencesValues {
                    incoming_files: incoming.unwrap_or_default().model(),
                    pcm_rate: pcm_rate_model(pcm_rate.unwrap_or(PcmRatePolicy::Original)),
                    pcm_precision: pcm_precision_model(pcm_precision.unwrap_or_default()),
                    window_titles: window_titles(prefs),
                    appearance: appearance_settings(prefs),
                    backend: model(configured_output(prefs)),
                    device: audio.device,
                    dsd: match audio.dsd_mode {
                        DsdMode::Auto => DsdSetting::Auto,
                        DsdMode::Native => DsdSetting::Native,
                        DsdMode::Dop => DsdSetting::Dop,
                    },
                    pipewire_dop_confirmed,
                    // Malformed explicit settings must refuse conversion at runtime, but
                    // the Sound window must still open so that the user can repair them.
                    #[cfg(feature = "dsd")]
                    dsd_pcm_fir: dsd_pcm_fir(prefs).ok().flatten().map(|value| {
                        ddb_gtk4::files::PcmFirSetting {
                            divisor: value.divisor,
                            cutoff_hz: value.cutoff_hz,
                            gain_db: value.gain_db,
                        }
                    }),
                    #[cfg(not(feature = "dsd"))]
                    dsd_pcm_fir: None,
                    resume_previous: resume_requested(prefs).is_some(),
                    resume_paused: prefs
                        .core
                        .get("resume_paused")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true),
                    stop_after_policy: stop_after_policy(prefs),
                    bookmark_autosave,
                    bookmark_min_duration_seconds,
                    dsp,
                    network_user_agent: network_string("user_agent"),
                    network_proxy_enabled: enabled("network", "proxy_enabled", false),
                    network_proxy_endpoint: network_string("proxy_endpoint"),
                    rg_source: match replay.source {
                        ReplaySource::PlaybackOrder => ReplayGainSourceSetting::PlaybackOrder,
                        ReplaySource::Track => ReplayGainSourceSetting::Track,
                        ReplaySource::Album => ReplayGainSourceSetting::Album,
                    },
                    rg_processing: match replay.processing {
                        None => ReplayGainProcessingSetting::None,
                        Some(ddb_audio::ReplayGainProcessing::Gain) => {
                            ReplayGainProcessingSetting::Gain
                        }
                        Some(ddb_audio::ReplayGainProcessing::PreventClipping) => {
                            if replay.protection() == ddb_audio::ReplayGainProtection::Limiter {
                                ReplayGainProcessingSetting::PreventClippingWithLimiter
                            } else {
                                ReplayGainProcessingSetting::PreventClipping
                            }
                        }
                        Some(ddb_audio::ReplayGainProcessing::GainAndPreventClipping) => {
                            if replay.protection() == ddb_audio::ReplayGainProtection::Limiter {
                                ReplayGainProcessingSetting::GainAndPreventClippingWithLimiter
                            } else {
                                ReplayGainProcessingSetting::GainAndPreventClipping
                            }
                        }
                    },
                    rg_preamp_db: replay.preamp_db,
                    rg_missing_preamp_db: replay.missing_preamp_db,
                    library_enabled: enabled("medialib", "enabled", true),
                    library_roots: prefs
                        .components
                        .get("medialib")
                        .and_then(|m| m.get("roots"))
                        .and_then(|v| v.as_array())
                        .into_iter()
                        .flatten()
                        .filter_map(|v| v.as_str())
                        .map(PathBuf::from)
                        .filter(|p| p.is_absolute())
                        .collect(),
                    scan_library_on_startup: enabled("medialib", "scan_on_startup", false),
                    follow_library_links: enabled("medialib", "follow_links", false),
                    notifications: enabled("desktop", "notifications", false),
                    #[cfg(feature = "notifications")]
                    notification_templates: ddb_desktop::notification_format::Templates::load(
                        prefs,
                    ),
                    #[cfg(not(feature = "notifications"))]
                    notification_templates: Default::default(),
                    prevent_sleep_while_playing: prevent_sleep(prefs),
                },
                backends,
                current_backend: model(Some(self.current)),
                pcm_rate_warning,
                pcm_precision_warning,
                incoming_files_warning,
                dsd_pcm_fir_available: cfg!(feature = "dsd"),
                bookmarks_available: self.bookmarks_available,
                medialib_available: cfg!(feature = "medialib"),
                notifications_available: cfg!(feature = "notifications"),
                sleep_inhibition_available: cfg!(feature = "sleep-inhibition"),
            }
        }

        pub fn load_window_titles(&self) -> io::Result<TitleFormats> {
            Preferences::load(&self.path).map(|prefs| window_titles(&prefs))
        }

        pub fn status_bar_visible(&self) -> io::Result<bool> {
            let prefs = Preferences::load(&self.path)?;
            Ok(prefs
                .components
                .get("classic_chrome")
                .and_then(|values| values.get("status_bar_visible"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true))
        }

        pub fn save_status_bar_visible(&self, visible: bool) -> io::Result<()> {
            let mut prefs = Preferences::load(&self.path)?;
            prefs.set(Some("classic_chrome"), "status_bar_visible", visible.into());
            prefs.save(&self.path)
        }

        pub fn ui_chrome_settings(&self) -> io::Result<UiChromeSettings> {
            let prefs = Preferences::load(&self.path)?;
            let Some(values) = prefs.components.get("modern_ui") else {
                return Ok(UiChromeSettings::default());
            };
            let defaults = UiChromeSettings::default();
            let modern_ui = values
                .get("modern_ui")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(defaults.modern_ui);
            let color_scheme = match values
                .get("color_scheme")
                .and_then(serde_json::Value::as_str)
            {
                Some("light") => UiColorScheme::Light,
                Some("dark") => UiColorScheme::Dark,
                _ => UiColorScheme::Auto,
            };
            let theme_palette = values
                .get("theme_palette")
                .and_then(serde_json::Value::as_str)
                .map(UiThemePalette::from_key)
                .unwrap_or(defaults.theme_palette);
            let accent_color = values
                .get("accent_color")
                .and_then(serde_json::Value::as_str)
                .map(UiAccentColor::from_key)
                .unwrap_or(defaults.accent_color);
            let sidebar_visible = values
                .get("sidebar_visible")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(defaults.sidebar_visible);
            let inspector_visible = values
                .get("inspector_visible")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(defaults.inspector_visible);
            Ok(UiChromeSettings {
                modern_ui,
                color_scheme,
                theme_palette,
                accent_color,
                sidebar_visible,
                inspector_visible,
            })
        }

        pub fn save_ui_chrome_settings(&self, value: UiChromeSettings) -> io::Result<()> {
            let mut prefs = Preferences::load(&self.path)?;
            let scheme = match value.color_scheme {
                UiColorScheme::Auto => "auto",
                UiColorScheme::Light => "light",
                UiColorScheme::Dark => "dark",
            };
            prefs.set(Some("modern_ui"), "modern_ui", value.modern_ui.into());
            prefs.set(Some("modern_ui"), "color_scheme", scheme.into());
            prefs.set(
                Some("modern_ui"),
                "theme_palette",
                value.theme_palette.as_key().into(),
            );
            prefs.set(
                Some("modern_ui"),
                "accent_color",
                value.accent_color.as_key().into(),
            );
            prefs.set(
                Some("modern_ui"),
                "sidebar_visible",
                value.sidebar_visible.into(),
            );
            prefs.set(
                Some("modern_ui"),
                "inspector_visible",
                value.inspector_visible.into(),
            );
            prefs.save(&self.path)
        }

        pub fn load_custom_playlist_sort(
            &self,
        ) -> io::Result<ddb_gtk4::files::CustomPlaylistSortSettings> {
            use ddb_core::SortDirection;
            use ddb_gtk4::files::CustomPlaylistSortSettings;
            let prefs = Preferences::load(&self.path)?;
            let Some(values) = prefs.components.get("classic_chrome") else {
                return Ok(CustomPlaylistSortSettings::default());
            };
            let Some(expression) = values
                .get("custom_sort_expression")
                .and_then(serde_json::Value::as_str)
                .filter(|value| valid_custom_sort(value).is_ok())
            else {
                return Ok(CustomPlaylistSortSettings::default());
            };
            let descending = values
                .get("custom_sort_descending")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            Ok(CustomPlaylistSortSettings {
                expression: expression.to_owned(),
                direction: if descending {
                    SortDirection::Descending
                } else {
                    SortDirection::Ascending
                },
            })
        }

        pub fn save_custom_playlist_sort(
            &self,
            settings: ddb_gtk4::files::CustomPlaylistSortSettings,
        ) -> io::Result<()> {
            valid_custom_sort(&settings.expression)?;
            let mut prefs = Preferences::load(&self.path)?;
            prefs.set(
                Some("classic_chrome"),
                "custom_sort_expression",
                settings.expression.into(),
            );
            prefs.set(
                Some("classic_chrome"),
                "custom_sort_descending",
                (settings.direction == ddb_core::SortDirection::Descending).into(),
            );
            prefs.save(&self.path)
        }

        pub fn load_hotkeys(&self) -> io::Result<HotkeysSnapshot> {
            Preferences::load(&self.path).map(|prefs| shortcut_settings(&prefs))
        }

        pub fn apply_hotkeys(&self, bindings: &[HotkeyBinding]) -> io::Result<()> {
            let value = hotkeys::encode(bindings).map_err(io::Error::other)?;
            let mut prefs = Preferences::load(&self.path)?;
            prefs.set(Some("hotkeys"), "local_bindings", value);
            prefs.save(&self.path)
        }

        pub fn save_cue_sheet_encoding(
            &self,
            sheet: &std::path::Path,
            charset: ddb_core::CueCharset,
        ) -> io::Result<()> {
            let mut prefs = Preferences::load(&self.path)?;
            let mut cue =
                ddb_core::cue_preferences::CueImportPreferences::from_preferences(&prefs)?;
            cue.set_charset(sheet, charset)?;
            cue.write_to(&mut prefs)?;
            prefs.save(&self.path)
        }

        pub(crate) fn save_decoder_soundfont(&self, path: Option<PathBuf>) -> io::Result<()> {
            use std::io::Read as _;

            let path = path
                .map(|path| -> io::Result<String> {
                    if !path.is_absolute() {
                        return Err(error("Choose a local SoundFont file."));
                    }
                    let path = path.canonicalize()?;
                    let metadata = path.metadata()?;
                    // Limit the user's selected file before handing it to a decoder.
                    if !metadata.is_file() || !(12..=512 * 1024 * 1024).contains(&metadata.len()) {
                        return Err(error("Choose a regular SoundFont no larger than 512 MiB."));
                    }
                    let mut header = [0; 12];
                    std::fs::File::open(&path)?.read_exact(&mut header)?;
                    if &header[..4] != b"RIFF" || &header[8..] != b"sfbk" {
                        return Err(error("The selected file is not a SoundFont 2 bank."));
                    }
                    path.into_os_string()
                        .into_string()
                        .map_err(|_| error("The SoundFont path is not valid UTF-8."))
                })
                .transpose()?;
            let mut prefs = Preferences::load(&self.path)?;
            let previous = configured_soundfont(&prefs);
            // Parse the SF2 through the actual decoder before committing the
            // selection, not just by recognizing its file type.
            ddb_decoders::set_midi_soundfont(path.as_ref().map(PathBuf::from))?;
            prefs.set(Some("decoders"), "soundfont", path.into());
            if let Err(error) = prefs.save(&self.path) {
                if let Err(rollback) = ddb_decoders::set_midi_soundfont(previous) {
                    return Err(io::Error::other(format!(
                        "Could not save the SoundFont ({error}) or restore its previous selection ({rollback})."
                    )));
                }
                return Err(error);
            }
            Ok(())
        }

        pub(crate) fn load_profile(&self) -> io::Result<Preferences> {
            Preferences::load(&self.path)
        }

        pub(crate) fn save_profile(&self, profile: &Preferences) -> io::Result<()> {
            profile.save(&self.path)
        }

        pub(crate) fn release_active_peq(
            &self,
            player: &Player,
            prefs: &Preferences,
        ) -> io::Result<Option<ddb_audio::PeqPreset>> {
            let current = self.output_status(player)?;
            let backend = match current.current_backend {
                AudioBackend::PipeWire => OutputBackend::PipeWire,
                AudioBackend::Alsa => OutputBackend::Alsa,
                AudioBackend::Null | AudioBackend::Auto => OutputBackend::Null,
            };
            let profile = DeviceProfiles::from_preferences(prefs)?
                .resolve(backend, current.current_device.as_deref(), prefs)
                .map_err(io::Error::other)?;
            Ok(profile
                .profile()
                .peq
                .as_ref()
                .map(crate::playback::peq_preset))
        }

        pub(crate) fn codec_presets_location(&self) -> PathBuf {
            self.path.with_file_name("codec-presets.json")
        }

        pub(crate) fn decoder_soundfont(&self) -> io::Result<Option<PathBuf>> {
            let prefs = Preferences::load(&self.path)?;
            Ok(configured_soundfont(&prefs))
        }

        pub fn load_cue_discovery(&self) -> io::Result<ddb_gtk4::files::CueDiscoverySettings> {
            let prefs = Preferences::load(&self.path)?;
            let cue = ddb_core::cue_preferences::CueImportPreferences::from_preferences(&prefs)?;
            Ok(ddb_gtk4::files::CueDiscoverySettings {
                policy: cue.preference,
                auto_pair: cue.auto_pair,
                allow: cue.rules.allow().to_vec(),
                deny: cue.rules.deny().to_vec(),
            })
        }

        pub fn playlist_picker_folder(&self) -> io::Result<Option<PathBuf>> {
            let prefs = Preferences::load(&self.path)?;
            Ok(prefs
                .components
                .get("playlist_picker")
                .and_then(|values| values.get("last_folder"))
                .and_then(|value| value.as_str())
                .map(PathBuf::from)
                .filter(|path| path.is_absolute() && path.is_dir()))
        }

        pub fn remember_playlist_picker_folder(&self, folder: &std::path::Path) -> io::Result<()> {
            let text = folder
                .to_str()
                .filter(|_| folder.is_absolute() && folder.is_dir())
                .ok_or_else(|| error("Choose an existing local playlist folder"))?;
            let mut prefs = Preferences::load(&self.path)?;
            let previous = prefs
                .components
                .get("playlist_picker")
                .and_then(|values| values.get("last_folder"))
                .and_then(|value| value.as_str());
            if previous != Some(text) {
                prefs.set(Some("playlist_picker"), "last_folder", text.into());
                prefs.save(&self.path)?;
            }
            Ok(())
        }

        pub fn save_cue_discovery(
            &self,
            settings: ddb_gtk4::files::CueDiscoverySettings,
        ) -> io::Result<()> {
            use ddb_core::cue_preferences::{CueDiscoveryRules, CueImportPreferences};
            let rules = CueDiscoveryRules::new(settings.allow, settings.deny)?;
            let mut prefs = Preferences::load(&self.path)?;
            let mut cue = CueImportPreferences::from_preferences(&prefs)?;
            cue.preference = settings.policy;
            cue.auto_pair = settings.auto_pair;
            cue.rules = rules;
            cue.write_to(&mut prefs)?;
            prefs.save(&self.path)
        }

        #[cfg(test)]
        pub fn save(&self, values: PreferencesValues) -> io::Result<()> {
            self.save_with_live_rack(values, false).map(|_| ())
        }

        #[cfg(test)]
        pub(crate) fn save_with_live_rack(
            &self,
            values: PreferencesValues,
            permit_live_attempt: bool,
        ) -> io::Result<SavedRack> {
            self.save_report(values, permit_live_attempt)
                .map(|result| result.rack)
        }

        pub(crate) fn save_report(
            &self,
            values: PreferencesValues,
            permit_live_attempt: bool,
        ) -> io::Result<SavedPreferences> {
            values.window_titles.validate().map_err(error)?;
            let output = output_kind(requested(values.backend))?;
            let device = values.device.as_deref().filter(|name| !name.is_empty());
            if device.is_some_and(|name| {
                name.trim() != name || name.len() > 255 || name.chars().any(char::is_control)
            }) {
                return Err(error("Invalid output device identifier"));
            }
            if output == Output::Null && device.is_some_and(|name| name != "null") {
                return Err(error("The software output only accepts its null device"));
            }
            let dsd_mode = match values.dsd {
                DsdSetting::Auto => DsdMode::Auto,
                DsdSetting::Native => DsdMode::Native,
                DsdSetting::Dop => DsdMode::Dop,
            };
            if dsd_mode != DsdMode::Auto && (!cfg!(feature = "dsd") || output == Output::Null) {
                return Err(error(
                    "Native DSD and DoP require a DSD-enabled build and a hardware output backend",
                ));
            }
            let effective_device = device
                .map(|id| crate::output_binding::preference_endpoint(output, id))
                .transpose()?;
            let mut prefs = Preferences::load(&self.path)?;
            let original_document = prefs.clone();
            let before = self.snapshot(&prefs, false).values;
            let prior_incoming = crate::incoming::Settings::load(&prefs).ok();
            let prior_precision = pcm_precision_policy(&prefs).ok();
            #[cfg(feature = "dsd")]
            let prior_fir = dsd_pcm_fir(&prefs).ok();
            let before_rack = &before.dsp;
            let prior_context = live_context(&prefs).ok();
            store_pcm_rate_policy(&mut prefs, configured_pcm_rate(values.pcm_rate))?;
            store_pcm_precision_policy(&mut prefs, configured_pcm_precision(values.pcm_precision));
            crate::incoming::Settings::from(values.incoming_files.clone()).store(&mut prefs)?;
            let alias_dop = output == Output::PipeWire
                && dsd_mode == DsdMode::Dop
                && device.is_some_and(|id| id.starts_with("hw:"));
            let retained_legacy_grant = alias_dop
                && confirmed_dop_sink(&prefs)
                    .zip(effective_device.as_deref())
                    .is_some_and(|(granted, selected)| granted == selected);
            if alias_dop {
                let effective = effective_device
                    .as_deref()
                    .ok_or_else(|| error("No exact sink for DoP"))?;
                let exact_grant = retained_legacy_grant
                    || device_profiles::DeviceKey::new(OutputBackend::PipeWire, effective)
                        .is_ok_and(|key| {
                            DeviceProfiles::from_preferences(&prefs)
                                .is_ok_and(|profiles| profiles.dop_confirmed(&key))
                        });
                if !exact_grant {
                    return Err(error(format!(
                        "Confirm DoP on the named PipeWire sink {effective} before using its ALSA ID",
                    )));
                }
            }
            validate_dsd_choice(
                output,
                dsd_mode,
                effective_device.as_deref(),
                values.pipewire_dop_confirmed,
            )?;
            if [values.rg_preamp_db, values.rg_missing_preamp_db]
                .iter()
                .any(|db| !(-12.0..=12.0).contains(db))
            {
                return Err(error("ReplayGain preamp must be between -12 and +12 dB"));
            }
            let user_agent = values
                .network_user_agent
                .as_deref()
                .filter(|v| !v.is_empty());
            let proxy_endpoint = values
                .network_proxy_endpoint
                .as_deref()
                .filter(|v| !v.is_empty());
            // Prepare an owned client policy, not a connection. Publication
            // stays after the serialized settings transaction saves to disk.
            let network = crate::network::prepare_update(
                &prefs,
                user_agent,
                values.network_proxy_enabled,
                proxy_endpoint,
            )?;
            #[cfg(feature = "dsd")]
            if values.dsd == DsdSetting::Auto {
                save_dsd_pcm_fir(&mut prefs, values.dsd_pcm_fir)?;
            }
            if self.bookmarks_available {
                if !(60..=86_400).contains(&values.bookmark_min_duration_seconds) {
                    return Err(error(
                        "Bookmark threshold must be between 60 and 86400 seconds",
                    ));
                }
                prefs.set(
                    Some("bookmarks"),
                    "autosave",
                    values.bookmark_autosave.into(),
                );
                prefs.set(
                    Some("bookmarks"),
                    "min_duration_seconds",
                    values.bookmark_min_duration_seconds.into(),
                );
            }
            let current_dsp = crate::dsp_settings::Settings::load(&prefs);
            store_dsp_rack(
                &mut prefs,
                &values.dsp.rack,
                current_dsp.fir_wav.as_deref(),
                values.dsp.fir_wav.as_deref(),
            )?;
            let checked_impulse = if values.dsp.fir_wav != current_dsp.fir_wav {
                values
                    .dsp
                    .fir_wav
                    .as_deref()
                    .map(crate::dsp_settings::parse_impulse)
                    .transpose()?
            } else {
                None
            };
            let wav = values
                .dsp
                .fir_wav
                .as_deref()
                .map(|path| {
                    path.to_str()
                        .ok_or_else(|| error("FIR impulse path must be valid UTF-8"))
                })
                .transpose()?
                .unwrap_or_default();
            let bs2b = match values.dsp.bs2b {
                Bs2bSetting::Off => "off",
                Bs2bSetting::Default => "default",
                Bs2bSetting::ChuMoy => "chumoy",
                Bs2bSetting::JanMeier => "janmeier",
            };
            let dither = match values.dsp.dither {
                DitherSetting::Off => "off",
                DitherSetting::Tpdf => "tpdf",
                DitherSetting::NoiseShaped => "noise_shaped",
            };
            let density = match values.appearance.playlist_density {
                PlaylistDensity::Compact => "compact",
                PlaylistDensity::Normal => "normal",
                PlaylistDensity::Relaxed => "relaxed",
            };
            if window_titles(&prefs) != values.window_titles {
                set_window_title(
                    &mut prefs,
                    WindowTitleMode::Playing,
                    values.window_titles.playing,
                );
                set_window_title(
                    &mut prefs,
                    WindowTitleMode::Stopped,
                    values.window_titles.stopped,
                );
            }
            store_selection_palette(&mut prefs, values.appearance.selection_palette)?;
            store_row_palette(&mut prefs, values.appearance.row_palette)?;
            store_bar_palette(&mut prefs, values.appearance.bar_palette)?;
            store_visualization_palette(&mut prefs, values.appearance.visualization_palette)?;
            store_tab_palette(&mut prefs, values.appearance.tab_palette)?;
            store_playlist_detail_palette(&mut prefs, values.appearance.playlist_detail_palette)?;
            prefs.set(Some("appearance"), "playlist_density", density.into());
            prefs.set(
                Some("appearance"),
                "alternating_rows",
                values.appearance.alternating_rows.into(),
            );
            prefs.set(Some("dsp"), "bs2b", bs2b.into());
            prefs.set(Some("dsp"), "fir_wav", wav.into());
            prefs.set(Some("output"), "dither", dither.into());
            let backend = requested(values.backend).map_or("auto", key);
            prefs.set(Some("output"), "backend", backend.into());
            prefs.set(Some("output"), "device_backend", key(output).into());
            prefs.set(Some("output"), "device", device.unwrap_or_default().into());
            let confirmed = if output == Output::PipeWire
                && dsd_mode == DsdMode::Dop
                && values.pipewire_dop_confirmed
                && (!alias_dop || retained_legacy_grant)
            {
                effective_device.as_deref().unwrap_or_default()
            } else {
                ""
            };
            prefs.set(Some("output"), "pipewire_dop_device", confirmed.into());
            prefs.set(
                Some("output"),
                "dsd_mode",
                match values.dsd {
                    DsdSetting::Auto => "auto",
                    DsdSetting::Native => "native",
                    DsdSetting::Dop => "dop",
                }
                .into(),
            );
            prefs.set(
                None,
                "resume_previous_session",
                values.resume_previous.into(),
            );
            prefs.set(None, "resume_paused", values.resume_paused.into());
            prefs.set(
                None,
                "stop_after_track_once",
                values.stop_after_policy.track_once.into(),
            );
            prefs.set(
                None,
                "stop_after_queue_once",
                values.stop_after_policy.queue_once.into(),
            );
            prefs.set(
                None,
                "stop_after_album_once",
                values.stop_after_policy.album_once.into(),
            );
            prefs.set(
                Some("network"),
                "user_agent",
                user_agent.unwrap_or_default().into(),
            );
            prefs.set(
                Some("network"),
                "proxy_enabled",
                values.network_proxy_enabled.into(),
            );
            if let Some(endpoint) = network.proxy_endpoint_update() {
                prefs.set(Some("network"), "proxy_endpoint", endpoint.into());
            }
            let source = match values.rg_source {
                ReplayGainSourceSetting::PlaybackOrder => "playback_order",
                ReplayGainSourceSetting::Track => "track",
                ReplayGainSourceSetting::Album => "album",
            };
            let processing = match values.rg_processing {
                ReplayGainProcessingSetting::None => "none",
                ReplayGainProcessingSetting::Gain => "gain",
                ReplayGainProcessingSetting::PreventClipping => "prevent_clipping",
                ReplayGainProcessingSetting::GainAndPreventClipping => "gain_and_prevent_clipping",
                ReplayGainProcessingSetting::PreventClippingWithLimiter => "prevent_clipping_with_limiter",
                ReplayGainProcessingSetting::GainAndPreventClippingWithLimiter => {
                    "gain_and_prevent_clipping_with_limiter"
                }
            };
            prefs.set(Some("replaygain"), "source", source.into());
            prefs.set(Some("replaygain"), "processing", processing.into());
            prefs.set(Some("replaygain"), "preamp_db", values.rg_preamp_db.into());
            prefs.set(
                Some("replaygain"),
                "missing_preamp_db",
                values.rg_missing_preamp_db.into(),
            );
            #[cfg(feature = "medialib")]
            {
                let mut seen = std::collections::HashSet::new();
                let mut roots = Vec::new();
                for root in values.library_roots {
                    if !root.is_absolute() || root.to_str().is_none() {
                        return Err(error("Music folders must have absolute UTF-8 paths"));
                    }
                    if seen.insert(root.clone()) {
                        roots.push(root);
                    }
                }
                prefs.set(Some("medialib"), "enabled", values.library_enabled.into());
                prefs.set(Some("medialib"), "roots", serde_json::to_value(roots)?);
            }
            if cfg!(feature = "medialib") {
                prefs.set(
                    Some("medialib"),
                    "scan_on_startup",
                    values.scan_library_on_startup.into(),
                );
                prefs.set(
                    Some("medialib"),
                    "follow_links",
                    values.follow_library_links.into(),
                );
            }
            #[cfg(feature = "notifications")]
            {
                values
                    .notification_templates
                    .save(&mut prefs)
                    .map_err(error)?;
                prefs.set(
                    Some("desktop"),
                    "notifications",
                    values.notifications.into(),
                );
            }
            if cfg!(feature = "sleep-inhibition") {
                prefs.set(
                    Some("desktop"),
                    "prevent_sleep_while_playing",
                    values.prevent_sleep_while_playing.into(),
                );
            }
            let saved_context = live_context(&prefs).ok();
            let unchanged = prefs == original_document;
            if !unchanged {
                // Fence old Apply work immediately before writing. A checked
                // Save never waits through backend release or opens a device.
                self.invalidate_saved_output()?;
                prefs.save(&self.path)?;
            }
            let live = self
                .output_handoff
                .as_ref()
                .map(|handoff| handoff.live_selection());
            let owner_ref = match &live {
                Some(Ok((owner, _))) => Some(owner),
                _ => None,
            };
            let owner = owner_ref.map(std::sync::Arc::as_ref);
            let startup_owner = live.is_none()
                || (owner.is_some()
                    && self
                        .output_handoff
                        .as_ref()
                        .is_some_and(|handoff| handoff.is_initial()));
            let running_context = if startup_owner {
                self.live_startup_context.clone()
            } else {
                match &live {
                    Some(Ok((_, Some(applied)))) => live_context(applied).ok(),
                    _ => None,
                }
            };
            // Pair the running fingerprint with the same actual owner. A
            // half-published Apply receipt cannot authorize startup settings.
            let next_pcm_plan = if let Some(owner) = owner {
                owner.pcm.as_ref()
            } else if startup_owner {
                self.next_pcm_plan.as_ref()
            } else {
                None
            };
            let next_pcm_widening = startup_owner
                .then_some(self.next_pcm_widening.as_ref())
                .flatten();
            #[cfg(feature = "dsd")]
            let next_dsd_fir = if let Some(owner) = owner {
                owner.dsd_fir.as_ref()
            } else if startup_owner {
                self.next_dsd_fir.as_ref()
            } else {
                None
            };
            let live_replaygain = owner.is_some_and(|owner| owner.accepts_global_replaygain());
            let live_dither = owner.is_some_and(|owner| owner.accepts_dither());
            let scoped_profile = |context: &LiveContext| {
                let mut scoped = owner.map_or_else(
                    || context.clone(),
                    |owner| context.for_current_profile(owner.backend, owner.device.as_deref()),
                );
                // A global fallback is independently admitted on the next
                // matching stream, not part of the running endpoint identity.
                if live_replaygain || owner.is_some_and(|owner| owner.profile.is_exact_profile()) {
                    scoped.replaygain = ReplayPreferences::load(&Preferences::default());
                }
                if live_dither {
                    scoped.dither = ddb_audio::DitherMode::Off;
                }
                scoped
            };
            let matches_running = saved_context.as_ref().is_some_and(|saved| {
                let saved = scoped_profile(saved);
                running_context.as_ref().map(&scoped_profile).as_ref() == Some(&saved)
                    && prior_context.as_ref().map(&scoped_profile).as_ref() == Some(&saved)
            });
            let live_attempt = if before_rack.rack == values.dsp.rack
                && before_rack.bs2b == values.dsp.bs2b
                && before_rack.fir_wav == values.dsp.fir_wav
            {
                if matches_running || (unchanged && self.output_handoff.is_some()) {
                    SavedRack::NotChanged
                } else {
                    // A new incompatible profile must cancel queued live work
                    // even if this particular Save did not edit the rack.
                    SavedRack::ClearPending
                }
            } else if !permit_live_attempt || !matches_running {
                SavedRack::RestartRequired
            } else {
                use crate::dsp_settings::{Rack, RackStage};
                let prepare = || -> io::Result<_> {
                    let rack = Rack::load(&prefs)?;
                    let settings = crate::dsp_settings::Settings::load(&prefs);
                    let fir_is_listed = rack
                        .as_ref()
                        .is_none_or(|rack| rack.stages().contains(&RackStage::Fir));
                    let fir = if !fir_is_listed {
                        None
                    } else if let Some(impulse) = checked_impulse {
                        Some(impulse)
                    } else {
                        settings
                            .fir_wav
                            .as_deref()
                            .map(crate::dsp_settings::parse_impulse)
                            .transpose()?
                    };
                    Ok(crate::dsp_live::Replacement {
                        rack,
                        fir,
                        bs2b: settings.bs2b,
                    })
                };
                match prepare() {
                    Ok(replacement) => SavedRack::Eligible(replacement),
                    Err(_) => SavedRack::RestartRequired,
                }
            };
            let after = self.snapshot(&prefs, false).values;
            let after_precision = pcm_precision_policy(&prefs).ok();
            let live_key = |context: &LiveContext| {
                let context = scoped_profile(context);
                let key = if next_pcm_plan.is_some() {
                    context.without_pcm_format()
                } else {
                    context.without_widening()
                };
                #[cfg(feature = "dsd")]
                if next_dsd_fir.is_some() {
                    return key.without_dsd_fir();
                }
                key
            };
            let before_context = prior_context.as_ref().map(&live_key);
            let after_context = saved_context.as_ref().map(&live_key);
            let running_key = running_context.as_ref().map(&live_key);
            let compatible = after_context.is_some() && after_context == running_key;
            if unchanged {
                let mut effects = SaveEffects::default();
                if let Some(handoff) = &self.output_handoff {
                    // A prior profile/DSP edit or failed Save can have revoked
                    // the offer while leaving this selection already durable.
                    // An explicit Save may re-offer it, not remint a live ticket.
                    match handoff.status(false) {
                        Ok(status) if status.pending.is_none() => match handoff.offer_saved(&prefs)
                        {
                            Ok(available) => effects.output_offered = available,
                            Err(_) if !compatible => effects.output_offer_unavailable = true,
                            Err(_) => {}
                        },
                        Ok(_) => {}
                        Err(_) => effects.output_offer_unavailable = true,
                    }
                } else if !compatible {
                    self.invalidate_pending_audio_preferences();
                }
                return Ok(SavedPreferences {
                    rack: live_attempt,
                    effects,
                });
            }
            let flags = |p: PcmPrecisionPolicy| (p.widen_8_to_16, p.widen_16_to_24);
            let changed_widening = prior_precision.map(flags) != after_precision.map(flags);
            let mut effects = SaveEffects::default();
            if before.window_titles != after.window_titles {
                effects.immediate.push("window titles");
            }
            if before.stop_after_policy != after.stop_after_policy {
                effects.immediate.push("stop-after behavior");
            }
            if before.prevent_sleep_while_playing != after.prevent_sleep_while_playing {
                effects.immediate.push("sleep-inhibition preference");
            }
            effects.incoming = prior_incoming != crate::incoming::Settings::load(&prefs).ok();
            effects.resume = before.resume_previous != after.resume_previous
                || before.resume_paused != after.resume_paused;
            if before_context != after_context && !compatible {
                effects.restart.push("audio routing or processing");
            }
            let live_appearance = AppearanceSettings {
                playlist_density: after.appearance.playlist_density,
                alternating_rows: after.appearance.alternating_rows,
                ..before.appearance
            };
            if live_appearance != before.appearance {
                effects.immediate.push("playlist row spacing and shading");
            }
            let playlist_appearance = AppearanceSettings {
                selection_palette: after.appearance.selection_palette,
                row_palette: after.appearance.row_palette,
                playlist_detail_palette: after.appearance.playlist_detail_palette,
                ..live_appearance
            };
            if playlist_appearance != live_appearance {
                effects.immediate.push("playlist colors");
            }
            let bars_appearance = AppearanceSettings {
                bar_palette: after.appearance.bar_palette,
                ..playlist_appearance
            };
            if bars_appearance != playlist_appearance {
                effects
                    .immediate
                    .push("seek, volume and equalizer track colors");
            }
            let tabs_appearance = AppearanceSettings {
                tab_palette: after.appearance.tab_palette,
                ..bars_appearance
            };
            if tabs_appearance != bars_appearance {
                effects.immediate.push("playlist tab colors");
            }
            if tabs_appearance.visualization_palette != after.appearance.visualization_palette {
                effects.immediate.push("visualization colors");
            }
            effects.bookmark_policy_changed =
                (
                    before.bookmark_autosave,
                    before.bookmark_min_duration_seconds,
                ) != (after.bookmark_autosave, after.bookmark_min_duration_seconds);
            #[cfg(feature = "medialib")]
            {
                let activation_changed = before.library_enabled != after.library_enabled;
                effects.library_startup_scan_changed =
                    before.scan_library_on_startup != after.scan_library_on_startup;
                if activation_changed
                    || before.library_roots != after.library_roots
                    || before.follow_library_links != after.follow_library_links
                {
                    effects.library_configuration = Some(SavedLibraryConfiguration {
                        enabled: after.library_enabled,
                        activation_changed,
                        roots: after.library_roots.clone(),
                        follow_links: after.follow_library_links,
                    });
                }
            }
            #[cfg(feature = "notifications")]
            {
                effects.notification_policy_changed =
                    (before.notifications, before.notification_templates)
                        != (after.notifications, after.notification_templates);
            }
            effects.next_network_open = network.publish();
            // Publish only to the fenced running owner before making the new
            // offer visible. The offer carries this whole snapshot but opens
            // no device; a concurrent Apply cannot overtake these publications.
            use crate::playback::pending_replaygain::Publication as GainPublication;
            let gain_changed = prior_context.as_ref().map(|context| context.replaygain)
                != saved_context.as_ref().map(|context| context.replaygain);
            let gain_delivery =
                self.output_handoff
                    .as_ref()
                    .zip(owner_ref)
                    .and_then(|(handoff, owner)| {
                        owner.accepts_global_replaygain().then(|| {
                            let desired = saved_context
                                .as_ref()
                                .filter(|context| compatible && context.dsd == DsdMode::Auto)
                                .map(|context| context.replaygain);
                            (
                                desired.is_some(),
                                handoff.publish_replaygain(owner, desired),
                            )
                        })
                    });
            if gain_changed {
                effects.replaygain_note = match gain_delivery {
                    Some((true, Ok(GainPublication::Deferred))) => Some(
                        "ReplayGain applies to eligible PCM, including the current stream when supported.",
                    ),
                    Some((true, Ok(GainPublication::Current))) => Some(
                        "The saved global ReplayGain settings are already current.",
                    ),
                    _ if owner.is_some_and(|owner| owner.profile.is_exact_profile()) => Some(
                        "Global ReplayGain saved. The selected device profile retains its own settings.",
                    ),
                    _ => Some("Global ReplayGain saved, but it is not live for the current output."),
                };
            }
            use crate::playback::pending_dither::Publication as DitherPublication;
            let dither_changed = prior_context.as_ref().map(|context| context.dither)
                != saved_context.as_ref().map(|context| context.dither);
            let dither_delivery =
                self.output_handoff
                    .as_ref()
                    .zip(owner_ref)
                    .and_then(|(handoff, owner)| {
                        owner.accepts_dither().then(|| {
                            let desired = saved_context
                                .as_ref()
                                .filter(|context| compatible && context.dsd == DsdMode::Auto)
                                .map(|context| context.dither);
                            (desired.is_some(), handoff.publish_dither(owner, desired))
                        })
                    });
            if dither_changed {
                effects.dither_note = match dither_delivery {
                    Some((true, Ok(DitherPublication::Deferred))) => Some(
                        "Dither applies to the next eligible new local PCM stream. The current stream is unchanged.",
                    ),
                    Some((true, Ok(DitherPublication::Current))) => Some(
                        "The saved Dither setting is already current.",
                    ),
                    _ => Some("Dither was saved, but is not live for the current output."),
                };
            }
            #[cfg(feature = "dsd")]
            let saved_fir = dsd_pcm_fir(&prefs).ok();
            #[cfg(feature = "dsd")]
            {
                use crate::playback::pending_dsd_fir::Publication;
                let changed = prior_fir != saved_fir;
                let proposed = saved_context
                    .as_ref()
                    .filter(|context| compatible && context.dsd == DsdMode::Auto)
                    .map(|context| context.dsd_to_pcm);
                let disposition = next_dsd_fir.map(|mailbox| {
                    if let Some(options) = proposed {
                        mailbox.publish(options)
                    } else {
                        mailbox.cancel_pending().map(|()| Publication::Current)
                    }
                });
                if proposed.is_some()
                    && matches!(disposition.as_ref(), Some(Ok(Publication::Deferred)))
                    && (changed || before_context != after_context)
                {
                    effects.next_dsd_fir = true;
                } else if changed
                    && (proposed.is_none()
                        || !disposition.as_ref().is_some_and(|state| state.is_ok()))
                {
                    effects.dsd_fir_unavailable = true;
                }
            }
            if let Some(mailbox) = next_pcm_plan {
                use crate::playback::pending_pcm_plan::{PcmFormatRequest, Publication};
                let proposed = saved_context
                    .as_ref()
                    .filter(|_| compatible)
                    .map(|context| PcmFormatRequest {
                        rate: context.pcm_rate,
                        precision: context.pcm_precision,
                    });
                let format = |context: &LiveContext| {
                    (context.pcm_rate, context.pcm_precision.override_precision)
                };
                let changed_format =
                    prior_context.as_ref().map(format) != saved_context.as_ref().map(format);
                let published = mailbox.publish(proposed);
                if proposed.is_some() && matches!(published.as_ref(), Ok(Publication::Deferred)) {
                    effects.forced_depth = changed_widening
                        && after_precision.is_some_and(|p| p.override_precision.is_some());
                    effects.next_widening = changed_widening && !effects.forced_depth;
                    effects.next_pcm_format = changed_format || !changed_widening;
                } else if (changed_format || changed_widening)
                    && (proposed.is_none() || published.is_err())
                {
                    effects.pcm_format_unavailable = true;
                }
            } else {
                let proposed = after_precision
                    .filter(|policy| compatible && policy.override_precision.is_none());
                let published = next_pcm_widening.and_then(|mailbox| mailbox.publish(proposed));
                if changed_widening {
                    effects.next_widening = published == Some(true);
                    effects.forced_depth =
                        after_precision.is_some_and(|p| p.override_precision.is_some());
                    if !effects.forced_depth && (proposed.is_none() || published.is_none()) {
                        effects.restart.push("PCM widening");
                    }
                } else if before_context != after_context && published == Some(true) {
                    effects.next_widening = true;
                }
            }
            if let Some(handoff) = &self.output_handoff {
                match handoff.offer_saved(&prefs) {
                    Ok(true) => {
                        effects.output_offered = true;
                        // The explicit stopped route change will install these
                        // saved audio settings together, not on the old route.
                        effects.restart.retain(|reason| {
                            !matches!(*reason, "audio routing or processing" | "PCM widening")
                        });
                        effects.pcm_format_unavailable = false;
                        #[cfg(feature = "dsd")]
                        {
                            effects.dsd_fir_unavailable = false;
                        }
                    }
                    Ok(false) => {}
                    Err(_) if !compatible => effects.output_offer_unavailable = true,
                    Err(_) => {}
                }
            }
            Ok(SavedPreferences {
                rack: if effects.output_offered {
                    SavedRack::ClearPending
                } else {
                    live_attempt
                },
                effects,
            })
        }

        pub(crate) fn converter_presets_path(&self) -> PathBuf {
            self.path.with_file_name("wave-presets")
        }

        pub fn dsp_presets(&self) -> io::Result<Vec<DspPresetInfo>> {
            let prefs = Preferences::load(&self.path)?;
            let catalog = crate::dsp_settings::named::Catalog::load(&prefs)?;
            Ok(dsp_preset_rows(&catalog))
        }

        pub fn dsp_preset_save_current(
            &self,
            name: &str,
            replace: Option<u64>,
        ) -> io::Result<Vec<DspPresetInfo>> {
            let mut prefs = Preferences::load(&self.path)?;
            let mut catalog = crate::dsp_settings::named::Catalog::load(&prefs)?;
            catalog.save_current(&prefs, name, replace)?;
            catalog.store(&mut prefs);
            prefs.save(&self.path)?;
            Ok(dsp_preset_rows(&catalog))
        }

        pub(crate) fn dsp_preset_apply_with_effect(
            &self,
            name: &str,
            generation: u64,
        ) -> io::Result<(DspSettings, DspApplyEffect)> {
            let original = Preferences::load(&self.path)?;
            let mut prefs = original.clone();
            let catalog = crate::dsp_settings::named::Catalog::load(&prefs)?;
            // Validate the generation, canonical fields and active FIR
            // before revoking any existing offer or attempting persistence.
            catalog.apply(&mut prefs, name, generation)?;
            let owner = self
                .output_handoff
                .as_ref()
                .and_then(|handoff| handoff.live_selection().ok())
                .map(|(owner, _)| owner);
            if prefs != original {
                // FileControl serializes preference writes. Fence the old
                // exact recipe immediately before the only durable write.
                self.invalidate_saved_output()?;
                prefs.save(&self.path)?;
            }
            let effect = self
                .output_handoff
                .as_ref()
                .zip(owner.as_ref())
                .and_then(|(handoff, owner)| handoff.offer_saved_dsp(&prefs, owner).ok())
                .unwrap_or(DspApplyEffect::StoredOnly);
            Ok((dsp_settings_snapshot(&prefs), effect))
        }

        pub fn dsp_preset_remove(
            &self,
            name: &str,
            generation: u64,
        ) -> io::Result<Vec<DspPresetInfo>> {
            let mut prefs = Preferences::load(&self.path)?;
            let mut catalog = crate::dsp_settings::named::Catalog::load(&prefs)?;
            catalog.remove(name, generation)?;
            catalog.store(&mut prefs);
            prefs.save(&self.path)?;
            Ok(dsp_preset_rows(&catalog))
        }

        pub fn load_playback_follow(&self) -> io::Result<ddb_gtk4::files::PlaybackFollowSettings> {
            Ok(playback_follow(&Preferences::load(&self.path)?))
        }

        pub fn save_playback_follow(
            &self,
            value: ddb_gtk4::files::PlaybackFollowSettings,
        ) -> io::Result<ddb_gtk4::files::PlaybackFollowSettings> {
            let mut prefs = Preferences::load(&self.path)?;
            prefs.set(Some(PLAYBACK_FOLLOW), "cursor", value.cursor.into());
            prefs.set(Some(PLAYBACK_FOLLOW), "scroll", value.scroll.into());
            prefs.save(&self.path)?;
            Ok(value)
        }

        pub fn load_graphic_equalizer(&self) -> io::Result<ddb_core::track_eq::GlobalSuperEq> {
            ddb_core::track_eq::GlobalSuperEq::from_preferences(&Preferences::load(&self.path)?)
        }

        pub fn save_graphic_equalizer(
            &self,
            settings: ddb_core::track_eq::GlobalSuperEq,
        ) -> io::Result<()> {
            let mut prefs = Preferences::load(&self.path)?;
            settings.write_preferences(&mut prefs)?;
            prefs.save(&self.path)
        }

        pub fn load_device_profile(
            &self,
            backend: AudioBackend,
            device: String,
        ) -> io::Result<(device_profiles::DeviceProfile, bool, bool)> {
            let key = profile_key(backend, device)?;
            let mut prefs = Preferences::load(&self.path)?;
            let profiles = DeviceProfiles::from_preferences(&prefs)?;
            if let Some(profile) = profiles.get(&key) {
                return Ok((profile.clone(), profiles.dop_confirmed(&key), true));
            }
            // Use the legacy settings only to seed a draft, never to copy
            // a grant. An unconfirmed legacy mode cannot open a new route.
            let draft = profiles
                .resolve(key.backend(), Some(key.id()), &prefs)
                .or_else(|_| {
                    prefs.set(Some("output"), "dsd_mode", "auto".into());
                    profiles.resolve(key.backend(), Some(key.id()), &prefs)
                })
                .map_err(io::Error::other)?;
            Ok((draft.profile().clone(), false, false))
        }

        pub fn save_device_profile(
            &self,
            backend: AudioBackend,
            device: String,
            profile: device_profiles::DeviceProfile,
            dop_confirmed: bool,
        ) -> io::Result<()> {
            let key = profile_key(backend, device)?;
            if profile.dsd_mode == DsdOutputMode::Dop && !dop_confirmed {
                return Err(error(
                    "Confirm DoP for this exact output device before saving",
                ));
            }
            let grant = profile.dsd_mode == DsdOutputMode::Dop && dop_confirmed;
            let mut prefs = Preferences::load(&self.path)?;
            let mut profiles = DeviceProfiles::from_preferences(&prefs)?;
            profiles.set_profile(key.clone(), profile)?;
            profiles.set_dop_confirmed(&key, grant)?;
            let before = prefs.clone();
            profiles.write_preferences(&mut prefs)?;
            if prefs != before {
                prefs.save(&self.path)?;
                self.invalidate_pending_audio_preferences();
            }
            Ok(())
        }

        pub fn remove_device_profile(
            &self,
            backend: AudioBackend,
            device: String,
        ) -> io::Result<()> {
            let key = profile_key(backend, device)?;
            let mut prefs = Preferences::load(&self.path)?;
            let mut profiles = DeviceProfiles::from_preferences(&prefs)?;
            if profiles.remove(&key) {
                profiles.write_preferences(&mut prefs)?;
                prefs.save(&self.path)?;
                self.invalidate_pending_audio_preferences();
            }
            Ok(())
        }

        pub fn import_device_peq(
            path: &std::path::Path,
        ) -> io::Result<device_profiles::PeqProfile> {
            use std::io::Read;
            if !path.is_absolute() || !ddb_vfs::local_metadata(path)?.is_file() {
                return Err(error(
                    "Select an existing local EqualizerAPO/AutoEq text file",
                ));
            }
            let canonical = ddb_vfs::canonicalize_local_path(path)?;
            let filename = canonical
                .to_str()
                .ok_or_else(|| error("The PEQ path is not valid UTF-8"))?;
            let mut text = String::new();
            ddb_vfs::open_local_with_metadata(filename)?
                .0
                .take(64 * 1024 + 1)
                .read_to_string(&mut text)?;
            let preset = ddb_audio::PeqPreset::parse_apo(&text).map_err(io::Error::other)?;
            Ok(device_profiles::PeqProfile {
                origin: device_profiles::PeqOrigin::AutoEq,
                preamp_db: preset.preamp_db,
                bands: preset
                    .bands
                    .into_iter()
                    .map(|band| device_profiles::PeqBand {
                        kind: match band.kind {
                            ddb_audio::PeqKind::Peaking => device_profiles::PeqKind::Peaking,
                            ddb_audio::PeqKind::LowShelf => device_profiles::PeqKind::LowShelf,
                            ddb_audio::PeqKind::HighShelf => device_profiles::PeqKind::HighShelf,
                        },
                        enabled: band.enabled,
                        frequency_hz: band.frequency_hz,
                        gain_db: band.gain_db,
                        q: band.q,
                    })
                    .collect(),
            })
        }

        pub fn devices(backend: AudioBackend) -> io::Result<Vec<DeviceChoice>> {
            match output_kind(requested(backend))? {
                #[cfg(feature = "pipewire")]
                Output::PipeWire => {
                    use ddb_plugin_api::AudioOutput;
                    let choices: Vec<_> = ddb_output_pipewire::PipeWireOutput::default()
                        .devices()
                        .map_err(io::Error::other)?
                        .into_iter()
                        .map(|row| DeviceChoice {
                            id: row.id,
                            label: row.name,
                        })
                        .collect();
                    #[cfg(feature = "alsa")]
                    let choices = choices
                        .into_iter()
                        .chain(
                            alsa_choices(Path::new("/proc/asound"))
                                .unwrap_or_default()
                                .into_iter()
                                .take(64)
                                .map(|choice| DeviceChoice {
                                    id: choice.id,
                                    label: format!(
                                        "{} (match ALSA ID through PipeWire)",
                                        choice.label
                                    ),
                                }),
                        )
                        .collect();
                    Ok(choices)
                }
                #[cfg(feature = "alsa")]
                Output::Alsa => {
                    use ddb_plugin_api::AudioOutput;
                    crate::output_binding::policy_alsa_output(false)
                        .devices()
                        .map_err(io::Error::other)
                        .map(|rows| {
                            rows.into_iter()
                                .map(|row| DeviceChoice {
                                    id: row.id,
                                    label: row.name,
                                })
                                .collect()
                        })
                }
                #[cfg(feature = "null-output")]
                Output::Null => Ok(vec![DeviceChoice {
                    id: "null".into(),
                    label: "Null (silent output)".into(),
                }]),
                #[allow(unreachable_patterns)]
                _ => Err(error("The selected backend was not built")),
            }
        }
    }

    #[cfg(feature = "alsa")]
    fn alsa_choices(status_dir: &Path) -> io::Result<Vec<DeviceChoice>> {
        use std::collections::BTreeMap;
        let read = |name| match std::fs::read_to_string(status_dir.join(name)) {
            Ok(data) => Ok(data),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(String::new()),
            Err(err) => Err(err),
        };
        // Inspect kernel status only. ALSA hint enumeration can open card controls.
        let cards = read("cards")?;
        let card_ids: BTreeMap<_, _> = cards
            .lines()
            .filter_map(|line| {
                let (index, rest) = line.split_once('[')?;
                let index: u32 = index.trim().parse().ok()?;
                let (id, _) = rest.split_once(']')?;
                let id = id.trim();
                (!id.is_empty()
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
                .then_some((index, id))
            })
            .collect();
        let pcm = read("pcm")?;
        Ok(pcm
            .lines()
            .filter_map(|line| {
                let (address, info) = line.split_once(':')?;
                let (card, device) = address.split_once('-')?;
                let card: u32 = card.trim().parse().ok()?;
                let device: u32 = device.trim().parse().ok()?;
                let label = info.split(':').next()?.trim();
                if !info.split(':').any(|part| {
                    part.trim()
                        .strip_prefix("playback ")
                        .and_then(|n| n.trim().parse::<u32>().ok())
                        .is_some_and(|n| n > 0)
                }) {
                    return None;
                }
                let card_id = card_ids.get(&card)?;
                Some(DeviceChoice {
                    id: format!("hw:CARD={card_id},DEV={device}"),
                    label: format!("{label} ({card_id})"),
                })
            })
            .collect())
    }

    #[cfg(test)]
    mod profile_tests {
        use super::*;

        #[cfg(feature = "null-output")]
        #[test]
        fn saved_output_requires_literal_backend_and_bound_device() -> io::Result<()> {
            let mut prefs = Preferences::default();
            assert!(saved_sound_target(&prefs)?.is_none());
            prefs.set(Some("output"), "backend", "null".into());
            assert!(saved_sound_target(&prefs)?.is_none());
            prefs.set(Some("output"), "device_backend", "null".into());
            let target = saved_sound_target(&prefs)?.expect("the software endpoint is explicit");
            assert_eq!(target.backend, Output::Null);
            assert_eq!(target.device, "null");
            assert_eq!(target.options.device.as_deref(), Some("null"));
            prefs.set(Some("output"), "device", "unrelated".into());
            assert!(saved_sound_target(&prefs)?.is_none());
            Ok(())
        }

        #[cfg(feature = "pipewire")]
        #[test]
        fn saved_output_never_reinterprets_a_raw_choice_as_ordinary_pcm() -> io::Result<()> {
            let mut prefs = Preferences::default();
            let endpoint = "qa.exact.synthetic";
            prefs.set(Some("output"), "backend", "pipewire".into());
            prefs.set(Some("output"), "device_backend", "pipewire".into());
            prefs.set(Some("output"), "device", endpoint.into());
            let key = device_profiles::DeviceKey::new(OutputBackend::PipeWire, endpoint)?;
            let mut profiles = DeviceProfiles::default();
            profiles.set_profile(key.clone(), device_profiles::DeviceProfile::default())?;
            profiles.write_preferences(&mut prefs)?;
            assert_eq!(
                saved_sound_target(&prefs)?.expect("named PCM sink").device,
                endpoint
            );
            for raw in ["native", "dop"] {
                prefs.set(Some("output"), "dsd_mode", raw.into());
                assert!(saved_sound_target(&prefs)?.is_none());
            }
            prefs.set(Some("output"), "dsd_mode", "auto".into());
            profiles.set_profile(
                key,
                device_profiles::DeviceProfile {
                    bit_perfect: true,
                    ..device_profiles::DeviceProfile::default()
                },
            )?;
            profiles.write_preferences(&mut prefs)?;
            assert!(saved_sound_target(&prefs)?.is_none());
            for alias in ["hw:CARD=Synthetic,DEV=0", "@DEFAULT_AUDIO_SINK@", "default"] {
                prefs.set(Some("output"), "device", alias.into());
                assert!(saved_sound_target(&prefs)?.is_none());
            }
            Ok(())
        }

        #[test]
        fn local_shortcuts_apply_durably_and_invalid_changes_leave_old_settings() -> io::Result<()>
        {
            let root = tempfile::tempdir()?;
            let file = root.path().join("preferences.json");
            let settings = Settings::new(file.clone(), Output::Null);
            assert_eq!(settings.load_hotkeys()?.bindings, hotkeys::defaults());
            assert!(!file.exists());

            let changed = vec![hotkeys::defaults()[0]];
            settings.apply_hotkeys(&changed)?;
            assert_eq!(settings.load_hotkeys()?.bindings, changed);
            assert_eq!(
                shortcut_settings(&Preferences::load(&file)?).bindings,
                changed
            );
            let written = std::fs::read(&file)?;
            assert!(settings.apply_hotkeys(&[changed[0], changed[0]]).is_err());
            assert_eq!(std::fs::read(&file)?, written);
            settings.apply_hotkeys(&[])?;
            assert!(settings.load_hotkeys()?.bindings.is_empty());
            Ok(())
        }

        #[cfg(feature = "null-output")]
        #[test]
        fn appearance_round_trips_only_supported_playlist_display_settings() -> io::Result<()> {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("preferences.json");
            let settings = Settings::new(path.clone(), Output::Null);
            assert_eq!(
                appearance_settings(&Preferences::default()),
                AppearanceSettings::default()
            );
            let mut values = settings.load()?.values;
            values.backend = AudioBackend::Null;
            values.appearance = AppearanceSettings {
                playlist_density: PlaylistDensity::Compact,
                alternating_rows: true,
                ..AppearanceSettings::default()
            };
            settings.save(values.clone())?;
            let saved = Preferences::load(&path)?;
            assert_eq!(appearance_settings(&saved), values.appearance);
            assert_eq!(settings.load()?.values.appearance, values.appearance);

            let mut unknown = saved;
            unknown.set(Some("appearance"), "playlist_density", "unknown".into());
            unknown.set(
                Some("appearance"),
                "alternating_rows",
                "not-a-boolean".into(),
            );
            assert_eq!(appearance_settings(&unknown), AppearanceSettings::default());
            Ok(())
        }

        #[test]
        fn playback_follow_flags_are_independent_with_legacy_defaults() -> io::Result<()> {
            use ddb_gtk4::files::PlaybackFollowSettings;
            let scratch = tempfile::tempdir()?;
            let path = scratch.path().join("preferences.json");
            let service = Settings::new(path.clone(), Output::Null);
            assert_eq!(
                service.load_playback_follow()?,
                PlaybackFollowSettings {
                    cursor: true,
                    scroll: true
                }
            );
            let mut original = Preferences::default();
            original.set(Some("output"), "backend", "unrelated".into());
            original.save(&path)?;
            for (cursor, scroll) in [(false, false), (true, false), (false, true), (true, true)] {
                let value = PlaybackFollowSettings { cursor, scroll };
                assert_eq!(service.save_playback_follow(value)?, value);
                assert_eq!(
                    Settings::new(path.clone(), Output::Null).load_playback_follow()?,
                    value
                );
                assert_eq!(
                    Preferences::load(&path)?.components["output"]["backend"].as_str(),
                    Some("unrelated")
                );
            }
            Ok(())
        }

        #[test]
        fn chosen_colors_persist_together_and_an_invalid_pair_is_not_silently_erased(
        ) -> io::Result<()> {
            use ddb_gtk4::files::PlaylistSelectionPalette as Palette;
            let mut prefs = Preferences::default();
            assert_eq!(selection_palette(&prefs), Palette::ThemeDefault);
            let pair = Palette::parse_pair("#fefefe", "#142540").map_err(io::Error::other)?;
            store_selection_palette(&mut prefs, pair)?;
            assert_eq!(selection_palette(&prefs), pair);
            prefs.set(
                Some("appearance"),
                SELECTION_PALETTE,
                vec!["bad", "#123456"].into(),
            );
            assert_eq!(selection_palette(&prefs), Palette::InvalidSaved);
            store_selection_palette(&mut prefs, Palette::InvalidSaved)?;
            assert_eq!(
                prefs.components["appearance"][SELECTION_PALETTE][0].as_str(),
                Some("bad")
            );
            store_selection_palette(&mut prefs, Palette::ThemeDefault)?;
            assert_eq!(selection_palette(&prefs), Palette::ThemeDefault);
            assert!(store_selection_palette(&mut prefs, Palette::InvalidSaved).is_err());
            Ok(())
        }

        #[test]
        fn playlist_detail_colors_reset_separately_and_preserve_invalid_raw_fields(
        ) -> io::Result<()> {
            use ddb_gtk4::files::{PlaylistDetailColor as Color, PlaylistDetailPalette as Palette};
            let mut prefs = Preferences::default();
            assert_eq!(playlist_detail_palette(&prefs), Palette::default());
            prefs.set(
                Some("appearance"),
                PLAYLIST_DETAIL_PALETTE,
                serde_json::json!(["#aabbcc", 23, "#041e0f"]),
            );
            let existing = playlist_detail_palette(&prefs);
            assert_eq!(existing.column_text, Color::InvalidSaved);
            assert!(matches!(existing.cursor, Color::Custom(_)));
            let changed = Palette {
                group_text: Color::ThemeDefault,
                ..existing
            };
            store_playlist_detail_palette(&mut prefs, changed)?;
            assert_eq!(playlist_detail_palette(&prefs), changed);
            assert_eq!(
                prefs.components["appearance"][PLAYLIST_DETAIL_PALETTE][1].as_u64(),
                Some(23)
            );
            store_playlist_detail_palette(&mut prefs, Palette::default())?;
            assert_eq!(playlist_detail_palette(&prefs), Palette::default());
            assert!(!prefs.components["appearance"].contains_key(PLAYLIST_DETAIL_PALETTE));
            Ok(())
        }

        #[test]
        fn visual_colors_preserve_independent_slots_and_any_unrepaired_raw_value() -> io::Result<()>
        {
            use ddb_gtk4::files::{VisualizationColor as Color, VisualizationPalette as Palette};
            let mut prefs = Preferences::default();
            let desired = Palette::parse_saved("#EEE0FF", "");
            assert!(matches!(desired.base, Color::Custom(_)));
            assert_eq!(desired.background, Color::ThemeDefault);
            store_visualization_palette(&mut prefs, desired)?;
            assert_eq!(visualization_palette(&prefs), desired);
            prefs.set(
                Some("appearance"),
                VISUALIZATION_PALETTE,
                vec!["bad", "#14142C"].into(),
            );
            let damaged = visualization_palette(&prefs);
            assert_eq!(damaged.base, Color::InvalidSaved);
            assert!(matches!(damaged.background, Color::Custom(_)));
            let prior = prefs.components.clone();
            store_visualization_palette(&mut prefs, damaged)?;
            assert_eq!(prefs.components, prior);
            let reset = Palette {
                base: Color::ThemeDefault,
                background: damaged.background,
            };
            store_visualization_palette(&mut prefs, reset)?;
            assert_eq!(visualization_palette(&prefs), reset);
            Ok(())
        }

        #[test]
        fn saves_and_removes_only_the_exact_profile_and_imports_without_applying() -> io::Result<()>
        {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("preferences.json");
            let filter = dir.path().join("eq.txt");
            std::fs::write(
                &filter,
                "Preamp: -3 dB\nFilter 1: ON PK Fc 1000 Hz Gain 4 dB Q 1\n",
            )?;
            let mut prefs = Preferences::default();
            prefs.set(Some("output"), "device", "legacy".into());
            prefs.set(Some("output"), "backend", "pipewire".into());
            prefs.save(&path)?;
            let settings = Settings::new(path.clone(), Output::PipeWire);
            let key = "test.named.sink".to_owned();
            let (mut profile, grant, exists) =
                settings.load_device_profile(AudioBackend::PipeWire, key.clone())?;
            assert!(!grant && !exists);
            let original = std::fs::read(&path)?;
            profile.peq = Some(Settings::import_device_peq(&filter)?);
            assert_eq!(std::fs::read(&path)?, original);
            profile.pre_roll_ms = 219;
            profile.dsd_mode = DsdOutputMode::Dop;
            assert!(settings
                .save_device_profile(AudioBackend::PipeWire, key.clone(), profile.clone(), false)
                .is_err());
            assert_eq!(std::fs::read(&path)?, original);

            settings.save_device_profile(
                AudioBackend::PipeWire,
                key.clone(),
                profile.clone(),
                true,
            )?;
            assert_eq!(
                settings.load_device_profile(AudioBackend::PipeWire, key.clone())?,
                (profile, true, true)
            );
            let (_, next_grant, next_exists) =
                settings.load_device_profile(AudioBackend::PipeWire, "other.sink".into())?;
            assert!(!next_grant && !next_exists);
            settings.remove_device_profile(AudioBackend::PipeWire, key.clone())?;
            assert!(!settings.load_device_profile(AudioBackend::PipeWire, key)?.2);
            let saved = Preferences::load(&path)?;
            assert_eq!(
                saved.components["output"]["device"].as_str(),
                Some("legacy")
            );
            Ok(())
        }
    }

    #[cfg(all(test, feature = "alsa"))]
    mod tests {
        use super::*;

        #[test]
        fn classic_view_preferences_persist_and_reject_invalid_sort_without_rewriting(
        ) -> io::Result<()> {
            use ddb_core::SortDirection;
            use ddb_gtk4::files::CustomPlaylistSortSettings;
            let tmp = tempfile::tempdir()?;
            let path = tmp.path().join("preferences.json");
            let mut prefs = Preferences::default();
            prefs.set(Some("unrelated"), "keep", "sentinel".into());
            prefs.save(&path)?;
            let service = Settings::new(path.clone(), Output::Null);
            assert!(service.status_bar_visible()?);
            assert_eq!(
                service.load_custom_playlist_sort()?,
                CustomPlaylistSortSettings::default()
            );
            service.save_status_bar_visible(false)?;
            let sort = CustomPlaylistSortSettings {
                expression: "%album% - %tracknumber%".into(),
                direction: SortDirection::Descending,
            };
            service.save_custom_playlist_sort(sort.clone())?;
            let before = std::fs::read(&path)?;
            for expression in ["", "$if("] {
                assert!(service
                    .save_custom_playlist_sort(CustomPlaylistSortSettings {
                        expression: expression.into(),
                        direction: SortDirection::Ascending,
                    })
                    .is_err());
            }
            assert_eq!(std::fs::read(&path)?, before);
            let restarted = Settings::new(path.clone(), Output::Null);
            assert!(!restarted.status_bar_visible()?);
            assert_eq!(restarted.load_custom_playlist_sort()?, sort);
            assert_eq!(
                Preferences::load(&path)?.components["unrelated"]["keep"],
                "sentinel"
            );
            Ok(())
        }

        #[test]
        fn prevent_sleep_defaults_to_true_and_respects_explicit_false() {
            let mut prefs = Preferences::default();
            assert!(prevent_sleep(&prefs));
            prefs.set(Some("desktop"), "prevent_sleep_while_playing", false.into());
            assert!(!prevent_sleep(&prefs));
            prefs.set(Some("desktop"), "prevent_sleep_while_playing", true.into());
            assert!(prevent_sleep(&prefs));
        }

        #[test]
        fn ui_chrome_settings_persist_defaults_and_preserve_unrelated_keys() -> io::Result<()> {
            let tmp = tempfile::tempdir()?;
            let path = tmp.path().join("preferences.json");
            let mut prefs = Preferences::default();
            prefs.set(Some("unrelated"), "keep", "sentinel".into());
            prefs.save(&path)?;
            let service = Settings::new(path.clone(), Output::Null);
            assert_eq!(service.ui_chrome_settings()?, UiChromeSettings::default());
            let saved = UiChromeSettings {
                modern_ui: false,
                color_scheme: UiColorScheme::Dark,
                theme_palette: UiThemePalette::Gnome,
                accent_color: UiAccentColor::Green,
                sidebar_visible: false,
                inspector_visible: true,
            };
            service.save_ui_chrome_settings(saved)?;
            let reloaded = Settings::new(path.clone(), Output::Null);
            assert_eq!(reloaded.ui_chrome_settings()?, saved);
            let matrix = UiChromeSettings {
                theme_palette: UiThemePalette::LedMatrix,
                accent_color: UiAccentColor::System,
                ..saved
            };
            reloaded.save_ui_chrome_settings(matrix)?;
            assert_eq!(reloaded.ui_chrome_settings()?, matrix);
            assert_eq!(
                Preferences::load(&path)?.components["unrelated"]["keep"],
                "sentinel"
            );
            Ok(())
        }

        #[cfg(feature = "alsa")]
        #[test]
        fn window_title_formats_save_as_one_validated_pair_without_changing_other_fields(
        ) -> io::Result<()> {
            let tmp = tempfile::tempdir()?;
            let path = tmp.path().join("preferences.json");
            let mut baseline = Preferences::default();
            baseline.set(Some("local_extra"), "keep", "sentinel".into());
            baseline.save(&path)?;
            let service = Settings::new(path.clone(), Output::Null);
            let mut draft = service.load()?.values;
            assert_eq!(draft.window_titles, TitleFormats::default());
            draft.window_titles = TitleFormats {
                playing: "%artist% - %title%".into(),
                stopped: "Idle - %_playlist_name%".into(),
            };
            service.save(draft.clone())?;
            assert_eq!(service.load_window_titles()?, draft.window_titles);
            assert_eq!(
                Preferences::load(&path)?.components["local_extra"]["keep"],
                "sentinel"
            );
            let original = std::fs::read(&path)?;
            draft.window_titles.playing = "$if(%artist%,".into();
            assert!(service
                .save(draft.clone())
                .unwrap_err()
                .to_string()
                .contains("invalid expression"));
            assert_eq!(std::fs::read(&path)?, original);
            draft.window_titles.playing = "May not save independently".into();
            draft.window_titles.stopped = "%title%".into();
            assert!(service
                .save(draft)
                .unwrap_err()
                .to_string()
                .contains("Stopped window title"));
            assert_eq!(std::fs::read(&path)?, original);
            let restarted = Settings::new(path, Output::Null);
            assert_eq!(
                restarted.load_window_titles()?.playing,
                "%artist% - %title%"
            );
            Ok(())
        }

        #[cfg(feature = "notifications")]
        #[test]
        fn notification_templates_persist_without_opt_in_and_invalid_save_is_atomic(
        ) -> io::Result<()> {
            let tmp = tempfile::tempdir()?;
            let path = tmp.path().join("preferences.json");
            let service = Settings::new(path.clone(), Output::Null);
            let mut draft = service.load()?.values;
            assert!(!draft.notifications);
            draft.notification_templates.title = "Now: %title%".into();
            draft.notification_templates.body = "%artist%$crlf()%album%".into();
            service.save(draft.clone())?;
            let loaded = Settings::new(path.clone(), Output::Null).load()?.values;
            assert_eq!(loaded.notification_templates, draft.notification_templates);
            assert!(!loaded.notifications);
            let saved = std::fs::read(&path)?;
            draft.notification_templates.title = "Do not persist".into();
            draft.notification_templates.body = "%queue_index%".into();
            draft.notifications = true;
            assert!(service
                .save(draft)
                .unwrap_err()
                .to_string()
                .contains("queue_index"));
            assert_eq!(std::fs::read(path)?, saved);
            Ok(())
        }

        #[test]
        fn lists_playback_alsa_devices_without_opening_them() -> io::Result<()> {
            let scratch = tempfile::tempdir()?;
            std::fs::write(scratch.path().join("cards"), "  2 [USB_DAC        ]: USB-Audio - Example\n                      Example at usb\n")?;
            std::fs::write(scratch.path().join("pcm"), "02-03: Example headphones : Example headphones : playback 1\n02-04: Microphone : Microphone : capture 1\n")?;
            let devices = alsa_choices(scratch.path())?;
            assert_eq!(devices.len(), 1);
            assert_eq!(devices[0].id, "hw:CARD=USB_DAC,DEV=3");
            assert_eq!(devices[0].label, "Example headphones (USB_DAC)");
            Ok(())
        }

        #[test]
        fn dsp_rack_preferences_keep_order_and_refuse_missing_payload_or_duplicate(
        ) -> io::Result<()> {
            use DspRackStage::*;
            let mut prefs = Preferences::default();
            let first = DspRackSetting::Custom(vec![Bs2b, GraphicEq, ParametricEq]);
            assert_eq!(dsp_rack_model(&prefs), DspRackSetting::Automatic);
            store_dsp_rack(&mut prefs, &first, None, None)?;
            assert_eq!(dsp_rack_model(&prefs), first);
            for impossible in [
                DspRackSetting::Custom(vec![Fir]),
                DspRackSetting::Custom(vec![Bs2b, Bs2b]),
            ] {
                assert!(store_dsp_rack(&mut prefs, &impossible, None, None).is_err());
                assert_eq!(dsp_rack_model(&prefs), first);
            }
            let empty = DspRackSetting::Custom(Vec::new());
            store_dsp_rack(&mut prefs, &empty, None, None)?;
            assert_eq!(dsp_rack_model(&prefs), empty);
            prefs.set(Some("dsp"), "rack", "bad shape".into());
            let damaged = dsp_rack_model(&prefs);
            assert!(matches!(damaged, DspRackSetting::Invalid(_)));
            store_dsp_rack(&mut prefs, &damaged, None, None)?;
            assert_eq!(prefs.components["dsp"]["rack"].as_str(), Some("bad shape"));
            store_dsp_rack(&mut prefs, &DspRackSetting::Automatic, None, None)?;
            assert_eq!(dsp_rack_model(&prefs), DspRackSetting::Automatic);
            Ok(())
        }

        #[cfg(any(feature = "pipewire", feature = "alsa", feature = "null-output"))]
        #[test]
        fn first_rack_only_save_canonicalizes_pristine_audio_defaults() -> io::Result<()> {
            let scratch = tempfile::tempdir()?;
            let file = scratch.path().join("preferences.json");
            let pristine = Preferences::default();
            pristine.save(&file)?;
            let actual_backend = output_kind(None)?;
            let settings = Settings::new(file.clone(), actual_backend)
                .with_dsp_startup_context(&pristine, true);

            let mut draft = settings.load()?.values;
            assert_eq!(draft.backend, AudioBackend::Auto);
            assert_eq!(draft.device, None);
            assert_eq!(draft.dsp.rack, DspRackSetting::Automatic);
            draft.dsp.rack = DspRackSetting::Custom(vec![DspRackStage::GraphicEq]);
            assert!(matches!(
                settings.save_with_live_rack(draft, true)?,
                SavedRack::Eligible(_)
            ));
            let saved = Preferences::load(&file)?;
            assert_eq!(saved.components["output"]["backend"].as_str(), Some("auto"));
            assert_eq!(saved.components["output"]["dither"].as_str(), Some("off"));
            assert_eq!(
                saved.components["replaygain"]["processing"].as_str(),
                Some("none")
            );
            assert_eq!(live_context(&pristine)?, live_context(&saved)?);
            let mut explicit_defaults = saved.clone();
            explicit_defaults.set(Some(PCM_RATE_COMPONENT), "mode", "original".into());
            explicit_defaults.set(Some(PCM_PRECISION_COMPONENT), "widen_8_to_16", true.into());
            explicit_defaults.set(
                Some(PCM_PRECISION_COMPONENT),
                "widen_16_to_24",
                false.into(),
            );
            assert_eq!(live_context(&pristine)?, live_context(&explicit_defaults)?);

            let no_live =
                Settings::new(file, actual_backend).with_dsp_startup_context(&saved, false);
            let mut draft = no_live.load()?.values;
            draft.dsp.rack = DspRackSetting::Custom(Vec::new());
            assert!(matches!(
                no_live.save_with_live_rack(draft, true)?,
                SavedRack::RestartRequired
            ));
            Ok(())
        }

        #[cfg(feature = "null-output")]
        #[test]
        fn sound_widening_reports_only_confirmed_latest_settings() -> io::Result<()> {
            let scratch = tempfile::tempdir()?;
            let file = scratch.path().join("preferences.json");
            let mut startup = Preferences::default();
            startup.set(Some("output"), "backend", "null".into());
            startup.save(&file)?;
            let initial = pcm_precision_policy(&startup)?;
            let mailbox = NextPcmWidening::new(initial);
            let settings = Settings::new(file.clone(), Output::Null)
                .with_dsp_startup_context(&startup, true)
                .with_next_pcm_widening(Some(mailbox.clone()));

            let mut draft = settings.load()?.values;
            draft.pcm_precision.widen_16_to_24 = true;
            let saved = settings.save_report(draft.clone(), false)?;
            assert!(saved
                .effects
                .footer(None)
                .contains("next eligible new PCM stream"));
            assert!(!saved.effects.footer(None).contains("Restart"));
            let wire = pcm_precision_policy(&Preferences::load(&file)?)?;
            assert!(wire.widen_16_to_24);
            assert_eq!(mailbox.0.lock().unwrap().pending, Some(wire));
            assert_eq!(mailbox.0.lock().unwrap().installed, initial);
            #[cfg(unix)]
            let inode_before_repeat = {
                use std::os::unix::fs::MetadataExt;
                std::fs::metadata(&file)?.ino()
            };
            assert_eq!(
                settings
                    .save_report(draft.clone(), false)?
                    .effects
                    .footer(None),
                "Saved."
            );

            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                assert_eq!(std::fs::metadata(&file)?.ino(), inode_before_repeat);
            }
            let mut invalid = draft.clone();
            invalid.network_user_agent = Some("invalid\nagent".into());
            invalid.pcm_precision.widen_16_to_24 = false;
            assert!(settings.save_report(invalid, false).is_err());
            assert_eq!(pcm_precision_policy(&Preferences::load(&file)?)?, wire);
            assert_eq!(mailbox.0.lock().unwrap().pending, Some(wire));

            // An intervening clock/routing change cannot smuggle in the saved width.
            let mut changed_clock = draft.clone();
            changed_clock.pcm_rate = PcmRateSetting::Fixed(96_000);
            assert!(settings
                .save_report(changed_clock, false)?
                .effects
                .footer(None)
                .contains("Restart the player to apply: audio routing or processing."));
            assert_eq!(mailbox.0.lock().unwrap().pending, None);

            // Restore the exact startup route; the still-desired widening can
            // now be queued. Reverting the toggle cancels it without a restart.
            let reverted = settings
                .save_report(draft.clone(), false)?
                .effects
                .footer(None);
            assert!(
                reverted.contains("next eligible new PCM stream"),
                "{reverted}"
            );
            assert!(!reverted.contains("Restart"), "{reverted}");
            draft.pcm_precision.widen_16_to_24 = false;
            assert_eq!(
                settings.save_report(draft, false)?.effects.footer(None),
                "Saved."
            );
            assert_eq!(mailbox.0.lock().unwrap().pending, None);
            Ok(())
        }

        #[cfg(feature = "null-output")]
        #[test]
        fn sound_save_reports_independently_applied_future_and_restart_groups() -> io::Result<()> {
            let scratch = tempfile::tempdir()?;
            let file = scratch.path().join("preferences.json");
            let mut startup = Preferences::default();
            startup.set(Some("output"), "backend", "null".into());
            startup.save(&file)?;
            let settings =
                Settings::new(file, Output::Null).with_dsp_startup_context(&startup, true);
            let mut edit = settings.load()?.values;
            edit.window_titles.stopped = "Stopped player".into();
            edit.incoming_files.enqueue_by_default = true;
            edit.network_user_agent = Some("Local Player/1.0".into());
            edit.pcm_precision.widen_16_to_24 = true;
            let result = settings.save_report(edit.clone(), false)?;
            let footer = result.effects.footer(None);
            assert!(footer.contains("Applied now: window titles."));
            assert!(footer.contains("Incoming files settings apply to future opens."));
            assert!(footer.contains("Network settings apply to the next newly opened media source. Existing streams are unchanged."));
            assert!(footer.contains("Restart the player to apply: PCM widening."));
            assert!(!footer.contains("next eligible"));
            assert_eq!(
                settings.save_report(edit, false)?.effects.footer(None),
                "Saved."
            );
            Ok(())
        }

        #[cfg(feature = "null-output")]
        #[test]
        fn bookmark_policy_is_acknowledged_only_for_a_persisted_edit() -> io::Result<()> {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("preferences.json");
            let mut prefs = Preferences::default();
            prefs.set(Some("output"), "backend", "null".into());
            prefs.save(&path)?;
            let service = Settings::new(path.clone(), Output::Null).with_bookmarks_available(true);
            let mut edit = service.load()?.values;
            edit.bookmark_autosave = true;
            edit.bookmark_min_duration_seconds = 900;
            let mut first = service.save_report(edit.clone(), false)?.effects;
            assert!(first.bookmark_policy_changed);
            assert_eq!(service.load()?.values.bookmark_min_duration_seconds, 900);
            assert!(service.load()?.values.bookmark_autosave);
            assert!(!first.footer(None).contains("Restart"));
            first.bookmark_policy = Some(crate::bookmarks::PolicyApply::NextEligible);
            assert!(first.footer(None).contains("next eligible track"));
            let same = service.save_report(edit.clone(), false)?.effects;
            assert!(!same.bookmark_policy_changed);
            assert_eq!(same.footer(None), "Saved.");
            edit.bookmark_min_duration_seconds = 1;
            assert!(service.save_report(edit, false).is_err());
            assert_eq!(service.load()?.values.bookmark_min_duration_seconds, 900);
            Ok(())
        }

        #[cfg(feature = "null-output")]
        fn assert_two_save_live_fence(
            change: impl FnOnce(&mut PreferencesValues),
            restarted_backend: Output,
        ) -> io::Result<()> {
            let scratch = tempfile::tempdir()?;
            let file = scratch.path().join("preferences.json");
            let bootstrap = Settings::new(file.clone(), Output::Null);
            let mut values = bootstrap.load()?.values;
            values.backend = AudioBackend::Null;
            bootstrap.save(values)?;
            let startup = Preferences::load(&file)?;
            let settings =
                Settings::new(file.clone(), Output::Null).with_dsp_startup_context(&startup, true);
            let mut updated = settings.load()?.values;
            change(&mut updated);
            assert!(matches!(
                settings.save_with_live_rack(updated, true)?,
                SavedRack::ClearPending
            ));
            let mut later = settings.load()?.values;
            later.dsp.rack = DspRackSetting::Custom(vec![DspRackStage::GraphicEq]);
            assert!(matches!(
                settings.save_with_live_rack(later, true)?,
                SavedRack::RestartRequired
            ));

            let restarted = Settings::new(file.clone(), restarted_backend)
                .with_dsp_startup_context(&Preferences::load(&file)?, true);
            let mut rack_only = restarted.load()?.values;
            rack_only.dsp.rack = DspRackSetting::Custom(Vec::new());
            assert!(matches!(
                restarted.save_with_live_rack(rack_only, true)?,
                SavedRack::Eligible(_)
            ));
            Ok(())
        }

        #[cfg(feature = "null-output")]
        #[test]
        fn live_rack_save_cannot_reuse_a_pre_restart_rate_or_precision() -> io::Result<()> {
            assert_two_save_live_fence(
                |v| v.pcm_rate = PcmRateSetting::Fixed(96_000),
                Output::Null,
            )?;
            assert_two_save_live_fence(
                |v| v.pcm_precision.override_precision = Some(PcmPrecisionOverride::S24),
                Output::Null,
            )
        }

        #[cfg(all(feature = "null-output", feature = "pipewire"))]
        #[test]
        fn live_rack_save_cannot_reuse_a_pre_restart_selected_output() -> io::Result<()> {
            // A plain test name, not an ALSA alias. Preferences never query
            // a graph or open a device for this fixture.
            assert_two_save_live_fence(
                |v| {
                    v.backend = AudioBackend::PipeWire;
                    v.device = Some("synthetic.named.sink".into());
                },
                Output::PipeWire,
            )
        }

        #[cfg(any(feature = "pipewire", feature = "alsa", feature = "null-output"))]
        #[test]
        fn invalid_live_profile_or_pcm_value_cannot_masquerade_as_the_running_context(
        ) -> io::Result<()> {
            let scratch = tempfile::tempdir()?;
            let file = scratch.path().join("preferences.json");
            let valid = Preferences::default();
            let actual_backend = output_kind(None)?;
            let settings =
                Settings::new(file.clone(), actual_backend).with_dsp_startup_context(&valid, true);

            let mut broken = valid.clone();
            broken.set(
                Some("device_profiles"),
                "entries_v1",
                "invalid records".into(),
            );
            assert!(live_context(&broken).is_err());
            broken.save(&file)?;
            let mut draft = settings.load()?.values;
            draft.dsp.rack = DspRackSetting::Custom(vec![DspRackStage::GraphicEq]);
            assert!(matches!(
                settings.save_with_live_rack(draft, true)?,
                SavedRack::RestartRequired
            ));
            let invalid_startup =
                Settings::new(file.clone(), actual_backend).with_dsp_startup_context(&broken, true);
            valid.save(&file)?;
            let mut draft = invalid_startup.load()?.values;
            draft.dsp.rack = DspRackSetting::Custom(Vec::new());
            assert!(matches!(
                invalid_startup.save_with_live_rack(draft, true)?,
                SavedRack::RestartRequired
            ));
            let mut malformed = valid;
            malformed.set(Some(PCM_PRECISION_COMPONENT), "override", "s8".into());
            assert!(live_context(&malformed).is_err());
            Ok(())
        }

        #[cfg(feature = "pipewire")]
        #[test]
        fn live_fingerprint_never_equates_an_alsa_alias_or_grant_with_a_named_sink(
        ) -> io::Result<()> {
            let mut prefs = Preferences::default();
            prefs.set(Some("output"), "backend", "pipewire".into());
            prefs.set(Some("output"), "device", "hw:CARD=Fixture,DEV=0".into());
            let alias = live_context(&prefs)?;
            prefs.set(Some("output"), "device", "fixture.named".into());
            let named = live_context(&prefs)?;
            assert_ne!(alias, named);
            prefs.set(
                Some("output"),
                "pipewire_dop_device",
                "fixture.named".into(),
            );
            assert_ne!(named, live_context(&prefs)?);
            prefs.set(
                Some("output"),
                "pipewire_dop_device",
                "hw:CARD=Fixture,DEV=0".into(),
            );
            assert!(live_context(&prefs).is_err());
            Ok(())
        }

        #[cfg(feature = "null-output")]
        #[test]
        fn dsp_gui_save_roundtrips_and_rejects_an_unrelated_non_wave_file() -> io::Result<()> {
            let temp = tempfile::tempdir()?;
            let path = temp.path().join("preferences.json");
            let bad = temp.path().join("not-an-impulse.wav");
            let wav = temp.path().join("one-tap.wav");
            std::fs::write(&bad, b"not audio")?;
            // RIFF PCM16, 48000 Hz mono, one positive coefficient.
            let sample: &[u8] = &[
                82, 73, 70, 70, 38, 0, 0, 0, 87, 65, 86, 69, 102, 109, 116, 32, 16, 0, 0, 0, 1, 0,
                1, 0, 128, 187, 0, 0, 0, 119, 1, 0, 2, 0, 16, 0, 100, 97, 116, 97, 2, 0, 0, 0, 0,
                64,
            ];
            std::fs::write(&wav, sample)?;
            let settings = Settings::new(path.clone(), Output::Null);
            let mut values = settings.load()?.values;
            values.backend = AudioBackend::Null;
            values.dsp = DspSettings {
                rack: DspRackSetting::Automatic,
                bs2b: Bs2bSetting::ChuMoy,
                fir_wav: Some(wav.clone()),
                dither: DitherSetting::NoiseShaped,
            };
            settings.save(values.clone())?;
            assert_eq!(settings.load()?.values.dsp, values.dsp);
            values.dsp.fir_wav = Some(bad);
            assert!(settings
                .save(values)
                .unwrap_err()
                .to_string()
                .contains("FIR impulse"));
            assert_eq!(settings.load()?.values.dsp.fir_wav.as_ref(), Some(&wav));
            assert_eq!(std::fs::read(wav)?, sample);
            Ok(())
        }

        #[test]
        fn network_and_stop_after_preferences_roundtrip_without_connecting() -> io::Result<()> {
            let scratch = tempfile::tempdir()?;
            let path = scratch.path().join("preferences.json");
            let settings = Settings::new(path.clone(), Output::Null);
            let mut options = settings.load()?.values;
            options.backend = AudioBackend::Null;
            options.stop_after_policy = ddb_core::StopAfterPolicy {
                track_once: false,
                queue_once: true,
                album_once: false,
            };
            options.network_user_agent = Some("Fixture agent".into());
            options.network_proxy_enabled = true;
            options.network_proxy_endpoint = Some("http://192.0.2.10:8080".into());
            settings.save(options.clone())?;
            let persisted = settings.load()?.values;
            assert_eq!(persisted.stop_after_policy, options.stop_after_policy);
            assert_eq!(persisted.network_user_agent, options.network_user_agent);
            assert_eq!(
                persisted.network_proxy_endpoint,
                options.network_proxy_endpoint
            );
            assert!(persisted.network_proxy_enabled);
            let previous = std::fs::read(&path)?;
            options.network_proxy_endpoint = Some("https://192.0.2.10".into());
            assert!(settings.save(options).is_err());
            assert_eq!(std::fs::read(path)?, previous);
            Ok(())
        }

        #[cfg(all(feature = "pipewire", feature = "null-output"))]
        #[test]
        fn startup_chooses_the_exact_profile_and_never_reuses_dop_confirmation() -> io::Result<()> {
            use device_profiles::{DeviceKey, DeviceProfile};
            let mut prefs = Preferences::default();
            prefs.set(Some("output"), "backend", "pipewire".into());
            prefs.set(Some("output"), "device", "first.sink".into());
            let first = DeviceKey::new(OutputBackend::PipeWire, "first.sink")?;
            let second = DeviceKey::new(OutputBackend::PipeWire, "second.sink")?;
            let mut profiles = DeviceProfiles::default();
            profiles.set_profile(
                first.clone(),
                DeviceProfile {
                    dsd_mode: DsdOutputMode::Dop,
                    bit_perfect: true,
                    pre_roll_ms: 123,
                    ..Default::default()
                },
            )?;
            profiles.set_profile(
                second,
                DeviceProfile {
                    dsd_mode: DsdOutputMode::Native,
                    pre_roll_ms: 417,
                    ..Default::default()
                },
            )?;
            profiles.write_preferences(&mut prefs)?;
            assert!(audio_setup(None, None, &prefs).is_err());
            profiles.set_dop_confirmed(&first, true)?;
            profiles.write_preferences(&mut prefs)?;
            let (_, options, profile) = audio_setup(None, None, &prefs)?;
            assert_eq!(options.dsd_mode, DsdMode::Dop);
            assert_eq!(profile.profile().pre_roll_ms, 123);
            assert!(profile.dop_allowed() && profile.profile().bit_perfect);
            let (_, overridden, exact) =
                audio_setup(Some(Output::PipeWire), Some("second.sink"), &prefs)?;
            assert_eq!(overridden.dsd_mode, DsdMode::Native);
            assert_eq!(exact.profile().pre_roll_ms, 417);
            assert_eq!(
                prefs.components["output"]["device"].as_str(),
                Some("first.sink")
            );
            prefs.set(Some("output"), "device", "second.sink".into());
            let (_, options, profile) = audio_setup(None, None, &prefs)?;
            assert_eq!(options.dsd_mode, DsdMode::Native);
            assert_eq!(profile.profile().pre_roll_ms, 417);
            assert!(!profile.dop_allowed() && !profile.profile().bit_perfect);
            let (_, options, profile) = audio_setup(Some(Output::Null), None, &prefs)?;
            assert_eq!(options.dsd_mode, DsdMode::Auto);
            assert_eq!(profile.profile().pre_roll_ms, 0);
            assert!(!profile.is_exact_profile());
            Ok(())
        }

        #[cfg(feature = "pipewire")]
        #[test]
        fn ordinary_owner_key_ignores_other_profiles_but_preserves_its_own_grant() -> io::Result<()>
        {
            use ddb_core::device_profiles::DeviceProfile;
            let mut prefs = Preferences::default();
            prefs.set(Some("output"), "backend", "pipewire".into());
            prefs.set(Some("output"), "device_backend", "pipewire".into());
            prefs.set(Some("output"), "device", "sink.a".into());
            let owner_key = DeviceKey::new(OutputBackend::PipeWire, "sink.a")?;
            let other_key = DeviceKey::new(OutputBackend::PipeWire, "sink.b")?;
            let initial =
                live_context(&prefs)?.for_current_profile(Output::PipeWire, Some("sink.a"));
            let mut profiles = DeviceProfiles::default();
            profiles.set_profile(
                other_key,
                DeviceProfile {
                    pre_roll_ms: 137,
                    ..Default::default()
                },
            )?;
            profiles.write_preferences(&mut prefs)?;
            let other_saved = live_context(&prefs)?;
            assert_eq!(
                other_saved.for_current_profile(Output::PipeWire, Some("sink.a")),
                initial
            );
            assert_eq!(
                other_saved.for_current_profile(Output::PipeWire, Some("sink.b")),
                other_saved
            );
            profiles.set_profile(owner_key.clone(), DeviceProfile::default())?;
            profiles.write_preferences(&mut prefs)?;
            let current_saved =
                live_context(&prefs)?.for_current_profile(Output::PipeWire, Some("sink.a"));
            assert_ne!(current_saved, initial); // exact profile vs global fallback
            profiles.set_dop_confirmed(&owner_key, true)?;
            profiles.write_preferences(&mut prefs)?;
            assert_ne!(
                live_context(&prefs)?.for_current_profile(Output::PipeWire, Some("sink.a")),
                current_saved
            );
            prefs.set(Some("output"), "device", "sink.a/".into());
            assert!(saved_sound_target(&prefs)?.is_none());
            Ok(())
        }

        #[cfg(all(feature = "null-output", feature = "medialib"))]
        #[test]
        fn library_activation_and_disabled_scope_are_published_after_preferences_save(
        ) -> io::Result<()> {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("preferences.json");
            let settings = Settings::new(path.clone(), Output::Null);
            let mut values = settings.load()?.values;
            values.library_enabled = false;
            let disabled = settings.save_report(values, false)?;
            let config = disabled.effects.library_configuration.unwrap();
            assert!(!config.enabled && config.activation_changed);
            assert!(!library_enabled(&Preferences::load(&path)?));

            let mut values = settings.load()?.values;
            let new_root = dir.path().join("future music");
            values.library_roots = vec![new_root.clone()];
            values.follow_library_links = true;
            let edited = settings.save_report(values, false)?;
            let config = edited.effects.library_configuration.unwrap();
            assert!(!config.enabled && !config.activation_changed && config.follow_links);
            assert_eq!(config.roots, [new_root.clone()]);

            let mut values = settings.load()?.values;
            values.library_enabled = true;
            values.scan_library_on_startup = !values.scan_library_on_startup;
            let enabled = settings.save_report(values, false)?;
            assert!(!enabled.effects.footer(None).contains("Restart"));
            assert!(enabled.effects.library_startup_scan_changed);
            let config = enabled.effects.library_configuration.unwrap();
            assert!(config.enabled && config.activation_changed && config.follow_links);
            assert_eq!(config.roots, [new_root]);
            assert!(library_enabled(&Preferences::load(&path)?));
            assert!(settings
                .save_report(settings.load()?.values, false)?
                .effects
                .library_configuration
                .is_none());
            Ok(())
        }

        #[cfg(all(feature = "null-output", feature = "alsa", feature = "dsd"))]
        #[test]
        fn saves_settings_and_matches_explicit_startup_precedence() -> io::Result<()> {
            let scratch = tempfile::tempdir()?;
            let path = scratch.path().join("config/preferences.json");
            let mut initial = Preferences::default();
            initial.set(Some("future"), "unrelated", true.into());
            initial.save(&path)?;
            let before = Settings::new(path.clone(), Output::Null);
            let mut values = before.load()?.values;
            values.backend = AudioBackend::Alsa;
            values.device = Some("hw:CARD=Example,DEV=0".into());
            values.dsd = DsdSetting::Dop;
            values.resume_previous = true;
            values.resume_paused = true;
            values.scan_library_on_startup = false;
            values.follow_library_links = true;
            values.notifications = true;
            values.rg_source = ReplayGainSourceSetting::PlaybackOrder;
            values.rg_processing = ReplayGainProcessingSetting::GainAndPreventClipping;
            values.rg_preamp_db = -3.0;
            values.rg_missing_preamp_db = -6.0;
            if cfg!(feature = "medialib") {
                values.library_enabled = false;
                values.library_roots = vec![scratch.path().join("music")];
            }
            before.save(values)?;
            let after = Settings::new(path.clone(), Output::Alsa);
            let prefs = Preferences::load(&path)?;
            assert_eq!(resume_requested(&prefs), Some(true));
            assert!(after.load()?.values.resume_paused);
            assert_eq!(after.load()?.values.backend, AudioBackend::Alsa);
            assert_eq!(after.load()?.current_backend, AudioBackend::Alsa);
            assert_eq!(after.load()?.values.rg_missing_preamp_db, -6.0);
            let gain = ReplayPreferences::load(&prefs);
            assert_eq!(
                gain.for_playback(ShuffleMode::None).unwrap().mode,
                ddb_audio::ReplayGainMode::Album
            );
            assert_eq!(
                gain.for_playback(ShuffleMode::Tracks).unwrap().mode,
                ddb_audio::ReplayGainMode::Track
            );
            #[cfg(feature = "medialib")]
            {
                assert!(!library_enabled(&prefs));
                assert_eq!(
                    after.load()?.values.library_roots,
                    [scratch.path().join("music")]
                );
            }
            assert_eq!(
                prefs.components["future"]["unrelated"].as_bool(),
                Some(true)
            );
            let (backend, audio, _) = audio_setup(None, None, &prefs)?;
            assert_eq!(backend, Output::Alsa);
            assert_eq!(audio.device.as_deref(), Some("hw:CARD=Example,DEV=0"));
            assert_eq!(audio.dsd_mode, DsdMode::Dop);
            let (backend, overridden, _) = audio_setup(Some(Output::Null), None, &prefs)?;
            assert_eq!(backend, Output::Null);
            assert_eq!(overridden.device, None);
            assert_eq!(overridden.dsd_mode, DsdMode::Auto);
            let mut invalid = after.load()?.values;
            invalid.device = Some("plughw:0,0".into());
            assert!(after.save(invalid).is_err());
            assert_eq!(Preferences::load(&path)?, prefs);
            Ok(())
        }

        #[cfg(all(feature = "pipewire", feature = "dsd"))]
        #[test]
        fn pipewire_forced_dsd_needs_an_exact_endpoint_and_dop_confirmation() -> io::Result<()> {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("preferences.json");
            let store = Settings::new(path.clone(), Output::PipeWire);
            let mut settings = store.load()?.values;
            settings.backend = AudioBackend::PipeWire;
            settings.dsd = DsdSetting::Native;
            for alias in ["default", "@DEFAULT_AUDIO_SINK@", "1234", ""] {
                settings.device = Some(alias.into());
                assert!(store.save(settings.clone()).is_err());
            }
            settings.device = Some("test.output.dsd".into());
            settings.pipewire_dop_confirmed = false;
            store.save(settings.clone())?;
            assert_eq!(
                audio_setup(None, None, &Preferences::load(&path)?)?
                    .1
                    .dsd_mode,
                DsdMode::Native
            );

            settings.dsd = DsdSetting::Dop;
            assert!(store.save(settings.clone()).is_err());
            settings.pipewire_dop_confirmed = true;
            store.save(settings.clone())?;
            let mut prefs = Preferences::load(&path)?;
            let (backend, options, _) = audio_setup(None, None, &prefs)?;
            assert_eq!(backend, Output::PipeWire);
            assert_eq!(options.dsd_mode, DsdMode::Dop);
            assert_eq!(options.device.as_deref(), Some("test.output.dsd"));
            prefs.set(Some("output"), "device", "changed.output".into());
            assert!(audio_setup(None, None, &prefs).is_err());

            settings.dsd = DsdSetting::Auto;
            store.save(settings)?;
            assert!(!store.load()?.values.pipewire_dop_confirmed);
            assert_eq!(
                audio_setup(None, None, &Preferences::load(&path)?)?
                    .1
                    .dsd_mode,
                DsdMode::Auto
            );
            Ok(())
        }
    }
}

#[cfg(feature = "gtk4")]
pub use gtk_settings::{appearance_settings, shortcut_settings, Settings};
#[cfg(feature = "gtk4")]
pub(crate) use gtk_settings::{saved_sound_target, SavedRack, SavedSoundTarget};
#[cfg(feature = "gtk4")]
pub(crate) use gtk_settings::{set_window_title, window_title_value, window_titles};

#[cfg(all(test, feature = "pipewire"))]
mod alias_profile_tests {
    use super::*;

    #[test]
    fn resolved_alias_keeps_selected_mode_but_never_transfers_dop_consent() -> io::Result<()> {
        let mut prefs = Preferences::default();
        let alias = "hw:CARD=Fixture,DEV=0";
        prefs.set(Some("output"), "device_backend", "pipewire".into());
        prefs.set(Some("output"), "device", alias.into());
        prefs.set(Some("output"), "dsd_mode", "native".into());
        let (_, options) = requested_audio(Some(Output::PipeWire), None, &prefs)?;
        let opts = |node: &str| PlaybackOptions {
            device: Some(node.to_owned()),
            ..options.clone()
        };
        let first = "alsa_output.synthetic.fixture";
        let other = "alsa_output.synthetic.other";
        let effective = alias_profile(&prefs, alias, first);
        let (ready, _) = profile_audio(Output::PipeWire, opts(first), &effective)?;
        assert_eq!(ready.dsd_mode, DsdMode::Native);
        prefs.set(Some("output"), "dsd_mode", "dop".into());
        prefs.set(Some("output"), "pipewire_dop_device", alias.into());
        let effective = alias_profile(&prefs, alias, first);
        assert!(profile_audio(Output::PipeWire, opts(first), &effective).is_err());
        prefs.set(Some("output"), "pipewire_dop_device", first.into());
        let effective = alias_profile(&prefs, alias, first);
        let (ready, allowed) = profile_audio(Output::PipeWire, opts(first), &effective)?;
        assert_eq!(ready.dsd_mode, DsdMode::Dop);
        assert!(allowed.dop_allowed());
        let effective = alias_profile(&prefs, alias, other);
        assert!(profile_audio(Output::PipeWire, opts(other), &effective).is_err());
        Ok(())
    }
}

#[cfg(any(feature = "dsd", feature = "gtk4"))]
pub(crate) fn sacd_area(prefs: &ddb_core::config::Preferences) -> ddb_plugin_api::SacdAreaPreference {
    use ddb_plugin_api::SacdAreaPreference::*;
    match prefs
        .components
        .get("decoders")
        .and_then(|settings| settings.get("sacd_area"))
        .and_then(|value| value.as_str())
    {
        Some("stereo") => Stereo,
        Some("multichannel") => Multichannel,
        _ => Automatic,
    }
}

#[cfg(all(test, feature = "gtk4"))]
mod replaygain_protection_tests {
    use super::*;

    #[test]
    fn old_peak_policy_is_unchanged_and_limiter_requires_an_active_stage() {
        let mut prefs = Preferences::default();
        prefs.set(Some("replaygain"), "source", "track".into());
        prefs.set(Some("replaygain"), "processing", "gain_and_prevent_clipping".into());
        let mut tags = ddb_plugin_api::TagMap::new();
        tags.insert("REPLAYGAIN_TRACK_GAIN".into(), vec!["6 dB".into()]);
        tags.insert("REPLAYGAIN_TRACK_PEAK".into(), vec!["0.9".into()]);
        let adjustment = |policy: ReplayPreferences, has_stage| {
            policy.for_plan(ShuffleMode::None, has_stage).unwrap().resolve(&tags).apply(0.5)
        };
        let peak = ReplayPreferences::load(&prefs);
        assert_eq!(adjustment(peak, true), adjustment(peak, false));
        assert!(adjustment(peak, false) < 0.6);
        prefs.set(Some("replaygain"), "processing", "gain_and_prevent_clipping_with_limiter".into());
        let limiter = ReplayPreferences::load(&prefs);
        assert_eq!(adjustment(limiter, false), adjustment(peak, false));
        assert!(adjustment(limiter, true) > 0.9);
        let fallback = DeviceProfiles::from_preferences(&prefs).unwrap().resolve(
            OutputBackend::Null, None, &prefs,
        ).unwrap();
        assert_eq!(ReplayPreferences::from(fallback.profile().replaygain), limiter);
    }
}
