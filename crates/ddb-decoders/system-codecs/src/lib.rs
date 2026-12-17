//! Linux system-codec FFI boundary. The portable decoder crate remains safe Rust.
#![cfg(target_os = "linux")]
#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(feature = "native-codecs")]
pub mod opus;
#[cfg(feature = "retro-codecs")]
pub mod retro;
#[cfg(feature = "native-codecs")]
pub mod wavpack;
