//! DSD input and bit-preserving transport.
#![forbid(unsafe_code)]
mod dff_dst;
mod dst;
mod raw;
mod wire;
pub use raw::{inspect_dsf_source, DsdFactory, DsfSourceInfo};
pub use wire::{pack, transport_format};
mod fir;
mod sacd;
pub use fir::Fir;
pub use sacd::{read_toc, read_toc_with_area, SacdFactory, SacdTrack};

mod wavpack;
mod wavpack_fast;
mod wavpack_high;

mod pcm;
pub use pcm::{DsdAnalysis, PcmDecoder, PcmPlaybackOptions};
