#![forbid(unsafe_code)]

#[cfg(feature = "gtk4")]
mod abx;
#[cfg(feature = "gtk4")]
mod abx_source;
#[cfg(feature = "gtk4")]
mod audio_analysis;
mod audio_probe;
mod bookmarks;
mod chapters;
#[cfg(feature = "gtk4")]
mod conversion;
#[cfg(feature = "gtk4")]
mod conversion_presets;
mod cross_file_cue;
#[cfg(feature = "gtk4")]
mod cue_reload;
#[cfg(feature = "gtk4")]
mod dsp_live;
mod dsp_settings;
mod files;
#[cfg(all(feature = "gtk4", target_os = "linux"))]
mod front_cover;
#[cfg(feature = "gtk4")]
mod graphic_equalizer;
mod incoming;
#[cfg(all(feature = "gtk4", target_os = "linux"))]
mod legacy_replaygain;
#[cfg(feature = "medialib")]
mod library;
#[cfg(all(feature = "gtk4", target_os = "linux"))]
mod local_trash;
#[cfg(all(feature = "gtk4", target_os = "linux"))]
mod metadata_reload;
#[cfg(feature = "gtk4")]
mod migration;
mod network;
#[cfg(feature = "notifications")]
mod notification_policy;
mod output_binding;
#[cfg(feature = "gtk4")]
mod output_handoff;
mod playback;
#[cfg(feature = "gtk4")]
mod plugin_inventory;
mod preferences;
#[cfg(all(feature = "gtk4", target_os = "linux"))]
mod relocation;
#[cfg(feature = "remote-api")]
mod remote;
#[cfg(feature = "gtk4")]
mod replaygain_write;
mod session_exit;
mod session_startup;
#[cfg(feature = "hotkeys")]
mod shortcuts;
#[cfg(feature = "sleep-inhibition")]
mod sleep;
#[cfg(feature = "medialib")]
mod smart_playlists;
mod source_info;
#[cfg(feature = "gtk4")]
mod spectrogram;
#[cfg(feature = "gtk4")]
mod track_gain_batch;
#[cfg(feature = "gtk4")]
mod track_properties;
#[cfg(all(feature = "gtk4", target_os = "linux"))]
mod trash_backend;
#[cfg(feature = "gtk4")]
mod visualization;

use ddb_cli::{
    ipc::{Address, Reply, Server},
    Invocation, Output, Request, Volume,
};
use ddb_core::{
    tf::{Context, Program},
    Command, Control, PlaybackStatus, Player, SeekTarget,
};
use std::{
    env, io,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

fn main() -> ExitCode {
    match entry() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("deadbeef-rs: {e}");
            ExitCode::FAILURE
        }
    }
}

fn error(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

fn entry() -> io::Result<()> {
    let argv = env::args_os()
        .skip(1)
        .map(|arg| {
            arg.into_string()
                .map_err(|_| error("arguments must be UTF-8"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    match ddb_cli::parse(argv).map_err(io::Error::other)? {
        Invocation::Help => print!("{}", ddb_cli::HELP),
        Invocation::Version => println!("deadbeef-rs {}", env!("CARGO_PKG_VERSION")),
        Invocation::ProbeAudio => audio_probe::print_inventory(),
        Invocation::Client(mut request) => {
            if let Request::Open { items, .. } = &mut request {
                qualify(items)?;
            }
            receive(Address::current()?.send(request)?)?;
        }
        Invocation::Start {
            headless,
            output,
            device,
            mut paths,
            remote,
        } => {
            let remote = prepare_remote(remote)?;
            qualify(&mut paths)?;
            let addr = Address::current()?;
            let server = match addr.listen() {
                Ok(server) => server,
                Err(e)
                    if e.kind() == io::ErrorKind::AddrInUse
                        && !headless
                        && remote.is_none()
                        && output.is_none()
                        && device.is_none() =>
                {
                    let request = if paths.is_empty() {
                        Request::Raise
                    } else {
                        Request::Open {
                            items: paths,
                            enqueue: false,
                        }
                    };
                    for attempt in 0..20 {
                        match addr.send(request.clone()) {
                            Ok(reply) => return receive(reply),
                            Err(e)
                                if attempt < 19
                                    && matches!(
                                        e.kind(),
                                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                                    ) =>
                            {
                                thread::sleep(Duration::from_millis(25));
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    return Err(error("running instance did not answer"));
                }
                Err(e) => return Err(e),
            };
            run(
                server,
                headless || !cfg!(feature = "gtk4"),
                output,
                device,
                paths,
                remote,
            )?;
        }
    }
    Ok(())
}

fn qualify(paths: &mut [String]) -> io::Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    ddb_cli::qualify_inputs(&env::current_dir()?, paths).map_err(io::Error::other)
}

fn receive(reply: Reply) -> io::Result<()> {
    match reply {
        Reply::Text(value) => {
            if !value.is_empty() {
                println!("{value}");
            }
            Ok(())
        }
        Reply::Error(reason) => Err(error(reason)),
    }
}

fn output_kind(selection: Option<Output>) -> io::Result<Output> {
    let selected = selection
        .or({
            if cfg!(feature = "pipewire") {
                Some(Output::PipeWire)
            } else if cfg!(feature = "alsa") {
                Some(Output::Alsa)
            } else if cfg!(feature = "null-output") {
                Some(Output::Null)
            } else {
                None
            }
        })
        .ok_or_else(|| error("no output backend was built"))?;
    let available = match selected {
        Output::PipeWire => cfg!(feature = "pipewire"),
        Output::Alsa => cfg!(feature = "alsa"),
        Output::Null => cfg!(feature = "null-output"),
    };
    if available {
        Ok(selected)
    } else {
        Err(error(format!("{selected:?} output was not built")))
    }
}

#[cfg(feature = "remote-api")]
type PreparedRemote = remote::Prepared;
#[cfg(not(feature = "remote-api"))]
type PreparedRemote = ();

fn prepare_remote(options: Option<ddb_cli::RemoteOptions>) -> io::Result<Option<PreparedRemote>> {
    #[cfg(feature = "remote-api")]
    {
        options.map(remote::Prepared::new).transpose()
    }
    #[cfg(not(feature = "remote-api"))]
    {
        if options.is_some() {
            return Err(error(
                "remote-api was not built; no network listener started",
            ));
        }
        Ok(None)
    }
}

fn run(
    server: Server,
    headless: bool,
    selection: Option<Output>,
    device: Option<String>,
    inputs: Vec<String>,
    _remote: Option<PreparedRemote>,
) -> io::Result<()> {
    #[cfg(feature = "gtk4")]
    if !headless {
        ddb_gtk4::initialize().map_err(|err| error(format!("cannot initialize GTK: {err}")))?;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let raise = Arc::new(AtomicBool::new(false));
    let paths = ddb_core::config::Paths::resolve(None).ok();
    let prefs = paths
        .as_ref()
        .map(|paths| ddb_core::config::Preferences::load(&paths.preferences))
        .transpose()?
        .unwrap_or_default();
    network::configure(&prefs);
    if let Some(path) = preferences::configured_soundfont(&prefs) {
        if let Err(error) = ddb_decoders::set_midi_soundfont(Some(path)) {
            eprintln!(
                "deadbeef-rs: configured SoundFont unavailable; using system discovery: {error}"
            );
        }
    }
    files::configure_cue_preferences(paths.as_ref().map(|paths| paths.preferences.clone()));
    let state_path = paths.as_ref().map(|paths| paths.session.clone());
    let (selected, audio_options, device_profile, output_binding) =
        preferences::runtime_audio_setup(selection, device.as_deref(), &prefs)?;
    let session_startup::SessionStartup {
        player,
        save_target: session_save_target,
        notice: session_notice,
    } = session_startup::SessionStartup::load(state_path);
    let session_exit = Arc::new(session_exit::SessionExit::new(
        session_save_target,
        session_notice,
    ));
    let player = Arc::new(player);
    player.set_stop_after_policy(preferences::stop_after_policy(&prefs));
    let term = signal_hook::flag::register(signal_hook::consts::SIGTERM, stop.clone())?;
    let int = signal_hook::flag::register(signal_hook::consts::SIGINT, stop.clone())?;
    if !inputs.is_empty() {
        open(&player, inputs, false)?;
    } else if let Some(force_paused) = preferences::resume_requested(&prefs) {
        player.resume_saved(force_paused)?;
    }

    #[cfg(feature = "notifications")]
    let notifications = (!headless).then(|| notification_policy::Control::from_preferences(&prefs));
    #[cfg(any(feature = "mpris", feature = "tray", feature = "notifications"))]
    let desktop = start_desktop(
        player.clone(),
        stop.clone(),
        raise.clone(),
        headless,
        #[cfg(feature = "notifications")]
        notifications.clone(),
    );
    #[cfg(feature = "hotkeys")]
    if !headless {
        shortcuts::start(&prefs, player.clone(), stop.clone());
    }
    #[cfg(feature = "gtk4")]
    let (visual, visual_feed, visual_worker) = if headless {
        (None, None, None)
    } else {
        match visualization::attach(stop.clone()) {
            Ok((lens, feed, worker)) => (Some(lens), Some(feed), Some(worker)),
            Err(err) => {
                eprintln!("deadbeef-rs: cannot start visual analysis: {err}");
                (None, None, None)
            }
        }
    };
    let playback = playback::start(
        player.clone(),
        stop.clone(),
        selected,
        playback::Startup {
            options: audio_options,
            output_binding,
            profile: device_profile,
            dither: preferences::dither_mode(&prefs),
            pcm_rate_policy: preferences::pcm_rate_policy(&prefs),
            pcm_precision_policy: preferences::pcm_precision_policy(&prefs),
            dsp: dsp_settings::Settings::load(&prefs)
                .prepare()
                .with_graphic_eq(&prefs),
            bookmarks: bookmarks::Config::from_preferences(
                &prefs,
                paths.as_ref(),
                cfg!(feature = "gtk4") && !headless,
            ),
            #[cfg(feature = "dsd")]
            dsd_pcm_fir: preferences::dsd_pcm_fir(&prefs),
            headless,
            #[cfg(feature = "gtk4")]
            visual: visual_feed,
        },
    )?;
    let stop_ipc = stop.clone();
    let raise_ipc = raise.clone();
    let ipc_player = player.clone();
    let ipc = thread::Builder::new()
        .name("local-control".into())
        .spawn(move || serve(server, &ipc_player, &stop_ipc, &raise_ipc))?;

    #[cfg(feature = "remote-api")]
    let remote_worker =
        _remote.and_then(|remote| match remote.start(player.clone(), stop.clone()) {
            Ok(worker) => Some(worker),
            Err(err) => {
                eprintln!("deadbeef-rs: could not start remote control: {err}");
                None
            }
        });

    #[cfg(feature = "sleep-inhibition")]
    let sleep_enabled = Arc::new(AtomicBool::new(preferences::prevent_sleep(&prefs)));
    #[cfg(feature = "sleep-inhibition")]
    let sleep_worker = match sleep::start(player.clone(), stop.clone(), sleep_enabled.clone()) {
        Ok(worker) => Some(worker),
        Err(err) => {
            eprintln!("deadbeef-rs: sleep inhibition unavailable: {err}");
            None
        }
    };

    let result = if headless {
        while !stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(15));
        }
        Ok(())
    } else {
        #[cfg(feature = "gtk4")]
        {
            let bookmark_available = playback.bookmarks.is_some();
            let front = files::GtkFiles::new(player.clone())
                .with_startup_output(selected)
                .with_session_exit(session_exit.clone());
            let front = front
                .with_live_visual(visual)
                .with_abx(playback.abx)
                .with_bookmarks(playback.bookmarks)
                .with_bookmark_policy(playback.bookmark_policy)
                .with_graphic_equalizer(playback.graphic_equalizer)
                .with_track_eq_updates(playback.track_eq_updates)
                .with_live_dsp(playback.dsp_live);
            #[cfg(feature = "sleep-inhibition")]
            let front = front.with_sleep_control(sleep_enabled.clone());
            #[cfg(feature = "notifications")]
            let front = front.with_notification_control(notifications);
            let front = if let Some(paths) = &paths {
                let no_cli_output = selection.is_none() && device.is_none();
                let settings = preferences::Settings::new(paths.preferences.clone(), selected)
                    .with_bookmarks_available(bookmark_available)
                    .with_dsp_startup_context(&prefs, no_cli_output)
                    .with_next_pcm_widening(playback.next_pcm_widening)
                    .with_next_pcm_plan(playback.next_pcm_plan, no_cli_output);
                #[cfg(feature = "dsd")]
                let settings = settings.with_next_dsd_fir(playback.next_dsd_fir, no_cli_output);
                let output_handoff = if no_cli_output {
                    playback
                        .output_routes
                        .map(output_handoff::OutputHandoff::new)
                        .transpose()?
                } else {
                    None
                };
                let settings = settings.with_output_handoff(output_handoff);
                front
                    .with_active_layout(paths.active_layout())
                    .with_preferences(settings)
            } else {
                front
            };
            let front = match (&paths, session_exit.has_target()) {
                (Some(paths), true) => front.with_migration(paths.preferences.clone()),
                _ => front,
            };
            #[cfg(feature = "medialib")]
            let front = if let Some(paths) = paths {
                front.with_library(library::MediaLibrary::start(
                    paths,
                    &prefs,
                    stop.clone(),
                    player.clone(),
                ))
            } else {
                front
            };
            let front = Arc::new(front);
            let code = ddb_gtk4::run_with_session_notice(
                player.clone(),
                stop.clone(),
                raise,
                Some(front),
                preferences::appearance_settings(&prefs),
                preferences::shortcut_settings(&prefs).bindings,
                session_notice.map(|notice| match notice {
                    session_startup::Notice::Unreadable => {
                        ddb_gtk4::SessionStartupNotice::Unreadable
                    }
                    session_startup::Notice::LocationUnavailable => {
                        ddb_gtk4::SessionStartupNotice::LocationUnavailable
                    }
                }),
            );
            if code.value() == 0 {
                Ok(())
            } else {
                Err(error("GTK application did not start"))
            }
        }
        #[cfg(not(feature = "gtk4"))]
        {
            Err(error("GTK front end was not built"))
        }
    };

    stop.store(true, Ordering::Release);
    let _ = ipc.join();
    let _ = playback.audio.join();
    #[cfg(feature = "gtk4")]
    if let Some(worker) = visual_worker {
        let _ = worker.join();
    }
    #[cfg(feature = "sleep-inhibition")]
    if let Some(worker) = sleep_worker {
        let _ = worker.join();
    }
    #[cfg(feature = "remote-api")]
    if let Some(remote) = remote_worker {
        let _ = remote.join();
    }
    #[cfg(any(feature = "mpris", feature = "tray", feature = "notifications"))]
    if let Ok(desktop) = desktop {
        let until = std::time::Instant::now() + Duration::from_millis(250);
        while !desktop.is_finished() && std::time::Instant::now() < until {
            thread::sleep(Duration::from_millis(10));
        }
        if desktop.is_finished() {
            let _ = desktop.join();
        }
    }
    let saved = session_exit.finish_unattended(&player);
    let _ = player.apply(Command::Shutdown);
    signal_hook::low_level::unregister(term);
    signal_hook::low_level::unregister(int);

    #[cfg(target_os = "linux")]
    {
        // The ordinary exit path has already closed GTK. Surface a failed
        // checkpoint as a failed process exit, retaining its typed cause.
        // A later pre-close coordinator can instead consume this same result
        // before exit. Do not try a different or refreshed writer here.
        match (result, saved) {
            (Ok(()), Err(err)) => Err(err),
            (Err(err), Err(save_err)) => {
                eprintln!("deadbeef-rs: {save_err}");
                Err(err)
            }
            (result, Ok(())) => result,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        if let Err(err) = saved {
            eprintln!("deadbeef-rs: {err}");
        }
        result
    }
}

fn serve(server: Server, player: &Player, stop: &AtomicBool, raise: &AtomicBool) {
    while !stop.load(Ordering::Acquire) {
        match server.accept() {
            Ok(Some(mut client)) => {
                let reply = match client
                    .request()
                    .and_then(|req| handle(player, req, stop, raise))
                {
                    Ok(text) => Reply::Text(text),
                    Err(err) => Reply::Error(err.to_string()),
                };
                let _ = client.reply(reply);
            }
            Ok(None) | Err(_) => thread::sleep(Duration::from_millis(10)),
        }
    }
}

fn handle(
    player: &Player,
    request: Request,
    stop: &AtomicBool,
    raise: &AtomicBool,
) -> io::Result<String> {
    let state = player.snapshot();
    let head = state.playhead;
    let command = match request {
        Request::Status => {
            return Ok(match head.status {
                PlaybackStatus::Playing | PlaybackStatus::Buffering => "playing",
                PlaybackStatus::Paused => "paused",
                PlaybackStatus::Stopped => "stopped",
            }
            .into())
        }
        Request::Play => Command::Play,
        Request::Pause => Command::Pause,
        Request::Toggle => Command::Toggle,
        Request::Stop => Command::Stop,
        Request::Next => Command::Next,
        Request::Previous => Command::Prev,
        Request::Quit => {
            stop.store(true, Ordering::Release);
            return Ok(String::new());
        }
        Request::Raise => {
            raise.store(true, Ordering::Release);
            return Ok(String::new());
        }
        Request::Open { items, enqueue } => {
            open(player, items, enqueue)?;
            if !enqueue {
                raise.store(true, Ordering::Release);
            }
            return Ok(String::new());
        }
        Request::Seek { seconds, relative } => {
            if !head.seekable || head.rate_hz == 0 {
                return Err(error("current track cannot be seeked"));
            }
            let frames = seconds * f64::from(head.rate_hz);
            let target = if relative {
                SeekTarget::RelativeFrames(frames.round() as i64)
            } else {
                SeekTarget::AbsoluteFrames(frames.round() as u64)
            };
            Command::Seek {
                epoch: head.epoch,
                target,
            }
        }
        Request::Volume(Volume::Read) => {
            let percent = (head.linear_gain * 100.0).round();
            let db = 20.0 * head.linear_gain.log10();
            return Ok(format!("{percent:.0}% ({db:.2} dB)"));
        }
        Request::Volume(value) => {
            if !head.volume_writable {
                return Err(error("gain is locked for this output"));
            }
            let gain = match value {
                Volume::Read => unreachable!(),
                Volume::Percent(percent) => percent / 100.0,
                Volume::OffsetPercent(percent) => head.linear_gain + percent / 100.0,
                Volume::Decibels(db) => 10_f64.powf(db.min(0.0) / 20.0),
            };
            Command::SetGain(gain.clamp(0.0, 1.0))
        }
        Request::NowPlaying(format) => {
            let Some(track) = state.playing.as_deref() else {
                return Ok(String::new());
            };
            let source_rate = head
                .source_format
                .map(|format| format.rate)
                .or(track.sample_rate)
                .unwrap_or(head.rate_hz);
            let context = Context {
                track: Some(track),
                playing: head.status == PlaybackStatus::Playing,
                paused: head.status == PlaybackStatus::Paused,
                // The track range is still in source units even when audio
                // position is advancing on a converted PCM clock.
                position_frames: Some(playback::rescale_frames(
                    head.position_frames,
                    head.rate_hz,
                    source_rate,
                )),
                rate: source_rate,
                channels: head.source_format.map(|format| format.channels),
                playback_bitrate: head.source_file_kbps,
                ..Context::default()
            };
            return Ok(Program::compile(&format)?
                .render_with_observed_media(&context, head.source_codec)?
                .text);
        }
    };
    player.apply(command)?;
    Ok(String::new())
}

fn playlist(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ["json", "m3u", "m3u8", "pls", "xspf", "dbpl"]
                .iter()
                .any(|name| ext.eq_ignore_ascii_case(name))
        })
}

fn open(player: &Player, paths: Vec<String>, enqueue: bool) -> io::Result<()> {
    if paths.is_empty() {
        return Err(error("no input files"));
    }
    if !enqueue && paths.len() == 1 && playlist(Path::new(&paths[0])) {
        let autoplay = files::incoming_policy()?
            .autoplay_playlist_on_open
            .unwrap_or(true);
        let tab = files::open_playlist(player, Path::new(&paths[0]))?;
        if autoplay {
            player.play_first_entry_of_playlist(tab)?;
        }
        return Ok(());
    }
    let policy = files::incoming_policy()?;
    let mode = policy.mode(enqueue);
    let plan = player
        .plan_incoming_playlist(policy.target, mode)?
        .with_derived_name();
    let mut local = Vec::new();
    let mut remote = Vec::new();
    for uri in paths {
        if uri.starts_with("file:") {
            local.push(ddb_vfs::local_path(&uri)?);
        } else if uri.starts_with("http:") || uri.starts_with("https:") || uri.starts_with("zip:") {
            remote.push(ddb_playlist::uri_track(uri));
        } else {
            let path = PathBuf::from(&uri);
            if !path.is_absolute() {
                return Err(error("expected an absolute media path"));
            }
            local.push(path);
        }
    }
    let mut tracks = files::read_media_tracks(local)?;
    tracks.extend(remote);
    plan.commit(tracks)?;
    Ok(())
}

#[cfg(any(feature = "mpris", feature = "tray", feature = "notifications"))]
fn start_desktop(
    player: Arc<Player>,
    stop: Arc<AtomicBool>,
    raise: Arc<AtomicBool>,
    _headless: bool,
    #[cfg(feature = "notifications")] notifications: Option<notification_policy::Control>,
) -> io::Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("desktop-services".into())
        .spawn(move || {
            let raised = raise.clone();
            let stopped = stop.clone();
            let raise = Arc::new(move || raised.store(true, Ordering::Release));
            let quit = Arc::new(move || stopped.store(true, Ordering::Release));

            #[cfg(feature = "mpris")]
            let mpris =
                ddb_desktop::mpris::start(player.clone(), raise.clone(), quit.clone(), !_headless)
                    .ok();
            #[cfg(feature = "tray")]
            let tray = if _headless || !ddb_desktop::tray::watcher_present() {
                None
            } else {
                ddb_desktop::tray::Service::start(player.clone(), Default::default(), raise, quit)
                    .ok()
            };

            #[cfg(feature = "notifications")]
            let mut notice = None;
            #[cfg(feature = "notifications")]
            let mut notified = None;
            let events = player.subscribe(32);
            let mut previous = player.snapshot();
            while !stop.load(Ordering::Acquire) {
                let first = events.recv_timeout(Duration::from_millis(40)).ok();
                let next = player.snapshot();
                #[cfg(feature = "mpris")]
                if let Some(connection) = &mpris {
                    let _ = ddb_desktop::mpris::publish(connection, &previous, &next);
                    for event in first.into_iter().chain(events.try_iter().take(32)) {
                        if let ddb_core::Event::Seeked {
                            epoch,
                            position_frames,
                        } = event
                        {
                            let head = next.playhead;
                            if epoch == head.epoch {
                                let _ = ddb_desktop::mpris::seeked(
                                    connection,
                                    position_frames,
                                    head.rate_hz,
                                );
                            }
                        }
                    }
                }
                #[cfg(not(feature = "mpris"))]
                let _ = first;
                #[cfg(feature = "tray")]
                if let Some(tray) = &tray {
                    if previous.playhead.status != next.playhead.status {
                        tray.set_playback(next.playhead.status);
                    }
                }
                #[cfg(feature = "notifications")]
                if let (Some(control), Some(track)) = (&notifications, &next.playing) {
                    if next.playhead.status == PlaybackStatus::Playing {
                        if let Some(snapshot) =
                            control.for_playing_epoch(next.playhead.epoch, &mut notified)
                        {
                            if let Some(formatter) = snapshot.formatter() {
                                let text = formatter.render(track, next.playhead);
                                let cover =
                                    ddb_vfs::local_path(&track.key.uri).ok().and_then(|path| {
                                        let directory = path.parent()?;
                                        let allowed = directory.parent().unwrap_or(directory);
                                        match ddb_desktop::artwork::resolve(
                                            &path,
                                            allowed,
                                            ddb_desktop::artwork::DEFAULT_PRIORITY,
                                            || Ok(None),
                                        )? {
                                            ddb_desktop::artwork::Artwork::LocalFile(path) => {
                                                Some(path)
                                            }
                                            ddb_desktop::artwork::Artwork::Embedded(_) => None,
                                        }
                                    });
                                if control.still_current(&snapshot) && notice.is_none() {
                                    notice = ddb_desktop::notify::Notifications::new().ok();
                                }
                                if control.still_current(&snapshot)
                                    && notice.as_mut().is_some_and(|client| {
                                        client
                                            .now_playing(
                                                &text.title,
                                                &text.body,
                                                cover.as_deref(),
                                                -1,
                                            )
                                            .is_err()
                                    })
                                {
                                    // Try the desktop provider again on a
                                    // later track, not at every progress tick.
                                    notice = None;
                                }
                            }
                        }
                    }
                }
                previous = next;
            }
        })
}
