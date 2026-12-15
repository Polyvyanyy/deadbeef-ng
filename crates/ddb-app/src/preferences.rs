//! Resolve durable audio preferences and serve the GTK preferences window.
use crate::{error, output_kind};
use ddb_audio::{DsdMode, PlaybackOptions};
use ddb_cli::Output;
use ddb_core::config::Preferences;
use std::io;

fn parse_backend(name: &str) -> Option<Output> {
    match name {
        "pipewire" => Some(Output::PipeWire),
        "alsa" => Some(Output::Alsa),
        "null" => Some(Output::Null),
        _ => None,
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

pub fn audio_setup(
    selection: Option<Output>,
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
    let options = if bound_to.is_some_and(|value| value != backend) {
        PlaybackOptions::default()
    } else {
        saved_options(prefs)
    };
    if options.dsd_mode != DsdMode::Auto && options.device.is_none() {
        return Err(error(
            "Native DSD and DoP require an explicit output device",
        ));
    }
    Ok((backend, options))
}

#[cfg(feature = "gtk4")]
mod gtk_settings {
    use super::*;
    use ddb_gtk4::files::{
        AudioBackend, DeviceChoice, DsdSetting, PreferencesSnapshot, PreferencesValues,
    };
    #[cfg(feature = "alsa")]
    use std::path::Path;
    use std::path::PathBuf;

    pub struct Settings {
        path: PathBuf,
        current: Output,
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

    impl Settings {
        pub fn new(path: PathBuf, current: Output) -> Self {
            Self { path, current }
        }

        pub fn load(&self) -> io::Result<PreferencesSnapshot> {
            let prefs = Preferences::load(&self.path)?;
            let audio = saved_options(&prefs);
            let enabled = |component: &str, name: &str, default: bool| {
                prefs
                    .components
                    .get(component)
                    .and_then(|values| values.get(name))
                    .and_then(|value| value.as_bool())
                    .unwrap_or(default)
            };
            let mut backends = vec![AudioBackend::Auto];
            backends.extend(
                [Output::PipeWire, Output::Alsa, Output::Null]
                    .into_iter()
                    .filter(|backend| output_kind(Some(*backend)).is_ok())
                    .map(|backend| model(Some(backend))),
            );
            Ok(PreferencesSnapshot {
                values: PreferencesValues {
                    backend: model(configured_output(&prefs)),
                    device: audio.device,
                    dsd: match audio.dsd_mode {
                        DsdMode::Auto => DsdSetting::Auto,
                        DsdMode::Native => DsdSetting::Native,
                        DsdMode::Dop => DsdSetting::Dop,
                    },
                    resume_paused: prefs
                        .core
                        .get("resume_paused")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    scan_library_on_startup: enabled("medialib", "scan_on_startup", true),
                    follow_library_links: enabled("medialib", "follow_links", false),
                    notifications: enabled("desktop", "notifications", false),
                },
                backends,
                current_backend: model(Some(self.current)),
                medialib_available: cfg!(feature = "medialib"),
                notifications_available: cfg!(feature = "notifications"),
            })
        }

        pub fn save(&self, values: PreferencesValues) -> io::Result<()> {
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
            if values.dsd != DsdSetting::Auto
                && (!cfg!(feature = "dsd")
                    || output != Output::Alsa
                    || !device.is_some_and(|name| name.starts_with("hw:") && name.len() > 3))
            {
                return Err(error(
                    "Native DSD and DoP require an explicitly selected direct ALSA hw: device",
                ));
            }
            let mut prefs = Preferences::load(&self.path)?;
            let backend = requested(values.backend).map_or("auto", key);
            prefs.set(Some("output"), "backend", backend.into());
            prefs.set(Some("output"), "device_backend", key(output).into());
            prefs.set(Some("output"), "device", device.unwrap_or_default().into());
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
            prefs.set(None, "resume_paused", values.resume_paused.into());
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
            if cfg!(feature = "notifications") {
                prefs.set(
                    Some("desktop"),
                    "notifications",
                    values.notifications.into(),
                );
            }
            prefs.save(&self.path)
        }

        pub fn devices(backend: AudioBackend) -> io::Result<Vec<DeviceChoice>> {
            match output_kind(requested(backend))? {
                #[cfg(feature = "pipewire")]
                Output::PipeWire => {
                    use ddb_plugin_api::AudioOutput;
                    ddb_output_pipewire::PipeWireOutput::default()
                        .devices()
                        .map(|rows| {
                            rows.into_iter()
                                .map(|row| DeviceChoice {
                                    id: row.id,
                                    label: row.name,
                                })
                                .collect()
                        })
                        .map_err(io::Error::other)
                }
                #[cfg(feature = "alsa")]
                Output::Alsa => alsa_choices(Path::new("/proc/asound")),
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

    #[cfg(all(test, feature = "alsa"))]
    mod tests {
        use super::*;

        #[cfg(feature = "alsa")]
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
            values.resume_paused = true;
            values.scan_library_on_startup = false;
            values.follow_library_links = true;
            values.notifications = true;
            before.save(values)?;
            let after = Settings::new(path.clone(), Output::Alsa);
            let prefs = Preferences::load(&path)?;
            assert!(after.load()?.values.resume_paused);
            assert_eq!(after.load()?.values.backend, AudioBackend::Alsa);
            assert_eq!(after.load()?.current_backend, AudioBackend::Alsa);
            assert_eq!(
                prefs.components["future"]["unrelated"].as_bool(),
                Some(true)
            );
            let (backend, audio) = audio_setup(None, &prefs)?;
            assert_eq!(backend, Output::Alsa);
            assert_eq!(audio.device.as_deref(), Some("hw:CARD=Example,DEV=0"));
            assert_eq!(audio.dsd_mode, DsdMode::Dop);
            let (backend, overridden) = audio_setup(Some(Output::Null), &prefs)?;
            assert_eq!(backend, Output::Null);
            assert_eq!(overridden.device, None);
            assert_eq!(overridden.dsd_mode, DsdMode::Auto);
            let mut invalid = after.load()?.values;
            invalid.device = Some("plughw:0,0".into());
            assert!(after.save(invalid).is_err());
            assert_eq!(Preferences::load(&path)?, prefs);
            Ok(())
        }
    }
}

#[cfg(feature = "gtk4")]
pub use gtk_settings::Settings;
