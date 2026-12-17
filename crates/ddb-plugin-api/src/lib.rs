//! Rust interfaces for compiled-in player modules. This crate has no system dependencies.
#![forbid(unsafe_code)]

mod dsp;
mod media;
mod output;
mod preferences;
mod track;

pub use dsp::*;
pub use media::*;
pub use output::*;
pub use preferences::*;
pub use track::*;

/// Centers in hertz, in the same low-to-high order as native SuperEQ presets.
pub const SUPER_EQ_BAND_HZ: [u32; 18] = [
    55, 77, 110, 156, 220, 311, 440, 622, 880, 1200, 1800, 2500, 3500, 5000, 7000, 10_000, 14_000,
    20_000,
];
