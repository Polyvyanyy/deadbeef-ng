//! DSD input and bit-preserving transport.
#![forbid(unsafe_code)]
mod raw;
mod wire;
pub use raw::DsdFactory;
pub use wire::{pack, transport_format};
mod fir;
pub use fir::Fir;
