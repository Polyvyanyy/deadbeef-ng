//! ALSA output. Device calls, including recovery, live outside the pull source.
//! Native DSD, DoP, and hardware-only PCM require a direct kernel PCM.
#![forbid(unsafe_code)]

use alsa::{
    device_name::HintIter,
    pcm::{Access, Format, HwParams, State, Type, PCM},
    Direction, ValueOr,
};
use ddb_plugin_api::{
    AlsaRoute, AudioOutput, BitOrder, DsdWord, OutputDevice, OutputError, Render, WireEncoding,
    WireFormat,
};
use std::{
    ffi::CString,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        mpsc::{self, Receiver, Sender},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const DEVICE_WAIT_MS: u32 = 12;
const CONTROL_TIMEOUT: Duration = Duration::from_secs(3);
type Reply = Sender<Result<(), OutputError>>;

enum Control {
    Active(bool, Reply),
    Drain(Reply),
    Stop,
}

#[derive(Default)]
pub struct AlsaOutput {
    opened: Option<Opened>,
    worker: Option<JoinHandle<()>>,
    control: Option<Sender<Control>>,
    faults: Option<Receiver<OutputError>>,
    delay: Arc<AtomicU64>,
    active_route: Option<AlsaRoute>,
    /// Require a direct kernel PCM for all formats, not only Native DSD and DoP.
    pub hardware_only: bool,
    filter_real_devices: Option<Arc<AtomicBool>>,
    resampling: Option<Arc<AtomicBool>>,
    resampling_override: Option<Arc<AtomicU8>>,
    resampling_applied: Option<Arc<AtomicU8>>,
}

struct Opened {
    pcm: PCM,
    format: WireFormat,
    period_frames: usize,
    route: Option<AlsaRoute>,
    exact: bool,
}

fn observed_route(kind: alsa::Result<Type>) -> Option<AlsaRoute> {
    match kind {
        Ok(Type::Hw) => Some(AlsaRoute::KernelPcm),
        Ok(_) => Some(AlsaRoute::SoftwarePlugin),
        Err(_) => None,
    }
}

fn tail_ready_to_drain(tail_written: bool, elapsed: Duration) -> Result<bool, OutputError> {
    if tail_written {
        return Ok(true);
    }
    if elapsed >= CONTROL_TIMEOUT {
        return Err(OutputError::Backend(
            "ALSA did not write the final buffer before drain timeout".into(),
        ));
    }
    Ok(false)
}

fn format_alsa(encoding: WireEncoding) -> Option<Format> {
    use WireEncoding::*;
    Some(match encoding {
        S16Le => Format::S16LE,
        S24PackedLe | Dop24PackedLe => Format::S243LE,
        S24Le => Format::S24LE,
        S32Le | DopS32Le => Format::S32LE,
        F32Le => Format::FloatLE,
        NativeDsd {
            word,
            order: BitOrder::MsbFirst,
        } => match word {
            DsdWord::U8 => Format::DSDU8,
            DsdWord::U16Be => Format::DSDU16BE,
            DsdWord::U16Le => Format::DSDU16LE,
            DsdWord::U32Be => Format::DSDU32BE,
            DsdWord::U32Le => Format::DSDU32LE,
        },
        NativeDsd { .. } => return None,
    })
}

fn device_error(err: alsa::Error) -> OutputError {
    match err.errno() {
        libc::EBUSY => OutputError::Busy(err.to_string()),
        libc::ENOENT | libc::ENODEV | libc::ENXIO => OutputError::Unavailable(err.to_string()),
        _ => OutputError::Backend(err.to_string()),
    }
}

fn pcm_constraint_error(
    error: alsa::Error,
    format: WireFormat,
    preserve_busy: bool,
) -> OutputError {
    if preserve_busy && error.errno() == libc::EBUSY {
        device_error(error)
    } else {
        OutputError::Unsupported(format)
    }
}

fn verify_hardware_pcm(name: &str, kind: alsa::Result<Type>) -> Result<(), OutputError> {
    match kind {
        Ok(Type::Hw) => Ok(()),
        Ok(kind) => Err(OutputError::Unavailable(format!(
            "ALSA device {name:?} uses {kind:?}, not a direct hardware PCM"
        ))),
        Err(error) => Err(OutputError::Unavailable(format!(
            "could not verify ALSA device {name:?} as direct hardware: {error}"
        ))),
    }
}

fn open_pcm_configured(
    name: &str,
    format: WireFormat,
    hardware_only: bool,
    allow_resample: bool,
) -> Result<Opened, OutputError> {
    let unsupported = || OutputError::Unsupported(format);
    let raw = format_alsa(format.encoding).ok_or_else(unsupported)?;
    if format.rate == 0 || format.channels == 0 {
        return Err(unsupported());
    }
    let strict = hardware_only || format.is_passthrough();
    if strict && !name.starts_with("hw:") {
        return Err(OutputError::Unavailable(
            "select a direct ALSA hw: device for this mode".into(),
        ));
    }
    let c_name = CString::new(name)
        .map_err(|_| OutputError::Unavailable("invalid ALSA device name".into()))?;
    let pcm = PCM::open(&c_name, Direction::Playback, true).map_err(device_error)?;
    let kind = pcm.get_type();
    if strict {
        // ALSA configuration may redefine an hw: name as a software plugin.
        // Inspect the same handle that will be configured and used for samples.
        verify_hardware_pcm(name, kind)?;
    }
    {
        let hw = HwParams::any(&pcm).map_err(device_error)?;
        // Preserve a real contention failure when negotiating a named direct
        // PCM. Do not change the format retry rules for ALSA plugins or
        // strict/raw modes, and do not infer hardware from the name alone.
        let preserve_busy = !strict && name.starts_with("hw:CARD=") && matches!(kind, Ok(Type::Hw));
        let constraint = |error| pcm_constraint_error(error, format, preserve_busy);
        hw.set_access(Access::RWInterleaved).map_err(constraint)?;
        hw.set_rate_resample(!strict && allow_resample)
            .map_err(constraint)?;
        hw.set_format(raw).map_err(constraint)?;
        hw.set_channels(format.channels as u32)
            .map_err(constraint)?;
        hw.set_rate(format.rate, ValueOr::Nearest)
            .map_err(constraint)?;
        // Request a time-based period instead of sleeping a fixed interval at
        // every sample rate. The actual period is read back after applying it.
        hw.set_period_size_near((format.rate / 200).max(32).into(), ValueOr::Nearest)
            .map_err(device_error)?;
        hw.set_buffer_size_near((format.rate / 25).max(128).into())
            .map_err(device_error)?;
        pcm.hw_params(&hw).map_err(|e| {
            if e.errno() == libc::EINVAL {
                unsupported()
            } else {
                device_error(e)
            }
        })?;
    }
    let period_frames = {
        let current = pcm.hw_params_current().map_err(device_error)?;
        if current.get_rate().map_err(device_error)? != format.rate
            || current.get_format().map_err(device_error)? != raw
            || current.get_channels().map_err(device_error)? != format.channels as u32
            || pcm.frames_to_bytes(1) != format.frame_bytes() as isize
        {
            return Err(unsupported());
        }
        usize::try_from(current.get_period_size().map_err(device_error)?)
            .ok()
            .filter(|n| *n > 0 && n.saturating_mul(format.frame_bytes()) <= 4 * 1024 * 1024)
            .ok_or_else(unsupported)?
    };
    {
        let sw = pcm.sw_params_current().map_err(device_error)?;
        sw.set_avail_min(period_frames as _).map_err(device_error)?;
        sw.set_start_threshold(period_frames as _)
            .map_err(device_error)?;
        pcm.sw_params(&sw).map_err(device_error)?;
    }
    Ok(Opened {
        pcm,
        format,
        period_frames,
        route: observed_route(kind),
        exact: strict,
    })
}

#[cfg(test)]
fn open_pcm(name: &str, format: WireFormat, hardware_only: bool) -> Result<Opened, OutputError> {
    open_pcm_configured(name, format, hardware_only, false)
}

fn recover(pcm: &PCM, e: alsa::Error, raw: bool) -> Result<bool, OutputError> {
    if pcm.state() == State::Disconnected {
        return Err(OutputError::Unavailable("ALSA output disconnected".into()));
    }
    match e.errno() {
        libc::EAGAIN | libc::EINTR => Ok(false),
        libc::EPIPE | libc::ESTRPIPE if raw => Err(OutputError::Unavailable(
            "Raw ALSA stream interrupted; reopen the exact output to continue".into(),
        )),
        libc::EPIPE => {
            pcm.prepare().map_err(device_error)?;
            Ok(true)
        }
        libc::ESTRPIPE => match pcm.resume() {
            Ok(()) => Ok(true),
            // Suspend recovery must remain interruptible by stop.
            Err(e) if e.errno() == libc::EAGAIN => {
                thread::sleep(Duration::from_millis(DEVICE_WAIT_MS.into()));
                Ok(false)
            }
            Err(_) => {
                pcm.prepare().map_err(device_error)?;
                Ok(true)
            }
        },
        _ => Err(device_error(e)),
    }
}

fn silence_period(
    data: &mut [u8],
    cursor: &mut usize,
    valid: &mut usize,
    fade_left: &mut usize,
    fade_frames: usize,
) {
    data.fill(0);
    *cursor = 0;
    *valid = data.len();
    *fade_left = fade_frames;
}

fn fade_in(data: &mut [u8], format: WireFormat, remaining: &mut usize, total: usize) {
    let width = format.frame_bytes() / usize::from(format.channels);
    for frame in data.chunks_exact_mut(format.frame_bytes()).take(*remaining) {
        let gain = (total - *remaining) as f64 / total as f64;
        for sample in frame.chunks_exact_mut(width) {
            match format.encoding {
                WireEncoding::S16Le => {
                    let value = i16::from_le_bytes([sample[0], sample[1]]);
                    sample.copy_from_slice(&((f64::from(value) * gain) as i16).to_le_bytes());
                }
                WireEncoding::S24PackedLe => {
                    let sign = if sample[2] & 0x80 == 0 { 0 } else { 255 };
                    let value = i32::from_le_bytes([sample[0], sample[1], sample[2], sign]);
                    sample.copy_from_slice(&((f64::from(value) * gain) as i32).to_le_bytes()[..3]);
                }
                WireEncoding::S24Le | WireEncoding::S32Le => {
                    let value = i32::from_le_bytes([sample[0], sample[1], sample[2], sample[3]]);
                    sample.copy_from_slice(&((f64::from(value) * gain) as i32).to_le_bytes());
                }
                WireEncoding::F32Le => {
                    let value = f32::from_le_bytes([sample[0], sample[1], sample[2], sample[3]]);
                    sample.copy_from_slice(
                        &(if value.is_finite() {
                            value * gain as f32
                        } else {
                            0.0
                        })
                        .to_le_bytes(),
                    );
                }
                _ => {}
            }
        }
        *remaining -= 1;
    }
}

impl AlsaOutput {
    pub fn set_policy_flags(
        &mut self,
        filter_real_devices: Arc<AtomicBool>,
        resampling: Arc<AtomicBool>,
        override_flag: Arc<AtomicU8>,
        applied_flag: Arc<AtomicU8>,
    ) {
        self.filter_real_devices = Some(filter_real_devices);
        self.resampling = Some(resampling);
        self.resampling_override = Some(override_flag);
        self.resampling_applied = Some(applied_flag);
    }

    fn control(&self, signal: impl FnOnce(Reply) -> Control) -> Result<(), OutputError> {
        let Some(channel) = &self.control else {
            return Ok(());
        };
        let (send, recv) = mpsc::channel();
        channel
            .send(signal(send))
            .map_err(|_| OutputError::Unavailable("ALSA stream exited".into()))?;
        recv.recv_timeout(CONTROL_TIMEOUT)
            .map_err(|_| OutputError::Backend("ALSA control timed out".into()))?
    }
}

fn run(
    opened: Opened,
    mut source: Box<dyn Render>,
    control: Receiver<Control>,
    delay: Arc<AtomicU64>,
) -> Result<(), OutputError> {
    let Opened {
        pcm,
        format,
        period_frames,
        exact,
        ..
    } = opened;
    let frame_bytes = format.frame_bytes();
    let mut data = vec![0; period_frames * frame_bytes];
    let mut cursor = 0;
    let mut valid = 0;
    let mut eof = false;
    let mut active = true;
    let mut draining: Option<(Instant, Reply)> = None;
    let fade_frames = usize::try_from((format.rate / 200).max(1)).unwrap_or(1);
    let mut fade_left = 0;
    let raw = exact || format.is_passthrough();
    loop {
        let message = if !active || (eof && cursor == valid) {
            control
                .recv_timeout(Duration::from_millis(DEVICE_WAIT_MS.into()))
                .ok()
        } else {
            control.try_recv().ok()
        };
        match message {
            Some(Control::Stop) => {
                let _ = pcm.drop();
                return Ok(());
            }
            Some(Control::Active(next, reply)) => {
                let res = if active == next {
                    Ok(())
                } else if pcm.state() == State::Running || pcm.state() == State::Paused {
                    pcm.pause(!next).map_err(device_error)
                } else {
                    Ok(())
                };
                if res.is_ok() {
                    active = next;
                }
                let _ = reply.send(res);
            }
            Some(Control::Drain(reply)) => {
                draining = Some((Instant::now(), reply));
            }
            None => {}
        }
        if let Ok(frames) = pcm.delay() {
            delay.store(frames.max(0) as u64, Ordering::Relaxed);
        }
        if let Some((started, reply)) = draining.take() {
            // The player can ask to drain as soon as the source rendered
            // EOF. Finish partial writes before draining the hardware queue.
            match tail_ready_to_drain(cursor == valid, started.elapsed()) {
                Ok(false) => draining = Some((started, reply)),
                Err(error) => {
                    let _ = reply.send(Err(error));
                }
                Ok(true) => match pcm.drain() {
                    Err(e) if e.errno() == libc::EAGAIN && started.elapsed() < CONTROL_TIMEOUT => {
                        draining = Some((started, reply));
                        thread::sleep(Duration::from_millis(DEVICE_WAIT_MS.into()));
                    }
                    result => {
                        if result.is_ok() {
                            delay.store(0, Ordering::Relaxed);
                            active = false;
                        }
                        let _ = reply.send(result.map_err(device_error));
                    }
                },
            }
        }
        if !active || (eof && cursor == valid) {
            continue;
        }
        match pcm.wait(Some(DEVICE_WAIT_MS)) {
            Ok(false) => continue,
            Err(e) => {
                if recover(&pcm, e, raw)? {
                    delay.store(0, Ordering::Relaxed);
                    silence_period(
                        &mut data,
                        &mut cursor,
                        &mut valid,
                        &mut fade_left,
                        fade_frames,
                    );
                }
                continue;
            }
            Ok(true) => {}
        }
        if cursor == valid {
            let report = source.render(&mut data);
            if report.output_frames > period_frames || report.media_frames > report.output_frames {
                return Err(OutputError::Backend("invalid render report".into()));
            }
            cursor = 0;
            valid = report.output_frames * frame_bytes;
            eof = report.eof;
            if fade_left != 0 {
                fade_in(&mut data[..valid], format, &mut fade_left, fade_frames);
            }
            if valid == 0 {
                continue;
            }
        }
        match pcm.io_bytes().writei(&data[cursor..valid]) {
            Ok(n) if n <= (valid - cursor) / frame_bytes => cursor += n * frame_bytes,
            Ok(_) => return Err(OutputError::Backend("invalid ALSA write size".into())),
            Err(e) => {
                if recover(&pcm, e, raw)? {
                    delay.store(0, Ordering::Relaxed);
                    silence_period(
                        &mut data,
                        &mut cursor,
                        &mut valid,
                        &mut fade_left,
                        fade_frames,
                    );
                }
            }
        }
    }
}

impl AudioOutput for AlsaOutput {
    fn devices(&mut self) -> Result<Vec<OutputDevice>, OutputError> {
        let devices = HintIter::new_str(None, "pcm").map_err(device_error)?;
        let mut result = Vec::new();
        for hint in devices {
            if hint.direction == Some(Direction::Capture) {
                continue;
            }
            let Some(id) = hint.name else { continue };
            let hardware = id.starts_with("hw:");
            let filtered = self
                .filter_real_devices
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire));
            if (self.hardware_only && !hardware)
                || (filtered && !hardware && !id.starts_with("plughw:"))
            {
                continue;
            }
            if result.iter().any(|device: &OutputDevice| device.id == id) {
                continue;
            }
            result.push(OutputDevice {
                name: hint
                    .desc
                    .map(|s| s.replace('\n', " "))
                    .unwrap_or_else(|| id.clone()),
                id,
                hardware,
            });
        }
        Ok(result)
    }

    fn open(&mut self, device: Option<&str>, requested: WireFormat) -> Result<(), OutputError> {
        self.stop()?;
        let name = device.unwrap_or("default");
        let resampling = match self
            .resampling_override
            .as_ref()
            .map_or(0, |flag| flag.load(Ordering::Acquire))
        {
            1 => false,
            2 => true,
            _ => self
                .resampling
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire)),
        };
        self.opened = Some(open_pcm_configured(
            name,
            requested,
            self.hardware_only,
            resampling,
        )?);
        if let Some(flag) = &self.resampling_applied {
            let enabled = resampling && !self.hardware_only && !requested.is_passthrough();
            flag.store(if enabled { 2 } else { 1 }, Ordering::Release);
        }
        Ok(())
    }

    fn start(&mut self, source: Box<dyn Render>) -> Result<(), OutputError> {
        let Some(opened) = self.opened.take() else {
            return Err(OutputError::Unavailable("ALSA stream is not open".into()));
        };
        if opened.format != source.format() {
            return Err(OutputError::Unsupported(source.format()));
        }
        let route = opened.route;
        let (control, recv) = mpsc::channel();
        let (faults, fault_rx) = mpsc::channel();
        let delay = self.delay.clone();
        let worker = thread::Builder::new()
            .name("alsa-output".into())
            .spawn(move || {
                if let Err(e) = run(opened, source, recv, delay) {
                    let _ = faults.send(e);
                }
            })
            .map_err(|e| OutputError::Backend(e.to_string()))?;
        self.worker = Some(worker);
        self.active_route = route;
        self.control = Some(control);
        self.faults = Some(fault_rx);
        Ok(())
    }

    fn set_active(&mut self, active: bool) -> Result<(), OutputError> {
        self.control(|reply| Control::Active(active, reply))
    }

    fn delay_frames(&self) -> u64 {
        self.delay.load(Ordering::Relaxed)
    }

    fn drain(&mut self) -> Result<(), OutputError> {
        self.control(Control::Drain)
    }

    fn stop(&mut self) -> Result<(), OutputError> {
        if let Some(channel) = self.control.take() {
            let _ = channel.send(Control::Stop);
        }
        // Never join indefinitely after a driver/plugin failure. A timed
        // out worker retains ownership, preventing a second PCM from opening.
        if let Some(worker) = &self.worker {
            let stop = Instant::now();
            while !worker.is_finished() {
                if stop.elapsed() >= CONTROL_TIMEOUT {
                    return Err(OutputError::Busy(
                        "ALSA worker has not acknowledged stop".into(),
                    ));
                }
                thread::sleep(Duration::from_millis(2));
            }
        }
        self.opened = None;
        self.faults = None;
        self.active_route = None;
        self.delay.store(0, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| OutputError::Backend("ALSA output thread panicked".into()))?;
        }
        Ok(())
    }

    fn poll_error(&mut self) -> Option<OutputError> {
        self.faults.as_ref().and_then(|rx| rx.try_recv().ok())
    }

    fn alsa_route(&self) -> Option<AlsaRoute> {
        if let Some(opened) = &self.opened {
            return opened.route;
        }
        self.active_route.filter(|_| {
            self.worker
                .as_ref()
                .is_some_and(|worker| !worker.is_finished())
        })
    }
}

impl Drop for AlsaOutput {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_tail_can_wait_but_must_not_drain_on_timeout() {
        assert!(!tail_ready_to_drain(false, CONTROL_TIMEOUT - Duration::from_millis(1)).unwrap());
        assert!(tail_ready_to_drain(true, CONTROL_TIMEOUT).unwrap());
        let error = tail_ready_to_drain(false, CONTROL_TIMEOUT).unwrap_err();
        assert!(matches!(
            error,
            OutputError::Backend(message) if message.contains("final buffer")
        ));
    }

    #[test]
    fn negotiated_alsa_null_accepts_high_rate_packed_samples() {
        let wire = WireFormat {
            rate: 384_000,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::S24PackedLe,
        };
        let opened = open_pcm("null", wire, false).unwrap();
        assert_eq!(opened.pcm.frames_to_bytes(1), 6);
        assert!(opened.period_frames > 0);
        assert_eq!(opened.route, Some(AlsaRoute::SoftwarePlugin));
    }

    struct Finite {
        format: WireFormat,
        left: usize,
        submitted: Arc<AtomicU64>,
    }

    impl Render for Finite {
        fn format(&self) -> WireFormat {
            self.format
        }
        fn render(&mut self, buffer: &mut [u8]) -> ddb_plugin_api::RenderReport {
            let frames = self.left.min(buffer.len() / self.format.frame_bytes());
            buffer[..frames * self.format.frame_bytes()].fill(0);
            self.left -= frames;
            self.submitted.fetch_add(frames as u64, Ordering::Release);
            ddb_plugin_api::RenderReport {
                media_frames: frames,
                output_frames: frames,
                eof: self.left == 0,
            }
        }
    }

    #[test]
    fn virtual_alsa_writes_and_drains_a_short_tail_at_high_rate() {
        let wire = WireFormat {
            rate: 384_000,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::S24PackedLe,
        };
        let mut device = AlsaOutput::default();
        device.open(Some("null"), wire).unwrap();
        let submitted = Arc::new(AtomicU64::new(0));
        device
            .start(Box::new(Finite {
                format: wire,
                left: 8003,
                submitted: submitted.clone(),
            }))
            .unwrap();
        let until = Instant::now() + CONTROL_TIMEOUT;
        while submitted.load(Ordering::Acquire) < 8003 && Instant::now() < until {
            assert_eq!(device.poll_error(), None);
            thread::sleep(Duration::from_millis(3));
        }
        assert_eq!(submitted.load(Ordering::Acquire), 8003);
        device.drain().unwrap();
        device.stop().unwrap();
    }

    #[test]
    fn new_negotiation_does_not_publish_the_previous_stream_fault() {
        let wire = WireFormat {
            rate: 48_000,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::S16Le,
        };
        let mut output = AlsaOutput::default();
        output.open(Some("null"), wire).unwrap();

        // An old worker can report a fault before its control owner next
        // polls. A rejected negotiation must not leak it into a later open.
        let (fault, receiver) = mpsc::channel();
        output.faults = Some(receiver);
        let error = device_error(alsa::Error::new("snd_pcm_writei", libc::EBUSY));
        assert!(matches!(error, OutputError::Busy(_)));
        fault.send(error).unwrap();
        drop(fault);

        let unsupported = WireFormat { rate: 0, ..wire };
        assert_eq!(
            output.open(Some("null"), unsupported),
            Err(OutputError::Unsupported(unsupported))
        );
        output.open(Some("null"), wire).unwrap();
        assert_eq!(output.alsa_route(), Some(AlsaRoute::SoftwarePlugin));
        // Playback polls for faults before starting to feed the new output.
        assert_eq!(output.poll_error(), None);
        output.stop().unwrap();
    }

    #[test]
    fn named_direct_pcm_constraint_preserves_only_real_busy() {
        let wire = WireFormat {
            rate: 48_000,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::S16Le,
        };
        let injected = |errno, preserve_busy| {
            pcm_constraint_error(
                alsa::Error::new("snd_pcm_hw_params_set_format", errno),
                wire,
                preserve_busy,
            )
        };
        assert!(matches!(injected(libc::EBUSY, true), OutputError::Busy(_)));
        assert_eq!(injected(libc::EBUSY, false), OutputError::Unsupported(wire));
        for errno in [libc::EINVAL, libc::ENOTSUP] {
            assert_eq!(injected(errno, true), OutputError::Unsupported(wire));
        }
        assert!(matches!(
            device_error(alsa::Error::new("snd_pcm_open", libc::EBUSY)),
            OutputError::Busy(_)
        ));
    }

    #[test]
    fn only_known_hardware_pcm_type_passes_strict_check() {
        assert_eq!(verify_hardware_pcm("hw:0,0", Ok(Type::Hw)), Ok(()));
        let unknown = alsa::Error::unsupported("snd_pcm_type");
        assert_eq!(observed_route(Ok(Type::Hw)), Some(AlsaRoute::KernelPcm));
        assert_eq!(observed_route(Err(unknown)), None);
        assert!(matches!(
            verify_hardware_pcm("hw:0,0", Err(unknown)),
            Err(OutputError::Unavailable(message)) if message.contains("could not verify")
        ));
    }

    #[test]
    fn passthrough_refuses_converting_device_names() {
        let wire = WireFormat {
            rate: 176_400,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::DopS32Le,
        };
        assert!(matches!(
            open_pcm("null", wire, false),
            Err(OutputError::Unavailable(_))
        ));
        assert!(matches!(
            open_pcm("plughw:0,0", wire, false),
            Err(OutputError::Unavailable(_))
        ));
    }
}
