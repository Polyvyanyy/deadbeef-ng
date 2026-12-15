use ddb_audio::{AbxPcmPair, AbxSession, PeqBand, PeqKind, PeqPreset, MAX_ABX_SECONDS};
use ddb_dsp::ParametricEq;
use ddb_plugin_api::{
    AudioMut, Decoder, Dsp, Encoding, Format, Render, TrackRange, WireEncoding, WireFormat,
};
use std::{
    io,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

fn spec(encoding: Encoding) -> Format {
    Format {
        rate: 48_000,
        channels: 2,
        channel_mask: 3,
        encoding,
    }
}
fn range(start: u64, end: u64) -> TrackRange {
    TrackRange {
        start,
        end: Some(end),
    }
}

struct Memory {
    format: Format,
    data: Arc<[f32]>,
    length: Option<u64>,
    position: u64,
    seeks: Vec<u64>,
    read_count: Arc<AtomicUsize>,
    max_read: usize,
    nonseekable: bool,
    overshoot_seek: bool,
    dishonest_read: bool,
}

impl Memory {
    fn new(data: impl Into<Arc<[f32]>>, encoding: Encoding) -> Self {
        let data = data.into();
        Self {
            format: spec(encoding),
            length: Some(data.len() as u64 / 2),
            data,
            position: 0,
            seeks: Vec::new(),
            read_count: Arc::new(AtomicUsize::new(0)),
            max_read: 19,
            nonseekable: false,
            overshoot_seek: false,
            dishonest_read: false,
        }
    }
}

impl Decoder for Memory {
    fn format(&self) -> Format {
        self.format
    }
    fn total_frames(&self) -> Option<u64> {
        self.length
    }
    fn position(&self) -> u64 {
        self.position
    }

    fn seek(&mut self, position: u64) -> io::Result<()> {
        self.seeks.push(position);
        if self.nonseekable {
            return Err(io::Error::from(io::ErrorKind::Unsupported));
        }
        self.position = position + u64::from(self.overshoot_seek);
        Ok(())
    }

    fn read(&mut self, dst: AudioMut<'_>) -> io::Result<usize> {
        self.read_count.fetch_add(1, Ordering::Relaxed);
        let channels = usize::from(self.format.channels);
        let capacity = match &dst {
            AudioMut::F32(d) => d.len() / channels,
            AudioMut::S32(d) => d.len() / channels,
            AudioMut::Dsd(_) => panic!("unexpected ABX DSD read"),
        };
        let offset = self.position as usize * channels;
        let remaining = self.data.len().saturating_sub(offset) / channels;
        let frames = capacity.min(remaining).min(self.max_read);
        let music = self
            .data
            .get(offset..offset + channels * frames)
            .unwrap_or_default();
        match (self.format.encoding, dst) {
            (Encoding::F32, AudioMut::F32(dst)) => dst[..music.len()].copy_from_slice(music),
            (Encoding::S32 { .. }, AudioMut::S32(dst)) => {
                for (out, &input) in dst.iter_mut().zip(music) {
                    *out = (f64::from(input) * 2_147_483_648.0) as i32;
                }
            }
            _ => panic!("incorrect PCM width for decoder"),
        }
        self.position += frames as u64;
        Ok(if self.dishonest_read {
            capacity + 1
        } else {
            frames
        })
    }
}

fn err(pair: io::Result<AbxPcmPair>) -> io::ErrorKind {
    pair.err().expect("preparation must fail").kind()
}

fn markers(frames: usize, shift: usize) -> Arc<[f32]> {
    (0..frames * 2)
        .map(|n| (((n + shift) % 4096) as f32 - 2048.0) / 4096.0)
        .collect()
}

#[test]
fn copies_exact_half_open_ranges_from_independent_pcm_clocks() {
    // Typical 44.1 kHz CUE offsets (two and seven 1/75 s units), with
    // a non-sector-aligned preview length to check the actual sample edge.
    let source_a = markers(9_000, 0);
    let source_b = markers(9_000, 51);
    let mut a = Memory::new(source_a.clone(), Encoding::S32 { valid_bits: 24 });
    let mut b = Memory::new(source_b.clone(), Encoding::F32);
    a.format.rate = 44_100;
    b.format.rate = 44_100;
    let a0 = 2 * 588;
    let b0 = 7 * 588;
    let length = 4517;
    let pair = AbxPcmPair::from_decoder_ranges(
        (&mut a, range(a0, a0 + length)),
        (&mut b, range(b0, b0 + length)),
        || false,
    )
    .unwrap();
    assert_eq!(
        pair.format(),
        Format {
            rate: 44_100,
            ..spec(Encoding::F32)
        }
    );
    let [left, right] = pair.samples();
    assert_eq!(left, &source_a[2 * a0 as usize..2 * (a0 + length) as usize]);
    assert_eq!(
        right,
        &source_b[2 * b0 as usize..2 * (b0 + length) as usize]
    );
    assert_eq!((a.position, b.position), (a0 + length, b0 + length));
    assert_eq!(a.seeks, [a0]);
    assert_eq!(b.seeks, [b0]);
    assert!(
        a.read_count.load(Ordering::Relaxed) > 200 && b.read_count.load(Ordering::Relaxed) > 200
    );
    let [a, b] = pair.into_excerpts([-18.0, -20.0]);
    let session = AbxSession::prepare(a, b, 1).unwrap();
    assert_eq!(session.progress().length_frames, length);
}

#[test]
fn preserves_mono_front_left_and_rejects_a_different_layout() {
    let mono = |mask, data: [f32; 4]| {
        let mut decoder = Memory::new(data, Encoding::S32 { valid_bits: 16 });
        decoder.format.channels = 1;
        decoder.format.channel_mask = mask;
        decoder.length = Some(4);
        decoder
    };
    let mut left_a = mono(1, [0.125, 0.25, -0.5, 0.75]);
    let mut left_b = mono(1, [0.25, -0.125, 0.5, 0.75]);
    let pair = AbxPcmPair::from_decoder_ranges(
        (&mut left_a, range(1, 4)),
        (&mut left_b, range(0, 3)),
        || false,
    )
    .unwrap();
    assert_eq!(
        pair.format(),
        Format {
            channels: 1,
            channel_mask: 1,
            ..spec(Encoding::F32)
        }
    );
    assert_eq!(pair.samples()[0], &[0.25, -0.5, 0.75]);
    let [a, b] = pair.into_excerpts([-20.0, -20.0]);
    let session = AbxSession::prepare(a, b, 2).unwrap();
    let mut reader = session.renderer().unwrap();
    assert_eq!(
        reader.format(),
        WireFormat {
            rate: 48_000,
            channels: 1,
            channel_mask: 1,
            encoding: WireEncoding::F32Le,
        }
    );
    let mut out = [0; 12];
    let report = reader.render(&mut out);
    assert_eq!(report.media_frames, 3);
    assert!(report.eof);
    assert_eq!(
        out,
        [0.25_f32, -0.5, 0.75]
            .map(f32::to_le_bytes)
            .concat()
            .as_slice()
    );

    for other_mask in [0, 4] {
        let mut other = mono(other_mask, [0.25; 4]);
        let result = AbxPcmPair::from_decoder_ranges(
            (&mut left_a, range(0, 3)),
            (&mut other, range(0, 3)),
            || false,
        );
        assert_eq!(err(result), io::ErrorKind::InvalidInput);
        assert!(other.seeks.is_empty());
    }
}

#[test]
fn supports_explicit_finite_selection_and_known_end_only() {
    let source = markers(23, 11);
    let mut a = Memory::new(source.clone(), Encoding::F32);
    let mut b = Memory::new(source.clone(), Encoding::F32);
    b.length = None;
    let at = TrackRange {
        start: 2,
        end: None,
    };
    let pair =
        AbxPcmPair::from_decoder_ranges((&mut a, at), (&mut b, range(0, 21)), || false).unwrap();
    assert_eq!(pair.samples(), [&source[4..], &source[..42]]);
    assert_eq!(
        err(AbxPcmPair::from_decoder_ranges(
            (&mut a, at),
            (&mut b, at),
            || false,
        )),
        io::ErrorKind::Unsupported
    );
}

#[test]
fn rejects_incompatible_pcm_dsd_and_bounds_before_seeking() {
    let source = markers(512, 0);
    let both = range(0, 16);
    let mut a = Memory::new(source.clone(), Encoding::F32);
    let mut b = Memory::new(source.clone(), Encoding::F32);
    b.format.rate = 44_100;
    assert_eq!(
        err(AbxPcmPair::from_decoder_ranges(
            (&mut a, both),
            (&mut b, both),
            || false,
        )),
        io::ErrorKind::InvalidInput
    );
    b.format = Format {
        channel_mask: 0,
        ..a.format
    };
    assert_eq!(
        err(AbxPcmPair::from_decoder_ranges(
            (&mut a, both),
            (&mut b, both),
            || false,
        )),
        io::ErrorKind::InvalidInput
    );
    b.format = Format {
        encoding: Encoding::DsdMsb,
        ..a.format
    };
    assert_eq!(
        err(AbxPcmPair::from_decoder_ranges(
            (&mut a, both),
            (&mut b, both),
            || false,
        )),
        io::ErrorKind::InvalidInput
    );
    b.format = a.format;
    for bounds in [range(0, 17), range(3, 3), range(513, 514), range(7, 6)] {
        assert_eq!(
            err(AbxPcmPair::from_decoder_ranges(
                (&mut a, both),
                (&mut b, bounds),
                || false,
            )),
            io::ErrorKind::InvalidInput
        );
    }
    a.length = None;
    b.length = None;
    let too_long = range(0, u64::from(a.format.rate) * u64::from(MAX_ABX_SECONDS) + 1);
    assert_eq!(
        err(AbxPcmPair::from_decoder_ranges(
            (&mut a, too_long),
            (&mut b, too_long),
            || false,
        )),
        io::ErrorKind::InvalidInput
    );
    a.format.rate = 192_000;
    b.format.rate = 192_000;
    let exceeds_memory_before_duration = range(0, 192_000 * 23);
    assert_eq!(
        err(AbxPcmPair::from_decoder_ranges(
            (&mut a, exceeds_memory_before_duration),
            (&mut b, exceeds_memory_before_duration),
            || false
        )),
        io::ErrorKind::InvalidInput
    );
    assert!(a.seeks.is_empty() && b.seeks.is_empty());
}

#[test]
fn incomplete_or_inexact_decoding_never_returns_an_excerpt() {
    let source = markers(50, 0);
    let mut a = Memory::new(source.clone(), Encoding::F32);
    let mut b = Memory::new(source, Encoding::F32);
    a.length = Some(51);
    b.length = Some(51);
    let both = range(8, 51);
    assert_eq!(
        err(AbxPcmPair::from_decoder_ranges(
            (&mut a, both),
            (&mut b, both),
            || false,
        )),
        io::ErrorKind::UnexpectedEof
    );
    assert_eq!(a.position, 50);
    assert!(b.seeks.is_empty());
    a.overshoot_seek = true;
    assert_eq!(
        err(AbxPcmPair::from_decoder_ranges(
            (&mut a, both),
            (&mut b, both),
            || false,
        )),
        io::ErrorKind::InvalidData
    );
    a.overshoot_seek = false;
    a.dishonest_read = true;
    assert_eq!(
        err(AbxPcmPair::from_decoder_ranges(
            (&mut a, both),
            (&mut b, both),
            || false,
        )),
        io::ErrorKind::InvalidData
    );
    a.nonseekable = true;
    assert_eq!(
        err(AbxPcmPair::from_decoder_ranges(
            (&mut a, both),
            (&mut b, both),
            || false,
        )),
        io::ErrorKind::Unsupported
    );
}

#[test]
fn cancellation_avoids_seeking_or_reading_a_second_source() {
    let source = markers(150, 0);
    let mut a = Memory::new(source.clone(), Encoding::F32);
    let mut b = Memory::new(source, Encoding::F32);
    let both = range(0, 128);
    assert_eq!(
        err(AbxPcmPair::from_decoder_ranges(
            (&mut a, both),
            (&mut b, both),
            || true,
        )),
        io::ErrorKind::Interrupted
    );
    assert!(a.seeks.is_empty() && b.seeks.is_empty());
    let reads = a.read_count.clone();
    assert_eq!(
        err(AbxPcmPair::from_decoder_ranges(
            (&mut a, both),
            (&mut b, both),
            || reads.load(Ordering::Relaxed) == 2,
        )),
        io::ErrorKind::Interrupted
    );
    assert_eq!(a.position, 38);
    assert!(b.seeks.is_empty());
}

fn peq() -> PeqPreset {
    PeqPreset {
        preamp_db: -1.0,
        bands: vec![PeqBand {
            kind: PeqKind::Peaking,
            enabled: true,
            frequency_hz: 600.0,
            gain_db: 9.0,
            q: 4.0,
        }],
    }
}

#[test]
fn peq_warms_with_known_history_without_shifting_or_adding_frames() {
    let mut music = vec![0.0; 300];
    music[16] = 0.5; // channel 0 impulse immediately before the audible range
    music[2 * 17 + 1] = -0.375;
    music[2 * 100] = 0.625; // exclusive boundary, must never be read
    let mut source = Memory::new(music.clone(), Encoding::F32);
    let selected = range(9, 100);
    let processed = peq();
    let pair = AbxPcmPair::from_peq_range(
        &mut source,
        selected,
        3,
        &PeqPreset::default(),
        &processed,
        || false,
    )
    .unwrap();
    let [bypass, filtered] = pair.samples();
    assert_eq!(bypass, &music[18..200]);
    let mut oracle = music[12..200].to_vec();
    let mut chain = ParametricEq::new(processed.clone()).unwrap();
    chain.prepare(spec(Encoding::F32)).unwrap();
    chain.process(&mut oracle);
    assert_eq!(filtered, &oracle[6..]);
    assert_ne!(filtered[0], 0.0);
    assert_eq!(filtered[1], 0.0); // no invented cross-channel response
    assert_eq!(source.seeks, [6]);
    assert_eq!(source.position, 100);
    let cold = AbxPcmPair::from_peq_range(
        &mut source,
        selected,
        0,
        &PeqPreset::default(),
        &processed,
        || false,
    )
    .unwrap();
    assert_eq!(cold.samples()[1][0], 0.0);
    assert_eq!(cold.samples()[0], bypass);
}

#[test]
fn peq_rejects_missing_history_bad_preset_and_nonfinite_source() {
    let mut pcm = vec![0.125; 80];
    pcm[6] = f32::NAN;
    let mut source = Memory::new(pcm, Encoding::F32);
    let selected = range(4, 30);
    let bypass = PeqPreset::default();
    assert_eq!(
        err(AbxPcmPair::from_peq_range(
            &mut source,
            selected,
            5,
            &bypass,
            &bypass,
            || false,
        )),
        io::ErrorKind::InvalidInput
    );
    let mut invalid = peq();
    invalid.bands[0].frequency_hz = 25_000.0;
    assert_eq!(
        err(AbxPcmPair::from_peq_range(
            &mut source,
            selected,
            0,
            &bypass,
            &invalid,
            || false,
        )),
        io::ErrorKind::InvalidInput
    );
    assert!(source.seeks.is_empty());
    assert_eq!(
        err(AbxPcmPair::from_peq_range(
            &mut source,
            selected,
            1,
            &bypass,
            &bypass,
            || false,
        )),
        io::ErrorKind::InvalidData
    );
    let reads = source.read_count.clone();
    let current = reads.load(Ordering::Relaxed);
    assert_eq!(
        err(AbxPcmPair::from_peq_range(
            &mut source,
            selected,
            0,
            &bypass,
            &peq(),
            || reads.load(Ordering::Relaxed) > current,
        )),
        io::ErrorKind::Interrupted
    );
}
