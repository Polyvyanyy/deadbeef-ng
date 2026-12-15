//! Desktop services independent of GTK.
#![forbid(unsafe_code)]

pub mod artwork;
pub mod lyrics;
pub mod shell;

#[cfg(feature = "mpris")]
pub mod mpris;

#[cfg(feature = "tray")]
pub mod tray;
