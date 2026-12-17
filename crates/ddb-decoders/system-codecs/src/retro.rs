use std::{
    ffi::{c_char, c_int, c_long, c_void, CStr},
    io,
    ptr::{self, NonNull},
};

pub const RATE: i32 = 48_000;
type Logger = unsafe extern "C" fn(*const c_char, *mut c_void);
type ErrorHandler = unsafe extern "C" fn(c_int, *mut c_void) -> c_int;
extern "C" {
    fn openmpt_module_create_from_memory2(
        data: *const c_void,
        size: usize,
        log: Option<Logger>,
        log_user: *mut c_void,
        err: Option<ErrorHandler>,
        err_user: *mut c_void,
        code: *mut c_int,
        message: *mut *const c_char,
        controls: *const c_void,
    ) -> *mut c_void;
    fn openmpt_log_func_silent(message: *const c_char, user: *mut c_void);
    fn openmpt_module_destroy(module: *mut c_void);
    fn openmpt_module_get_num_subsongs(module: *mut c_void) -> i32;
    fn openmpt_module_select_subsong(module: *mut c_void, subsong: i32) -> c_int;
    fn openmpt_module_read_interleaved_float_stereo(
        module: *mut c_void,
        rate: i32,
        frames: usize,
        out: *mut f32,
    ) -> usize;
    fn gme_open_data(
        data: *const c_void,
        size: c_long,
        out: *mut *mut c_void,
        rate: c_int,
    ) -> *const c_char;
    fn gme_delete(emu: *mut c_void);
    fn gme_track_count(emu: *const c_void) -> c_int;
    fn gme_start_track(emu: *mut c_void, track: c_int) -> *const c_char;
    fn gme_play(emu: *mut c_void, count: c_int, out: *mut i16) -> *const c_char;
    fn gme_seek_samples(emu: *mut c_void, n: c_int) -> *const c_char;
    fn gme_track_ended(emu: *const c_void) -> c_int;
    fn gme_track_info(emu: *const c_void, out: *mut *mut GmeInfo, track: c_int) -> *const c_char;
    fn gme_free_info(info: *mut GmeInfo);
    fn gme_set_fade_msecs(emu: *mut c_void, start: c_int, length: c_int);
}

#[repr(C)]
struct GmeInfo {
    length: c_int,
    intro_length: c_int,
    loop_length: c_int,
    play_length: c_int,
    fade_length: c_int,
    reserved: [c_int; 11],
}
fn failed(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}
fn gme_result(message: *const c_char) -> io::Result<()> {
    if message.is_null() {
        return Ok(());
    }
    // SAFETY: called only with libgme's null-or-terminated error message.
    Err(failed(
        &unsafe { CStr::from_ptr(message) }.to_string_lossy(),
    ))
}

pub struct Tracker(NonNull<c_void>);
// SAFETY: module handle is exclusively owned and libopenmpt's API permits
// separate independent instances and does not pin them to a thread.
unsafe impl Send for Tracker {}
impl Drop for Tracker {
    fn drop(&mut self) {
        // SAFETY: this handle is non-null and closed once.
        unsafe {
            openmpt_module_destroy(self.0.as_ptr());
        }
    }
}
impl Tracker {
    pub fn open(data: &[u8], subsong: u32) -> io::Result<Self> {
        // SAFETY: data is available to libopenmpt for the duration of create;
        // no pointer to the input survives. Null arguments are optional.
        let module = unsafe {
            openmpt_module_create_from_memory2(
                data.as_ptr().cast(),
                data.len(),
                Some(openmpt_log_func_silent),
                ptr::null_mut(),
                None,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            )
        };
        let this =
            Self(NonNull::new(module).ok_or_else(|| failed("libopenmpt rejected the module"))?);
        let index = i32::try_from(subsong).map_err(|_| failed("invalid tracker subsong"))?;
        // SAFETY: live module handle and checked subsong number.
        if index >= this.subsongs() as i32
            || unsafe { openmpt_module_select_subsong(this.0.as_ptr(), index) } == 0
        {
            return Err(failed("unknown tracker subsong"));
        }
        Ok(this)
    }
    pub fn subsongs(&self) -> u32 {
        // SAFETY: live module handle, receive a scalar.
        unsafe { openmpt_module_get_num_subsongs(self.0.as_ptr()) }.max(0) as u32
    }
    pub fn read(&mut self, out: &mut [f32]) -> usize {
        // SAFETY: the stereo output can hold count * 2 f32 elements.
        unsafe {
            openmpt_module_read_interleaved_float_stereo(
                self.0.as_ptr(),
                RATE,
                out.len() / 2,
                out.as_mut_ptr(),
            )
        }
    }
}

pub struct Game(NonNull<c_void>);
// SAFETY: emulators are independent and exclusively accessed.
unsafe impl Send for Game {}
impl Drop for Game {
    fn drop(&mut self) {
        // SAFETY: this handle is non-null and closed once.
        unsafe {
            gme_delete(self.0.as_ptr());
        }
    }
}
impl Game {
    pub fn open(data: &[u8], subsong: u32) -> io::Result<(Self, u64)> {
        let len = c_long::try_from(data.len()).map_err(|_| failed("game track too large"))?;
        let mut emu = ptr::null_mut();
        // SAFETY: libgme copies len readable bytes; the handle is written to emu.
        gme_result(unsafe { gme_open_data(data.as_ptr().cast(), len, &mut emu, RATE) })?;
        let this = Self(NonNull::new(emu).ok_or_else(|| failed("libgme returned no emulator"))?);
        let index = i32::try_from(subsong).map_err(|_| failed("invalid game music subsong"))?;
        if subsong >= this.subsongs() {
            return Err(failed("unknown game music subsong"));
        }
        let mut info = ptr::null_mut();
        // SAFETY: live emu, valid index and output slot; free the returned info
        // immediately after copying the desired scalar.
        gme_result(unsafe { gme_track_info(emu, &mut info, index) })?;
        let info = NonNull::new(info).ok_or_else(|| failed("libgme returned no track metadata"))?;
        let millis = unsafe {
            let n = (*info.as_ptr()).play_length;
            gme_free_info(info.as_ptr());
            n.clamp(1, 6 * 3600 * 1000)
        };
        // SAFETY: live emu, checked index and finite bounded time in ms.
        gme_result(unsafe { gme_start_track(emu, index) })?;
        unsafe {
            gme_set_fade_msecs(emu, millis, 2500);
        }
        Ok((this, (millis as u64 + 2500) * RATE as u64 / 1000))
    }
    pub fn subsongs(&self) -> u32 {
        // SAFETY: live emulator handle, receive a scalar.
        unsafe { gme_track_count(self.0.as_ptr()) }.max(0) as u32
    }
    pub fn read(&mut self, out: &mut [i16]) -> io::Result<usize> {
        let n = out.len().min(8192) / 2 * 2;
        // SAFETY: n i16s fit and a live handle is held.
        if unsafe { gme_track_ended(self.0.as_ptr()) } != 0 {
            return Ok(0);
        }
        gme_result(unsafe { gme_play(self.0.as_ptr(), n as c_int, out.as_mut_ptr()) })?;
        Ok(n / 2)
    }
    pub fn seek(&mut self, frame: u64) -> io::Result<()> {
        let i = frame
            .checked_mul(2)
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| failed("invalid game music seek"))?;
        // SAFETY: handle is live, time is measured in interleaved samples.
        gme_result(unsafe { gme_seek_samples(self.0.as_ptr(), i) })
    }
}
