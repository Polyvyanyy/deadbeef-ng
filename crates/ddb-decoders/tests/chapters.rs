use ddb_decoders::{read_chapters, resolve_chapter_ranges, Chapter, ChapterRange};
use ddb_plugin_api::{Media, TrackRange};
use std::{
    io::{self, Cursor, ErrorKind, Read, Seek, SeekFrom},
    time::Duration,
};

struct Bytes(Cursor<Vec<u8>>);
impl Read for Bytes {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}
impl Seek for Bytes {
    fn seek(&mut self, offset: SeekFrom) -> io::Result<u64> {
        self.0.seek(offset)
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

fn atom(tag: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut bytes = ((8 + data.len()) as u32).to_be_bytes().to_vec();
    bytes.extend(tag);
    bytes.extend(data);
    bytes
}

fn mp4(children: &[u8]) -> Vec<u8> {
    let mut buf = atom(b"ftyp", b"M4B \0\0\0\0isom");
    buf.extend(atom(b"mdat", &[0; 128]));
    buf.extend(atom(b"moov", children));
    buf
}

fn nero(version: u8, chapters: &[(u64, &[u8])]) -> Vec<u8> {
    let mut bytes = vec![version, 0, 0, 0];
    if version == 1 {
        bytes.extend([0; 4]);
    }
    bytes.push(chapters.len() as u8);
    for &(ticks, title) in chapters {
        bytes.extend(ticks.to_be_bytes());
        bytes.push(title.len() as u8);
        bytes.extend(title);
    }
    atom(b"udta", &atom(b"chpl", &bytes))
}

fn read(data: Vec<u8>) -> io::Result<Vec<Chapter>> {
    let mut source = Bytes(Cursor::new(data));
    source.seek(SeekFrom::Start(16)).unwrap();
    let chapters = read_chapters(&mut source, None);
    assert_eq!(source.stream_position().unwrap(), 16);
    chapters
}

fn chapter(title: &str, start_ns: u64, end_ns: Option<u64>) -> Chapter {
    Chapter {
        title: title.into(),
        start: Duration::from_nanos(start_ns),
        end: end_ns.map(Duration::from_nanos),
    }
}

#[test]
fn nero_mp4_clocks_are_exact_and_ranges_share_rounded_boundaries() {
    let chapters = [
        (0, "Вступление".as_bytes()),
        (3_333_370, "Part 2".as_bytes()),
    ];
    for version in [0, 1] {
        let parsed = read(mp4(&nero(version, &chapters))).unwrap();
        assert_eq!(
            parsed,
            [
                chapter("Вступление", 0, None),
                chapter("Part 2", 333_337_000, None),
            ]
        );
        assert_eq!(
            resolve_chapter_ranges(&parsed, 44_100, Some(44_117)).unwrap(),
            [
                ChapterRange {
                    title: "Вступление".into(),
                    range: TrackRange {
                        start: 0,
                        end: Some(14_700)
                    },
                },
                ChapterRange {
                    title: "Part 2".into(),
                    range: TrackRange {
                        start: 14_700,
                        end: Some(44_117)
                    },
                },
            ]
        );
        let no_duration = resolve_chapter_ranges(&parsed, 48_000, None).unwrap();
        assert_eq!(no_duration[0].range.end, Some(16_000));
        assert_eq!(
            no_duration[1].range,
            TrackRange {
                start: 16_000,
                end: None
            }
        );
    }
}

#[test]
fn malformed_chapters_never_create_ambiguous_playlist_ranges() {
    let mut broken = nero(1, &[(0, b"hello"), (5, b"unused")]);
    broken[8 + 8 + 9 + 9 + 5 + 8] = 255;
    for boxes in [
        broken,
        nero(1, &[(7, b"a"), (7, b"b")]),
        nero(1, &[(7, b"a"), (4, b"b")]),
        nero(1, &[(1, b"\xff")]),
        [nero(1, &[(0, b"a")]), nero(1, &[(1, b"b")])].concat(),
    ] {
        assert_eq!(
            read(mp4(&boxes)).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }
    for chapters in [
        vec![
            chapter("A", 0, Some(750_000_000)),
            chapter("B", 500_000_000, None),
        ],
        vec![chapter("A", 0, None), chapter("B", 1_000, None)],
        vec![chapter("A", 2_000_000_000, None)],
        vec![chapter("A", 0, Some(2_000_000_000))],
    ] {
        assert_eq!(
            resolve_chapter_ranges(&chapters, 48_000, Some(48_000))
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );
    }
    assert_eq!(
        resolve_chapter_ranges(&[], 0, None).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
}

#[test]
fn quicktime_only_is_not_confused_with_missing_chapters() {
    let qt = atom(
        b"trak",
        &atom(b"tref", &atom(b"chap", &15u32.to_be_bytes())),
    );
    let error = read(mp4(&qt)).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
    assert!(error.to_string().contains("QuickTime"));
    assert_eq!(read(mp4(&atom(b"trak", &[]))).unwrap(), []);
    assert_eq!(
        read(mp4(&nero(9, &[]))).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
    let both = [qt, nero(1, &[(12, b"ok")])].concat();
    assert_eq!(read(mp4(&both)).unwrap(), [chapter("ok", 1_200, None)]);
}

#[test]
fn explicit_gaps_are_preserved_and_extreme_durations_fail_checked_conversion() {
    let chapters = [
        chapter("A", 0, Some(125_000_000)),
        chapter("B", 250_000_000, None),
    ];
    let ranges = resolve_chapter_ranges(&chapters, 48_000, Some(48_000)).unwrap();
    assert_eq!(ranges[0].range.end, Some(6_000));
    assert_eq!(ranges[1].range.start, 12_000);
    let long = [Chapter {
        title: "long".into(),
        start: Duration::MAX,
        end: None,
    }];
    assert_eq!(
        resolve_chapter_ranges(&long, u32::MAX, None)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidData
    );
}

fn ogg_page(serial: u32, page: u32, flags: u8, sizes: &[u8], payload: &[u8]) -> Vec<u8> {
    assert_eq!(
        sizes.iter().map(|&v| usize::from(v)).sum::<usize>(),
        payload.len()
    );
    let mut out = b"OggS\0".to_vec();
    out.push(flags);
    out.extend(0u64.to_le_bytes());
    out.extend(serial.to_le_bytes());
    out.extend(page.to_le_bytes());
    out.extend([0u8; 4]);
    out.push(sizes.len() as u8);
    out.extend(sizes);
    out.extend(payload);
    // Independently compute the direct CRC remainder, without a table.
    let crc = out.iter().fold(0u32, |value, &b| {
        let mut value = value ^ (u32::from(b) << 24);
        for _ in 0..8 {
            value = (value << 1) ^ (0x04c1_1db7 & 0u32.wrapping_sub(value >> 31));
        }
        value
    });
    out[22..26].copy_from_slice(&crc.to_le_bytes());
    out
}

fn ogg_ident(serial: u32, opus: bool) -> Vec<u8> {
    let packet = if opus {
        b"OpusHead\x01\x02\x38\x01\x80\xbb\0\0\0\0\0".to_vec()
    } else {
        let mut vorbis = vec![0; 30];
        vorbis[..7].copy_from_slice(b"\x01vorbis");
        vorbis[11] = 2;
        vorbis[12..16].copy_from_slice(&44_100u32.to_le_bytes());
        vorbis[28..30].copy_from_slice(&[0xb8, 1]);
        vorbis
    };
    ogg_page(serial, 0, 2, &[packet.len() as u8], &packet)
}

fn ogg_comments(opus: bool, entries: &[&[u8]], vendor_len: usize) -> Vec<u8> {
    let mut v = if opus {
        b"OpusTags".to_vec()
    } else {
        b"\x03vorbis".to_vec()
    };
    v.extend((vendor_len as u32).to_le_bytes());
    v.extend(vec![b'x'; vendor_len]);
    v.extend((entries.len() as u32).to_le_bytes());
    for &field in entries {
        v.extend((field.len() as u32).to_le_bytes());
        v.extend(field);
    }
    if !opus {
        v.push(1);
    }
    v
}

#[test]
fn ogg_chapters_are_stream_specific_across_continued_comment_pages() {
    let opus = ogg_comments(
        true,
        &[b"CHAPTER091=00:50:05.078", b"chapter091name=Opus marker"],
        0,
    );
    let vorbis = ogg_comments(
        false,
        &[
            "Chapter000Name=Пролог".as_bytes(),
            b"chapter001=01:02:03.123456789",
            b"chapter000=00:00:00.000",
            b"CHAPTER001URL=https://example.com/",
            b"CHAPTER001NAME=Long marker",
        ],
        400,
    );
    let data = [
        ogg_ident(9, true),
        ogg_ident(4, false),
        ogg_page(4, 1, 0, &[255], &vorbis[..255]),
        ogg_page(9, 1, 0, &[opus.len() as u8], &opus),
        ogg_page(4, 2, 1, &[255, (vorbis.len() - 510) as u8], &vorbis[255..]),
    ]
    .concat();
    let mut source = Bytes(Cursor::new(data));
    assert_eq!(
        read_chapters(&mut source, None).unwrap(),
        [
            chapter("Пролог", 0, None),
            chapter("Long marker", 3_723_123_456_789, None),
        ]
    );
    assert_eq!(
        read_chapters(&mut source, Some(9)).unwrap(),
        [chapter("Opus marker", 3_005_078_000_000, None),]
    );
    assert_eq!(
        read_chapters(&mut source, Some(7)).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
}

#[test]
fn ogg_bad_chapter_headers_fail_without_reordering_or_merging() {
    for entries in [
        vec![&b"CHAPTER001=00:61:00.0"[..]],
        vec![&b"CHAPTER001NAME=Missing time"[..]],
        vec![
            &b"CHAPTER001=00:00:00.000"[..],
            &b"chapter001=00:00:00.100"[..],
        ],
        vec![
            &b"CHAPTER002=00:00:00.001"[..],
            &b"CHAPTER001=00:00:00.002"[..],
        ],
        vec![&b"CHAPTER001=00:00:00.0000000001"[..]],
    ] {
        let bytes = ogg_comments(true, &entries, 0);
        let result = read(
            [
                ogg_ident(3, true),
                ogg_page(3, 1, 0, &[bytes.len() as u8], &bytes),
            ]
            .concat(),
        );
        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
    }
    let good = ogg_comments(true, &[b"TITLE=not a chapter"], 0);
    let mut damaged = ogg_page(3, 1, 0, &[good.len() as u8], &good);
    *damaged.last_mut().unwrap() ^= 1;
    assert_eq!(
        read([ogg_ident(3, true), damaged].concat())
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(
        read(
            [
                ogg_ident(3, true),
                ogg_page(3, 1, 0, &[good.len() as u8], &good)
            ]
            .concat()
        )
        .unwrap(),
        []
    );
}
