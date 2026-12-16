use super::{invalid, CueTrack, SourceInfo};
use ddb_plugin_api::{CueRef, TagMap, Track, TrackKey, TrackRange};
use std::io::{self, Cursor, Read, Seek, SeekFrom};

fn read_bytes<const N: usize>(reader: &mut impl Read) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

struct Timing {
    number: u32,
    audio: bool,
    offset: u64,
    pregap: Option<u64>,
    start: u64,
    isrc: String,
}

fn read_cuesheet(payload: &[u8], source: &SourceInfo, tags: &TagMap) -> io::Result<Vec<CueTrack>> {
    let mut cursor = Cursor::new(payload);
    cursor.seek(SeekFrom::Start(395))?;
    let count = usize::from(read_bytes::<1>(&mut cursor)?[0]);
    if count < 2 {
        return Err(invalid("FLAC cuesheet requires audio and lead-out"));
    }
    let mut timings = Vec::with_capacity(count);
    for n in 0..count {
        let offset = u64::from_be_bytes(read_bytes(&mut cursor)?);
        let number = u32::from(read_bytes::<1>(&mut cursor)?[0]);
        let isrc = read_bytes::<12>(&mut cursor)?;
        let flags = read_bytes::<14>(&mut cursor)?[0];
        let indices = read_bytes::<1>(&mut cursor)?[0];
        if offset > source.total_frames
            || timings
                .last()
                .is_some_and(|last: &Timing| last.offset > offset)
        {
            return Err(invalid("invalid FLAC cuesheet track offset"));
        }
        let mut start = None;
        let mut pregap = None;
        let mut last_index = None;
        for _ in 0..indices {
            let time = u64::from_be_bytes(read_bytes(&mut cursor)?);
            let index = read_bytes::<4>(&mut cursor)?[0];
            let absolute = offset
                .checked_add(time)
                .filter(|x| *x <= source.total_frames)
                .ok_or_else(|| invalid("FLAC cuesheet index out of range"))?;
            if last_index.is_some_and(|last| last >= index) {
                return Err(invalid("FLAC cuesheet indexes out of order"));
            }
            last_index = Some(index);
            if index == 0 {
                pregap = Some(absolute);
            } else if index == 1 {
                start = Some(absolute);
            }
        }
        if n + 1 == count {
            if indices != 0 || !matches!(number, 170 | 255) || offset == 0 {
                return Err(invalid("FLAC cuesheet lead-out not found"));
            }
        } else if start.is_none() {
            return Err(invalid("FLAC cuesheet missing INDEX 01"));
        }
        timings.push(Timing {
            number,
            audio: flags & 0x80 == 0,
            offset,
            pregap,
            start: start.unwrap_or(offset),
            isrc: String::from_utf8_lossy(&isrc)
                .trim_end_matches('\0')
                .to_owned(),
        });
    }
    if cursor.position() != payload.len() as u64 {
        return Err(invalid("unexpected FLAC cuesheet tail"));
    }
    let total = timings[..timings.len() - 1]
        .iter()
        .filter(|track| track.audio)
        .count();
    if total == 0 {
        return Err(invalid("FLAC cuesheet has no audio tracks"));
    }
    timings
        .windows(2)
        .enumerate()
        .filter(|(_, pair)| pair[0].audio)
        .map(|(ordinal, pair)| {
            let here = &pair[0];
            let next = &pair[1];
            let finish = next.pregap.unwrap_or(next.start);
            if here.start >= finish || here.pregap.is_some_and(|gap| gap > here.start) {
                return Err(invalid("FLAC cuesheet ranges overlap or reverse"));
            }
            let make_key = |start, end| TrackKey {
                uri: source.uri.clone(),
                stream: None,
                range: TrackRange {
                    start,
                    end: Some(end),
                },
            };
            let prefix = format!("cue_track{:02}_", here.number);
            let mut selected = tags
                .iter()
                .filter(|(key, _)| !key.to_ascii_lowercase().starts_with("cue_track"))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect::<TagMap>();
            selected.remove("cuesheet");
            // Historical FLAC metadata uses the one-based physical TOC row,
            // not the track number encoded in that row. The explicit
            // cue_trackNN_ field below still takes precedence.
            for field in ["title", "artist"] {
                let legacy = format!("{field}[{}]", ordinal + 1);
                let values = tags.get(&legacy).or_else(|| {
                    tags.iter()
                        .find(|(name, _)| name.eq_ignore_ascii_case(&legacy))
                        .map(|(_, values)| values)
                });
                if let Some(values) = values.filter(|values| values.iter().any(|v| !v.is_empty())) {
                    selected.insert(field.to_owned(), values.clone());
                }
            }
            for (key, values) in tags {
                if let Some(key) = key.to_ascii_lowercase().strip_prefix(&prefix) {
                    selected.insert(key.to_owned(), values.clone());
                }
            }
            selected.insert("track".into(), vec![here.number.to_string()]);
            selected.insert("numtracks".into(), vec![total.to_string()]);
            if !here.isrc.is_empty() {
                selected.insert("isrc".into(), vec![here.isrc.clone()]);
            }
            Ok(CueTrack {
                track: Track {
                    key: make_key(here.start, finish),
                    sample_rate: Some(source.sample_rate),
                    tags: selected,
                    cue: Some(CueRef {
                        sheet_uri: source.uri.clone(),
                        number: here.number,
                        embedded: true,
                    }),
                },
                index00: here.pregap.map(|gap| make_key(gap, here.start)),
                pregap_frames: 0,
                postgap_frames: 0,
            })
        })
        .collect()
}

/// A native FLAC CUESHEET block uses native sample offsets rather than CD frame rounding.
pub fn read_flac_cuesheet<R: Read + Seek>(
    reader: &mut R,
    source: &SourceInfo,
    tags: &TagMap,
) -> io::Result<Option<Vec<CueTrack>>> {
    let old = reader.stream_position()?;
    reader.rewind()?;
    let mut read = || -> io::Result<_> {
        let magic = match read_bytes::<4>(reader) {
            Ok(magic) => magic,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(error) => return Err(error),
        };
        if &magic != b"fLaC" {
            return Ok(None);
        }
        for _ in 0..1024 {
            let [block, a, b, c] = read_bytes(reader)?;
            let len = u32::from_be_bytes([0, a, b, c]);
            if block & 0x7f == 5 {
                // Track and index counts each fit in one byte; this also caps allocation.
                if !(396..=1024 * 1024).contains(&len) {
                    return Err(invalid("invalid FLAC cuesheet length"));
                }
                let mut payload = vec![0; len as usize];
                reader.read_exact(&mut payload)?;
                return read_cuesheet(&payload, source, tags).map(Some);
            }
            if block & 0x80 != 0 {
                return Ok(None);
            }
            reader.seek(SeekFrom::Current(i64::from(len)))?;
        }
        Err(invalid("too many FLAC metadata blocks"))
    };
    let result = read();
    reader.seek(SeekFrom::Start(old))?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(offset: u64, number: u8, entries: &[(u8, u64)], buffer: &mut Vec<u8>) {
        buffer.extend(offset.to_be_bytes());
        buffer.push(number);
        buffer.extend([0; 26]);
        buffer.push(entries.len() as u8);
        for (index, offset) in entries {
            buffer.extend(offset.to_be_bytes());
            buffer.extend([*index, 0, 0, 0]);
        }
    }
    #[test]
    fn native_cue_historical_numbered_tags_follow_toc_ordinal_and_keep_index_ranges(
    ) -> io::Result<()> {
        let mut data = vec![0; 395];
        data.push(3);
        track(0, 2, &[(1, 0)], &mut data);
        track(1234, 7, &[(0, 0), (1, 7)], &mut data);
        track(5678, 255, &[], &mut data);
        let mut container = b"fLaC".to_vec();
        let size = (data.len() as u32).to_be_bytes();
        container.extend([0x85, size[1], size[2], size[3]]);
        container.extend(data);
        let source = SourceInfo {
            uri: "/synthetic/disc.flac".into(),
            sample_rate: 44_100,
            total_frames: 5678,
        };
        let tags = TagMap::from([
            ("title".into(), vec!["Source title".into()]),
            ("artist".into(), vec!["Source performer".into()]),
            ("TITLE[1]".into(), vec!["First title by ordinal".into()]),
            (
                "ARTIST[1]".into(),
                vec!["First performer by ordinal".into()],
            ),
            ("title[2]".into(), vec!["Second legacy title".into()]),
            (
                "artist[2]".into(),
                vec!["Second performer".into(), "Guest".into()],
            ),
            (
                "TITLE[7]".into(),
                vec!["Wrong declared-number alias".into()],
            ),
            (
                "cue_track07_title".into(),
                vec!["Explicit second title".into()],
            ),
        ]);
        let rows = read_flac_cuesheet(&mut Cursor::new(container), &source, &tags)?.unwrap();
        assert_eq!(rows[0].track.cue.as_ref().unwrap().number, 2);
        assert_eq!(rows[0].track.tags["title"], ["First title by ordinal"]);
        assert_eq!(rows[0].track.tags["artist"], ["First performer by ordinal"]);
        assert_eq!(rows[0].track.key.range, TrackRange::new(0, Some(1234))?);
        assert_eq!(rows[1].track.cue.as_ref().unwrap().number, 7);
        assert_eq!(rows[1].track.tags["title"], ["Explicit second title"]);
        assert_eq!(rows[1].track.tags["artist"], ["Second performer", "Guest"]);
        assert_eq!(rows[1].track.key.range, TrackRange::new(1241, Some(5678))?);
        assert_eq!(
            rows[1].index00.as_ref().unwrap().range,
            TrackRange::new(1234, Some(1241))?
        );
        assert_eq!(tags["title"], ["Source title"]);
        Ok(())
    }

    #[test]
    fn native_offsets_are_not_rounded_to_cd_frames() {
        let mut data = vec![0; 395];
        data.push(3);
        track(0, 1, &[(1, 0)], &mut data);
        track(1234, 2, &[(0, 0), (1, 7)], &mut data);
        track(5678, 255, &[], &mut data);
        let mut container = b"fLaC".to_vec();
        let size = (data.len() as u32).to_be_bytes();
        container.extend([0x85, size[1], size[2], size[3]]);
        container.extend(data);
        let source = SourceInfo {
            uri: "test.flac".into(),
            sample_rate: 44100,
            total_frames: 5678,
        };
        let tags = TagMap::from([("cue_track02_title".into(), vec!["B".into()])]);
        let tracks = read_flac_cuesheet(&mut Cursor::new(container), &source, &tags)
            .unwrap()
            .unwrap();
        assert_eq!(tracks[0].track.key.range.end, Some(1234));
        assert_eq!(tracks[1].track.key.range.start, 1241);
        assert_eq!(tracks[1].index00.as_ref().unwrap().range.len(), Some(7));
        assert_eq!(tracks[1].track.tags["title"], ["B"]);
        assert!(!tracks[0].track.tags.contains_key("title"));
    }
}
