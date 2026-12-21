//! Bridge from player intent to the non-real-time audio controller.

use crate::output_binding::OutputBinding;
use ddb_audio::{DsdMode, PcmBoundaryKind, Playback, PlaybackOptions, PlaybackSegment, PlaybackStartError};
use ddb_cli::Output;
use ddb_core::{
    bookmarks::Observation as BookmarkEvent,
    device_profiles::{DeviceKey, OutputBackend, PeqKind, PeqProfile, ResolvedProfile},
    track_eq::{TrackEqOverride, TrackEqOverrides},
    Control, CrossFileCueCompletion, Event, PlaybackBoundaryKind, PlaybackBoundaryReceipt, PlaybackStatus, Player, SignalBackend, SignalDither,
    SignalDsp, SignalDspRack, SignalDspStages, SignalPath, SignalProcessing, SignalRackStage,
    SignalReplayGain, Snapshot, SourceCodec,
};
#[cfg(feature = "dsd")]
use ddb_plugin_api::DecoderFactory;
use ddb_plugin_api::{
    AlsaRoute, AudioOutput, Decoder, Encoding, EntryId, Format, Media, OutputDiagnostics,
    OutputError, Track, WireFormat,
};
use std::{
    collections::HashSet,
    fs::Metadata,
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

#[cfg(feature = "gtk4")]
use crate::bookmarks::{
    LoadedSource as BookmarkSource, Reply as BookmarkReply, Request as BookmarkRequest,
    Requester as BookmarkRequester, Requests as BookmarkRequests,
};

mod pending_crossfade;
mod pending_pcm_loop;
#[cfg(feature = "gtk4")]
pub(crate) mod pending_dither;
#[cfg(all(feature = "gtk4", feature = "dsd"))]
pub(crate) mod pending_dsd_fir;
#[cfg(feature = "gtk4")]
pub(crate) mod pending_pcm_plan;
#[cfg(feature = "gtk4")]
pub(crate) mod pending_replaygain;
#[cfg(feature = "gtk4")]
pub(crate) mod route;

#[cfg(feature = "gtk4")]
struct BookmarkResume {
    epoch: u64,
    source: BookmarkSource,
    native_position: u64,
    reply: BookmarkReply,
}

/// Latest saved override table, from file control to the ordinary playback
/// owner. The output callback never touches this slot.
#[cfg(feature = "gtk4")]
#[derive(Clone, Default)]
pub(crate) struct TrackEqUpdates(Arc<std::sync::Mutex<Option<TrackEqOverrides>>>);

#[cfg(feature = "gtk4")]
impl TrackEqUpdates {
    pub(crate) fn publish(&self, updated: TrackEqOverrides) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(updated);
    }

    fn take(&self) -> Option<TrackEqOverrides> {
        self.0.try_lock().ok()?.take()
    }
}

pub(crate) struct Started {
    #[cfg(feature = "gtk4")]
    pub track_eq_updates: Option<TrackEqUpdates>,
    pub audio: JoinHandle<()>,
    #[cfg(feature = "gtk4")]
    pub abx: Option<Arc<crate::abx::Bridge>>,
    #[cfg(feature = "gtk4")]
    pub bookmarks: Option<BookmarkRequester>,
    #[cfg(feature = "gtk4")]
    pub bookmark_policy: Option<crate::bookmarks::PolicyControl>,
    #[cfg(feature = "gtk4")]
    pub graphic_equalizer: Option<crate::graphic_equalizer::Sender>,
    #[cfg(feature = "gtk4")]
    pub dsp_live: Option<crate::dsp_live::Sender>,
    #[cfg(feature = "gtk4")]
    pub next_pcm_widening: Option<crate::preferences::NextPcmWidening>,
    #[cfg(feature = "gtk4")]
    pub next_pcm_plan: Option<pending_pcm_plan::NextPcmPlan>,
    #[cfg(all(feature = "gtk4", feature = "dsd"))]
    pub next_dsd_fir: Option<pending_dsd_fir::NextDsdFir>,
    #[cfg(feature = "gtk4")]
    pub output_routes: Option<route::Publisher>,
}

pub(crate) struct Startup {
    pub options: PlaybackOptions,
    pub output_binding: OutputBinding,
    pub profile: ResolvedProfile,
    pub dither: ddb_audio::DitherMode,
    pub pcm_rate_policy: io::Result<ddb_audio::PcmRatePolicy>,
    pub pcm_precision_policy: io::Result<ddb_audio::PcmPrecisionPolicy>,
    pub dsp: crate::dsp_settings::Effects,
    pub bookmarks: Option<crate::bookmarks::Config>,
    #[cfg(feature = "dsd")]
    pub dsd_pcm_fir: io::Result<Option<ddb_dsd::PcmPlaybackOptions>>,
    pub headless: bool,
    #[cfg(feature = "gtk4")]
    pub visual: Option<crate::visualization::Feed>,
}

pub fn start(
    player: Arc<Player>,
    stop: Arc<AtomicBool>,
    kind: Output,
    startup: Startup,
) -> io::Result<Started> {
    let Startup {
        options,
        output_binding,
        profile,
        dither,
        pcm_rate_policy,
        pcm_precision_policy,
        dsp,
        bookmarks,
        #[cfg(feature = "dsd")]
        dsd_pcm_fir,
        headless,
        #[cfg(feature = "gtk4")]
        visual,
    } = startup;
    #[cfg(feature = "gtk4")]
    let (abx, abx_worker) = if headless {
        (None, None)
    } else {
        let (bridge, worker) = crate::abx::connect(
            player.clone(),
            stop.clone(),
            kind,
            &options,
            output_binding.clone(),
            profile.profile().bit_perfect,
            profile.profile().peq.as_ref().map(peq_preset),
        );
        (Some(bridge), Some(worker))
    };
    let mut signal = SignalReporter::new(kind, options.dsd_mode, options.device.clone());
    signal.alsa_alias = output_binding.is_alias();
    signal.alsa_refusal = output_binding.refusal().map(str::to_owned);
    #[cfg(feature = "gtk4")]
    let next_pcm_widening = if headless
        || profile.profile().bit_perfect
        || output_binding.refusal().is_some()
        || !widening_route_is_pinned(kind, options.device.as_deref())
    {
        None
    } else {
        pcm_precision_policy
            .as_ref()
            .ok()
            .copied()
            .filter(|initial| initial.override_precision.is_none())
            .map(crate::preferences::NextPcmWidening::new)
    };
    #[cfg(feature = "gtk4")]
    let widening_for_control = next_pcm_widening.clone();
    #[cfg(feature = "gtk4")]
    let (next_pcm_plan, pcm_plan_control) = if !headless
        && options.dsd_mode == DsdMode::Auto
        && !profile.profile().bit_perfect
        && !output_binding.is_alias()
        && output_binding.refusal().is_none()
        && next_pcm_route_is_pinned(kind, options.device.as_deref())
    {
        match (pcm_rate_policy.as_ref(), pcm_precision_policy.as_ref()) {
            (Ok(&rate), Ok(&precision)) => {
                let (publisher, owner) =
                    pending_pcm_plan::channel(pending_pcm_plan::PcmFormatRequest {
                        rate,
                        precision,
                    });
                (Some(publisher), Some(owner))
            }
            _ => (None, None),
        }
    } else {
        (None, None)
    };
    #[cfg(all(feature = "gtk4", feature = "dsd"))]
    let (next_dsd_fir, dsd_fir_control) = if !headless
        && options.dsd_mode == DsdMode::Auto
        && !profile.profile().bit_perfect
        && !output_binding.is_alias()
        && output_binding.refusal().is_none()
        && next_pcm_route_is_pinned(kind, options.device.as_deref())
    {
        let (publisher, control) = pending_dsd_fir::channel(&dsd_pcm_fir);
        (Some(publisher), Some(control))
    } else {
        (None, None)
    };
    #[cfg(feature = "gtk4")]
    let (output_routes, route_worker, replaygain_control, dither_control) = if let Some(initial) =
        route::initial_owner(kind, &options, &output_binding, &profile).filter(|_| !headless)
    {
        // Global ReplayGain is software-only and does not require a pinned
        // physical endpoint. An exact device profile still owns its own gain.
        let (replaygain, replaygain_control) = pending_replaygain::global_fallback(&profile);
        let (dither_publisher, dither_control) = if initial == route::InitialOwner::Pinned {
            let (publisher, control) = pending_dither::channel(dither);
            (Some(publisher), Some(control))
        } else {
            (None, None)
        };
        let (publisher, worker) = route::channel(route::CurrentRoute {
            backend: kind,
            device: options.device.clone(),
            profile: profile.clone(),
            pcm: next_pcm_plan.clone(),
            replaygain,
            dither: dither_publisher,
            #[cfg(feature = "dsd")]
            dsd_fir: next_dsd_fir.clone(),
        });
        (
            Some(publisher),
            Some(worker),
            replaygain_control,
            dither_control,
        )
    } else {
        (None, None, None, None)
    };
    let (output, recovery) = crate::output_binding::controlled_playback_output(
        kind,
        &options,
        profile.profile().bit_perfect,
        output_binding,
    )?;
    // Null has exactly one endpoint. Give the new plan API that literal
    // address without changing the saved value, diagnostics or ABX.
    #[cfg(feature = "gtk4")]
    let options = if kind == Output::Null && options.device.is_none() && next_pcm_plan.is_some() {
        PlaybackOptions {
            device: Some("null".into()),
            ..options
        }
    } else {
        options
    };
    let mut audio = Playback::new(output, options);
    if let Some(recovery) = recovery {
        audio.attach_output_recovery(recovery);
    }
    let pcm_rate_error = pcm_rate_policy
        .and_then(|policy| {
            audio
                .configure_pcm_rate_policy(policy)
                .map_err(io::Error::other)
        })
        .err()
        .map(|error| error.to_string());
    let pcm_precision_error = pcm_precision_policy
        .and_then(|policy| {
            audio
                .configure_pcm_precision_policy(policy)
                .map_err(io::Error::other)
        })
        .err()
        .map(|error| error.to_string());
    let pcm_policy_error = pcm_rate_error.or(pcm_precision_error);
    audio
        .set_bit_perfect(profile.profile().bit_perfect)
        .map_err(io::Error::other)?;
    audio
        .set_format_preroll_ms(u32::from(profile.profile().pre_roll_ms))
        .map_err(io::Error::other)?;
    audio.set_dither_mode(dither).map_err(io::Error::other)?;
    let mut dsp_errors = Vec::new();
    let peq = profile.profile().peq.as_ref().map(peq_preset);
    #[cfg(feature = "gtk4")]
    let (dsp_live, dsp_live_worker) = if headless {
        (None, None)
    } else {
        match crate::dsp_live::channel(&player, peq.clone(), profile.profile().bit_perfect) {
            Ok((sender, worker)) => (Some(sender), Some(worker)),
            Err(error) => {
                eprintln!("deadbeef-ng: live DSP rack unavailable: {error}");
                (None, None)
            }
        }
    };
    let crate::dsp_settings::Effects {
        bs2b,
        fir,
        graphic_eq,
        rack,
        full_pcm_rack,
    } = dsp;
    let applied_full_rack = full_pcm_rack.and_then(|config| {
        config
            .map(|config| {
                let chain = crate::dsp_settings::prepare_pcm_rack(&config, peq.as_ref())?;
                audio
                    .set_pcm_buffer_preferences(config.buffering)
                    .map_err(io::Error::other)?;
                audio
                    .configure_pcm_dsp_chain(chain)
                    .map_err(io::Error::other)?;
                Ok(config
                    .stages
                    .iter()
                    .any(|stage| matches!(stage, ddb_plugin_api::PcmRackStage::GraphicEq)))
            })
            .transpose()
    });
    let full_graphic_eq = match applied_full_rack {
        Ok(value) => value,
        Err(error) => {
            dsp_errors.push(error.to_string());
            None
        }
    };
    let graphic_eq_listed = if let Some(uses_graphic_eq) = full_graphic_eq {
        uses_graphic_eq
    } else {
        match rack {
            Ok(None) => {
                audio.set_parametric_eq(peq).map_err(io::Error::other)?;
                audio.set_bs2b(bs2b).map_err(io::Error::other)?;
                match fir {
                    Ok(fir) => audio.set_convolver(fir).map_err(io::Error::other)?,
                    Err(error) => dsp_errors.push(error.to_string()),
                }
                true
            }
            Ok(Some(rack)) => {
                use crate::dsp_settings::RackStage;
                use ddb_audio::{PcmDspChain, PcmStageSpec};
                let mut stages = Vec::with_capacity(rack.stages().len());
                let mut peq = peq;
                let mut fir = Some(fir);
                let mut uses_graphic = false;
                for &stage in rack.stages() {
                    match stage {
                        RackStage::GraphicEq => {
                            stages.push(PcmStageSpec::GraphicEq);
                            uses_graphic = true;
                        }
                        // Profiles own PEQ payload. A profile with no active
                        // preset disables this stage, rather than importing a
                        // preset from a different device.
                        RackStage::ParametricEq => {
                            if let Some(preset) = peq.take() {
                                stages.push(PcmStageSpec::ParametricEq(preset));
                            }
                        }
                        RackStage::Fir => match fir.take().unwrap_or(Ok(None)) {
                            Ok(Some(impulse)) => stages.push(PcmStageSpec::Fir(impulse)),
                            Ok(None) => {
                                dsp_errors.push("No WAV impulse is configured for FIR".into())
                            }
                            Err(error) => dsp_errors.push(error.to_string()),
                        },
                        RackStage::Bs2b => {
                            if let Some(preset) = bs2b {
                                stages.push(PcmStageSpec::Bs2b(preset));
                            }
                        }
                    }
                }
                audio
                    .configure_pcm_dsp_chain(PcmDspChain::new(stages)?)
                    .map_err(io::Error::other)?;
                uses_graphic
            }
            Err(error) => {
                dsp_errors.push(error.to_string());
                false
            }
        }
    };
    let (global_eq, graphic_eq) = match graphic_eq {
        Ok(eq) => (
            eq.global
                .active_preset()
                .map(crate::dsp_settings::eq_preset),
            eq.tracks,
        ),
        Err(error) => {
            if graphic_eq_listed {
                dsp_errors.push(format!("Invalid SuperEQ settings: {error}"));
            }
            (None, TrackEqOverrides::default())
        }
    };
    let dsp_error = (!dsp_errors.is_empty()).then(|| dsp_errors.join("; "));
    let bookmarks =
        bookmarks.and_then(
            |config| match crate::bookmarks::Coordinator::start(config) {
                Ok(coordinator) => Some(coordinator),
                Err(err) => {
                    eprintln!("deadbeef-ng: playback bookmarks disabled: {err}");
                    None
                }
            },
        );
    #[cfg(feature = "gtk4")]
    let bookmark_policy = if headless {
        None
    } else {
        bookmarks
            .as_ref()
            .map(crate::bookmarks::Coordinator::policy_control)
    };
    #[cfg(feature = "gtk4")]
    let (bookmark_control, bookmark_requests) = if !headless && bookmarks.is_some() {
        let (control, requests) = crate::bookmarks::channel();
        (Some(control), Some(requests))
    } else {
        (None, None)
    };
    #[cfg(feature = "gtk4")]
    let (graphic_equalizer, eq_edits) = if headless {
        (None, None)
    } else {
        let (sender, receiver) = crate::graphic_equalizer::channel();
        (Some(sender), Some(receiver))
    };
    #[cfg(feature = "gtk4")]
    let track_eq_updates = (!headless).then(TrackEqUpdates::default);
    #[cfg(feature = "gtk4")]
    let forward_track_eq = track_eq_updates.clone();
    let events = player.subscribe(128);
    let audio = thread::Builder::new()
        .name("playback-control".into())
        .spawn(move || {
            drive(
                &player,
                stop,
                events,
                audio,
                signal,
                LoopSettings {
                    profile,
                    bookmarks,
                    dsp_error,
                    pcm_policy_error,
                    graphic_eq,
                    global_eq,
                    #[cfg(feature = "gtk4")]
                    eq_edits,
                    #[cfg(feature = "gtk4")]
                    track_eq_updates: forward_track_eq,
                    #[cfg(feature = "gtk4")]
                    dsp_live: dsp_live_worker,
                    #[cfg(feature = "gtk4")]
                    next_pcm_widening: widening_for_control,
                    #[cfg(feature = "gtk4")]
                    pcm_plan_control,
                    #[cfg(feature = "gtk4")]
                    abx: abx_worker,
                    #[cfg(feature = "gtk4")]
                    bookmark_requests,
                    #[cfg(feature = "dsd")]
                    dsd_pcm_fir,
                    #[cfg(all(feature = "gtk4", feature = "dsd"))]
                    dsd_fir_control,
                    #[cfg(feature = "gtk4")]
                    route_worker,
                    #[cfg(feature = "gtk4")]
                    replaygain_control,
                    #[cfg(feature = "gtk4")]
                    dither_control,
                    headless,
                    #[cfg(feature = "gtk4")]
                    visual,
                },
            );
        })?;
    Ok(Started {
        audio,
        #[cfg(feature = "gtk4")]
        track_eq_updates,
        #[cfg(feature = "gtk4")]
        abx,
        #[cfg(feature = "gtk4")]
        bookmarks: bookmark_control,
        #[cfg(feature = "gtk4")]
        bookmark_policy,
        #[cfg(feature = "gtk4")]
        graphic_equalizer,
        #[cfg(feature = "gtk4")]
        dsp_live,
        #[cfg(feature = "gtk4")]
        next_pcm_widening,
        #[cfg(feature = "gtk4")]
        next_pcm_plan,
        #[cfg(all(feature = "gtk4", feature = "dsd"))]
        next_dsd_fir,
        #[cfg(feature = "gtk4")]
        output_routes,
    })
}

#[cfg(feature = "gtk4")]
fn widening_route_is_pinned(kind: Output, device: Option<&str>) -> bool {
    match kind {
        Output::Null => device.is_none_or(|id| id == "null"),
        Output::Alsa => device.is_some_and(|id| {
            id.strip_prefix("hw:")
                .is_some_and(|address| !address.is_empty())
        }),
        Output::PipeWire => device.is_some_and(|id| {
            !id.starts_with("hw:") && crate::preferences::named_pipewire_sink(id)
        }),
    }
}

#[cfg(feature = "gtk4")]
fn next_pcm_route_is_pinned(kind: Output, device: Option<&str>) -> bool {
    if kind == Output::Alsa {
        device.is_some_and(|id| DeviceKey::new(OutputBackend::Alsa, id).is_ok())
    } else {
        widening_route_is_pinned(kind, device)
    }
}

fn current_initial_pcm_intent(player: &Player, head: ddb_core::Playhead, track: &Track) -> bool {
    let now = player.snapshot();
    now.playhead.epoch == head.epoch
        && now.playhead.entry == head.entry
        && now.playhead.status == PlaybackStatus::Buffering
        && now.playhead.position_frames == 0
        && now.playing.as_ref().is_some_and(|row| row.key == track.key)
        && player.latest_seek(head.epoch).is_none()
}

#[cfg(feature = "gtk4")]
fn newly_selected_pcm_entry(
    previous: Option<(u64, Option<EntryId>)>,
    head: ddb_core::Playhead,
) -> bool {
    // The first observation could be a saved session resume. A local
    // reopening at the same Core epoch, or a restart of the same still
    // selected occurrence, also isn't a reliable new playback intent.
    head.entry.is_some()
        && previous.is_some_and(|(epoch, id)| epoch != head.epoch && id != head.entry)
}

#[cfg(feature = "gtk4")]
fn widening_source_is_whole_pcm(track: &Track, format: Format) -> bool {
    track.cue.is_none()
        && track.key.stream.is_none()
        && track.key.range.start == 0
        && track.key.range.end.is_none()
        && matches!(format.encoding, Encoding::S32 { valid_bits: 8 | 16 })
}

#[cfg(all(feature = "gtk4", feature = "dsd"))]
fn local_raw_dsd_whole(
    track: &Track,
    decoder: &dyn Decoder,
    seekable: bool,
    metadata: Option<&Metadata>,
) -> bool {
    decoder.format().encoding == Encoding::DsdMsb
        && decoder.position() == 0
        && seekable
        && metadata.is_some_and(Metadata::is_file)
        && track.cue.is_none()
        && track.key.stream.is_none()
        && track.key.range == ddb_plugin_api::TrackRange::default()
}

#[cfg(all(feature = "gtk4", feature = "dsd"))]
fn report_dsd_fir_failure(
    owner: &pending_dsd_fir::Control,
    admission: pending_dsd_fir::Admission,
    player: &Player,
    head: ddb_core::Playhead,
    track: &Track,
    error: &dyn std::fmt::Display,
) -> io::Result<pending_dsd_fir::Completion> {
    owner.reject(admission, || {
        head.entry.is_some_and(|entry| {
            let reason = format!(
                "The saved DSD-to-PCM FIR plan could not start: {error}. Playback stopped without advancing the queue."
            );
            player.report_fresh_plan_error(head.epoch, entry, &track.key, reason)
        })
    })
}

#[cfg(feature = "dsd")]
fn dsd_pcm_converter(
    decoder: Box<dyn Decoder>,
    settings: io::Result<Option<ddb_dsd::PcmPlaybackOptions>>,
) -> io::Result<ddb_dsd::PcmDecoder> {
    if let Some(options) = settings? {
        ddb_dsd::PcmDecoder::for_playback_with_options(decoder, options)
    } else {
        ddb_dsd::PcmDecoder::for_playback(decoder)
    }
}

pub(crate) fn output(
    kind: Output,
    _options: &PlaybackOptions,
    _exact: bool,
    _binding: OutputBinding,
) -> io::Result<Box<dyn AudioOutput>> {
    Ok(match kind {
        #[cfg(feature = "pipewire")]
        Output::PipeWire => {
            use crate::output_binding::UnavailableAlias;
            let mut output = ddb_output_pipewire::PipeWireOutput::default();
            match _binding {
                OutputBinding::Ordinary => {}
                OutputBinding::PipeWireAlsa(sink) => {
                    output.bind_alsa_sink(sink).map_err(io::Error::other)?;
                }
                OutputBinding::RefusedAlsa(reason) => {
                    return Ok(Box::new(UnavailableAlias(reason)));
                }
            }
            // audio_setup has verified the opt-in for this exact sink.
            output.allow_dop = _options.dsd_mode == DsdMode::Dop && _options.device.is_some();
            output.strict_pcm = _exact;
            Box::new(output)
        }
        #[cfg(feature = "alsa")]
        Output::Alsa => {
            let mut output = ddb_output_alsa::AlsaOutput::default();
            output.hardware_only = _exact;
            Box::new(output)
        }
        #[cfg(feature = "null-output")]
        Output::Null => Box::new(ddb_output_null::NullOutput::clocked()),
        #[allow(unreachable_patterns)]
        _ => return Err(io::Error::other("selected output was not built")),
    })
}

pub(crate) fn peq_preset(profile: &PeqProfile) -> ddb_audio::PeqPreset {
    ddb_audio::PeqPreset {
        preamp_db: profile.preamp_db,
        bands: profile
            .bands
            .iter()
            .map(|band| ddb_audio::PeqBand {
                kind: match band.kind {
                    PeqKind::Peaking => ddb_audio::PeqKind::Peaking,
                    PeqKind::LowShelf => ddb_audio::PeqKind::LowShelf,
                    PeqKind::HighShelf => ddb_audio::PeqKind::HighShelf,
                },
                enabled: band.enabled,
                frequency_hz: band.frequency_hz,
                gain_db: band.gain_db,
                q: band.q,
            })
            .collect(),
    }
}

fn plan(
    player: &Player,
    snapshot: &Snapshot,
    id: EntryId,
    first: &Track,
    natural: bool,
) -> Vec<PlaybackSegment> {
    plan_with_cue_options(
        player,
        snapshot,
        id,
        first,
        natural,
        crate::files::cue_options,
    )
}

fn plan_with_cue_options(
    player: &Player,
    snapshot: &Snapshot,
    id: EntryId,
    first: &Track,
    natural: bool,
    load_options: impl Fn() -> io::Result<ddb_core::ImportOptions>,
) -> Vec<PlaybackSegment> {
    let cached = std::cell::OnceCell::new();
    let cue_options = || {
        cached
            .get_or_init(|| match load_options() {
                Ok(options) => Some(options),
                Err(err) => {
                    eprintln!("deadbeef-ng: CUE pregap reconstruction unavailable: {err}");
                    None
                }
            })
            .as_ref()
    };
    let mut segments = vec![PlaybackSegment {
        entry: id,
        range: first.key.range,
        pregap_frames: 0,
    }];
    if natural && first.cue.is_some() {
        if let Some(cue) = cue_options()
            .and_then(|options| ddb_core::reload_cue_track(first, options, &probe).ok())
        {
            segments[0].pregap_frames = cue.pregap_frames;
            if let Some(index00) = cue
                .index00
                .filter(|key| key.uri == first.key.uri && key.stream == first.key.stream)
            {
                segments[0].range.start = index00.range.start;
            }
        }
    }
    // Finite adjacent ranges also represent embedded chapters. Keep one
    // decoder/stream when the next range is selected by ordinary gapless order.
    if first.key.range.end.is_none() {
        return segments;
    }
    let Some(next) = player.continuous_next(id) else {
        return segments;
    };
    let Some(rows) = snapshot.tabs.iter().find_map(|tab| {
        let i = tab.entries.iter().position(|entry| entry.id == next.id)?;
        tab.entries.get(i..)
    }) else {
        return segments;
    };
    for row in rows.iter().take(128) {
        let track = &row.track;
        if track.key.uri != first.key.uri || track.key.stream != first.key.stream {
            break;
        }
        let previous_end = segments.last().and_then(|segment| segment.range.end);
        let mut range = track.key.range;
        let mut pregap_frames = 0;
        if track.cue.is_some() {
            let Some(options) = cue_options() else {
                break;
            };
            if let Ok(cue) = ddb_core::reload_cue_track(track, options, &probe) {
                pregap_frames = cue.pregap_frames;
                if let Some(index00) = cue.index00 {
                    if index00.uri == track.key.uri
                        && index00.stream == track.key.stream
                        && previous_end == Some(index00.range.start)
                    {
                        range.start = index00.range.start;
                    }
                }
            }
        }
        if previous_end != Some(range.start) {
            break;
        }
        segments.push(PlaybackSegment {
            entry: row.id,
            range,
            pregap_frames,
        });
    }
    segments
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Observation {
    epoch: u64,
    source: Option<Format>,
    wire: Option<WireFormat>,
    output: OutputDiagnostics,
    dsp: Option<SignalDsp>,
    alsa_route: Option<AlsaRoute>,
    pcm_backend: Option<ddb_audio::PcmBackend>,
}

impl Observation {
    fn from_audio(epoch: u64, source: Option<Format>, audio: &Playback) -> Self {
        let wire = audio.negotiated_format();
        let dsp = audio.pcm_processing().and_then(|dsp| {
            if wire != Some(dsp.wire) || dsp.wire.is_passthrough() {
                return None;
            }
            let (prepared, submitted) = audio.pcm_extended_signal().unwrap_or_default();
            let stages = |reported: ddb_audio::PcmStages, extra: ddb_audio::PcmExtendedSignal| SignalDspStages {
                parametric_eq: reported.parametric_eq,
                bs2b: reported.bs2b,
                fir_convolver: reported.fir_convolver,
                pitch_tempo: reported.pitch_tempo,
                limiter: extra.limiter,
                channel_matrix: extra.channel_matrix,
                crossfade: extra.crossfade,
                resampler: reported.resampler,
                dither: match reported.dither {
                    Some(ddb_audio::DitherMode::Tpdf) => Some(SignalDither::Tpdf),
                    Some(ddb_audio::DitherMode::NoiseShaped) => Some(SignalDither::NoiseShaped),
                    None | Some(ddb_audio::DitherMode::Off) => None,
                },
            };
            let rack = audio.pcm_dsp_snapshot().and_then(|rack| {
                use ddb_audio::PcmStageKind;
                let stage = |slot: Option<PcmStageKind>| {
                    slot.and_then(|kind| match kind {
                        PcmStageKind::GraphicEq => Some(SignalRackStage::GraphicEq),
                        PcmStageKind::ParametricEq => Some(SignalRackStage::ParametricEq),
                        PcmStageKind::Fir => Some(SignalRackStage::Fir),
                        PcmStageKind::Bs2b => Some(SignalRackStage::Bs2b),
                        // The existing signal report covers the legacy
                        // four slots; the full ordered report is independent.
                        _ => None,
                    })
                };
                (rack.epoch == dsp.epoch && rack.wire == dsp.wire).then(|| SignalDspRack {
                    prepared: rack.prepared.map(stage),
                    submitted: rack.submitted.map(stage),
                })
            });
            Some(SignalDsp {
                prepared: stages(dsp.prepared, prepared),
                submitted: stages(dsp.submitted, submitted),
                rack,
                replaygain: match dsp.replaygain {
                    ddb_audio::ReplayGainEvidence::NotObserved => SignalReplayGain::NotObserved,
                    ddb_audio::ReplayGainEvidence::Applied => SignalReplayGain::Applied,
                    ddb_audio::ReplayGainEvidence::Untracked => SignalReplayGain::Untracked,
                },
            })
        });
        Self {
            epoch,
            source,
            wire,
            output: audio.output_diagnostics(),
            dsp,
            alsa_route: audio.alsa_route(),
            pcm_backend: audio.active_pcm_backend(),
        }
    }
}

struct SignalReporter {
    backend: Output,
    mode: DsdMode,
    device: Option<String>,
    alsa_alias: bool,
    alsa_refusal: Option<String>,
    last: Option<Observation>,
}

impl SignalReporter {
    fn new(backend: Output, mode: DsdMode, device: Option<String>) -> Self {
        Self {
            backend,
            mode,
            device,
            alsa_alias: false,
            alsa_refusal: None,
            last: None,
        }
    }

    fn named_alsa_pcm(&self) -> Option<&str> {
        let device = self.device.as_deref()?;
        (self.backend == Output::Alsa
            && self.mode == DsdMode::Auto
            && !self.alsa_alias
            && self.alsa_refusal.is_none()
            && DeviceKey::new(OutputBackend::Alsa, device).is_ok())
        .then_some(device)
    }

    fn describe(&self, observed: Observation) -> SignalPath {
        let actual_backend = match observed.pcm_backend {
            Some(ddb_audio::PcmBackend::PipeWire) => Output::PipeWire,
            Some(ddb_audio::PcmBackend::Alsa) => Output::Alsa,
            None => self.backend,
        };
        let is_dsd = observed
            .source
            .is_some_and(|fmt| fmt.encoding == Encoding::DsdMsb);
        let expected_dop_rate_hz = if self.backend == Output::PipeWire && self.mode == DsdMode::Dop
        {
            observed
                .source
                .filter(|fmt| is_dsd && fmt.rate % 16 == 0 && fmt.rate != 0)
                .map(|fmt| fmt.rate / 16)
        } else {
            None
        };
        let processing = match observed.wire {
            Some(wire) if wire.is_passthrough() => SignalProcessing::Bypassed,
            Some(_) if is_dsd && self.mode == DsdMode::Auto => SignalProcessing::DsdToPcm,
            Some(_) => SignalProcessing::Pcm,
            None => SignalProcessing::Unknown,
        };
        let actual_sink = if self.backend == Output::PipeWire
            && observed.output.raw_link_verified == Some(true)
        {
            // This backend declares true only for a direct link to the exact named logical sink.
            // It does not certify the hardware or processing after that sink.
            self.device.clone()
        } else {
            None
        };
        SignalPath {
            epoch: observed.epoch,
            source: observed.source,
            wire: observed.wire,
            output: observed.output,
            backend: match actual_backend {
                Output::PipeWire => SignalBackend::PipeWire,
                Output::Alsa => SignalBackend::Alsa,
                Output::Null => SignalBackend::Null,
            },
            alsa_route: (actual_backend == Output::Alsa && observed.wire.is_some())
                .then_some(observed.alsa_route)
                .flatten(),
            requested_sink: (actual_backend == self.backend)
                .then(|| self.device.clone())
                .flatten(),
            actual_sink,
            processing,
            dsp: observed.dsp,
            expected_dop_rate_hz,
        }
    }

    fn observe(&mut self, player: &Player, observed: Observation) {
        if self.last == Some(observed) {
            return;
        }
        let wire_accepted = player.report_wire_format(observed.epoch, observed.wire);
        if wire_accepted && player.report_signal_path(self.describe(observed)) {
            self.last = Some(observed);
        }
    }
}

struct LoopSettings {
    profile: ResolvedProfile,
    bookmarks: Option<crate::bookmarks::Coordinator>,
    dsp_error: Option<String>,
    pcm_policy_error: Option<String>,
    graphic_eq: TrackEqOverrides,
    global_eq: Option<ddb_audio::EqPreset>,
    #[cfg(feature = "gtk4")]
    eq_edits: Option<crate::graphic_equalizer::Receiver>,
    #[cfg(feature = "gtk4")]
    track_eq_updates: Option<TrackEqUpdates>,
    #[cfg(feature = "gtk4")]
    dsp_live: Option<crate::dsp_live::Worker>,
    #[cfg(feature = "gtk4")]
    next_pcm_widening: Option<crate::preferences::NextPcmWidening>,
    #[cfg(feature = "gtk4")]
    pcm_plan_control: Option<pending_pcm_plan::Control>,
    #[cfg(feature = "gtk4")]
    abx: Option<crate::abx::Worker>,
    #[cfg(feature = "gtk4")]
    bookmark_requests: Option<BookmarkRequests>,
    #[cfg(feature = "dsd")]
    dsd_pcm_fir: io::Result<Option<ddb_dsd::PcmPlaybackOptions>>,
    #[cfg(all(feature = "gtk4", feature = "dsd"))]
    dsd_fir_control: Option<pending_dsd_fir::Control>,
    #[cfg(feature = "gtk4")]
    route_worker: Option<route::Worker>,
    #[cfg(feature = "gtk4")]
    replaygain_control: Option<pending_replaygain::Control>,
    #[cfg(feature = "gtk4")]
    dither_control: Option<pending_dither::Control>,
    headless: bool,
    #[cfg(feature = "gtk4")]
    visual: Option<crate::visualization::Feed>,
}

fn drive(
    player: &Player,
    stop: Arc<AtomicBool>,
    events: mpsc::Receiver<Event>,
    mut audio: Playback,
    mut signal: SignalReporter,
    settings: LoopSettings,
) {
    #[cfg_attr(not(feature = "gtk4"), allow(unused_mut))]
    let LoopSettings {
        mut profile,
        mut bookmarks,
        mut dsp_error,
        mut pcm_policy_error,
        mut graphic_eq,
        global_eq,
        #[cfg(feature = "gtk4")]
        eq_edits,
        #[cfg(feature = "gtk4")]
        track_eq_updates,
        #[cfg(feature = "gtk4")]
        mut dsp_live,
        #[cfg(feature = "gtk4")]
        mut next_pcm_widening,
        #[cfg(feature = "gtk4")]
        mut pcm_plan_control,
        #[cfg(feature = "gtk4")]
        mut abx,
        #[cfg(feature = "gtk4")]
        bookmark_requests,
        #[cfg(feature = "dsd")]
        mut dsd_pcm_fir,
        #[cfg(all(feature = "gtk4", feature = "dsd"))]
        mut dsd_fir_control,
        #[cfg(feature = "gtk4")]
        route_worker,
        #[cfg(feature = "gtk4")]
        mut replaygain_control,
        #[cfg(feature = "gtk4")]
        mut dither_control,
        headless,
        #[cfg(feature = "gtk4")]
        mut visual,
    } = settings;
    #[cfg(feature = "gtk4")]
    let mut global_eq = global_eq;
    #[cfg_attr(not(feature = "gtk4"), allow(unused_mut))]
    let mut replaygain = crate::preferences::ReplayPreferences::from(profile.profile().replaygain);
    let mut epoch = None;
    #[cfg(feature = "gtk4")]
    let mut last_core_plan = None;
    #[cfg(all(feature = "gtk4", feature = "dsd"))]
    let mut reconsider_dsd_fir = None;
    #[cfg(feature = "gtk4")]
    let mut reconsider_pcm_processing = None;
    let mut paused = false;
    let mut gain = None;
    let mut position = None;
    let mut natural_epoch = None;
    let mut cross_tail: Option<crate::cross_file_cue::Transition> = None;
    let mut consumed_cross_tail: Option<crate::cross_file_cue::Consumed> = None;
    let mut overlap: Option<pending_crossfade::Transition> = None;
    let mut overlap_receipt: Option<(u64, PlaybackBoundaryReceipt)> = None;
    let mut repeat_pcm: Option<pending_pcm_loop::Armed> = None;
    let mut repeat_prefetch: Option<pending_pcm_loop::Prefetch> = None;
    let mut repeat_receipt: Option<(u64, PlaybackBoundaryReceipt)> = None;
    let mut repeat_attempt = None;
    let mut boundary_token = 0u64;
    let mut last_radio_poll = std::time::Instant::now();
    let mut deferred_cross_end = false;
    let mut recover_cross_seek = None;
    let mut applied_seek: Option<(u64, u64)> = None;
    let mut divisor = 1u64;
    let mut source_format = None;
    let mut source_codec = None;
    let mut source_file_kbps = None;
    let mut bookmark_input = None;
    let mut configured_overrides = Vec::new();
    #[cfg(feature = "gtk4")]
    let mut requested_resume: Option<BookmarkResume> = None;
    let playback_events = player.subscribe(16);
    while !stop.load(Ordering::Acquire) {
        player.poll_sleep_timer();
        if last_radio_poll.elapsed() >= Duration::from_millis(250) {
            crate::network::poll_radio_metadata(player);
            last_radio_poll = std::time::Instant::now();
        }
        #[cfg(feature = "gtk4")]
        if let Some(updated) = track_eq_updates.as_ref().and_then(TrackEqUpdates::take) {
            graphic_eq = updated;
        }
        #[cfg(feature = "gtk4")]
        if abx
            .as_mut()
            .is_some_and(|abx| abx.pulse(player, &mut audio))
        {
            // While the comparison owns the output, do not enter the normal
            // media route; epoch-changing core commands still reach its watch.
            // Preserve normal seeks queued for the subsequent playback epoch.
            if let Some(routes) = &route_worker {
                routes.reject_pending("Close the active ABX comparison before applying an output.");
            }
            if let Some(dsp) = &mut dsp_live {
                dsp.pulse(player, &mut audio, None);
            }
            thread::sleep(Duration::from_millis(10));
            continue;
        }
        let snapshot = player.snapshot();
        let head = snapshot.playhead;
        #[cfg(feature = "gtk4")]
        let new_pcm_intent =
            newly_selected_pcm_entry(last_core_plan.replace((head.epoch, head.entry)), head);
        #[cfg(all(feature = "gtk4", feature = "dsd"))]
        let retry_dsd_fir = reconsider_dsd_fir.take();
        #[cfg(feature = "gtk4")]
        let retry_pcm_processing = reconsider_pcm_processing.take();
        #[cfg(feature = "gtk4")]
        if let Some(edit) = eq_edits.as_ref().and_then(|edits| edits.latest()) {
            use ddb_audio::GlobalEqualizerUpdate as Update;
            use ddb_gtk4::files::EqualizerDelivery as Delivery;
            global_eq = edit
                .desired
                .active_preset()
                .map(crate::dsp_settings::eq_preset);
            let delivery = if edit.epoch != head.epoch || epoch != Some(head.epoch) {
                Delivery::NextStream
            } else {
                match audio.update_global_equalizer(audio.transport_epoch(), global_eq) {
                    Ok(Update::Staged) => Delivery::Staged,
                    Ok(Update::Bypassed) => Delivery::Bypassed,
                    Ok(Update::NeedsNewPlan | Update::StaleEpoch) => Delivery::NextStream,
                    Err(_) => Delivery::Pending,
                }
            };
            let _ = edit.done.try_send(delivery);
        }
        #[cfg(feature = "gtk4")]
        if requested_resume
            .as_ref()
            .is_some_and(|resume| resume.epoch != head.epoch)
        {
            if let Some(resume) = requested_resume.take() {
                let _ = resume.reply.send(Err(
                    "Playback changed before the bookmark could resume".into()
                ));
            }
        }
        #[cfg(feature = "gtk4")]
        let mut resume_reply: Option<BookmarkReply> = None;
        // Seek events are advisory and can be coalesced or dropped. A
        // same-epoch seek must be honored before an outgoing lead-in poll.
        events.try_iter().take(128).for_each(drop);
        let seek = player
            .latest_seek(head.epoch)
            .filter(|(sequence, _)| applied_seek != Some((head.epoch, *sequence)));
        let mut cross_error_is_terminal = cross_tail.is_some();
        let mut selected_alsa_busy = None;
        let mut explicit_pcm_plan_failure = false;
        #[cfg(feature = "gtk4")]
        let mut pcm_admission = None;
        #[cfg(all(feature = "gtk4", feature = "dsd"))]
        let mut dsd_fir_admission = None;
        #[cfg(feature = "gtk4")]
        let mut replaygain_admission = None;
        #[cfg(feature = "gtk4")]
        let mut dither_admission = None;
        #[cfg(feature = "gtk4")]
        let mut dsp_runtime = None;
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            if epoch != Some(head.epoch) {
                audio.stop()?;
                audio.configure_global_equalizer(global_eq)?;
                if !configured_overrides.is_empty() {
                    // No session after stop: clear only exact entries configured
                    // for the old plan. This bounded poll cannot decode frames.
                    let transport_epoch = audio.poll()?.epoch;
                    for entry in configured_overrides.drain(..) {
                        audio.clear_equalizer_override(transport_epoch, entry);
                    }
                }
                if let Some(bookmark) = &mut bookmarks {
                    bookmark.event(BookmarkEvent::Stopped);
                }
                bookmark_input = None;
                epoch = Some(head.epoch);
                paused = false;
                audio.set_gain(head.linear_gain)?;
                gain = Some(head.linear_gain.to_bits());
                position = None;
                source_format = None;
                source_codec = None;
                source_file_kbps = None;
                cross_tail = None;
                deferred_cross_end = false;
                let drained_tail = consumed_cross_tail.take();
                overlap = None;
                overlap_receipt = None;
                repeat_pcm = None;
                repeat_receipt = None;
                repeat_attempt = None;
                let recovery = recover_cross_seek.take() == Some(head.epoch);
                if let (Some(id), Some(track)) = (head.entry, &snapshot.playing) {
                    if let Some(reason) = &signal.alsa_refusal {
                        return Err(ddb_audio::PlaybackError::Output(
                            ddb_plugin_api::OutputError::Unavailable(reason.clone()),
                        )
                        .into());
                    }
                    let resume_from_tail =
                        drained_tail.filter(|tail| tail.targets(head.epoch, id, track));
                    cross_error_is_terminal = recovery || resume_from_tail.is_some();
                    let cross_candidate = if recovery || seek.is_some() {
                        None
                    } else {
                        crate::cross_file_cue::prepare(player, &snapshot, id, track)
                    };
                    #[cfg(feature = "gtk4")]
                    let prepared = requested_resume.take().map(|resume| {
                        resume_reply = Some(resume.reply);
                        (
                            resume.source.decoder,
                            Some(resume.source.metadata),
                            resume.source.codec,
                            resume.source.file_kbps,
                            resume.native_position,
                        )
                    });
                    #[cfg(not(feature = "gtk4"))]
                    let prepared = None;
                    let (opened, bookmark_target) = match prepared {
                        Some((decoder, metadata, codec, file_kbps, native)) => (
                            ObservedDecoder {
                                decoder,
                                seekable: true,
                                metadata,
                                codec,
                                file_kbps,
                            },
                            Some(native),
                        ),
                        None => (
                            open_observed(
                                track,
                                requires_local_start_source(
                                    track,
                                    bookmarks.is_some()
                                        || ddb_vfs::local_path(&track.key.uri)
                                            .is_ok_and(|path| path.is_absolute()),
                                    cross_candidate.is_some() || resume_from_tail.is_some(),
                                ),
                                true,
                            )?,
                            None,
                        ),
                    };
                    let ObservedDecoder {
                        decoder,
                        seekable,
                        metadata,
                        codec,
                        file_kbps,
                    } = opened;
                    source_codec = codec;
                    source_file_kbps = file_kbps;
                    let format = decoder.format();
                    source_format = Some(format);
                    if !profile.profile().bit_perfect
                        && (format.encoding != Encoding::DsdMsb || signal.mode == DsdMode::Auto)
                    {
                        if let Some(error) = &pcm_policy_error {
                            return Err(io::Error::other(format!(
                                "{error}. Repair the affected PCM override in Sound preferences and restart"
                            ))
                            .into());
                        }
                        if let Some(error) = &dsp_error {
                            return Err(io::Error::other(format!(
                                "{error}. Change or disable the affected processing in DSP preferences"
                            ))
                            .into());
                        }
                    }
                    if seekable {
                        // The exact descriptor also authorizes in-place A–B
                        // preparation and active route changes, not just bookmarks.
                        if let Some(metadata) = &metadata {
                            bookmark_input = Some((metadata.clone(), decoder.total_frames()));
                        }
                    }
                    if signal.mode != DsdMode::Auto
                        && source_format.is_some_and(|fmt| fmt.encoding == Encoding::DsdMsb)
                    {
                        signal.observe(
                            player,
                            Observation {
                                epoch: head.epoch,
                                source: source_format,
                                wire: None,
                                output: OutputDiagnostics::default(),
                                dsp: None,
                                alsa_route: None,
                                pcm_backend: None,
                            },
                        );
                    }
                    if profile.profile().bit_perfect
                        && signal.mode == DsdMode::Auto
                        && source_format.is_some_and(|fmt| fmt.encoding == Encoding::DsdMsb)
                    {
                        return Err(io::Error::other(
                            "This bit-perfect profile would convert DSD to PCM. Select Native DSD or confirmed DoP, or disable bit-perfect",
                        ).into());
                    }
                    let mut segments = plan(
                        player,
                        &snapshot,
                        id,
                        track,
                        natural_epoch == Some(head.epoch),
                    );
                    if let Some(tail) = resume_from_tail.as_ref() {
                        let program = tail
                            .program(metadata.as_ref())
                            .filter(|program| {
                                *program == track.key.range
                                    && seekable
                                    && format.rate == tail.program_rate()
                                    && format.encoding != Encoding::DsdMsb
                                    && decoder.total_frames().is_some_and(|end| program.end.is_some_and(|stop| stop <= end))
                            })
                            .ok_or_else(|| io::Error::other(
                                "The incoming CUE file changed after the lead-in. Re-import the sheet before playing it.",
                            ))?;
                        // The previous path already played the authored gap.
                        // Pin the reviewed INDEX 01, even if the current sheet
                        // would now supply a different INDEX 00 on this source.
                        if let Some(first) = segments.first_mut() {
                            first.range = program;
                            first.pregap_frames = 0;
                        }
                    }
                    divisor = 1;
                    #[cfg(feature = "dsd")]
                    let (decoder, segments) = if signal.mode == DsdMode::Auto
                        && format.encoding == Encoding::DsdMsb
                    {
                        #[cfg(feature = "gtk4")]
                        if let Some(owner) = dsd_fir_control.as_ref().filter(|_| {
                            (new_pcm_intent
                                || retry_dsd_fir.as_ref().is_some_and(|(epoch, entry, key)| {
                                    *epoch == head.epoch && *entry == id && key == &track.key
                                }))
                                && !head.seekable
                                && !profile.profile().bit_perfect
                                && local_raw_dsd_whole(track, decoder.as_ref(), seekable, metadata.as_ref())
                                && matches!(segments.as_slice(), [only] if only.range == track.key.range && only.pregap_frames == 0)
                                && !recovery
                                && resume_from_tail.is_none()
                                && cross_candidate.is_none()
                                && bookmark_target.is_none()
                                && seek.is_none()
                                && current_initial_pcm_intent(player, head, track)
                        }) {
                            // The prior stream already acknowledged the normal
                            // Core epoch transition's audio.stop(). Save
                            // never stops, reopens or seeks playback by itself.
                            dsd_fir_admission = owner.prepare()?;
                        }
                        let startup = || {
                            dsd_pcm_fir
                                .as_ref()
                                .copied()
                                .map_err(|error| io::Error::new(error.kind(), error.to_string()))
                        };
                        #[cfg(feature = "gtk4")]
                        let settings = dsd_fir_admission
                            .map_or_else(startup, |admission| Ok(admission.options()));
                        #[cfg(not(feature = "gtk4"))]
                        let settings = startup();
                        let pcm = dsd_pcm_converter(decoder, settings);
                        #[cfg(feature = "gtk4")]
                        if dsd_fir_admission.is_some()
                            && !current_initial_pcm_intent(player, head, track)
                        {
                            epoch = None;
                            return Ok(());
                        }
                        let pcm = pcm?;
                        divisor = u64::from(format.rate / pcm.format().rate);
                        let mut mapped = segments;
                        for segment in &mut mapped {
                            segment.range = pcm.map_range(segment.range)?;
                            segment.pregap_frames = segment.pregap_frames.div_ceil(divisor);
                        }
                        (Box::new(pcm) as Box<dyn Decoder>, mapped)
                    } else {
                        (decoder, segments)
                    };
                    let origin = track.key.range.start.div_ceil(divisor);
                    let rate = decoder.format().rate;
                    let len = track
                        .key
                        .range
                        .end
                        .map(|end| end.div_ceil(divisor).saturating_sub(origin))
                        .or_else(|| {
                            decoder
                                .total_frames()
                                .and_then(|end| end.checked_sub(origin))
                        });
                    let restored = if recovery && seekable {
                        // An explicit seek is allowed to land exactly on EOF,
                        // unlike a remembered start position from a previous run.
                        let mapped = rescale_frames(
                            seek.map_or(head.position_frames, |(_, target)| target),
                            head.rate_hz,
                            rate,
                        );
                        len.map_or(mapped, |len| mapped.min(len))
                    } else if let Some(native) = bookmark_target {
                        presentation_bookmark(native, track.key.range.start, divisor, len)
                    } else if seekable {
                        resume_frame(
                            seek.map_or(head.position_frames, |(_, target)| target),
                            head.rate_hz,
                            rate,
                            len,
                        )
                    } else {
                        0
                    };
                    let fresh_start = restored == 0 && seek.is_none() && bookmark_target.is_none();
                    let absolute = origin.saturating_add(restored);
                    #[cfg(feature = "gtk4")]
                    if let Some(widening) = next_pcm_widening.as_ref().filter(|_| {
                        !pcm_plan_control
                            .as_ref()
                            .is_some_and(pending_pcm_plan::Control::adopted)
                            && new_pcm_intent
                            && !profile.profile().bit_perfect
                            && widening_source_is_whole_pcm(track, format)
                            && segments.len() == 1
                            && head.status != PlaybackStatus::Paused
                            && !recovery
                            && resume_from_tail.is_none()
                            && cross_candidate.is_none()
                            && bookmark_target.is_none()
                            && restored == 0
                            && seek.is_none()
                    }) {
                        let now = player.snapshot().playhead;
                        if now.epoch == head.epoch
                            && now.entry == Some(id)
                            && matches!(
                                now.status,
                                PlaybackStatus::Buffering | PlaybackStatus::Playing
                            )
                            && now.position_frames == 0
                            && player.latest_seek(head.epoch).is_none()
                        {
                            // The old stream was stopped above as part of the
                            // normal epoch change, not in response to Save.
                            // Nothing here reopens, seeks or selects an output.
                            widening.configure(&mut audio)?;
                        }
                    }
                    let fresh_whole_pcm = !recovery
                        && !profile.profile().bit_perfect
                        && format.encoding != Encoding::DsdMsb
                        && track.cue.is_none()
                        && track.key.stream.is_none()
                        && track.key.range == ddb_plugin_api::TrackRange::default()
                        && metadata.as_ref().is_some_and(Metadata::is_file)
                        && seekable
                        && matches!(segments.as_slice(), [only] if only.pregap_frames == 0)
                        && cross_candidate.is_none()
                        && resume_from_tail.is_none()
                        && bookmark_target.is_none()
                        && restored == 0
                        && seek.is_none()
                        && head.position_frames == 0
                        && head.status == PlaybackStatus::Buffering;

                    #[cfg(feature = "gtk4")]
                    let new_or_reconsidered_pcm = new_pcm_intent
                        || retry_pcm_processing
                            .as_ref()
                            .is_some_and(|(epoch, entry, key)| {
                                *epoch == head.epoch && *entry == id && key == &track.key
                            });
                    #[cfg(feature = "gtk4")]
                    let fresh_processing_intent = new_or_reconsidered_pcm
                        && fresh_whole_pcm
                        && matches!(segments.as_slice(), [only]
                            if only.entry == id && only.range == track.key.range)
                        && signal.mode == DsdMode::Auto
                        && !head.seekable
                        && decoder.format() == format
                        && decoder.position() == 0
                        && current_initial_pcm_intent(player, head, track);

                    #[cfg(feature = "gtk4")]
                    if fresh_processing_intent {
                        // The old stream has already acknowledged audio.stop().
                        // These candidates share the same fresh Core receipt.
                        if let Some(owner) = replaygain_control
                            .as_ref()
                            .filter(|_| !profile.is_exact_profile())
                        {
                            replaygain_admission = Some(owner.prepare()?);
                        }
                        if let Some(owner) = &dither_control {
                            dither_admission = Some(owner.prepare(&mut audio)?);
                        }
                    }
                    // Configure the whole lookahead plan before it can decode a
                    // frame. Waiting for a visible CUE transition is too late.
                    audio.clear_replaygain();
                    #[cfg(feature = "gtk4")]
                    let plan_replaygain = replaygain_admission
                        .map_or(replaygain, pending_replaygain::Admission::setting);
                    #[cfg(not(feature = "gtk4"))]
                    let plan_replaygain = replaygain;
                    let gain_settings = plan_replaygain
                        .for_plan(snapshot.shuffle, audio.configured_pcm_limiter());
                    if gain_settings.is_some() || !graphic_eq.is_empty() {
                        let mut pending: HashSet<_> = segments.iter().map(|s| s.entry).collect();
                        for row in snapshot.tabs.iter().flat_map(|tab| tab.entries.iter()) {
                            if pending.remove(&row.id) {
                                if let Some(settings) = gain_settings {
                                    audio.set_replaygain(row.id, settings, &row.track.tags);
                                }
                                if let Some(override_eq) = graphic_eq.get(&row.track.key) {
                                    let preset = match override_eq {
                                        TrackEqOverride::Off => ddb_audio::EqPreset::default(),
                                        TrackEqOverride::Preset(preset) => {
                                            crate::dsp_settings::eq_preset(preset)
                                        }
                                    };
                                    audio.set_equalizer(Some(row.id), preset)?;
                                    configured_overrides.push(row.id);
                                }
                            }
                            if pending.is_empty() {
                                break;
                            }
                        }
                    }

                    #[cfg(feature = "gtk4")]
                    if let Some(owner) = pcm_plan_control.as_mut().filter(|owner| {
                        owner.adopted()
                            && new_or_reconsidered_pcm
                            && fresh_whole_pcm
                            && !head.seekable
                            && decoder.format() == format
                            && decoder.position() == 0
                    }) {
                        if current_initial_pcm_intent(player, head, track) {
                            // The normal Core epoch transition already
                            // acknowledged audio.stop()? above. Save itself
                            // neither reopens nor stops any stream.
                            pcm_admission = owner.prepare(&mut audio, format.encoding)?;
                        }
                    }
                    #[cfg(feature = "gtk4")]
                    let plan_format = pcm_admission
                        .as_ref()
                        .and_then(pending_pcm_plan::Admission::plan_format);
                    #[cfg(not(feature = "gtk4"))]
                    let plan_format = None;
                    #[cfg(feature = "gtk4")]
                    let requested_format = pcm_admission
                        .as_ref()
                        .is_some_and(pending_pcm_plan::Admission::owns_explicit_format);
                    #[cfg(not(feature = "gtk4"))]
                    let requested_format = false;

                    if recovery {
                        // The drain released A. Open the replacement at the
                        // accepted cursor, without a discarded stream or a
                        // shortened plan that rejects a later backward seek.
                        audio.play_segments_from(decoder, &segments, absolute)?;
                    } else {
                        let selected_alsa = signal.named_alsa_pcm().filter(|_| {
                            fresh_whole_pcm && current_initial_pcm_intent(player, head, track)
                        });
                        #[cfg(feature = "gtk4")]
                        if pcm_admission.is_some()
                            && !current_initial_pcm_intent(player, head, track)
                        {
                            // Don't commit a new format for a replaced,
                            // paused or stopped Core program.
                            epoch = None;
                            return Ok(());
                        }
                        #[cfg(all(feature = "gtk4", feature = "dsd"))]
                        if dsd_fir_admission.is_some()
                            && !current_initial_pcm_intent(player, head, track)
                        {
                            epoch = None;
                            return Ok(());
                        }
                        #[cfg(feature = "gtk4")]
                        if (replaygain_admission
                            .is_some_and(pending_replaygain::Admission::pending)
                            || dither_admission.is_some())
                            && !current_initial_pcm_intent(player, head, track)
                        {
                            epoch = None;
                            return Ok(());
                        }
                        if plan_format.is_some() || requested_format || selected_alsa.is_some() {
                            let attempt = match plan_format {
                                Some(pair) => audio.play_segments_with_pcm_format(
                                    decoder, &segments, format, pair,
                                ),
                                None => audio.play_segments_detailed(decoder, &segments),
                            };
                            if let Err(error) = attempt {
                                if let PlaybackStartError::OutputNegotiation(failure) = &error {
                                    if let (Some(device), OutputError::Busy(detail)) =
                                        (selected_alsa, failure)
                                    {
                                        // A failed snd_pcm_open cannot yield a
                                        // handle type; report the logical ID.
                                        selected_alsa_busy = Some(format!(
                                            "The selected ALSA output {device:?} is busy: {detail}. Playback stopped; no other output was selected."
                                        ));
                                    } else {
                                        explicit_pcm_plan_failure = requested_format;
                                    }
                                }
                                return Err(error.into_playback_error().into());
                            }
                        } else {
                            audio.play_segments(decoder, &segments)?;
                        }
                    }

                    #[cfg(feature = "gtk4")]
                    if pcm_admission.is_some() && !current_initial_pcm_intent(player, head, track) {
                        // Negotiation can block while Core accepts a new
                        // command. No audio bytes have been submitted yet.
                        audio.stop()?;
                        epoch = None;
                        return Ok(());
                    }
                    if let (Some(source), Some(wire)) = (source_format, audio.negotiated_format()) {
                        profile.processing_for(source, wire)?;
                    }
                    if !recovery && restored != 0 {
                        audio.seek(absolute)?;
                    }
                    if let Some(candidate) = cross_candidate {
                        if candidate.arm(&mut audio, seekable, metadata.as_ref()) {
                            cross_tail = Some(candidate);
                        }
                    }
                    #[cfg(feature = "gtk4")]
                    let changing_pcm_plan = pcm_admission.is_some();
                    #[cfg(not(feature = "gtk4"))]
                    let changing_pcm_plan = false;
                    #[cfg(all(feature = "gtk4", feature = "dsd"))]
                    let changing_dsd_fir = dsd_fir_admission.is_some();
                    #[cfg(not(all(feature = "gtk4", feature = "dsd")))]
                    let changing_dsd_fir = false;
                    #[cfg(feature = "gtk4")]
                    let replaygain_claimed = replaygain_admission.is_some();
                    #[cfg(not(feature = "gtk4"))]
                    let replaygain_claimed = false;
                    #[cfg(feature = "gtk4")]
                    let dither_claimed = dither_admission.is_some();
                    #[cfg(not(feature = "gtk4"))]
                    let dither_claimed = false;
                    let core_ready = || {
                        if changing_pcm_plan || replaygain_claimed || dither_claimed {
                            player.report_fresh_plan_ready(head.epoch, id, &track.key, rate, len)
                        } else {
                            player.report_ready(head.epoch, rate, len, seekable)
                        }
                    };

                    #[cfg(feature = "gtk4")]
                    let mut accept_pcm_and_dither = || -> io::Result<bool> {
                        use pending_replaygain::Completion;
                        let accept_pcm = || {
                            if let (Some(owner), Some(admission)) =
                                (&replaygain_control, replaygain_admission)
                            {
                                owner.accept(admission, core_ready)
                            } else if core_ready() {
                                Ok(Completion::Committed)
                            } else {
                                Ok(Completion::CoreChanged)
                            }
                        };
                        // Short Dither -> ReplayGain -> Core order. No device
                        // or route operation is permitted in these receipts.
                        let complete = if let (Some(owner), Some(admission)) =
                            (&dither_control, &dither_admission)
                        {
                            owner
                                .complete(admission, || {
                                    let complete = accept_pcm()?;
                                    Ok((complete == Completion::Committed, complete))
                                })?
                                .unwrap_or(Completion::Superseded)
                        } else {
                            accept_pcm()?
                        };
                        Ok(match complete {
                            Completion::Committed => true,
                            Completion::Superseded => {
                                reconsider_pcm_processing =
                                    Some((head.epoch, id, track.key.clone()));
                                false
                            }
                            Completion::CoreChanged => false,
                            Completion::BaselineFailure => unreachable!("not an open failure"),
                        })
                    };
                    // A fresh DSD conversion and native whole PCM are
                    // mutually exclusive; each may acknowledge Core once.
                    #[cfg(all(feature = "gtk4", feature = "dsd"))]
                    let ready = if let (Some(owner), Some(admission)) =
                        (&dsd_fir_control, dsd_fir_admission)
                    {
                        use pending_dsd_fir::Completion;
                        match owner.accept(admission, || {
                            player.report_fresh_plan_ready(head.epoch, id, &track.key, rate, len)
                        })? {
                            Completion::Committed => true,
                            Completion::Superseded => {
                                reconsider_dsd_fir = Some((head.epoch, id, track.key.clone()));
                                false
                            }
                            Completion::CoreChanged => false,
                        }
                    } else {
                        accept_pcm_and_dither()?
                    };
                    #[cfg(all(feature = "gtk4", not(feature = "dsd")))]
                    let ready = accept_pcm_and_dither()?;
                    #[cfg(not(feature = "gtk4"))]
                    let ready = core_ready();
                    if !ready {
                        if changing_pcm_plan
                            || changing_dsd_fir
                            || replaygain_claimed
                            || dither_claimed
                        {
                            // No saved policy can be consumed by a racing
                            // Pause, superseding Save or stale Core plan.
                            epoch = None;
                        }
                        audio.stop()?;
                        #[cfg(feature = "gtk4")]
                        if let Some(reply) = resume_reply.take() {
                            let _ = reply.send(Err(
                                "Playback changed before the bookmark could resume".into(),
                            ));
                        }
                        return Ok(());
                    }
                    #[cfg(feature = "gtk4")]
                    let admitted_this_turn = if let Some(admission) = pcm_admission.take() {
                        if let Some(owner) = &pcm_plan_control {
                            owner.accept(admission);
                        }
                        true
                    } else {
                        false
                    };
                    #[cfg(all(feature = "gtk4", feature = "dsd"))]
                    let accepted_dsd_fir = dsd_fir_admission.take().is_some();
                    #[cfg(feature = "gtk4")]
                    let accepted_replaygain = replaygain_admission
                        .take()
                        .is_some_and(pending_replaygain::Admission::pending);
                    #[cfg(feature = "gtk4")]
                    let accepted_dither = dither_admission
                        .take()
                        .is_some_and(|admission| admission.pending());
                    if let Some(format) = source_format {
                        player.report_decoded_source_with_bitrate(
                            head.epoch,
                            format,
                            source_codec,
                            source_file_kbps,
                        );
                        if let (Some(bookmark), Some((metadata, total))) =
                            (&mut bookmarks, &bookmark_input)
                        {
                            bookmark.begin(head.epoch, track, format, *total, Some(metadata));
                        }
                    }
                    if fresh_start
                        && !recovery
                        && !profile.profile().bit_perfect
                        && cross_tail.is_none()
                        && snapshot.playback_controls.repeat_ab.is_none()
                    {
                        overlap = pending_crossfade::Transition::arm(
                            &mut audio,
                            player,
                            head.epoch,
                            id,
                            track,
                            gain_settings,
                        );
                    }
                    if let Some((sequence, _)) = seek {
                        applied_seek = Some((head.epoch, sequence));
                    }
                    if restored != head.position_frames {
                        player.report_rebased_position(head.epoch, restored);
                    }
                    #[cfg(feature = "gtk4")]
                    if let Some(reply) = resume_reply.take() {
                        let _ = reply.send(Ok(()));
                    }
                    #[cfg(all(feature = "gtk4", feature = "dsd"))]
                    if accepted_dsd_fir {
                        // Reobserve Core before the first converted samples.
                        return Ok(());
                    }
                    #[cfg(feature = "gtk4")]
                    if admitted_this_turn || accepted_replaygain || accepted_dither {
                        // Observe newly accepted Core control before the
                        // first poll, which can start a backend worker.
                        return Ok(());
                    }
                } else {
                    return Ok(());
                }
            }
            if let Some(track) = &snapshot.playing {
                let wants_pause = head.status == PlaybackStatus::Paused;
                if wants_pause != paused {
                    if wants_pause {
                        audio.pause()?;
                        if let Some(bookmark) = &mut bookmarks {
                            bookmark.event(BookmarkEvent::Paused);
                        }
                    } else {
                        audio.resume()?;
                    }
                    paused = wants_pause;
                }
                if let Some((sequence, relative)) =
                    seek.filter(|(sequence, _)| applied_seek != Some((head.epoch, *sequence)))
                {
                    // An old EOF cannot consume the newly-seeked epoch. If
                    // its hardware handle was already released on drain,
                    // reopen the same A program at Core's accepted position.
                    if deferred_cross_end {
                        cross_tail = None;
                        deferred_cross_end = false;
                        recover_cross_seek = Some(head.epoch);
                        epoch = None;
                        return Ok(());
                    }
                    cross_tail = None;
                    if overlap.take().is_some() {
                        audio.cancel_uncommitted_pcm_crossfade();
                    }
                    overlap_receipt = None;
                    if repeat_pcm.take().is_some() {
                        audio.clear_pcm_repeat_ab();
                    }
                    repeat_receipt = None;
                    repeat_attempt = None;
                    audio.seek(
                        track
                            .key
                            .range
                            .start
                            .div_ceil(divisor)
                            .saturating_add(relative),
                    )?;
                    applied_seek = Some((head.epoch, sequence));
                    if let Some(format) = source_format {
                        player.report_decoded_source_with_bitrate(
                            head.epoch,
                            format,
                            source_codec,
                            source_file_kbps,
                        );
                    }
                    if let Some(bookmark) = &mut bookmarks {
                        bookmark.position(head.epoch, relative, divisor, true);
                    }
                    position = None;
                }
                let repeat_range = snapshot
                    .playback_controls
                    .repeat_ab
                    .filter(|range| range.epoch == head.epoch && range.b.is_some());
                if overlap.as_ref().is_some_and(|transition| {
                    repeat_range.is_some() || !transition.still_valid(player)
                }) || overlap_receipt.as_ref().is_some_and(|(_, receipt)| {
                    !player.allows_playback_boundary(receipt)
                }) {
                    audio.cancel_uncommitted_pcm_crossfade();
                    overlap = None;
                    overlap_receipt = None;
                }
                if let Some(transition) = overlap.as_ref().filter(|_| overlap_receipt.is_none()) {
                    boundary_token = boundary_token.wrapping_add(1);
                    overlap_receipt = player
                        .prepare_playback_boundary(
                            head.epoch,
                            boundary_token,
                            PlaybackBoundaryKind::Sequential { next: transition.next_entry() },
                        )
                        .map(|receipt| (boundary_token, receipt));
                }

                if repeat_pcm.is_some_and(|armed| {
                    repeat_range.is_none_or(|range| {
                        armed.epoch != head.epoch
                            || Some(armed.entry) != head.entry
                            || track.key.range.start.checked_add(range.a) != Some(armed.start)
                            || range.b.and_then(|b| track.key.range.start.checked_add(b))
                                != Some(armed.end)
                    }) || repeat_receipt.as_ref().is_some_and(|(_, receipt)| {
                        !player.allows_playback_boundary(receipt)
                    })
                }) {
                    audio.clear_pcm_repeat_ab();
                    repeat_pcm = None;
                    repeat_receipt = None;
                }
                if repeat_range.is_none() {
                    repeat_attempt = None;
                }
                if let Some(prefetch) = &repeat_prefetch {
                    let candidate = prefetch.candidate;
                    let expected = repeat_range
                        .filter(|range| {
                            candidate.epoch == head.epoch
                                && Some(candidate.entry) == head.entry
                                && track.key.range.start.checked_add(range.a) == Some(candidate.start)
                                && range.b.and_then(|b| track.key.range.start.checked_add(b))
                                    == Some(candidate.end)
                        })
                        .filter(|_| {
                            repeat_receipt.as_ref().is_some_and(|(_, receipt)| {
                                player.allows_playback_boundary(receipt)
                            })
                        })
                        .map(|_| (candidate, track));
                    if let Some(result) = prefetch.poll_install(&mut audio, expected) {
                        repeat_prefetch = None;
                        if matches!(result, Ok(true)) {
                            repeat_pcm = Some(candidate);
                        } else {
                            repeat_receipt = None;
                        }
                    }
                }
                if let (Some(range), Some(entry), Some((metadata, _))) =
                    (repeat_range, head.entry, &bookmark_input)
                {
                    if repeat_pcm.is_none()
                        && repeat_prefetch.is_none()
                        && repeat_attempt != Some((range, applied_seek))
                        && !profile.profile().bit_perfect
                        && cross_tail.is_none()
                        && overlap.is_none()
                        && divisor == 1
                        && head.status == PlaybackStatus::Playing
                    {
                        boundary_token = boundary_token.wrapping_add(1);
                        if let Some(receipt) = player.prepare_playback_boundary(
                            head.epoch,
                            boundary_token,
                            PlaybackBoundaryKind::RepeatAb,
                        ) {
                            repeat_attempt = Some((range, applied_seek));
                            if let Ok(Some(prefetch)) = pending_pcm_loop::Prefetch::start(
                                head.epoch,
                                entry,
                                track,
                                metadata,
                                range.a,
                                range.b.unwrap_or(range.a),
                            ) {
                                repeat_prefetch = Some(prefetch);
                                repeat_receipt = Some((boundary_token, receipt));
                            }
                        }
                    }
                }

                #[cfg(feature = "gtk4")]
                if let (Some(control), Some(entry)) = (&replaygain_control, head.entry) {
                    if cross_tail.is_none() && overlap.is_none() {
                        if let Some(applied) =
                            control.apply_live(&mut audio, entry, &track.tags, snapshot.shuffle)?
                        {
                            replaygain = applied;
                        }
                    }
                }
                let heard_wraps_before = audio.repeat_ab_wrap_count();
                let current = audio.poll_with_pcm_boundaries(
                    |_, candidate| cross_tail.as_ref().is_some_and(|tail| tail.allows(player, candidate)),
                    |boundary| match boundary {
                        PcmBoundaryKind::RepeatAb { start, end } => repeat_pcm
                            .is_some_and(|armed| armed.start == start && armed.end == end)
                            && repeat_receipt.as_ref().is_some_and(|(_, receipt)| {
                                player.allows_playback_boundary(receipt)
                            }),
                        PcmBoundaryKind::Crossfade { next } => overlap.as_ref()
                            .is_some_and(|transition| transition.next_entry() == next)
                            && overlap_receipt.as_ref().is_some_and(|(_, receipt)| {
                                player.allows_playback_boundary(receipt)
                            }),
                    },
                )?;
                if audio.repeat_ab_wrap_count() > heard_wraps_before {
                    if let Some((marker, receipt)) = repeat_receipt.take() {
                        if player.commit_playback_boundary(&receipt, marker).is_some() {
                            // Retain the sink and decoder. Re-observe authority in
                            // Core before letting another producer-side wrap through.
                            boundary_token = boundary_token.wrapping_add(1);
                            repeat_receipt = player
                                .prepare_playback_boundary(
                                    head.epoch,
                                    boundary_token,
                                    PlaybackBoundaryKind::RepeatAb,
                                )
                                .map(|receipt| (boundary_token, receipt));
                        }
                    }
                    if repeat_receipt.is_none() {
                        audio.clear_pcm_repeat_ab();
                        repeat_pcm = None;
                    }
                    position = None;
                }
                let audible_crossfade = if let Some(next) = audio.pcm_crossfade_started() {
                    let committed = overlap
                        .take()
                        .filter(|transition| transition.next_entry() == next)
                        .zip(overlap_receipt.take())
                        .and_then(|(transition, (marker, receipt))| {
                            player.commit_playback_boundary(&receipt, marker)
                                .map(|accepted| (accepted, transition.source))
                        });
                    audio.acknowledge_pcm_crossfade(next);
                    let Some((accepted, source)) = committed else {
                        // A user-controlled seek/selection raced the already-heard
                        // marker. Never let an obsolete successor take over Core.
                        audio.stop()?;
                        epoch = None;
                        return Ok(());
                    };
                    if let Some(bookmark) = &mut bookmarks {
                        bookmark.event(BookmarkEvent::Ended);
                    }
                    source_format = Some(source.format);
                    source_codec = source.codec;
                    source_file_kbps = source.file_kbps;
                    bookmark_input = Some((source.metadata, source.total));
                    Some(accepted.epoch)
                } else {
                    None
                };
                #[cfg(feature = "gtk4")]
                if current.status == ddb_audio::PlaybackStatus::Playing
                    && !current.ended
                    && current.entry == head.entry
                    && epoch == Some(head.epoch)
                {
                    dsp_runtime = current.entry.map(|entry| crate::dsp_live::Runtime {
                        epoch: head.epoch,
                        entry,
                        applied_seek: applied_seek
                            .filter(|(seek_epoch, _)| *seek_epoch == head.epoch)
                            .map(|(_, sequence)| sequence),
                    });
                }
                if !current.ended && (current.entry.is_none() || current.entry == head.entry) {
                    signal.observe(
                        player,
                        Observation::from_audio(head.epoch, source_format, &audio),
                    );
                }
                if current.volume_writable && gain != Some(head.linear_gain.to_bits()) {
                    audio.set_gain(head.linear_gain)?;
                    gain = Some(head.linear_gain.to_bits());
                } else if current.volume_writable != head.volume_writable {
                    player.update_playhead(head.epoch, |h| {
                        h.volume_writable = current.volume_writable
                    });
                }
                if current.entry != head.entry && current.entry.is_some() {
                    // The sink has crossed a boundary without reopening the decoder.
                    // Keep its queued PCM only while core still chooses that same row.
                    let mut expected = audible_crossfade.unwrap_or(head.epoch);
                    for _ in 0..128 {
                        let before = player.snapshot();
                        if before.playhead.epoch != expected {
                            audio.stop()?;
                            break;
                        }
                        if before.playhead.entry == current.entry {
                            if let Some(track) = &before.playing {
                                epoch = Some(expected);
                                player.report_ready(
                                    expected,
                                    current.rate_hz,
                                    if audible_crossfade.is_some() {
                                        current.length_frames
                                    } else {
                                        track.key.range.end.map(|n| {
                                            n.div_ceil(divisor)
                                                - track.key.range.start.div_ceil(divisor)
                                        })
                                    },
                                    head.seekable,
                                );
                                if let Some(format) = source_format {
                                    player.report_decoded_source_with_bitrate(
                                        expected,
                                        format,
                                        source_codec,
                                        source_file_kbps,
                                    );
                                    if let (Some(bookmark), Some((metadata, total))) =
                                        (&mut bookmarks, &bookmark_input)
                                    {
                                        bookmark.begin(
                                            expected,
                                            track,
                                            format,
                                            *total,
                                            Some(metadata),
                                        );
                                    }
                                }
                                signal.observe(
                                    player,
                                    Observation::from_audio(expected, source_format, &audio),
                                );
                                let relative = current
                                    .absolute_frames
                                    .saturating_sub(track.key.range.start.div_ceil(divisor));
                                player.report_position(expected, relative);
                                position = Some(relative);
                                if let Some(bookmark) = &mut bookmarks {
                                    bookmark.position(expected, relative, divisor, false);
                                    if current.ended {
                                        bookmark.event(BookmarkEvent::Ended);
                                    }
                                }
                                if current.ended && player.report_ended(expected) {
                                    natural_epoch = Some(player.snapshot().playhead.epoch);
                                } else if let Some(entry) = current
                                    .entry
                                    .filter(|_| audible_crossfade.is_some() && !current.ended)
                                {
                                    let gain = replaygain
                                        .for_plan(before.shuffle, audio.configured_pcm_limiter());
                                    overlap = pending_crossfade::Transition::arm(
                                        &mut audio,
                                        player,
                                        expected,
                                        entry,
                                        track,
                                        gain,
                                    );
                                }
                            }
                            break;
                        }
                        let planned = before
                            .playhead
                            .entry
                            .and_then(|entry| player.continuous_next(entry))
                            .map(|row| row.id);
                        if let Some(bookmark) = &mut bookmarks {
                            bookmark.event(BookmarkEvent::Ended);
                        }
                        if !player.report_ended(expected) {
                            audio.stop()?;
                            break;
                        }
                        let after = player.snapshot().playhead;
                        if after.entry != planned
                            || planned.is_none()
                            || after.epoch != expected.wrapping_add(1)
                        {
                            audio.stop()?;
                            natural_epoch = Some(after.epoch);
                            break;
                        }
                        expected = after.epoch;
                    }
                } else if current.ended {
                    if let Some(bookmark) = &mut bookmarks {
                        bookmark.event(BookmarkEvent::Ended);
                    }
                    let drained = audio.outgoing_pcm_tail_drained(current.epoch);
                    if let Some(tail) = &cross_tail {
                        deferred_cross_end = true;
                        match tail.complete(player) {
                            CrossFileCueCompletion::Natural { epoch } => {
                                natural_epoch = Some(epoch);
                                // Successful delivery of the logical A
                                // program is not evidence that its optional
                                // tail was admitted or actually drained.
                                let tail = cross_tail.take();
                                consumed_cross_tail =
                                    tail.filter(|_| drained).map(|tail| tail.consumed(epoch));
                            }
                            CrossFileCueCompletion::Other { .. } => {
                                cross_tail = None;
                                natural_epoch = None;
                            }
                            CrossFileCueCompletion::Paused | CrossFileCueCompletion::Stale => {
                                // Never report the stale EOF as ordinary.
                                // Resume or a same-epoch Seek may arrive next.
                            }
                        }
                    } else if player.report_ended(head.epoch) {
                        let after = player.snapshot().playhead;
                        overlap = None;
                        overlap_receipt = None;
                        natural_epoch = Some(after.epoch);
                    }
                } else {
                    let relative = current
                        .absolute_frames
                        .saturating_sub(track.key.range.start.div_ceil(divisor));
                    let safe_position = repeat_pcm.is_none()
                        || repeat_range
                            .and_then(|range| range.b)
                            .is_none_or(|end| relative < end);
                    if safe_position && position != Some(relative) {
                        position = Some(relative);
                        player.report_position(head.epoch, relative);
                        if let Some(bookmark) = &mut bookmarks {
                            bookmark.position(head.epoch, relative, divisor, false);
                        }
                    }
                }
            }
            Ok(())
        })();
        #[cfg(feature = "gtk4")]
        let route_cycle_clean = result.is_ok();
        #[cfg(feature = "gtk4")]
        if result.is_err() {
            dsp_runtime = None;
        }
        if let Err(error) = result {
            #[cfg(all(feature = "gtk4", feature = "dsd"))]
            if let (Some(owner), Some(admission)) = (&dsd_fir_control, dsd_fir_admission.take()) {
                use pending_dsd_fir::Completion;
                // A pre-ready FIR failure is distinct from an ordinary media
                // failure: nothing has been submitted to the sink, and an
                // obsolete attempt must not consume a row or the queue.
                let _ = audio.stop();
                epoch = None;
                if let (Some(entry), Some(track)) = (head.entry, snapshot.playing.as_ref()) {
                    match report_dsd_fir_failure(owner, admission, player, head, track, &error) {
                        Ok(Completion::Committed) => {
                            // Core acknowledged Stop (including for an immediate
                            // same-occurrence Play before our next snapshot).
                            last_core_plan = Some((head.epoch, None));
                        }
                        Ok(Completion::Superseded) => {
                            // This occurrence was never acknowledged ready.
                            // Reconsider only the exact pristine start, not a
                            // replacement, paused program, or seek.
                            reconsider_dsd_fir = Some((head.epoch, entry, track.key.clone()));
                        }
                        Ok(Completion::CoreChanged) => (),
                        Err(error) => {
                            eprintln!(
                                "deadbeef-ng: could not finish the deferred DSD FIR plan: {error}"
                            );
                        }
                    }
                }
                owner.discard(admission);
                continue;
            }
            #[cfg(feature = "gtk4")]
            if let (true, Some(entry), Some(track)) = (
                replaygain_admission.is_some() || dither_admission.is_some(),
                head.entry,
                snapshot.playing.as_ref(),
            ) {
                use pending_replaygain::Completion;
                let dither_pending = dither_admission
                    .as_ref()
                    .is_some_and(pending_dither::Admission::pending);
                let reason = selected_alsa_busy.clone().unwrap_or_else(|| {
                    format!(
                        "The next PCM plan could not start: {error}. Playback stopped without advancing the queue."
                    )
                });
                let fail = || player.report_fresh_plan_error(head.epoch, entry, &track.key, reason);
                let fail_pcm = || {
                    if let (Some(owner), Some(admission)) =
                        (&replaygain_control, replaygain_admission)
                    {
                        owner.reject(admission, dither_pending, fail)
                    } else if !dither_pending {
                        Ok(Completion::BaselineFailure)
                    } else if fail() {
                        Ok(Completion::Committed)
                    } else {
                        Ok(Completion::CoreChanged)
                    }
                };
                // Even on open failure, an obsolete processing proposal cannot
                // terminally stop or advance a newer Core intent. The failed
                // operation never admits the previously staged dither mode.
                let decision =
                    if let (Some(owner), Some(admission)) = (&dither_control, &dither_admission) {
                        owner
                            .complete(admission, || Ok((false, fail_pcm()?)))
                            .map(|state| state.unwrap_or(Completion::Superseded))
                    } else {
                        fail_pcm()
                    };
                let handled = match decision {
                    Ok(Completion::BaselineFailure) => false,
                    Ok(Completion::Committed) => {
                        last_core_plan = Some((head.epoch, None));
                        true
                    }
                    Ok(Completion::Superseded) => {
                        reconsider_pcm_processing = Some((head.epoch, entry, track.key.clone()));
                        true
                    }
                    Ok(Completion::CoreChanged) => true,
                    Err(error) => {
                        eprintln!(
                            "deadbeef-ng: could not finish the saved PCM processing plan: {error}"
                        );
                        true
                    }
                };
                if handled {
                    // No plan audio has been submitted; release outside locks.
                    let _ = audio.stop();
                    epoch = None;
                    if let (Some(owner), Some(uncommitted)) =
                        (&mut pcm_plan_control, pcm_admission.take())
                    {
                        if let Err(error) = owner.rollback(&mut audio, uncommitted) {
                            eprintln!("deadbeef-ng: PCM plan rollback failed: {error}");
                        }
                    }
                    if let (Some(owner), Some(admission)) =
                        (&replaygain_control, replaygain_admission.take())
                    {
                        owner.discard(admission);
                    }
                    if let Some(admission) = dither_admission.take() {
                        if let Err(error) = admission.rollback(&mut audio) {
                            eprintln!("deadbeef-ng: dither rollback failed: {error}");
                        }
                    }
                    continue;
                }
            }
            #[cfg(feature = "gtk4")]
            if let Some(reply) = resume_reply.take() {
                let _ = reply.send(Err(error.to_string()));
            }
            if let Some(bookmark) = &mut bookmarks {
                bookmark.event(BookmarkEvent::Failed);
            }
            let forced_dsd = signal.mode != DsdMode::Auto
                && source_format.is_some_and(|fmt| fmt.encoding == Encoding::DsdMsb);
            let aliased_output_failed = signal.alsa_alias
                && matches!(
                    error.downcast_ref::<ddb_audio::PlaybackError>(),
                    Some(ddb_audio::PlaybackError::Output(_))
                );
            if forced_dsd
                || aliased_output_failed
                || selected_alsa_busy.is_some()
                || explicit_pcm_plan_failure
            {
                signal.observe(
                    player,
                    Observation {
                        epoch: head.epoch,
                        source: source_format,
                        // Playback may have released the session after this error. The
                        // previous snapshot records its accepted, not requested, carrier.
                        wire: audio.negotiated_format().or(head.wire_format),
                        output: audio.last_output_failure_diagnostics(),
                        dsp: None,
                        alsa_route: None,
                        pcm_backend: None,
                    },
                );
            }
            let _ = audio.stop();
            let terminal_alsa_busy = selected_alsa_busy.is_some();
            let reason = if let Some(reason) = selected_alsa_busy {
                reason
            } else if explicit_pcm_plan_failure {
                format!("The selected output could not open the saved PCM format: {error}. Playback stopped; no other output was selected.")
            } else if forced_dsd {
                let mode = if signal.mode == DsdMode::Native {
                    "Native DSD"
                } else {
                    "DoP"
                };
                format!("{mode} failed on the selected output: {error}. PCM fallback is disabled for this mode.")
            } else {
                error.to_string()
            };
            let reported = if terminal_alsa_busy
                || explicit_pcm_plan_failure
                || forced_dsd
                || aliased_output_failed
                || cross_error_is_terminal
                || profile.profile().bit_perfect
            {
                player.report_terminal_error(head.epoch, reason.clone())
            } else {
                player.report_error(head.epoch, reason.clone())
            };
            if reported && headless {
                eprintln!("deadbeef-ng: playback failed: {reason}");
            }
        }
        #[cfg(feature = "gtk4")]
        if let (Some(owner), Some(uncommitted)) = (&mut pcm_plan_control, pcm_admission) {
            if let Err(error) = owner.rollback(&mut audio, uncommitted) {
                eprintln!("deadbeef-ng: PCM plan rollback failed: {error}");
            }
        }
        #[cfg(all(feature = "gtk4", feature = "dsd"))]
        if let (Some(owner), Some(admission)) = (&dsd_fir_control, dsd_fir_admission) {
            owner.discard(admission);
        }
        #[cfg(feature = "gtk4")]
        if let (Some(owner), Some(admission)) = (&replaygain_control, replaygain_admission) {
            owner.discard(admission);
        }
        #[cfg(feature = "gtk4")]
        if let Some(admission) = dither_admission {
            if let Err(error) = admission.rollback(&mut audio) {
                eprintln!("deadbeef-ng: dither rollback failed: {error}");
            }
        }
        // Stage only after authoritative Pause/Seek/Stop and this poll. The
        // next loop services any newly accepted control before decoding again.
        #[cfg(feature = "gtk4")]
        if let Some(dsp) = &mut dsp_live {
            dsp.pulse(player, &mut audio, dsp_runtime);
        }
        #[cfg(feature = "gtk4")]
        if let Some(visual) = &mut visual {
            visual.pulse(&mut audio, head.status == PlaybackStatus::Playing);
        }
        if let Some(bookmark) = &mut bookmarks {
            #[cfg(feature = "gtk4")]
            if let Some((request, reply)) =
                bookmark_requests.as_ref().and_then(|rx| rx.try_recv().ok())
            {
                match request {
                    BookmarkRequest::Set {
                        entry,
                        epoch: requested_epoch,
                        key,
                    } => {
                        let now = player.snapshot();
                        let valid = now.playhead.entry == Some(entry)
                            && now.playhead.epoch == requested_epoch
                            && Some(requested_epoch) == epoch
                            && position.is_some()
                            && now.playing.as_ref().is_some_and(|track| track.key == key);
                        let change = if valid {
                            bookmark.set_manual(
                                requested_epoch,
                                &key,
                                position.unwrap_or_default(),
                                divisor,
                            )
                        } else {
                            Err(io::Error::other(
                                "Play or pause the exact selected track before bookmarking",
                            ))
                        };
                        bookmark.reply_after_mutation(reply, change);
                    }
                    BookmarkRequest::Clear { entry, key } => {
                        let now = player.snapshot();
                        let found = now
                            .tabs
                            .iter()
                            .flat_map(|tab| tab.entries.iter())
                            .any(|row| row.id == entry && row.track.key == key);
                        let change = if found {
                            bookmark.clear(&key)
                        } else {
                            Err(io::Error::new(
                                io::ErrorKind::NotFound,
                                "The playlist entry changed",
                            ))
                        };
                        bookmark.reply_after_mutation(reply, change);
                    }
                    BookmarkRequest::Resume { entry, key, source } => {
                        let now = player.snapshot();
                        let result = now
                            .tabs
                            .iter()
                            .flat_map(|tab| tab.entries.iter())
                            .find(|row| row.id == entry && row.track.key == key)
                            .ok_or_else(|| {
                                io::Error::new(
                                    io::ErrorKind::NotFound,
                                    "The playlist entry changed",
                                )
                            })
                            .and_then(|row| bookmark.resume_point(&row.track, &source))
                            .and_then(|native| {
                                player
                                    .play_entry_matching(entry, &key)
                                    .map(|epoch| (epoch, native))
                            });
                        match result {
                            Ok((epoch, native_position)) => {
                                requested_resume = Some(BookmarkResume {
                                    epoch,
                                    native_position,
                                    source,
                                    reply,
                                });
                            }
                            Err(error) => {
                                let _ = reply.send(Err(error.to_string()));
                            }
                        }
                    }
                }
            }
            bookmark.pulse();
        }
        #[cfg(feature = "gtk4")]
        if let Some(routes) = &route_worker {
            if !route_cycle_clean {
                routes.reject_pending("The preceding audio operation failed; stop playback and apply the output again.");
            } else if cross_tail.is_some()
                || overlap.is_some()
                || repeat_pcm.is_some()
                || repeat_prefetch.is_some()
                || consumed_cross_tail.is_some()
                || recover_cross_seek.is_some()
                || requested_resume.is_some()
            {
                routes.reject_pending(
                    "Stop playback before applying an output; a transport plan is still pending.",
                );
            } else {
                routes.pulse(
                    player,
                    route::Running {
                        audio: &mut audio,
                        source_metadata: bookmark_input.as_ref().map(|(metadata, _)| metadata),
                        signal: &mut signal,
                        profile: &mut profile,
                        replaygain: &mut replaygain,
                        replaygain_control: &mut replaygain_control,
                        dither_control: &mut dither_control,
                        graphic_eq: &mut graphic_eq,
                        global_eq: &mut global_eq,
                        pcm_error: &mut pcm_policy_error,
                        dsp_error: &mut dsp_error,
                        legacy_width: &mut next_pcm_widening,
                        pcm_control: &mut pcm_plan_control,
                        #[cfg(feature = "dsd")]
                        fir_setting: &mut dsd_pcm_fir,
                        #[cfg(feature = "dsd")]
                        fir_control: &mut dsd_fir_control,
                        abx: &mut abx,
                        dsp: &mut dsp_live,
                    },
                );
            }
        }
        match player.snapshot().playhead.status {
            PlaybackStatus::Stopped => {
                let _ = playback_events.recv_timeout(Duration::from_millis(100));
                while playback_events.try_recv().is_ok() {}
            }
            PlaybackStatus::Paused => {
                let _ = playback_events.recv_timeout(Duration::from_millis(50));
                while playback_events.try_recv().is_ok() {}
            }
            PlaybackStatus::Playing | PlaybackStatus::Buffering => {
                thread::sleep(audio.producer_service_interval());
            }
        }
    }
    #[cfg(feature = "gtk4")]
    drop(abx);
    let _ = audio.stop();
    if let Some(bookmark) = bookmarks {
        bookmark.shutdown();
    }
}

fn presentation_bookmark(native: u64, start: u64, divisor: u64, len: Option<u64>) -> u64 {
    let mapped = start
        .saturating_add(native)
        .div_ceil(divisor)
        .saturating_sub(start.div_ceil(divisor));
    len.map_or(mapped, |len| mapped.min(len.saturating_sub(1)))
}

#[cfg(feature = "gtk4")]
pub(crate) fn open_bookmark_source(track: &Track) -> io::Result<BookmarkSource> {
    // A bookmark must never open HTTP, archive members, or a synthetic
    // path. The same regular descriptor is handed to playback on Resume.
    let path = ddb_vfs::local_path(&track.key.uri)?;
    if !path.is_absolute() {
        return Err(io::Error::other(
            "Bookmarks require a local absolute media path",
        ));
    }
    let ObservedDecoder {
        decoder,
        seekable,
        metadata,
        codec,
        file_kbps,
    } = open_observed(track, true, true)?;
    let metadata = metadata.filter(|_| seekable).ok_or_else(|| {
        io::Error::other("This decoder cannot verify an exact local bookmark source")
    })?;
    Ok(BookmarkSource {
        decoder,
        metadata,
        codec,
        file_kbps,
    })
}

fn resume_frame(position: u64, old_rate: u32, new_rate: u32, length: Option<u64>) -> u64 {
    let mapped = rescale_frames(position, old_rate, new_rate);
    length.map_or(mapped, |len| mapped.min(len.saturating_sub(1)))
}

pub fn rescale_frames(position: u64, old_rate: u32, new_rate: u32) -> u64 {
    if old_rate == 0 || new_rate == 0 || old_rate == new_rate {
        position
    } else {
        u64::try_from(u128::from(position) * u128::from(new_rate) / u128::from(old_rate))
            .unwrap_or(u64::MAX)
    }
}

pub fn probe(uri: &str) -> io::Result<ddb_core::ProbedSource> {
    probe_track(&ddb_playlist::uri_track(uri))
}

fn probe_track(track: &Track) -> io::Result<ddb_core::ProbedSource> {
    if track.key.range == ddb_plugin_api::TrackRange::default() && track.key.stream.is_none() {
        if let Ok(mut source) = ddb_vfs::open_local_or_zip(&track.key.uri) {
            if let Ok(Some(info)) = ddb_decoders::inspect_pcm_headers(source.as_mut(), None) {
                if info.total_frames.is_some() {
                    return Ok(ddb_core::ProbedSource {
                        sample_rate: info.format.rate,
                        total_frames: info.total_frames,
                    });
                }
            }
        }
    }
    let (decoder, _) = open(track)?;
    Ok(ddb_core::ProbedSource {
        sample_rate: decoder.format().rate,
        total_frames: decoder.total_frames(),
    })
}

pub(crate) fn open(track: &Track) -> io::Result<(Box<dyn Decoder>, bool)> {
    open_with_metadata(track, false).map(|(decoder, seekable, _)| (decoder, seekable))
}

type OpenedDecoder = (Box<dyn Decoder>, bool, Option<Metadata>);

pub(crate) fn open_with_metadata(track: &Track, local_identity: bool) -> io::Result<OpenedDecoder> {
    open_observed(track, local_identity, false)
        .map(|opened| (opened.decoder, opened.seekable, opened.metadata))
}

struct ObservedDecoder {
    decoder: Box<dyn Decoder>,
    seekable: bool,
    metadata: Option<Metadata>,
    codec: Option<SourceCodec>,
    file_kbps: Option<u32>,
}

#[cfg(any(feature = "dsd", feature = "ffmpeg-extra"))]
impl ObservedDecoder {
    fn unreported(decoder: Box<dyn Decoder>, seekable: bool, metadata: Option<Metadata>) -> Self {
        Self {
            decoder,
            seekable,
            metadata,
            codec: None,
            file_kbps: None,
        }
    }
}

// The playlist already stores a u32 stream key. Reserve the tagged
// namespace for a user-selected whole-file FFmpeg stream so that native
// demux IDs, SACD areas and chapter serials retain their original meaning.
#[cfg(feature = "ffmpeg-extra")]
const FFMPEG_SELECTED_STREAM: u32 = 1 << 31;

#[cfg(feature = "ffmpeg-extra")]
fn explicit_ffmpeg_stream(track: &Track) -> Option<u32> {
    (track.cue.is_none() && track.key.range == ddb_plugin_api::TrackRange::default())
        .then_some(track.key.stream)
        .flatten()
        .filter(|stream| stream & FFMPEG_SELECTED_STREAM != 0)
        .map(|stream| stream & !FFMPEG_SELECTED_STREAM)
}

#[cfg(all(feature = "gtk4", feature = "ffmpeg-extra"))]
pub(crate) fn audio_streams(
    target: &ddb_gtk4::files::TrackActionTarget,
) -> io::Result<Vec<ddb_gtk4::files::AudioStreamChoice>> {
    if target.key.range != ddb_plugin_api::TrackRange::default() {
        return Err(io::Error::other(
            "Audio stream selection is unavailable for chapter or CUE rows.",
        ));
    }
    let path = ddb_vfs::local_path(&target.key.uri)?;
    if !path.is_absolute() || !path.is_file() {
        return Err(io::Error::other(
            "Audio stream selection requires a regular local file.",
        ));
    }
    if path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ["dsf", "dff", "iso"]
                .iter()
                .any(|name| ext.eq_ignore_ascii_case(name))
        })
    {
        return Err(io::Error::other(
            "Native DSD uses the existing DSD track selection.",
        ));
    }
    #[cfg(feature = "dsd")]
    {
        let mut source = std::fs::File::open(&path)?;
        let mut prefix = [0; 4096];
        let len = std::io::Read::read(&mut source, &mut prefix)?;
        if ddb_dsd::DsdFactory.probe(&prefix[..len], Some(&target.key.uri)) > 0 {
            return Err(io::Error::other(
                "Native DSD uses the existing DSD track selection.",
            ));
        }
    }
    Ok(ddb_decoders::ffmpeg_extra::audio_streams(&path)?
        .into_iter()
        .filter(|stream| stream.index < FFMPEG_SELECTED_STREAM)
        .map(|stream| ddb_gtk4::files::AudioStreamChoice {
            index: stream.index,
            codec: stream.source_codec,
            format: stream.format,
            selected: target.key.stream == Some(FFMPEG_SELECTED_STREAM | stream.index),
        })
        .collect())
}

#[cfg(all(feature = "gtk4", not(feature = "ffmpeg-extra")))]
pub(crate) fn audio_streams(
    _target: &ddb_gtk4::files::TrackActionTarget,
) -> io::Result<Vec<ddb_gtk4::files::AudioStreamChoice>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Audio stream selection requires FFmpeg support.",
    ))
}

#[cfg(all(feature = "gtk4", feature = "ffmpeg-extra"))]
pub(crate) fn select_audio_stream(
    player: &Player,
    target: &ddb_gtk4::files::TrackActionTarget,
    index: u32,
) -> io::Result<()> {
    let stream = audio_streams(target)?
        .into_iter()
        .find(|stream| stream.index == index)
        .ok_or_else(|| io::Error::other("That audio stream is no longer present."))?;
    player.set_entry_stream(
        target.entry,
        &target.key,
        FFMPEG_SELECTED_STREAM | index,
        Some(stream.format.rate),
    )
}

#[cfg(all(feature = "gtk4", not(feature = "ffmpeg-extra")))]
pub(crate) fn select_audio_stream(
    _player: &Player,
    _target: &ddb_gtk4::files::TrackActionTarget,
    _index: u32,
) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Audio stream selection requires FFmpeg support.",
    ))
}

#[cfg(feature = "ffmpeg-extra")]
fn observe_ffmpeg(decoder: Box<dyn Decoder>) -> ObservedDecoder {
    ObservedDecoder {
        codec: decoder.source_codec(),
        decoder,
        seekable: true,
        // A path opened by the child process does not certify the
        // filesystem identity of the source descriptor we inspected.
        metadata: None,
        file_kbps: None,
    }
}

fn requires_local_start_source(track: &Track, bookmarks: bool, pinned_transition: bool) -> bool {
    // The coordinator also handles optional local bookmarks in a regular GTK
    // session. It must not make a whole HTTP(S) source ineligible for play.
    // Explicit bookmark/inspection operations and pinned transitions stay local.
    let whole_web_media = track.cue.is_none()
        && track.key.stream.is_none()
        && track.key.range == ddb_plugin_api::TrackRange::default()
        && track.key.uri.split_once("://").is_some_and(|(scheme, _)| {
            scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
        });
    pinned_transition || (bookmarks && !whole_web_media)
}

fn open_observed(
    track: &Track,
    local_identity: bool,
    measure_file_rate: bool,
) -> io::Result<ObservedDecoder> {
    open_observed_with(
        track,
        local_identity,
        measure_file_rate,
        crate::network::open,
    )
}

fn open_observed_with(
    track: &Track,
    local_identity: bool,
    measure_file_rate: bool,
    open_ordinary: impl FnOnce(&str) -> io::Result<Box<dyn Media>>,
) -> io::Result<ObservedDecoder> {
    let path = &track.key.uri;
    let may_read_local_rate = measure_file_rate
        && track.key.stream.is_none_or(|stream| stream == 0)
        && ddb_vfs::local_path(path).is_ok_and(|path| path.is_absolute());
    let (mut source, metadata): (Box<dyn Media>, Option<Metadata>) =
        if local_identity || may_read_local_rate {
            match ddb_vfs::open_local_with_metadata(path) {
                Ok((media, descriptor)) => (media, Some(descriptor)),
                Err(error) if local_identity => return Err(error),
                Err(_) => (open_ordinary(path)?, None),
            }
        } else {
            (open_ordinary(path)?, None)
        };
    let file_kbps = may_read_local_rate
        .then(|| {
            let descriptor = metadata.as_ref()?;
            let info = ddb_decoders::inspect_native_flac_source(source.as_mut())
                .ok()
                .flatten()?;
            crate::source_info::average_file_kbps(
                descriptor.len(),
                info.total_frames?,
                info.format.rate,
            )
        })
        .flatten();
    let seekable = source.is_seekable();
    if seekable
        && track.cue.is_none()
        && track.key.range != ddb_plugin_api::TrackRange::default()
        && ddb_decoders::ogg_opus_serial(source.as_mut())?.is_some()
    {
        let decoder =
            ddb_decoders::open_verified_opus_chapter(source, track.key.stream, track.key.range)?;
        return Ok(ObservedDecoder {
            decoder,
            seekable,
            metadata,
            codec: Some(SourceCodec::Opus),
            file_kbps: None,
        });
    }
    #[cfg(feature = "dsd")]
    if seekable
        && track
            .key
            .uri
            .rsplit('.')
            .next()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("iso"))
    {
        return ddb_dsd::SacdFactory
            .open(source, track.key.stream)
            .map(|decoder| ObservedDecoder::unreported(decoder, true, metadata));
    }
    #[cfg(feature = "dsd")]
    let source = {
        let mut source = source;
        if seekable {
            let mut prefix = [0; 4096];
            let size = source.read(&mut prefix)?;
            source.seek(io::SeekFrom::Start(0))?;
            if ddb_dsd::DsdFactory.probe(&prefix[..size], Some(&track.key.uri)) > 0 {
                return ddb_dsd::DsdFactory
                    .open(source, track.key.stream)
                    .map(|decoder| ObservedDecoder::unreported(decoder, true, metadata));
            }
        }
        source
    };
    #[cfg(feature = "ffmpeg-extra")]
    if let Some(stream) = explicit_ffmpeg_stream(track) {
        let path = ddb_vfs::local_path(&track.key.uri)?;
        if !seekable || !path.is_absolute() {
            return Err(io::Error::other(
                "The selected audio stream requires its local file.",
            ));
        }
        return ddb_decoders::ffmpeg_extra::open_local(&path, Some(stream)).map(observe_ffmpeg);
    }
    let decoded = ddb_decoders::PcmFactory
        .open_with_source_codec(source, track.key.stream)
        .map(|opened| ObservedDecoder {
            decoder: opened.decoder,
            seekable,
            metadata,
            file_kbps: file_kbps
                .filter(|_| opened.source_codec == Some(ddb_decoders::PcmSourceCodec::Flac)),
            codec: opened.source_codec,
        });
    #[cfg(feature = "ffmpeg-extra")]
    let decoded = decoded.or_else(|error| {
        let Ok(path) = ddb_vfs::local_path(&track.key.uri) else {
            return Err(error);
        };
        if !seekable || !path.is_absolute() || !ddb_decoders::ffmpeg_extra::available() {
            return Err(error);
        }
        if track.cue.is_none() && crate::chapters::opus_path(&path) {
            if track.key.range != ddb_plugin_api::TrackRange::default() {
                if let Some(serial) = track.key.stream {
                    return ddb_decoders::ffmpeg_extra::open_local_opus_chapter(
                        &path,
                        serial,
                        track.key.range,
                    )
                    .map(observe_ffmpeg);
                }
            } else if let Ok(decoder) =
                ddb_decoders::ffmpeg_extra::open_local_opus(&path, track.key.stream)
            {
                return Ok(observe_ffmpeg(decoder));
            }
        }
        // Explicit native demux IDs and chapter serials are not FFprobe
        // stream indexes. Ordinary CUE rows have no selected stream and
        // the playback engine applies their half-open absolute range once.
        if track.key.stream.is_some() {
            return Err(error);
        }
        ddb_decoders::ffmpeg_extra::open_local(&path, None).map(observe_ffmpeg)
    });
    decoded
}

#[cfg(test)]
mod playback_start_tests {
    use super::*;
    use ddb_plugin_api::WireEncoding;

    #[test]
    fn signal_path_does_not_confuse_source_wire_graph_or_requested_sink() {
        let source = Some(Format {
            rate: 2_822_400,
            channels: 2,
            channel_mask: 3,
            encoding: Encoding::DsdMsb,
        });
        let wire = Some(WireFormat {
            rate: 176_400,
            channels: 2,
            channel_mask: 3,
            encoding: WireEncoding::DopS32Le,
        });
        let reporter =
            SignalReporter::new(Output::PipeWire, DsdMode::Dop, Some("named.sink".into()));
        let unknown = reporter.describe(Observation {
            epoch: 5,
            source,
            wire: None,
            output: OutputDiagnostics::default(),
            dsp: None,
            alsa_route: None,
            pcm_backend: None,
        });
        assert_eq!(unknown.source, source);
        assert_eq!(unknown.expected_dop_rate_hz, Some(176_400));
        assert_eq!(unknown.requested_sink.as_deref(), Some("named.sink"));
        assert!(unknown.wire.is_none() && unknown.actual_sink.is_none());
        assert_eq!(unknown.processing, SignalProcessing::Unknown);

        let path = reporter.describe(Observation {
            epoch: 6,
            source,
            wire,
            dsp: None,
            alsa_route: None,
            pcm_backend: None,
            output: OutputDiagnostics {
                graph_rate_hz: Some(48_000),
                sink_volume_unity: Some(false),
                raw_link_verified: Some(true),
            },
        });
        assert_eq!(path.epoch, 6);
        assert_eq!(path.wire, wire);
        assert_eq!(path.output.graph_rate_hz, Some(48_000));
        assert_eq!(path.actual_sink.as_deref(), Some("named.sink"));
        assert_eq!(path.processing, SignalProcessing::Bypassed);

        let reporter = SignalReporter::new(Output::Alsa, DsdMode::Auto, None);
        let converted = reporter.describe(Observation {
            epoch: 7,
            source,
            dsp: Some(SignalDsp::default()),
            alsa_route: None,
            pcm_backend: None,
            wire: wire.map(|wire| WireFormat {
                rate: 88_200,
                encoding: WireEncoding::F32Le,
                ..wire
            }),
            output: OutputDiagnostics::default(),
        });
        assert_eq!(converted.processing, SignalProcessing::DsdToPcm);
        assert_eq!(converted.expected_dop_rate_hz, None);
    }

    fn write_pcm(path: &std::path::Path, rate: u32, seconds: u32) -> io::Result<()> {
        let size = rate * seconds * 2;
        let mut wave = Vec::with_capacity(44 + size as usize);
        wave.extend_from_slice(b"RIFF");
        wave.extend_from_slice(&(36 + size).to_le_bytes());
        wave.extend_from_slice(b"WAVEfmt ");
        wave.extend_from_slice(&16u32.to_le_bytes());
        wave.extend_from_slice(&1u16.to_le_bytes());
        wave.extend_from_slice(&1u16.to_le_bytes());
        wave.extend_from_slice(&rate.to_le_bytes());
        wave.extend_from_slice(&(rate * 2).to_le_bytes());
        wave.extend_from_slice(&2u16.to_le_bytes());
        wave.extend_from_slice(&16u16.to_le_bytes());
        wave.extend_from_slice(b"data");
        wave.extend_from_slice(&size.to_le_bytes());
        wave.resize(44 + size as usize, 0);
        std::fs::write(path, wave)
    }

    #[test]
    fn selected_alsa_pcm_busy_at_new_open_stops_without_consuming_queue() -> io::Result<()> {
        use ddb_core::{config::Preferences, device_profiles::DeviceProfiles, Command};
        use ddb_plugin_api::{OutputDevice, Render};
        use std::{sync::Mutex, time::Instant};

        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        enum Fault {
            Open,
            FirstFormatThenOpen,
            OldStop,
            AfterStart,
            Unsupported,
        }

        #[derive(Default)]
        struct Trace {
            opens: Vec<(Option<String>, WireEncoding)>,
            starts: usize,
        }

        struct SimulatedOutput {
            fault: Fault,
            trace: Arc<Mutex<Trace>>,
            stop: Arc<AtomicBool>,
            stops: usize,
            started: bool,
        }

        impl AudioOutput for SimulatedOutput {
            fn devices(&mut self) -> Result<Vec<OutputDevice>, OutputError> {
                panic!("playback must not discover another output")
            }

            fn open(
                &mut self,
                device: Option<&str>,
                format: WireFormat,
            ) -> Result<(), OutputError> {
                let mut trace = self.trace.lock().unwrap();
                trace
                    .opens
                    .push((device.map(str::to_owned), format.encoding));
                match self.fault {
                    Fault::Unsupported => {
                        self.stop.store(true, Ordering::Release);
                        Err(OutputError::Unsupported(format))
                    }
                    Fault::FirstFormatThenOpen if trace.opens.len() == 1 => {
                        Err(OutputError::Unsupported(format))
                    }
                    Fault::Open | Fault::FirstFormatThenOpen => {
                        self.stop.store(true, Ordering::Release);
                        Err(OutputError::Busy("synthetic snd_pcm_open EBUSY".into()))
                    }
                    Fault::AfterStart => Ok(()),
                    Fault::OldStop => panic!("opened a new output after release failed"),
                }
            }

            fn start(&mut self, _render: Box<dyn Render>) -> Result<(), OutputError> {
                assert_eq!(self.fault, Fault::AfterStart);
                self.trace.lock().unwrap().starts += 1;
                self.started = true;
                Ok(())
            }

            fn set_active(&mut self, _active: bool) -> Result<(), OutputError> {
                Ok(())
            }

            fn delay_frames(&self) -> u64 {
                0
            }

            fn drain(&mut self) -> Result<(), OutputError> {
                panic!("test never submitted audio")
            }

            fn stop(&mut self) -> Result<(), OutputError> {
                self.stops += 1;
                // App stops at the new Core epoch first; fail the
                // release immediately preceding Playback negotiation.
                if self.fault == Fault::OldStop && self.stops == 2 {
                    self.stop.store(true, Ordering::Release);
                    return Err(OutputError::Busy("synthetic old release EBUSY".into()));
                }
                Ok(())
            }

            fn poll_error(&mut self) -> Option<OutputError> {
                self.started.then(|| {
                    self.stop.store(true, Ordering::Release);
                    OutputError::Busy("synthetic running output EBUSY".into())
                })
            }
        }

        const ID: &str = "hw:CARD=Synthetic,DEV=0";
        let temporary = tempfile::tempdir()?;
        let path = temporary.path().join("same-source.wav");
        write_pcm(&path, 48_000, 1)?;
        let track = ddb_playlist::uri_track(path.to_string_lossy());

        for (fault, device, terminal, expected_opens) in [
            (Fault::Open, Some(ID), true, 1),
            (Fault::FirstFormatThenOpen, Some(ID), true, 2),
            (Fault::OldStop, Some(ID), false, 0),
            (Fault::AfterStart, Some(ID), false, 1),
            (Fault::Unsupported, Some(ID), false, 5),
            (Fault::Open, None, false, 1),
        ] {
            let player = Player::new();
            let list = player.snapshot().active.unwrap();
            let requests = player.create_tab("Requests")?;
            for (tab, tracks) in [
                (list, vec![track.clone(), track.clone()]),
                (requests, vec![track.clone()]),
            ] {
                player.apply(Command::Insert {
                    tab,
                    at: None,
                    tracks,
                })?;
            }
            let current = player.snapshot();
            let original = current.tabs.iter().find(|tab| tab.id == list).unwrap();
            let a = original.entries[0].id;
            let b = original.entries[1].id;
            let c = current
                .tabs
                .iter()
                .find(|tab| tab.id == requests)
                .unwrap()
                .entries[0]
                .id;
            assert_ne!(a, b);
            player.apply(Command::PlayEntry(b))?;
            player.apply(Command::Select {
                tab: list,
                entries: vec![b],
            })?;
            player.enqueue(&[c, a])?;
            let before = player.snapshot();
            assert_eq!(before.playhead.entry, Some(b));
            let trace = Arc::new(Mutex::new(Trace::default()));
            let stop = Arc::new(AtomicBool::new(false));
            let options = PlaybackOptions {
                device: device.map(str::to_owned),
                ..Default::default()
            };
            let output = SimulatedOutput {
                fault,
                trace: trace.clone(),
                stop: stop.clone(),
                stops: 0,
                started: false,
            };
            let events = player.subscribe(16);
            let observations = player.subscribe(16);
            let profile = DeviceProfiles::default()
                .resolve(OutputBackend::Alsa, device, &Preferences::default())
                .map_err(io::Error::other)?;
            let reason = thread::scope(|scope| {
                let worker_stop = stop.clone();
                let borrowed_player = &player;
                let worker = scope.spawn(move || {
                    drive(
                        borrowed_player,
                        worker_stop,
                        events,
                        Playback::new(Box::new(output), options),
                        SignalReporter::new(Output::Alsa, DsdMode::Auto, device.map(str::to_owned)),
                        LoopSettings {
                            profile,
                            bookmarks: None,
                            dsp_error: None,
                            pcm_policy_error: None,
                            graphic_eq: TrackEqOverrides::default(),
                            global_eq: None,
                            #[cfg(feature = "gtk4")]
                            eq_edits: None,
                            #[cfg(feature = "gtk4")]
                            track_eq_updates: None,
                            #[cfg(feature = "gtk4")]
                            dsp_live: None,
                            #[cfg(feature = "gtk4")]
                            next_pcm_widening: None,
                            #[cfg(feature = "gtk4")]
                            pcm_plan_control: None,
                            #[cfg(feature = "gtk4")]
                            abx: None,
                            #[cfg(feature = "gtk4")]
                            bookmark_requests: None,
                            #[cfg(feature = "dsd")]
                            dsd_pcm_fir: Ok(None),
                            #[cfg(all(feature = "gtk4", feature = "dsd"))]
                            dsd_fir_control: None,
                            #[cfg(feature = "gtk4")]
                            route_worker: None,
                            #[cfg(feature = "gtk4")]
                            replaygain_control: None,
                            #[cfg(feature = "gtk4")]
                            dither_control: None,
                            headless: true,
                            #[cfg(feature = "gtk4")]
                            visual: None,
                        },
                    );
                });
                let deadline = Instant::now() + Duration::from_secs(3);
                let reason = loop {
                    match observations
                        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    {
                        Ok(Event::Failure { reason, .. }) => break Some(reason),
                        Ok(_) if Instant::now() < deadline => {}
                        _ => break None,
                    }
                };
                stop.store(true, Ordering::Release);
                worker.join().unwrap();
                reason.expect("the real App driver must publish the failure")
            });

            let trace = trace.lock().unwrap();
            assert_eq!(trace.opens.len(), expected_opens, "{fault:?}");
            assert!(trace
                .opens
                .iter()
                .all(|(attempt, _)| attempt.as_deref() == device));
            assert_eq!(trace.starts, usize::from(fault == Fault::AfterStart));
            let result = player.snapshot();
            if terminal {
                assert_eq!(result.playhead.status, PlaybackStatus::Stopped);
                assert_eq!(result.playhead.entry, None);
                assert_eq!(result.active, before.active);
                assert_eq!(result.tabs, before.tabs);
                assert_eq!(result.queue.as_ref(), &[c, a]);
                assert!(reason.contains(ID));
                assert!(reason.contains("synthetic snd_pcm_open EBUSY"));
                let failure = result.signal_path_failure.as_ref().unwrap();
                assert_eq!(failure.reason, reason);
                assert_eq!(failure.attempted.backend, SignalBackend::Alsa);
                assert_eq!(failure.attempted.requested_sink.as_deref(), Some(ID));
                assert!(failure.attempted.source.is_some());
                assert!(failure.attempted.wire.is_none());
                assert!(failure.attempted.alsa_route.is_none());
                // Existing Play still refers to the original occurrence B,
                // not A (same source) or the unrelated queued request C.
                player.apply(Command::Play)?;
                assert_eq!(player.snapshot().playhead.entry, Some(b));
                assert_eq!(player.snapshot().queue.as_ref(), &[c, a]);
            } else {
                assert_eq!(result.playhead.entry, Some(c), "{fault:?}");
                assert_eq!(result.queue.as_ref(), &[a]);
                assert!(result.signal_path_failure.is_none());
                assert!(!reason.contains("The selected ALSA output"));
                assert_eq!(
                    reason.contains("unsupported output format"),
                    fault == Fault::Unsupported
                );
            }
        }
        Ok(())
    }

    #[test]
    fn decoded_codec_comes_from_open_media_not_the_filename() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let flac = tmp.path().join("actually-flac.wav");
        let wav = tmp.path().join("actually-wav.flac");
        std::fs::write(&flac, include_bytes!("../../../tests/fixtures/fixed.flac"))?;
        write_pcm(&wav, 48_000, 1)?;
        let open = |path: &std::path::Path| -> io::Result<ObservedDecoder> {
            open_observed(&ddb_playlist::uri_track(path.to_string_lossy()), true, true)
        };
        let observed = open(&flac)?;
        assert_eq!(observed.codec, Some(SourceCodec::Flac));
        assert_eq!(open(&wav)?.codec, Some(SourceCodec::Wav));
        if let Some(file) = std::env::var_os("DDB_TEST_VORBIS_ORACLE") {
            // Exercise a locally generated container without a checked-in
            // external fixture or a runtime dependency on its encoder.
            let vorbis = tmp.path().join("actually-vorbis.wav");
            std::fs::copy(file, &vorbis)?;
            assert_eq!(open(&vorbis)?.codec, Some(SourceCodec::Vorbis));
        }
        Ok(())
    }

    #[test]
    fn whole_http_start_reaches_the_media_opener_with_bookmarks_but_strict_operations_do_not(
    ) -> io::Result<()> {
        use std::io::{Cursor, Read, Seek, SeekFrom};

        struct FixtureMedia(Cursor<&'static [u8]>);

        impl Read for FixtureMedia {
            fn read(&mut self, dest: &mut [u8]) -> io::Result<usize> {
                self.0.read(dest)
            }
        }

        impl Seek for FixtureMedia {
            fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
                self.0.seek(position)
            }
        }

        impl Media for FixtureMedia {
            fn is_seekable(&self) -> bool {
                true
            }

            fn byte_len(&self) -> Option<u64> {
                Some(self.0.get_ref().len() as u64)
            }
        }

        fn forbidden(_: &str) -> io::Result<Box<dyn Media>> {
            panic!("a strictly local operation tried the ordinary VFS");
        }

        for scheme in ["http", "HTTPS"] {
            let uri = format!("{scheme}://fixture.invalid/song.flac");
            let track = ddb_playlist::uri_track(uri.as_str());
            let mut opened_uris = Vec::new();
            let observed = open_observed_with(
                &track,
                requires_local_start_source(&track, true, false),
                true,
                |uri| {
                    opened_uris.push(uri.to_owned());
                    Ok(Box::new(FixtureMedia(Cursor::new(include_bytes!(
                        "../../../tests/fixtures/fixed.flac"
                    )))))
                },
            )?;
            assert_eq!(opened_uris, [uri]);
            assert_eq!(observed.codec, Some(SourceCodec::Flac));
            assert!(observed.metadata.is_none() && observed.file_kbps.is_none());

            let pinned = requires_local_start_source(&track, false, true);
            assert!(open_observed_with(&track, pinned, true, forbidden).is_err());
            let mut ranged = track.clone();
            ranged.key.range.start = 4;
            let mut stream = track.clone();
            stream.key.stream = Some(0);
            let mut cue = track.clone();
            cue.cue = Some(ddb_plugin_api::CueRef {
                sheet_uri: "/synthetic/set.cue".into(),
                number: 1,
                embedded: false,
            });
            for nonwhole in [ranged, stream, cue] {
                let strict = requires_local_start_source(&nonwhole, true, false);
                assert!(open_observed_with(&nonwhole, strict, true, forbidden).is_err());
            }
        }

        let temp = tempfile::tempdir()?;
        let local = temp.path().join("local.flac");
        std::fs::write(&local, include_bytes!("../../../tests/fixtures/fixed.flac"))?;
        let track = ddb_playlist::uri_track(local.to_string_lossy());
        let observed = open_observed_with(
            &track,
            requires_local_start_source(&track, true, false),
            true,
            |_| panic!("a regular local source bypassed its verified descriptor"),
        )?;
        assert!(observed.metadata.is_some());
        assert_eq!(observed.codec, Some(SourceCodec::Flac));
        Ok(())
    }

    #[test]
    fn natural_cue_uses_saved_options_and_never_uses_another_files_offset() -> io::Result<()> {
        use ddb_core::{cue_preferences::CueImportPreferences, Command, CueCharset, ImportOptions};
        let tmp = tempfile::tempdir()?;
        write_pcm(&tmp.path().join("disc-a.wav"), 44_100, 2)?;
        write_pcm(&tmp.path().join("disc-b.wav"), 48_000, 3)?;
        let cue = tmp.path().join("set.cue");
        std::fs::write(
            &cue,
            b"FILE disc-a.wav WAVE\nTRACK 01 AUDIO\n TITLE \"\xd2\xe8\xf5\xee\"\n INDEX 01 00:00:00\nTRACK 02 AUDIO\n PREGAP 00:00:03\n INDEX 00 00:00:73\nFILE disc-b.wav WAVE\n INDEX 01 00:00:02\nTRACK 03 AUDIO\n INDEX 00 00:00:70\n INDEX 01 00:01:02\n",
        )?;
        let mut preferences = CueImportPreferences::default();
        preferences.set_charset(&cue, CueCharset::named("cp1251")?)?;
        let mut options = ImportOptions::default();
        preferences.apply_to(&mut options);
        let imported = ddb_core::import_media_paths(&[cue], &options, &probe)?;
        assert_eq!(imported.tracks.len(), 3, "{:?}", imported.warnings);
        assert_eq!(imported.tracks[0].tags["title"], ["Тихо"]);
        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: imported.tracks,
        })?;
        let second_id = player.snapshot().tabs[0].entries[1].id;
        player.apply(Command::PlayEntry(second_id))?;
        let state = player.snapshot();
        let second = &state.tabs[0].entries[1];
        assert_eq!(second.track.key.range.start, 1280);
        let calls = std::cell::Cell::new(0);
        let segments =
            plan_with_cue_options(&player, &state, second.id, &second.track, true, || {
                calls.set(calls.get() + 1);
                Ok(options.clone())
            });
        assert_eq!(calls.get(), 1);
        assert_eq!(segments[0].range.start, 1280);
        assert_eq!(segments[0].pregap_frames, 1920);
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[1].range.start, 44_800);
        let third = &state.tabs[0].entries[2];
        let segments = plan_with_cue_options(&player, &state, third.id, &third.track, true, || {
            Ok(options.clone())
        });
        assert_eq!(segments[0].range.start, 44_800);
        let segments =
            plan_with_cue_options(&player, &state, third.id, &third.track, false, || {
                panic!("an explicit start without CUE lookahead must not load options")
            });
        assert_eq!(segments[0].range.start, 49_280);
        Ok(())
    }

    #[cfg(feature = "gtk4")]
    #[test]
    fn sound_widening_refuses_implicit_or_raw_routes_and_segments() {
        assert!(widening_route_is_pinned(Output::Null, None));
        assert!(widening_route_is_pinned(Output::PipeWire, Some("qa.node")));
        assert!(widening_route_is_pinned(
            Output::Alsa,
            Some("hw:CARD=QA,DEV=0")
        ));
        for (backend, id) in [
            (Output::Alsa, Some("plughw:QA")),
            (Output::PipeWire, None),
            (Output::PipeWire, Some("@DEFAULT_AUDIO_SINK@")),
            (Output::PipeWire, Some("hw:CARD=QA,DEV=0")),
        ] {
            assert!(!widening_route_is_pinned(backend, id));
        }
        let mut track = ddb_playlist::uri_track("/synthetic/input.flac");
        let mut format = Format {
            rate: 48_000,
            channels: 1,
            channel_mask: 4,
            encoding: Encoding::S32 { valid_bits: 16 },
        };
        assert!(widening_source_is_whole_pcm(&track, format));
        track.key.range.end = Some(200);
        assert!(!widening_source_is_whole_pcm(&track, format));
        track.key.range.end = None;
        for coding in [
            Encoding::DsdMsb,
            Encoding::F32,
            Encoding::S32 { valid_bits: 24 },
        ] {
            format.encoding = coding;
            assert!(!widening_source_is_whole_pcm(&track, format));
        }
    }

    #[cfg(feature = "gtk4")]
    #[test]
    fn pcm_plan_runtime_requires_an_exact_route_and_unreplaced_initial_occurrence() -> io::Result<()>
    {
        use ddb_core::Command;

        assert!(next_pcm_route_is_pinned(Output::Null, None));
        assert!(next_pcm_route_is_pinned(
            Output::PipeWire,
            Some("test.sink")
        ));
        assert!(next_pcm_route_is_pinned(
            Output::Alsa,
            Some("hw:CARD=Synthetic,DEV=0"),
        ));
        for (output, address) in [
            (Output::PipeWire, Some("hw:CARD=Synthetic,DEV=0")),
            (Output::PipeWire, None),
            (Output::Alsa, Some("hw:1,0")),
            (Output::Alsa, Some("plughw:CARD=Synthetic,DEV=0")),
        ] {
            assert!(!next_pcm_route_is_pinned(output, address));
        }

        let player = Player::new();
        let list = player.snapshot().active.unwrap();
        let file = ddb_playlist::uri_track("/synthetic/whole.flac");
        player.apply(Command::Insert {
            tab: list,
            at: None,
            tracks: vec![file.clone(), file.clone()],
        })?;
        let loaded = player.snapshot();
        let a = loaded.tabs[0].entries[0].id;
        let b = loaded.tabs[0].entries[1].id;
        player.apply(Command::PlayEntry(a))?;
        let a_start = player.snapshot().playhead;
        assert!(current_initial_pcm_intent(&player, a_start, &file));
        player.apply(Command::PlayEntry(b))?;
        assert!(!current_initial_pcm_intent(&player, a_start, &file));
        let b_start = player.snapshot().playhead;
        assert!(current_initial_pcm_intent(&player, b_start, &file));
        assert!(player.report_ready(b_start.epoch, 48_000, Some(500), true));
        assert!(!current_initial_pcm_intent(&player, b_start, &file));
        Ok(())
    }

    #[cfg(feature = "gtk4")]
    #[test]
    fn sound_widening_needs_a_new_core_entry_or_an_observed_stop() {
        let head = ddb_core::Playhead {
            epoch: 42,
            entry: Some(EntryId(2)),
            status: PlaybackStatus::Buffering,
            ..Default::default()
        };
        assert!(
            !newly_selected_pcm_entry(None, head),
            "first startup resume"
        );
        assert!(
            !newly_selected_pcm_entry(Some((42, head.entry)), head),
            "same-epoch reopen"
        );
        assert!(
            !newly_selected_pcm_entry(Some((41, head.entry)), head),
            "same live occurrence"
        );
        assert!(
            newly_selected_pcm_entry(Some((41, None)), head),
            "previous real Stop"
        );
        assert!(
            newly_selected_pcm_entry(Some((41, Some(EntryId(3)))), head),
            "another occurrence"
        );
    }

    #[cfg(all(feature = "gtk4", feature = "dsd"))]
    #[test]
    fn live_dsd_fir_only_builds_from_fresh_whole_native_source() -> io::Result<()> {
        use ddb_dsd::PcmPlaybackOptions;
        use ddb_plugin_api::{CueRef, TrackRange};

        let disk = tempfile::tempdir()?;
        let path = disk.path().join("local.dsf");
        let mut data = b"DSD ".to_vec();
        for number in [28u64, 92 + 4096, 0] {
            data.extend_from_slice(&number.to_le_bytes());
        }
        data.extend_from_slice(b"fmt ");
        data.extend_from_slice(&52u64.to_le_bytes());
        for number in [1u32, 0, 1, 1, 2_822_400, 1] {
            data.extend_from_slice(&number.to_le_bytes());
        }
        data.extend_from_slice(&8_192u64.to_le_bytes());
        data.extend_from_slice(&4096u32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(b"data");
        data.extend_from_slice(&(12u64 + 4096).to_le_bytes());
        data.resize(92 + 4096, 0x96);
        std::fs::write(&path, &data)?;

        let track = ddb_playlist::uri_track(path.to_str().unwrap());
        let read = || open_observed(&track, true, false);
        let eligible = |track: &Track, opened: &ObservedDecoder| {
            local_raw_dsd_whole(
                track,
                opened.decoder.as_ref(),
                opened.seekable,
                opened.metadata.as_ref(),
            )
        };
        let raw = read()?;
        assert!(eligible(&track, &raw));
        assert_eq!(raw.decoder.format().encoding, Encoding::DsdMsb);
        assert!(!local_raw_dsd_whole(
            &track,
            raw.decoder.as_ref(),
            true,
            None
        ));

        let mut cue = track.clone();
        cue.cue = Some(CueRef {
            sheet_uri: "/synthetic/album.cue".into(),
            number: 1,
            embedded: false,
        });
        assert!(!eligible(&cue, &raw));
        let mut range = track.clone();
        range.key.range = TrackRange::new(0, Some(4_096))?;
        assert!(!eligible(&range, &raw));
        let mut stream = track.clone();
        stream.key.stream = Some(0);
        assert!(!eligible(&stream, &raw));
        let mut moved = read()?;
        moved.decoder.seek(32)?;
        assert!(!eligible(&track, &moved));

        let playhead = ddb_core::Playhead {
            entry: Some(EntryId(2)),
            epoch: 41,
            ..Default::default()
        };
        assert!(!newly_selected_pcm_entry(None, playhead)); // startup resume
        assert!(!newly_selected_pcm_entry(Some((41, None)), playhead));
        assert!(!newly_selected_pcm_entry(
            Some((40, playhead.entry)),
            playhead
        ));
        assert!(newly_selected_pcm_entry(Some((40, None)), playhead));

        let settings = PcmPlaybackOptions {
            divisor: 16,
            cutoff_hz: 24_000,
            gain_db: 4.0,
        };
        let original = dsd_pcm_converter(read()?.decoder, Ok(None))?;
        let requested = dsd_pcm_converter(read()?.decoder, Ok(Some(settings)))?;
        assert_eq!(original.format().rate, 88_200);
        assert_eq!(original.total_frames(), Some(256));
        assert_eq!(requested.format().encoding, Encoding::F32);
        assert_eq!(requested.format().rate, 176_400);
        assert_eq!(requested.total_frames(), Some(512));
        assert!(!local_raw_dsd_whole(
            &track,
            &requested,
            true,
            raw.metadata.as_ref()
        ));
        let too_high = PcmPlaybackOptions {
            divisor: 32,
            cutoff_hz: 50_000,
            ..settings
        };
        let result = dsd_pcm_converter(read()?.decoder, Ok(Some(too_high)));
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(std::fs::read(path)?, data);
        Ok(())
    }

    #[cfg(all(feature = "gtk4", feature = "dsd"))]
    #[test]
    fn deferred_dsd_fir_failure_keeps_the_exact_row_and_queue() -> io::Result<()> {
        use ddb_core::Command;
        use ddb_dsd::PcmPlaybackOptions;
        use pending_dsd_fir::Completion;

        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let track = ddb_playlist::uri_track("/synthetic/native.dsf");
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![
                track.clone(),
                track.clone(),
                ddb_playlist::uri_track("/synthetic/later.flac"),
            ],
        })?;
        let rows = player.snapshot();
        let first = rows.tabs[0].entries[0].id;
        let exact = rows.tabs[0].entries[1].id;
        let later = rows.tabs[0].entries[2].id;
        player.enqueue(&[later, first])?;
        player.apply(Command::PlayEntry(exact))?;

        let (publisher, owner) = pending_dsd_fir::channel(&Ok(None));
        let initial = PcmPlaybackOptions {
            divisor: 32,
            cutoff_hz: 50_000,
            gain_db: 0.0,
        };
        let latest = PcmPlaybackOptions {
            gain_db: 1.0,
            ..initial
        };
        let incompatibility = io::Error::new(
            io::ErrorKind::InvalidInput,
            "selected DSD cutoff leaves too little transition band below PCM Nyquist",
        );

        publisher.publish(Some(initial))?;
        let opening = owner.prepare()?.unwrap();
        publisher.publish(Some(latest))?;
        let before = player.snapshot();
        assert_eq!(
            report_dsd_fir_failure(
                &owner,
                opening,
                &player,
                before.playhead,
                &track,
                &incompatibility
            )?,
            Completion::Superseded
        );
        assert_eq!(player.snapshot(), before);

        let opening = owner.prepare()?.unwrap();
        player.apply(Command::Pause)?;
        player.apply(Command::Play)?;
        let paused_then_resumed = player.snapshot();
        assert_eq!(paused_then_resumed.playhead.epoch, before.playhead.epoch);
        assert_eq!(
            report_dsd_fir_failure(
                &owner,
                opening,
                &player,
                before.playhead,
                &track,
                &incompatibility
            )?,
            Completion::CoreChanged
        );
        assert_eq!(player.snapshot(), paused_then_resumed);

        player.apply(Command::Stop)?;
        player.apply(Command::PlayEntry(exact))?;
        let new = player.snapshot().playhead;
        let opening = owner.prepare()?.unwrap();
        assert_eq!(opening.options(), Some(latest));
        assert_eq!(
            report_dsd_fir_failure(&owner, opening, &player, new, &track, &incompatibility)?,
            Completion::Committed
        );
        let stopped = player.snapshot();
        assert_eq!(stopped.playhead.status, PlaybackStatus::Stopped);
        assert_eq!(stopped.queue.as_ref(), &[later, first]);
        let reason = &stopped.signal_path_failure.as_ref().unwrap().reason;
        assert!(reason.contains("could not start"));
        assert!(reason.contains("transition band"));
        assert_eq!(owner.prepare()?.unwrap().options(), Some(latest));
        player.apply(Command::Play)?;
        assert_eq!(player.snapshot().playhead.entry, Some(exact));
        assert_eq!(player.snapshot().queue.as_ref(), &[later, first]);
        Ok(())
    }

    #[cfg(all(feature = "gtk4", feature = "null-output"))]
    #[test]
    fn sound_widening_handoff_preserves_active_wire_and_negotiates_the_next_wire() -> io::Result<()>
    {
        use ddb_plugin_api::TrackRange;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.wav");
        write_pcm(&path, 48_000, 2)?;
        let track = ddb_playlist::uri_track(path.to_string_lossy());
        let initial = ddb_audio::PcmPrecisionPolicy::default();
        let mut audio = Playback::new(
            Box::new(ddb_output_null::NullOutput::clocked()),
            PlaybackOptions::default(),
        );
        let mailbox = crate::preferences::NextPcmWidening::new(initial);
        let range = TrackRange::default();
        audio
            .play(EntryId(2), open(&track)?.0, range)
            .map_err(io::Error::other)?;
        let wire = audio.negotiated_format().unwrap();
        let epoch = audio.transport_epoch();
        assert_eq!(wire.encoding, WireEncoding::S16Le);
        let pending = ddb_audio::PcmPrecisionPolicy {
            widen_16_to_24: true,
            ..initial
        };
        assert_eq!(mailbox.publish(Some(pending)), Some(true));
        assert!(mailbox.configure(&mut audio).is_err());
        assert_eq!(audio.negotiated_format(), Some(wire));
        assert_eq!(audio.transport_epoch(), epoch);

        audio.stop().map_err(io::Error::other)?;
        let stopped_epoch = audio.transport_epoch();
        mailbox.configure(&mut audio).map_err(io::Error::other)?;
        assert_eq!(audio.negotiated_format(), None);
        assert_eq!(audio.transport_epoch(), stopped_epoch);
        audio
            .play(EntryId(3), open(&track)?.0, range)
            .map_err(io::Error::other)?;
        assert!(matches!(
            audio.negotiated_format().unwrap().encoding,
            WireEncoding::S24PackedLe | WireEncoding::S24Le
        ));
        audio.stop().map_err(io::Error::other)?;
        Ok(())
    }

    #[cfg(feature = "null-output")]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum AtDrain {
        Advance,
        Pause,
        Seek,
    }

    #[cfg(feature = "null-output")]
    fn cross_file_cue_handoff(at_drain: AtDrain) -> io::Result<()> {
        use ddb_core::{config::Preferences, Command, ImportOptions, SeekTarget};
        use ddb_plugin_api::{OutputDevice, OutputError, Render};
        use std::{fs, path::Path, sync::Mutex, time::Instant};

        type Streams = Arc<Mutex<Vec<(WireFormat, Vec<u8>)>>>;

        struct Recorded {
            null: ddb_output_null::NullOutput,
            format: Option<WireFormat>,
            finished: Streams,
            on_first_drain: Option<(Arc<Player>, AtDrain)>,
        }

        impl AudioOutput for Recorded {
            fn devices(&mut self) -> Result<Vec<OutputDevice>, OutputError> {
                self.null.devices()
            }

            fn open(
                &mut self,
                device: Option<&str>,
                format: WireFormat,
            ) -> Result<(), OutputError> {
                self.null.open(device, format)?;
                self.format = Some(format);
                Ok(())
            }

            fn start(&mut self, render: Box<dyn Render>) -> Result<(), OutputError> {
                self.null.start(render)
            }

            fn set_active(&mut self, active: bool) -> Result<(), OutputError> {
                self.null.set_active(active)
            }

            fn delay_frames(&self) -> u64 {
                self.null.delay_frames()
            }

            fn drain(&mut self) -> Result<(), OutputError> {
                if let Some((player, action)) = self.on_first_drain.take() {
                    let command = match action {
                        AtDrain::Advance => None,
                        AtDrain::Pause => Some(Command::Pause),
                        AtDrain::Seek => Some(Command::Seek {
                            epoch: player.snapshot().playhead.epoch,
                            target: SeekTarget::AbsoluteFrames(640),
                        }),
                    };
                    if let Some(command) = command {
                        player
                            .apply(command)
                            .map_err(|err| OutputError::Backend(err.to_string()))?;
                    }
                }
                self.null.drain()
            }

            fn stop(&mut self) -> Result<(), OutputError> {
                if let Some(format) = self.format.take() {
                    self.finished
                        .lock()
                        .unwrap()
                        .push((format, self.null.captured().to_vec()));
                }
                self.null.stop()
            }

            fn poll_error(&mut self) -> Option<OutputError> {
                self.null.pump(256).err()
            }
        }

        fn wave(path: &Path, rate: u32, count: u32, offset: i16) -> io::Result<Vec<u8>> {
            let mut raw = Vec::new();
            for frame in 0..count {
                raw.extend_from_slice(&(offset + (frame % 251) as i16).to_le_bytes());
            }
            let n = raw.len() as u32;
            let mut wave = b"RIFF".to_vec();
            wave.extend_from_slice(&(36 + n).to_le_bytes());
            wave.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
            wave.extend_from_slice(&rate.to_le_bytes());
            wave.extend_from_slice(&(rate * 2).to_le_bytes());
            wave.extend_from_slice(b"\x02\0\x10\0data");
            wave.extend_from_slice(&n.to_le_bytes());
            wave.extend_from_slice(&raw);
            fs::write(path, wave)?;
            Ok(raw)
        }

        let dir = tempfile::tempdir()?;
        let a = wave(&dir.path().join("disc-a.wav"), 44_100, 8820, 1000)?;
        let b = wave(&dir.path().join("disc-b.wav"), 48_000, 14_400, 2500)?;
        let sheet = dir.path().join("two.cue");
        fs::write(
            &sheet,
            b"FILE disc-a.wav WAVE\nTRACK 01 AUDIO\n INDEX 01 00:00:00\nTRACK 02 AUDIO\n PREGAP 00:00:03\n INDEX 00 00:00:10\nFILE disc-b.wav WAVE\n INDEX 01 00:00:02\n",
        )?;
        let imported = ddb_core::import_media_paths(&[sheet], &ImportOptions::default(), &probe)?;
        assert_eq!(imported.tracks.len(), 2);
        let player = Arc::new(Player::new());
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: imported.tracks,
        })?;
        let initial = player.snapshot();
        let first = initial.tabs[0].entries[0].id;
        assert_eq!(initial.tabs[0].entries[0].track.key.range.end, Some(5880));
        assert_eq!(initial.tabs[0].entries[1].track.key.range.start, 1280);
        let events = player.subscribe(128);
        player.apply(Command::PlayEntry(first))?;
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let worker_player = player.clone();
        let finished = Streams::default();
        let trace = finished.clone();
        let (_, options, profile) =
            crate::preferences::audio_setup(Some(Output::Null), None, &Preferences::default())?;
        let audio = Playback::new(
            Box::new(Recorded {
                null: ddb_output_null::NullOutput::with_capture(131_072),
                format: None,
                finished: trace,
                on_first_drain: Some((player.clone(), at_drain)),
            }),
            options,
        );
        let worker = thread::spawn(move || {
            drive(
                &worker_player,
                worker_stop,
                events,
                audio,
                SignalReporter::new(Output::Null, DsdMode::Auto, None),
                LoopSettings {
                    profile,
                    bookmarks: None,
                    dsp_error: None,
                    pcm_policy_error: None,
                    graphic_eq: TrackEqOverrides::default(),
                    global_eq: None,
                    #[cfg(feature = "gtk4")]
                    eq_edits: None,
                    #[cfg(feature = "gtk4")]
                    track_eq_updates: None,
                    #[cfg(feature = "gtk4")]
                    dsp_live: None,
                    #[cfg(feature = "gtk4")]
                    next_pcm_widening: None,
                    #[cfg(feature = "gtk4")]
                    pcm_plan_control: None,
                    #[cfg(feature = "gtk4")]
                    abx: None,
                    #[cfg(feature = "gtk4")]
                    bookmark_requests: None,
                    #[cfg(feature = "dsd")]
                    dsd_pcm_fir: Ok(None),
                    #[cfg(all(feature = "gtk4", feature = "dsd"))]
                    dsd_fir_control: None,
                    #[cfg(feature = "gtk4")]
                    route_worker: None,
                    #[cfg(feature = "gtk4")]
                    replaygain_control: None,
                    #[cfg(feature = "gtk4")]
                    dither_control: None,
                    headless: true,
                    #[cfg(feature = "gtk4")]
                    visual: None,
                },
            );
        });
        let mut waited_at_pause = false;
        let start = Instant::now();
        while player.snapshot().playhead.status != PlaybackStatus::Stopped
            && start.elapsed() < Duration::from_secs(6)
        {
            if at_drain == AtDrain::Pause
                && !waited_at_pause
                && player.snapshot().playhead.status == PlaybackStatus::Paused
            {
                thread::sleep(Duration::from_millis(70));
                let paused = player.snapshot();
                assert_eq!(paused.playhead.status, PlaybackStatus::Paused);
                assert_eq!(paused.playhead.entry, Some(first));
                assert_eq!(finished.lock().unwrap().len(), 1);
                player.apply(Command::Play)?;
                waited_at_pause = true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        if at_drain == AtDrain::Pause {
            assert!(
                waited_at_pause,
                "never observed the pause while A's drain completed"
            );
        }
        let ended = player.snapshot().playhead.status == PlaybackStatus::Stopped;
        stop.store(true, Ordering::Release);
        worker.join().unwrap();
        assert!(ended, "the final range never ended");
        let streams = finished.lock().unwrap();
        assert_eq!(streams[0].0.rate, 44_100);
        assert!(streams
            .iter()
            .all(|(wire, _)| wire.encoding == WireEncoding::S16Le));
        let mut expected_a = a[..5880 * 2].to_vec();
        expected_a.resize((5880 + 1764) * 2, 0);
        expected_a.extend_from_slice(&a[5880 * 2..]);
        assert_eq!(
            streams[0].1, expected_a,
            "stored A audio and exactly one lead-in"
        );
        if at_drain == AtDrain::Seek {
            assert_eq!(streams.len(), 3);
            assert_eq!(streams[1].0.rate, 44_100);
            assert_eq!(streams[1].1, a[640 * 2..5880 * 2]);
            assert_eq!(streams[2].0.rate, 48_000);
            let mut normal_b = vec![0; 1920 * 2];
            normal_b.extend_from_slice(&b[1280 * 2..]);
            assert_eq!(streams[2].1, normal_b);
        } else {
            assert_eq!(streams.len(), 2, "A must stay on one output stream");
            assert_eq!(streams[1].0.rate, 48_000);
            assert_eq!(
                streams[1].1,
                &b[1280 * 2..],
                "incoming audio starts at INDEX 01"
            );
        }
        Ok(())
    }

    #[cfg(feature = "null-output")]
    #[test]
    fn cross_file_cue_handoff_outputs_the_old_tail_and_exactly_one_pregap() -> io::Result<()> {
        cross_file_cue_handoff(AtDrain::Advance)
    }

    #[cfg(feature = "null-output")]
    #[test]
    fn cross_file_cue_handoff_defers_natural_next_if_paused_during_drain() -> io::Result<()> {
        cross_file_cue_handoff(AtDrain::Pause)
    }

    #[cfg(feature = "null-output")]
    #[test]
    fn cross_file_cue_handoff_reopens_a_when_seek_arrives_during_drain() -> io::Result<()> {
        cross_file_cue_handoff(AtDrain::Seek)
    }

    #[test]
    fn resume_maps_saved_time_to_the_new_decoder_clock() {
        assert_eq!(resume_frame(82_000, 48_000, 48_000, None), 82_000);
        assert_eq!(resume_frame(5_644_800, 2_822_400, 176_400, None), 352_800);
        assert_eq!(resume_frame(200, 100, 50, Some(90)), 89);
        assert_eq!(resume_frame(450, 0, 1, Some(0)), 0);
    }
}
