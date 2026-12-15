mod support;

use ddb_audio::{DsdMode, Playback, PlaybackOptions};
use ddb_cue::{parse, SourceInfo};
use ddb_decoders::PcmFactory;
use ddb_dsd::DsdFactory;
use ddb_dsp::{EqPreset, ReplayGain, ReplayGainMode};
use ddb_integration::fixtures::{
    cue, dop_reference, dsd_pattern, dsf, flac, CueEncoding, DSD128, PCM_FRAMES,
};
use ddb_output_null::NullOutput;
use ddb_plugin_api::{
    AudioOutput, DecoderFactory, EntryId, OutputDevice, OutputError, Render, RenderReport,
    TrackRange, WireEncoding, WireFormat,
};
use std::{
    collections::BTreeMap,
    sync::{atomic::Ordering, Arc, Mutex},
};
use support::MemoryMedia;

struct Observed {
    sink: NullOutput,
    opened: Vec<WireFormat>,
}

#[derive(Clone)]
struct Capture {
    data: Arc<Mutex<Observed>>,
    encoding: WireEncoding,
}

impl Capture {
    fn new(encoding: WireEncoding, bytes: usize) -> Self {
        Self {
            data: Arc::new(Mutex::new(Observed {
                sink: NullOutput::with_capture(bytes),
                opened: Vec::new(),
            })),
            encoding,
        }
    }

    fn pump(&self, frames: usize) -> RenderReport {
        self.data.lock().unwrap().sink.pump(frames).unwrap()
    }
}

impl AudioOutput for Capture {
    fn devices(&mut self) -> Result<Vec<OutputDevice>, OutputError> {
        self.data.lock().unwrap().sink.devices()
    }

    fn open(&mut self, device: Option<&str>, format: WireFormat) -> Result<(), OutputError> {
        if format.encoding != self.encoding {
            return Err(OutputError::Unsupported(format));
        }
        let mut data = self.data.lock().unwrap();
        data.sink.open(device, format)?;
        data.opened.push(format);
        Ok(())
    }

    fn start(&mut self, source: Box<dyn Render>) -> Result<(), OutputError> {
        self.data.lock().unwrap().sink.start(source)
    }

    fn set_active(&mut self, active: bool) -> Result<(), OutputError> {
        self.data.lock().unwrap().sink.set_active(active)
    }

    fn delay_frames(&self) -> u64 {
        0
    }

    fn drain(&mut self) -> Result<(), OutputError> {
        self.data.lock().unwrap().sink.drain()
    }

    fn stop(&mut self) -> Result<(), OutputError> {
        self.data.lock().unwrap().sink.stop()
    }

    fn poll_error(&mut self) -> Option<OutputError> {
        None
    }
}

#[test]
fn playback_keeps_one_decoder_and_changes_cue_entry_at_index01() {
    let rate = 44_100;
    let fixture = flac(rate, 32, true);
    let media = MemoryMedia::new(fixture.bytes);
    let seek_count = media.seeks.clone();
    let decoder = PcmFactory.open(Box::new(media), None).unwrap();
    let baseline_seeks = seek_count.load(Ordering::Relaxed);
    let tracks = parse(&cue(CueEncoding::Utf8, false), None)
        .unwrap()
        .resolve(
            "image.cue",
            &BTreeMap::from([(
                "image.flac".into(),
                SourceInfo {
                    uri: "image.flac".into(),
                    sample_rate: rate,
                    total_frames: PCM_FRAMES as u64,
                },
            )]),
        )
        .unwrap();
    let boundary = tracks[1].track.key.range.start;
    let recorded_gap = tracks[1].index00.as_ref().unwrap().range;
    assert_eq!(tracks[0].track.key.range.end, Some(recorded_gap.start));
    assert_eq!(recorded_gap.end, Some(boundary));

    let expected: Vec<_> = fixture.pcm.into_iter().flat_map(i32::to_le_bytes).collect();
    let sink = Capture::new(WireEncoding::S32Le, expected.len());
    let mut playback = Playback::new(Box::new(sink.clone()), PlaybackOptions::default());
    playback
        .play_sequence(
            decoder,
            &[
                (EntryId(1), TrackRange::new(0, Some(boundary)).unwrap()),
                (EntryId(2), tracks[1].track.key.range),
            ],
        )
        .unwrap();

    let mut frames = 0;
    let mut saw_boundary = false;
    for quantum in [1, 3, 17, 511, 1025].into_iter().cycle().take(200) {
        playback.poll().unwrap();
        let quantum = if frames < boundary {
            quantum.min((boundary - frames) as usize)
        } else {
            quantum
        };
        let report = sink.pump(quantum);
        assert_eq!(report.media_frames, report.output_frames);
        frames += report.media_frames as u64;
        let position = playback.poll().unwrap();
        assert_eq!(position.absolute_frames, frames);
        assert_eq!(
            position.entry,
            Some(EntryId(if frames < boundary { 1 } else { 2 }))
        );
        assert_eq!(position.underrun_frames, 0);
        if frames == boundary {
            assert_eq!(position.position_frames, 0);
            saw_boundary = true;
        }
        if position.ended {
            break;
        }
    }
    assert!(saw_boundary);
    assert_eq!(frames, PCM_FRAMES as u64);
    let data = sink.data.lock().unwrap();
    assert_eq!(data.opened.len(), 1);
    assert_eq!(data.sink.captured(), expected);
    assert_eq!(seek_count.load(Ordering::Relaxed), baseline_seeks);
}

#[test]
fn playback_dop_wire_bypasses_eq_replaygain_gain_and_resampler() {
    let channels = 2;
    let groups = 1024;
    let raw = dsd_pattern(channels, groups);
    let dsf = dsf(DSD128, channels, &raw, (groups * 8) as u64);
    let decoder = DsdFactory
        .open(Box::new(MemoryMedia::new(dsf)), None)
        .unwrap();
    let sink = Capture::new(WireEncoding::DopS32Le, groups * 4);
    let mut playback = Playback::new(
        Box::new(sink.clone()),
        PlaybackOptions {
            dsd_mode: DsdMode::Dop,
            ..PlaybackOptions::default()
        },
    );
    playback.set_gain(0.25).unwrap();
    playback.set_rate_override(Some(44_100)).unwrap();
    playback
        .set_equalizer(
            None,
            EqPreset {
                bands_db: [-8.0; 18],
                preamp_db: -7.0,
            },
        )
        .unwrap();
    playback.set_replaygain(
        EntryId(1),
        ReplayGain {
            mode: ReplayGainMode::Track,
            ..ReplayGain::default()
        },
        &BTreeMap::from([("REPLAYGAIN_TRACK_GAIN".into(), vec!["-4.00 dB".into()])]),
    );
    playback
        .play(EntryId(1), decoder, TrackRange::default())
        .unwrap();
    assert!(playback.set_gain(0.5).is_err());
    for quantum in [1, 17, 33, 61].into_iter().cycle().take(100) {
        assert!(!playback.poll().unwrap().volume_writable);
        let result = sink.pump(quantum);
        assert_eq!(result.media_frames, result.output_frames);
        if playback.poll().unwrap().ended {
            break;
        }
    }
    let data = sink.data.lock().unwrap();
    assert_eq!(data.opened.len(), 1);
    assert_eq!(data.opened[0].rate, DSD128 / 16);
    assert_eq!(data.sink.captured(), dop_reference(&raw, channels, true));
}
