//! Native playlist clipboard validation. File imports use their own URI rules.
use super::{invalid, invalid_json, Document, TrackRecord};
use ddb_plugin_api::Track;
use serde::de::{self, Deserializer, SeqAccess, Visitor};
use std::{fmt, io};

pub const CLIPBOARD_MAX_BYTES: usize = 4 * 1024 * 1024;
pub const CLIPBOARD_MAX_TRACKS: usize = 10_000;
const MAX_LOCATION_BYTES: usize = 4096;
const MAX_TAG_FIELDS: usize = 256;
const MAX_TAG_VALUES: usize = 64;
const MAX_TAG_KEY_BYTES: usize = 128;
const MAX_TAG_VALUE_BYTES: usize = 64 * 1024;

/// Parse an in-memory native JSON copy. Locations remain exactly as serialized;
/// this never rebases relative paths or opens any reference in the document.
pub fn import_native_clipboard(data: &[u8]) -> io::Result<Vec<Track>> {
    if data.is_empty() || data.len() > CLIPBOARD_MAX_BYTES {
        return Err(invalid(
            "native clipboard payload is empty or exceeds 4 MiB",
        ));
    }
    let document: Document<ClipboardRows> = serde_json::from_slice(data).map_err(invalid_json)?;
    if document.version != 1 {
        return Err(invalid("unsupported native clipboard version"));
    }
    if document.tracks.0.is_empty() {
        return Err(invalid("native clipboard playlist has no tracks"));
    }
    Ok(document.tracks.0)
}

struct ClipboardRows(Vec<Track>);

impl<'de> de::Deserialize<'de> for ClipboardRows {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Rows;
        impl<'de> Visitor<'de> for Rows {
            type Value = ClipboardRows;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an array of native playlist tracks")
            }

            fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Self::Value, S::Error> {
                let mut rows = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(256));
                while let Some(row) = seq.next_element::<TrackRecord>()? {
                    if rows.len() == CLIPBOARD_MAX_TRACKS {
                        return Err(de::Error::custom("native clipboard exceeds 10,000 tracks"));
                    }
                    validate(&row).map_err(de::Error::custom)?;
                    rows.push(row.into_track(|uri| uri).map_err(de::Error::custom)?);
                }
                Ok(ClipboardRows(rows))
            }
        }
        deserializer.deserialize_seq(Rows)
    }
}

fn validate(row: &TrackRecord) -> io::Result<()> {
    fn location(text: &str) -> bool {
        !text.trim().is_empty()
            && text.len() <= MAX_LOCATION_BYTES
            && !text.chars().any(char::is_control)
    }

    if !location(&row.uri)
        || row
            .cue
            .as_ref()
            .is_some_and(|cue| !location(&cue.sheet_uri))
    {
        return Err(invalid("invalid native clipboard media or CUE location"));
    }
    if row.sample_rate == Some(0) || row.end.is_some_and(|end| end <= row.start) {
        return Err(invalid("invalid native clipboard range or sample rate"));
    }
    if row.tags.len() > MAX_TAG_FIELDS
        || row.tags.iter().any(|(key, values)| {
            key.trim().is_empty()
                || key.len() > MAX_TAG_KEY_BYTES
                || key.chars().any(char::is_control)
                || values.len() > MAX_TAG_VALUES
                || values
                    .iter()
                    .any(|value| value.len() > MAX_TAG_VALUE_BYTES || value.contains('\0'))
        })
    {
        return Err(invalid("invalid or oversized native clipboard metadata"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddb_plugin_api::{PlaylistFormat, TrackRange};
    use serde_json::json;

    #[test]
    fn native_clipboard_checks_types_and_bounds_without_rewriting_locations() -> io::Result<()> {
        let valid = json!({"version":1,"tracks":[{
            "uri":"../source\\disc.flac","stream": 2,"start": 100,"end": 400,"sample_rate": 88200,
            "cue":{"sheet_uri":"../sheets\\disc.cue","number": 3,"embedded": false},
            "tags":{"title":["First\nline","Second","Second"]}
        }]});
        let raw = serde_json::to_vec(&valid)?;
        let imported = import_native_clipboard(&raw)?;
        assert_eq!(imported[0].key.uri, "../source\\disc.flac");
        assert_eq!(imported[0].key.range, TrackRange::new(100, Some(400))?);
        assert_eq!(imported[0].key.stream, Some(2));
        assert_eq!(
            imported[0].cue.as_ref().unwrap().sheet_uri,
            "../sheets\\disc.cue"
        );
        assert_eq!(
            imported[0].tags["title"],
            ["First\nline", "Second", "Second"]
        );
        let file_import = crate::Format::Json.import(&raw, "/synthetic/playlist.json")?;
        assert_eq!(file_import[0].key.uri, "/synthetic/../source/disc.flac");
        assert_eq!(
            file_import[0].cue.as_ref().unwrap().sheet_uri,
            "/synthetic/../sheets/disc.cue"
        );

        let native_row = r#"{"uri":"../music/sample.flac"}"#;
        for count in [CLIPBOARD_MAX_TRACKS, CLIPBOARD_MAX_TRACKS + 1] {
            let tracks = vec![native_row; count].join(",");
            let bytes = format!("{{\"version\":1,\"tracks\":[{tracks}]}}");
            match import_native_clipboard(bytes.as_bytes()) {
                Ok(rows) => assert_eq!(rows.len(), count.min(CLIPBOARD_MAX_TRACKS)),
                Err(_) => assert!(count > CLIPBOARD_MAX_TRACKS),
            }
        }

        for malformed in [
            json!({"version":2,"tracks":[{"uri":"song.flac"}]}),
            json!({"version":1,"tracks":[]}),
            json!({"version":1,"tracks":[{"uri":""}]}),
            json!({"version":1,"tracks":[{"uri":"ab\0.cd"}]}),
            json!({"version":1,"tracks":[{"uri":"x".repeat(MAX_LOCATION_BYTES+1)}]}),
            json!({"version":1,"tracks":[{"uri":"song.flac","start":123,"end":122}]}),
            json!({"version":1,"tracks":[{"uri":"song.flac","start":123,"end":123}]}),
            json!({"version":1,"tracks":[{"uri":"song.flac","sample_rate":0}]}),
            json!({"version":1,"tracks":[{"uri":"song.flac","cue":{"sheet_uri":"","number":1,"embedded":false}}]}),
            json!({"version":1,"tracks":[{"uri":"song.flac","tags":{"title":[12]}}]}),
            json!({"version":1,"tracks":[{"uri":"song.flac","tags":{"title":vec!["title";MAX_TAG_VALUES+1]}}]}),
            json!({"version":1,"tracks":[{"uri":"song.flac","tags":{"title":["x".repeat(MAX_TAG_VALUE_BYTES+1)]}}]}),
            json!({"version":1,"tracks":[{"uri":"song.flac","tags":{"title":["A\0B"]}}]}),
        ] {
            assert!(import_native_clipboard(&serde_json::to_vec(&malformed)?).is_err());
        }
        assert!(import_native_clipboard(&vec![b' '; CLIPBOARD_MAX_BYTES + 1]).is_err());
        Ok(())
    }
}
