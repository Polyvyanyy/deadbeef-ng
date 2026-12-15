use ddb_output_alsa::AlsaOutput;
use ddb_plugin_api::{
    AlsaRoute, AudioOutput, BitOrder, DsdWord, OutputError, Render, RenderReport, WireEncoding,
    WireFormat,
};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::{self, Command},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const FIXTURE: &str = "DDB_ALSA_DIRECT_TEST_FIXTURE";
const FRAMES: usize = 803;

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn scratch() -> Scratch {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let dir = env::temp_dir().join(format!(
        "ddb-alsa-direct-{}-{}",
        process::id(),
        now.as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    Scratch(dir)
}

fn config(kind: &str) -> String {
    let body = match kind {
        "Plug" => {
            r#"type plug
    slave { pcm "private_capture" format S16_LE channels 1 rate 176400 }
    route_policy copy"#
        }
        "File" => {
            r#"type file
    slave.pcm "null"
    file "rejected.raw"
    format "raw""#
        }
        "Null" => "type null",
        _ => panic!("unexpected fixture type"),
    };
    format!(
        r#"
pcm.null {{ type null }}
pcm.private_capture {{
    type file
    slave.pcm "null"
    file "rejected.raw"
    format "raw"
}}
pcm.reference {{
    type file
    slave.pcm "null"
    file "reference.raw"
    format "raw"
}}
pcm.!default {{
    type file
    slave.pcm "null"
    file "unexpected-default.raw"
    format "raw"
}}
pcm.hw {{
    @args [ CARD DEV ]
    @args.CARD {{ type string default "QA" }}
    @args.DEV {{ type integer default 0 }}
    {body}
}}
"#
    )
}

#[test]
fn strict_rejects_software_aliases_without_rendering_and_preserves_pcm() {
    if let Ok(kind) = env::var(FIXTURE) {
        private_alsa_fixture(&kind);
        return;
    }
    let scratch = scratch();
    for kind in ["Plug", "File", "Null"] {
        let dir = scratch.0.join(kind);
        fs::create_dir(&dir).unwrap();
        let path = dir.join("alsa.conf");
        fs::write(&path, config(kind)).unwrap();
        // libasound caches its configuration per process. Do not mutate the
        // environment of unrelated tests, or use the host ALSA configuration.
        let output = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "strict_rejects_software_aliases_without_rendering_and_preserves_pcm",
                "--nocapture",
            ])
            .current_dir(&dir)
            .env(FIXTURE, kind)
            .env("ALSA_CONFIG_PATH", path)
            .env("ALSA_CONFIG_DIR", &dir)
            .env("HOME", &dir)
            .env("XDG_CONFIG_HOME", &dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{kind} fixture failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }
}

fn wire(encoding: WireEncoding, rate: u32) -> WireFormat {
    WireFormat {
        rate,
        channels: 2,
        channel_mask: 3,
        encoding,
    }
}

struct Finite {
    format: WireFormat,
    submitted: Arc<AtomicUsize>,
    remaining: usize,
}

impl Render for Finite {
    fn format(&self) -> WireFormat {
        self.format
    }

    fn render(&mut self, dst: &mut [u8]) -> RenderReport {
        let stride = self.format.frame_bytes();
        let frames = (dst.len() / stride).min(self.remaining);
        dst[..frames * stride].fill(0x2a);
        self.remaining -= frames;
        self.submitted.fetch_add(frames, Ordering::Release);
        RenderReport {
            output_frames: frames,
            media_frames: frames,
            eof: self.remaining == 0,
        }
    }
}

fn render(wire: WireFormat, submitted: &Arc<AtomicUsize>) -> Box<dyn Render> {
    Box::new(Finite {
        format: wire,
        submitted: submitted.clone(),
        remaining: FRAMES,
    })
}

fn private_alsa_fixture(kind: &str) {
    assert!(["Plug", "File", "Null"].contains(&kind));
    assert_eq!(
        Path::new(&env::var_os("ALSA_CONFIG_PATH").unwrap()),
        env::current_dir().unwrap().join("alsa.conf")
    );
    assert_eq!(fs::read_to_string("alsa.conf").unwrap(), config(kind));

    let submitted = Arc::new(AtomicUsize::new(0));
    let mut output = AlsaOutput::default();
    assert_eq!(output.alsa_route(), None);
    let requests = [
        wire(WireEncoding::DopS32Le, 176_400),
        wire(WireEncoding::Dop24PackedLe, 176_400),
        wire(
            WireEncoding::NativeDsd {
                word: DsdWord::U32Be,
                order: BitOrder::MsbFirst,
            },
            88_200,
        ),
        wire(
            WireEncoding::NativeDsd {
                word: DsdWord::U32Le,
                order: BitOrder::MsbFirst,
            },
            88_200,
        ),
        wire(WireEncoding::S32Le, 176_400),
    ];
    for requested in requests {
        output.hardware_only = !requested.is_passthrough();
        let error = output.open(Some("hw:QA,0"), requested).unwrap_err();
        assert!(
            matches!(error, OutputError::Unavailable(ref message) if message.contains(kind)),
            "{kind} alias accepted or got a non-terminal error for {requested:?}: {error:?}",
        );
        assert!(matches!(
            output.start(render(requested, &submitted)),
            Err(OutputError::Unavailable(_))
        ));
        assert_eq!(submitted.load(Ordering::Acquire), 0);
        assert_eq!(output.alsa_route(), None);
    }
    match fs::metadata("rejected.raw") {
        Ok(metadata) => assert_eq!(metadata.len(), 0),
        Err(error) => assert_eq!(error.kind(), io::ErrorKind::NotFound),
    }
    assert!(!Path::new("unexpected-default.raw").exists());

    output.hardware_only = false;
    let pcm = wire(WireEncoding::S32Le, 48_000);
    let observed = Some(AlsaRoute::SoftwarePlugin);
    output.open(Some("reference"), pcm).unwrap();
    assert_eq!(output.alsa_route(), observed);
    output.start(render(pcm, &submitted)).unwrap();
    assert_eq!(output.alsa_route(), observed);
    let deadline = Instant::now() + Duration::from_secs(3);
    while submitted.load(Ordering::Acquire) < FRAMES && Instant::now() < deadline {
        assert_eq!(output.poll_error(), None);
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(submitted.load(Ordering::Acquire), FRAMES);
    output.drain().unwrap();
    output.stop().unwrap();
    assert_eq!(output.alsa_route(), None);
    assert_eq!(fs::read("reference.raw").unwrap(), [0x2a; FRAMES * 8]);

    output.open(Some("null"), pcm).unwrap();
    assert_eq!(output.alsa_route(), observed);
    let wrong = wire(WireEncoding::S32Le, 44_100);
    assert!(matches!(
        output.start(render(wrong, &submitted)),
        Err(OutputError::Unsupported(_))
    ));
    assert_eq!(output.alsa_route(), None);
    assert_eq!(submitted.load(Ordering::Acquire), FRAMES);

    output.open(Some("null"), pcm).unwrap();
    output.start(render(pcm, &submitted)).unwrap();
    output.set_active(false).unwrap();
    assert_eq!(output.alsa_route(), observed);
    output.set_active(true).unwrap();
    assert_eq!(output.alsa_route(), observed);
    assert!(matches!(
        output.open(Some("missing_pcm_in_private_config"), pcm),
        Err(OutputError::Unavailable(_))
    ));
    assert_eq!(output.alsa_route(), None);
    assert!(!Path::new("unexpected-default.raw").exists());
}
