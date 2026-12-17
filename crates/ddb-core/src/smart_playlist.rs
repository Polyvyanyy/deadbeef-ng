//! Bounded, metadata-only predicates for smart playlists.
use crate::TrackStatistics;
use ddb_plugin_api::{Encoding, Format, TagMap, Track};
use serde::{de, Deserialize, Deserializer, Serialize};
use std::io;

const MAX_QUERY_BYTES: usize = 4096;
const MAX_CLAUSES: usize = 16;
const MAX_TEXT_BYTES: usize = 256;
const MAX_NAME_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Compare {
    Less,
    AtMost,
    Equal,
    AtLeast,
    Greater,
}

impl Compare {
    fn matches(self, actual: u32, threshold: u32) -> bool {
        match self {
            Self::Less => actual < threshold,
            Self::AtMost => actual <= threshold,
            Self::Equal => actual == threshold,
            Self::AtLeast => actual >= threshold,
            Self::Greater => actual > threshold,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Signal {
    Pcm,
    Dsd,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Predicate {
    Format(Signal),
    SampleRate(Compare, u32),
    Genre(String),
    Rating(Compare, u32),
}

/// A conjunction of validated predicates. It does not open, probe or guess any source.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Query(Vec<Predicate>, Option<Autoplaylist>);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Autoplaylist {
    AllMusic,
    RecentlyAdded,
    RecentlyPlayed,
    MostPlayed,
}

impl Autoplaylist {
    pub const ALL: [Self; 4] = [
        Self::AllMusic,
        Self::RecentlyAdded,
        Self::RecentlyPlayed,
        Self::MostPlayed,
    ];

    pub const fn expression(self) -> &'static str {
        match self {
            Self::AllMusic => "AUTOPLAYLIST ALL_MUSIC",
            Self::RecentlyAdded => "AUTOPLAYLIST RECENTLY_ADDED",
            Self::RecentlyPlayed => "AUTOPLAYLIST RECENTLY_PLAYED",
            Self::MostPlayed => "AUTOPLAYLIST MOST_PLAYED",
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::AllMusic => "All Music",
            Self::RecentlyAdded => "Recently Added",
            Self::RecentlyPlayed => "Recently Played",
            Self::MostPlayed => "Most Played",
        }
    }

    /// Higher values appear first, ties retain scan order.
    pub fn rank(self, stats: TrackStatistics, now_unix_secs: u64) -> Option<u64> {
        let cutoff = now_unix_secs.saturating_sub(30 * 24 * 60 * 60);
        match self {
            Self::AllMusic => Some(0),
            Self::RecentlyAdded => stats.added_unix_secs.filter(|time| *time >= cutoff),
            Self::RecentlyPlayed => stats.last_played_unix_secs.filter(|time| *time >= cutoff),
            Self::MostPlayed => (stats.play_count != 0).then_some(stats.play_count),
        }
    }
}

/// A named expression with its validated predicate. Only the source text is
/// serialized; reopening a definition always validates it against this parser.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Definition {
    name: String,
    expression: String,
    #[serde(skip)]
    query: Query,
}

impl Definition {
    pub fn new(name: impl Into<String>, expression: impl Into<String>) -> io::Result<Self> {
        let name = name.into();
        if name.is_empty()
            || name.len() > MAX_NAME_BYTES
            || name.trim() != name
            || name.chars().any(char::is_control)
        {
            return Err(invalid("invalid smart playlist name"));
        }
        let expression = expression.into();
        if expression.len() > MAX_QUERY_BYTES {
            return Err(invalid("smart playlist expression exceeds its size limit"));
        }
        if expression
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\r' | '\n' | '\t'))
        {
            return Err(invalid("control character in smart playlist expression"));
        }
        let query = Query::compile(&expression)?;
        Ok(Self {
            name,
            expression,
            query,
        })
    }

    pub fn builtin(kind: Autoplaylist) -> Self {
        Self {
            name: kind.name().into(),
            expression: kind.expression().into(),
            query: Query(Vec::new(), Some(kind)),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn expression(&self) -> &str {
        &self.expression
    }

    pub fn query(&self) -> &Query {
        &self.query
    }
}

impl<'de> Deserialize<'de> for Definition {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Text {
            name: String,
            expression: String,
        }
        let Text { name, expression } = Text::deserialize(deserializer)?;
        Self::new(name, expression).map_err(de::Error::custom)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueryDiagnostic {
    /// UTF-8 byte range in the source; safe to map to a GTK text selection.
    pub start: usize,
    pub end: usize,
    pub message: String,
}

impl std::fmt::Display for QueryDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for QueryDiagnostic {}

fn diagnostic(source: &str, start: usize, end: usize, message: impl ToString) -> QueryDiagnostic {
    let end = if end > start {
        end
    } else {
        start + source[start..].chars().next().map_or(0, char::len_utf8)
    };
    QueryDiagnostic {
        start,
        end,
        message: message.to_string(),
    }
}

impl Query {
    /// Parse one or more predicates separated by `AND` (case insensitive).
    ///
    /// Supported fields:
    /// - `format IS "DSD"` or `format IS "PCM"`: decoded signal family, not codec.
    /// - `sample_rate >= 96000` and `rating >= 4`: unsigned numbers with
    ///   `<`, `<=`, `=`, `>=` or `>`. Ratings are normalized to 0–5 stars.
    /// - `genre HAS "Jazz"`: literal full value, case insensitive, across all genre tags.
    ///
    /// Quoted strings support only escaped quotes and backslashes. No shell,
    /// regular expressions, filename matching or implicit grouping is supported.
    pub fn compile(source: &str) -> io::Result<Self> {
        Self::compile_detailed(source)
            .map_err(|diagnostic| io::Error::new(io::ErrorKind::InvalidInput, diagnostic))
    }

    pub fn compile_detailed(source: &str) -> Result<Self, QueryDiagnostic> {
        if source.len() > MAX_QUERY_BYTES {
            let start = source
                .char_indices()
                .map(|(offset, _)| offset)
                .take_while(|offset| *offset <= MAX_QUERY_BYTES)
                .last()
                .unwrap_or(0);
            return Err(diagnostic(
                source,
                start,
                source.len(),
                "smart playlist expression exceeds its size limit",
            ));
        }
        if let Some(kind) = Autoplaylist::ALL.into_iter().find(|kind| {
            let mut supplied = source.split_ascii_whitespace();
            kind.expression().split_ascii_whitespace().all(|word| {
                supplied
                    .next()
                    .is_some_and(|token| token.eq_ignore_ascii_case(word))
            }) && supplied.next().is_none()
        }) {
            return Ok(Self(Vec::new(), Some(kind)));
        }
        let mut input = Input(source);
        let mut predicates = Vec::new();
        loop {
            let start = source.len() - input.0.trim_start().len();
            if predicates.len() == MAX_CLAUSES {
                return Err(diagnostic(
                    source,
                    start,
                    source.len(),
                    "smart playlist has too many predicates",
                ));
            }
            let predicate = input
                .predicate()
                .map_err(|error| diagnostic(source, start, source.len() - input.0.len(), error))?;
            predicates.push(predicate);
            input.space();
            if input.0.is_empty() {
                return Ok(Self(predicates, None));
            }
            let start = source.len() - input.0.len();
            input
                .expect_word("AND", "expected AND between smart playlist predicates")
                .map_err(|error| diagnostic(source, start, source.len() - input.0.len(), error))?;
        }
    }

    pub fn autoplaylist(&self) -> Option<Autoplaylist> {
        self.1
    }

    /// Evaluate existing metadata only. Supply a decoder-confirmed source format
    /// when known; it takes precedence for rate. For native DSD, the rate is
    /// source bits per second per channel. Unknown values do not match.
    pub fn matches(&self, track: &Track, source_format: Option<Format>) -> bool {
        self.matches_metadata(&track.tags, track.sample_rate, source_format)
    }

    /// Evaluate borrowed index metadata without constructing or cloning a track.
    pub fn matches_metadata(
        &self,
        tags: &TagMap,
        sample_rate: Option<u32>,
        source_format: Option<Format>,
    ) -> bool {
        let format = source_format.filter(|format| format.validate().is_ok());
        let rate = format
            .map(|format| format.rate)
            .or(sample_rate)
            .filter(|rate| *rate != 0);

        self.1.is_none()
            && self.0.iter().all(|predicate| match predicate {
                Predicate::Format(signal) => format.is_some_and(|format| {
                    (format.encoding == Encoding::DsdMsb) == (*signal == Signal::Dsd)
                }),
                Predicate::SampleRate(compare, threshold) => {
                    rate.is_some_and(|rate| compare.matches(rate, *threshold))
                }
                Predicate::Genre(wanted) => {
                    values(tags, "genre").any(|genre| fold(genre) == *wanted)
                }
                Predicate::Rating(compare, threshold) => values(tags, "rating")
                    .filter_map(|value| value.trim().parse::<u32>().ok())
                    .any(|stars| stars <= 5 && compare.matches(stars, *threshold)),
            })
    }
}

fn values<'a>(tags: &'a TagMap, field: &'static str) -> impl Iterator<Item = &'a str> {
    tags.iter()
        .filter(move |(name, _)| name.eq_ignore_ascii_case(field))
        .flat_map(|(_, values)| values.iter().map(String::as_str))
}

fn fold(text: &str) -> String {
    let mut folded = String::with_capacity(text.len());
    for ch in text.trim().chars() {
        match ch {
            'ß' | 'ẞ' => folded.push_str("ss"),
            'ı' => folded.push('ı'),
            _ => folded.extend(ch.to_uppercase().flat_map(char::to_lowercase)),
        }
    }
    folded
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

struct Input<'a>(&'a str);

impl<'a> Input<'a> {
    fn space(&mut self) {
        self.0 = self.0.trim_start();
    }

    fn take_ascii(&mut self, predicate: impl Fn(u8) -> bool) -> &'a str {
        self.space();
        let end = self.0.bytes().take_while(|b| predicate(*b)).count();
        let (token, rest) = self.0.split_at(end);
        self.0 = rest;
        token
    }

    fn word(&mut self) -> &'a str {
        self.take_ascii(|b| b.is_ascii_alphanumeric() || b == b'_')
    }

    fn expect_word(&mut self, word: &str, message: &'static str) -> io::Result<()> {
        if self.word().eq_ignore_ascii_case(word) {
            Ok(())
        } else {
            Err(invalid(message))
        }
    }

    fn number(&mut self) -> io::Result<u32> {
        self.take_ascii(|b| b.is_ascii_digit())
            .parse()
            .map_err(|_| invalid("expected an unsigned integer in smart playlist predicate"))
    }

    fn compare(&mut self) -> io::Result<Compare> {
        self.space();
        for (operator, compare) in [
            ("<=", Compare::AtMost),
            (">=", Compare::AtLeast),
            ("<", Compare::Less),
            ("=", Compare::Equal),
            (">", Compare::Greater),
        ] {
            if let Some(rest) = self.0.strip_prefix(operator) {
                self.0 = rest;
                return Ok(compare);
            }
        }
        Err(invalid(
            "expected <, <=, =, >= or > in smart playlist predicate",
        ))
    }

    fn quoted(&mut self) -> io::Result<String> {
        self.space();
        self.0 = self
            .0
            .strip_prefix('"')
            .ok_or_else(|| invalid("expected a quoted smart playlist value"))?;
        let mut rest = self.0.chars();
        let mut text = String::new();
        while let Some(ch) = rest.next() {
            let ch = match ch {
                '"' => {
                    self.0 = rest.as_str();
                    return Ok(text);
                }
                '\\' => match rest.next() {
                    Some(ch @ ('"' | '\\')) => ch,
                    _ => return Err(invalid("invalid escape in smart playlist value")),
                },
                ch if ch.is_control() => {
                    return Err(invalid("control character in smart playlist value"))
                }
                ch => ch,
            };
            if text.len() + ch.len_utf8() > MAX_TEXT_BYTES {
                return Err(invalid("smart playlist value exceeds its size limit"));
            }
            text.push(ch);
        }
        Err(invalid("unterminated smart playlist value"))
    }

    fn predicate(&mut self) -> io::Result<Predicate> {
        match self.word().to_ascii_lowercase().as_str() {
            "format" => {
                self.expect_word("IS", "expected IS after format")?;
                match self.quoted()?.to_ascii_lowercase().as_str() {
                    "dsd" => Ok(Predicate::Format(Signal::Dsd)),
                    "pcm" => Ok(Predicate::Format(Signal::Pcm)),
                    _ => Err(invalid("format must be DSD or PCM")),
                }
            }
            "sample_rate" => {
                let compare = self.compare()?;
                let rate = self.number()?;
                if rate == 0 {
                    return Err(invalid("sample_rate must be greater than zero"));
                }
                Ok(Predicate::SampleRate(compare, rate))
            }
            "genre" => {
                self.expect_word("HAS", "expected HAS after genre")?;
                let value = fold(&self.quoted()?);
                if value.is_empty() {
                    return Err(invalid("genre cannot be blank"));
                }
                Ok(Predicate::Genre(value))
            }
            "rating" => {
                let compare = self.compare()?;
                let stars = self.number()?;
                if stars > 5 {
                    return Err(invalid("rating must be between zero and five stars"));
                }
                Ok(Predicate::Rating(compare, stars))
            }
            "" => Err(invalid("expected a smart playlist field")),
            _ => Err(invalid("unknown smart playlist field")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_definitions_round_trip_only_validated_source() -> io::Result<()> {
        let expression = "genre HAS \"Jazz\"\nAND rating >= 4";
        let definition = Definition::new("Джаз", expression)?;
        let encoded = serde_json::to_value(&definition).map_err(io::Error::other)?;
        assert_eq!(
            encoded,
            serde_json::json!({"name":"Джаз","expression":expression})
        );
        let reopened: Definition = serde_json::from_value(encoded).map_err(io::Error::other)?;
        assert_eq!(reopened, definition);
        let tags: TagMap = [
            ("genre".into(), vec!["rock".into(), "JAZZ".into()]),
            ("rating".into(), vec!["4".into()]),
        ]
        .into();
        assert!(reopened.query().matches_metadata(&tags, None, None));

        for (name, expression) in [
            (" ", "rating = 5"),
            ("unsafe\u{0000}", "rating = 5"),
            ("Good", "shell IS \"run\""),
            ("Good", "rating >= 500"),
        ] {
            let input = serde_json::json!({"name":name,"expression":expression});
            assert!(serde_json::from_value::<Definition>(input).is_err());
        }
        let oversized =
            serde_json::json!({"name":"Good","expression":" ".repeat(MAX_QUERY_BYTES + 1)});
        assert!(serde_json::from_value::<Definition>(oversized).is_err());
        let injected_ast = serde_json::json!({"name":"Good","expression":"rating = 5","query":[]});
        assert!(serde_json::from_value::<Definition>(injected_ast).is_err());
        Ok(())
    }

    #[test]
    fn smart_predicates_use_only_typed_source_facts_and_all_tag_values() -> io::Result<()> {
        let mut track = ddb_playlist::uri_track("looks-like-DSD-192000.ts");
        let dsd = Format {
            rate: 2_822_400,
            channels: 2,
            channel_mask: 0,
            encoding: Encoding::DsdMsb,
        };
        let match_all = Query::compile(
            r#"format IS "DSD" AND sample_rate >= 96000 AND genre HAS "Jazz" and rating >= 4"#,
        )?;
        assert!(!match_all.matches(&track, None));
        assert!(!Query::compile("sample_rate < 96000")?.matches(&track, None));
        assert!(!Query::compile("rating <= 5")?.matches(&track, None));

        track
            .tags
            .insert("GENRE".into(), vec!["Blues".into(), "JAZZ".into()]);
        track
            .tags
            .insert("rating".into(), vec!["100".into(), "4".into()]);
        assert!(!match_all.matches(&track, None));
        assert!(match_all.matches(&track, Some(dsd)));
        let pcm = Format {
            rate: 48_000,
            encoding: Encoding::S32 { valid_bits: 24 },
            ..dsd
        };
        track.sample_rate = Some(96_000);
        assert!(!match_all.matches(&track, Some(pcm)));
        assert!(Query::compile("sample_rate=96000")?.matches(&track, None));
        assert!(!Query::compile("sample_rate>=96000")?.matches(&track, Some(pcm)));
        assert!(Query::compile(r#"FORMAT is "pCm""#)?.matches(&track, Some(pcm)));
        assert!(!Query::compile("rating > 4")?.matches(&track, None));
        assert!(!Query::compile(r#"genre HAS "jaz""#)?.matches(&track, None));
        Ok(())
    }

    #[test]
    fn genre_matching_folds_case_without_interpreting_query_text() -> io::Result<()> {
        let mut track = ddb_playlist::uri_track("song.flac");
        track.tags.insert(
            "genre".into(),
            vec![
                "Straße".into(),
                "ФЬЮЖН".into(),
                r#"Folk "Live" \ Set"#.into(),
            ],
        );
        assert!(Query::compile(r#"genre HAS "STRASSE""#)?.matches(&track, None));
        assert!(Query::compile(r#"genre HAS "фьюжн""#)?.matches(&track, None));
        assert!(Query::compile(r#"genre HAS "FOLK \"live\" \\ set""#)?.matches(&track, None));
        assert!(!Query::compile(r#"genre HAS ".*""#)?.matches(&track, None));
        track.tags.insert("genre".into(), vec![".*".into()]);
        assert!(Query::compile(r#"genre HAS ".*""#)?.matches(&track, None));
        Ok(())
    }

    #[test]
    fn rejects_invalid_smart_queries_and_bounds_the_grammar() {
        for bad in [
            "",
            "path IS \"*.flac\"",
            "format HAS \"DSD\"",
            "format IS \"FLAC\"",
            "genre IS \"Jazz\"",
            "genre HAS \"\"",
            "genre HAS \"Jazz",
            "genre HAS \"bad\\n\"",
            "rating >= -1",
            "rating >= 6",
            "rating >= 4.5",
            "sample_rate >= 0",
            "sample_rate >= 4294967296",
            "rating >= 4 OR rating <= 2",
            "rating >= 4 AND",
            "rating >= 4; rating >= 1",
        ] {
            assert_eq!(
                Query::compile(bad).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "{bad}"
            );
        }
        assert!(Query::compile(&["rating >= 0"; MAX_CLAUSES].join(" AND ")).is_ok());
        assert!(Query::compile(&["rating >= 0"; MAX_CLAUSES + 1].join(" AND ")).is_err());
        assert!(
            Query::compile(&format!("genre HAS \"{}\"", "x".repeat(MAX_TEXT_BYTES + 1))).is_err()
        );
        assert!(Query::compile(&" ".repeat(MAX_QUERY_BYTES + 1)).is_err());
    }
}
