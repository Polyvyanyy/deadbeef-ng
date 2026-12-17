//! Safe, exclusive ownership of a system libwavpack decoder.
use std::{
    ffi::{c_char, c_int, c_void, CString},
    io,
    os::unix::ffi::OsStrExt,
    path::Path,
    ptr::NonNull,
};

extern "C" {
    fn WavpackOpenFileInput(
        name: *const c_char,
        error: *mut c_char,
        flags: c_int,
        norm: c_int,
    ) -> *mut c_void;
    fn WavpackCloseFile(ctx: *mut c_void) -> *mut c_void;
    fn WavpackGetMode(ctx: *mut c_void) -> c_int;
    fn WavpackGetSampleRate(ctx: *mut c_void) -> u32;
    fn WavpackGetBitsPerSample(ctx: *mut c_void) -> c_int;
    fn WavpackGetNumChannels(ctx: *mut c_void) -> c_int;
    fn WavpackGetChannelMask(ctx: *mut c_void) -> c_int;
    fn WavpackGetNumSamples64(ctx: *mut c_void) -> i64;
    fn WavpackSeekSample64(ctx: *mut c_void, sample: i64) -> c_int;
    fn WavpackUnpackSamples(ctx: *mut c_void, samples: *mut i32, count: u32) -> u32;
    fn WavpackGetNumErrors(ctx: *mut c_void) -> c_int;
}

#[derive(Clone, Copy, Debug)]
pub struct Info {
    pub rate: u32,
    pub channels: u16,
    pub mask: u32,
    pub bits: u8,
    pub frames: Option<u64>,
    pub float: bool,
    pub hybrid: bool,
    pub lossless: bool,
}

pub struct WavPack {
    ctx: NonNull<c_void>,
    pub info: Info,
}
// SAFETY: each decoder owns its context and all operations require exclusive
// access; libwavpack does not bind a decoder to its creation thread.
unsafe impl Send for WavPack {}

impl Drop for WavPack {
    fn drop(&mut self) {
        // SAFETY: the context was returned by libwavpack and is closed once.
        unsafe {
            WavpackCloseFile(self.ctx.as_ptr());
        }
    }
}

impl WavPack {
    pub fn open(path: &Path) -> io::Result<Self> {
        let safe_path = path.canonicalize()?;
        if !safe_path.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "WavPack requires a regular file",
            ));
        }
        let mut wvc = safe_path.as_os_str().to_os_string();
        wvc.push("c");
        // Avoid a potential blocking open on an attacker-controlled FIFO
        // sidecar. Missing or non-regular sidecars decode as hybrid lossy.
        let correction =
            std::fs::metadata(Path::new(&wvc)).map_or(1, |m| if m.is_file() { 1 } else { 0 });
        let path = CString::new(safe_path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in WavPack path"))?;
        let mut error = [0 as c_char; 80];
        // SAFETY: libwavpack's documented 80-byte error buffer and NUL-terminated
        // input filename live through the call. OPEN_WVC searches the sibling
        // correction file; OPEN_NORMALIZE requests ordinary float PCM scale.
        let ctx = unsafe {
            WavpackOpenFileInput(path.as_ptr(), error.as_mut_ptr(), 0x10 | correction, 0)
        };
        let ctx = NonNull::new(ctx).ok_or_else(|| {
            let message: Vec<u8> = error
                .iter()
                .take_while(|&&b| b != 0)
                .map(|&b| b as u8)
                .collect();
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("WavPack: {}", String::from_utf8_lossy(&message)),
            )
        })?;
        let ptr = ctx.as_ptr();
        // SAFETY: pointer is to the live context just created above.
        let info = unsafe {
            let mode = WavpackGetMode(ptr);
            Info {
                rate: WavpackGetSampleRate(ptr),
                channels: u16::try_from(WavpackGetNumChannels(ptr)).unwrap_or(0),
                mask: WavpackGetChannelMask(ptr) as u32,
                bits: u8::try_from(WavpackGetBitsPerSample(ptr)).unwrap_or(0),
                frames: u64::try_from(WavpackGetNumSamples64(ptr)).ok(),
                float: mode & 8 != 0,
                hybrid: mode & 4 != 0,
                lossless: mode & 2 != 0,
            }
        };
        let decoder = Self { ctx, info };
        if !(1..=32).contains(&info.channels) || !(1..=32).contains(&info.bits) || info.rate == 0 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "unsupported WavPack PCM format",
            ));
        }
        Ok(decoder)
    }

    pub fn read(&mut self, dst: &mut [i32]) -> io::Result<usize> {
        let frames = (dst.len() / usize::from(self.info.channels)).min(4096) as u32;
        // SAFETY: dst holds at least frames * channels i32 samples.
        unsafe {
            let errors = WavpackGetNumErrors(self.ctx.as_ptr());
            let read = WavpackUnpackSamples(self.ctx.as_ptr(), dst.as_mut_ptr(), frames);
            if read > frames || WavpackGetNumErrors(self.ctx.as_ptr()) != errors {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "WavPack corrupt block",
                ));
            }
            Ok(read as usize)
        }
    }

    pub fn seek(&mut self, pos: u64) -> io::Result<()> {
        let pos = i64::try_from(pos)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "WavPack seek overflow"))?;
        // SAFETY: live exclusively owned context and an i64 sample index.
        if unsafe { WavpackSeekSample64(self.ctx.as_ptr(), pos) } == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "WavPack seek failed",
            ));
        }
        Ok(())
    }
}
