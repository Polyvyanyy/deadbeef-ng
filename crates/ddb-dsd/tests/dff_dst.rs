use ddb_dsd::DsdFactory;
use ddb_plugin_api::{AudioMut, Decoder, DecoderFactory, Encoding, Media};
use std::io::{self, Cursor, Read, Seek, SeekFrom};

const PER_CHANNEL: usize = 4704;
const FRAME_BYTES: usize = 2 * PER_CHANNEL;
const FRAME_BITS: usize = 8 * PER_CHANNEL;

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

fn chunk(id: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.extend((data.len() as u64).to_be_bytes());
    out.extend_from_slice(data);
    if data.len() % 2 != 0 {
        out.push(0);
    }
    out
}

fn file(count: u32, fps: u16, rate: u32, frames: &[(&[u8], Option<u32>)]) -> Vec<u8> {
    file_with_channels(count, fps, rate, b"\0\x02SLFTSRGT", frames)
}

fn file_with_channels(
    count: u32,
    fps: u16,
    rate: u32,
    channels: &[u8],
    frames: &[(&[u8], Option<u32>)],
) -> Vec<u8> {
    let mut props = b"SND ".to_vec();
    props.extend(chunk(b"FS  ", &rate.to_be_bytes()));
    props.extend(chunk(b"CHNL", channels));
    props.extend(chunk(b"CMPR", b"DST \x03DST"));
    let mut frte = count.to_be_bytes().to_vec();
    frte.extend(fps.to_be_bytes());
    let mut audio = chunk(b"FRTE", &frte);
    for (frame, crc) in frames {
        audio.extend(chunk(b"DSTF", frame));
        if let Some(crc) = crc {
            audio.extend(chunk(b"DSTC", &crc.to_be_bytes()));
        }
    }
    let mut form = b"DSD ".to_vec();
    form.extend(chunk(b"FVER", &[1, 5, 0, 0]));
    form.extend(chunk(b"PROP", &props));
    form.extend(chunk(b"DST ", &audio));
    chunk(b"FRM8", &form)
}

fn open(data: Vec<u8>) -> io::Result<Box<dyn Decoder>> {
    DsdFactory.open(Box::new(Bytes(Cursor::new(data))), None)
}

fn literal_frame(frame: usize) -> Vec<u8> {
    [if frame == 0 { 0 } else { 0x40 }]
        .into_iter()
        .chain((0..PER_CHANNEL).flat_map(|i| {
            [
                (i * 7 + frame * 13 + 1) as u8,
                (i * 11 + frame * 31 + 2) as u8,
            ]
        }))
        .collect()
}

#[test]
fn dff_dst_seeks_in_numbered_frames_and_checks_input_framing() {
    let a = literal_frame(0);
    let b = literal_frame(1);
    let expected = [&a[1..], &b[1..]].concat();
    // DSTC was computed independently by polynomial long division over
    // each frame's original MSB-first interleaved DSD.
    let encoded = file(
        2,
        75,
        2_822_400,
        &[(&a, Some(0xb7ef_ac34)), (&b, Some(0xc9fa_14d8))],
    );
    let mut d = open(encoded).unwrap();
    assert_eq!(d.format().rate, 2_822_400);
    assert_eq!(d.format().encoding, Encoding::DsdMsb);
    assert_eq!(d.format().channels, 2);
    assert_eq!(d.total_frames(), Some(2 * FRAME_BITS as u64));
    let mut read = vec![0; expected.len()];
    assert_eq!(d.read(AudioMut::Dsd(&mut read)).unwrap(), 2 * FRAME_BITS);
    assert_eq!(read, expected);
    for pos in [FRAME_BITS - 5, FRAME_BITS + 3, 7, 2 * FRAME_BITS - 13] {
        d.seek(pos as u64).unwrap();
        let mut out = [0; 20];
        let frames = d.read(AudioMut::Dsd(&mut out)).unwrap();
        assert_eq!(frames, (2 * FRAME_BITS - pos).min(80));
        for n in 0..frames {
            for ch in 0..2 {
                let origin = pos + n;
                let want = (expected[origin / 8 * 2 + ch] >> (7 - origin % 8)) & 1;
                assert_eq!((out[n / 8 * 2 + ch] >> (7 - n % 8)) & 1, want);
            }
        }
    }
}

#[test]
fn dff_dst_crc_failure_does_not_output_unverified_frame() {
    let a = literal_frame(0);
    let b = literal_frame(1);
    let mut d = open(file(
        2,
        75,
        2_822_400,
        &[(&a, Some(0xb7ef_ac34)), (&b, Some(0xc9fa_14d9))],
    ))
    .unwrap();
    let mut out = [0; FRAME_BYTES];
    assert_eq!(d.read(AudioMut::Dsd(&mut out)).unwrap(), FRAME_BITS);
    assert_eq!(&out, &a[1..]);
    out.fill(0xee);
    let error = d.read(AudioMut::Dsd(&mut out)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(error.to_string(), "DSDIFF DST frame checksum mismatch");
    assert_eq!(d.position(), FRAME_BITS as u64);
    assert_eq!(out, [0xee; FRAME_BYTES]);

    let boundary = FRAME_BITS as u64 - 5;
    d.seek(boundary).unwrap();
    let mut window = [0xee; 4];
    assert_eq!(
        d.read(AudioMut::Dsd(&mut window)).unwrap_err().kind(),
        io::ErrorKind::InvalidData,
    );
    assert_eq!(d.position(), boundary);
    assert_eq!(window, [0xee; 4]);
}

#[test]
fn dff_dst_decodes_a_one_tap_coded_frame_at_multiple_rates() {
    // Single literal filter tap -1, one-entry probability table, and
    // an all-zero arithmetic point. The alternating predictor outputs
    // 10101010 MSB first; the decoder supplies the implicit zero tail.
    let coded = [0xfc, 0x00, 0xff, 0x80];
    let mut d = open(file(1, 75, 2_822_400, &[(&coded, None)])).unwrap();
    let mut out = [0; FRAME_BYTES];
    assert_eq!(d.read(AudioMut::Dsd(&mut out)).unwrap(), FRAME_BITS);
    assert_eq!(out, [0xaa; FRAME_BYTES]);

    let mut fast = open(file(1, 75, 5_644_800, &[(&coded, None)])).unwrap();
    let mut out = [0; FRAME_BYTES * 2];
    assert_eq!(fast.read(AudioMut::Dsd(&mut out)).unwrap(), FRAME_BITS * 2);
    assert_eq!(out, [0xaa; FRAME_BYTES * 2]);

    let invalid = [0xe8, 0, 0xff, 0x80];
    let e = open(file(1, 75, 2_822_400, &[(&invalid, None)]))
        .err()
        .unwrap();
    assert_eq!(e.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn dff_dst_rejects_frame_count_and_frame_rate_mismatches() {
    let a = literal_frame(0);
    for (count, fps, frames) in [
        (1, 50, vec![(a.as_slice(), None)]),
        (1, 75, vec![(a.as_slice(), None), (a.as_slice(), None)]),
        (2, 75, vec![(a.as_slice(), None)]),
    ] {
        let e = open(file(count, fps, 2_822_400, &frames)).err().unwrap();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }
}

#[test]
fn five_channel_shared_coded_and_literal_frames_keep_bit_coordinates() {
    // One literal tap -1, constant probability, zero arithmetic point.
    // Five half-probability flags shift the tables three bits past stereo.
    let coded = [0xfc, 0, 0x1f, 0xf0, 0];
    let plain: Vec<u8> = [0]
        .into_iter()
        .chain((0..PER_CHANNEL).flat_map(|_| [0, 32, 64, 96, 128]))
        .collect();
    let frames = [(&coded[..], None), (&plain[..], None)];
    let mut d = open(file_with_channels(
        2,
        75,
        2_822_400,
        b"\0\x05MLFTMRGTC   LS  RS  ",
        &frames,
    ))
    .unwrap();
    assert_eq!(d.format().channels, 5);
    assert_eq!(d.format().channel_mask, 0x37);
    assert_eq!(d.format().encoding, Encoding::DsdMsb);
    let mut head = vec![0; 5 * PER_CHANNEL];
    assert_eq!(d.read(AudioMut::Dsd(&mut head)).unwrap(), FRAME_BITS);
    assert!(head.iter().all(|&byte| byte == 0xaa));
    let start = FRAME_BITS as u64 - 5;
    d.seek(start).unwrap();
    assert_eq!(d.position(), start);
    let mut cross = [0; 5];
    assert_eq!(d.read(AudioMut::Dsd(&mut cross)).unwrap(), 8);
    assert_eq!(cross, [0x50, 0x51, 0x52, 0x53, 0x54]);

    let error = open(file_with_channels(
        1,
        75,
        2_822_400,
        b"\0\x06MLFTMRGTC   LFE LS  RS  ",
        &frames[..1],
    ))
    .err()
    .unwrap();
    // Six channels are supported; a five-channel frame with a six-channel
    // header is malformed rather than an unsupported channel layout.
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}
