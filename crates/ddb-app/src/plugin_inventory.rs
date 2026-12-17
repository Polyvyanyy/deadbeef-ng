//! Built-in Rust module inventory. A feature being compiled does not mean
//! a desktop service, graph or physical device is currently available.

use ddb_cli::Output;

pub(crate) const LICENSE: &str = env!("CARGO_PKG_LICENSE");
pub(crate) const MIT: &str = include_str!("../../../LICENSE-MIT");
pub(crate) const APACHE: &str = include_str!("../../../LICENSE-APACHE");
pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SettingsPage {
    Sound,
    Playback,
    Dsp,
    Interface,
    Library,
    Network,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Module {
    pub id: &'static str,
    pub name: &'static str,
    pub category: &'static str,
    pub info: &'static str,
    pub settings: Option<SettingsPage>,
    pub startup_output: bool,
}

/// Soft PATH detection only: never start FFmpeg as part of GTK startup or
/// configuration, and never equate program presence with codec availability.
pub(crate) fn ffmpeg_status() -> ddb_gtk4::files::CodecAvailability {
    use ddb_gtk4::files::CodecAvailability;
    if !cfg!(feature = "ffmpeg-extra") {
        return CodecAvailability::Missing {
            program: "ffmpeg-extra".into(),
            package: None,
        };
    }

    let path = std::env::var_os("PATH").unwrap_or_default();
    for program in ["ffmpeg", "ffprobe"] {
        let found = std::env::split_paths(&path)
            .filter(|folder| folder.is_absolute())
            .any(|folder| executable(&folder.join(program)));
        if !found {
            return CodecAvailability::Missing {
                program: program.into(),
                package: Some("ffmpeg-free (Fedora) or ffmpeg".into()),
            };
        }
    }
    CodecAvailability::Available
}

fn executable(path: &std::path::Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    metadata.is_file()
}

pub(crate) fn modules(output: Option<Output>, library_running: bool) -> Vec<Module> {
    use SettingsPage::*;
    let mut result = Vec::new();
    let mut add = |id, name, category, info, settings, startup_output| {
        result.push(Module {
            id,
            name,
            category,
            info,
            settings,
            startup_output,
        });
    };
    add(
        "gtk4",
        "GTK4 desktop",
        "Interface",
        "Playlist, transport, Design Mode and in-app tools. Display-server and tray integration are separate modules.",
        Some(Interface),
        false,
    );
    add(
        "pcm-decoders",
        "Native PCM decoders",
        "Decoder",
        "Reads supported local and seekable media into native-width PCM where available. Container and codec support varies; unrecognized sources are reported rather than treated as a known format.",
        None,
        false,
    );
    if cfg!(feature = "dsd") {
        add(
            "dsd",
            "DSD playback",
            "Decoder",
            "DSF, DFF and supported SACD paths. Native DSD/DoP are exact transport options only for eligible, explicitly selected backends; DSD→PCM FIR is separate.",
            Some(Sound),
            false,
        );
    }
    if cfg!(feature = "ffmpeg-extra") {
        add(
            "ffmpeg-extra",
            "Optional FFmpeg formats",
            "Decoder",
            match ffmpeg_status() {
                ddb_gtk4::files::CodecAvailability::Available => {
                    "Uses the installed FFmpeg and ffprobe executables. Supported formats depend on the distribution build."
                }
                ddb_gtk4::files::CodecAvailability::Missing { .. } => {
                    "FFmpeg or ffprobe is not installed. Install ffmpeg-free (Fedora) or ffmpeg to enable additional formats."
                }
            },
            None,
            false,
        );
    }
    add(
        "files",
        "Local files and ZIP",
        "Source",
        "Local media and supported bounded ZIP members. A playlist or CUE references source data; it does not run external commands.",
        None,
        false,
    );
    add(
        "http",
        "HTTP streaming",
        "Source",
        "Supported HTTP media with explicit network preferences. Configured proxies are not silently bypassed.",
        Some(Network),
        false,
    );
    if cfg!(feature = "pipewire") {
        add(
            "pipewire",
            "PipeWire output",
            "Output",
            "Playback via the system PipeWire graph. PCM negotiation, observed graph rate, sink gain and physical device behavior are separate; raw DSD/DoP has stricter compatibility checks.",
            Some(Sound),
            output == Some(Output::PipeWire),
        );
    }
    if cfg!(feature = "alsa") {
        add(
            "alsa",
            "ALSA output",
            "Output",
            "Direct ALSA route when explicitly selected. Device and format availability depend on the exact endpoint; a busy or unsupported device is not a hardware verification.",
            Some(Sound),
            output == Some(Output::Alsa),
        );
    }
    if cfg!(feature = "null-output") {
        add(
            "null",
            "Null output",
            "Output",
            "Software-only output for testing and diagnostics. It does not access a physical sound device.",
            Some(Sound),
            output == Some(Output::Null),
        );
    }
    add(
        "dsp",
        "PCM DSP",
        "Processing",
        "PCM processing and measured visualization. BS2B, FIR and integer dither have real playback settings; Signal Path distinguishes named prepared stages from observed submitted audio.",
        Some(Dsp),
        false,
    );
    add(
        "replaygain-playback",
        "ReplayGain playback",
        "Processing",
        "Applies ReplayGain tags and playback preamp settings on eligible PCM. This entry does not indicate that a scanner dialog or tag writer is active.",
        Some(Playback),
        false,
    );
    add(
        "wave-converter",
        "WAVE converter",
        "Tool",
        "Explicit, previewed PCM WAVE exports to a selected folder with no overwrite. Preview does not create files; tags, cover art and other encoders are not included in this tool.",
        None,
        false,
    );
    if cfg!(feature = "medialib") {
        add(
            "media-library",
            "Media Library",
            "Tool",
            if library_running {
                "The current session has a library worker. Library capabilities and scan results depend on the configured local sources."
            } else {
                "Compiled into this build, but not running in the current session."
            },
            Some(Library),
            false,
        );
    }
    if cfg!(feature = "mpris") {
        add(
            "mpris",
            "MPRIS media control",
            "Desktop integration",
            "Exports the standard player controls when the session bus is available. This list does not diagnose the running session bus.",
            None,
            false,
        );
    }
    if cfg!(feature = "tray") {
        add(
            "tray",
            "StatusNotifier tray",
            "Desktop integration",
            "Requires a compatible watcher. An available module does not imply a visible tray icon or a particular Wayland host.",
            None,
            false,
        );
    }
    if cfg!(feature = "hotkeys") {
        add(
            "shortcuts",
            "Desktop shortcut backend",
            "Desktop integration",
            "Optional platform shortcut integration. Registration depends on the environment and configured bindings; this entry does not indicate a registered global key.",
            None,
            false,
        );
    }
    if cfg!(feature = "notifications") {
        add(
            "notifications",
            "Desktop notifications",
            "Desktop integration",
            "Opt-in track notifications through a compatible session service.",
            Some(Interface),
            false,
        );
    }
    if cfg!(feature = "sleep-inhibition") {
        add(
            "inhibit",
            "Playback sleep inhibition",
            "Desktop integration",
            "Requests a supported sleep or idle inhibitor while playback is active when enabled. A compatible session service is still required.",
            Some(Interface),
            false,
        );
    }
    result
}

pub fn inventory(
    output: Option<Output>,
    library_running: bool,
) -> ddb_gtk4::files::PluginInventory {
    use ddb_gtk4::files::{PluginInfo, PluginInventory, PluginSettingsPage};

    let modules = modules(output, library_running)
        .into_iter()
        .map(|module| PluginInfo {
            id: module.id.into(),
            name: module.name.into(),
            category: module.category.into(),
            info: module.info.into(),
            settings: module.settings.map(|page| match page {
                SettingsPage::Sound => PluginSettingsPage::Sound,
                SettingsPage::Playback => PluginSettingsPage::Playback,
                SettingsPage::Dsp => PluginSettingsPage::Dsp,
                SettingsPage::Interface => PluginSettingsPage::Interface,
                SettingsPage::Library => PluginSettingsPage::Library,
                SettingsPage::Network => PluginSettingsPage::Network,
            }),
            startup_output: module.startup_output,
        })
        .collect();
    PluginInventory {
        modules,
        version: VERSION.into(),
        license_expression: LICENSE.into(),
        mit_license: MIT.into(),
        apache_license: APACHE.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn display_catalog_uses_compile_flags_and_does_not_infer_runtime_services() {
        let modules = modules(Some(Output::Null), false);
        let names: HashSet<_> = modules.iter().map(|module| module.id).collect();
        assert_eq!(names.len(), modules.len());
        assert!(modules.iter().all(|module| {
            !module.name.is_empty() && !module.category.is_empty() && !module.info.is_empty()
        }));
        assert_eq!(names.contains("null"), cfg!(feature = "null-output"));
        assert_eq!(names.contains("pipewire"), cfg!(feature = "pipewire"));
        assert_eq!(
            names.contains("ffmpeg-extra"),
            cfg!(feature = "ffmpeg-extra")
        );
        assert_eq!(
            modules
                .iter()
                .filter(|module| module.startup_output)
                .count(),
            usize::from(cfg!(feature = "null-output"))
        );
        assert_eq!(
            modules
                .iter()
                .find(|module| module.id == "dsp")
                .unwrap()
                .settings,
            Some(SettingsPage::Dsp)
        );
        assert!(!names.contains("abx")); // A backend library alone is not an available tool.
        assert!(!names.contains("remote-api")); // No false statement that a listener is running.
        assert_eq!(LICENSE, "MIT OR Apache-2.0");
        assert!(
            !VERSION.is_empty() && MIT.contains("MIT License") && APACHE.contains("Apache License")
        );
    }

    #[test]
    fn gtk_file_control_reports_static_license_and_only_the_real_startup_route() {
        use ddb_gtk4::files::{FileControl, FileReply, FileRequest, PluginSettingsPage};
        let files = crate::files::GtkFiles::new(std::sync::Arc::new(ddb_core::Player::new()))
            .with_startup_output(Output::Null);
        let FileReply::PluginInventory(info) = files.execute(FileRequest::PluginInventory).unwrap()
        else {
            panic!("expected actual built-in module metadata");
        };
        assert_eq!(info.license_expression, LICENSE);
        assert_eq!(info.mit_license, MIT);
        assert_eq!(info.apache_license, APACHE);
        assert!(info.modules.iter().any(|module| {
            module.id == "http" && module.settings == Some(PluginSettingsPage::Network)
        }));
        assert!(info
            .modules
            .iter()
            .all(|module| !module.startup_output || module.id == "null"));
        if cfg!(feature = "medialib") {
            assert!(info.modules.iter().any(|module| {
                module.id == "media-library" && module.info.contains("not running")
            }));
        }
    }
}
