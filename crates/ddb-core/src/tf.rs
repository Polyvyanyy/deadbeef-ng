use crate::{SourceCodec, TrackStatistics};
use ddb_plugin_api::Track;
use std::{borrow::Cow, collections::BTreeMap, io};
use unicode_width::UnicodeWidthStr;

mod diagnostics;
pub use diagnostics::{ContextInput, Diagnostic, Diagnostics};

const LIMIT: usize = 65_536;
fn invalid(s: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, s)
}

#[derive(Clone, Debug)]
enum Node {
    Text(String),
    Field(String),
    Optional(Vec<Node>),
    Call(String, Vec<Vec<Node>>),
    Tone(i8, Vec<Node>),
}

#[derive(Clone, Debug)]
pub struct Program(Vec<Node>);

/// Built-in playlist columns, which take their text from the row rather than a template.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Column {
    FileNumber,
    Playing,
}

#[derive(Default)]
pub struct Context<'a> {
    pub track: Option<&'a Track>,
    pub statistics: Option<TrackStatistics>,
    pub bits_per_sample: Option<u8>,
    pub playlist: Option<&'a str>,
    pub items: &'a [Track],
    /// One-based visible row index.
    pub list_index: Option<usize>,
    /// One-based manual baseline position, when the playlist projection
    /// explicitly provides it. Independent of sort, search and visible index.
    pub original_index: Option<usize>,
    pub column: Option<Column>,
    pub list_total: Option<usize>,
    /// One-based positions of this row in the queue, in playback order.
    pub queue_indices: &'a [usize],
    pub queue_total: usize,
    /// Relative position for this exact current row. Only rendered when this
    /// row is playing or paused, never from an inactive or buffering playhead.
    pub position_frames: Option<u64>,
    pub rate: u32,
    pub channels: Option<u16>,
    pub selected_seconds: Option<u64>,
    pub playback_bitrate: Option<u32>,
    /// State of the evaluated row, not global transport state.
    pub playing: bool,
    /// Whether the evaluated row is the current paused row.
    pub paused: bool,
    pub random_seed: u64,
    /// Omit fields that advance while playback is running.
    pub suppress_dynamic: bool,
    /// Return a five-digit key for plain numeric track numbers.
    pub sortable_track_number: bool,
    /// Preserve control characters for multiline consumers. Playlist labels
    /// normalize line breaks and tabs to underscores by default.
    pub multiline: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub rgb: Option<[u8; 3]>,
    pub tint: i8,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyleSpan {
    pub start: usize,
    pub end: usize,
    pub style: Style,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rendered {
    pub text: String,
    pub styles: Vec<StyleSpan>,
}

struct Parser<'a> {
    rest: &'a str,
    line_start: bool,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.rest.chars().next()
    }
    fn pop(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.rest = &self.rest[ch.len_utf8()..];
        Some(ch)
    }

    fn nodes(&mut self, depth: usize, stops: &[char]) -> io::Result<Vec<Node>> {
        if depth > 32 {
            return Err(invalid("title format nesting exceeds limit"));
        }
        let mut nodes = Vec::new();
        let mut text = String::new();
        while let Some(ch) = self.peek().filter(|ch| !stops.contains(ch)) {
            self.pop();
            let line_start = self.line_start;
            self.line_start = false;
            match ch {
                '\n' | '\r' => self.line_start = true,
                '/' if line_start && self.peek() == Some('/') => {
                    self.rest = self.rest.split_once('\n').map_or("", |(_, tail)| tail);
                    self.line_start = true;
                }
                '\\' => {
                    if let Some(literal) = self.pop() {
                        text.push(literal);
                    }
                }
                '\'' => {
                    if self.peek() == Some('\'') {
                        self.pop();
                        text.push('\'');
                    } else {
                        // The following adjacent quoted literal starts a new segment.
                        loop {
                            let c = self
                                .pop()
                                .ok_or_else(|| invalid("unterminated title format literal"))?;
                            if c == '\'' {
                                break;
                            }
                            text.push(c);
                        }
                    }
                }
                '%' | '$' | '[' | '<' | '>' => {
                    if !text.is_empty() {
                        nodes.push(Node::Text(std::mem::take(&mut text)));
                    }
                    match ch {
                        '%' => {
                            let (name, tail) = self
                                .rest
                                .split_once('%')
                                .ok_or_else(|| invalid("unterminated title format field"))?;
                            self.rest = tail;
                            if name.is_empty() {
                                text.push('%');
                            } else {
                                nodes.push(Node::Field(case_key(name)));
                            }
                        }
                        '[' => {
                            let optional = self.nodes(depth + 1, &[']'])?;
                            if self.pop() != Some(']') {
                                return Err(invalid("unclosed title format optional"));
                            }
                            nodes.push(Node::Optional(optional));
                        }
                        '<' | '>' => {
                            let mut count = 1_i8;
                            while self.peek() == Some(ch) {
                                self.pop();
                                count = count.checked_add(1).ok_or_else(|| {
                                    invalid("title format tint depth exceeds limit")
                                })?;
                            }
                            let close = if ch == '<' { '>' } else { '<' };
                            let mut delimiters = stops.to_vec();
                            delimiters.push(close);
                            let body = self.nodes(depth + 1, &delimiters)?;
                            if self.peek().is_some() {
                                for _ in 0..count {
                                    if self.pop() != Some(close) {
                                        return Err(invalid(
                                            "mismatched title format tint markers",
                                        ));
                                    }
                                }
                            }
                            nodes.push(Node::Tone(if ch == '<' { -count } else { count }, body));
                        }
                        '$' => {
                            if self.peek() == Some('$') {
                                self.pop();
                                text.push('$');
                                continue;
                            }
                            let (name, tail) = self
                                .rest
                                .split_once('(')
                                .ok_or_else(|| invalid("title format call requires parentheses"))?;
                            if name.is_empty()
                                || !name.chars().all(|x| x.is_ascii_alphanumeric() || x == '_')
                            {
                                return Err(invalid("invalid title format function name"));
                            }
                            self.rest = tail;
                            let mut args = Vec::new();
                            if self.peek() == Some(')') {
                                self.pop();
                            } else {
                                loop {
                                    args.push(self.nodes(depth + 1, &[',', ')'])?);
                                    match self.pop() {
                                        Some(',') => self.line_start = false,
                                        Some(')') => {
                                            self.line_start = false;
                                            break;
                                        }
                                        _ => return Err(invalid("unclosed title format call")),
                                    }
                                }
                            }
                            nodes.push(Node::Call(name.to_ascii_lowercase(), args));
                        }
                        _ => unreachable!(),
                    }
                }
                _ => text.push(ch),
            }
        }
        if !text.is_empty() {
            nodes.push(Node::Text(text));
        }
        Ok(nodes)
    }
}

#[derive(Default)]
struct Value {
    body: Rendered,
    found: bool,
    missing: bool,
}
impl Value {
    fn text(text: impl Into<String>, found: bool) -> Self {
        Self {
            body: Rendered {
                text: text.into(),
                styles: Vec::new(),
            },
            found,
            missing: false,
        }
    }

    fn missing() -> Self {
        Self {
            missing: true,
            ..Self::default()
        }
    }

    fn slice(&self, start: usize, end: usize) -> Self {
        let body = Rendered {
            text: self.body.text[start..end].to_owned(),
            styles: self
                .body
                .styles
                .iter()
                .filter_map(|span| {
                    let left = span.start.max(start);
                    let right = span.end.min(end);
                    (left < right).then(|| StyleSpan {
                        start: left - start,
                        end: right - start,
                        style: span.style,
                    })
                })
                .collect(),
        };
        Self {
            found: !body.text.is_empty(),
            body,
            missing: self.missing,
        }
    }

    fn append(&mut self, mut next: Value) -> io::Result<()> {
        let at = self.body.text.len();
        if next.body.text.len() > LIMIT - at {
            return Err(invalid("title format output exceeds limit"));
        }
        self.body.text.push_str(&next.body.text);
        self.body
            .styles
            .extend(next.body.styles.drain(..).map(|s| StyleSpan {
                start: s.start + at,
                end: s.end + at,
                style: s.style,
            }));
        self.found |= next.found;
        self.missing |= next.missing;
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RenderMode {
    Legacy,
    SortKey,
    ObservedChannels,
    ObservedMedia(Option<SourceCodec>),
}

impl RenderMode {
    fn observed_channels(self) -> bool {
        matches!(self, Self::ObservedChannels | Self::ObservedMedia(_))
    }
}

struct Eval<'a, 'b> {
    ctx: &'a Context<'b>,
    variables: BTreeMap<String, String>,
    random: u64,
    style: Style,
    steps: usize,
    value_index: Option<i128>,
    mode: RenderMode,
}

impl Program {
    pub(crate) fn uses_statistics(&self) -> bool {
        fn has_statistics(nodes: &[Node]) -> bool {
            nodes.iter().any(|node| match node {
                Node::Field(name) => matches!(
                    name.as_str(),
                    "play_count" | "added" | "last_played" | "rating"
                ),
                Node::Optional(children) | Node::Tone(_, children) => has_statistics(children),
                Node::Call(_, args) => args.iter().any(|arg| has_statistics(arg)),
                Node::Text(_) => false,
            })
        }
        has_statistics(&self.0)
    }

    pub fn compile(source: &str) -> io::Result<Self> {
        if source.len() > LIMIT {
            return Err(invalid("title format expression exceeds limit"));
        }
        Ok(Self(
            Parser {
                rest: source,
                line_start: true,
            }
            .nodes(0, &[])?,
        ))
    }

    pub fn render(&self, context: &Context<'_>) -> io::Result<Rendered> {
        self.render_in_mode(context, RenderMode::Legacy)
    }

    /// For live displays, render channel fields only from nonzero
    /// `context.channels` observed for the current playback epoch. Neither
    /// legacy channel tags nor the default stereo label are used. Other
    /// fields behave exactly as in [Self::render].
    pub fn render_with_observed_channels(&self, context: &Context<'_>) -> io::Result<Rendered> {
        self.render_in_mode(context, RenderMode::ObservedChannels)
    }

    /// Render live channels and codec from current decoder observations,
    /// without falling back to metadata or guessing from the filename.
    /// The independent container field `%format%` stays unknown.
    /// All other fields retain their standard interpretation.
    pub fn render_with_observed_media(
        &self,
        context: &Context<'_>,
        codec: Option<SourceCodec>,
    ) -> io::Result<Rendered> {
        self.render_in_mode(context, RenderMode::ObservedMedia(codec))
    }

    pub(crate) fn render_sort_key(&self, context: &Context<'_>) -> io::Result<String> {
        Ok(self.render_in_mode(context, RenderMode::SortKey)?.text)
    }

    fn render_in_mode(&self, context: &Context<'_>, mode: RenderMode) -> io::Result<Rendered> {
        if let Some(column) = context.column {
            let text = match column {
                Column::FileNumber => context
                    .list_index
                    .map_or_else(String::new, |index| index.to_string()),
                Column::Playing => queue_positions(context.queue_indices)
                    .map_or_else(String::new, |positions| format!("({positions})")),
            };
            if text.len() > LIMIT {
                return Err(invalid("title format column exceeds output limit"));
            }
            return Ok(Rendered {
                text,
                styles: Vec::new(),
            });
        }
        let mut eval = Eval {
            ctx: context,
            variables: BTreeMap::new(),
            random: context.random_seed.max(1),
            style: Style::default(),
            steps: 0,
            value_index: None,
            mode,
        };
        let mut body = eval.nodes(&self.0, false)?.body;
        if !context.multiline {
            // Every replacement is one byte wide: existing style indices remain valid.
            body.text = body.text.replace(|ch: char| ch.is_ascii_control(), "_");
        }
        Ok(body)
    }
}

fn queue_positions(indices: &[usize]) -> Option<String> {
    (!indices.is_empty()).then(|| {
        indices
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(",")
    })
}

fn natural_size(bytes: u64) -> String {
    for (unit, name) in [(1_u64 << 30, "GB"), (1 << 20, "MB"), (1 << 10, "KB")] {
        if bytes >= unit {
            let unit = u128::from(unit);
            let milli = (u128::from(bytes) * 1000 + unit / 2) / unit;
            return format!("{}.{:03} {name}", milli / 1000, milli % 1000);
        }
    }
    format!("{bytes} B")
}

fn parse_int(value: &str) -> i128 {
    let value = value.trim_start();
    let first = usize::from(value.starts_with(['-', '+']));
    let digits = value[first..]
        .bytes()
        .take_while(u8::is_ascii_digit)
        .count();
    value[..first + digits].parse().unwrap_or(0)
}

fn count(n: i128) -> usize {
    n.clamp(0, LIMIT as i128) as usize
}
fn take_chars(s: &str, n: usize) -> &str {
    &s[..s.char_indices().nth(n).map_or(s.len(), |(i, _)| i)]
}
fn repeated(s: &str, n: usize) -> io::Result<String> {
    if s.len().saturating_mul(n) > LIMIT {
        return Err(invalid("title format repetition exceeds limit"));
    }
    Ok(s.repeat(n))
}
fn path_text(s: &str) -> &str {
    if ["http://", "https://", "ftp://"]
        .iter()
        .any(|prefix| s.starts_with(prefix))
    {
        s.split(['?', '#']).next().unwrap_or(s)
    } else {
        s
    }
}
fn basename(s: &str) -> &str {
    path_text(s).rsplit(['/', '\\']).next().unwrap_or("")
}
fn file_stem(s: &str) -> &str {
    let b = basename(s);
    b.rsplit_once('.').map_or(b, |(head, _)| head)
}
fn media_path(uri: &str) -> Cow<'_, str> {
    if uri.starts_with("zip:") {
        if let Ok((_, name)) = ddb_vfs::zip_parts(uri) {
            return Cow::Owned(name);
        }
    }
    if uri.starts_with("file:") {
        if let Ok(path) = ddb_vfs::local_path(uri) {
            if let Ok(text) = path.into_os_string().into_string() {
                return Cow::Owned(text);
            }
        }
    }
    // Also accept the archive path spelling found in old title scripts.
    uri.split_once(".zip:")
        .map_or(Cow::Borrowed(uri), |(_, entry)| Cow::Borrowed(entry))
}

fn simple_lower(ch: char) -> char {
    ch.to_lowercase().next().unwrap_or(ch)
}
fn simple_upper(ch: char) -> char {
    let mut upper = ch.to_uppercase();
    let first = upper.next().unwrap_or(ch);
    if upper.next().is_some() {
        ch
    } else {
        first
    }
}
fn case_key(text: &str) -> String {
    text.chars().map(simple_lower).collect()
}
fn word_break(ch: char) -> bool {
    matches!(ch, ' ' | '(' | ')' | ',' | '/' | '\\' | '|')
}

fn year(text: &str) -> Option<&str> {
    text.get(..4)
        .filter(|prefix| prefix.bytes().all(|byte| byte.is_ascii_digit()))
}
fn frame_millis(frames: u64, rate: u32, round: bool) -> Option<u64> {
    let rate = u128::from(rate);
    let amount = u128::from(frames) * 1000 + if round { rate / 2 } else { 0 };
    amount
        .checked_div(rate)
        .and_then(|value| u64::try_from(value).ok())
}
fn time_ms(millis: u64) -> String {
    format!("{}.{:03}", time(millis / 1000), millis % 1000)
}
fn precise_seconds(millis: u64, decimals: u8) -> String {
    if decimals == 2 {
        let hundredths = millis.saturating_add(5) / 10;
        format!("{}.{:02}", hundredths / 100, hundredths % 100)
    } else {
        format!("{}.{:03}", millis / 1000, millis % 1000)
    }
}
fn time(seconds: u64) -> String {
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            (seconds / 60) % 60,
            seconds % 60
        )
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}
fn crc32(s: &str) -> u32 {
    !s.bytes().fold(!0_u32, |crc, byte| {
        (0..8).fold(crc ^ u32::from(byte), |x, _| {
            (x >> 1) ^ ((x & 1) * 0xedb8_8320)
        })
    })
}
fn roman(mut n: i128) -> String {
    if !(1..=100_000).contains(&n) {
        return String::new();
    }
    let mut out = String::new();
    for (divisor, part) in [
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ] {
        while n >= divisor {
            n -= divisor;
            out.push_str(part);
        }
    }
    out
}

impl Eval<'_, '_> {
    fn exact_tag(&self, name: &str) -> Option<&[String]> {
        self.ctx
            .track
            .and_then(|track| {
                track.tags.get(name).or_else(|| {
                    track
                        .tags
                        .iter()
                        .find(|(k, _)| {
                            k.eq_ignore_ascii_case(name) || (!k.is_ascii() && case_key(k) == name)
                        })
                        .map(|(_, v)| v)
                })
            })
            .map(Vec::as_slice)
    }

    fn indexed_metadata(&self, values: &[String]) -> Option<String> {
        match (self.value_index, values) {
            (_, []) => None,
            (_, [only]) => Some(only.clone()),
            // -1 is the unindexed sentinel; other out-of-range indices are empty.
            (None | Some(-1), _) => Some(values.join(", ")),
            (Some(index), _) => values.get(usize::try_from(index).ok()?).cloned(),
        }
    }

    fn tag(&self, names: &[&str]) -> Option<String> {
        names.iter().find_map(|name| {
            self.indexed_metadata(self.exact_tag(name)?)
                .filter(|s| !s.is_empty())
        })
    }

    // The explicitly numbered fields read the first raw tag value. Unlike
    // ordinary metadata they are not a display join or an indexed selection.
    fn raw_ordinal(&self, names: &[&str]) -> Option<&str> {
        names
            .iter()
            .find_map(|name| self.exact_tag(name)?.first().filter(|s| !s.is_empty()))
            .map(String::as_str)
    }

    fn channels(&self) -> Option<String> {
        let raw = if self.mode.observed_channels() {
            self.ctx.channels.filter(|&n| n != 0)?.to_string()
        } else {
            // Unknown channels use the historic stereo display for real track rows.
            self.ctx
                .channels
                .map(|n| n.to_string())
                .or_else(|| self.tag(&["channels", ":channels"]))
                .or_else(|| self.ctx.track.map(|_| "stereo".to_owned()))?
        };
        Some(match raw.parse::<u16>() {
            Ok(1) => "mono".to_owned(),
            Ok(2) => "stereo".to_owned(),
            _ => raw,
        })
    }

    fn field(&self, name: &str) -> Option<String> {
        let uri = self.ctx.track.map(|t| t.key.uri.as_str());
        let display = || uri.map(media_path);
        let tag = |names: &[&str]| self.tag(names);
        // Only compute these fields on demand; title/artist/album columns do
        // not need to inspect duration tags or playback state for every row.
        let rate = || {
            if self.ctx.rate != 0 {
                self.ctx.rate
            } else {
                self.ctx
                    .track
                    .and_then(|t| t.sample_rate)
                    .or_else(|| {
                        tag(&["samplerate", "sample rate", ":samplerate"])
                            .and_then(|s| s.parse().ok())
                    })
                    .unwrap_or(0)
            }
        };
        let length_frames = || self.ctx.track.and_then(|t| t.key.range.len());
        let length_ms = || {
            length_frames()
                .and_then(|n| frame_millis(n, rate(), true))
                .or_else(|| tag(&["duration_ms"]).and_then(|s| s.parse().ok()))
                .or_else(|| {
                    tag(&["duration"])
                        .and_then(|s| s.parse::<u64>().ok())
                        .and_then(|s| s.checked_mul(1000))
                })
        };
        let rounded_seconds = || length_ms().map(|ms| ms.saturating_add(500) / 1000);
        let active_row = self.ctx.track.is_some() && (self.ctx.playing || self.ctx.paused);
        let position_ms = || {
            (active_row && !self.ctx.suppress_dynamic)
                .then_some(self.ctx.position_frames)
                .flatten()
                .and_then(|n| frame_millis(n, rate(), false))
        };
        let remaining_ms = || {
            position_ms()
                .zip(length_ms())
                .map(|(pos, total)| total.saturating_sub(pos))
        };
        let file_size = || tag(&["filesize", "file_size", ":file_size"]);
        const ARTIST: &[&str] = &[
            "artist",
            "album artist",
            "albumartist",
            "band",
            "composer",
            "performer",
        ];
        const ALBUM_ARTIST: &[&str] = &[
            "album artist",
            "albumartist",
            "band",
            "artist",
            "composer",
            "performer",
        ];
        const TRACK_NUMBER: &[&str] = &["track", "tracknumber", "track number"];
        const DISC_NUMBER: &[&str] = &["disc", "discnumber", "disc number"];
        match name {
            "title" => {
                tag(&["title"]).or_else(|| display().map(|path| file_stem(&path).to_owned()))
            }
            "artist" => tag(ARTIST),
            "album artist" => tag(ALBUM_ARTIST),
            "album" => tag(&["album", "venue"]),
            "track artist" => {
                let artist = tag(ARTIST)?;
                (artist != tag(ALBUM_ARTIST).unwrap_or_default()).then_some(artist)
            }
            "artist sort" | "artistsort" | "sort_artist" => {
                tag(&["artistsort", "artist sort", "artist_sort_order"])
            }
            "album artist sort" | "albumartistsort" | "sort_album_artist" => tag(&[
                "albumartistsort",
                "album artist sort",
                "album_artist_sort_order",
            ]),
            "album sort" | "albumsort" | "sort_album" => {
                tag(&["albumsort", "album sort", "album_title_sort_order"])
            }
            "title sort" | "titlesort" | "sort_title" => {
                tag(&["titlesort", "title sort", "track_title_sort_order"])
            }
            "tracknumber" => self.raw_ordinal(TRACK_NUMBER).map(|raw| {
                // Only a completely numeric value is eligible for zero-padding.
                if raw.bytes().all(|b| b.is_ascii_digit()) {
                    if self.ctx.sortable_track_number {
                        if let Ok(number) = raw.parse::<u128>() {
                            return format!("{number:05}");
                        }
                    } else if raw.len() == 1 {
                        return format!("0{raw}");
                    }
                }
                raw.to_owned()
            }),
            "track number" => self.raw_ordinal(TRACK_NUMBER).map(str::to_owned),
            "track" => tag(TRACK_NUMBER).map(|s| s.split('/').next().unwrap_or("").to_owned()),
            "totaltracks" | "total tracks" => tag(&["numtracks", "totaltracks", "tracktotal"])
                .or_else(|| {
                    tag(&["track"]).and_then(|s| s.split_once('/').map(|x| x.1.to_owned()))
                }),
            "discnumber" => self.raw_ordinal(DISC_NUMBER).map(str::to_owned),
            "disc number" | "disc" => {
                tag(DISC_NUMBER).map(|s| s.split('/').next().unwrap_or("").to_owned())
            }
            "totaldiscs" | "total discs" => tag(&["numdiscs", "totaldiscs", "disctotal"])
                .or_else(|| tag(&["disc"]).and_then(|s| s.split_once('/').map(|x| x.1.to_owned()))),
            "date" => tag(&["date", "year"]),
            "year" => tag(&["year", "date"]).and_then(|x| year(&x).map(str::to_owned)),
            "filename" => display().map(|path| file_stem(&path).to_owned()),
            "filename_ext" => display().map(|path| basename(&path).to_owned()),
            "directoryname" => display().and_then(|path| {
                path_text(&path)
                    .rsplit_once(['/', '\\'])
                    .map(|(head, _)| basename(head).to_owned())
            }),
            "path" => uri.map(|u| u.strip_prefix("file://").unwrap_or(u).to_owned()),
            "_path_raw" | "path_raw" => uri.and_then(|u| {
                if u.starts_with('/') {
                    Some(format!("file://{u}"))
                } else if u.contains("://") {
                    Some(u.to_owned())
                } else {
                    None
                }
            }),
            "length" => rounded_seconds().map(time),
            "length_seconds" => rounded_seconds().map(|n| n.to_string()),
            "length_ex" => length_ms().map(time_ms),
            "length_seconds_fp" => length_ms().map(|ms| precise_seconds(ms, 3)),
            "length_samples" => length_frames().map(|n| n.to_string()),
            "playback_time" => position_ms().map(|ms| time(ms / 1000)),
            "playback_time_seconds" => position_ms().map(|ms| precise_seconds(ms, 2)),
            "playback_time_ms" => position_ms().map(time_ms),
            "playback_time_remaining" => remaining_ms().map(|ms| time(ms / 1000)),
            "playback_time_remaining_seconds" => remaining_ms().map(|ms| precise_seconds(ms, 2)),
            "playback_bitrate" => self
                .ctx
                .playback_bitrate
                .filter(|_| !self.ctx.suppress_dynamic)
                .map(|n| n.to_string()),
            "selection_playback_time" => self.ctx.selected_seconds.map(time),
            "_deadbeef_version" => Some(env!("CARGO_PKG_VERSION").to_owned()),
            "samplerate" | "sample rate" => {
                let value = rate();
                (value != 0).then(|| value.to_string())
            }
            "play_count" => self
                .ctx
                .statistics
                .map(|stats| stats.play_count.to_string())
                .or_else(|| tag(&["play_count", "playcount"])),
            "added" => self
                .ctx
                .statistics
                .and_then(|stats| stats.added_unix_secs)
                .map(|seconds| seconds.to_string())
                .or_else(|| tag(&["added", "added_at"])),
            "last_played" => self
                .ctx
                .statistics
                .and_then(|stats| stats.last_played_unix_secs)
                .map(|seconds| seconds.to_string())
                .or_else(|| tag(&["last_played", "lastplayed"])),
            "rating" => self
                .ctx
                .statistics
                .and_then(|stats| stats.rating)
                .map(|rating| rating.to_string())
                .or_else(|| tag(&["rating"])),
            "dr" => tag(&["dr", "dynamic_range", "dynamic range"]),
            "lufs" => tag(&["lufs", "integrated_lufs", "integrated lufs"]),
            "true_peak" => tag(&["true_peak", "true peak", "true_peak_dbtp"]),
            "encoder" => tag(&["encoder", "encoded by", "tenc", "encodedby"]),
            "bits_per_sample" | "bitspersample" => self
                .ctx
                .bits_per_sample
                .map(|bits| bits.to_string())
                .or_else(|| {
                    tag(&[
                        "bits_per_sample",
                        "bits per sample",
                        "bitspersample",
                        ":bps",
                    ])
                }),
            "station" => tag(&["station"]),
            "channels" => self.channels(),
            "bitrate" => tag(&["bitrate", ":bitrate"]),
            "codec" => match self.mode {
                RenderMode::ObservedMedia(codec) => codec.map(|codec| codec.label().to_owned()),
                _ => tag(&["codec", "filetype", ":filetype"]),
            },
            "format" if matches!(self.mode, RenderMode::ObservedMedia(_)) => None,
            "filesize" => file_size(),
            "filesize_natural" => file_size()
                .and_then(|size| size.parse().ok())
                .map(natural_size),
            "replaygain_album_gain" => tag(&["replaygain_album_gain", ":replaygain_albumgain"]),
            "replaygain_album_peak" => tag(&["replaygain_album_peak", ":replaygain_albumpeak"]),
            "replaygain_track_gain" => tag(&["replaygain_track_gain", ":replaygain_trackgain"]),
            "replaygain_track_peak" => tag(&["replaygain_track_peak", ":replaygain_trackpeak"]),
            "_playlist_name" => self.ctx.playlist.map(str::to_owned),
            "list_index" => Some(format!(
                "{n:0width$}",
                n = self.ctx.list_index.unwrap_or(0),
                width = self.ctx.list_total.unwrap_or(1).to_string().len()
            )),
            "original_index" => self
                .ctx
                .original_index
                .filter(|index| *index != 0)
                .map(|index| index.to_string())
                .or_else(|| tag(&["original_index"])),
            "list_total" => self.ctx.list_total.map(|n| n.to_string()),
            "queue_index" => self.ctx.queue_indices.first().map(|n| n.to_string()),
            "queue_indexes" => queue_positions(self.ctx.queue_indices),
            "queue_total" => Some(self.ctx.queue_total.to_string()),
            "isplaying" => active_row.then_some("1".into()),
            "ispaused" => (self.ctx.track.is_some() && self.ctx.paused).then_some("1".into()),
            name => tag(&[name]),
        }
        .filter(|s| !s.is_empty())
    }

    fn nodes(&mut self, nodes: &[Node], optional: bool) -> io::Result<Value> {
        let mut result = Value::default();
        let mut skipped = false;
        let mut emitted = false;
        for node in nodes {
            self.steps += 1;
            if self.steps > LIMIT {
                return Err(invalid("title format evaluation exceeds limit"));
            }
            let mut value = match node {
                Node::Field(name) => self
                    .field(name)
                    .map_or_else(Value::missing, |s| Value::text(s, true)),
                Node::Text(text) => Value::text(text, false),
                Node::Optional(nodes) => {
                    let old = self.style;
                    let value = self.nodes(nodes, true)?;
                    if value.missing {
                        self.style = old;
                        skipped = true;
                        continue;
                    }
                    emitted = true;
                    value
                }
                Node::Call(name, args) => self.call(name, args, optional)?,
                Node::Tone(delta, body) => {
                    let tint = self.style.tint;
                    self.style.tint = tint.saturating_add(*delta);
                    let value = self.nodes(body, optional)?;
                    self.style.tint = tint;
                    value
                }
            };
            if optional && value.missing {
                return Ok(Value::missing());
            }
            if self.style != Style::default()
                && value.body.styles.is_empty()
                && !value.body.text.is_empty()
            {
                value.body.styles.push(StyleSpan {
                    start: 0,
                    end: value.body.text.len(),
                    style: self.style,
                });
            }
            result.append(value)?;
        }
        if optional && skipped && !emitted && !result.found {
            Ok(Value::missing())
        } else {
            Ok(result)
        }
    }

    fn invalid_call_arguments(&self) -> io::Result<Value> {
        if self.mode == RenderMode::SortKey {
            Err(invalid("invalid title format arguments"))
        } else {
            Ok(Value::default())
        }
    }

    fn call(&mut self, name: &str, args: &[Vec<Node>], optional: bool) -> io::Result<Value> {
        let eval = |this: &mut Self, i: usize| {
            args.get(i)
                .map_or_else(|| Ok(Value::default()), |nodes| this.nodes(nodes, optional))
        };
        let truth = |x| Value::text("", x);
        if name == "itematindex" {
            if args.len() != 2 {
                return self.invalid_call_arguments();
            }
            let index = eval(self, 0)?;
            if optional && index.missing {
                return Ok(Value::missing());
            }
            let before = self.value_index.replace(parse_int(&index.body.text));
            let value = self.nodes(&args[1], true);
            self.value_index = before;
            return value;
        }
        if matches!(
            name,
            "if" | "if2" | "if3" | "ifequal" | "ifgreater" | "iflonger" | "select"
        ) {
            let valid = match name {
                "if" => (2..=3).contains(&args.len()),
                "if2" => args.len() == 2,
                "if3" | "select" => args.len() >= 2,
                _ => args.len() == 4,
            };
            if !valid {
                return self.invalid_call_arguments();
            }
            let mut selected = match name {
                "if" => {
                    let condition = eval(self, 0)?;
                    if optional && condition.missing {
                        return Ok(Value::missing());
                    }
                    eval(self, if condition.found { 1 } else { 2 })
                }
                "if2" | "if3" => {
                    let mut result = Value::default();
                    for i in 0..args.len() {
                        result = eval(self, i)?;
                        if optional && result.missing {
                            return Ok(Value::missing());
                        }
                        if result.found {
                            break;
                        }
                    }
                    Ok(result)
                }
                "select" => {
                    let number = eval(self, 0)?;
                    if optional && number.missing {
                        return Ok(Value::missing());
                    }
                    let i = count(parse_int(&number.body.text));
                    if i == 0 {
                        Ok(Value::default())
                    } else {
                        eval(self, i)
                    }
                }
                _ => {
                    let left = eval(self, 0)?;
                    let right = eval(self, 1)?;
                    if optional && (left.missing || right.missing) {
                        return Ok(Value::missing());
                    }
                    let (a, b) = (left.body.text, right.body.text);
                    let yes = match name {
                        "ifequal" => parse_int(&a) == parse_int(&b),
                        "ifgreater" => parse_int(&a) > parse_int(&b),
                        _ => a.chars().count() > count(parse_int(&b)),
                    };
                    eval(self, if yes { 2 } else { 3 })
                }
            }?;
            selected.found |= !selected.body.text.is_empty();
            return Ok(selected);
        }
        if matches!(name, "and" | "or") {
            let decisive = name == "or";
            for i in 0..args.len() {
                let argument = eval(self, i)?;
                if optional && argument.missing {
                    return Ok(Value::missing());
                }
                if argument.found == decisive {
                    return Ok(truth(decisive));
                }
            }
            return Ok(truth(!decisive));
        }
        let values: Vec<_> = (0..args.len())
            .map(|i| eval(self, i))
            .collect::<io::Result<_>>()?;
        if optional && values.iter().any(|v| v.missing) {
            return Ok(Value::missing());
        }
        let s = |i: usize| values.get(i).map_or("", |v| v.body.text.as_str());
        let n = |i| parse_int(s(i));
        let nums = || (0..values.len()).map(n);
        let a = s(0);
        let b = s(1);
        let c = s(2);
        let found = values.iter().any(|v| v.found);
        let styled = |s: String| {
            let found = !s.is_empty();
            Value::text(s, found)
        };
        let text = match name {
            "add" => nums().fold(0, i128::saturating_add).to_string(),
            "sub" if values.len() >= 2 => {
                nums().skip(1).fold(n(0), i128::saturating_sub).to_string()
            }
            "mul" => nums().fold(1, i128::saturating_mul).to_string(),
            "muldiv" | "div"
                if (name == "muldiv" && values.len() == 3)
                    || (name == "div" && values.len() >= 2) =>
            {
                let (numerator, start) = if name == "muldiv" {
                    (n(0).saturating_mul(n(1)), 2)
                } else {
                    (n(0), 1)
                };
                let mut negative = numerator < 0;
                let mut denominator = 1_u128;
                for divisor in nums().skip(start) {
                    if divisor == 0 {
                        return Ok(Value::default());
                    }
                    negative ^= divisor < 0;
                    denominator = denominator.saturating_mul(divisor.unsigned_abs());
                }
                let amount = numerator.unsigned_abs();
                let rounded = amount / denominator
                    + u128::from(amount % denominator >= denominator / 2 + denominator % 2);
                if negative && rounded != 0 {
                    format!("-{rounded}")
                } else {
                    rounded.to_string()
                }
            }
            "mod" if values.len() >= 2 => {
                let mut x = n(0);
                for y in nums().skip(1) {
                    let Some(rest) = x.checked_rem(y) else {
                        return Ok(Value::default());
                    };
                    x = rest;
                }
                x.to_string()
            }
            "max" => nums().max().map_or(String::new(), |n| n.to_string()),
            "min" => nums().min().map_or(String::new(), |n| n.to_string()),
            "rand" if args.is_empty() => {
                self.random ^= self.random << 13;
                self.random ^= self.random >> 7;
                self.random ^= self.random << 17;
                (self.random & 0x7fffffff).to_string()
            }
            "not" => return Ok(truth(!found)),
            "xor" => return Ok(truth(values.iter().filter(|v| v.found).count() % 2 == 1)),
            "greater" => return Ok(truth(n(0) > n(1))),
            "longer" => return Ok(truth(a.chars().count() > b.chars().count())),
            "strcmp" => return Ok(truth(a == b)),
            "stricmp" => return Ok(truth(case_key(a) == case_key(b))),
            "abbr" => {
                if values.len() > 1 && a.chars().count() <= count(n(1)) {
                    a.to_owned()
                } else {
                    a.split(word_break)
                        .filter(|part| !part.is_empty())
                        .map(|part| {
                            if part.starts_with(['[', ']']) {
                                part
                            } else {
                                take_chars(part, 1)
                            }
                        })
                        .collect()
                }
            }
            "ansi" => a.to_owned(),
            "ascii" => a.chars().filter(char::is_ascii).collect(),
            "caps" | "caps2" => {
                let mut first = true;
                let mut bracket = false;
                a.chars()
                    .map(|ch| {
                        if word_break(ch) {
                            first = true;
                            return ch;
                        }
                        if first {
                            first = false;
                            bracket = matches!(ch, '[' | ']');
                            simple_upper(ch)
                        } else if name == "caps" && !bracket {
                            simple_lower(ch)
                        } else {
                            ch
                        }
                    })
                    .collect()
            }
            "char" => char::from_u32(u32::try_from(n(0)).unwrap_or(0))
                .filter(|c| *c != '\0')
                .map_or(String::new(), |c| c.to_string()),
            "crc32" => crc32(a).to_string(),
            "crlf" => "\n".into(),
            "cut" | "left" if values.len() == 2 => {
                return Ok(values[0].slice(0, take_chars(a, count(n(1))).len()));
            }
            "right" if values.len() == 2 => {
                let start = take_chars(a, a.chars().count().saturating_sub(count(n(1)))).len();
                return Ok(values[0].slice(start, a.len()));
            }
            "directory_path" => path_text(a)
                .rsplit_once(['/', '\\'])
                .map_or("", |(head, _)| head)
                .into(),
            "directory" => {
                let level = if args.len() == 1 { 1 } else { count(n(1)) };
                if level == 0 {
                    String::new()
                } else {
                    path_text(a)
                        .rsplit(['/', '\\'])
                        .filter(|s| !s.is_empty())
                        .nth(level)
                        .unwrap_or("")
                        .into()
                }
            }
            "ext" => basename(a).rsplit_once('.').map_or("", |(_, s)| s).into(),
            "filename" => basename(a).into(),
            "fix_eol" => a.find(['\r', '\n']).map_or_else(
                || a.to_owned(),
                |i| format!("{}{}", &a[..i], if args.len() > 1 { b } else { " (...)" }),
            ),
            "hex" => format!("{:0>width$}", format!("{:x}", n(0)), width = count(n(1))),
            "num" => format!("{:0width$}", n(0), width = count(n(1))),
            "insert" if values.len() == 3 => {
                let at = take_chars(a, count(n(2))).len();
                let mut output = values[0].slice(0, at);
                output.append(values[1].slice(0, b.len()))?;
                output.append(values[0].slice(at, a.len()))?;
                return Ok(output);
            }
            "len" => a.chars().count().to_string(),
            "len2" => UnicodeWidthStr::width(a).to_string(),
            "longest" | "shortest" => {
                let mut order = values.iter().map(|v| v.body.text.as_str());
                let mut best = order.next().unwrap_or("");
                for x in order {
                    if (name == "longest" && x.chars().count() > best.chars().count())
                        || (name == "shortest" && x.chars().count() < best.chars().count())
                    {
                        best = x;
                    }
                }
                best.into()
            }
            "lower" => case_key(a),
            "upper" => a.chars().map(simple_upper).collect(),
            "pad" | "pad_right" | "padcut" | "padcut_right" => {
                let width = count(n(1));
                let original = if name.starts_with("padcut") {
                    take_chars(a, width)
                } else {
                    a
                };
                let pad = repeated(
                    if c.is_empty() { " " } else { take_chars(c, 1) },
                    width.saturating_sub(original.chars().count()),
                )?;
                if name.ends_with("right") {
                    format!("{pad}{original}")
                } else {
                    format!("{original}{pad}")
                }
            }
            "progress" | "progress2" => {
                let width = count(n(2));
                if width == 0 || s(3).is_empty() || s(4).is_empty() {
                    String::new()
                } else {
                    let pos = if n(1) <= 0 {
                        width
                    } else {
                        count(n(0).max(0).saturating_mul(width as i128) / n(1)).min(width)
                    };
                    if name == "progress" {
                        let pos = pos.min(width - 1);
                        format!(
                            "{}{}{}",
                            repeated(s(4), pos)?,
                            s(3),
                            repeated(s(4), width - pos - 1)?
                        )
                    } else {
                        format!("{}{}", repeated(s(3), pos)?, repeated(s(4), width - pos)?)
                    }
                }
            }
            "repeat" if values.len() == 2 => {
                let times = count(n(1));
                if values[0].body.styles.is_empty() {
                    repeated(a, times)?
                } else {
                    if a.len().saturating_mul(times) > LIMIT {
                        return Err(invalid("title format repetition exceeds limit"));
                    }
                    let mut output = Value::default();
                    for _ in 0..times {
                        output.append(values[0].slice(0, a.len()))?;
                    }
                    return Ok(output);
                }
            }
            "replace" => {
                if a.is_empty() || values.len() < 3 || values.len() % 2 == 0 {
                    String::new()
                } else {
                    let mut out = String::new();
                    let mut rest = a;
                    while !rest.is_empty() {
                        if let Some(index) = (1..values.len().saturating_sub(1))
                            .step_by(2)
                            .find(|i| !s(*i).is_empty() && rest.starts_with(s(*i)))
                        {
                            out.push_str(s(index + 1));
                            rest = &rest[s(index).len()..];
                        } else {
                            let len = rest.chars().next().map_or(0, char::len_utf8);
                            out.push_str(&rest[..len]);
                            rest = &rest[len..];
                        }
                        if out.len() > LIMIT {
                            return Err(invalid("title format replace exceeds limit"));
                        }
                    }
                    out
                }
            }
            "roman" => roman(n(0)),
            "rot13" => a
                .chars()
                .map(|ch| match ch {
                    'a'..='z' => char::from(b'a' + (ch as u8 - b'a' + 13) % 26),
                    'A'..='Z' => char::from(b'A' + (ch as u8 - b'A' + 13) % 26),
                    _ => ch,
                })
                .collect(),
            "strchr" | "strrchr" | "strstr" => {
                let position = if name == "strstr" {
                    a.find(b)
                } else if let Some(c) = b.chars().next() {
                    if name == "strrchr" {
                        a.rfind(c)
                    } else {
                        a.find(c)
                    }
                } else {
                    None
                };
                let index = position.map_or(0, |pos| a[..pos].chars().count() + 1);
                return Ok(Value::text(index.to_string(), position.is_some()));
            }
            "substr" if values.len() == 3 => {
                let first = count(n(1).saturating_sub(1));
                let last = count(n(2));
                if last <= first {
                    String::new()
                } else {
                    return Ok(
                        values[0].slice(take_chars(a, first).len(), take_chars(a, last).len())
                    );
                }
            }
            "stripprefix" | "swapprefix" => {
                let specified: Vec<_> = values
                    .iter()
                    .skip(1)
                    .map(|v| v.body.text.as_str())
                    .collect();
                let options: &[&str] = if specified.is_empty() {
                    &["A", "The"]
                } else {
                    &specified
                };
                if let Some((head, tail)) = a.split_once(' ').filter(|(head, _)| {
                    options
                        .iter()
                        .any(|p| p.to_lowercase() == head.to_lowercase())
                }) {
                    if name == "swapprefix" {
                        format!("{tail}, {head}")
                    } else {
                        tail.to_owned()
                    }
                } else {
                    a.to_owned()
                }
            }
            "tab" => repeated("\t", if args.is_empty() { 1 } else { count(n(0)) })?,
            "trim" if !values.is_empty() => {
                let start = a.len() - a.trim_start_matches(' ').len();
                let end = a.trim_end_matches(' ').len().max(start);
                return Ok(values[0].slice(start, end));
            }
            "meta" => {
                let values = self.exact_tag(&case_key(a));
                return Ok(values.map_or_else(Value::missing, |x| {
                    let s = if args.len() > 1 {
                        x.get(count(n(1))).cloned().unwrap_or_default()
                    } else {
                        self.indexed_metadata(x).unwrap_or_default()
                    };
                    let found = !s.is_empty();
                    Value::text(s, found)
                }));
            }
            "channels" if args.is_empty() => {
                return Ok(match self.channels() {
                    Some(label) => Value::text(label, true),
                    None if self.mode.observed_channels() => Value::missing(),
                    None => Value::default(),
                });
            }
            "rgb" => {
                if args.len() != 3 && !args.is_empty() {
                    return self.invalid_call_arguments();
                }
                self.style.rgb =
                    if args.len() == 3 && [n(0), n(1), n(2)].into_iter().all(|v| v >= 0) {
                        Some([
                            n(0).clamp(0, 255) as u8,
                            n(1).clamp(0, 255) as u8,
                            n(2).clamp(0, 255) as u8,
                        ])
                    } else {
                        None
                    };
                return Ok(Value::default());
            }
            "year" => year(a).unwrap_or("").to_owned(),
            "get" => {
                return Ok(self
                    .variables
                    .get(&case_key(a))
                    .map_or_else(Value::default, |s| Value::text(s, true)))
            }
            "put" | "puts" => {
                self.variables.insert(case_key(a), b.to_owned());
                return Ok(Value::text(
                    if name == "put" { b } else { "" },
                    name == "put",
                ));
            }
            _ if self.mode == RenderMode::SortKey => {
                return Err(invalid("unsupported title format call"))
            }
            _ => String::new(),
        };
        Ok(styled(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn eval(format: &str, track: &Track) -> String {
        Program::compile(format)
            .unwrap()
            .render(&Context {
                track: Some(track),
                ..Default::default()
            })
            .unwrap()
            .text
    }
    #[test]
    fn original_index_is_independent_and_preserves_unsupplied_tag_formatting() -> io::Result<()> {
        let expression = Program::compile("%list_index%|[%original_index%]")?;
        let mut track = ddb_playlist::uri_track("example.flac");
        let mut context = Context {
            list_index: Some(3),
            list_total: Some(120),
            track: Some(&track),
            ..Context::default()
        };
        assert_eq!(expression.render(&context)?.text, "003|");
        context.original_index = Some(42);
        assert_eq!(expression.render(&context)?.text, "003|42");
        track
            .tags
            .insert("original_index".into(), vec!["legacy-tag".into()]);
        let context = Context {
            track: Some(&track),
            list_index: Some(3),
            list_total: Some(120),
            ..Context::default()
        };
        assert_eq!(expression.render(&context)?.text, "003|legacy-tag");
        Ok(())
    }

    #[test]
    fn conditionals_variables_and_unicode() {
        let mut track = ddb_playlist::uri_track("/music/test.flac");
        track
            .tags
            .insert("artist".into(), vec!["Борис".into(), "Сергей".into()]);
        assert_eq!(eval("$if2([%album% - ],%artist%)", &track), "Борис, Сергей");
        assert_eq!(
            eval("$puts(K,$left(%artist%,3))$get(k) $add(10,2)", &track),
            "Бор 12"
        );
        assert_eq!(eval("$div(5,2)$progress2(3,5,5,★,☆)", &track), "3★★★☆☆");
        assert_eq!(eval("$strcmp(a,a)$if($strcmp(a,a),Y,N)", &track), "Y");
    }
    #[test]
    fn raw_meta_uses_the_same_index_scope_as_tag_fields() {
        let mut track = ddb_playlist::uri_track("synthetic.flac");
        track
            .tags
            .insert("conductor".into(), vec!["Nora".into(), "Eve".into()]);
        track.tags.insert("genre".into(), vec!["Ambient".into()]);
        assert_eq!(
            eval(
                "$itematindex(1,$meta(conductor))|$itematindex(-1,$meta(conductor))|$itematindex(7,$meta(genre))|$itematindex(7,$meta(conductor))|$meta(conductor)",
                &track,
            ),
            "Eve|Nora, Eve|Ambient||Nora, Eve",
        );
        assert_eq!(
            eval(
                "$itematindex(1,$meta(conductor,0)/$meta(conductor))",
                &track
            ),
            "Nora/Eve",
        );
        assert_eq!(
            eval(
                "$itematindex(1,$itematindex(0,$meta(conductor))/$meta(conductor))",
                &track
            ),
            "Nora/Eve",
        );
    }

    #[test]
    fn boolean_short_circuit_does_not_evaluate_discarded_arguments() {
        let mut track = ddb_playlist::uri_track("synthetic.flac");
        track.tags.insert("title".into(), vec!["Arc".into()]);
        for condition in [
            "$or(%title%,$put(t,leak))",
            "$and($strcmp(a,b),$put(t,leak))",
        ] {
            let format = format!("$puts(t,keep)$if({condition},$get(t),$get(t))");
            assert_eq!(eval(&format, &track), "keep");
        }
        assert_eq!(eval("[$if($or(%title%,%unused%),%title%)]", &track), "Arc");
        assert_eq!(
            eval("[$if($or(%unused%,%title%),%title%)]tail", &track),
            "tail"
        );
        assert_eq!(
            eval("$if($and(),both,none)|$if($or(),some,neither)|$if($and(%title%,$put(t,wrote)),$get(t),none)", &track),
            "both|neither|wrote",
        );
    }

    #[test]
    fn index_selects_one_field_value_without_leaking_into_other_fields() {
        let mut track = ddb_playlist::uri_track("/music/record.flac");
        track
            .tags
            .insert("artist".into(), vec!["Ágnes".into(), "小川".into()]);
        track.tags.insert("title".into(), vec!["Track".into()]);
        assert_eq!(
            eval("$itematindex(1,%artist% - %title%) [%artist%]", &track),
            "小川 - Track Ágnes, 小川"
        );
        assert_eq!(eval("$itematindex(10,%artist%)", &track), "");
        assert_eq!(eval("$itematindex(10,%title%)", &track), "Track");
        assert_eq!(eval("$hex(170,4) $roman(4001)", &track), "00aa MMMMI");
    }

    #[test]
    fn optional_sections_discard_undefined_fields_but_keep_nested_alternatives() {
        let mut track = ddb_playlist::uri_track("untagged.flac");
        track.tags.insert("artist".into(), vec!["Север".into()]);
        assert_eq!(eval("A[%artist% / %composer%]B", &track), "AB");
        assert_eq!(eval("A[[%composer%][%artist%] / ]B", &track), "AСевер / B");
        assert_eq!(eval("A[[%composer%]b]B", &track), "AB");
        assert_eq!(eval("[fixed]%unknown%", &track), "fixed");
        assert_eq!(eval("$if($len('猫'),present,absent)", &track), "present");
    }

    #[test]
    fn unused_branches_do_not_write_variables_and_renders_have_separate_scopes() {
        let track = ddb_playlist::uri_track("t.flac");
        assert_eq!(eval("$puts(Chosen,old)$if($strcmp(x,x),$puts(Chosen,new),$puts(Chosen,bad))$get(chosen)", &track), "new");
        assert_eq!(eval("$get(Chosen)", &track), "");
    }

    #[test]
    fn paths_literal_escapes_and_control_characters_are_contextual() {
        let track = ddb_playlist::uri_track("t.flac");
        assert_eq!(eval(r"\[%filename%\]", &track), "[t]");
        assert_eq!(eval("$directory(////collection////live////cut.flac)$filename(/archive/edition.pcm.flac)", &track), "liveedition.pcm.flac");
        assert_eq!(eval("'夜''光'\n// unused %field%\n'$'", &track), "夜光$");
        assert_eq!(
            eval("$add(1,\n// remark containing punctuation )$\n8)", &track),
            "9"
        );
        let program = Program::compile("$trim( \tSong\t )$crlf()$tab(2)").unwrap();
        assert_eq!(
            program.render(&Context::default()).unwrap().text,
            "_Song____"
        );
        assert_eq!(
            program
                .render(&Context {
                    multiline: true,
                    ..Default::default()
                })
                .unwrap()
                .text,
            "\tSong\t\n\t\t"
        );
        assert_eq!(eval("$filename('/music/What?.flac')", &track), "What?.flac");
        assert_eq!(
            eval(
                "$filename('https://example.invalid/What.flac?rate=1')",
                &track
            ),
            "What.flac"
        );
        let zip =
            ddb_vfs::zip_uri(std::path::Path::new("/music/set.zip"), "B/夜 live.flac").unwrap();
        assert_eq!(
            eval("%title% [%filename_ext%]", &ddb_playlist::uri_track(zip)),
            "夜 live 夜 live.flac"
        );
    }

    #[test]
    fn number_and_case_conversions_match_playlist_semantics() {
        let track = ddb_playlist::uri_track("t.flac");
        assert_eq!(
            eval(
                "$div(5,2,2)|$num(-27,6)|$year(x016)|$year(2016text)|$replace(x,a,b,c)",
                &track
            ),
            "1|-00027||2016|"
        );
        assert_eq!(
            eval(
                "$caps(SEÇİM ÖRNEĞİ)|$lower(İΣ)|$len(雪琥)|$len2(雪琥)",
                &track
            ),
            "Seçim Örneği|iσ|2|4"
        );
    }

    #[test]
    fn styled_utf8_slices_leave_correct_spans_and_reset_color() {
        let result = Program::compile("$left(<<雪🦢ab>>,2)$rgb(280,2,9)Ж$rgb(-1,-1,-1)z")
            .unwrap()
            .render(&Context::default())
            .unwrap();
        assert_eq!(result.text, "雪🦢Жz");
        assert_eq!(
            result.styles,
            vec![
                StyleSpan {
                    start: 0,
                    end: 7,
                    style: Style {
                        rgb: None,
                        tint: -2
                    }
                },
                StyleSpan {
                    start: 7,
                    end: 9,
                    style: Style {
                        rgb: Some([255, 2, 9]),
                        tint: 0
                    }
                },
            ]
        );
    }

    #[test]
    fn technical_fields_and_tag_aliases_match_column_labels() {
        let mut track = ddb_playlist::uri_track("/music/live.flac");
        track.tags = std::collections::BTreeMap::from([
            (":CHANNELS".into(), vec!["1".into()]),
            (":SAMPLERATE".into(), vec!["96000".into()]),
            (":FILE_SIZE".into(), vec!["1572864".into()]),
            (":FILETYPE".into(), vec!["FLAC".into()]),
            (":BITRATE".into(), vec!["711".into()]),
            (":REPLAYGAIN_TRACKGAIN".into(), vec!["-4.26 dB".into()]),
            ("band".into(), vec!["North Ensemble".into()]),
            ("venue".into(), vec!["Studio Four".into()]),
            ("artist_sort_order".into(), vec!["Ensemble, North".into()]),
        ]);
        assert_eq!(
            eval(
                "%channels%|$channels()|%samplerate%|%codec%|%bitrate%|%filesize_natural%",
                &track
            ),
            "mono|mono|96000|FLAC|711|1.500 MB"
        );
        assert_eq!(
            eval(
                "%artist%|%album artist%|%album%|%replaygain_track_gain%|%artistsort%",
                &track
            ),
            "North Ensemble|North Ensemble|Studio Four|-4.26 dB|Ensemble, North"
        );
    }

    #[test]
    fn live_channel_fields_do_not_use_tags_or_legacy_stereo_defaults() -> io::Result<()> {
        let mut tagged = ddb_playlist::uri_track("/synthetic/track.flac");
        tagged.tags.insert(":CHANNELS".into(), vec!["8".into()]);
        let untagged = ddb_playlist::uri_track("/synthetic/other.flac");
        let pattern = Program::compile(
            "%channels%|$channels()|[ch:%channels%/$channels()]|$if2($channels(),unknown)",
        )?;
        for track in [&tagged, &untagged] {
            for (channels, expected) in [
                (None, "|||unknown"),
                (Some(0), "|||unknown"),
                (Some(1), "mono|mono|ch:mono/mono|mono"),
                (Some(2), "stereo|stereo|ch:stereo/stereo|stereo"),
                (Some(5), "5|5|ch:5/5|5"),
            ] {
                let context = Context {
                    track: Some(track),
                    channels,
                    ..Context::default()
                };
                assert_eq!(
                    pattern.render_with_observed_channels(&context)?.text,
                    expected
                );
            }
        }
        for (track, legacy) in [
            (&tagged, "8|8|ch:8/8|8"),
            (&untagged, "stereo|stereo|ch:stereo/stereo|stereo"),
        ] {
            let context = Context {
                track: Some(track),
                ..Context::default()
            };
            assert_eq!(pattern.render(&context)?.text, legacy);
        }

        let optional = Program::compile("[row:%title% $channels()]")?;
        assert_eq!(
            optional
                .render_with_observed_channels(&Context {
                    track: Some(&tagged),
                    ..Context::default()
                })?
                .text,
            ""
        );
        Ok(())
    }

    #[test]
    fn live_five_channel_display_waits_for_a_fresh_decoder_observation_after_reopen(
    ) -> io::Result<()> {
        use crate::{Command, Control, PlaybackStatus, Player};
        use ddb_plugin_api::{Encoding, Format};

        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: vec![ddb_playlist::uri_track("/synthetic/five-channel.iso")],
        })?;
        let entry = player.snapshot().tabs[0].entries[0].id;
        let template = Program::compile("%channels%|$channels()")?;
        let live = || -> io::Result<(u64, String)> {
            let snapshot = player.snapshot();
            let context = Context {
                track: snapshot.playing.as_deref(),
                channels: snapshot
                    .playhead
                    .source_format
                    .map(|source| source.channels),
                ..Context::default()
            };
            Ok((
                snapshot.playhead.epoch,
                template.render_with_observed_channels(&context)?.text,
            ))
        };
        let five = Format {
            rate: 2_822_400,
            channels: 5,
            channel_mask: 0,
            encoding: Encoding::DsdMsb,
        };

        player.apply(Command::PlayEntry(entry))?;
        assert_eq!(player.snapshot().playhead.status, PlaybackStatus::Buffering);
        let (first, opening) = live()?;
        assert_eq!(opening, "|");
        assert!(player.report_source_format(first, five));
        assert_eq!(live()?.1, "5|5");

        player.apply(Command::PlayEntry(entry))?;
        let (second, reopening) = live()?;
        assert_ne!(second, first);
        assert_eq!(reopening, "|");
        assert!(!player.report_source_format(first, five));
        assert_eq!(live()?.1, "|");
        assert!(player.report_source_format(second, five));
        assert_eq!(live()?.1, "5|5");
        Ok(())
    }

    #[test]
    fn live_codec_is_neither_a_tag_nor_a_container_or_filename_guess() -> io::Result<()> {
        let mut track = ddb_playlist::uri_track("/synthetic/looks-like.tta");
        track.tags.insert("codec".into(), vec!["File tag".into()]);
        track
            .tags
            .insert("format".into(), vec!["Container tag".into()]);
        track.tags.insert("channels".into(), vec!["6".into()]);
        let program =
            Program::compile("%codec%|%format%|%channels%|[codec: %codec%]|$if2(%codec%,unknown)")?;
        let mut context = Context {
            track: Some(&track),
            ..Context::default()
        };
        assert_eq!(
            program.render(&context)?.text,
            "File tag|Container tag|6|codec: File tag|File tag"
        );
        assert_eq!(
            program.render_with_observed_channels(&context)?.text,
            "File tag|Container tag||codec: File tag|File tag"
        );
        assert_eq!(
            program.render_with_observed_media(&context, None)?.text,
            "||||unknown"
        );
        context.channels = Some(2);
        assert_eq!(
            program
                .render_with_observed_media(&context, Some(SourceCodec::Tta))?
                .text,
            "TTA||stereo|codec: TTA|TTA"
        );
        assert_eq!(
            program.render_with_observed_media(&context, None)?.text,
            "||stereo||unknown"
        );
        Ok(())
    }

    #[test]
    fn live_codec_display_refreshes_for_every_decoder_and_seek() -> io::Result<()> {
        use crate::{Command, Control, PlaybackStatus, Player, SeekTarget};
        use ddb_plugin_api::{Encoding, Format};

        let player = Player::new();
        let tab = player.snapshot().active.unwrap();
        let tracks = [
            "/synthetic/first.flac",
            "/synthetic/second.ogg",
            "/synthetic/third.tta",
            "/synthetic/unknown.flac",
        ]
        .map(|uri| {
            let mut track = ddb_playlist::uri_track(uri);
            track.tags.insert("codec".into(), vec!["Unverified".into()]);
            track.tags.insert("format".into(), vec!["Container".into()]);
            track.tags.insert("channels".into(), vec!["8".into()]);
            track
        });
        player.apply(Command::Insert {
            tab,
            at: None,
            tracks: tracks.into(),
        })?;
        let entries = player.snapshot().tabs[0].entries.clone();
        let program = Program::compile("%codec%|%format%|%channels%")?;
        let live = || -> io::Result<String> {
            let snapshot = player.snapshot();
            let head = snapshot.playhead;
            let context = Context {
                track: snapshot.playing.as_deref(),
                channels: head.source_format.map(|format| format.channels),
                ..Context::default()
            };
            Ok(program
                .render_with_observed_media(&context, head.source_codec)?
                .text)
        };
        let signed = Format {
            rate: 48_000,
            channels: 2,
            channel_mask: 0,
            encoding: Encoding::S32 { valid_bits: 24 },
        };
        let steps = [
            (Some(SourceCodec::Tta), signed, "TTA||stereo"),
            (
                Some(SourceCodec::Flac),
                Format {
                    channels: 1,
                    ..signed
                },
                "FLAC||mono",
            ),
            (
                Some(SourceCodec::Vorbis),
                Format {
                    channels: 6,
                    encoding: Encoding::F32,
                    ..signed
                },
                "Vorbis||6",
            ),
            (None, signed, "||stereo"),
        ];
        let mut stale = None;
        for (entry, (codec, format, expected)) in entries.iter().zip(steps) {
            player.apply(Command::PlayEntry(entry.id))?;
            let head = player.snapshot().playhead;
            assert_eq!(head.status, PlaybackStatus::Buffering);
            assert_eq!(live()?, "||");
            if let Some((previous_epoch, previous_format, previous_codec)) = stale {
                assert_ne!(head.epoch, previous_epoch);
                assert!(!player.report_decoded_source(
                    previous_epoch,
                    previous_format,
                    previous_codec
                ));
                assert_eq!(live()?, "||");
            }
            assert!(player.report_decoded_source(head.epoch, format, codec));
            assert_eq!(live()?, expected);
            if codec == Some(SourceCodec::Vorbis) {
                assert!(player.report_ready(head.epoch, format.rate, Some(48_000), true));
                player.apply(Command::Seek {
                    epoch: head.epoch,
                    target: SeekTarget::AbsoluteFrames(1000),
                })?;
                assert_eq!(live()?, "||6");
                assert!(player.report_decoded_source(head.epoch, format, codec));
                assert_eq!(live()?, expected);
            }
            stale = Some((head.epoch, format, codec));
        }
        player.apply(Command::Stop)?;
        let stopped = player.snapshot().playhead;
        assert_eq!(stopped.status, PlaybackStatus::Stopped);
        assert!(!player.report_decoded_source(stopped.epoch, signed, Some(SourceCodec::Flac)));
        assert_eq!(live()?, "||");
        Ok(())
    }

    #[test]
    fn column_context_and_paused_metadata_use_the_selected_row() {
        let mut track = ddb_playlist::uri_track("row.flac");
        track.sample_rate = Some(48_000);
        track.key.range.end = Some(144_000);
        let mut context = Context {
            track: Some(&track),
            list_index: Some(3),
            list_total: Some(123),
            queue_indices: &[2, 5],
            queue_total: 7,
            position_frames: Some(36_000),
            paused: true,
            ..Default::default()
        };
        let pattern = Program::compile("%list_index%|%list_total%|%queue_indexes%|%queue_total%|%isplaying%|%ispaused%|%playback_time_ms%|%playback_time_remaining_seconds%").unwrap();
        assert_eq!(
            pattern.render(&context).unwrap().text,
            "003|123|2,5|7|1|1|0:00.750|2.25"
        );
        context.suppress_dynamic = true;
        assert_eq!(
            pattern.render(&context).unwrap().text,
            "003|123|2,5|7|1|1||"
        );
        context.column = Some(Column::Playing);
        assert_eq!(pattern.render(&context).unwrap().text, "(2,5)");
        context.column = Some(Column::FileNumber);
        assert_eq!(pattern.render(&context).unwrap().text, "3");
    }

    #[test]
    fn playback_clock_requires_an_active_row() -> io::Result<()> {
        let mut track = ddb_playlist::uri_track("/synth/image.wav");
        // A virtual row's display uses relative playback, not the image offset.
        track.sample_rate = Some(48_000);
        track.key.range = ddb_plugin_api::TrackRange::new(48_000, Some(201_600))?;
        let mut context = Context {
            track: Some(&track),
            position_frames: Some(57_600),
            ..Default::default()
        };
        let pattern = Program::compile(
            "%filename_ext%|%isplaying%|%ispaused%|%playback_time%|%playback_time_ms%|\
             %playback_time_seconds%|%playback_time_remaining%|%playback_time_remaining_seconds%",
        )?;
        // A retained or seeked position is not an active clock on a buffering
        // row, or on another occurrence of the same image in a playlist.
        assert_eq!(pattern.render(&context)?.text, "image.wav|||||||");
        context.playing = true;
        assert_eq!(
            pattern.render(&context)?.text,
            "image.wav|1||0:01|0:01.200|1.20|0:02|2.00"
        );
        context.playing = false;
        context.paused = true;
        assert_eq!(
            pattern.render(&context)?.text,
            "image.wav|1|1|0:01|0:01.200|1.20|0:02|2.00"
        );
        context.suppress_dynamic = true;
        assert_eq!(pattern.render(&context)?.text, "image.wav|1|1|||||");
        context.suppress_dynamic = false;
        context.track = None;
        context.rate = 48_000;
        assert_eq!(pattern.render(&context)?.text, "|||||||");
        Ok(())
    }

    #[test]
    fn explicit_track_and_disc_numbers_keep_the_first_raw_ordinal() {
        for (format, key, values, sortable, expected) in [
            ("%track number%", "track", &["7/14"][..], false, "7/14"),
            ("%tracknumber%", "track", &["7/14"][..], false, "7/14"),
            ("%tracknumber%", "track", &["7/14"][..], true, "7/14"),
            ("%tracknumber%", "track", &["4", "9"][..], false, "04"),
            ("%discnumber%", "disc", &["2/4"][..], false, "2/4"),
            (
                "$itematindex(1,%track number%)",
                "track",
                &["4", "9"][..],
                false,
                "4",
            ),
        ] {
            let mut track = ddb_playlist::uri_track("/synthetic/row.flac");
            track.tags.insert(
                key.to_owned(),
                values.iter().map(|value| (*value).to_owned()).collect(),
            );
            let context = Context {
                track: Some(&track),
                sortable_track_number: sortable,
                ..Default::default()
            };
            let program = Program::compile(format).unwrap();
            assert_eq!(program.render(&context).unwrap().text, expected, "{format}");
            assert_eq!(
                program.render_sort_key(&context).unwrap(),
                expected,
                "{format}"
            );
        }
    }

    #[test]
    fn sortable_numbers_do_not_coerce_lettered_tracks() {
        let format = Program::compile("%tracknumber%").unwrap();
        let mut track = ddb_playlist::uri_track("row.flac");
        for (raw, sortable) in [
            ("7", "00007"),
            ("0008", "00008"),
            ("7B", "7B"),
            ("A03", "A03"),
        ] {
            track.tags.insert("track".into(), vec![raw.to_owned()]);
            let ctx = Context {
                track: Some(&track),
                sortable_track_number: true,
                ..Default::default()
            };
            assert_eq!(format.render(&ctx).unwrap().text, sortable);
        }
    }

    #[test]
    fn bounded_render_and_styles() {
        let track = ddb_playlist::uri_track("test.flac");
        let rendered = Program::compile("$rgb(1,2,3)你好$rgb()!")
            .unwrap()
            .render(&Context::default())
            .unwrap();
        assert_eq!(rendered.text, "你好!");
        assert_eq!(rendered.styles[0].end, 6);
        assert!(Program::compile("$repeat(123,99999)")
            .unwrap()
            .render(&Context {
                track: Some(&track),
                ..Default::default()
            })
            .is_err());
    }
}
