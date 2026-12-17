//! Durable per-device settings and pure playback-policy resolution.
use crate::config::Preferences;
use ddb_plugin_api::{Encoding, Format, WireEncoding, WireFormat};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, io};

const COMPONENT: &str = "device_profiles";
const KEY: &str = "entries_v1";
const MAX_PROFILES: usize = 64;
pub const MAX_PRE_ROLL_MS: u16 = 1000;
pub const MAX_PEQ_BANDS: usize = 32;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputBackend {
    #[serde(rename = "pipewire")]
    PipeWire,
    Alsa,
    Null,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct DeviceKey {
    backend: OutputBackend,
    id: String,
}

impl DeviceKey {
    pub fn new(backend: OutputBackend, id: impl Into<String>) -> io::Result<Self> {
        let id = id.into();
        let valid = match backend {
            OutputBackend::PipeWire => named_pipewire(&id),
            OutputBackend::Alsa => named_hardware(&id),
            OutputBackend::Null => false,
        };
        if !valid {
            return Err(invalid(
                "profiles require an exact named PipeWire sink or ALSA hw:CARD=name,DEV=n device",
            ));
        }
        Ok(Self { backend, id })
    }

    pub fn backend(&self) -> OutputBackend {
        self.backend
    }

    pub fn id(&self) -> &str {
        &self.id
    }
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

fn device_name(id: &str) -> bool {
    !id.is_empty() && id.len() <= 255 && id.trim() == id && !id.chars().any(char::is_control)
}

fn named_pipewire(id: &str) -> bool {
    device_name(id)
        && !id.starts_with('@')
        && !id.bytes().all(|byte| byte.is_ascii_digit())
        && !["default", "auto", "sysdefault"]
            .iter()
            .any(|alias| id.eq_ignore_ascii_case(alias))
}

fn direct_alsa(id: &str) -> bool {
    device_name(id) && id.strip_prefix("hw:").is_some_and(|name| !name.is_empty())
}

fn named_hardware(id: &str) -> bool {
    device_name(id)
        && id
            .strip_prefix("hw:CARD=")
            .and_then(|value| value.split_once(",DEV="))
            .is_some_and(|(card, device)| {
                !card.is_empty()
                    && card
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                    && card.bytes().any(|byte| byte.is_ascii_alphabetic())
                    && device.parse::<u32>().is_ok_and(|n| device == n.to_string())
            })
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DsdOutputMode {
    #[default]
    Auto,
    Native,
    Dop,
    Pcm,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayGainSource {
    #[default]
    PlaybackOrder,
    Track,
    Album,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayGainProcessing {
    #[default]
    Disabled,
    Gain,
    PreventClipping,
    GainAndPreventClipping,
    PreventClippingWithLimiter,
    GainAndPreventClippingWithLimiter,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReplayGainProfile {
    pub source: ReplayGainSource,
    pub processing: ReplayGainProcessing,
    pub preamp_db: f64,
    pub missing_preamp_db: f64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeqKind {
    Peaking,
    LowShelf,
    HighShelf,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeqBand {
    pub kind: PeqKind,
    pub enabled: bool,
    pub frequency_hz: f64,
    pub gain_db: f64,
    pub q: f64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeqOrigin {
    Manual,
    AutoEq,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeqProfile {
    /// An import source label only. No path or external command is stored.
    pub origin: PeqOrigin,
    pub preamp_db: f64,
    pub bands: Vec<PeqBand>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeviceProfile {
    pub dsd_mode: DsdOutputMode,
    /// Request no PCM processing. This is not evidence about the output graph or DAC.
    pub bit_perfect: bool,
    pub pre_roll_ms: u16,
    pub peq: Option<PeqProfile>,
    pub replaygain: ReplayGainProfile,
}

impl DeviceProfile {
    pub fn validate(&self) -> io::Result<()> {
        if self.pre_roll_ms > MAX_PRE_ROLL_MS {
            return Err(invalid("pre-roll must be between 0 and 1000 ms"));
        }
        if !(-12.0..=12.0).contains(&self.replaygain.preamp_db)
            || !(-12.0..=12.0).contains(&self.replaygain.missing_preamp_db)
        {
            return Err(invalid("ReplayGain preamps must be between -12 and 12 dB"));
        }
        if let Some(peq) = &self.peq {
            if peq.bands.len() > MAX_PEQ_BANDS
                || !(-60.0..=24.0).contains(&peq.preamp_db)
                || peq.bands.iter().any(|band| {
                    !(1.0..=384_000.0).contains(&band.frequency_hz)
                        || !(-36.0..=36.0).contains(&band.gain_db)
                        || !(0.01..=100.0).contains(&band.q)
                })
            {
                return Err(invalid("invalid parametric equalizer preset"));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    backend: OutputBackend,
    id: String,
    profile: DeviceProfile,
    #[serde(default)]
    dop_confirmed: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeviceProfiles(BTreeMap<DeviceKey, Record>);

impl DeviceProfiles {
    /// Load only the typed component; a legacy preferences file has no profiles.
    /// Invalid or ambiguous records are errors, not a reason to silently fall back.
    pub fn from_preferences(prefs: &Preferences) -> io::Result<Self> {
        let Some(entries) = prefs.components.get(COMPONENT).and_then(|m| m.get(KEY)) else {
            return Ok(Self::default());
        };
        let Some(entries) = entries.as_array().filter(|rows| rows.len() <= MAX_PROFILES) else {
            return Err(invalid("invalid or excessive device profiles"));
        };
        let mut result = Self::default();
        for entry in entries {
            if entry
                .pointer("/profile/peq/bands")
                .and_then(Value::as_array)
                .is_some_and(|bands| bands.len() > MAX_PEQ_BANDS)
            {
                return Err(invalid("too many parametric filters"));
            }
            let record: Record = Record::deserialize(entry).map_err(io::Error::other)?;
            let key = DeviceKey::new(record.backend, &record.id)?;
            record.profile.validate()?;
            if result.0.insert(key, record).is_some() {
                return Err(invalid("duplicate device profile"));
            }
        }
        Ok(result)
    }

    /// Store only this component's typed data, keeping the legacy output and other settings.
    pub fn write_preferences(&self, prefs: &mut Preferences) -> io::Result<()> {
        let records: Vec<_> = self.0.values().collect();
        let records = serde_json::to_value(records).map_err(io::Error::other)?;
        prefs.set(Some(COMPONENT), KEY, records);
        Ok(())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&DeviceKey, &DeviceProfile)> {
        self.0.iter().map(|(key, record)| (key, &record.profile))
    }

    pub fn get(&self, key: &DeviceKey) -> Option<&DeviceProfile> {
        self.0.get(key).map(|record| &record.profile)
    }

    pub fn set_profile(&mut self, key: DeviceKey, profile: DeviceProfile) -> io::Result<()> {
        profile.validate()?;
        if let Some(record) = self.0.get_mut(&key) {
            record.profile = profile;
            return Ok(());
        }
        if self.0.len() == MAX_PROFILES {
            return Err(invalid("too many device profiles"));
        }
        let record = Record {
            backend: key.backend,
            id: key.id.clone(),
            profile,
            dop_confirmed: false,
        };
        self.0.insert(key, record);
        Ok(())
    }

    /// The caller must obtain an explicit grant for this exact key; copying
    /// a profile to another endpoint does not copy the grant.
    pub fn set_dop_confirmed(&mut self, key: &DeviceKey, confirmed: bool) -> io::Result<()> {
        let record = self
            .0
            .get_mut(key)
            .ok_or_else(|| invalid("no profile for this endpoint"))?;
        record.dop_confirmed = confirmed;
        Ok(())
    }

    pub fn dop_confirmed(&self, key: &DeviceKey) -> bool {
        self.0.get(key).is_some_and(|record| record.dop_confirmed)
    }

    /// Delete the profile and its grant. Legacy settings are not edited.
    pub fn remove(&mut self, key: &DeviceKey) -> bool {
        self.0.remove(key).is_some()
    }

    /// Select after resolving CLI/default output settings to a requested endpoint.
    /// Names are matched exactly, never by prefix, description, or transient ID.
    pub fn resolve(
        &self,
        backend: OutputBackend,
        id: Option<&str>,
        prefs: &Preferences,
    ) -> Result<ResolvedProfile, ResolveError> {
        if let Some(key) = id.and_then(|id| DeviceKey::new(backend, id).ok()) {
            if let Some(record) = self.0.get(&key) {
                return ResolvedProfile::new(record.profile.clone(), true, record.dop_confirmed);
            }
        }

        let value = |key| prefs.components.get("output").and_then(|m| m.get(key));
        let text = |key| value(key).and_then(Value::as_str);
        let named_backend = match text("device_backend").or_else(|| text("backend")) {
            Some("pipewire") => Some(OutputBackend::PipeWire),
            Some("alsa") => Some(OutputBackend::Alsa),
            Some("null") => Some(OutputBackend::Null),
            _ => None,
        };
        let compatible = named_backend.is_none_or(|saved| saved == backend);
        let old_id = text("device").filter(|id| !id.is_empty());
        let dsd_mode = if compatible && id == old_id {
            match text("dsd_mode") {
                Some("native") => DsdOutputMode::Native,
                Some("dop") => DsdOutputMode::Dop,
                _ => DsdOutputMode::Auto,
            }
        } else {
            DsdOutputMode::Auto
        };
        let direct = match backend {
            OutputBackend::PipeWire => id.is_some_and(named_pipewire),
            OutputBackend::Alsa => id.is_some_and(direct_alsa),
            OutputBackend::Null => false,
        };
        if matches!(dsd_mode, DsdOutputMode::Native | DsdOutputMode::Dop) && !direct {
            return Err(ResolveError::ExplicitDeviceRequired);
        }
        let dop_allowed = direct
            && match backend {
                OutputBackend::PipeWire => compatible && id == text("pipewire_dop_device"),
                // Keep the existing direct-ALSA behavior for legacy settings.
                // This compatibility rule never grants a stored profile.
                OutputBackend::Alsa => true,
                OutputBackend::Null => false,
            };
        ResolvedProfile::new(
            DeviceProfile {
                dsd_mode,
                replaygain: legacy_replaygain(prefs),
                ..DeviceProfile::default()
            },
            false,
            dop_allowed,
        )
    }
}

fn legacy_replaygain(prefs: &Preferences) -> ReplayGainProfile {
    let get = |key| prefs.components.get("replaygain").and_then(|m| m.get(key));
    let name = |key| get(key).and_then(Value::as_str);
    let db = |key| {
        get(key)
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
            .unwrap_or(0.0)
            .clamp(-12.0, 12.0)
    };
    ReplayGainProfile {
        source: match name("source") {
            Some("track") => ReplayGainSource::Track,
            Some("album") => ReplayGainSource::Album,
            _ => ReplayGainSource::PlaybackOrder,
        },
        processing: match name("processing") {
            Some("gain") => ReplayGainProcessing::Gain,
            Some("prevent_clipping") => ReplayGainProcessing::PreventClipping,
            Some("gain_and_prevent_clipping") => ReplayGainProcessing::GainAndPreventClipping,
            Some("prevent_clipping_with_limiter") => ReplayGainProcessing::PreventClippingWithLimiter,
            Some("gain_and_prevent_clipping_with_limiter") => ReplayGainProcessing::GainAndPreventClippingWithLimiter,
            _ => ReplayGainProcessing::Disabled,
        },
        preamp_db: db("preamp_db"),
        missing_preamp_db: db("missing_preamp_db"),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResolveError {
    ExplicitDeviceRequired,
    DopConfirmationRequired,
    TransportDoesNotMatch,
    BitPerfectConversion,
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ExplicitDeviceRequired => "native DSD and DoP require an explicit device",
            Self::DopConfirmationRequired => "DoP is not confirmed for this exact output device",
            Self::TransportDoesNotMatch => {
                "the selected transport does not match the source or profile"
            }
            Self::BitPerfectConversion => "the requested bit-perfect path would require conversion",
        })
    }
}

impl std::error::Error for ResolveError {}

#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedProfile {
    profile: DeviceProfile,
    exact_profile: bool,
    dop_allowed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Processing<'a> {
    /// Bypass every PCM effect, including dither, resampling, and software volume.
    pub bypass_pcm_effects: bool,
    pub peq: Option<&'a PeqProfile>,
    pub replaygain: Option<ReplayGainProfile>,
}

impl ResolvedProfile {
    fn new(
        profile: DeviceProfile,
        exact_profile: bool,
        dop_allowed: bool,
    ) -> Result<Self, ResolveError> {
        if profile.dsd_mode == DsdOutputMode::Dop && !dop_allowed {
            return Err(ResolveError::DopConfirmationRequired);
        }
        Ok(Self {
            profile,
            exact_profile,
            dop_allowed,
        })
    }

    pub fn profile(&self) -> &DeviceProfile {
        &self.profile
    }

    pub fn is_exact_profile(&self) -> bool {
        self.exact_profile
    }

    /// Check before offering DoP as a transport candidate, including in Auto mode.
    pub fn dop_allowed(&self) -> bool {
        self.dop_allowed
            && matches!(
                self.profile.dsd_mode,
                DsdOutputMode::Auto | DsdOutputMode::Dop
            )
    }

    /// Check the chosen transport before rendering. This is a policy decision,
    /// not proof of the effective graph rate, sink volume, or DAC signal.
    pub fn processing_for(
        &self,
        source: Format,
        wire: WireFormat,
    ) -> Result<Processing<'_>, ResolveError> {
        let dsd = source.encoding == Encoding::DsdMsb;
        let actual = match wire.encoding {
            WireEncoding::Dop24PackedLe | WireEncoding::DopS32Le => DsdOutputMode::Dop,
            WireEncoding::NativeDsd { .. } => DsdOutputMode::Native,
            _ => DsdOutputMode::Pcm,
        };
        if (!dsd && actual != DsdOutputMode::Pcm)
            || (dsd
                && self.profile.dsd_mode != DsdOutputMode::Auto
                && self.profile.dsd_mode != actual)
        {
            return Err(ResolveError::TransportDoesNotMatch);
        }
        if actual == DsdOutputMode::Dop && !self.dop_allowed {
            return Err(ResolveError::DopConfirmationRequired);
        }
        if self.profile.bit_perfect && actual == DsdOutputMode::Pcm && !lossless_pcm(source, wire) {
            return Err(ResolveError::BitPerfectConversion);
        }
        let bypass = self.profile.bit_perfect || wire.is_passthrough();
        Ok(Processing {
            bypass_pcm_effects: bypass,
            peq: (!bypass).then_some(self.profile.peq.as_ref()).flatten(),
            replaygain: (!bypass
                && self.profile.replaygain.processing != ReplayGainProcessing::Disabled)
                .then_some(self.profile.replaygain),
        })
    }
}

fn lossless_pcm(source: Format, wire: WireFormat) -> bool {
    if source.rate != wire.rate
        || source.channels != wire.channels
        || (source.channel_mask != 0
            && wire.channel_mask != 0
            && source.channel_mask != wire.channel_mask)
    {
        return false;
    }
    match source.encoding {
        Encoding::S32 { valid_bits } => {
            let width = match wire.encoding {
                WireEncoding::S16Le => 16,
                WireEncoding::S24PackedLe | WireEncoding::S24Le => 24,
                WireEncoding::S32Le => 32,
                _ => 0,
            };
            (1..=width).contains(&valid_bits)
        }
        Encoding::F32 => wire.encoding == WireEncoding::F32Le,
        Encoding::DsdMsb => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_plugin_api::{BitOrder, DsdWord};

    fn sample_profile() -> DeviceProfile {
        DeviceProfile {
            pre_roll_ms: 850,
            peq: Some(PeqProfile {
                origin: PeqOrigin::AutoEq,
                preamp_db: -4.0,
                bands: vec![PeqBand {
                    enabled: true,
                    kind: PeqKind::Peaking,
                    frequency_hz: 42.0,
                    gain_db: 2.0,
                    q: 1.3,
                }],
            }),
            replaygain: ReplayGainProfile {
                source: ReplayGainSource::Album,
                processing: ReplayGainProcessing::GainAndPreventClipping,
                preamp_db: -2.0,
                missing_preamp_db: -1.0,
            },
            ..DeviceProfile::default()
        }
    }

    #[test]
    fn switches_profiles_without_transferring_endpoint_confirmation() -> io::Result<()> {
        use OutputBackend::*;
        let first = DeviceKey::new(PipeWire, "alsa_output.usb.First.pro-output-0")?;
        let second = DeviceKey::new(PipeWire, "alsa_output.usb.Second.pro-output-0")?;
        let hardware = DeviceKey::new(Alsa, "hw:CARD=USB_DAC,DEV=3")?;
        let mut prefs = Preferences::default();
        prefs.set(Some("output"), "backend", "pipewire".into());
        prefs.set(Some("output"), "device", first.id().into());
        prefs.set(Some("output"), "dsd_mode", "dop".into());
        prefs.set(Some("output"), "pipewire_dop_device", first.id().into());

        let mut profiles = DeviceProfiles::from_preferences(&prefs)?;
        let exact = |db: &DeviceProfiles, key: &DeviceKey| {
            db.resolve(key.backend(), Some(key.id()), &prefs)
        };
        assert!(exact(&profiles, &first).unwrap().dop_allowed());
        assert!(!exact(&profiles, &second).unwrap().dop_allowed());
        assert_eq!(
            exact(&profiles, &second).unwrap().profile().dsd_mode,
            DsdOutputMode::Auto
        );
        assert!(!profiles
            .resolve(PipeWire, None, &prefs)
            .unwrap()
            .dop_allowed());

        let settings = DeviceProfile {
            dsd_mode: DsdOutputMode::Dop,
            ..sample_profile()
        };
        for key in [&first, &second, &hardware] {
            profiles.set_profile(key.clone(), settings.clone())?;
        }
        assert_eq!(
            exact(&profiles, &first),
            Err(ResolveError::DopConfirmationRequired)
        );
        profiles.set_dop_confirmed(&first, true)?;
        assert!(exact(&profiles, &first).unwrap().dop_allowed());
        assert_eq!(
            exact(&profiles, &second),
            Err(ResolveError::DopConfirmationRequired)
        );
        assert_eq!(
            exact(&profiles, &hardware),
            Err(ResolveError::DopConfirmationRequired)
        );
        assert!(!profiles
            .resolve(PipeWire, Some("alsa_output.usb.first.pro-output-0"), &prefs)
            .unwrap()
            .is_exact_profile());
        profiles.set_dop_confirmed(&first, false)?;
        assert_eq!(
            exact(&profiles, &first),
            Err(ResolveError::DopConfirmationRequired)
        );
        for alias in ["default", "@DEFAULT_AUDIO_SINK@", "12"] {
            assert!(DeviceKey::new(PipeWire, alias).is_err());
        }
        for alias in ["hw:0,0", "plughw:CARD=USB_DAC,DEV=3", "hw:CARD=0,DEV=3"] {
            assert!(DeviceKey::new(Alsa, alias).is_err());
        }
        Ok(())
    }

    #[test]
    fn processing_policy_bypasses_pcm_settings_and_rejects_conversion_conflicts() -> io::Result<()>
    {
        let key = DeviceKey::new(OutputBackend::PipeWire, "synthetic.sink")?;
        let mut profiles = DeviceProfiles::default();
        let prefs = Preferences::default();
        let resolve =
            |db: &DeviceProfiles| db.resolve(key.backend(), Some(key.id()), &prefs).unwrap();
        let dsd = Format {
            rate: 2_822_400,
            channels: 2,
            channel_mask: 3,
            encoding: Encoding::DsdMsb,
        };
        let pcm = Format {
            rate: 96_000,
            encoding: Encoding::S32 { valid_bits: 24 },
            ..dsd
        };
        let native = WireFormat {
            rate: 88_200,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::NativeDsd {
                word: DsdWord::U32Le,
                order: BitOrder::MsbFirst,
            },
        };
        let dop = WireFormat {
            rate: 176_400,
            encoding: WireEncoding::DopS32Le,
            ..native
        };
        let wire = WireFormat {
            rate: pcm.rate,
            encoding: WireEncoding::S24Le,
            ..native
        };
        let profile = sample_profile();
        profiles.set_profile(key.clone(), profile.clone())?;
        let active = resolve(&profiles);
        let processed = active.processing_for(pcm, wire).unwrap();
        assert!(!processed.bypass_pcm_effects);
        assert_eq!(processed.peq, profile.peq.as_ref());
        assert_eq!(processed.replaygain, Some(profile.replaygain));
        assert_eq!(
            active.processing_for(dsd, dop),
            Err(ResolveError::DopConfirmationRequired)
        );

        profiles.set_dop_confirmed(&key, true)?;
        let active = resolve(&profiles);
        for w in [native, dop] {
            let bypass = active.processing_for(dsd, w).unwrap();
            assert!(bypass.bypass_pcm_effects);
            assert_eq!((bypass.peq, bypass.replaygain), (None, None));
            assert_eq!(active.profile().pre_roll_ms, 850);
        }

        let exact = DeviceProfile {
            dsd_mode: DsdOutputMode::Pcm,
            bit_perfect: true,
            ..profile
        };
        profiles.set_profile(key.clone(), exact)?;
        let active = resolve(&profiles);
        assert!(!active.dop_allowed());
        assert_eq!(
            active.processing_for(dsd, dop),
            Err(ResolveError::TransportDoesNotMatch)
        );
        assert_eq!(
            active.processing_for(dsd, wire),
            Err(ResolveError::BitPerfectConversion)
        );
        let narrow = WireFormat {
            encoding: WireEncoding::S16Le,
            ..wire
        };
        assert_eq!(
            active.processing_for(pcm, narrow),
            Err(ResolveError::BitPerfectConversion)
        );
        assert!(active.processing_for(pcm, wire).unwrap().bypass_pcm_effects);
        Ok(())
    }

    #[test]
    fn round_trips_bounded_schema_and_keeps_legacy_preferences_untouched() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("preferences.json");
        let key = DeviceKey::new(OutputBackend::Alsa, "hw:CARD=Stable_DAC,DEV=0")?;
        let mut prefs = Preferences::default();
        prefs.set(
            Some("output"),
            "arbitrary_future_key",
            serde_json::json!(["keep", 42]),
        );
        prefs.set(Some("output"), "backend", "alsa".into());
        prefs.set(Some("output"), "device", "hw:0,0".into());
        prefs.set(Some("output"), "dsd_mode", "dop".into());
        prefs.set(Some("replaygain"), "preamp_db", 2.0.into());
        prefs.set(Some(COMPONENT), "future_sibling", true.into());
        let legacy = prefs.clone();
        let mut profiles = DeviceProfiles::default();
        let old = profiles
            .resolve(OutputBackend::Alsa, Some("hw:0,0"), &prefs)
            .unwrap();
        assert_eq!(old.profile().dsd_mode, DsdOutputMode::Dop);
        assert_eq!(old.profile().replaygain.preamp_db, 2.0);
        profiles.set_profile(key.clone(), sample_profile())?;
        profiles.set_dop_confirmed(&key, true)?;
        let invalid = DeviceProfile {
            pre_roll_ms: 1001,
            ..sample_profile()
        };
        assert!(profiles.set_profile(key.clone(), invalid).is_err());
        let bad_gain = DeviceProfile {
            replaygain: ReplayGainProfile {
                preamp_db: f64::NAN,
                ..Default::default()
            },
            ..sample_profile()
        };
        assert!(profiles.set_profile(key.clone(), bad_gain).is_err());
        profiles.write_preferences(&mut prefs)?;
        prefs.save(&path)?;
        let mut loaded = Preferences::load(&path)?;
        assert_eq!(DeviceProfiles::from_preferences(&loaded)?, profiles);
        assert_eq!(loaded.components["output"], legacy.components["output"]);
        assert_eq!(
            loaded.components["replaygain"],
            legacy.components["replaygain"]
        );
        assert_eq!(loaded.components[COMPONENT]["future_sibling"], true);
        assert_eq!(
            DeviceProfiles::from_preferences(&loaded)?.get(&key),
            Some(&sample_profile())
        );
        assert!(DeviceProfiles::from_preferences(&loaded)?.dop_confirmed(&key));

        let record = loaded.components[COMPONENT][KEY][0].clone();
        loaded.set(Some(COMPONENT), KEY, serde_json::json!([record, record]));
        assert!(DeviceProfiles::from_preferences(&loaded).is_err());
        loaded.set(Some(COMPONENT), KEY, serde_json::json!({"entries":[]}));
        assert!(DeviceProfiles::from_preferences(&loaded).is_err());
        Ok(())
    }
}
