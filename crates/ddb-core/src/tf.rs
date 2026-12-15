use ddb_plugin_api::Track;
use std::{collections::BTreeMap, io};
use unicode_width::UnicodeWidthStr;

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
    Tone(i8),
}

#[derive(Clone, Debug)]
pub struct Program(Vec<Node>);

#[derive(Default)]
pub struct Context<'a> {
    pub track: Option<&'a Track>,
    pub playlist: Option<&'a str>,
    pub items: &'a [Track],
    pub list_index: Option<usize>,
    pub list_total: Option<usize>,
    pub queue_indices: &'a [usize],
    pub queue_total: usize,
    pub position_frames: Option<u64>,
    pub rate: u32,
    pub channels: Option<u16>,
    pub selected_seconds: Option<u64>,
    pub playback_bitrate: Option<u32>,
    pub playing: bool,
    pub paused: bool,
    pub random_seed: u64,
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
            match ch {
                '\r' | '\n' => (),
                '/' if self.peek() == Some('/') => {
                    // Comments are recognized at the beginning of an expression line.
                    if text.trim().is_empty() && nodes.is_empty() {
                        self.rest = self.rest.split_once('\n').map_or("", |(_, tail)| tail);
                    } else {
                        text.push('/');
                    }
                }
                '\'' => {
                    if self.peek() == Some('\'') {
                        self.pop();
                        text.push('\'');
                        continue;
                    }
                    loop {
                        let c = self
                            .pop()
                            .ok_or_else(|| invalid("unterminated title format literal"))?;
                        if c == '\'' {
                            if self.peek() != Some('\'') {
                                break;
                            }
                            self.pop();
                        }
                        text.push(c);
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
                                nodes.push(Node::Field(name.to_lowercase()));
                            }
                        }
                        '[' => {
                            let optional = self.nodes(depth + 1, &[']'])?;
                            if self.pop() != Some(']') {
                                return Err(invalid("unclosed title format optional"));
                            }
                            nodes.push(Node::Optional(optional));
                        }
                        '<' => nodes.push(Node::Tone(-1)),
                        '>' => nodes.push(Node::Tone(1)),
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
                                        Some(',') => (),
                                        Some(')') => break,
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
}
impl Value {
    fn text(text: impl Into<String>, found: bool) -> Self {
        Self {
            body: Rendered {
                text: text.into(),
                styles: Vec::new(),
            },
            found,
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
        Ok(())
    }
}

struct Eval<'a, 'b> {
    ctx: &'a Context<'b>,
    variables: BTreeMap<String, String>,
    random: u64,
    style: Style,
    steps: usize,
    value_index: Option<usize>,
}

impl Program {
    pub fn compile(source: &str) -> io::Result<Self> {
        if source.len() > LIMIT {
            return Err(invalid("title format expression exceeds limit"));
        }
        let source = source
            .lines()
            .map(|line| {
                if line.trim_start().starts_with("//") {
                    ""
                } else {
                    line
                }
            })
            .collect::<String>();
        Ok(Self(Parser { rest: &source }.nodes(0, &[])?))
    }

    pub fn render(&self, context: &Context<'_>) -> io::Result<Rendered> {
        let mut eval = Eval {
            ctx: context,
            variables: BTreeMap::new(),
            random: context.random_seed.max(1),
            style: Style::default(),
            steps: 0,
            value_index: None,
        };
        Ok(eval.nodes(&self.0, false)?.body)
    }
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
fn skip_chars(s: &str, n: usize) -> &str {
    &s[take_chars(s, n).len()..]
}
fn repeated(s: &str, n: usize) -> io::Result<String> {
    if s.len().saturating_mul(n) > LIMIT {
        return Err(invalid("title format repetition exceeds limit"));
    }
    Ok(s.repeat(n))
}
fn path_text(s: &str) -> &str {
    s.split_once('?').map_or(s, |(path, _)| path)
}
fn basename(s: &str) -> &str {
    path_text(s).rsplit(['/', '\\']).next().unwrap_or("")
}
fn file_stem(s: &str) -> &str {
    let b = basename(s);
    b.rsplit_once('.').map_or(b, |(head, _)| head)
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
                        .find(|(k, _)| k.eq_ignore_ascii_case(name))
                        .map(|(_, v)| v)
                })
            })
            .map(Vec::as_slice)
    }

    fn field(&self, name: &str) -> Option<String> {
        let uri = self.ctx.track.map(|t| t.key.uri.as_str());
        let tag = |names: &[&str]| {
            names.iter().find_map(|name| {
                let values = self.exact_tag(name).filter(|v| !v.is_empty())?;
                match self.value_index {
                    Some(index) if values.len() > 1 => values.get(index).cloned(),
                    _ => Some(values.join(", ")),
                }
            })
        };
        let rate = if self.ctx.rate != 0 {
            self.ctx.rate
        } else {
            self.ctx.track.and_then(|t| t.sample_rate).unwrap_or(0)
        };
        let length_frames = self.ctx.track.and_then(|t| t.key.range.len());
        let length_ms = length_frames
            .and_then(|n| frame_millis(n, rate, true))
            .or_else(|| tag(&["duration_ms"]).and_then(|s| s.parse().ok()))
            .or_else(|| {
                tag(&["duration"])
                    .and_then(|s| s.parse::<u64>().ok())
                    .and_then(|s| s.checked_mul(1000))
            });
        let rounded_seconds = length_ms.map(|ms| ms.saturating_add(500) / 1000);
        let position_ms = self
            .ctx
            .position_frames
            .and_then(|n| frame_millis(n, rate, false));
        let remaining_ms = position_ms
            .zip(length_ms)
            .map(|(pos, total)| total.saturating_sub(pos));
        match name {
            "title" => tag(&["title"]).or_else(|| uri.map(|u| file_stem(u).to_owned())),
            "artist" => tag(&[
                "artist",
                "album artist",
                "albumartist",
                "composer",
                "performer",
            ]),
            "album artist" => tag(&["album artist", "albumartist", "band", "artist", "composer"]),
            "track artist" => {
                let artist = tag(&["artist"])?;
                (artist != self.field("album artist").unwrap_or_default()).then_some(artist)
            }
            "tracknumber" => tag(&["track", "tracknumber", "track number"])
                .map(|s| format!("{:0>2}", s.split('/').next().unwrap_or(""))),
            "track number" | "track" => tag(&["track", "tracknumber", "track number"])
                .map(|s| s.split('/').next().unwrap_or("").to_owned()),
            "totaltracks" | "total tracks" => tag(&["numtracks", "totaltracks", "tracktotal"])
                .or_else(|| {
                    tag(&["track"]).and_then(|s| s.split_once('/').map(|x| x.1.to_owned()))
                }),
            "discnumber" | "disc number" | "disc" => tag(&["disc", "discnumber", "disc number"])
                .map(|s| s.split('/').next().unwrap_or("").to_owned()),
            "totaldiscs" | "total discs" => tag(&["numdiscs", "totaldiscs", "disctotal"])
                .or_else(|| tag(&["disc"]).and_then(|s| s.split_once('/').map(|x| x.1.to_owned()))),
            "date" => tag(&["date", "year"]),
            "year" => tag(&["year", "date"]).map(|x| take_chars(&x, 4).to_owned()),
            "filename" => uri.map(|u| file_stem(u).to_owned()),
            "filename_ext" => uri.map(|u| basename(u).to_owned()),
            "directoryname" => uri
                .and_then(|u| path_text(u).rsplit_once('/'))
                .map(|(head, _)| basename(head).to_owned()),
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
            "length" => rounded_seconds.map(time),
            "length_seconds" => rounded_seconds.map(|n| n.to_string()),
            "length_ex" => length_ms.map(time_ms),
            "length_seconds_fp" => length_ms.map(|ms| precise_seconds(ms, 3)),
            "length_samples" => length_frames.map(|n| n.to_string()),
            "playback_time" => position_ms.map(|ms| time(ms / 1000)),
            "playback_time_seconds" => position_ms.map(|ms| precise_seconds(ms, 2)),
            "playback_time_ms" => position_ms.map(time_ms),
            "playback_time_remaining" => remaining_ms.map(|ms| time(ms / 1000)),
            "playback_time_remaining_seconds" => remaining_ms.map(|ms| precise_seconds(ms, 2)),
            "playback_bitrate" => self.ctx.playback_bitrate.map(|n| n.to_string()),
            "selection_playback_time" => self.ctx.selected_seconds.map(time),
            "_deadbeef_version" => Some(env!("CARGO_PKG_VERSION").to_owned()),
            "samplerate" | "sample rate" => (rate != 0).then(|| rate.to_string()),
            "channels" => self
                .ctx
                .channels
                .map(|n| n.to_string())
                .or_else(|| tag(&["channels"])),
            "_playlist_name" => self.ctx.playlist.map(str::to_owned),
            "list_index" => self.ctx.list_index.map(|n| {
                format!(
                    "{n:0w$}",
                    w = self.ctx.list_total.unwrap_or(1).to_string().len()
                )
            }),
            "list_total" => self.ctx.list_total.map(|n| n.to_string()),
            "queue_index" => self.ctx.queue_indices.first().map(|n| n.to_string()),
            "queue_indexes" => (!self.ctx.queue_indices.is_empty()).then(|| {
                self.ctx
                    .queue_indices
                    .iter()
                    .map(|n| n.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            }),
            "queue_total" => Some(self.ctx.queue_total.to_string()),
            "isplaying" => self.ctx.playing.then_some("1".into()),
            "ispaused" => self.ctx.paused.then_some("1".into()),
            name => tag(&[name]),
        }
        .filter(|s| !s.is_empty())
    }

    fn nodes(&mut self, nodes: &[Node], optional: bool) -> io::Result<Value> {
        let mut result = Value::default();
        for node in nodes {
            self.steps += 1;
            if self.steps > LIMIT {
                return Err(invalid("title format evaluation exceeds limit"));
            }
            let mut value = match node {
                Node::Field(name) => self.field(name).map_or_else(
                    || Value::text(if optional { "" } else { "?" }, false),
                    |s| Value::text(s, true),
                ),
                Node::Text(text) => Value::text(text, false),
                Node::Optional(nodes) => {
                    let old = self.style;
                    let value = self.nodes(nodes, true)?;
                    self.style = old;
                    if value.found {
                        value
                    } else {
                        Value::default()
                    }
                }
                Node::Call(name, args) => self.call(name, args, optional)?,
                Node::Tone(delta) => {
                    self.style.tint = self.style.tint.saturating_add(*delta);
                    Value::default()
                }
            };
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
        Ok(result)
    }

    fn call(&mut self, name: &str, args: &[Vec<Node>], optional: bool) -> io::Result<Value> {
        let eval = |this: &mut Self, i: usize| {
            args.get(i)
                .map_or_else(|| Ok(Value::default()), |nodes| this.nodes(nodes, optional))
        };
        let truth = |x| Value::text("", x);
        if name == "itematindex" {
            if args.len() != 2 {
                return Ok(Value::default());
            }
            let i = parse_int(&eval(self, 0)?.body.text);
            let Ok(i) = usize::try_from(i) else {
                return Ok(Value::default());
            };
            let before = self.value_index.replace(i);
            let value = self.nodes(&args[1], true);
            self.value_index = before;
            return value;
        }
        if matches!(
            name,
            "if" | "if2" | "if3" | "ifequal" | "ifgreater" | "iflonger" | "select"
        ) {
            return match name {
                "if" => {
                    let yes = eval(self, 0)?.found;
                    eval(self, if yes { 1 } else { 2 })
                }
                "if2" | "if3" => {
                    let mut result = Value::default();
                    for i in 0..args.len() {
                        result = eval(self, i)?;
                        if result.found {
                            break;
                        }
                    }
                    Ok(result)
                }
                "select" => {
                    let i = count(parse_int(&eval(self, 0)?.body.text));
                    if i == 0 {
                        Ok(Value::default())
                    } else {
                        eval(self, i)
                    }
                }
                _ => {
                    let a = eval(self, 0)?.body.text;
                    let b = eval(self, 1)?.body.text;
                    let yes = match name {
                        "ifequal" => parse_int(&a) == parse_int(&b),
                        "ifgreater" => parse_int(&a) > parse_int(&b),
                        _ => a.chars().count() > count(parse_int(&b)),
                    };
                    eval(self, if yes { 2 } else { 3 })
                }
            };
        }
        let values: Vec<_> = (0..args.len())
            .map(|i| eval(self, i))
            .collect::<io::Result<_>>()?;
        let s = |i: usize| values.get(i).map_or("", |v| v.body.text.as_str());
        let n = |i| parse_int(s(i));
        let nums = || (0..values.len()).map(n);
        let a = s(0);
        let b = s(1);
        let c = s(2);
        let found = values.iter().any(|v| v.found);
        let styled = |s: String| Value::text(s, found);
        let rep = |s: &str, i| repeated(s, count(n(i)));
        let text = match name {
            "add" => nums().fold(0, i128::saturating_add).to_string(),
            "sub" if values.len() >= 2 => {
                nums().skip(1).fold(n(0), i128::saturating_sub).to_string()
            }
            "mul" => nums().fold(1, i128::saturating_mul).to_string(),
            "muldiv" | "div" if values.len() >= 2 => {
                let start = if name == "muldiv" {
                    n(0).saturating_mul(n(1))
                } else {
                    n(0)
                };
                let mut x = start;
                for y in nums().skip(if name == "muldiv" { 2 } else { 1 }) {
                    if y == 0 {
                        return Ok(Value::default());
                    }
                    let q = x.checked_div(y).unwrap_or(i128::MAX);
                    let r = x.checked_rem(y).unwrap_or(0).unsigned_abs();
                    x = if r.saturating_mul(2) >= y.unsigned_abs() {
                        q.saturating_add(if x.signum() == y.signum() { 1 } else { -1 })
                    } else {
                        q
                    };
                }
                x.to_string()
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
            "and" => return Ok(truth(!values.is_empty() && values.iter().all(|v| v.found))),
            "or" => return Ok(truth(found)),
            "not" => return Ok(truth(!found)),
            "xor" => return Ok(truth(values.iter().filter(|v| v.found).count() % 2 == 1)),
            "greater" => return Ok(truth(n(0) > n(1))),
            "longer" => return Ok(truth(a.chars().count() > b.chars().count())),
            "strcmp" => return Ok(truth(a == b)),
            "stricmp" => return Ok(truth(a.to_lowercase() == b.to_lowercase())),
            "abbr" => {
                if values.len() > 1 && a.chars().count() <= count(n(1)) {
                    a.to_owned()
                } else {
                    a.split_whitespace()
                        .filter_map(|w| w.chars().find(|c| c.is_alphanumeric()))
                        .collect()
                }
            }
            "ansi" => a.to_owned(),
            "ascii" => a.chars().filter(char::is_ascii).collect(),
            "caps" | "caps2" => {
                let mut start = true;
                let mut out = String::new();
                for ch in a.chars() {
                    if start {
                        out.extend(ch.to_uppercase());
                    } else if name == "caps" {
                        out.extend(ch.to_lowercase());
                    } else {
                        out.push(ch);
                    }
                    start = !ch.is_alphanumeric();
                }
                out
            }
            "char" => char::from_u32(u32::try_from(n(0)).unwrap_or(0))
                .filter(|c| *c != '\0')
                .map_or(String::new(), |c| c.to_string()),
            "crc32" => crc32(a).to_string(),
            "crlf" => "\r\n".into(),
            "cut" | "left" => take_chars(a, count(n(1))).into(),
            "right" => skip_chars(a, a.chars().count().saturating_sub(count(n(1)))).into(),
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
            "filename" => file_stem(a).into(),
            "fix_eol" => a.find(['\r', '\n']).map_or_else(
                || a.to_owned(),
                |i| format!("{}{}", &a[..i], if args.len() > 1 { b } else { " (...)" }),
            ),
            "hex" => format!("{:0>width$}", format!("{:x}", n(0)), width = count(n(1))),
            "num" => format!("{:0width$}", n(0), width = count(n(1))),
            "insert" => {
                let at = take_chars(a, count(n(2))).len();
                format!("{}{}{}", &a[..at], b, &a[at..])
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
            "lower" => a.to_lowercase(),
            "upper" => a.to_uppercase(),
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
            "repeat" => rep(a, 1)?,
            "replace" => {
                if a.is_empty() {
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
            "substr" => take_chars(
                skip_chars(a, count(n(1).saturating_sub(1))),
                count(n(2).saturating_sub(n(1)).saturating_add(1)),
            )
            .into(),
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
            "trim" => a.trim().into(),
            "meta" => {
                let values = self.exact_tag(&a.to_lowercase());
                return Ok(values.map_or_else(Value::default, |x| {
                    let s = if args.len() > 1 {
                        x.get(count(n(1))).cloned().unwrap_or_default()
                    } else {
                        x.join(", ")
                    };
                    Value::text(s.clone(), !s.is_empty())
                }));
            }
            "channels" => {
                let channels = self
                    .field("channels")
                    .and_then(|x| x.parse::<u16>().ok())
                    .unwrap_or(2);
                return Ok(Value::text(
                    match channels {
                        1 => "mono".into(),
                        2 => "stereo".into(),
                        x => x.to_string(),
                    },
                    true,
                ));
            }
            "rgb" => {
                self.style.rgb = if args.len() == 3 {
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
            "year" => a.chars().take(4).collect(),
            "get" => {
                return Ok(self
                    .variables
                    .get(&a.to_lowercase())
                    .map_or_else(Value::default, |s| Value::text(s, true)))
            }
            "put" | "puts" => {
                self.variables.insert(a.to_lowercase(), b.to_owned());
                return Ok(Value::text(
                    if name == "put" { b } else { "" },
                    name == "put",
                ));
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
