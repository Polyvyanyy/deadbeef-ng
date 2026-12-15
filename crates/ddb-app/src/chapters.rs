//! Map confirmed embedded chapters to normal lossless local playlist ranges.

use ddb_decoders::{read_chapters, resolve_chapter_ranges, ChapterRange};
use ddb_plugin_api::{Track, TrackRange};
use std::{io, path::Path};

const MAX_AUTOMATIC_FILES: usize = 4096;
const MAX_AUTOMATIC_ROWS: usize = 16384;

fn supported_filename(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ["m4b", "m4a", "mp4", "mka", "mkv", "opus", "ogg", "oga"]
                .iter()
                .any(|candidate| ext.eq_ignore_ascii_case(candidate))
        })
}

fn from_track(track: &Track) -> io::Result<Vec<Track>> {
    if track.cue.is_some() || track.key.range != TrackRange::default() {
        return Ok(Vec::new());
    }
    let Ok(path) = ddb_vfs::local_path(&track.key.uri) else {
        return Ok(Vec::new());
    };
    // Extensions select a probing route, never establish capability: the
    // decoder validates native metadata before any bounded ranges are emitted.
    if !path.is_absolute() || !supported_filename(&path) {
        return Ok(Vec::new());
    }
    let mut media = ddb_vfs::Vfs::default().open(&track.key.uri)?;
    let definitions = read_chapters(media.as_mut(), track.key.stream)?;
    if definitions.is_empty() {
        return Ok(Vec::new());
    }
    // Only create subtracks if the native decoder can honor ranged playback.
    // The optional whole-file FFmpeg fallback cannot play these subtracks.
    let decoder = ddb_decoders::PcmFactory.open_for_chapters(media, track.key.stream)?;
    let rate = decoder.format().rate;
    let length = decoder.total_frames();
    let ranges = resolve_chapter_ranges(&definitions, rate, length)?;
    Ok(rows(track, ranges, rate, length))
}

fn rows(original: &Track, ranges: Vec<ChapterRange>, rate: u32, length: Option<u64>) -> Vec<Track> {
    let mut result = Vec::new();
    let mut cursor = 0;
    let add = |out: &mut Vec<Track>, title: String, range: TrackRange, number: Option<usize>| {
        let mut row = original.clone();
        row.sample_rate = Some(rate);
        row.key.range = range;
        row.tags.insert("title".into(), vec![title]);
        if let Some(number) = number {
            row.tags.insert("chapter".into(), vec![number.to_string()]);
            row.tags.insert("track".into(), vec![number.to_string()]);
        }
        out.push(row);
    };
    for (number, chapter) in ranges.into_iter().enumerate() {
        if cursor < chapter.range.start {
            add(
                &mut result,
                "Unchaptered audio".into(),
                TrackRange {
                    start: cursor,
                    end: Some(chapter.range.start),
                },
                None,
            );
        }
        let title = if chapter.title.is_empty() {
            format!("Chapter {}", number + 1)
        } else {
            chapter.title
        };
        add(&mut result, title, chapter.range, Some(number + 1));
        let Some(end) = chapter.range.end else {
            return result;
        };
        cursor = end;
    }
    if length.is_some_and(|end| cursor < end) && !result.is_empty() {
        add(
            &mut result,
            "Unchaptered audio".into(),
            TrackRange {
                start: cursor,
                end: length,
            },
            None,
        );
    }
    result
}

/// Do not omit a playable original if its chapter tags are unsupported,
/// malformed, or the automatic expansion bounds have been reached.
pub fn expand(tracks: Vec<Track>) -> Vec<Track> {
    let mut output = Vec::with_capacity(tracks.len());
    let mut files = 0;
    let mut new_rows = 0;
    let mut warnings = 0;
    for track in tracks {
        if files < MAX_AUTOMATIC_FILES
            && new_rows < MAX_AUTOMATIC_ROWS
            && ddb_vfs::local_path(&track.key.uri).is_ok_and(|path| supported_filename(&path))
        {
            files += 1;
            match from_track(&track) {
                Ok(rows) if !rows.is_empty() && new_rows + rows.len() <= MAX_AUTOMATIC_ROWS => {
                    new_rows += rows.len();
                    output.extend(rows);
                    continue;
                }
                Err(error) if warnings < 8 && error.kind() != io::ErrorKind::Unsupported => {
                    eprintln!("deadbeef-rs: embedded chapters were not expanded: {error}");
                    warnings += 1;
                }
                _ => {}
            }
        }
        output.push(track);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chapters_keep_full_audio_with_leading_trailing_and_internal_ranges() {
        let original = ddb_playlist::uri_track("/synthetic/recording.m4b");
        let names = [("Intro", 1..3), ("Second", 5..10)];
        let tracks = rows(
            &original,
            names
                .into_iter()
                .map(|(title, span)| ChapterRange {
                    title: title.into(),
                    range: TrackRange {
                        start: span.start,
                        end: Some(span.end),
                    },
                })
                .collect(),
            48_000,
            Some(15),
        );
        let ranges: Vec<_> = tracks
            .iter()
            .map(|track| (track.key.range.start, track.key.range.end))
            .collect();
        assert_eq!(
            ranges,
            [
                (0, Some(1)),
                (1, Some(3)),
                (3, Some(5)),
                (5, Some(10)),
                (10, Some(15))
            ]
        );
        assert_eq!(tracks[1].tags["title"], ["Intro"]);
        assert_eq!(tracks[3].tags["chapter"], ["2"]);
        assert!(tracks
            .iter()
            .all(|track| track.key.uri == original.key.uri && track.cue.is_none()));
    }
}
