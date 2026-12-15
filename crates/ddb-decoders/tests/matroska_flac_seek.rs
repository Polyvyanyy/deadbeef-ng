use ddb_decoders::{PcmFactory, PcmSourceCodec};
use ddb_plugin_api::{AudioMut, Decoder, DecoderFactory, Encoding, Media};
use std::{
    io::{self, Cursor, ErrorKind, Read, Seek, SeekFrom},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

const RATE: u64 = 48_000;

struct CountingMedia {
    input: Cursor<Arc<[u8]>>,
    read_bytes: Arc<AtomicUsize>,
}
impl Read for CountingMedia {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.input.read(out)?;
        self.read_bytes.fetch_add(n, Ordering::Relaxed);
        Ok(n)
    }
}
impl Seek for CountingMedia {
    fn seek(&mut self, at: SeekFrom) -> io::Result<u64> {
        self.input.seek(at)
    }
}
impl Media for CountingMedia {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        Some(self.input.get_ref().len() as u64)
    }
}

fn sample(i: u64, channel: u64) -> i16 {
    let step = 173 + channel * 768;
    (i * step + channel * 977 + 911) as i16
}

fn put_flac_number(out: &mut Vec<u8>, number: u64) {
    if number < 128 {
        out.push(number as u8);
        return;
    }
    let mut width = 2;
    while number >= 1 << (5 * width + 1) {
        width += 1;
    }
    let high = ((number >> (6 * (width - 1))) as u8) | (0xff << (8 - width));
    out.push(high);
    for i in (0..width - 1).rev() {
        out.push(0x80 | ((number >> (6 * i)) as u8 & 63));
    }
}

fn flac_frame(index: u64, block: u16, variable: bool) -> Vec<u8> {
    let start = index * u64::from(block);
    let mut frame = vec![0xff, if variable { 0xf9 } else { 0xf8 }, 0x7a, 0x18];
    put_flac_number(&mut frame, if variable { start } else { index });
    frame.extend((block - 1).to_be_bytes());
    let mut crc8 = 0u8;
    for &byte in &frame {
        crc8 ^= byte;
        for _ in 0..8 {
            crc8 = (crc8 << 1) ^ if crc8 & 128 == 0 { 0 } else { 7 };
        }
    }
    frame.push(crc8);
    for channel in [0, 1] {
        frame.push(2); // verbatim, no wasted bits
        for i in start..start + u64::from(block) {
            frame.extend(sample(i, channel).to_be_bytes());
        }
    }
    let mut crc16 = 0u16;
    for &byte in &frame {
        crc16 ^= u16::from(byte) << 8;
        for _ in 0..8 {
            crc16 = (crc16 << 1) ^ if crc16 & 0x8000 == 0 { 0 } else { 0x8005 };
        }
    }
    frame.extend(crc16.to_be_bytes());
    frame
}

fn ebml(id: &[u8], body: &[u8]) -> Vec<u8> {
    let n = body.len();
    let width = (1..=4).find(|&w| n < (1 << (7 * w)) - 1).unwrap();
    let size = ((1u32 << (7 * width)) | n as u32).to_be_bytes();
    [id, &size[4 - width..], body].concat()
}
fn uint(id: &[u8], value: u64) -> Vec<u8> {
    ebml(id, &value.to_be_bytes())
}

fn fixture(
    block: u16,
    packets: u64,
    variable: bool,
    timestamp_gap: bool,
    indexed: bool,
) -> Arc<[u8]> {
    let total = packets * u64::from(block);
    let mut streaminfo = [0u8; 34];
    streaminfo[..2].copy_from_slice(&block.to_be_bytes());
    streaminfo[2..4].copy_from_slice(&block.to_be_bytes());
    streaminfo[10..18]
        .copy_from_slice(&((RATE << 44) | (1 << 41) | (15 << 36) | total).to_be_bytes());
    let private = [b"fLaC\x80\0\0\x22".as_slice(), &streaminfo].concat();
    let audio = ebml(
        &[0xe1],
        &[
            ebml(&[0xb5], &(RATE as f64).to_be_bytes()),
            uint(&[0x9f], 2),
            uint(&[0x62, 0x64], 16),
        ]
        .concat(),
    );
    let track = ebml(
        &[0xae],
        &[
            uint(&[0xd7], 1),
            uint(&[0x73, 0xc5], 1),
            uint(&[0x83], 2),
            ebml(&[0x86], b"A_FLAC"),
            ebml(&[0x63, 0xa2], &private),
            audio,
        ]
        .concat(),
    );
    let tracks = ebml(&[0x16, 0x54, 0xae, 0x6b], &track);
    let info = ebml(
        &[0x15, 0x49, 0xa9, 0x66],
        &[
            uint(&[0x2a, 0xd7, 0xb1], 1_000_000),
            ebml(
                &[0x44, 0x89],
                &(total as f64 * 1000.0 / RATE as f64).to_be_bytes(),
            ),
            ebml(&[0x4d, 0x80], b"lossless audio test"),
            ebml(&[0x57, 0x41], b"lossless audio test"),
        ]
        .concat(),
    );
    let stamp = |i: u64| {
        (i * u64::from(block) * 1000 + RATE / 2) / RATE
            + if timestamp_gap && i >= 16 { 10_000 } else { 0 }
    };
    let mut clusters = Vec::new();
    let mut cue_points = Vec::new();
    for first in (0..packets).step_by(16) {
        let t = stamp(first);
        cue_points.push((t, clusters.len() as u64));
        let mut cluster = uint(&[0xe7], t);
        for i in first..packets.min(first + 16) {
            let rel = (stamp(i) - t) as i16;
            let block = [
                &[0x81][..],
                &rel.to_be_bytes(),
                &[0x80],
                &flac_frame(i, block, variable),
            ]
            .concat();
            cluster.extend(ebml(&[0xa3], &block));
        }
        clusters.extend(ebml(&[0x1f, 0x43, 0xb6, 0x75], &cluster));
    }
    let cues = |base: u64| {
        let mut list = Vec::new();
        for &(ts, off) in &cue_points {
            let pos = ebml(
                &[0xb7],
                &[uint(&[0xf7], 1), uint(&[0xf1], base + off)].concat(),
            );
            list.extend(ebml(&[0xbb], &[uint(&[0xb3], ts), pos].concat()));
        }
        ebml(&[0x1c, 0x53, 0xbb, 0x6b], &list)
    };
    let index = if indexed {
        cues((info.len() + tracks.len() + cues(0).len()) as u64)
    } else {
        Vec::new()
    };
    let segment = ebml(
        &[0x18, 0x53, 0x80, 0x67],
        &[info, tracks, index, clusters].concat(),
    );
    let header = ebml(
        &[0x1a, 0x45, 0xdf, 0xa3],
        &[
            uint(&[0x42, 0x86], 1),
            uint(&[0x42, 0xf7], 1),
            uint(&[0x42, 0xf2], 4),
            uint(&[0x42, 0xf3], 8),
            ebml(&[0x42, 0x82], b"matroska"),
            uint(&[0x42, 0x87], 4),
            uint(&[0x42, 0x85], 2),
        ]
        .concat(),
    );
    Arc::from([header, segment].concat())
}

fn open(input: Arc<[u8]>, read_bytes: Arc<AtomicUsize>) -> Box<dyn Decoder> {
    PcmFactory
        .open(
            Box::new(CountingMedia {
                input: Cursor::new(input),
                read_bytes,
            }),
            None,
        )
        .unwrap()
}

fn read_frames(d: &mut dyn Decoder, frames: usize) -> Vec<i32> {
    let mut output = vec![0; frames * 2];
    let mut at = 0;
    while at < output.len() {
        let n = d.read(AudioMut::S32(&mut output[at..])).unwrap();
        assert_ne!(n, 0);
        at += n * 2;
    }
    output
}

#[test]
fn matroska_flac_seeks_use_packet_sample_numbers_not_millisecond_rounding() {
    for (block, variable) in [(960, false), (1024, true), (1024, false)] {
        let packets = 144;
        let input = fixture(block, packets, variable, false, true);
        let count = Arc::new(AtomicUsize::new(0));
        let mut d = open(input, count);
        assert_eq!(d.format().encoding, Encoding::S32 { valid_bits: 16 });
        let total = (u64::from(block) * packets) as usize;
        let linear = read_frames(d.as_mut(), total);
        assert_eq!(linear[50], i32::from(sample(25, 0)) << 16);
        for target in [16_000, 67_215, 16_000, 2, 65_535, 65_536, total - 260, 0] {
            d.seek(target as u64).unwrap();
            assert_eq!(d.position(), target as u64);
            assert_eq!(
                read_frames(d.as_mut(), 258),
                linear[target * 2..(target + 258) * 2]
            );
        }
        let mut end = [0; 2];
        d.seek(total as u64).unwrap();
        assert_eq!(d.read(AudioMut::S32(&mut end)).unwrap(), 0);
        d.seek(9).unwrap();
        assert_eq!(read_frames(d.as_mut(), 2), linear[18..22]);
    }
}

#[test]
fn matroska_flac_codec_identity_has_no_extra_io_or_seek_side_effects() {
    let total = 48 * 960;
    let input = fixture(960, 48, true, false, true);
    let source = |read_bytes| {
        Box::new(CountingMedia {
            input: Cursor::new(Arc::clone(&input)),
            read_bytes,
        })
    };
    let counted = Arc::new(AtomicUsize::new(0));
    let identified = PcmFactory
        .open_with_source_codec(source(Arc::clone(&counted)), Some(1))
        .unwrap();
    let ordinary = Arc::new(AtomicUsize::new(0));
    let mut regular = PcmFactory
        .open(source(Arc::clone(&ordinary)), Some(1))
        .unwrap();
    assert_eq!(identified.source_codec, Some(PcmSourceCodec::Flac));
    assert_eq!(
        counted.load(Ordering::Relaxed),
        ordinary.load(Ordering::Relaxed)
    );
    let mut chapters = PcmFactory
        .open_for_chapters(source(Arc::new(AtomicUsize::new(0))), Some(1))
        .unwrap();
    let mut tagged = identified.decoder;
    assert_eq!((tagged.position(), tagged.total_frames()), (0, Some(total)));
    for at in [0, 16_001, 961, total - 127] {
        for d in [&mut regular, &mut chapters, &mut tagged] {
            d.seek(at).unwrap();
            assert_eq!(d.position(), at);
        }
        let pcm = read_frames(regular.as_mut(), 127);
        assert_eq!(pcm[0], i32::from(sample(at, 0)) << 16);
        assert_eq!(read_frames(chapters.as_mut(), 127), pcm);
        assert_eq!(read_frames(tagged.as_mut(), 127), pcm);
    }
    let mut out = [0; 2];
    assert_eq!(tagged.read(AudioMut::S32(&mut out)).unwrap(), 0);
    assert!(PcmFactory
        .open_with_source_codec(source(Arc::new(AtomicUsize::new(0))), Some(99))
        .is_err());
}

#[test]
fn late_indexed_seek_does_not_read_most_of_the_source() {
    let input = fixture(1024, 600, false, false, true);
    let source_bytes = input.len();
    let read = Arc::new(AtomicUsize::new(0));
    let mut d = open(input, read.clone());
    read.store(0, Ordering::Relaxed);
    let target = 600 * 1024 - 6_421;
    d.seek(target).unwrap();
    let buf = read_frames(d.as_mut(), 40);
    for (i, frame) in buf.chunks_exact(2).enumerate() {
        assert_eq!(frame[0], i32::from(sample(target + i as u64, 0)) << 16);
        assert_eq!(frame[1], i32::from(sample(target + i as u64, 1)) << 16);
    }
    let seek_read = read.load(Ordering::Relaxed);
    eprintln!("indexed seek read {seek_read} of {source_bytes} bytes");
    assert!(
        seek_read < source_bytes / 4,
        "read {seek_read}/{source_bytes} bytes"
    );

    read.store(0, Ordering::Relaxed);
    d.seek(target + 2).unwrap(); // still in the already decoded FLAC block
    assert_eq!(read_frames(d.as_mut(), 2), buf[4..8]);
    assert_eq!(read.load(Ordering::Relaxed), 0);
}

#[test]
fn unreliable_anchor_does_not_trigger_unlimited_linear_fallback() {
    let input = fixture(960, 201, false, true, true);
    let mut d = open(input, Arc::new(AtomicUsize::new(0)));
    let error = d.seek(160_000).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
    assert!(error.to_string().contains("within budget"));
    assert_eq!(d.position(), 0);
    let mut buf = [0; 2];
    assert_eq!(
        d.read(AudioMut::S32(&mut buf)).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    d.seek(17).unwrap();
    assert_eq!(
        read_frames(d.as_mut(), 1),
        [
            i32::from(sample(17, 0)) << 16,
            i32::from(sample(17, 1)) << 16
        ]
    );
}

#[test]
fn unindexed_long_seek_obeys_the_io_read_budget_and_allows_a_retry() {
    let input = fixture(1024, 2601, false, false, false);
    let read = Arc::new(AtomicUsize::new(0));
    assert!(input.len() > 8 * 1024 * 1024);
    let mut d = open(input, read.clone());
    read.store(0, Ordering::Relaxed);
    let error = d.seek(2_500_000).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
    assert_eq!(error.to_string(), "Matroska seek read budget");
    assert_eq!(read.load(Ordering::Relaxed), 8 * 1024 * 1024);
    assert_eq!(d.position(), 0);
    d.seek(17).unwrap();
    assert_eq!(
        read_frames(d.as_mut(), 1),
        [
            i32::from(sample(17, 0)) << 16,
            i32::from(sample(17, 1)) << 16
        ]
    );
}
