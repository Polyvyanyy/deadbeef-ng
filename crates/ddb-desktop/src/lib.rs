//! Desktop services independent of GTK.
#![forbid(unsafe_code)]

pub mod artwork;
pub mod lyrics;
pub mod notification_format;
pub mod shell;

#[cfg(feature = "mpris")]
pub mod mpris;

#[cfg(feature = "tray")]
pub mod tray;

#[cfg(feature = "hotkeys")]
pub mod hotkeys;

#[cfg(feature = "notifications")]
pub mod notify;

#[cfg(feature = "sleep-inhibition")]
pub mod inhibit;
