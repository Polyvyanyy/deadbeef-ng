//! Shared settings carried between Linux frontends and playback services.
use std::path::PathBuf;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum PortableSelection {
    /// Standard XDG locations unless an adjacent portable marker is present.
    #[default]
    DetectMarker,
    /// An explicit flag without a directory.
    NextToExecutable,
    Directory(PathBuf),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OutputRecoveryPolicy {
    pub hardware_alsa_only: bool,
    pub reopen_alsa_on_rate_change: bool,
    pub alsa_resampling: bool,
    /// Advisory, ordinary PCM only; exact PCM and raw DSD must refuse it.
    pub auto_fallback: bool,
}

impl Default for OutputRecoveryPolicy {
    fn default() -> Self {
        Self {
            hardware_alsa_only: false,
            reopen_alsa_on_rate_change: false,
            alsa_resampling: true,
            auto_fallback: false,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RadioPreferences {
    /// Overrides the server's display name. The original station is retained.
    pub station_override: Option<String>,
    pub swap_artist_and_title: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CoverSearchSource {
    Embedded,
    Directory,
    ParentDirectory,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrayScrollAction {
    Volume,
    Seek,
    PreviousNext,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScrobbleProvider {
    LastFm,
    ListenBrainz,
}

/// Which disc area to prefer when importing an SACD ISO. Explicitly
/// addressed tracks retain their own area and must never change silently.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SacdAreaPreference {
    #[default]
    Automatic,
    Stereo,
    Multichannel,
}

impl SacdAreaPreference {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Automatic => "automatic",
            Self::Stereo => "stereo",
            Self::Multichannel => "multichannel",
        }
    }
}
