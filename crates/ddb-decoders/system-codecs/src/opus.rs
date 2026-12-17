//! Minimal safe wrapper around the float system Opus multistream API.
use std::{
    ffi::{c_int, c_uchar, c_void},
    io,
    ptr::NonNull,
};

extern "C" {
    fn opus_multistream_decoder_create(
        rate: i32,
        channels: c_int,
        streams: c_int,
        coupled: c_int,
        mapping: *const c_uchar,
        error: *mut c_int,
    ) -> *mut c_void;
    fn opus_multistream_decoder_destroy(ctx: *mut c_void);
    fn opus_multistream_decode_float(
        ctx: *mut c_void,
        data: *const c_uchar,
        len: i32,
        out: *mut f32,
        frames: c_int,
        fec: c_int,
    ) -> c_int;
}

pub const MAX_FRAMES: usize = 5760;

pub struct Opus {
    ctx: NonNull<c_void>,
    channels: usize,
}
// SAFETY: exclusive ownership of a libopus context with no thread affinity.
unsafe impl Send for Opus {}

impl Drop for Opus {
    fn drop(&mut self) {
        // SAFETY: live context created and uniquely owned by this decoder.
        unsafe {
            opus_multistream_decoder_destroy(self.ctx.as_ptr());
        }
    }
}

impl Opus {
    pub fn new(mapping: &[u8], streams: u8, coupled: u8) -> io::Result<Self> {
        if mapping.is_empty() || mapping.len() > 32 || streams == 0 || coupled > streams {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid Opus mapping",
            ));
        }
        let mut error = 0;
        // SAFETY: mapping supplies one byte per channel through this call; the
        // context copies it and libopus validates stream indices and counts.
        let ctx = unsafe {
            opus_multistream_decoder_create(
                48_000,
                mapping.len() as c_int,
                streams.into(),
                coupled.into(),
                mapping.as_ptr(),
                &mut error,
            )
        };
        let ctx = NonNull::new(ctx).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("libopus initialization: {error}"),
            )
        })?;
        Ok(Self {
            ctx,
            channels: mapping.len(),
        })
    }

    pub fn decode(&mut self, packet: &[u8], dst: &mut [f32]) -> io::Result<usize> {
        if packet.is_empty()
            || packet.len() > i32::MAX as usize
            || dst.len() < self.channels * MAX_FRAMES
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid Opus packet or decode buffer",
            ));
        }
        // SAFETY: both slices provide their declared lengths, with room for
        // MAX_FRAMES interleaved frames.
        let n = unsafe {
            opus_multistream_decode_float(
                self.ctx.as_ptr(),
                packet.as_ptr(),
                packet.len() as i32,
                dst.as_mut_ptr(),
                MAX_FRAMES as c_int,
                0,
            )
        };
        match usize::try_from(n) {
            Ok(n) if n <= MAX_FRAMES => Ok(n),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("libopus decode: {n}"),
            )),
        }
    }
}
