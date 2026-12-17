//! Map confirmed embedded chapters to normal lossless local playlist ranges.

use ddb_core::CuePreference;
use ddb_decoders::{read_chapters, resolve_chapter_ranges, ChapterRange};
use ddb_plugin_api::{Track, TrackRange};
use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
};

const MAX_AUTOMATIC_FILES: usize = 4096;
const MAX_AUTOMATIC_ROWS: usize = 16384;

fn supported_filename(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            [
                "m4b", "m4a", "mp4", "mka", "mkv", "webm", "opus", "ogg", "oga",
            ]
            .iter()
            .any(|candidate| ext.eq_ignore_ascii_case(candidate))
        })
}

#[cfg(feature = "ffmpeg-extra")]
pub fn opus_path(path: &Path) -> bool {
    path.extension()
        .and_then(|suffix| suffix.to_str())
        .is_some_and(|suffix| {
            ["opus", "ogg", "oga"]
                .iter()
                .any(|candidate| suffix.eq_ignore_ascii_case(candidate))
        })
}

fn from_track(
    track: &Track,
    #[cfg(feature = "ffmpeg-extra")] opus_budget: &mut usize,
) -> io::Result<Vec<Track>> {
    if track.cue.is_some() || track.key.range != TrackRange::default() {
        return Ok(Vec::new());
    }
    let Ok(path) = ddb_vfs::local_path(&track.key.uri) else {
        return Ok(Vec::new());
    };
    // Extensions select a probing route, never establish capability: the
    // decoder validates native metadata before any bounded ranges are emitted.
    if !path.is_absolute() {
        return Ok(Vec::new());
    }
    let mut media = ddb_vfs::Vfs::default().open(&track.key.uri)?;
    let serial = ddb_decoders::ogg_opus_serial(media.as_mut())?;
    let definitions = read_chapters(media.as_mut(), track.key.stream)?;
    if definitions.is_empty() {
        return Ok(Vec::new());
    }
    // The generic FFmpeg fallback is never a chapter decoder. An explicitly
    // built, locally verified single-link Opus route is the sole exception.
    let decoder = match ddb_decoders::PcmFactory.open_for_chapters(media, track.key.stream) {
        Ok(decoder) => decoder,
        #[cfg(feature = "ffmpeg-extra")]
        Err(error)
            if error.kind() == io::ErrorKind::Unsupported
                && *opus_budget > 0
                && opus_path(&path) =>
        {
            *opus_budget -= 1;
            let Some(confirmed) =
                ddb_decoders::ffmpeg_extra::local_opus_chapters(&path, track.key.stream)?
            else {
                return Ok(Vec::new());
            };
            let mut original = track.clone();
            original.key.stream = Some(confirmed.serial);
            return Ok(rows(
                &original,
                confirmed.ranges,
                48_000,
                Some(confirmed.total_frames),
            ));
        }
        Err(error) => return Err(error),
    };
    let rate = decoder.format().rate;
    let length = decoder.total_frames();
    let ranges = resolve_chapter_ranges(&definitions, rate, length)?;
    if let Some(serial) = serial {
        let mut original = track.clone();
        original.key.stream = Some(serial);
        return Ok(rows(&original, ranges, rate, length));
    }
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
    expand_inner(tracks, None, &mut || Ok(())).expect("infallible chapter checkpoint")
}

/// Apply the same priority setting used by CUE discovery to embedded
/// container chapters. Explicitly opened sheets always keep their rows.
pub fn expand_with_cue_priority(
    tracks: Vec<Track>,
    preference: CuePreference,
    paths: &[PathBuf],
) -> Vec<Track> {
    expand_with_cue_priority_checked(tracks, preference, paths, || Ok(()))
        .expect("infallible chapter checkpoint")
}

pub(crate) fn expand_with_cue_priority_checked(
    tracks: Vec<Track>,
    preference: CuePreference,
    paths: &[PathBuf],
    mut check: impl FnMut() -> io::Result<()>,
) -> io::Result<Vec<Track>> {
    match preference {
        CuePreference::ExternalFirst | CuePreference::EmbeddedOnly => expand_inner(tracks, None, &mut check),
        CuePreference::ExternalOnly | CuePreference::Never => Ok(tracks),
        CuePreference::EmbeddedFirst => {
            let explicit: HashSet<_> = paths
                .iter()
                .filter(|p| {
                    p.extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("cue"))
                })
                .map(|p| ddb_vfs::canonicalize_local_path(p).unwrap_or_else(|_| p.to_owned()))
                .collect();
            expand_inner(tracks, Some(&explicit), &mut check)
        }
    }
}

fn expand_inner(
    tracks: Vec<Track>,
    preserve_explicit: Option<&HashSet<PathBuf>>,
    check: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<Vec<Track>> {
    let mut output = Vec::with_capacity(tracks.len());
    let mut files = 0;
    let mut new_rows = 0;
    let mut warnings = 0;
    let mut replaced = HashSet::new();
    // The optional path performs an actual cold decode. A large folder import
    // must not launch thousands of such proof processes in one request.
    #[cfg(feature = "ffmpeg-extra")]
    let mut opus_budget = 32;
    for track in tracks {
        check()?;
        let external = track.cue.as_ref().filter(|cue| !cue.embedded);
        let identity = (track.key.uri.clone(), track.key.stream);
        let can_replace = external.is_some_and(|cue| {
            preserve_explicit.is_some_and(|explicit| {
                ddb_vfs::local_path(&cue.sheet_uri).is_ok_and(|sheet| !explicit.contains(&sheet))
            })
        });
        if can_replace && replaced.contains(&identity) {
            continue;
        }
        let eligible = (track.cue.is_none() || can_replace)
            && ddb_vfs::local_path(&track.key.uri)
                .is_ok_and(|path| supported_filename(&path) || path.extension().is_none());
        if files < MAX_AUTOMATIC_FILES && new_rows < MAX_AUTOMATIC_ROWS && eligible {
            files += 1;
            let candidate = can_replace.then(|| {
                let mut source = ddb_playlist::uri_track(&track.key.uri);
                source.key.stream = track.key.stream;
                source
            });
            match from_track(
                candidate.as_ref().unwrap_or(&track),
                #[cfg(feature = "ffmpeg-extra")]
                &mut opus_budget,
            ) {
                Ok(rows) if !rows.is_empty() && new_rows + rows.len() <= MAX_AUTOMATIC_ROWS => {
                    new_rows += rows.len();
                    if can_replace {
                        replaced.insert(identity);
                    }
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
    Ok(output)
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

    #[cfg(all(feature = "ffmpeg-extra", target_os = "linux"))]
    #[test]
    #[ignore = "requires local ffmpeg/ffprobe with the Opus encoder"]
    fn app_exposes_and_opens_only_the_verified_exact_opus_chapters() -> io::Result<()> {
        use ddb_plugin_api::AudioMut;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("synthetic.opus");
        let ok = std::process::Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=427:sample_rate=48000:duration=1.5",
                "-c:a",
                "libopus",
                "-metadata",
                "CHAPTER001=00:00:00.000",
                "-metadata",
                "CHAPTER001NAME=First",
                "-metadata",
                "CHAPTER002=00:00:00.500",
                "-metadata",
                "CHAPTER002NAME=Second",
            ])
            .arg(&path)
            .status()?;
        assert!(ok.success());
        let original = ddb_playlist::uri_track(path.to_str().unwrap());
        let rows = expand(vec![original]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].tags["title"], ["First"]);
        assert_eq!(rows[1].tags["title"], ["Second"]);
        assert!(rows[1].key.stream.is_some());
        let expected = TrackRange {
            start: 24_000,
            end: Some(72_000),
        };
        assert_eq!(rows[1].key.range, expected);
        let (mut selected, seekable) = crate::playback::open(&rows[1])?;
        assert!(seekable);
        assert_eq!(selected.position(), 24_000);
        let media = ddb_vfs::Vfs::default().open(path.to_str().unwrap())?;
        let mut whole = ddb_decoders::PcmFactory
            .open_with_source_codec(media, rows[1].key.stream)?
            .decoder;
        whole.seek(24_000)?;
        let mut actual = [0.0; 128];
        let mut oracle = [0.0; 128];
        assert_eq!(selected.read(AudioMut::F32(&mut actual))?, 128);
        assert_eq!(whole.read(AudioMut::F32(&mut oracle))?, 128);
        assert_eq!(actual.map(f32::to_bits), oracle.map(f32::to_bits));
        let mut stale = rows[1].clone();
        stale.key.range.start -= 1;
        assert!(crate::playback::open(&stale).is_err());
        Ok(())
    }
}
