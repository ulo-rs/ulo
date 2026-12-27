//! Positions in a file's text, and the insertion of text at them. Inserted text is composed with
//! `\n` and written with the file's own line ending.

use std::ops::Range;

use proc_macro2::TokenStream;

/// `text` in place of `range`, which is empty for every edit but `rust-version`.
#[derive(Debug)]
pub(super) struct Splice {
    pub(super) range: Range<usize>,
    pub(super) text: String,
}

impl Splice {
    pub(super) fn insert(at: usize, text: impl Into<String>) -> Splice {
        Splice { range: at..at, text: text.into() }
    }
}

/// `source` with `splices` applied, those at one offset in the order given.
pub(super) fn splice(source: &str, mut splices: Vec<Splice>) -> String {
    let crlf = source.find('\n').is_some_and(|at| source[..at].ends_with('\r'));
    splices.sort_by_key(|splice| splice.range.start);
    let mut edited = source.to_owned();
    for splice in splices.into_iter().rev() {
        let text = if crlf { splice.text.replace("\r\n", "\n").replace('\n', "\r\n") } else { splice.text };
        edited.replace_range(splice.range, &text);
    }
    edited
}

pub(super) fn line_start(text: &str, at: usize) -> usize {
    text[..at].rfind('\n').map_or(0, |newline| newline + 1)
}

/// The end of the line holding `at`, before its line ending.
pub(super) fn line_end(text: &str, at: usize) -> usize {
    let end = text[at..].find('\n').map_or(text.len(), |newline| at + newline);
    if text[..end].ends_with('\r') { end - 1 } else { end }
}

/// The whitespace the line holding `at` starts with.
pub(super) fn indent(text: &str, at: usize) -> &str {
    let line = &text[line_start(text, at)..];
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

/// Where a line goes in front of what starts at `at`: the start of its line, or of the `comment`
/// lines right above it. `None` when other text precedes `at` on its line. Comment lines that
/// reach the top of the file head the file, so a line goes under them.
pub(super) fn line_before(text: &str, at: usize, comment: &str) -> Option<usize> {
    let line = line_start(text, at);
    if !text[line..at].trim().is_empty() {
        return None;
    }
    let mut start = line;
    while start > 0 {
        let previous = line_start(text, start - 1);
        let above = text[previous..start].trim_start();
        // `//!` documents what holds it, not what follows.
        if !above.starts_with(comment) || above.starts_with("//!") {
            break;
        }
        start = previous;
    }
    Some(if start == 0 { line } else { start })
}

/// Every line of `text` after `indent`, blank lines left empty.
pub(super) fn indented(text: &str, indent: &str) -> String {
    let lines: Vec<String> =
        text.lines().map(|line| if line.is_empty() { String::new() } else { format!("{indent}{line}") }).collect();
    lines.join("\n")
}

/// Rust source reduced to what two spellings of the same code share: no whitespace, comments or
/// trailing commas. A fragment that does not tokenize is reduced by its whitespace and commas
/// alone, as a marker that opens a parenthesis is.
pub(super) fn squash(code: &str) -> String {
    let tokens = code.parse::<TokenStream>().map_or_else(|_| code.to_owned(), |tokens| tokens.to_string());
    let mut squashed: String = tokens.chars().filter(|c| !c.is_whitespace()).collect();
    for close in [")", "]", "}", ">"] {
        squashed = squashed.replace(&format!(",{close}"), close);
    }
    squashed
}

/// Whether the squashed `entry` starts with any marker of `before`.
pub(super) fn is_later(entry: &str, before: &[String]) -> bool {
    let entry = squash(entry);
    before.iter().any(|marker| entry.starts_with(squash(marker).trim_end_matches(',')))
}

/// One entry of a comma-separated list between delimiters, as byte ranges: a tuple's elements,
/// or a `#[module]` list's.
pub(super) struct List<'a> {
    pub(super) text: &'a str,
    pub(super) open: usize,
    pub(super) close: usize,
    pub(super) entries: Vec<Range<usize>>,
}

impl List<'_> {
    /// Adds `entry` before the entry at `anchor`, or at the end, laid out as the list is: one
    /// line per entry when the closing delimiter has a line of its own, in line otherwise.
    pub(super) fn insert(&self, entry: &str, anchor: Option<usize>) -> Vec<Splice> {
        let text = self.text;
        if let Some(found) = anchor.and_then(|index| self.entries.get(index)) {
            return match line_before(text, found.start, "//") {
                Some(at) => {
                    let indent = indent(text, found.start);
                    vec![Splice::insert(at, format!("{indent}{entry},\n"))]
                }
                None => vec![Splice::insert(found.start, format!("{entry}, "))],
            };
        }
        let own_line = line_before(text, self.close, "//").filter(|_| line_start(text, self.open) != line_start(text, self.close));
        let Some(last) = self.entries.last() else {
            return match own_line {
                Some(_) => {
                    let indent = indent(text, self.close);
                    vec![Splice::insert(line_start(text, self.close), format!("{indent}    {entry},\n"))]
                }
                None => vec![Splice::insert(self.close, entry)],
            };
        };
        let comma = squash(&text[last.end..self.close]).starts_with(',');
        match own_line {
            Some(_) => {
                let mut splices = Vec::new();
                if !comma {
                    splices.push(Splice::insert(last.end, ","));
                }
                let indent = indent(text, last.start);
                splices.push(Splice::insert(line_start(text, self.close), format!("{indent}{entry},\n")));
                splices
            }
            None if comma => {
                let space = if text[..self.close].ends_with(char::is_whitespace) { "" } else { " " };
                vec![Splice::insert(self.close, format!("{space}{entry}"))]
            }
            None => vec![Splice::insert(last.end, format!(", {entry}"))],
        }
    }
}
