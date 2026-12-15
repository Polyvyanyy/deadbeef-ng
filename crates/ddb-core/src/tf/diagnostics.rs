//! Static checks for explicitly reviewed Title Formatting expressions.

use super::{Node, Program};
use std::collections::BTreeSet;

const MAX_DIAGNOSTICS: usize = 32;
const MAX_SYMBOL_CHARS: usize = 64;

/// A source of values the destination may not supply. Report an input only
/// if it is not available to this kind of expression at all, not merely
/// missing on the track used in a preview.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ContextInput {
    Track,
    PlaylistName,
    RowIndex,
    ListTotal,
    Queue,
    PlaybackClock,
    PlaybackState,
    PlaybackBitrate,
    SelectionDuration,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Diagnostic {
    UnsupportedFunction { name: String },
    UnsupportedArgumentCount { name: String, provided: usize },
    UnavailableField { name: String, input: ContextInput },
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Diagnostics {
    /// First occurrence of each distinct finding, in expression order.
    pub findings: Vec<Diagnostic>,
    /// More than 32 distinct findings were encountered.
    pub truncated: bool,
}

impl Program {
    /// Inspect every branch, without rendering or inspecting media or tags.
    /// Quoted/escaped strings are literals, not function calls or fields.
    /// Only definite limitations of the destination belong in `unavailable`.
    /// Even a clean report cannot establish equivalent rendering or behavior.
    pub fn diagnostics(&self, unavailable: &[ContextInput]) -> Diagnostics {
        let mut scan = Check {
            unavailable: unavailable.iter().copied().collect(),
            distinct: BTreeSet::new(),
            report: Diagnostics::default(),
        };
        scan.visit(&self.0);
        scan.report
    }
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Key<'a> {
    Unsupported(&'a str),
    Arguments(&'a str, usize),
    Input(&'a str, ContextInput),
}

struct Check<'a> {
    unavailable: BTreeSet<ContextInput>,
    distinct: BTreeSet<Key<'a>>,
    report: Diagnostics,
}

impl<'a> Check<'a> {
    fn visit(&mut self, nodes: &'a [Node]) {
        for node in nodes {
            if self.report.truncated {
                break;
            }
            match node {
                Node::Text(_) => (),
                Node::Field(name) => {
                    if let Some(source) = context_input(name) {
                        if self.unavailable.contains(&source) {
                            self.add(Key::Input(name, source));
                        }
                    }
                }
                Node::Optional(body) | Node::Tone(_, body) => self.visit(body),
                Node::Call(name, args) => {
                    match call_shape(name, args.len()) {
                        None => self.add(Key::Unsupported(name)),
                        Some(false) => self.add(Key::Arguments(name, args.len())),
                        Some(true) => (),
                    }
                    for arg in args {
                        self.visit(arg);
                    }
                }
            }
        }
    }

    fn add(&mut self, key: Key<'a>) {
        if self.distinct.contains(&key) {
            return;
        }
        if self.report.findings.len() == MAX_DIAGNOSTICS {
            self.report.truncated = true;
            return;
        }
        self.distinct.insert(key);
        self.report.findings.push(match key {
            Key::Unsupported(name) => Diagnostic::UnsupportedFunction {
                name: concise(name),
            },
            Key::Arguments(name, provided) => Diagnostic::UnsupportedArgumentCount {
                name: concise(name),
                provided,
            },
            Key::Input(name, input) => Diagnostic::UnavailableField {
                name: concise(name),
                input,
            },
        });
    }
}

fn concise(name: &str) -> String {
    match name.char_indices().nth(MAX_SYMBOL_CHARS) {
        Some((end, _)) => format!("{}…", &name[..end]),
        None => name.to_owned(),
    }
}

fn context_input(field: &str) -> Option<ContextInput> {
    use ContextInput::*;
    Some(match field {
        "_playlist_name" => PlaylistName,
        "list_index" => RowIndex,
        "list_total" => ListTotal,
        "queue_index" | "queue_indexes" | "queue_total" => Queue,
        "playback_time"
        | "playback_time_seconds"
        | "playback_time_ms"
        | "playback_time_remaining"
        | "playback_time_remaining_seconds" => PlaybackClock,
        "isplaying" | "ispaused" => PlaybackState,
        "playback_bitrate" => PlaybackBitrate,
        "selection_playback_time" => SelectionDuration,
        // These can be supplied without a track/metadata. Do not guess at
        // whether a technical format is observable in the destination.
        "_deadbeef_version" | "samplerate" | "sample rate" | "channels" => return None,
        // Everything else is a track-derived field or a caller's custom tag.
        _ => Track,
    })
}

// Catalogue of evaluator dispatch names. Report only argument counts rejected
// by an explicit evaluator guard; this is not a legacy function signature
// or a promise that other argument values will render identically.
fn call_shape(name: &str, len: usize) -> Option<bool> {
    Some(match name {
        "and" | "or" | "abbr" | "add" | "ansi" | "ascii" | "caps" | "caps2" | "char" | "crc32"
        | "crlf" | "directory" | "directory_path" | "ext" | "filename" | "fix_eol" | "get"
        | "greater" | "hex" | "len" | "len2" | "longer" | "longest" | "lower" | "max" | "meta"
        | "min" | "mul" | "not" | "num" | "pad" | "pad_right" | "padcut" | "padcut_right"
        | "progress" | "progress2" | "put" | "puts" | "replace" | "roman" | "rot13"
        | "shortest" | "strchr" | "strcmp" | "stricmp" | "stripprefix" | "strrchr" | "strstr"
        | "swapprefix" | "tab" | "upper" | "xor" | "year" => true,
        "rand" | "channels" => len == 0,
        "if" => (2..=3).contains(&len),
        "itematindex" | "if2" | "cut" | "left" | "right" | "repeat" => len == 2,
        "if3" | "select" | "sub" | "div" | "mod" => len >= 2,
        "muldiv" | "insert" | "substr" => len == 3,
        "ifequal" | "ifgreater" | "iflonger" => len == 4,
        "rgb" => matches!(len, 0 | 3),
        "trim" => len != 0,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tf::Context;
    use std::io;

    #[test]
    fn reports_possible_branches_but_does_not_diagnose_quoted_or_escaped_text() -> io::Result<()> {
        let program = Program::compile(
            r#"'$literal() %list_index%' \$escaped '(' ')' $if(%title%,%title%,[$MYSTERY(%playback_time%)])$mystery()$if2(%genre%)"#,
        )?;
        let observed = program.diagnostics(&[ContextInput::RowIndex, ContextInput::PlaybackClock]);
        assert_eq!(
            observed.findings,
            vec![
                Diagnostic::UnsupportedFunction {
                    name: "mystery".into()
                },
                Diagnostic::UnavailableField {
                    name: "playback_time".into(),
                    input: ContextInput::PlaybackClock,
                },
                Diagnostic::UnsupportedArgumentCount {
                    name: "if2".into(),
                    provided: 1
                },
            ]
        );
        assert!(!observed.truncated);

        let track = ddb_playlist::uri_track("known.flac");
        let lazy = Program::compile("$if(%title%,%title%,$mystery())")?;
        let context = Context {
            track: Some(&track),
            ..Default::default()
        };
        assert_eq!(lazy.render(&context)?.text, "known");
        assert_eq!(lazy.render_sort_key(&context)?, "known");
        assert_eq!(
            lazy.diagnostics(&[]).findings,
            vec![Diagnostic::UnsupportedFunction {
                name: "mystery".into()
            },]
        );
        Ok(())
    }

    #[test]
    fn unavailability_is_not_inferred_from_an_empty_tag_or_optional_sample() -> io::Result<()> {
        let formula = Program::compile(
            "[%artist%]$if2(%RELEASE_GROUP_ID%,%title%)|%list_index%|%list_total%|%queue_total%",
        )?;
        assert!(formula.diagnostics(&[]).findings.is_empty());
        assert_eq!(
            formula
                .diagnostics(&[ContextInput::Queue, ContextInput::ListTotal])
                .findings,
            vec![
                Diagnostic::UnavailableField {
                    name: "list_total".into(),
                    input: ContextInput::ListTotal,
                },
                Diagnostic::UnavailableField {
                    name: "queue_total".into(),
                    input: ContextInput::Queue
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn findings_and_symbols_are_bounded() -> io::Result<()> {
        let name = "oversized".repeat(64);
        let source = format!(
            "${name}(){}",
            (0..MAX_DIAGNOSTICS)
                .map(|i| format!("$unknown{i}()"))
                .collect::<String>()
        );
        let report = Program::compile(&source)?.diagnostics(&[]);
        assert!(report.truncated);
        assert_eq!(report.findings.len(), MAX_DIAGNOSTICS);
        let Diagnostic::UnsupportedFunction { name } = &report.findings[0] else {
            panic!("expected an unsupported function");
        };
        assert!(name.ends_with('…'));
        assert_eq!(name.chars().count(), MAX_SYMBOL_CHARS + 1);
        assert!(
            !Program::compile(&"$same()".repeat(150))?
                .diagnostics(&[])
                .truncated
        );
        Ok(())
    }
}
