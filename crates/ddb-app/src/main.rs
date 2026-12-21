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
#[path = "shortcuts/services.rs"]
mod desktop_preferences;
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
mod runtime_profile;
// A headless server shares the final save but has no interactive recovery buttons.
#[cfg_attr(not(any(feature = "gtk4", test)), allow(dead_code))]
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
    ipc::{Connection, Reply, Server},
    Invocation, Output, PlaylistSelector, RepeatSetting, Request, ShuffleSetting, Volume,
};
use ddb_core::{
    tf::{Context, Program},
    Command, Control, PlaybackStatus, Player, SeekTarget,
};
use std::{
    env,
    io::{self, Read},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Duration,
};

fn main() -> ExitCode {
    match entry() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("deadbeef-ng: {e}");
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
        Invocation::Version => println!("deadbeef-ng {}", env!("CARGO_PKG_VERSION")),
        Invocation::ProbeAudio => audio_probe::print_inventory(),
        Invocation::Client(request) => {
            send_client(request, ddb_plugin_api::PortableSelection::DetectMarker)?
        }
        Invocation::PortableClient { request, portable } => send_client(request, portable)?,
        Invocation::Start {
            headless,
            portable,
            output,
            device,
            mut paths,
            remote,
        } => {
            let remote = prepare_remote(remote)?;
            qualify(&mut paths)?;
            let portable_root = runtime_profile::portable_root(&portable, true)?;
            let addr = runtime_profile::address(portable_root.as_deref())?;
            let server = match addr.listen() {
                Ok(server) => server,
                Err(e)
                    if e.kind() == io::ErrorKind::AddrInUse
                        && !headless
                        && remote.is_none()
                        && (output.is_none() || device.is_some()) =>
                {
                    if let Some(device) = device {
                        send_to_existing(&addr, Request::SelectOutput { backend: output, device })?;
                        if paths.is_empty() {
                            return Ok(());
                        }
                    }
                    let request = if paths.is_empty() {
                        Request::Raise
                    } else {
                        Request::Open { items: paths, enqueue: false }
                    };
                    return send_to_existing(&addr, request);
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
                portable_root,
            )?;
        }
    }
    Ok(())
}

fn send_to_existing(addr: &ddb_cli::ipc::Address, request: Request) -> io::Result<()> {
    for attempt in 0..20 {
        match addr.send(request.clone()) {
            Ok(reply) => return receive(reply),
            Err(error) if attempt < 19 && matches!(
                error.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) => thread::sleep(Duration::from_millis(25)),
            Err(error) => return Err(error),
        }
    }
    Err(error("running instance did not answer"))
}

fn send_client(
    mut request: Request,
    portable: ddb_plugin_api::PortableSelection,
) -> io::Result<()> {
    match &mut request {
        Request::Open { items, .. } | Request::QueuePlaylist { items, .. } => qualify(items)?,
        _ => {}
    }
    let root = runtime_profile::portable_root(&portable, false)?;
    receive(runtime_profile::address(root.as_deref())?.send(request)?)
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
    portable_root: Option<PathBuf>,
) -> io::Result<()> {
    #[cfg(feature = "gtk4")]
    if !headless {
        ddb_gtk4::initialize().map_err(|err| error(format!("cannot initialize GTK: {err}")))?;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let raise = Arc::new(AtomicBool::new(false));
    let window_commands = Arc::new(AtomicU8::new(0));
    let paths = if let Some(dir) = portable_root.as_deref() {
        Some(ddb_core::config::Paths::resolve(Some(dir))?)
    } else {
        ddb_core::config::Paths::resolve(None).ok()
    };
    let prefs = paths
        .as_ref()
        .map(|paths| ddb_core::config::Preferences::load(&paths.preferences))
        .transpose()?
        .unwrap_or_default();
    network::configure(&prefs);
    output_binding::publish_output_recovery_policy(output_binding::load_output_recovery_policy(
        &prefs,
    ));
    #[cfg(any(feature = "gtk4", feature = "scrobbling"))]
    let service_state_directory = paths
        .as_ref()
        .and_then(|paths| paths.session.parent())
        .map(Path::to_owned);
    #[cfg(feature = "tray")]
    let tray_settings = ddb_desktop::services::Settings::load(&prefs).unwrap_or_default();
    #[cfg(feature = "tray")]
    let tray_scroll = Arc::new(std::sync::Mutex::new(tray_settings.tray_scroll));
    #[cfg(all(feature = "tray", feature = "gtk4"))]
    let tray_close_enabled = Arc::new(AtomicBool::new(tray_settings.close_to_tray));
    #[cfg(feature = "tray")]
    let tray_available = Arc::new(AtomicBool::new(false));
    if let Some(path) = preferences::configured_soundfont(&prefs) {
        if let Err(error) = ddb_decoders::set_midi_soundfont(Some(path)) {
            eprintln!(
                "deadbeef-ng: configured SoundFont unavailable; using system discovery: {error}"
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
    } = session_startup::SessionStartup::load(state_path.clone());
    let session_exit = Arc::new(session_exit::SessionExit::new(
        session_save_target,
        session_notice,
    ));
    let player = Arc::new(player);
    let session_autosave = state_path
        .filter(|_| session_exit.has_target())
        .map(|path| session_startup::SessionAutosave::start(path, player.clone()))
        .transpose()
        .unwrap_or_else(|error| {
            eprintln!("deadbeef-ng: cannot start background session recovery: {error}");
            None
        });
    let statistics = paths
        .as_ref()
        .map(|paths| {
            runtime_profile::StatisticsWriter::start(
                player.clone(),
                paths.session.with_file_name("stats.json"),
            )
        })
        .transpose()
        .unwrap_or_else(|error| {
            eprintln!(
                "deadbeef-ng: statistics unavailable; the existing data was not replaced: {error}"
            );
            None
        });
    player.set_stop_after_policy(preferences::stop_after_policy(&prefs));
    let term = signal_hook::flag::register(signal_hook::consts::SIGTERM, stop.clone())?;
    let int = signal_hook::flag::register(signal_hook::consts::SIGINT, stop.clone())?;
    if !inputs.is_empty() {
        open(&player, inputs, false)?;
    } else if let Some(force_paused) = preferences::resume_requested(&prefs) {
        player.resume_saved(force_paused)?;
    }

    #[cfg(feature = "scrobbling")]
    let scrobbling = paths
        .as_ref()
        .zip(service_state_directory.as_ref())
        .and_then(|(paths, states)| {
            match ddb_desktop::scrobble::start(
                player.clone(),
                stop.clone(),
                paths.preferences.clone(),
                states.clone(),
            ) {
                Ok(service) => Some(service),
                Err(error) => {
                    eprintln!("deadbeef-ng: scrobbling unavailable: {error}");
                    None
                }
            }
        });
    #[cfg(feature = "sleep-inhibition")]
    let screen_lock = paths.as_ref().and_then(|paths| {
        match sleep::start_screen_lock(player.clone(), stop.clone(), paths.preferences.clone()) {
            Ok(worker) => Some(worker),
            Err(error) => {
                eprintln!("deadbeef-ng: screen lock monitoring unavailable: {error}");
                None
            }
        }
    });
    #[cfg(feature = "notifications")]
    let notifications = (!headless).then(|| notification_policy::Control::from_preferences(&prefs));
    #[cfg(any(feature = "mpris", feature = "tray", feature = "notifications"))]
    let desktop = start_desktop(
        player.clone(),
        stop.clone(),
        raise.clone(),
        headless,
        #[cfg(feature = "tray")]
        DesktopTray {
            scroll: tray_scroll.clone(),
            available: tray_available.clone(),
        },
        #[cfg(all(feature = "gtk4", target_os = "linux", any(feature = "mpris", feature = "notifications")))]
        paths.as_ref().and_then(|paths| {
            artwork_cache_directory(portable_root.as_deref())
                .map(|cache| (paths.preferences.clone(), cache))
        }),
        #[cfg(feature = "notifications")]
        notifications.clone(),
    );
    #[cfg(feature = "hotkeys")]
    let hotkeys = if headless {
        None
    } else {
        shortcuts::start(&prefs, player.clone(), stop.clone())
    };
    #[cfg(feature = "gtk4")]
    let (visual, visual_feed, visual_worker) = if headless {
        (None, None, None)
    } else {
        match visualization::attach(stop.clone()) {
            Ok((lens, feed, worker)) => (Some(lens), Some(feed), Some(worker)),
            Err(err) => {
                eprintln!("deadbeef-ng: cannot start visual analysis: {err}");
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
    #[cfg(feature = "gtk4")]
    let output_handoff = playback.output_routes
        .map(output_handoff::OutputHandoff::new)
        .transpose()?
        .map(Arc::new);
    #[cfg(feature = "gtk4")]
    let local_output: Option<Box<LocalOutputSelector>> = output_handoff.clone()
        .zip(paths.as_ref().map(|paths| paths.preferences.clone()))
        .map(|(handoff, preferences)| {
            Box::new(move |player: &Player, backend, device: &str| {
                let prefs = ddb_core::config::Preferences::load(&preferences)?;
                handoff.select_explicit(player, &prefs, backend, device)
            }) as Box<LocalOutputSelector>
        });
    #[cfg(not(feature = "gtk4"))]
    let local_output: Option<Box<LocalOutputSelector>> = None;
    let (import_sender, import_worker) = start_local_imports(
        player.clone(), stop.clone(), raise.clone(),
    )?;
    let stop_ipc = stop.clone();
    let raise_ipc = raise.clone();
    let ipc_player = player.clone();
    let ipc_window_commands = (!headless).then(|| window_commands.clone());
    let ipc = thread::Builder::new()
        .name("local-control".into())
        .spawn(move || {
            serve(
                server,
                &ipc_player,
                &stop_ipc,
                &raise_ipc,
                ipc_window_commands.as_deref(),
                local_output.as_deref(),
                &import_sender,
            )
        })?;

    #[cfg(feature = "remote-api")]
    let remote_worker =
        _remote.and_then(|remote| match remote.start(player.clone(), stop.clone()) {
            Ok(worker) => Some(worker),
            Err(err) => {
                eprintln!("deadbeef-ng: could not start remote control: {err}");
                None
            }
        });

    #[cfg(feature = "sleep-inhibition")]
    let sleep_enabled = Arc::new(AtomicBool::new(preferences::prevent_sleep(&prefs)));
    #[cfg(feature = "sleep-inhibition")]
    let sleep_worker = match sleep::start(player.clone(), stop.clone(), sleep_enabled.clone()) {
        Ok(worker) => Some(worker),
        Err(err) => {
            eprintln!("deadbeef-ng: sleep inhibition unavailable: {err}");
            None
        }
    };

    #[cfg(feature = "gtk4")]
    if let (Some(bridge), Some(paths)) = (&playback.abx, &paths) {
        bridge.set_preset_preferences(paths.preferences.clone());
    }

    let result = if headless {
        while !stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    } else {
        #[cfg(feature = "gtk4")]
        {
            let bookmark_available = playback.bookmarks.is_some();
            let front = files::GtkFiles::new(player.clone())
                .with_startup_output(selected)
                .with_session_exit(session_exit.clone())
                .with_service_paths(service_state_directory.clone(), portable_root.clone());
            #[cfg(feature = "tray")]
            let front = front
                .with_tray_scroll(tray_scroll.clone())
                .with_tray_close(tray_close_enabled, tray_available);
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
                let settings = settings.with_output_handoff(if no_cli_output {
                    output_handoff
                } else {
                    None
                });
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
                    library_thumb_cache_directory(portable_root.as_deref()),
                    &prefs,
                    stop.clone(),
                    player.clone(),
                ))
            } else {
                front
            };
            let front = Arc::new(front);
            let code = ddb_gtk4::run_with_window_commands(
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
                window_commands,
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
    join_local_imports(import_worker);
    #[cfg(feature = "hotkeys")]
    if let Some(hotkeys) = hotkeys {
        shortcuts::join(hotkeys);
    }
    let _ = playback.audio.join();
    if let Some(statistics) = statistics {
        if let Err(error) = statistics.finish() {
            eprintln!("deadbeef-ng: could not save play statistics: {error}");
        }
    }
    #[cfg(feature = "gtk4")]
    if let Some(worker) = visual_worker {
        let _ = worker.join();
    }
    #[cfg(feature = "sleep-inhibition")]
    if let Some(worker) = sleep_worker {
        let _ = worker.join();
    }
    #[cfg(feature = "scrobbling")]
    if let Some(service) = scrobbling {
        service.join();
    }
    #[cfg(feature = "sleep-inhibition")]
    if let Some(worker) = screen_lock {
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
    if let Some(recovery) = session_autosave {
        recovery.finish();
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
                eprintln!("deadbeef-ng: {save_err}");
                Err(err)
            }
            (result, Ok(())) => result,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        if let Err(err) = saved {
            eprintln!("deadbeef-ng: {err}");
        }
        result
    }
}

type LocalOutputSelector = dyn Fn(&Player, Option<Output>, &str) -> io::Result<()> + Send + Sync;

struct ImportWork {
    client: Connection,
    action: ImportAction,
}

enum ImportAction {
    Open {
        items: Vec<String>,
        enqueue: bool,
        active: Option<(ddb_plugin_api::PlaylistId, u64)>,
    },
    Queue {
        tab: ddb_plugin_api::PlaylistId,
        revision: u64,
        items: Vec<String>,
    },
}

fn active_revision(state: &ddb_core::Snapshot) -> Option<(ddb_plugin_api::PlaylistId, u64)> {
    state.tabs.iter().find(|tab| Some(tab.id) == state.active).map(|tab| (tab.id, tab.revision))
}

fn import_checkpoint(stop: &AtomicBool) -> io::Result<()> {
    if stop.load(Ordering::Acquire) {
        Err(io::Error::new(io::ErrorKind::Interrupted, "Player is shutting down; import cancelled."))
    } else {
        Ok(())
    }
}

fn start_local_imports(
    player: Arc<Player>, stop: Arc<AtomicBool>, raise: Arc<AtomicBool>,
) -> io::Result<(mpsc::SyncSender<ImportWork>, thread::JoinHandle<()>)> {
    let (sender, work) = mpsc::sync_channel::<ImportWork>(2);
    let worker = thread::Builder::new().name("local-media-import".into()).spawn(move || {
        while let Ok(ImportWork { mut client, action }) = work.recv() {
            let result = (|| {
                import_checkpoint(&stop)?;
                match action {
                    ImportAction::Open { items, enqueue, active } => {
                        if active_revision(&player.snapshot()) != active {
                            return Err(error("The active playlist changed before import; send the files again."));
                        }
                        open_with_checkpoint(&player, items, enqueue, || import_checkpoint(&stop))?;
                        if !enqueue { raise.store(true, Ordering::Release); }
                    }
                    ImportAction::Queue { tab, revision, items } => {
                        queue_import(&player, tab, revision, items, || import_checkpoint(&stop))?;
                    }
                }
                Ok(String::new())
            })();
            let _ = client.reply(command_reply(result));
        }
    })?;
    Ok((sender, worker))
}

fn join_local_imports(worker: thread::JoinHandle<()>) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !worker.is_finished() && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    if worker.is_finished() {
        let _ = worker.join();
    } else {
        // A stalled filesystem call cannot be cancelled by Rust. The worker
        // sees shutdown at the next checkpoint and must not publish new work.
        eprintln!("deadbeef-ng: media import has not acknowledged shutdown");
    }
}

fn command_reply(result: io::Result<String>) -> Reply {
    match result {
        Ok(text) => Reply::Text(text),
        Err(error) => Reply::Error(error.to_string()),
    }
}

fn enqueue_import(mut client: Connection, action: ImportAction, imports: &mpsc::SyncSender<ImportWork>) {
    match imports.try_send(ImportWork { client, action }) {
        Ok(()) => {}
        Err(mpsc::TrySendError::Full(work)) => {
            client = work.client;
            let _ = client.reply(Reply::Error("The media import queue is full; try again shortly.".into()));
        }
        Err(mpsc::TrySendError::Disconnected(work)) => {
            client = work.client;
            let _ = client.reply(Reply::Error("The media import service has stopped.".into()));
        }
    }
}

fn serve(
    server: Server,
    player: &Player,
    stop: &AtomicBool,
    raise: &AtomicBool,
    window_commands: Option<&AtomicU8>,
    local_output: Option<&LocalOutputSelector>,
    imports: &mpsc::SyncSender<ImportWork>,
) {
    while !stop.load(Ordering::Acquire) {
        match server.accept() {
            Ok(Some(mut client)) => match client.request() {
                Ok(Request::Open { items, enqueue }) => {
                    let active = active_revision(&player.snapshot());
                    enqueue_import(client, ImportAction::Open { items, enqueue, active }, imports);
                }
                Ok(Request::QueuePlaylist { playlist, items }) => {
                    let state = player.snapshot();
                    match selected_playlist(&state, &playlist) {
                        Ok(tab) => enqueue_import(client, ImportAction::Queue {
                            tab: tab.id, revision: tab.revision, items,
                        }, imports),
                        Err(error) => { let _ = client.reply(Reply::Error(error.to_string())); }
                    }
                }
                Ok(request) => {
                    let reply = command_reply(handle(player, request, stop, raise, window_commands, local_output));
                    let _ = client.reply(reply);
                }
                Err(error) => { let _ = client.reply(Reply::Error(error.to_string())); }
            },
            Ok(None) | Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
}

fn handle(
    player: &Player,
    request: Request,
    stop: &AtomicBool,
    raise: &AtomicBool,
    window_commands: Option<&AtomicU8>,
    local_output: Option<&LocalOutputSelector>,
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
        Request::SelectOutput { backend, device } => {
            let select = local_output
                .ok_or_else(|| error("Output changes are unavailable in this running session."))?;
            select(player, backend, &device)?;
            return Ok(format!("Applied output {device}"));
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
        Request::StartStop => {
            if head.status == PlaybackStatus::Stopped {
                Command::Play
            } else {
                Command::Stop
            }
        }
        Request::ResumeIfPaused => {
            if head.status != PlaybackStatus::Paused {
                return Ok(String::new());
            }
            Command::Play
        }
        Request::Hide | Request::ToggleWindow => {
            let subject = window_commands.ok_or_else(|| error("No GTK window is running."))?;
            subject.store(
                if matches!(request, Request::Hide) {
                    1
                } else {
                    2
                },
                Ordering::Release,
            );
            return Ok(String::new());
        }
        Request::RemoveFromQueue(position) => Command::EditPlaybackQueue {
            expected: state.queue.clone(),
            edit: ddb_core::QueueChange::Remove {
                positions: vec![position],
            },
        },
        Request::SelectPlaylist(selector) => {
            let tab = selected_playlist(&state, &selector)?;
            player.activate_playlist(tab.id)?;
            return Ok(String::new());
        }
        Request::ActivePlaylist => {
            let active = state
                .tabs
                .iter()
                .enumerate()
                .find(|(_, tab)| Some(tab.id) == state.active);
            return Ok(active.map_or_else(String::new, |(index, tab)| {
                format!("{}\t{}", index + 1, tab.title)
            }));
        }
        Request::QueuePlaylist { .. } | Request::Open { .. } => {
            return Err(error("Media imports must use the background import service."));
        }
        Request::SetShuffle(setting) => {
            use ddb_core::ShuffleMode;
            Command::SetShuffle(match setting {
                ShuffleSetting::Off => ShuffleMode::None,
                ShuffleSetting::Tracks => ShuffleMode::Tracks,
                ShuffleSetting::Albums => ShuffleMode::Albums,
                ShuffleSetting::Folders => ShuffleMode::Folders,
                ShuffleSetting::Random => ShuffleMode::RandomTracks,
                ShuffleSetting::AllPlaylists => ShuffleMode::AllPlaylists,
            })
        }
        Request::SetRepeat(setting) => {
            use ddb_core::LoopMode;
            Command::SetLoop(match setting {
                RepeatSetting::Off => LoopMode::None,
                RepeatSetting::Track => LoopMode::Track,
                RepeatSetting::Album => LoopMode::Album,
                RepeatSetting::Playlist => LoopMode::Playlist,
            })
        }
        Request::Raise => {
            raise.store(true, Ordering::Release);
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
            let percent = Volume::display_percent(head.linear_gain).round();
            let db = Volume::display_db(head.linear_gain);
            return Ok(format!("{percent:.0}% ({db:.2} dB)"));
        }
        Request::Volume(value) => {
            if !head.volume_writable {
                return Err(error("gain is locked for this output"));
            }
            let gain = value
                .resolve(head.linear_gain)
                .map_err(io::Error::other)?
                .ok_or_else(|| error("Invalid volume command."))?;
            Command::SetGain(gain)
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
                statistics: Some(player.track_statistics(&track.key)),
                bits_per_sample: head.source_format.map(|source| match source.encoding {
                    ddb_plugin_api::Encoding::S32 { valid_bits } => valid_bits,
                    ddb_plugin_api::Encoding::F32 => 32,
                    ddb_plugin_api::Encoding::DsdMsb => 1,
                }),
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

fn selected_playlist<'a>(
    snapshot: &'a ddb_core::Snapshot,
    selector: &PlaylistSelector,
) -> io::Result<&'a ddb_core::TabSnapshot> {
    match selector {
        PlaylistSelector::Index(index) => snapshot
            .tabs
            .get(*index)
            .ok_or_else(|| error("No playlist has that index.")),
        PlaylistSelector::Name(name) => {
            let mut hits = snapshot.tabs.iter().filter(|tab| tab.title == *name);
            let first = hits
                .next()
                .ok_or_else(|| error("No playlist has that name."))?;
            if hits.next().is_some() {
                return Err(error(
                    "More than one playlist has that name; enter the index.",
                ));
            }
            Ok(first)
        }
    }
}

fn is_file_uri(uri: &str) -> bool {
    uri.split_once(':').is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("file"))
}

fn local_input(uri: &str) -> io::Result<PathBuf> {
    let path = if is_file_uri(uri) { ddb_vfs::local_path(uri)? } else { PathBuf::from(uri) };
    if !path.is_absolute() { return Err(error("expected an absolute media path")); }
    Ok(path)
}

fn playlist_format(path: &Path) -> Option<ddb_playlist::Format> {
    ddb_playlist::Format::from_name(path.to_str()?).ok()
}

#[cfg(feature = "gtk4")]
fn playlist(path: &Path) -> bool {
    playlist_format(path).is_some()
}

fn open(player: &Player, paths: Vec<String>, enqueue: bool) -> io::Result<()> {
    open_with_checkpoint(player, paths, enqueue, || Ok(()))
}

fn open_with_checkpoint(
    player: &Player, paths: Vec<String>, enqueue: bool, mut checkpoint: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    use ddb_core::{IncomingPlaylistMode, IncomingPlaylistTarget};

    checkpoint()?;
    let [first, ..] = paths.as_slice() else { return Err(error("no input files")); };
    let policy = files::incoming_policy()?;
    if !enqueue && paths.len() == 1 {
        let autoplay = policy.autoplay_playlist_on_open.unwrap_or(true);
        if network::is_radio_uri(first) {
            if let Ok(format) = ddb_playlist::Format::from_name(first) {
                let plan = player.plan_incoming_playlist(
                    IncomingPlaylistTarget::New,
                    if autoplay { IncomingPlaylistMode::ReplaceAndPlay } else { IncomingPlaylistMode::Append },
                )?.with_derived_name();
                let tracks = read_http_playlist(first, format, &mut checkpoint)?;
                checkpoint()?;
                plan.commit(tracks)?;
                return Ok(());
            }
        } else if !first.starts_with("zip:") {
            let path = local_input(first)?;
            if playlist_format(&path).is_some() {
                let tab = files::open_playlist_checked(player, &path, &mut checkpoint)?;
                checkpoint()?;
                if autoplay { player.play_first_entry_of_playlist(tab)?; }
                return Ok(());
            }
        }
    }
    let mode = policy.mode(enqueue);
    let plan = player.plan_incoming_playlist(policy.target, mode)?.with_derived_name();
    let tracks = read_input_tracks(paths, &mut checkpoint)?;
    checkpoint()?;
    plan.commit(tracks)?;
    Ok(())
}

fn queue_import(
    player: &Player, tab: ddb_plugin_api::PlaylistId, revision: u64, items: Vec<String>,
    mut checkpoint: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    let tracks = read_input_tracks(items, &mut checkpoint)?;
    checkpoint()?;
    let entries = player.append_reviewed_tracks(tab, revision, tracks)?;
    let ids: Vec<_> = entries.into_iter().map(|entry| entry.id).collect();
    if !ids.is_empty() { player.enqueue(&ids)?; }
    Ok(())
}

fn read_http_playlist(
    uri: &str, format: ddb_playlist::Format, checkpoint: &mut impl FnMut() -> io::Result<()>,
) -> io::Result<Vec<ddb_plugin_api::Track>> {
    use ddb_plugin_api::PlaylistFormat;
    const MAX_BYTES: usize = 8 * 1024 * 1024;
    const MAX_TRACKS: usize = 50_000;
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let (mut media, origin) = network::open_http_playlist(uri)?;
    if media.byte_len().is_some_and(|length| length > MAX_BYTES as u64) {
        return Err(error("Network playlist exceeds the download size limit."));
    }
    let mut bytes = Vec::new();
    let mut buffer = [0; 16 * 1024];
    loop {
        checkpoint()?;
        if std::time::Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "Network playlist download timed out."));
        }
        let got = match media.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            other => other?,
        };
        if got == 0 { break; }
        if bytes.len() + got > MAX_BYTES {
            return Err(error("Network playlist exceeds the download size limit."));
        }
        bytes.extend_from_slice(&buffer[..got]);
    }
    if matches!(format, ddb_playlist::Format::M3u8)
        && bytes.split(|&byte| byte == b'\n').any(|line| line.starts_with(b"#EXT-X-"))
    {
        // HLS is one stream, not a list of independent media segments.
        return Ok(vec![ddb_playlist::uri_track(uri)]);
    }
    let tracks = format.import(&bytes, &origin)?;
    if tracks.len() > MAX_TRACKS { return Err(error("Network playlist exceeds the track limit.")); }
    if tracks.iter().any(|track| {
        ddb_vfs::Vfs::validate_http_uri(&track.key.uri).is_err()
            || track.cue.as_ref().is_some_and(|cue| ddb_vfs::Vfs::validate_http_uri(&cue.sheet_uri).is_err())
    }) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Network playlists may only reference HTTP(S) media.",
        ));
    }
    Ok(tracks)
}

fn read_input_tracks(
    paths: Vec<String>, checkpoint: &mut impl FnMut() -> io::Result<()>,
) -> io::Result<Vec<ddb_plugin_api::Track>> {
    if paths.is_empty() { return Err(error("no input files")); }
    let mut local = Vec::new();
    let mut tracks = Vec::new();
    for uri in paths {
        checkpoint()?;
        if network::is_radio_uri(&uri) || uri.starts_with("zip:") {
            tracks.extend(files::read_media_tracks_checked(std::mem::take(&mut local), |_| checkpoint())?);
            if let Some(format) = network::is_radio_uri(&uri).then(|| ddb_playlist::Format::from_name(&uri).ok()).flatten() {
                tracks.extend(read_http_playlist(&uri, format, checkpoint)?);
            } else {
                tracks.push(ddb_playlist::uri_track(uri));
            }
        } else {
            local.push(local_input(&uri)?);
        }
    }
    tracks.extend(files::read_media_tracks_checked(local, |_| checkpoint())?);
    Ok(tracks)
}

#[cfg(all(feature = "gtk4", target_os = "linux", any(feature = "mpris", feature = "notifications")))]
fn artwork_cache_directory(portable: Option<&Path>) -> Option<PathBuf> {
    if let Some(root) = portable {
        return Some(root.join("cache").join("album-artwork"));
    }
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|path| path.join(".cache"))
        })
        .map(|root| root.join("deadbeef-ng").join("album-artwork"))
}

#[cfg(feature = "medialib")]
fn library_thumb_cache_directory(portable: Option<&Path>) -> Option<PathBuf> {
    if let Some(root) = portable {
        return Some(root.join("cache").join("library-thumbs"));
    }
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|path| path.join(".cache"))
        })
        .map(|root| root.join("deadbeef-ng").join("library-thumbs"))
}

#[cfg(feature = "tray")]
struct DesktopTray {
    scroll: Arc<std::sync::Mutex<ddb_plugin_api::TrayScrollAction>>,
    available: Arc<AtomicBool>,
}

#[cfg(any(feature = "mpris", feature = "tray", feature = "notifications"))]
fn start_desktop(
    player: Arc<Player>,
    stop: Arc<AtomicBool>,
    raise: Arc<AtomicBool>,
    _headless: bool,
    #[cfg(feature = "tray")] tray_state: DesktopTray,
    #[cfg(all(feature = "gtk4", target_os = "linux", any(feature = "mpris", feature = "notifications")))] artwork_paths: Option<(PathBuf, PathBuf)>,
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
            let art_state = ddb_desktop::mpris::ArtState::default();
            #[cfg(feature = "mpris")]
            let mpris = ddb_desktop::mpris::start_with_art(
                player.clone(),
                raise.clone(),
                quit.clone(),
                !_headless,
                art_state.clone(),
            )
            .ok();
            #[cfg(all(feature = "gtk4", target_os = "linux", any(feature = "mpris", feature = "notifications")))]
            let artwork = artwork_paths.and_then(|paths| {
                front_cover::ArtworkWorker::start().ok().map(|worker| (worker, paths))
            });
            #[cfg(all(feature = "gtk4", target_os = "linux", any(feature = "mpris", feature = "notifications")))]
            let mut requested_art = None;
            #[cfg(all(feature = "gtk4", target_os = "linux", any(feature = "mpris", feature = "notifications")))]
            let mut cover_path = None::<PathBuf>;
            #[cfg(all(feature = "notifications", feature = "gtk4", target_os = "linux"))]
            let mut cover_wait = None::<std::time::Instant>;
            #[cfg(feature = "tray")]
            let mut last_scroll = *tray_state
                .scroll
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            #[cfg(feature = "tray")]
            let tray = if _headless {
                None
            } else {
                let settings = ddb_desktop::tray::Settings {
                    scroll: last_scroll.into(),
                    ..Default::default()
                };
                ddb_desktop::tray::Service::start_monitored(
                    player.clone(),
                    settings,
                    raise,
                    quit,
                    tray_state.available,
                )
                .ok()
            };

            #[cfg(feature = "notifications")]
            let mut notice = None::<ddb_desktop::notify::Notifications>;
            #[cfg(feature = "notifications")]
            let mut notified = None;
            #[cfg(all(feature = "notifications", feature = "gtk4", target_os = "linux"))]
            let mut notice_waiting_for_art: Option<(u64, Arc<notification_policy::Snapshot>)> = None;
            let events = player.subscribe(32);
            let mut previous = player.snapshot();
            while !stop.load(Ordering::Acquire) {
                let mut wait = Duration::from_millis(500);
                #[cfg(all(feature = "notifications", feature = "gtk4", target_os = "linux"))]
                if let Some(limit) = cover_wait {
                    wait = limit
                        .saturating_duration_since(std::time::Instant::now())
                        .min(wait);
                }
                let first = events.recv_timeout(wait).ok();
                let next = player.snapshot();
                #[cfg(all(feature = "gtk4", target_os = "linux", any(feature = "mpris", feature = "notifications")))]
                if let Some((worker, (preferences, cache))) = &artwork {
                    let identity = next.playhead.entry.zip(next.playing.as_ref()).map(|(id, track)| {
                        (next.playhead.epoch, id, track.key.clone())
                    });
                    if identity != requested_art {
                        requested_art = identity;
                        cover_path = None;
                        #[cfg(all(feature = "notifications", feature = "gtk4", target_os = "linux"))]
                        { cover_wait = None; }
                        if let (Some((epoch, entry, _)), Some(track)) = (&requested_art, &next.playing) {
                            if let Ok(settings) = ddb_core::config::Preferences::load(preferences)
                                .and_then(|prefs| ddb_desktop::services::Settings::load(&prefs))
                            {
                                worker.request(*epoch, *entry, track.clone(), settings, cache.clone());
                                #[cfg(all(feature = "notifications", feature = "gtk4", target_os = "linux"))]
                                { cover_wait = Some(std::time::Instant::now() + Duration::from_millis(300)); }
                            }
                        }
                    }
                    if let Some(update) = worker.take().filter(|update| {
                        requested_art.as_ref().is_some_and(|(epoch, entry, key)| {
                            *epoch == update.epoch && *entry == update.entry && *key == update.key
                        })
                    }) {
                        cover_path = update.path;
                        #[cfg(feature = "mpris")]
                        if let Some(connection) = &mpris {
                            let _ = ddb_desktop::mpris::publish_art(
                                connection,
                                &art_state,
                                &next,
                                cover_path.as_deref().and_then(ddb_desktop::artwork::file_url),
                            );
                        }
                        #[cfg(all(feature = "notifications", feature = "gtk4", target_os = "linux"))]
                        { cover_wait = None; }
                    }
                }
                #[cfg(feature = "mpris")]
                if let Some(connection) = &mpris {
                    let _ = ddb_desktop::mpris::publish_with_art(connection, &previous, &next, &art_state);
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
                    let scroll = *tray_state
                        .scroll
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if scroll != last_scroll {
                        tray.set_scroll(scroll);
                        last_scroll = scroll;
                    }
                    if previous.playhead.status != next.playhead.status {
                        tray.set_playback(next.playhead.status);
                    }
                }
                #[cfg(feature = "notifications")]
                if let (Some(control), Some(track)) = (&notifications, &next.playing) {
                    #[cfg(all(feature = "gtk4", target_os = "linux"))]
                    let artwork_ready = cover_wait.is_none_or(|limit| std::time::Instant::now() >= limit);
                    #[cfg(not(all(feature = "gtk4", target_os = "linux")))]
                    let artwork_ready = true;
                    #[cfg(all(feature = "gtk4", target_os = "linux"))]
                    if notice_waiting_for_art
                        .as_ref()
                        .is_some_and(|(epoch, policy)| {
                            *epoch != next.playhead.epoch || !control.still_current(policy)
                        })
                    {
                        notice_waiting_for_art = None;
                    }
                    #[cfg(all(feature = "gtk4", target_os = "linux"))]
                    if let (Some(cover), Some(client)) = (cover_path.as_deref(), notice.as_mut()) {
                        if let Some((_, policy)) = notice_waiting_for_art.take() {
                            if let Some(formatter) = policy.formatter() {
                                let text = formatter.render(track, next.playhead);
                                // The notification client replaces the current
                                // ID; this adds the cover without creating a second bubble.
                                let _ = client.now_playing(&text.title, &text.body, Some(cover), -1);
                            }
                        }
                    }
                    if artwork_ready && next.playhead.status == PlaybackStatus::Playing {
                        if let Some(snapshot) =
                            control.for_playing_epoch(next.playhead.epoch, &mut notified)
                        {
                            if let Some(formatter) = snapshot.formatter() {
                                let text = formatter.render(track, next.playhead);
                                #[cfg(all(feature = "gtk4", target_os = "linux"))]
                                let cover = cover_path.as_deref();
                                #[cfg(not(all(feature = "gtk4", target_os = "linux")))]
                                let cover = None;
                                if control.still_current(&snapshot) && notice.is_none() {
                                    notice = ddb_desktop::notify::Notifications::new().ok();
                                }
                                if control.still_current(&snapshot) {
                                    if let Some(client) = notice.as_mut() {
                                        if client.now_playing(&text.title, &text.body, cover, -1).is_err() {
                                            // Try the provider again on a later track.
                                            notice = None;
                                        } else {
                                            #[cfg(all(feature = "gtk4", target_os = "linux"))]
                                            if cover.is_none() && cover_wait.is_some() {
                                                notice_waiting_for_art =
                                                    Some((next.playhead.epoch, snapshot));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                previous = next;
            }
        })
}

#[cfg(test)]
mod incoming_uri_tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
    };

    #[test]
    fn file_playlist_uri_is_decoded_before_format_detection() -> io::Result<()> {
        let path = local_input("file:///tmp/music%20%C3%A9.m3u8")?;
        assert_eq!(path, Path::new("/tmp/music é.m3u8"));
        assert_eq!(playlist_format(&path), Some(ddb_playlist::Format::M3u8));
        Ok(())
    }

    #[test]
    fn network_playlist_uses_redirect_origin_and_never_accepts_local_references() -> io::Result<()> {
        let server = TcpListener::bind("127.0.0.1:0")?;
        let origin = format!("http://{}", server.local_addr()?);
        let worker = thread::spawn(move || -> io::Result<()> {
            for (expected, body) in [
                ("/entry.m3u", None),
                ("/library/list.m3u", Some("#EXTM3U\nsong.flac\n")),
                ("/private.m3u", Some("#EXTM3U\nfile:///tmp/private.flac\n")),
            ] {
                let (mut socket, _) = server.accept()?;
                socket.set_read_timeout(Some(Duration::from_secs(2)))?;
                let mut request = BufReader::new(&socket);
                let mut line = String::new();
                request.read_line(&mut line)?;
                assert!(line.starts_with(&format!("GET {expected} ")), "{line}");
                while {
                    line.clear();
                    request.read_line(&mut line)? != 0 && !line.trim().is_empty()
                } {}
                if let Some(body) = body {
                    write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())?;
                } else {
                    socket.write_all(b"HTTP/1.1 302 Found\r\nLocation: /library/list.m3u\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
                }
            }
            Ok(())
        });
        let tracks = read_http_playlist(&format!("{origin}/entry.m3u"), ddb_playlist::Format::M3u, &mut || Ok(()))?;
        assert_eq!(tracks[0].key.uri, format!("{origin}/library/song.flac"));
        assert!(matches!(read_http_playlist(
            &format!("{origin}/private.m3u"), ddb_playlist::Format::M3u, &mut || Ok(()),
        ), Err(error) if error.kind() == io::ErrorKind::PermissionDenied));
        worker.join().unwrap()?;
        Ok(())
    }
}
