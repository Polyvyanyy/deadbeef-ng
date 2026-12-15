mod support;

use ddb_audio::timeline;
use ddb_cue::{parse, Segment, SourceInfo};
use ddb_decoders::PcmFactory;
use ddb_integration::fixtures::{cue, flac, CueEncoding, PCM_FRAMES};
use ddb_output_null::NullOutput;
use ddb_plugin_api::{
    AudioMut, AudioOutput, Decoder, DecoderFactory, Encoding, WireEncoding, WireFormat,
};
use std::{collections::BTreeMap, sync::atomic::Ordering};
use support::MemoryMedia;

fn read_exact_pcm(decoder: &mut dyn Decoder, samples: &mut [i32]) {
    let channels = decoder.format().channels as usize;
    let mut sample = 0;
    while sample < samples.len() {
        let got = decoder.read(AudioMut::S32(&mut samples[sample..])).unwrap();
        assert_ne!(
            got,
            0,
            "unexpected end of PCM at frame {}",
            decoder.position()
        );
        sample += got * channels;
    }
    assert_eq!(sample, samples.len());
}

#[test]
fn flac_seeks_to_exact_decoder_frames_at_all_valid_depths() {
    for (rate, bits) in [(44100, 16), (48000, 20), (96000, 24), (44100, 32)] {
        for table in [false, true] {
            let fixture = flac(rate, bits, table);
            let mut decoder = PcmFactory
                .open(Box::new(MemoryMedia::new(fixture.bytes)), None)
                .unwrap();
            assert_eq!(decoder.format().rate, rate);
            assert_eq!(
                decoder.format().encoding,
                Encoding::S32 { valid_bits: bits }
            );
            assert_eq!(decoder.total_frames(), Some(PCM_FRAMES as u64));
            let mut all = vec![0; fixture.pcm.len()];
            read_exact_pcm(decoder.as_mut(), &mut all);
            assert_eq!(all, fixture.pcm, "{rate} Hz {bits} bits seektable={table}");

            let tick = rate as usize / 75;
            for frame in [3 * tick, 256, 257, 0, 2 * tick, 1023, PCM_FRAMES - 17] {
                decoder.seek(frame as u64).unwrap();
                assert_eq!(decoder.position(), frame as u64);
                let mut samples = [0; 34];
                read_exact_pcm(decoder.as_mut(), &mut samples);
                assert_eq!(
                    samples,
                    fixture.pcm[frame * 2..frame * 2 + samples.len()],
                    "seek {frame}, {rate} Hz {bits} bits seektable={table}"
                );
            }
        }
    }
}

fn sources(rate: u32) -> BTreeMap<String, SourceInfo> {
    BTreeMap::from([(
        "image.flac".into(),
        SourceInfo {
            uri: "file:///music/image.flac".into(),
            sample_rate: rate,
            total_frames: PCM_FRAMES as u64,
        },
    )])
}

#[test]
fn cue_decodes_titles_and_distinguishes_recorded_and_virtual_gaps() {
    for (encoding, forced) in [
        (CueEncoding::Utf8, "utf-8"),
        (CueEncoding::Windows1251, "windows-1251"),
        (CueEncoding::Gbk, "gbk"),
    ] {
        let bytes = cue(encoding, true);
        for encoding_override in [Some(forced), None] {
            let sheet = parse(&bytes, encoding_override).unwrap();
            let tracks = sheet
                .resolve("file:///music/image.cue", &sources(44100))
                .unwrap();
            assert_eq!(tracks.len(), 2);
            assert_eq!(
                tracks[0].track.tags["album"],
                [encoding.album()],
                "encoding {forced} override={encoding_override:?}"
            );
            assert_eq!(tracks[0].segments(true)[0], Segment::Silence(588));
            assert_eq!(tracks[0].track.key.range.start, 0);
            assert_eq!(tracks[0].track.key.range.end, Some(1176));
            let index00 = tracks[1].index00.as_ref().unwrap().range;
            assert_eq!(index00.start, 1176);
            assert_eq!(index00.end, Some(1764));
            assert_eq!(tracks[1].track.key.range.start, 1764);
            assert_eq!(
                tracks[1].segments(false),
                [Segment::Source(tracks[1].track.key.clone())]
            );
        }
    }
}

#[test]
fn adjacent_cue_ranges_render_as_one_bit_exact_image_without_seeks() {
    let rate = 44100;
    let fixture = flac(rate, 24, true);
    let sheet = parse(&cue(CueEncoding::Utf8, false), None).unwrap();
    let tracks = sheet
        .resolve("file:///music/image.cue", &sources(rate))
        .unwrap();
    let media = MemoryMedia::new(fixture.bytes);
    let seeks = media.seeks.clone();
    let mut decoder = PcmFactory.open(Box::new(media), None).unwrap();
    let baseline_seeks = seeks.load(Ordering::Relaxed);

    let format = WireFormat {
        rate,
        channels: 2,
        channel_mask: 3,
        encoding: WireEncoding::S32Le,
    };
    let (mut producer, render) = timeline(format, PCM_FRAMES, 1).unwrap();
    let mut sink = NullOutput::with_capture(fixture.pcm.len() * 4);
    sink.open(None, format).unwrap();
    sink.start(Box::new(render)).unwrap();
    for track in tracks {
        for segment in track.segments(true) {
            let Segment::Source(key) = segment else {
                panic!("fixture contains no virtual gap")
            };
            assert_eq!(
                decoder.position(),
                key.range.start,
                "decoder must not rewind between adjacent ranges"
            );
            let frames = key.range.len().unwrap() as usize;
            let mut pcm = vec![0; frames * 2];
            read_exact_pcm(decoder.as_mut(), &mut pcm);
            let bytes: Vec<_> = pcm.into_iter().flat_map(i32::to_le_bytes).collect();
            assert_eq!(producer.write(&bytes), frames);
        }
    }
    producer.finish();
    let mut output_frames = 0usize;
    for frames in [1, 3, 17, 511, 1025].into_iter().cycle() {
        let report = sink.pump(frames).unwrap();
        assert_eq!(
            report.media_frames, report.output_frames,
            "no idle padding within the image"
        );
        output_frames += report.output_frames;
        assert!(output_frames <= PCM_FRAMES);
        if report.eof {
            break;
        }
        assert_ne!(report.media_frames, 0);
    }
    assert_eq!(output_frames, PCM_FRAMES);
    let expected: Vec<_> = fixture.pcm.into_iter().flat_map(i32::to_le_bytes).collect();
    assert_eq!(sink.captured(), expected);
    assert_eq!(seeks.load(Ordering::Relaxed), baseline_seeks);
}

#[test]
fn flac_32_bit_fixed_and_lpc_prediction_match_integer_references() {
    let mut fixed = Vec::new();
    let mut lpc = Vec::new();
    let (mut y1, mut y2) = (100_000_001_i64, 100_100_000_i64);
    for i in 0..2304_i32 {
        fixed.extend_from_slice(&[
            0x40000000 + 271 * i + i * i % 23,
            -0x40000000 + 381 * i - i * i % 11,
        ]);
        let next = ((2 * 4096 - 51) * y1).div_euclid(4096) - y2 + i64::from(i * 11 % 7) - 3;
        (y1, y2) = (next, y1);
        lpc.extend_from_slice(&[next as i32, next as i32 - 48 - i % 17]);
    }
    for (encoded, expected) in [
        (&include_bytes!("../fixtures/fixed.flac")[..], fixed),
        (&include_bytes!("../fixtures/lpc.flac")[..], lpc),
    ] {
        let mut decoder = PcmFactory
            .open(Box::new(MemoryMedia::new(encoded.to_vec())), None)
            .unwrap();
        assert_eq!(decoder.format().encoding, Encoding::S32 { valid_bits: 32 });
        let mut all = vec![0; expected.len()];
        read_exact_pcm(decoder.as_mut(), &mut all);
        assert_eq!(all, expected);
        let start = 1018usize; // Crosses an encoded block boundary.
        decoder.seek(start as u64).unwrap();
        let mut slice = [0; 40];
        read_exact_pcm(decoder.as_mut(), &mut slice);
        assert_eq!(slice, expected[start * 2..start * 2 + slice.len()]);
    }
}

fn comment_block(fields: &[&[u8]]) -> Vec<u8> {
    let vendor = b"Fixture";
    let mut bytes = (vendor.len() as u32).to_le_bytes().to_vec();
    bytes.extend_from_slice(vendor);
    bytes.extend_from_slice(&(fields.len() as u32).to_le_bytes());
    for field in fields {
        bytes.extend_from_slice(&(field.len() as u32).to_le_bytes());
        bytes.extend_from_slice(field);
    }
    bytes
}

fn append_metadata(flac: &mut Vec<u8>, blocks: &[(u8, &[u8])]) {
    assert_eq!(flac[4], 0x80, "fixture should have only STREAMINFO");
    flac[4] = 0;
    let mut bytes = Vec::new();
    for (i, (kind, block)) in blocks.iter().enumerate() {
        bytes.push(if i + 1 == blocks.len() {
            *kind | 0x80
        } else {
            *kind
        });
        let length = (block.len() as u32).to_be_bytes();
        bytes.extend_from_slice(&length[1..]);
        bytes.extend_from_slice(block);
    }
    flac.splice(42..42, bytes);
}

#[test]
fn embedded_vorbis_cuesheet_reuses_the_text_parser() {
    let mut fixture = flac(44100, 24, false);
    let mut field = b"CUESHEET=".to_vec();
    field.extend_from_slice(&cue(CueEncoding::Utf8, false));
    append_metadata(&mut fixture.bytes, &[(4, &comment_block(&[&field]))]);
    let metadata = ddb_tags::read(
        std::io::Cursor::new(fixture.bytes),
        &ddb_tags::Options::default(),
    )
    .unwrap();
    let sheet = parse(metadata.tags["cuesheet"][0].as_bytes(), None).unwrap();
    let source = sources(44100).remove("image.flac").unwrap();
    let tracks = sheet.resolve_embedded(&source).unwrap();
    assert_eq!(tracks[1].track.key.range.start, 1764);
    assert_eq!(tracks[1].track.tags["title"], ["Second"]);
    assert!(tracks[1].track.cue.as_ref().unwrap().embedded);
}
fn flac_cue_track(dst: &mut Vec<u8>, number: u8, offset: u64, indices: &[(u8, u64)]) {
    dst.extend_from_slice(&offset.to_be_bytes());
    dst.push(number);
    dst.extend_from_slice(&[0; 26]);
    dst.push(indices.len() as u8);
    for &(index, offset) in indices {
        dst.extend_from_slice(&offset.to_be_bytes());
        dst.extend_from_slice(&[index, 0, 0, 0]);
    }
}

#[test]
fn embedded_flac_cue_block_preserves_non_cd_offsets_and_merges_tags() {
    let mut fixture = flac(44100, 24, false);
    let mut cue_binary = vec![0; 395];
    cue_binary.push(3); // Two tracks and lead-out.
    flac_cue_track(&mut cue_binary, 1, 0, &[(1, 0)]);
    flac_cue_track(&mut cue_binary, 2, 1391, &[(0, 0), (1, 8)]);
    flac_cue_track(&mut cue_binary, 255, PCM_FRAMES as u64, &[]);
    let comments = comment_block(&[
        b"ALBUM=Recorded Image",
        b"CUE_TRACK02_TITLE=A precise start",
    ]);
    append_metadata(&mut fixture.bytes, &[(4, &comments), (5, &cue_binary)]);

    let mut file = std::io::Cursor::new(&fixture.bytes);
    let metadata = ddb_tags::read(&mut file, &ddb_tags::Options::default()).unwrap();
    file.set_position(13);
    let source = sources(44100).remove("image.flac").unwrap();
    let tracks = ddb_cue::read_flac_cuesheet(&mut file, &source, &metadata.tags)
        .unwrap()
        .unwrap();
    assert_eq!(file.position(), 13);
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[0].track.key.range.end, Some(1391));
    assert_eq!(tracks[1].track.key.range.start, 1399);
    assert_eq!(tracks[1].track.tags["album"], ["Recorded Image"]);
    assert_eq!(tracks[1].track.tags["title"], ["A precise start"]);
    assert!(tracks[1].track.cue.as_ref().unwrap().embedded);

    let mut decoder = PcmFactory
        .open(Box::new(MemoryMedia::new(fixture.bytes)), None)
        .unwrap();
    decoder.seek(tracks[1].track.key.range.start).unwrap();
    let mut selected = [0; 16];
    read_exact_pcm(decoder.as_mut(), &mut selected);
    assert_eq!(selected, fixture.pcm[1399 * 2..1399 * 2 + 16]);
}
