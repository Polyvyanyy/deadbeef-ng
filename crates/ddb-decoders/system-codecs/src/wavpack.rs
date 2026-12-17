//! Safe, exclusive ownership of a system libwavpack decoder and its VFS readers.
use std::{
    ffi::{c_char, c_int, c_void},
    io::{self, Read, Seek, SeekFrom},
    panic::{catch_unwind, AssertUnwindSafe},
    ptr::{self, NonNull},
};

pub trait ReadSeek: Read + Seek + Send {}
impl<T: Read + Seek + Send> ReadSeek for T {}

#[repr(C)]
struct Callbacks {
    read: unsafe extern "C" fn(*mut c_void, *mut c_void, i32) -> i32,
    write: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, i32) -> i32>,
    position: unsafe extern "C" fn(*mut c_void) -> i64,
    seek: unsafe extern "C" fn(*mut c_void, i64) -> c_int,
    seek_relative: unsafe extern "C" fn(*mut c_void, i64, c_int) -> c_int,
    put_back: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    length: unsafe extern "C" fn(*mut c_void) -> i64,
    seekable: unsafe extern "C" fn(*mut c_void) -> c_int,
    truncate: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
    close: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
}

extern "C" {
    fn WavpackOpenFileInputEx64(reader: *mut Callbacks, source: *mut c_void, correction: *mut c_void,
        error: *mut c_char, flags: c_int, norm: c_int) -> *mut c_void;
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
    fn WavpackGetAverageBitrate(ctx: *mut c_void, include_correction: c_int) -> f64;
}

pub struct Input {
    source: Box<dyn ReadSeek>,
    seekable: bool,
    length: Option<u64>,
    pos: u64,
    put_back: Option<u8>,
    error: Option<io::Error>,
}
impl Input {
    pub fn new(source: Box<dyn ReadSeek>, seekable: bool, length: Option<u64>) -> Self {
        Self { source, seekable: seekable && length.is_some(), length, pos: 0, put_back: None, error: None }
    }

    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        let mut at = 0;
        if !dst.is_empty() {
            if let Some(byte) = self.put_back.take() {
                dst[0] = byte;
                at = 1;
            }
        }
        while at < dst.len() {
            match self.source.read(&mut dst[at..]) {
                Ok(0) => break,
                Ok(n) if n <= dst.len() - at => at += n,
                Ok(_) => return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid VFS read size")),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        self.pos = self.pos.checked_add(at as u64).ok_or_else(|| io::Error::other("WavPack input position overflow"))?;
        Ok(at)
    }

    fn seek_abs(&mut self, target: u64) -> io::Result<()> {
        if !self.seekable {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "WavPack input does not support byte seeking"));
        }
        self.pos = self.source.seek(SeekFrom::Start(target))?;
        self.put_back = None;
        if self.pos != target { return Err(io::Error::other("WavPack input seek did not land at the requested byte")); }
        Ok(())
    }
}

fn call<T: Copy>(id: *mut c_void, failure: T, f: impl FnOnce(&mut Input) -> io::Result<T>) -> T {
    let Some(mut input) = NonNull::new(id.cast::<Input>()) else { return failure };
    // SAFETY: only libwavpack callbacks are supplied this id; each points to a
    // live Box<Input> and is borrowed exclusively during a synchronous call.
    let input = unsafe { input.as_mut() };
    match catch_unwind(AssertUnwindSafe(|| f(input))) {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => { input.error = Some(error); failure }
        Err(_) => { input.error = Some(io::Error::other("WavPack input reader panicked")); failure }
    }
}

unsafe extern "C" fn read(id: *mut c_void, dst: *mut c_void, n: i32) -> i32 {
    if n <= 0 || dst.is_null() { return 0; }
    call(id, 0, |input| {
        // The C output may be uninitialised. Read into initialized Rust
        // storage and copy only the bytes successfully received.
        let mut scratch = [0; 8192];
        let mut done = 0usize;
        while done < n as usize {
            let requested = (n as usize - done).min(scratch.len());
            let got = input.read(&mut scratch[..requested])?;
            // SAFETY: C supplied n writable bytes and done + got <= n.
            unsafe { ptr::copy_nonoverlapping(scratch.as_ptr(), dst.cast::<u8>().add(done), got); }
            done += got;
            if got != requested { break; }
        }
        Ok(done as i32)
    })
}
unsafe extern "C" fn position(id: *mut c_void) -> i64 {
    call(id, -1, |input| Ok(i64::try_from(input.pos).unwrap_or(-1)))
}
unsafe extern "C" fn seek(id: *mut c_void, pos: i64) -> c_int {
    if pos < 0 { return -1; }
    call(id, -1, |input| { input.seek_abs(pos as u64)?; Ok(0) })
}
unsafe extern "C" fn seek_relative(id: *mut c_void, delta: i64, mode: c_int) -> c_int {
    call(id, -1, |input| {
        let target = match mode {
            0 => 0u64.checked_add_signed(delta),
            1 => input.pos.checked_add_signed(delta),
            2 => input.length.and_then(|n| n.checked_add_signed(delta)),
            _ => None,
        }.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid WavPack input seek"))?;
        input.seek_abs(target)?;
        Ok(0)
    })
}
unsafe extern "C" fn put_back(id: *mut c_void, byte: c_int) -> c_int {
    call(id, -1, |input| {
        if input.pos == 0 || input.put_back.is_some() || !(0..=255).contains(&byte) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid WavPack input pushback"));
        }
        input.put_back = Some(byte as u8);
        input.pos -= 1;
        Ok(byte)
    })
}
unsafe extern "C" fn length(id: *mut c_void) -> i64 {
    call(id, 0, |input| Ok(input.length.and_then(|n| i64::try_from(n).ok()).unwrap_or(0)))
}
unsafe extern "C" fn seekable(id: *mut c_void) -> c_int {
    call(id, 0, |input| Ok(c_int::from(input.seekable)))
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
    pub bitrate: Option<u64>,
}

pub struct WavPack {
    ctx: NonNull<c_void>,
    _callbacks: Box<Callbacks>,
    source: Box<Input>,
    correction: Option<Box<Input>>,
    pub info: Info,
}
// SAFETY: each decoder owns its context and callback state; calls are
// synchronous, exclusive and libwavpack does not bind a context to a thread.
unsafe impl Send for WavPack {}
impl Drop for WavPack {
    fn drop(&mut self) {
        // SAFETY: live unique context; inputs and callbacks outlive this call.
        unsafe { WavpackCloseFile(self.ctx.as_ptr()); }
    }
}

impl WavPack {
    pub fn open(mut source: Box<Input>, mut correction: Option<Box<Input>>) -> io::Result<Self> {
        const OPEN_WVC: c_int = 0x1;
        const OPEN_NORMALIZE: c_int = 0x10;
        const OPEN_STREAMING: c_int = 0x20;
        let mut callbacks = Box::new(Callbacks { read, position, seek, seek_relative, put_back,
            length, seekable, write: None, truncate: None, close: None });
        let mut error = [0 as c_char; 80];
        let flags = OPEN_NORMALIZE | if correction.is_some() { OPEN_WVC } else { 0 }
            | if source.seekable { 0 } else { OPEN_STREAMING };
        let correction_id = correction.as_mut().map_or(ptr::null_mut(), |aux| ptr::from_mut(aux.as_mut()).cast());
        // SAFETY: callbacks and input Boxes remain at stable addresses until
        // after the returned context is closed. WavPack is not asked to close,
        // free, write, or truncate the Rust-owned sources.
        let ctx = unsafe { WavpackOpenFileInputEx64(callbacks.as_mut(),
            ptr::from_mut(source.as_mut()).cast(), correction_id, error.as_mut_ptr(), flags, 0) };
        let ctx = NonNull::new(ctx).ok_or_else(|| {
            if let Some(cause) = source.error.take() { return cause; }
            let message: Vec<u8> = error.iter().take_while(|&&b| b != 0).map(|&b| b as u8).collect();
            io::Error::new(io::ErrorKind::InvalidData, format!("WavPack: {}", String::from_utf8_lossy(&message)))
        })?;
        let context = ctx.as_ptr();
        // SAFETY: all getters access a live context and return plain scalar metadata.
        let info = unsafe {
            let mode = WavpackGetMode(context);
            let bitrate = WavpackGetAverageBitrate(context, 1);
            Info {
                rate: WavpackGetSampleRate(context),
                channels: u16::try_from(WavpackGetNumChannels(context)).unwrap_or(0),
                mask: WavpackGetChannelMask(context) as u32,
                bits: u8::try_from(WavpackGetBitsPerSample(context)).unwrap_or(0),
                frames: if source.seekable { u64::try_from(WavpackGetNumSamples64(context)).ok() } else { None },
                float: mode & 8 != 0,
                hybrid: mode & 4 != 0,
                lossless: mode & 2 != 0,
                bitrate: (bitrate.is_finite() && bitrate > 0.0).then_some(bitrate.round() as u64),
            }
        };
        let decoder = Self { ctx, _callbacks: callbacks, source, correction, info };
        if !(1..=32).contains(&info.channels) || !(1..=32).contains(&info.bits) || info.rate == 0 {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "unsupported WavPack PCM format"));
        }
        Ok(decoder)
    }
    fn take_error(&mut self) -> Option<io::Error> {
        self.source.error.take().or_else(|| self.correction.as_mut().and_then(|aux| aux.error.take()))
    }
    pub fn is_seekable(&self) -> bool {
        self.source.seekable && self.correction.as_ref().is_none_or(|aux| aux.seekable)
    }
    pub fn read(&mut self, dst: &mut [i32]) -> io::Result<usize> {
        let frames = (dst.len() / usize::from(self.info.channels)).min(4096) as u32;
        // SAFETY: dst holds at least frames * channels i32 samples.
        let (read, corrupt) = unsafe {
            let errors = WavpackGetNumErrors(self.ctx.as_ptr());
            let read = WavpackUnpackSamples(self.ctx.as_ptr(), dst.as_mut_ptr(), frames);
            (read, WavpackGetNumErrors(self.ctx.as_ptr()) != errors)
        };
        if let Some(error) = self.take_error() { return Err(error); }
        if read > frames || corrupt { return Err(io::Error::new(io::ErrorKind::InvalidData, "WavPack corrupt block")); }
        Ok(read as usize)
    }
    pub fn seek(&mut self, pos: u64) -> io::Result<()> {
        if !self.is_seekable() {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "WavPack input does not support seeking"));
        }
        let pos = i64::try_from(pos).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "WavPack seek overflow"))?;
        // SAFETY: live exclusively owned context and checked sample index.
        let found = unsafe { WavpackSeekSample64(self.ctx.as_ptr(), pos) } != 0;
        if let Some(error) = self.take_error() { return Err(error); }
        if !found { return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "WavPack seek failed")); }
        Ok(())
    }
}
