//! Discover path candidates in plain terminal rows without consulting disk.

use std::{ops::Range, sync::LazyLock};

use regex::Regex;
use unicode_width::UnicodeWidthStr;

use crate::api::schema::NamedFileLocation;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Candidate<'a> {
    pub bytes: Range<usize>,
    pub path: &'a str,
    pub at: Option<NamedFileLocation>,
}

// URL tokens keep their brackets so a path within a URL never becomes an
// independent candidate. These alternatives only consume a primitive token;
// pairing quotes takes one pass over the tokens.
macro_rules! url_prefix {
    () => {
        r"(?i:[a-z][a-z0-9+.-]*://|(?:https?|ftp|file|mailto|data|ssh|smb|tel|urn):|www\.|//)"
    };
}

macro_rules! url_token {
    () => {
        concat!(url_prefix!(), r#"[^\s<>"'`“”‘’「」『』，。；、！？：]*"#)
    };
}

static URL_START: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(r"\A", url_prefix!())).expect("terminal URL prefix pattern")
});

static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        url_token!(),
        r#"|["'`“”‘’「」『』]"#,
        r#"|[^\s\p{Cc}{}<>"'`*|“”‘’「」『』【】（）《》，。；、！？：]+"#,
    ))
    .expect("terminal path token pattern")
});

static PIECES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        url_token!(),
        r#"|[^\s\p{Cc}\[\](){}<>"'`*|“”‘’「」『』【】（）《》，。；、！？：]+"#,
    ))
    .expect("terminal path piece pattern")
});

pub(super) const MAX_ROW_BYTES: usize = 4096;

pub(super) fn bounded_row(row: &str) -> &str {
    &row[..row.floor_char_boundary(MAX_ROW_BYTES)]
}

// Painted boxes and table cells can leave a few columns of slack
// before the block's longest text row. Measure that slack in terminal cells.
const WRAP_MARGIN: usize = 4;
const SIDE_RAILS: &[char] = &['│', '┃', '║', '┆', '┊', '╎', '╏', '|'];

pub(super) struct WrapRow<'a> {
    text: &'a str,
    start: usize,
    end_col: usize,
    reaches_edge: bool,
}

pub(super) fn wrap_rows<'a>(
    rows: impl Iterator<Item = &'a str>,
    cols: Option<u16>,
) -> Vec<WrapRow<'a>> {
    let mut rows: Vec<_> = rows
        .map(|row| {
            let bounded = bounded_row(row);
            let body = bounded.trim_start();
            let rail = body.chars().next().filter(|ch| SIDE_RAILS.contains(ch));
            let start = bounded.len()
                - body
                    .trim_start_matches(|ch: char| {
                        ch.is_whitespace() || SIDE_RAILS.contains(&ch) || ch == '⎿'
                    })
                    .len();
            let text = bounded.trim_end();
            let text = rail
                .and_then(|rail| text.strip_suffix(rail))
                .map_or(text, str::trim_end);
            let divider = body
                .chars()
                .all(|ch| ch.is_whitespace() || "╭╮╰╯┌┐└┘┏┓┗┛╔╗╚╝─━═".contains(ch))
                || rail == Some('|')
                    && body
                        .chars()
                        .all(|ch| ch.is_whitespace() || matches!(ch, '|' | '-' | ':'));
            let end_col = if bounded.len() == row.len() && text.len() > start && !divider {
                text.width()
            } else {
                0
            };
            WrapRow {
                text,
                start,
                end_col,
                reaches_edge: false,
            }
        })
        .collect();
    // Blank rows and horizontal rules delimit a block. A continuation
    // can introduce a gutter of its own.
    for block in rows.chunk_by_mut(|a, b| a.end_col != 0 && b.end_col != 0) {
        let edge = block.iter().map(|row| row.end_col).max().unwrap_or(0);
        let edge = cols.map_or(edge, |cols| edge.min(usize::from(cols)));
        for row in block {
            row.reaches_edge = row.end_col + WRAP_MARGIN >= edge;
        }
    }
    rows
}

pub(super) struct WrappedText {
    text: String,
    split: usize,
    first_start: usize,
    second_start: usize,
}

impl WrappedText {
    pub(super) fn candidates(
        &self,
    ) -> impl Iterator<Item = (Candidate<'_>, Range<usize>, Range<usize>)> {
        alternatives(&self.text)
            .into_iter()
            .flat_map(Alternatives::candidates)
            .filter_map(|candidate| {
                let Range { start, end } = candidate.bytes;
                (start < self.split && self.split < end).then(|| {
                    let first = start + self.first_start..self.split + self.first_start;
                    let second = self.second_start..self.second_start + end - self.split;
                    (candidate, first, second)
                })
            })
    }
}

pub(super) fn wrapped_text(first: &WrapRow<'_>, second: &WrapRow<'_>) -> Option<WrappedText> {
    if first.end_col == 0 || second.end_col == 0 || !first.reaches_edge {
        return None;
    }
    let left = &first.text[first.start..];
    let right = &second.text[second.start..];
    if !can_continue(right) {
        return None;
    }
    let mut text = String::with_capacity(left.len() + right.len());
    text.push_str(left);
    text.push_str(right);
    Some(WrappedText {
        text,
        split: left.len(),
        first_start: first.start,
        second_start: second.start,
    })
}

fn can_continue(text: &str) -> bool {
    let word = text.split_whitespace().next().unwrap_or_default();
    let label = word.trim_end_matches(['.', ')']);
    let numbered_bullet = label.len() < word.len()
        && !label.is_empty()
        && label.bytes().all(|byte| byte.is_ascii_digit());
    let sentence_word = word.trim_end_matches(['.', ',', ':', ';', '!', '?']);
    let starts_sentence = sentence_word.chars().next().is_some_and(char::is_uppercase)
        && sentence_word.chars().all(char::is_alphabetic)
        && (word.len() < text.len() || sentence_word.len() < word.len());
    !starts_sentence
        && !numbered_bullet
        && !matches!(word, "-" | "+" | "–" | "—")
        && !word.starts_with(['*', '•', '●', '◦', '▪', '‣', '·', '>', '#'])
}

pub(super) struct Alternatives<'a> {
    text: &'a str,
    start: usize,
    quoted: bool,
}

impl<'a> Alternatives<'a> {
    pub(super) fn candidates(self) -> impl Iterator<Item = Candidate<'a>> {
        let Self {
            text,
            start,
            quoted,
        } = self;
        let whole = candidate(text, start, quoted);
        let whole_bytes = whole.as_ref().map(|candidate| candidate.bytes.clone());
        let words = TOKENS
            .find_iter(if quoted { text } else { "" })
            .flat_map(move |token| {
                let word = token.as_str();
                let offset = start + token.start();
                candidate(word, offset, false)
                    .into_iter()
                    .chain(bracket_pieces(word, offset))
            });
        let pieces = bracket_pieces(if quoted { "" } else { text }, start);
        whole.into_iter().chain(
            words
                .chain(pieces)
                .filter(move |candidate| Some(&candidate.bytes) != whole_bytes.as_ref()),
        )
    }
}

fn bracket_pieces(text: &str, start: usize) -> impl Iterator<Item = Candidate<'_>> {
    let text = if text.contains(['[', ']', '(', ')']) && !URL_START.is_match(text) {
        text
    } else {
        ""
    };
    let wrapped_tail = text.find(['[', '(']).and_then(|index| {
        candidate(&text[index..], start + index, false)
            .filter(|candidate| candidate.bytes.start > start + index)
    });
    wrapped_tail.into_iter().chain(
        PIECES
            .find_iter(text)
            .filter_map(move |token| candidate(token.as_str(), start + token.start(), false)),
    )
}

pub(super) fn alternatives(row: &str) -> Vec<Alternatives<'_>> {
    let text = bounded_row(row);
    let could_name_a_file = text.contains('/')
        || cfg!(windows) && text.contains('\\')
        || text
            .as_bytes()
            .windows(2)
            .any(|pair| pair[0] == b'.' && !pair[1].is_ascii_whitespace());
    if !could_name_a_file {
        return Vec::new();
    }
    let mut groups = Vec::new();
    let mut quote = None;
    for token in TOKENS.find_iter(text) {
        // Ignore a token split by the cap. The omitted bytes might be
        // part of the name or a quote's closing delimiter.
        if text.len() != row.len() && token.end() == text.len() {
            break;
        }
        let word = token.as_str();
        let mut chars = word.chars();
        if let Some(character) = chars.next().filter(|_| chars.next().is_none()) {
            if matches!(character, '\'' | '’')
                && text[..token.start()]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_alphanumeric)
                && text[token.end()..]
                    .chars()
                    .next()
                    .is_some_and(char::is_alphanumeric)
            {
                continue;
            }
            if let Some((closer, start, group_count)) = quote {
                if closer == character {
                    groups.truncate(group_count);
                    groups.push(Alternatives {
                        text: &text[start..token.start()],
                        start,
                        quoted: true,
                    });
                    quote = None;
                    continue;
                }
            }
            if let Some((_, closer)) = quote_pair(character) {
                if quote.is_none() {
                    quote = Some((closer, token.end(), groups.len()));
                }
                continue;
            }
            if matches!(character, '”' | '’' | '」' | '』') {
                continue;
            }
        }
        groups.push(Alternatives {
            text: word,
            start: token.start(),
            quoted: false,
        });
    }
    groups
}

fn candidate(text: &str, start: usize, quoted: bool) -> Option<Candidate<'_>> {
    let text = text.trim_end_matches(['.', ',', ':', ';']);
    let wrappers = wrapping_brackets(text)?;
    let text = text[wrappers..text.len() - wrappers].trim_end_matches(['.', ',', ':', ';']);
    if URL_START.is_match(text) {
        return None;
    }
    let start = start + wrappers;
    let (path, at) = split_suffix(text)?;
    is_path(path, quoted).then_some(Candidate {
        bytes: start..start + text.len(),
        path,
        at,
    })
}

// Keep brackets that belong to a segment and strip pairs enclosing the
// whole token. Only the leading contiguous pairs can be outer wrappers.
fn wrapping_brackets(text: &str) -> Option<usize> {
    if !text.contains(['[', ']', '(', ')']) {
        return Some(0);
    }
    let mut stack = Vec::new();
    let mut leading = vec![
        false;
        text.bytes()
            .take_while(|byte| matches!(byte, b'[' | b'('))
            .count()
    ];
    for (index, byte) in text.bytes().enumerate() {
        match byte {
            b'[' => stack.push((index, b']')),
            b'(' => stack.push((index, b')')),
            b']' | b')' => {
                let (open, close) = stack.pop()?;
                if byte != close {
                    return None;
                }
                if let Some(wraps) = leading.get_mut(open) {
                    *wraps = open + index == text.len() - 1;
                }
            }
            _ => {}
        }
    }
    stack
        .is_empty()
        .then(|| leading.into_iter().take_while(|wraps| *wraps).count())
}

fn quote_pair(left: char) -> Option<(char, char)> {
    let right = match left {
        '"' | '\'' | '`' => left,
        '“' => '”',
        '‘' => '’',
        '「' => '」',
        '『' => '』',
        _ => return None,
    };
    Some((left, right))
}

fn split_suffix(text: &str) -> Option<(&str, Option<NamedFileLocation>)> {
    // A Windows drive prefix is part of the path.
    let suffix_start = if cfg!(windows) && has_drive_prefix(text) {
        2
    } else {
        0
    };
    let Some(colon) = text[suffix_start..].find(':') else {
        return Some((text, None));
    };
    let (path, suffix) = text.split_at(suffix_start + colon);
    let suffix = &suffix[1..];
    let (line, col, end_line) = if let Some((line, col)) = suffix.split_once(':') {
        (positive(line)?, Some(integer(col)?), None)
    } else if let Some((line, end)) = suffix.split_once('-') {
        let line = positive(line)?;
        let end = positive(end)?;
        if end < line {
            return None;
        }
        (line, None, Some(end))
    } else {
        (positive(suffix)?, None, None)
    };
    Some((
        path,
        Some(NamedFileLocation {
            line,
            col,
            end_line,
        }),
    ))
}

fn positive(number: &str) -> Option<u64> {
    integer(number).filter(|value| *value > 0)
}

fn integer(number: &str) -> Option<u64> {
    if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    number.parse().ok()
}

fn has_drive_prefix(path: &str) -> bool {
    matches!(
        path.as_bytes(),
        [b'A'..=b'Z' | b'a'..=b'z', b':', b'/' | b'\\', ..]
    )
}

fn is_path(path: &str, quoted: bool) -> bool {
    if path.is_empty()
        || path.len() > 4096
        || path.starts_with("//")
        || path.starts_with(['@', '-', '~']) && !path.starts_with("~/")
        || path
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("www."))
        || path.chars().any(|ch| {
            ch.is_control()
                || ch.is_whitespace() && (!quoted || ch != ' ')
                || !quoted && matches!(ch, '=' | '?' | '#' | '&' | '%' | '|' | ';')
        })
    {
        return false;
    }
    let windows = cfg!(windows);
    let explicit = std::path::Path::new(path).is_absolute()
        || path.starts_with('~')
        || path.starts_with("./")
        || path.starts_with("../")
        || windows && (path.starts_with(".\\") || path.starts_with("..\\"));
    let separator = |ch| ch == '/' || windows && ch == '\\';
    let name = path.rsplit(separator).next().unwrap_or_default();
    if name.is_empty() || matches!(name, "." | "..") {
        return false;
    }
    if explicit {
        return true;
    }

    let Some((stem, extension)) = name.rsplit_once('.') else {
        return path.contains(separator)
            && (name.bytes().any(|byte| byte.is_ascii_uppercase())
                || matches!(name, "makefile" | "dockerfile")
                || extensionless_relative(path, separator, quoted));
    };
    if stem.is_empty() {
        return path.contains(separator);
    }
    if !extension.chars().any(char::is_alphabetic)
        || !extension
            .chars()
            .all(|ch| ch.is_alphanumeric() || ch == '_')
    {
        return false;
    }
    !matches!(
        name.to_ascii_lowercase().as_str(),
        "e.g" | "i.e" | "a.k.a" | "n.b" | "p.s"
    )
}

fn extensionless_relative(path: &str, separator: impl Fn(char) -> bool, quoted: bool) -> bool {
    let ordinary = |part: &str| {
        !part.is_empty()
            && part.chars().all(|ch| {
                ch.is_alphanumeric()
                    || matches!(ch, '-' | '_' | '.' | '[' | ']' | '(' | ')')
                    || quoted && ch == ' '
            })
    };
    // Keep familiar MIME types and common slash-separated prose out.
    !matches!(
        path,
        "and/or"
            | "text/html"
            | "text/css"
            | "text/plain"
            | "text/javascript"
            | "application/json"
            | "application/xml"
            | "image/png"
            | "image/jpeg"
    ) && path.chars().any(char::is_alphabetic)
        && path.split(separator).all(ordinary)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidates(row: &str) -> impl Iterator<Item = Candidate<'_>> {
        alternatives(row)
            .into_iter()
            .filter_map(|group| group.candidates().next())
    }

    #[test]
    fn named_files_finder_caps_rows_and_scales_linearly_with_unclosed_quotes() {
        use std::hint::black_box;
        use std::time::Instant;

        let hostile = |quotes| format!("{}/", "“x ".repeat(quotes));
        let small = hostile(144);
        let large = hostile(720);
        let measure = |row: &str, repetitions| {
            let started = Instant::now();
            for _ in 0..repetitions {
                assert_eq!(candidates(black_box(row)).count(), 0);
            }
            started.elapsed()
        };
        measure(&small, 1);
        measure(&large, 1);
        let fastest = |row: &str| (0..3).map(|_| measure(row, 32)).min().unwrap();
        let small_time = fastest(&small);
        let large_time = fastest(&large);
        assert!(
            large_time < small_time * 16,
            "{small_time:?} vs {large_time:?} for 5× as many quotes"
        );

        let row = format!("{}界 report.md", " ".repeat(4094));
        assert_eq!(candidates(&row).count(), 0);
        let row = format!("start.md {}", "界".repeat(1400));
        assert_eq!(
            candidates(&row).map(|entry| entry.path).collect::<Vec<_>>(),
            ["start.md"]
        );
    }

    #[test]
    fn named_files_finder_keeps_older_and_lowercase_extensionless_paths() {
        for (row, path) in [
            ("\"build tools/Makefile\"", "build tools/Makefile"),
            ("\"build tools/dockerfile\"", "build tools/dockerfile"),
            ("feature/README", "feature/README"),
            ("refs/guide", "refs/guide"),
            ("bin/tool", "bin/tool"),
        ] {
            assert_eq!(
                candidates(row).map(|entry| entry.path).collect::<Vec<_>>(),
                [path],
                "{row}"
            );
        }
    }

    #[test]
    fn named_files_finder_never_takes_path_pieces_from_urls() {
        for row in [
            "https://example.invalid/(report.md)",
            "[label](preview+docs://example.invalid/(report.md))",
            "(www.example.invalid/[report.md])",
            "\"https://example.invalid/(report.md)\"",
        ] {
            assert!(candidates(row).next().is_none(), "{row}");
        }
        assert_eq!(
            candidates("app/[id]/page.tsx")
                .map(|entry| entry.path)
                .collect::<Vec<_>>(),
            ["app/[id]/page.tsx"]
        );
    }

    #[test]
    fn named_files_finder_recognizes_agent_output_rows() {
        let rows: &[(&str, &[&str])] = &[
            ("See src/app.ts for the implementation.", &["src/app.ts"]),
            ("- ./notes.md:19;", &["./notes.md:19"]),
            ("| file | `src/app.ts:42:7` | ready |", &["src/app.ts:42:7"]),
            ("Read(src/app.ts)", &["src/app.ts"]),
            ("Wrote docs/x.md (42 lines)", &["docs/x.md"]),
            (
                "(report.md), [/tmp/README], <~/notes.md>:",
                &["report.md", "/tmp/README", "~/notes.md"],
            ),
            (
                "查看「資料/報告.txt:42-60」，再看 report.md。",
                &["資料/報告.txt:42-60", "report.md"],
            ),
            (
                "Wrote \"docs/meeting notes.md\" and 'notes with spaces.md'.",
                &["docs/meeting notes.md", "notes with spaces.md"],
            ),
            (
                "Read ../notes.md and src/Makefile.",
                &["../notes.md", "src/Makefile"],
            ),
            ("Wrote bundle.7z.", &["bundle.7z"]),
            ("Read tools/123 and 123/tool", &["tools/123", "123/tool"]),
            ("Don't read src/app.ts until it's ready.", &["src/app.ts"]),
            (
                "Don't skip \"notes with spaces.md\".",
                &["notes with spaces.md"],
            ),
            (
                "feature/x and/or 1/2 3:4 2026-12-10 2026/12/10 text/html",
                &["feature/x"],
            ),
            (
                "v1.2.3 0.9.5 @scope/name --foo=bar --file=src/app.ts e.g. i.e. etc.",
                &[],
            ),
            (
                "See https://example.com/a.md, <file:///tmp/a.md> and (www.example.com/a.md).",
                &[],
            ),
            (
                "Read(ssh://host/src/app.ts) and https://example.org/a(b)/src/app.ts",
                &[],
            ),
            ("src/app.ts:0 src/app.ts:42-12 src/app.ts:42:7:1", &[]),
        ];
        for (row, expected) in rows {
            let found: Vec<_> = candidates(row)
                .map(|candidate| &row[candidate.bytes])
                .collect();
            assert_eq!(&found, expected, "{row}");
        }
        let line = candidates("file.md:2").next().unwrap();
        assert_eq!(line.path, "file.md");
        assert_eq!(
            line.at.unwrap(),
            NamedFileLocation {
                line: 2,
                col: None,
                end_line: None
            }
        );
        let range = candidates("file.md:2-9").next().unwrap();
        assert_eq!(range.at.unwrap().end_line, Some(9));
        let column = candidates("file.md:2:0").next().unwrap();
        assert_eq!(column.at.unwrap().col, Some(0));
    }
}
