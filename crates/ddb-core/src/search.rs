use ddb_plugin_api::{Entry, EntryId, Track};
use regex::{Regex, RegexBuilder};
use std::{borrow::Cow, io};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    Text,
    Fuzzy,
    Glob,
    Regex,
}

#[derive(Clone, Debug)]
struct Term {
    field: Option<String>,
    value: String,
    exact: bool,
    pattern: Option<Regex>,
    fuzzy_target: Vec<char>,
}

#[derive(Clone, Debug)]
pub struct Query {
    mode: Mode,
    terms: Vec<Term>,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

impl Query {
    pub fn compile(source: &str, mode: Mode) -> io::Result<Self> {
        if source.len() > 4096 {
            return Err(invalid("playlist query exceeds limit"));
        }
        let mut terms = Vec::new();
        for (term, exact) in if mode == Mode::Regex {
            vec![(source.to_owned(), false)]
        } else {
            tokens(source)?
        } {
            if term.is_empty() {
                continue;
            }
            let (field, value) = if mode == Mode::Regex {
                (None, term.as_str())
            } else {
                term.split_once(':')
                    .filter(|(field, _)| {
                        !field.is_empty()
                            && field
                                .chars()
                                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
                    })
                    .map_or((None, term.as_str()), |(key, value)| {
                        (Some(key.to_lowercase()), value)
                    })
            };
            let pattern = match mode {
                Mode::Regex => Some(
                    RegexBuilder::new(value)
                        .case_insensitive(true)
                        .size_limit(256 * 1024)
                        .build()
                        .map_err(io::Error::other)?,
                ),
                Mode::Glob if !exact => {
                    let mut re = String::new();
                    for c in value.chars() {
                        match c {
                            '*' => re.push_str(".*"),
                            '?' => re.push('.'),
                            c => re.push_str(&regex::escape(&c.to_string())),
                        }
                    }
                    Some(
                        RegexBuilder::new(&re)
                            .case_insensitive(true)
                            .size_limit(256 * 1024)
                            .build()
                            .map_err(io::Error::other)?,
                    )
                }
                _ => None,
            };
            let value = value.to_lowercase();
            let fuzzy_target = if mode == Mode::Fuzzy && !exact {
                value.chars().take(64).collect()
            } else {
                Vec::new()
            };
            terms.push(Term {
                field,
                value,
                pattern,
                exact,
                fuzzy_target,
            });
        }
        Ok(Self { mode, terms })
    }
    pub fn score(&self, track: &Track) -> Option<u32> {
        let mut score: u32 = 0;
        for term in &self.terms {
            let mut best = if term.field.is_none() {
                self.score_term(term, &track.key.uri)
            } else {
                None
            };
            for (field, values) in &track.tags {
                if term
                    .field
                    .as_ref()
                    .is_some_and(|key| !key.eq_ignore_ascii_case(field))
                {
                    continue;
                }
                for value in values {
                    best = best.max(self.score_term(term, value));
                }
            }
            score = score.saturating_add(best?);
        }
        Some(score)
    }

    fn score_term(&self, term: &Term, value: &str) -> Option<u32> {
        if let Some(pattern) = &term.pattern {
            return pattern
                .find(value)
                .map(|m| 100_u32.saturating_sub(m.start().min(80) as u32));
        }
        let value = if value.is_ascii() && !value.as_bytes().iter().any(u8::is_ascii_uppercase) {
            Cow::Borrowed(value)
        } else {
            Cow::Owned(value.to_lowercase())
        };
        if value == term.value {
            return Some(200);
        }
        if let Some(at) = value.find(&term.value) {
            return Some(150_u32.saturating_sub(at.min(40) as u32));
        }
        if self.mode != Mode::Fuzzy || term.exact || term.fuzzy_target.len() < 3 {
            return None;
        }
        let target = &term.fuzzy_target;
        let allowed = if target.len() < 6 { 1 } else { 2 };
        value
            .split_whitespace()
            .take(512)
            .filter_map(|word| {
                let mut scratch = ['\0'; 65];
                let mut len = 0;
                for ch in word.chars().take(scratch.len()) {
                    scratch[len] = ch;
                    len += 1;
                }
                if len.abs_diff(target.len()) > allowed {
                    return None;
                }
                let cost = edit_distance(target, &scratch[..len]);
                (cost <= allowed).then_some(100_u32.saturating_sub(cost as u32 * 20))
            })
            .max()
    }

    pub fn matching_entries(&self, tracks: &[Entry]) -> Vec<EntryId> {
        let mut matched: Vec<_> = tracks
            .iter()
            .filter_map(|entry| self.score(&entry.track).map(|score| (entry.id, score)))
            .collect();
        if self.mode == Mode::Fuzzy {
            matched.sort_by_key(|(_, score)| std::cmp::Reverse(*score));
        }
        matched.into_iter().map(|(id, _)| id).collect()
    }
}

fn edit_distance(a: &[char], b: &[char]) -> usize {
    debug_assert!(b.len() <= 65);
    let mut row = [0usize; 66];
    for (index, cell) in row.iter_mut().take(b.len() + 1).enumerate() {
        *cell = index;
    }
    for (i, left) in a.iter().enumerate() {
        let mut diag = row[0];
        row[0] = i + 1;
        for (j, right) in b.iter().enumerate() {
            let previous = row[j + 1];
            row[j + 1] = (row[j] + 1)
                .min(previous + 1)
                .min(diag + usize::from(left != right));
            diag = previous;
        }
    }
    row[b.len()]
}

fn tokens(source: &str) -> io::Result<Vec<(String, bool)>> {
    let mut result = Vec::new();
    let mut term = String::new();
    let mut quoted = false;
    let mut saw_quote = false;
    let mut escaped = false;
    for c in source.chars() {
        if escaped {
            term.push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == '"' {
            quoted = !quoted;
            saw_quote = true;
        } else if c.is_whitespace() && !quoted {
            if !term.is_empty() {
                result.push((std::mem::take(&mut term), saw_quote));
            }
            saw_quote = false;
        } else {
            term.push(c);
        }
    }
    if quoted || escaped {
        return Err(invalid("unterminated search quote or escape"));
    }
    if !term.is_empty() {
        result.push((term, saw_quote));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn searches_multiple_values_and_preserves_tag_scope() {
        let mut row = ddb_playlist::uri_track("a.flac");
        row.tags
            .insert("artist".into(), vec!["Boris".into(), "Artist Two".into()]);
        row.tags.insert("album".into(), vec!["Two Words".into()]);
        assert!(
            Query::compile("artist:\"Artist Two\" album:Words", Mode::Text)
                .unwrap()
                .score(&row)
                .is_some()
        );
        assert!(Query::compile("artist:Words", Mode::Text)
            .unwrap()
            .score(&row)
            .is_none());
        assert!(Query::compile("artist:Artst", Mode::Fuzzy)
            .unwrap()
            .score(&row)
            .is_some());
    }
}
