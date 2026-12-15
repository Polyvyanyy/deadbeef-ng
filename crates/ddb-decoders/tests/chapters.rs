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
