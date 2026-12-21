//! Native PipeWire output. Device management stays on the control loop;
//! only the mapped data buffer and owned pull source reach the RT listener.
#![deny(unsafe_op_in_unsafe_fn)]

pub mod probe;

mod alsa_sink;
pub use alsa_sink::{resolve_alsa_sink, ResolvedAlsaSink};

use ddb_plugin_api::{
    AudioOutput, BitOrder, DsdWord, OutputDevice, OutputDiagnostics, OutputError, Render,
    WireEncoding, WireFormat,
};
use pipewire::{self as pw, properties::properties, spa};
use pw::stream::{Stream, StreamFlags, StreamState};
use rtrb::{Consumer, Producer, RingBuffer};
use spa::{
    param::audio::{AudioFormat, AudioInfoRaw},
    pod::{serialize::PodSerializer, Object, Pod, Property, Value, ValueArray},
    sys,
    utils::Id,
};
use std::{
    cell::{Cell, RefCell},
    io::Cursor,
    mem,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

mod diagnostics;
mod drain;
mod routing_format;

const IO_TIMEOUT: Duration = Duration::from_secs(3);
const ITERATION: Duration = Duration::from_millis(8);
const FORMAT_SETTLE_TIMEOUT: Duration = Duration::from_millis(350);
const CLOCK_SETTLE_TIMEOUT: Duration = Duration::from_millis(2000);

type Reply = Sender<Result<(), OutputError>>;
type OpenReply = Sender<Result<(), OpenFailure>>;

#[derive(Clone, Debug, Eq, PartialEq)]
struct SinkIdentity {
    core_cookie: u32,
    global_id: u32,
    serial: String,
}

struct DopRetry {
    selector: String,
    identity: SinkIdentity,
    alternate: WireFormat,
    layout: routing_format::PackedLayout,
}

impl DopRetry {
    fn matches(&self, device: Option<&str>, wire: WireFormat) -> bool {
        device == Some(self.selector.as_str()) && wire == self.alternate
    }

    fn check_endpoint(&self, identity: Option<&SinkIdentity>) -> Result<(), OutputError> {
        if identity == Some(&self.identity) {
            Ok(())
        } else {
            Err(OutputError::Unavailable(
                "the selected PipeWire sink changed before the packed DoP retry".into(),
            ))
        }
    }

    fn check_offer(
        &self,
        current: Option<routing_format::PackedLayout>,
    ) -> Result<(), OutputError> {
        if current == Some(self.layout) {
            Ok(())
        } else {
            Err(OutputError::Unavailable(
                "the selected PipeWire sink no longer advertises the exact packed DoP carrier"
                    .into(),
            ))
        }
    }
}

struct OpenFailure {
    error: OutputError,
    retry: Option<DopRetry>,
}

enum Control {
    Active(bool, Reply),
    Drain(Reply),
    Stop,
}

#[derive(Default)]
pub struct PipeWireOutput {
    worker: Option<JoinHandle<()>>,
    control: Option<Sender<Control>>,
    render: Option<Producer<Box<dyn Render>>>,
    error: Option<Receiver<OutputError>>,
    delay: Arc<AtomicU64>,
    graph_rate: Arc<AtomicU64>,
    evidence: Arc<diagnostics::Evidence>,
    format: Option<WireFormat>,
    dop_retry: Option<DopRetry>,
    alsa_sink: Option<ResolvedAlsaSink>,
    /// DoP is raw PCM to the graph. Only enable it for a known DoP-capable
    /// physical endpoint; it is never inferred from an integer sample width.
    pub allow_dop: bool,
    /// For unconverted PCM, opt into exact graph rate on a selected sink.
    pub strict_pcm: bool,
}

fn backend(e: impl std::fmt::Display) -> OutputError {
    OutputError::Backend(e.to_string())
}

fn open_core() -> Result<(pw::main_loop::MainLoopRc, pw::core::CoreRc), OutputError> {
    pw::init();
    let loop_ = pw::main_loop::MainLoopRc::new(None).map_err(backend)?;
    let context = pw::context::ContextRc::new(&loop_, None).map_err(backend)?;
    let core = context
        .connect_rc(None)
        .map_err(|e| OutputError::Unavailable(e.to_string()))?;
    Ok((loop_, core))
}

struct Sink {
    global_id: u32,
    device: OutputDevice,
    serial: Option<String>,
}

fn sinks(
    loop_: &pw::main_loop::MainLoopRc,
    core: &pw::core::CoreRc,
) -> Result<(Vec<Sink>, Option<u32>), OutputError> {
    let registry = core.get_registry().map_err(backend)?;
    let found = Rc::new(RefCell::new(Vec::new()));
    let collect = found.clone();
    let _globals = registry
        .add_listener_local()
        .global(move |global| {
            let Some(props) = global.props else { return };
            if props.get("media.class") != Some("Audio/Sink") {
                return;
            }
            let Some(id) = props.get("node.name") else {
                return;
            };
            let name = props
                .get("node.description")
                .or_else(|| props.get("node.nick"))
                .unwrap_or(id);
            let hardware =
                props.get("device.api") == Some("alsa") || props.get("api.alsa.path").is_some();
            collect.borrow_mut().push(Sink {
                global_id: global.id,
                device: OutputDevice {
                    id: id.into(),
                    name: name.into(),
                    hardware,
                },
                serial: props.get("object.serial").map(str::to_owned),
            });
        })
        .register();
    let seq = core.sync(0).map_err(backend)?;
    let done = Rc::new(Cell::new(false));
    let signal = done.clone();
    let cookie = Rc::new(Cell::new(None));
    let identity = cookie.clone();
    let _receive = core
        .add_listener_local()
        .info(move |info| {
            if info.id() == pw::core::PW_ID_CORE && info.cookie() != 0 {
                identity.set(Some(info.cookie()));
            }
        })
        .done(move |id, received| {
            if id == pw::core::PW_ID_CORE && seq == received {
                signal.set(true);
            }
        })
        .register();
    let at = Instant::now();
    while !done.get() && at.elapsed() < IO_TIMEOUT {
        loop_.loop_().iterate(ITERATION);
    }
    if !done.get() {
        return Err(OutputError::Unavailable(
            "PipeWire registry did not respond".into(),
        ));
    }
    let mut result = found.take();
    result.sort_by(|a, b| a.device.id.cmp(&b.device.id));
    result.dedup_by(|a, b| a.device.id == b.device.id);
    Ok((result, cookie.get()))
}

fn devices() -> Result<Vec<OutputDevice>, OutputError> {
    let (loop_, core) = open_core()?;
    let mut result: Vec<_> = sinks(&loop_, &core)?
        .0
        .into_iter()
        .map(|s| s.device)
        .collect();
    result.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    Ok(result)
}

fn pcm_format(encoding: WireEncoding) -> Option<AudioFormat> {
    use WireEncoding::*;
    Some(match encoding {
        S16Le => AudioFormat::S16LE,
        S24PackedLe | Dop24PackedLe => AudioFormat::S24LE,
        S24Le => AudioFormat::S24_32LE,
        S32Le | DopS32Le => AudioFormat::S32LE,
        F32Le => AudioFormat::F32LE,
        NativeDsd { .. } => return None,
    })
}

fn dsd_parameters(format: WireFormat) -> Option<(i32, i32, u32)> {
    let WireEncoding::NativeDsd { word, order } = format.encoding else {
        return None;
    };
    let interleave: i32 = match word {
        DsdWord::U8 => 1,
        DsdWord::U16Be => 2,
        DsdWord::U16Le => -2,
        DsdWord::U32Be => 4,
        DsdWord::U32Le => -4,
    };
    let rate = i32::try_from(format.rate.checked_mul(interleave.unsigned_abs())?).ok()?;
    let order = match order {
        BitOrder::MsbFirst => sys::SPA_PARAM_BITORDER_msb,
        BitOrder::LsbFirst => sys::SPA_PARAM_BITORDER_lsb,
    };
    Some((rate, interleave, order))
}

type Positions = [u32; spa::param::audio::MAX_CHANNELS];

fn channel_positions(format: WireFormat) -> Option<Positions> {
    let speaker_order = [
        sys::SPA_AUDIO_CHANNEL_FL,
        sys::SPA_AUDIO_CHANNEL_FR,
        sys::SPA_AUDIO_CHANNEL_FC,
        sys::SPA_AUDIO_CHANNEL_LFE,
        sys::SPA_AUDIO_CHANNEL_RL,
        sys::SPA_AUDIO_CHANNEL_RR,
        sys::SPA_AUDIO_CHANNEL_FLC,
        sys::SPA_AUDIO_CHANNEL_FRC,
        sys::SPA_AUDIO_CHANNEL_RC,
        sys::SPA_AUDIO_CHANNEL_SL,
        sys::SPA_AUDIO_CHANNEL_SR,
        sys::SPA_AUDIO_CHANNEL_TC,
        sys::SPA_AUDIO_CHANNEL_TFL,
        sys::SPA_AUDIO_CHANNEL_TFC,
        sys::SPA_AUDIO_CHANNEL_TFR,
        sys::SPA_AUDIO_CHANNEL_TRL,
        sys::SPA_AUDIO_CHANNEL_TRC,
        sys::SPA_AUDIO_CHANNEL_TRR,
    ];
    let mut positions = [0; spa::param::audio::MAX_CHANNELS];
    if format.channels == 0 || format.channels as usize > positions.len() {
        return None;
    }
    if format.channel_mask == 0 {
        return Some(positions);
    }
    if format.channel_mask.count_ones() != format.channels as u32
        || format.channel_mask >> speaker_order.len() != 0
    {
        return None;
    }
    let mut speakers = speaker_order
        .into_iter()
        .enumerate()
        .filter(|(bit, _)| format.channel_mask & (1 << bit) != 0)
        .map(|(_, position)| position);
    for (slot, speaker) in positions.iter_mut().zip(&mut speakers) {
        *slot = speaker;
    }
    Some(positions)
}

fn format_pod(format: WireFormat, route: Option<Positions>) -> Result<Vec<u8>, OutputError> {
    let positions = route
        .or_else(|| channel_positions(format))
        .ok_or(OutputError::Unsupported(format))?;
    let properties = if let Some(pcm) = pcm_format(format.encoding) {
        if !(8_000..=768_000).contains(&format.rate) {
            return Err(OutputError::Unsupported(format));
        }
        let mut info = AudioInfoRaw::new();
        info.set_rate(format.rate);
        info.set_format(pcm);
        info.set_channels(format.channels.into());
        info.set_position(positions);
        info.into()
    } else {
        let (rate, interleave, order) =
            dsd_parameters(format).ok_or(OutputError::Unsupported(format))?;
        if rate == 0 {
            return Err(OutputError::Unsupported(format));
        }
        let mut props = vec![
            Property::new(
                sys::SPA_FORMAT_mediaType,
                Value::Id(Id(sys::SPA_MEDIA_TYPE_audio)),
            ),
            Property::new(
                sys::SPA_FORMAT_mediaSubtype,
                Value::Id(Id(sys::SPA_MEDIA_SUBTYPE_dsd)),
            ),
            Property::new(sys::SPA_FORMAT_AUDIO_rate, Value::Int(rate)),
            Property::new(
                sys::SPA_FORMAT_AUDIO_channels,
                Value::Int(format.channels.into()),
            ),
            Property::new(sys::SPA_FORMAT_AUDIO_interleave, Value::Int(interleave)),
            Property::new(sys::SPA_FORMAT_AUDIO_bitorder, Value::Id(Id(order))),
        ];
        if route.is_some() || format.channel_mask != 0 {
            props.push(Property::new(
                sys::SPA_FORMAT_AUDIO_position,
                Value::ValueArray(ValueArray::Id(
                    positions
                        .iter()
                        .take(format.channels.into())
                        .copied()
                        .map(Id)
                        .collect(),
                )),
            ));
        }
        props
    };
    let object = Value::Object(Object {
        type_: sys::SPA_TYPE_OBJECT_Format,
        id: sys::SPA_PARAM_EnumFormat,
        properties,
    });
    PodSerializer::serialize(Cursor::new(Vec::new()), &object)
        .map(|(bytes, _)| bytes.into_inner())
        .map_err(backend)
}

fn matches_format(format: WireFormat, pod: &Pod, route: Option<Positions>) -> bool {
    use spa::param::{
        format::{MediaSubtype, MediaType},
        format_utils::parse_format,
    };
    let Ok((MediaType::Audio, subtype)) = parse_format(pod) else {
        return false;
    };
    let wanted = route.or_else(|| channel_positions(format));
    let channels = usize::from(format.channels);
    let positioned = |actual: &[u32]| {
        (route.is_none() && format.channel_mask == 0)
            || wanted.is_some_and(|positions| positions.get(..channels) == actual.get(..channels))
    };
    if let Some(raw) = pcm_format(format.encoding) {
        if subtype != MediaSubtype::Raw {
            return false;
        }
        let mut info = AudioInfoRaw::new();
        if info.parse(pod).is_err() {
            return false;
        }
        info.rate() == format.rate
            && info.channels() == u32::from(format.channels)
            && info.format() == raw
            && positioned(&info.position())
    } else if let Some((rate, interleave, order)) = dsd_parameters(format) {
        if subtype != MediaSubtype::Dsd {
            return false;
        }
        // SAFETY: SPA parses an immutable Pod and writes into a correctly sized
        // initialized C record. No pointer from the result escapes this call.
        let mut info: sys::spa_audio_info_dsd = unsafe { mem::zeroed() };
        let parsed = unsafe { sys::spa_format_audio_dsd_parse(pod.as_raw_ptr(), &mut info) };
        parsed >= 0
            && info.bitorder == order
            && info.rate == rate as u32
            && info.channels == u32::from(format.channels)
            && info.interleave == interleave
            && positioned(&info.position)
    } else {
        false
    }
}

/// The wrapper's safe Buffer doesn't let output set pw_buffer.size (frames).
/// Use a short-lived borrowed mapping so the graph can account for short EOF.
fn fade_pcm(data: &mut [u8], format: WireFormat, left: &mut u32) {
    let total = (format.rate / 200).max(1);
    let width = format.frame_bytes() / usize::from(format.channels);
    for frame in data
        .chunks_exact_mut(format.frame_bytes())
        .take(*left as usize)
    {
        let gain = f64::from(total - *left) / f64::from(total);
        for sample in frame.chunks_exact_mut(width) {
            match format.encoding {
                WireEncoding::S16Le => {
                    let n = i16::from_le_bytes([sample[0], sample[1]]);
                    sample.copy_from_slice(&((f64::from(n) * gain) as i16).to_le_bytes());
                }
                WireEncoding::S24PackedLe => {
                    let sign = if sample[2] & 0x80 == 0 { 0 } else { 255 };
                    let n = i32::from_le_bytes([sample[0], sample[1], sample[2], sign]);
                    sample.copy_from_slice(&((f64::from(n) * gain) as i32).to_le_bytes()[..3]);
                }
                WireEncoding::S24Le | WireEncoding::S32Le => {
                    let n = i32::from_le_bytes([sample[0], sample[1], sample[2], sample[3]]);
                    sample.copy_from_slice(&((f64::from(n) * gain) as i32).to_le_bytes());
                }
                WireEncoding::F32Le => {
                    let n = f32::from_le_bytes([sample[0], sample[1], sample[2], sample[3]]);
                    sample.copy_from_slice(
                        &(if n.is_finite() { n * gain as f32 } else { 0.0 }).to_le_bytes(),
                    );
                }
                _ => {}
            }
        }
        *left -= 1;
    }
}

#[derive(Default)]
struct ProcessHistory {
    had_output: bool,
    fade_left: u32,
}

fn process(
    stream: &Stream,
    render: Option<&mut dyn Render>,
    format: WireFormat,
    error: &AtomicBool,
    submitted_tail: &drain::TailSignal,
    history: &mut ProcessHistory,
    safe_pcm_silence: bool,
) {
    // SAFETY: dequeue on the stream's process callback, queue exactly once in
    // the same callback, and use the mapping only between these two operations.
    unsafe {
        let Some(mut pw_buffer) = std::ptr::NonNull::new(stream.dequeue_raw_buffer()) else {
            return;
        };
        let b = pw_buffer.as_mut();
        b.size = 0;
        let frame_bytes = format.frame_bytes();
        let mut eof = false;
        if let Some(buffer) = b.buffer.as_mut() {
            if buffer.n_datas == 1 {
                if let Some(d) = buffer.datas.as_mut() {
                    if let Some(chunk) = d.chunk.as_mut() {
                        chunk.offset = 0;
                        chunk.size = 0;
                        chunk.stride = frame_bytes as i32;
                        if let Some(render) = render {
                            let capacity = d.maxsize as usize / frame_bytes;
                            let requested = usize::try_from(b.requested).unwrap_or(usize::MAX);
                            let frames = if requested > 0 {
                                capacity.min(requested)
                            } else {
                                capacity
                            };
                            let bytes = frames * frame_bytes;
                            if !d.data.is_null() && bytes <= isize::MAX as usize {
                                let dst =
                                    std::slice::from_raw_parts_mut(d.data.cast::<u8>(), bytes);
                                let report = render.render(dst);
                                if report.output_frames <= frames
                                    && report.media_frames <= report.output_frames
                                {
                                    if safe_pcm_silence && history.fade_left != 0 {
                                        fade_pcm(
                                            &mut dst[..report.output_frames * frame_bytes],
                                            format,
                                            &mut history.fade_left,
                                        );
                                    }
                                    chunk.size = (report.output_frames * frame_bytes) as u32;
                                    b.size = report.output_frames as u64;
                                    eof = report.eof;
                                } else {
                                    error.store(true, Ordering::Release);
                                }
                            }
                        } else if safe_pcm_silence && !d.data.is_null() {
                            history.fade_left = (format.rate / 200).max(1);
                            // A broken negotiation or graph never republishes
                            // stale bytes from a previously mapped buffer.
                            let capacity = d.maxsize as usize / frame_bytes;
                            let requested = usize::try_from(b.requested).unwrap_or(usize::MAX);
                            let frames = if requested > 0 {
                                capacity.min(requested)
                            } else {
                                capacity
                            };
                            let bytes = frames * frame_bytes;
                            if bytes <= isize::MAX as usize {
                                std::slice::from_raw_parts_mut(d.data.cast::<u8>(), bytes).fill(0);
                                chunk.size = bytes as u32;
                                b.size = frames as u64;
                            }
                        }
                    }
                }
            } else {
                error.store(true, Ordering::Release);
            }
        }
        let has_output = b.size != 0;
        if pw::sys::pw_stream_queue_buffer(stream.as_raw_ptr(), pw_buffer.as_ptr()) < 0 {
            error.store(true, Ordering::Release);
        } else {
            history.had_output |= has_output;
            if eof {
                submitted_tail.submitted(history.had_output);
            }
        }
    }
}

fn stream_time(stream: &Stream) -> Option<pw::sys::pw_time> {
    // SAFETY: pw_stream_get_time_n writes a bounded ABI-versioned structure;
    // the stream belongs to this control loop and remains alive.
    let mut time: pw::sys::pw_time = unsafe { mem::zeroed() };
    let result = unsafe {
        pw::sys::pw_stream_get_time_n(stream.as_raw_ptr(), &mut time, mem::size_of_val(&time))
    };
    (result >= 0 && time.now > 0).then_some(time)
}

fn exact_clock(time: &pw::sys::pw_time, rate: u32) -> bool {
    time.rate.num != 0 && u64::from(time.rate.num) * u64::from(rate) == u64::from(time.rate.denom)
}

fn dop_clock_refused(
    qualified: bool,
    observed_hz: Option<u32>,
    expected_hz: u32,
    clock_ok: bool,
    grace_elapsed: bool,
) -> bool {
    !clock_ok
        && (grace_elapsed || (qualified && observed_hz.is_some_and(|rate| rate != expected_hz)))
}

fn device_delay(time: &pw::sys::pw_time, rate: u32) -> u64 {
    let duration = (time.delay.max(0) as u128 * time.rate.num as u128 * rate as u128)
        .checked_div(time.rate.denom as u128)
        .unwrap_or(0);
    u64::try_from(duration)
        .unwrap_or(u64::MAX)
        .saturating_add(time.queued)
        .saturating_add(time.buffered)
}

struct Task {
    device: Option<String>,
    alsa_sink: Option<ResolvedAlsaSink>,
    format: WireFormat,
    strict_pcm: bool,
    dop_retry: Option<DopRetry>,
    render: Consumer<Box<dyn Render>>,
    control: Receiver<Control>,
    delay: Arc<AtomicU64>,
    graph_rate: Arc<AtomicU64>,
    evidence: Arc<diagnostics::Evidence>,
}

fn run(task: Task, ready: &OpenReply) -> Result<(), OutputError> {
    let Task {
        device,
        alsa_sink,
        format,
        strict_pcm,
        dop_retry,
        mut render,
        control,
        delay,
        graph_rate,
        evidence,
    } = task;
    let (loop_, core) = open_core()?;
    let mut props = properties! {
        "media.type" => "Audio",
        "media.category" => "Playback",
        "media.role" => "Music",
        "application.name" => "DeaDBeeF",
        "node.name" => "deadbeef-ng",
        "audio.rate" => format.rate.to_string(),
        "node.rate" => format!("1/{}", format.rate),
    };
    let named_sink = device.is_some();
    let (sink, identity) = if let Some(bound) = &alsa_sink {
        bound.recheck(&loop_, &core)?;
        if let Some(retry) = &dop_retry {
            retry.check_endpoint(Some(&bound.identity))?;
        }
        props.insert("target.object", bound.identity.serial.as_str());
        props.insert("node.dont-fallback", "true");
        props.insert("node.dont-move", "true");
        (Some(bound.identity.global_id), Some(bound.identity.clone()))
    } else if let Some(device) = device.as_deref() {
        let (sinks, cookie) = sinks(&loop_, &core)?;
        let selected = sinks
            .into_iter()
            .find(|sink| sink.device.id == device || sink.serial.as_deref() == Some(device))
            .ok_or_else(|| {
                OutputError::Unavailable(format!("PipeWire sink {device:?} is unavailable"))
            })?;
        let identity = selected
            .serial
            .as_ref()
            .zip(cookie)
            .map(|(serial, core_cookie)| SinkIdentity {
                core_cookie,
                global_id: selected.global_id,
                serial: serial.clone(),
            });
        if let Some(retry) = &dop_retry {
            retry.check_endpoint(identity.as_ref())?;
        }
        props.insert(
            "target.object",
            selected.serial.unwrap_or(selected.device.id),
        );
        props.insert("node.dont-fallback", "true");
        props.insert("node.dont-move", "true");
        (Some(selected.global_id), identity)
    } else {
        (None, None)
    };
    let dop = matches!(
        format.encoding,
        WireEncoding::Dop24PackedLe | WireEncoding::DopS32Le
    );
    let exact_rate = strict_pcm || dop;
    if format.is_passthrough() || strict_pcm {
        props.insert("node.exclusive", "true");
        props.insert("node.dont-fallback", "true");
        props.insert("stream.dont-remix", "true");
        props.insert("resample.disable", "true");
        props.insert("channelmix.disable", "true");
        props.insert("node.lock-rate", "true");
    }
    let offered = match sink {
        Some(id) if format.is_passthrough() || strict_pcm => {
            routing_format::advertised_route(&loop_, &core, id, format)?
        }
        _ => routing_format::AdvertisedRoute::default(),
    };
    let packed_offer = if alsa_sink.is_some() {
        offered.verified_packed
    } else {
        offered.exact_packed
    };
    let route = if let Some(retry) = dop_retry {
        retry.check_offer(packed_offer)?;
        retry.layout.positions(format.channels)
    } else if alsa_sink.is_some() && format.is_passthrough() && offered.verified.is_some() {
        offered
            .verified
            .and_then(|layout| layout.positions(format.channels))
    } else {
        let require_verified = alsa_sink.is_some() && format.is_passthrough();
        if offered.packed_only || (require_verified && format.encoding == WireEncoding::DopS32Le) {
            if let (Some(selector), Some(identity), Some(layout)) = (device, identity, packed_offer)
            {
                let _ = ready.send(Err(OpenFailure {
                    error: OutputError::Unsupported(format),
                    retry: Some(DopRetry {
                        selector,
                        identity,
                        alternate: WireFormat {
                            encoding: WireEncoding::Dop24PackedLe,
                            ..format
                        },
                        layout,
                    }),
                }));
                // There was no client stream, no activation, and no media.
                return Ok(());
            }
        }
        if require_verified {
            return Err(OutputError::Unsupported(format));
        }
        offered.positions
    };
    let pod = format_pod(format, route)?;
    let pod = Pod::from_bytes(&pod).ok_or_else(|| backend("invalid format serialization"))?;
    let stream = pw::stream::StreamBox::new(&core, "deadbeef-ng", props).map_err(backend)?;

    // Separate registrations prevent RT and control callbacks from sharing
    // a mutable listener record, including the binding's closure storage.
    let negotiated = Arc::new(AtomicBool::new(false));
    let verified = negotiated.clone();
    let changed = Rc::new(Cell::new(false));
    let has_param = changed.clone();
    let fault = Rc::new(RefCell::new(None));
    let state_fault = fault.clone();
    let route_live = Arc::new(AtomicBool::new(false));
    let state_route_live = route_live.clone();
    let drained = Rc::new(Cell::new(false));
    let drain_done = drained.clone();
    let _events = stream
        .add_local_listener::<()>()
        .param_changed(move |_, _, id, pod| {
            if id == sys::SPA_PARAM_Format {
                has_param.set(pod.is_some());
                verified.store(
                    pod.is_some_and(|p| matches_format(format, p, route)),
                    Ordering::Release,
                );
            }
        })
        .state_changed(move |_, _, _, state| {
            state_route_live.store(
                matches!(state, StreamState::Paused | StreamState::Streaming),
                Ordering::Release,
            );
            if let StreamState::Error(error) = state {
                *state_fault.borrow_mut() = Some(error);
            }
        })
        .drained(move |_, _| drain_done.set(true))
        .register()
        .map_err(backend)?;
    let rt_error = Arc::new(AtomicBool::new(false));
    let failed = rt_error.clone();
    let check = negotiated.clone();
    let clock = Arc::new(AtomicBool::new(!exact_rate));
    let check_clock = clock.clone();
    let check_path = evidence.clone();
    let submitted_tail = Arc::new(drain::TailSignal::default());
    let submitted_in_callback = submitted_tail.clone();
    let _process = stream
        .add_local_listener_with_user_data((None::<Box<dyn Render>>, ProcessHistory::default()))
        .process(move |stream, (source, history)| {
            if source.is_none() {
                *source = render.pop().ok();
            }
            let src = if route_live.load(Ordering::Acquire)
                && check.load(Ordering::Acquire)
                && check_clock.load(Ordering::Acquire)
                && (!dop || check_path.permits_dop())
            {
                source.as_deref_mut()
            } else {
                None
            };
            process(
                stream,
                src,
                format,
                &failed,
                &submitted_in_callback,
                history,
                !format.is_passthrough() && !strict_pcm,
            );
        })
        .register()
        .map_err(backend)?;

    let mut flags = StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS;
    if format.is_passthrough() || strict_pcm {
        flags |= StreamFlags::NO_CONVERT | StreamFlags::EXCLUSIVE;
    }
    if named_sink {
        flags |= StreamFlags::DONT_RECONNECT;
    }
    stream
        .connect(spa::utils::Direction::Output, None, flags, &mut [pod])
        .map_err(backend)?;
    let opened = Instant::now();
    let mut mismatch_at: Option<Instant> = None;
    while !negotiated.load(Ordering::Acquire) {
        if changed.get() {
            let since = *mismatch_at.get_or_insert_with(Instant::now);
            if since.elapsed() >= FORMAT_SETTLE_TIMEOUT {
                return Err(OutputError::Unsupported(format));
            }
        } else {
            mismatch_at = None;
        }
        if let Some(error) = fault.take() {
            return Err(OutputError::Unavailable(error));
        }
        if opened.elapsed() >= IO_TIMEOUT {
            return Err(OutputError::Unavailable(
                "no PipeWire sink agreed to the format".into(),
            ));
        }
        loop_.loop_().iterate(ITERATION);
    }
    stream.set_active(false).map_err(backend)?;
    let pinned_serial = alsa_sink
        .as_ref()
        .and_then(|bound| bound.identity.serial.parse().ok());
    let monitor = sink.and_then(|id| {
        diagnostics::Monitor::new(
            &core,
            stream.node_id(),
            id,
            format,
            route,
            evidence.clone(),
            pinned_serial,
        )
        .ok()
    });
    let _ = ready.send(Ok(()));
    let mut draining = None::<(Instant, Reply, bool)>;
    let mut active_at = None;
    let mut dop_clock_qualified = false;
    loop {
        match control.try_recv() {
            Ok(Control::Stop) | Err(mpsc::TryRecvError::Disconnected) => break,
            Ok(Control::Active(active, reply)) => {
                if exact_rate {
                    clock.store(false, Ordering::Release);
                }
                let result = stream.set_active(active).map_err(backend);
                if result.is_ok() && (!dop || active != active_at.is_some()) {
                    active_at = active.then(Instant::now);
                    dop_clock_qualified = false;
                }
                let _ = reply.send(result);
            }
            Ok(Control::Drain(reply)) => {
                draining = Some((Instant::now(), reply, false));
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
        if let Some((start, reply, flushed)) = draining.take() {
            use drain::DrainStep;
            match drain::step(
                submitted_tail.observe(),
                flushed,
                drained.get(),
                start.elapsed() >= IO_TIMEOUT,
            ) {
                DrainStep::Wait => draining = Some((start, reply, flushed)),
                DrainStep::Flush => {
                    drained.set(false);
                    match stream.flush(true) {
                        Ok(()) => draining = Some((start, reply, true)),
                        Err(error) => {
                            let _ = reply.send(Err(backend(error)));
                        }
                    }
                }
                DrainStep::Complete => {
                    let _ = reply.send(Ok(()));
                }
                DrainStep::TailTimeout => {
                    let _ = reply.send(Err(backend(
                        "PipeWire did not queue the final buffer before drain timeout",
                    )));
                }
                DrainStep::SinkTimeout => {
                    let _ = reply.send(Err(backend("PipeWire drain timed out")));
                }
            }
        }
        if let Some(error) = fault.take() {
            let error = OutputError::Unavailable(error);
            if let Some((_, reply, _)) = draining.take() {
                let _ = reply.send(Err(error.clone()));
            }
            return Err(error);
        }
        if changed.get() && !negotiated.load(Ordering::Acquire) {
            return Err(OutputError::Unsupported(format));
        }
        if rt_error.load(Ordering::Acquire) {
            return Err(backend("invalid mapped PipeWire buffer or render report"));
        }
        loop_.loop_().iterate(ITERATION);
        if let Some(monitor) = &monitor {
            monitor.publish();
            if let Some(reason) = monitor.bound_route_loss(active_at.is_some()) {
                let error = OutputError::Unavailable(reason.into());
                // If EOF is already waiting on drain, deliver the same
                // typed failure rather than a dropped-control timeout.
                if let Some((_, reply, _)) = draining.take() {
                    let _ = reply.send(Err(error.clone()));
                }
                return Err(error);
            }
        }
        let mut observed_hz = None;
        if let Some(time) = stream_time(&stream) {
            delay.store(device_delay(&time, format.rate), Ordering::Relaxed);
            let hz = time
                .rate
                .denom
                .checked_div(time.rate.num)
                .filter(|hz| exact_clock(&time, *hz))
                .unwrap_or(0);
            observed_hz = (hz != 0).then_some(hz);
            graph_rate.store(u64::from(hz), Ordering::Relaxed);
            if exact_rate && active_at.is_some() {
                let exact = exact_clock(&time, format.rate);
                clock.store(exact, Ordering::Release);
                dop_clock_qualified |= dop && exact;
            }
        }
        if let Some(active_at) = active_at {
            let waited = active_at.elapsed() >= Duration::from_millis(800);
            if dop {
                if evidence.sink_volume_unity() == Some(false) {
                    return Err(backend("PipeWire DoP blocked: the selected sink is muted or its volume is not 100%. Set its volume to 100% and unmute it before retrying."));
                }
                if evidence.raw_link_verified() == Some(false) {
                    return Err(backend("PipeWire DoP blocked: the selected sink did not negotiate a direct, exact raw link. Use a PipeWire path without DSP conversion."));
                }
                // Grace is for initial negotiation or unavailable timing.
                // An explicit change away from this activation's exact clock
                // is already conclusive; we have closed the RT clock gate.
                if dop_clock_refused(
                    dop_clock_qualified,
                    observed_hz,
                    format.rate,
                    clock.load(Ordering::Acquire),
                    waited,
                ) {
                    let actual = graph_rate.load(Ordering::Relaxed);
                    let observed = if actual == 0 {
                        "unknown".to_owned()
                    } else {
                        format!("{actual} Hz")
                    };
                    return Err(backend(format!(
                        "PipeWire DoP blocked: graph clock is {observed}, expected {} Hz. A drop-in example for ~/.config/pipewire/pipewire.conf.d/deadbeef-hires.conf: context.properties = {{ default.clock.allowed-rates = [ 44100 48000 {} ] }}",
                        format.rate, format.rate
                    )));
                }
                if waited && evidence.raw_link_verified() != Some(true) {
                    return Err(backend("PipeWire DoP blocked: the direct raw link to the selected sink could not be verified."));
                }
                if waited && !evidence.volume_checked() {
                    return Err(backend("PipeWire DoP blocked: the selected sink could not be inspected for software volume."));
                }
            } else if exact_rate
                && active_at.elapsed() >= CLOCK_SETTLE_TIMEOUT
                && !clock.load(Ordering::Acquire)
            {
                return Err(OutputError::Unsupported(format));
            }
        }
    }
    let _ = stream.set_active(false);
    let _ = stream.disconnect();
    Ok(())
}

impl PipeWireOutput {
    /// Last whole-Hz graph clock observed while processing. This can differ
    /// from the client stream rate when the graph resamples.
    pub fn graph_rate_hz(&self) -> Option<u32> {
        match self.graph_rate.load(Ordering::Relaxed) as u32 {
            0 => None,
            rate => Some(rate),
        }
    }

    fn send(&self, command: impl FnOnce(Reply) -> Control) -> Result<(), OutputError> {
        let control = self
            .control
            .as_ref()
            .ok_or_else(|| OutputError::Unavailable("PipeWire stream is closed".into()))?;
        let (tx, rx) = mpsc::channel();
        control
            .send(command(tx))
            .map_err(|_| OutputError::Unavailable("PipeWire stream stopped".into()))?;
        rx.recv_timeout(IO_TIMEOUT + ITERATION)
            .map_err(|_| backend("PipeWire control timed out"))?
    }
}

impl PipeWireOutput {
    /// Pin a read-only ALSA resolution to this unopened output. All opens
    /// must explicitly select its node name. Raw DSD and DoP additionally
    /// require that the exact carrier is advertised by the same sink; a DoP
    /// confirmation is still required separately for that exact node.
    pub fn bind_alsa_sink(&mut self, sink: ResolvedAlsaSink) -> Result<(), OutputError> {
        if self.worker.is_some() {
            return Err(OutputError::Busy(
                "stop the current PipeWire stream before binding a sink".into(),
            ));
        }
        self.alsa_sink = Some(sink);
        self.dop_retry = None;
        Ok(())
    }
}

impl AudioOutput for PipeWireOutput {
    fn devices(&mut self) -> Result<Vec<OutputDevice>, OutputError> {
        devices()
    }

    fn open(&mut self, device: Option<&str>, requested: WireFormat) -> Result<(), OutputError> {
        if self
            .alsa_sink
            .as_ref()
            .is_some_and(|bound| device != Some(bound.node_name()))
        {
            self.dop_retry = None;
            return Err(OutputError::Unavailable(
                "select the PipeWire sink pinned to this ALSA endpoint".into(),
            ));
        }
        // A positive alternate offer belongs to just the next matching
        // carrier attempt. A stop, unrelated open or a different endpoint
        // must not reuse it.
        let dop_retry = self
            .dop_retry
            .take()
            .filter(|retry| retry.matches(device, requested));
        self.stop()?;
        if (requested.is_passthrough() || self.strict_pcm) && device.is_none()
            || matches!(
                requested.encoding,
                WireEncoding::Dop24PackedLe | WireEncoding::DopS32Le
            ) && !self.allow_dop
        {
            return Err(OutputError::Unsupported(requested));
        }
        let (sender, control) = mpsc::channel();
        let (res, rx) = mpsc::channel();
        let (fault, error) = mpsc::channel();
        let (render_tx, render) = RingBuffer::new(1);
        let task = Task {
            device: device.map(str::to_owned),
            alsa_sink: self.alsa_sink.clone(),
            format: requested,
            strict_pcm: self.strict_pcm && !requested.is_passthrough(),
            dop_retry,
            render,
            control,
            delay: self.delay.clone(),
            graph_rate: self.graph_rate.clone(),
            evidence: self.evidence.clone(),
        };
        let worker = thread::Builder::new()
            .name("pipewire-output".into())
            .spawn(move || {
                if let Err(e) = run(task, &res) {
                    let _ = res.send(Err(OpenFailure {
                        error: e.clone(),
                        retry: None,
                    }));
                    let _ = fault.send(e);
                }
            })
            .map_err(backend)?;
        self.worker = Some(worker);
        self.control = Some(sender);
        self.error = Some(error);
        match rx
            .recv_timeout(IO_TIMEOUT + Duration::from_millis(250))
            .unwrap_or_else(|_| {
                Err(OpenFailure {
                    error: OutputError::Unavailable("PipeWire negotiation timed out".into()),
                    retry: None,
                })
            }) {
            Ok(()) => {
                self.render = Some(render_tx);
                self.format = Some(requested);
                Ok(())
            }
            Err(failure) => {
                self.stop()?;
                self.dop_retry = failure.retry;
                Err(failure.error)
            }
        }
    }

    fn start(&mut self, source: Box<dyn Render>) -> Result<(), OutputError> {
        if self.format != Some(source.format()) {
            return Err(OutputError::Unsupported(source.format()));
        }
        self.render
            .take()
            .ok_or_else(|| backend("PipeWire stream already started"))?
            .push(source)
            .map_err(|_| backend("PipeWire render slot occupied"))?;
        self.set_active(true)
    }

    fn set_active(&mut self, active: bool) -> Result<(), OutputError> {
        self.send(|reply| Control::Active(active, reply))
    }

    fn delay_frames(&self) -> u64 {
        self.delay.load(Ordering::Relaxed)
    }

    fn drain(&mut self) -> Result<(), OutputError> {
        self.send(Control::Drain)
    }

    fn stop(&mut self) -> Result<(), OutputError> {
        self.dop_retry = None;
        if let Some(control) = self.control.take() {
            let _ = control.send(Control::Stop);
        }
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| backend("PipeWire output thread panicked"))?;
        }
        self.delay.store(0, Ordering::Relaxed);
        self.graph_rate.store(0, Ordering::Relaxed);
        self.evidence.reset();
        self.error = None;
        self.render = None;
        self.format = None;
        Ok(())
    }

    fn poll_error(&mut self) -> Option<OutputError> {
        self.error.as_ref().and_then(|rx| rx.try_recv().ok())
    }

    fn diagnostics(&self) -> OutputDiagnostics {
        OutputDiagnostics {
            graph_rate_hz: self.graph_rate_hz(),
            sink_volume_unity: self.evidence.sink_volume_unity(),
            raw_link_verified: self.evidence.raw_link_verified(),
        }
    }
}

impl Drop for PipeWireOutput {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dop_clock_refuses_a_known_change_without_reusing_startup_grace() {
        let target = 176_400;
        let wrong = Some(48_000);
        assert!(!dop_clock_refused(false, wrong, target, false, false));
        assert!(dop_clock_refused(false, wrong, target, false, true));
        assert!(dop_clock_refused(true, wrong, target, false, false));

        for qualified in [false, true] {
            assert!(!dop_clock_refused(qualified, None, target, false, false));
            assert!(dop_clock_refused(qualified, None, target, false, true));
            assert!(!dop_clock_refused(
                qualified,
                Some(target),
                target,
                true,
                true
            ));
        }
    }

    struct FiniteTone {
        format: WireFormat,
        remaining: usize,
        submitted: Arc<AtomicU64>,
    }

    impl Render for FiniteTone {
        fn format(&self) -> WireFormat {
            self.format
        }

        fn render(&mut self, dst: &mut [u8]) -> ddb_plugin_api::RenderReport {
            let frames = self.remaining.min(dst.len() / self.format.frame_bytes());
            dst[..frames * self.format.frame_bytes()].fill(0);
            self.remaining -= frames;
            self.submitted.fetch_add(frames as u64, Ordering::Release);
            ddb_plugin_api::RenderReport {
                media_frames: frames,
                output_frames: frames,
                eof: self.remaining == 0,
            }
        }
    }

    #[test]
    #[ignore = "requires an isolated PipeWire virtual sink"]
    fn live_pipewire_reconfigures_and_renders() {
        let target = std::env::var("DDB_TEST_PIPEWIRE_SINK").expect("set the virtual sink name");
        let mut output = PipeWireOutput::default();
        assert!(output.devices().unwrap().iter().any(|d| d.id == target));
        for rate in [44_100, 192_000] {
            let format = WireFormat {
                rate,
                channels: 2,
                channel_mask: 3,
                encoding: WireEncoding::S32Le,
            };
            output.open(Some(&target), format).unwrap();
            let submitted = Arc::new(AtomicU64::new(0));
            output
                .start(Box::new(FiniteTone {
                    format,
                    remaining: 9011,
                    submitted: submitted.clone(),
                }))
                .unwrap();
            let until = Instant::now() + IO_TIMEOUT;
            while submitted.load(Ordering::Acquire) < 9011 && Instant::now() < until {
                assert_eq!(output.poll_error(), None);
                thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(submitted.load(Ordering::Acquire), 9011);
            output.drain().unwrap();
            output.set_active(false).unwrap();
            output.stop().unwrap();
        }
    }

    #[test]
    #[ignore = "requires an isolated PipeWire quad sink at the named graph rate"]
    fn private_quad_hires_and_unavailable_target() {
        let target = std::env::var("DDB_TEST_PIPEWIRE_SINK").expect("set the virtual sink name");
        let rate = std::env::var("DDB_TEST_PIPEWIRE_RATE")
            .expect("set the isolated graph rate")
            .parse()
            .expect("parse the isolated graph rate");
        assert!(matches!(rate, 384_000 | 768_000));
        let format = WireFormat {
            rate,
            channels: 4,
            channel_mask: 0x33,
            encoding: WireEncoding::S32Le,
        };
        let mut output = PipeWireOutput::default();
        let devices = output.devices().unwrap();
        assert!(devices.iter().any(|d| d.id == target && !d.hardware));
        let missing = format!("{target}.unavailable");
        assert!(!devices.iter().any(|d| d.id == missing));
        assert!(matches!(
            output.open(Some(&missing), format), Err(OutputError::Unavailable(reason)) if reason.contains(&missing)
        ));
        assert_eq!(output.graph_rate_hz(), None);
        assert_eq!(output.poll_error(), None);

        output.open(Some(&target), format).unwrap();
        let submitted = Arc::new(AtomicU64::new(0));
        let frames = usize::try_from(rate / 4).unwrap() + 13;
        output
            .start(Box::new(FiniteTone {
                format,
                remaining: frames,
                submitted: submitted.clone(),
            }))
            .unwrap();
        let until = Instant::now() + IO_TIMEOUT;
        while submitted.load(Ordering::Acquire) < frames as u64 && Instant::now() < until {
            assert_eq!(output.poll_error(), None);
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(submitted.load(Ordering::Acquire), frames as u64);
        assert_eq!(output.graph_rate_hz(), Some(rate));
        output.drain().unwrap();
        output.stop().unwrap();
        assert_eq!(output.graph_rate_hz(), None);
    }

    #[test]
    fn packed_retry_is_exact_for_one_named_sink_generation_and_offer() {
        let wire = WireFormat {
            rate: 352_800,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::Dop24PackedLe,
        };
        let retry = DopRetry {
            selector: "explicit.packed".to_owned(),
            identity: SinkIdentity {
                core_cookie: 8,
                global_id: 17,
                serial: "110".into(),
            },
            alternate: wire,
            layout: routing_format::PackedLayout::Source,
        };
        assert!(retry.matches(Some("explicit.packed"), wire));
        assert!(!retry.matches(None, wire));
        assert!(!retry.matches(Some("default"), wire));
        assert!(!retry.matches(
            Some("explicit.packed"),
            WireFormat {
                rate: 176_400,
                ..wire
            }
        ));
        assert!(!retry.matches(
            Some("explicit.packed"),
            WireFormat {
                encoding: WireEncoding::S24PackedLe,
                ..wire
            }
        ));
        assert!(retry.check_endpoint(Some(&retry.identity)).is_ok());
        for identity in [
            SinkIdentity {
                core_cookie: 9,
                global_id: 17,
                serial: "110".into(),
            },
            SinkIdentity {
                core_cookie: 8,
                global_id: 18,
                serial: "110".into(),
            },
            SinkIdentity {
                core_cookie: 8,
                global_id: 17,
                serial: "111".into(),
            },
        ] {
            assert!(matches!(
                retry.check_endpoint(Some(&identity)),
                Err(OutputError::Unavailable(_))
            ));
        }
        assert!(retry.check_endpoint(None).is_err());
        assert!(retry
            .check_offer(Some(routing_format::PackedLayout::Source))
            .is_ok());
        assert!(retry
            .check_offer(Some(routing_format::PackedLayout::Aux))
            .is_err());
        assert!(retry.check_offer(None).is_err());
    }

    #[test]
    fn dop_rejects_unverified_targets_and_wrong_graph_clock() {
        let format = WireFormat {
            rate: 176_400,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::DopS32Le,
        };
        let mut output = PipeWireOutput::default();
        assert!(matches!(
            output.open(Some("test-sink"), format),
            Err(OutputError::Unsupported(_))
        ));
        output.allow_dop = true;
        assert!(matches!(
            output.open(None, format),
            Err(OutputError::Unsupported(_))
        ));
        // SAFETY: pw_time is a plain C time snapshot with numeric fields.
        let mut time: pw::sys::pw_time = unsafe { mem::zeroed() };
        time.rate.num = 1;
        time.rate.denom = 48_000;
        assert!(!exact_clock(&time, format.rate));
        time.rate.denom = format.rate;
        assert!(exact_clock(&time, format.rate));
    }

    #[test]
    fn exact_format_pods_distinguish_packed_pcm_and_dsd() {
        let wire = WireFormat {
            rate: 352_800,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::S24PackedLe,
        };
        let bytes = format_pod(wire, None).unwrap();
        let pod = Pod::from_bytes(&bytes).unwrap();
        assert!(matches_format(wire, pod, None));
        assert!(!matches_format(
            WireFormat {
                encoding: WireEncoding::S24Le,
                ..wire
            },
            pod,
            None,
        ));
        let dsd = WireFormat {
            rate: 88_200,
            encoding: WireEncoding::NativeDsd {
                word: DsdWord::U32Le,
                order: BitOrder::MsbFirst,
            },
            ..wire
        };
        let bytes = format_pod(dsd, None).unwrap();
        assert!(matches_format(dsd, Pod::from_bytes(&bytes).unwrap(), None));
        assert_eq!(
            dsd_parameters(dsd).map(|(rate, interleave, _)| (rate, interleave)),
            Some((352_800, -4))
        );
    }
}
