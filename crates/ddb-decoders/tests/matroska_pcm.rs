use ddb_decoders::PcmFactory;
use ddb_plugin_api::{AudioMut, Decoder, DecoderFactory, Encoding, Media};
use std::io::{self, Cursor, ErrorKind, Read, Seek, SeekFrom};

struct Bytes(Cursor<Vec<u8>>);
impl Read for Bytes {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.0.read(out)
    }
}
impl Seek for Bytes {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.0.seek(pos)
    }
}
impl Media for Bytes {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        Some(self.0.get_ref().len() as u64)
    }
}

fn put(id: &[u8], body: &[u8]) -> Vec<u8> {
    let width = (1..=4).find(|&w| body.len() < (1 << (7 * w)) - 1).unwrap();
    let size = ((1u32 << (7 * width)) | body.len() as u32).to_be_bytes();
    [id, &size[4 - width..], body].concat()
}

fn mkv(bits: u8, rate: f64, codec: &[u8], packets: &[Vec<u8>]) -> Vec<u8> {
    mkv_with_step(bits, rate, codec, packets, 30)
}

fn mkv_with_step(
    bits: u8,
    rate: f64,
    codec: &[u8],
    packets: &[Vec<u8>],
    step_ms: usize,
) -> Vec<u8> {
    mkv_with_layout(bits, rate, codec, packets, step_ms, Layout::default())
}

#[derive(Default)]
struct Layout {
    track_extra: Vec<u8>,
    laced: bool,
    unknown_segment: bool,
    padding: usize,
}

fn mkv_with_layout(
    bits: u8,
    rate: f64,
    codec: &[u8],
    packets: &[Vec<u8>],
    step_ms: usize,
    layout: Layout,
) -> Vec<u8> {
    let header = put(
        &[0x1a, 0x45, 0xdf, 0xa3],
        &[
            put(&[0x42, 0x86], &[1]),
            put(&[0x42, 0xf7], &[1]),
            put(&[0x42, 0xf2], &[4]),
            put(&[0x42, 0xf3], &[8]),
            put(&[0x42, 0x82], b"matroska"),
            put(&[0x42, 0x87], &[4]),
            put(&[0x42, 0x85], &[2]),
        ]
        .concat(),
    );
    let audio = put(
        &[0xe1],
        &[
            put(&[0xb5], &rate.to_be_bytes()),
            put(&[0x9f], &[2]),
            put(&[0x62, 0x64], &[bits]),
        ]
        .concat(),
    );
    let track = put(
        &[0xae],
        &[
            put(&[0xd7], &[1]),
            put(&[0x73, 0xc5], &[1]),
            put(&[0x83], &[2]),
            put(&[0x86], codec),
            audio,
            layout.track_extra,
        ]
        .concat(),
    );
    let tracks = put(&[0x16, 0x54, 0xae, 0x6b], &track);
    // Duration intentionally cannot express the final sample count.
    let info = put(
        &[0x15, 0x49, 0xa9, 0x66],
        &[
            put(&[0x2a, 0xd7, 0xb1], &1_000_000u32.to_be_bytes()),
            put(&[0x44, 0x89], &2f64.to_be_bytes()),
            put(&[0x4d, 0x80], b"signed pcm tests"),
            put(&[0x57, 0x41], b"signed pcm tests"),
        ]
        .concat(),
    );
    let mut cluster = put(&[0xe7], &[0]);
    for (i, data) in packets.iter().enumerate() {
        let timestamp = (i * step_ms) as i16;
        let block_header: &[u8] = if layout.laced { &[0x84, 1] } else { &[0x80] };
        let contents = [&[0x81][..], &timestamp.to_be_bytes(), block_header, data].concat();
        cluster.extend(put(&[0xa3], &contents));
    }
    let mut data = [info, tracks, put(&[0x1f, 0x43, 0xb6, 0x75], &cluster)].concat();
    if layout.padding != 0 {
        data.extend(put(&[0xec], &vec![0; layout.padding]));
    }
    let segment_id = [0x18, 0x53, 0x80, 0x67];
    if layout.unknown_segment {
        [header.as_slice(), &segment_id, &[0xff], &data].concat()
    } else {
        [header, put(&segment_id, &data)].concat()
    }
}

fn open(bytes: Vec<u8>) -> io::Result<Box<dyn Decoder>> {
    PcmFactory.open(Box::new(Bytes(Cursor::new(bytes))), None)
}

fn read_frames(d: &mut dyn Decoder, frames: usize) -> Vec<i32> {
    let mut out = vec![0; frames * 2];
    let mut cursor = 0;
    while cursor < out.len() {
        let n = d.read(AudioMut::S32(&mut out[cursor..])).unwrap();
        assert_ne!(n, 0);
        cursor += n * 2;
    }
    out
}

fn signed_raw(bits: u8, frames: usize) -> (Vec<i32>, Vec<u8>) {
    let expected = (-((1i64) << (bits - 1))..)
        .take(8)
        .chain([-1, 0, 1, (1i64 << (bits - 1)) - 1])
        .cycle()
        .take(frames * 2)
        .map(|v| (v << (32 - bits)) as i32)
        .collect::<Vec<_>>();
    let encoded = expected
        .iter()
        .flat_map(|v| {
            let bytes = v.to_le_bytes();
            bytes[4 - usize::from(bits) / 8..].to_vec()
        })
        .collect();
    (expected, encoded)
}

#[test]
fn signed_pcm_packet_lengths_and_bidirectional_seeks_are_sample_exact() {
    for (bits, rate) in [(16, 48_000), (24, 96_000), (32, 192_000)] {
        let (expected, raw) = signed_raw(bits, 3300);
        let alignment = usize::from(bits) / 8 * 2;
        let packets = raw
            .chunks(alignment * 1024)
            .map(<[u8]>::to_vec)
            .collect::<Vec<_>>();
        let mut d = open(mkv(bits, f64::from(rate), b"A_PCM/INT/LIT", &packets)).unwrap();
        assert_eq!(d.format().encoding, Encoding::S32 { valid_bits: bits });
        assert_eq!(d.format().rate, rate);
        assert_eq!(d.total_frames(), Some(3300));

        assert_eq!(read_frames(d.as_mut(), 3300), expected);
        assert_eq!(d.read(AudioMut::S32(&mut [0; 2])).unwrap(), 0);
        assert_eq!(d.total_frames(), Some(3300));
        for pos in [1021, 2047, 1025, 3, 3001, 2048, 0, 1023] {
            d.seek(pos as u64).unwrap();
            assert_eq!(d.position(), pos as u64);
            assert_eq!(
                read_frames(d.as_mut(), 200),
                expected[pos * 2..(pos + 200) * 2]
            );
        }
        let error = d.seek(3301).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
        assert_eq!(d.position(), 1223);
    }
}

#[test]
fn malformed_packet_fails_without_publishing_or_skipping_pcm() {
    let good = signed_raw(24, 8).1;
    let packets = vec![good.clone(), vec![0; 7], good.clone()];
    let mut d = open(mkv(24, 48_000.0, b"A_PCM/INT/LIT", &packets)).unwrap();
    assert_eq!(read_frames(d.as_mut(), 8), signed_raw(24, 8).0);
    let mut out = [0x2e; 6];
    let error = d.read(AudioMut::S32(&mut out)).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidData);
    assert_eq!(out, [0x2e; 6]);
    assert_eq!(d.position(), 8);
    assert!(d.read(AudioMut::S32(&mut out)).is_err());
    d.seek(0).unwrap();
    assert_eq!(read_frames(d.as_mut(), 8), signed_raw(24, 8).0);

    let errors = [
        (
            mkv(16, 0.0, b"A_PCM/INT/LIT", std::slice::from_ref(&good)),
            ErrorKind::InvalidData,
        ),
        (
            mkv(16, 48_000.0, b"A_PCM/INT/BIG", &[good]),
            ErrorKind::Unsupported,
        ),
        (
            mkv(16, 48_000.0, b"A_PCM/INT/LIT", &[vec![0; (65_536 + 1) * 4]]),
            ErrorKind::Unsupported,
        ),
        (
            mkv(32, 48_000.0, b"A_PCM/INT/LIT", &[vec![0; 7]]),
            ErrorKind::InvalidData,
        ),
    ];
    for (fixture, kind) in errors {
        assert_eq!(open(fixture).err().unwrap().kind(), kind);
    }
}

#[test]
fn distant_seeks_refuse_the_linear_fallback_without_losing_position() {
    let (expected, raw) = signed_raw(16, 110_000);
    let packets = raw.chunks(1024 * 4).map(<[u8]>::to_vec).collect::<Vec<_>>();
    let mut bytes = mkv(16, 48_000.0, b"A_PCM/INT/LIT", &packets);
    // Sized padding pushes the source beyond the discovery cap without
    // adding audio or asking the fixture to allocate more sample data.
    let padding = put(&[0xec], &vec![0; 6 * 1024 * 1024]);
    bytes.extend(padding);
    let mut d = open(bytes).unwrap();
    assert_eq!(d.total_frames(), None);
    let err = d.seek(100_000).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Unsupported);
    assert!(err.to_string().contains("frame budget"));
    assert_eq!(d.position(), 0);
    assert_eq!(read_frames(d.as_mut(), 40), expected[..80]);
    d.seek(85_000).unwrap();
    assert_eq!(read_frames(d.as_mut(), 40), expected[170_000..170_080]);
    d.seek(109_999).unwrap();
    assert_eq!(read_frames(d.as_mut(), 1), expected[219_998..]);
    assert_eq!(d.read(AudioMut::S32(&mut [0; 2])).unwrap(), 0);
    assert_eq!(d.total_frames(), Some(110_000));
    d.seek(2000).unwrap();
    assert_eq!(read_frames(d.as_mut(), 40), expected[4000..4080]);
}

#[test]
fn census_gives_exact_duration_and_indexed_cold_and_backward_seeks() {
    for bits in [16, 24, 32] {
        let total = 384_317;
        let (expected, raw) = signed_raw(bits, total);
        let alignment = usize::from(bits) / 8 * 2;
        let packets = raw
            .chunks(alignment * 4096)
            .map(<[u8]>::to_vec)
            .collect::<Vec<_>>();
        // Coarse timestamps are valid keys, but their implied PCM clock
        // is intentionally inexact. The segment's Duration is also not
        // the packet count and must never truncate the decoded tail.
        let mut d = open(mkv_with_step(
            bits,
            48_000.0,
            b"A_PCM/INT/LIT",
            &packets,
            85,
        ))
        .unwrap();
        assert_eq!(d.total_frames(), Some(total as u64));
        for target in [310_731, 17_103, 96_721, 383_993, 300_007, 17_377] {
            d.seek(target as u64).unwrap();
            assert_eq!(d.position(), target as u64);
            let take = (total - target).min(4096);
            assert_eq!(
                read_frames(d.as_mut(), take),
                expected[target * 2..(target + take) * 2]
            );
        }
        d.seek(total as u64).unwrap();
        assert_eq!(d.read(AudioMut::S32(&mut [0; 2])).unwrap(), 0);
        assert_eq!(
            d.seek(total as u64 + 1).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
    }
}

#[test]
fn repeated_packet_timestamps_get_a_total_but_no_guessed_anchor() {
    let (expected, raw) = signed_raw(16, 110_000);
    let packets = raw.chunks(1024 * 4).map(<[u8]>::to_vec).collect::<Vec<_>>();
    let mut d = open(mkv_with_step(16, 48_000.0, b"A_PCM/INT/LIT", &packets, 0)).unwrap();
    assert_eq!(d.total_frames(), Some(110_000));
    assert_eq!(d.seek(100_000).unwrap_err().kind(), ErrorKind::Unsupported);
    assert_eq!(d.position(), 0);
    d.seek(80_000).unwrap();
    assert_eq!(read_frames(d.as_mut(), 20), expected[160_000..160_040]);
}

#[test]
fn truncated_segment_cannot_publish_a_census_length() {
    let (_, raw) = signed_raw(16, 4800);
    let packets = raw.chunks(1024 * 4).map(<[u8]>::to_vec).collect::<Vec<_>>();
    let mut bytes = mkv(16, 48_000.0, b"A_PCM/INT/LIT", &packets);
    bytes.truncate(bytes.len() - 17);
    if let Ok(decoder) = open(bytes) {
        assert_eq!(decoder.total_frames(), None);
    }
}

#[test]
fn chapter_admission_requires_a_complete_continuous_untrimmed_pcm_timeline() {
    let (expected, raw) = signed_raw(24, 1440);
    let packets = raw.chunks(480 * 6).map(<[u8]>::to_vec).collect::<Vec<_>>();
    let fixture =
        |step, layout| mkv_with_layout(24, 48_000.0, b"A_PCM/INT/LIT", &packets, step, layout);
    let chapter_open =
        |bytes| PcmFactory.open_for_chapters(Box::new(Bytes(Cursor::new(bytes))), None);

    let known = fixture(10, Layout::default());
    let mut exact = chapter_open(known.clone()).unwrap();
    assert_eq!(exact.total_frames(), Some(1440));
    exact.seek(479).unwrap();
    assert_eq!(read_frames(exact.as_mut(), 3), expected[958..964]);

    for (name, bytes) in [
        ("duplicate pts", fixture(0, Layout::default())),
        ("sample clock gap", fixture(11, Layout::default())),
        (
            "fractional declared sample rate",
            mkv_with_step(24, 48_000.25, b"A_PCM/INT/LIT", &packets, 10),
        ),
        (
            "codec delay",
            fixture(
                10,
                Layout {
                    track_extra: put(&[0x56, 0xaa], &1_000_000u32.to_be_bytes()),
                    ..Layout::default()
                },
            ),
        ),
        (
            "fixed lacing",
            fixture(
                10,
                Layout {
                    laced: true,
                    ..Layout::default()
                },
            ),
        ),
        (
            "unknown Segment",
            fixture(
                10,
                Layout {
                    unknown_segment: true,
                    ..Layout::default()
                },
            ),
        ),
        (
            "complete over-budget Segment",
            fixture(
                10,
                Layout {
                    padding: 6 * 1024 * 1024,
                    ..Layout::default()
                },
            ),
        ),
    ] {
        let error = chapter_open(bytes.clone()).err().expect(name);
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{name}: {error}");
        let mut whole = open(bytes).unwrap();
        assert_eq!(read_frames(whole.as_mut(), 8), expected[..16], "{name}");
    }
    let mut truncated = known;
    truncated.truncate(truncated.len() - 1);
    assert!(chapter_open(truncated).is_err());
}
