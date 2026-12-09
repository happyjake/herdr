//! Discover path candidates in plain terminal rows without consulting disk.

use std::{ops::Range, sync::LazyLock};

use regex::Regex;

use crate::api::schema::NamedFileLocation;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Candidate<'a> {
    pub bytes: Range<usize>,
    pub path: &'a str,
    pub at: Option<NamedFileLocation>,
}

// Consume URLs as whole tokens before considering paths. Including punctuation
// inside the URL keeps its host, path and query from becoming separate candidates.
static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"(?i:[a-z][a-z0-9+.-]*://|(?:https?|ftp|file|mailto|data|ssh|smb|tel|urn):|www\.|//)[^\s<>"'`“”‘’「」『』，。；、！？：]*"#,
        r#"|"[^"\r\n]+"|'[^'\r\n]+'|`[^`\r\n]+`|“[^”\r\n]+”|‘[^’\r\n]+’|「[^」\r\n]+」|『[^』\r\n]+』"#,
        r#"|[^\s\p{Cc}\[\](){}<>"'`*|“”‘’「」『』【】（）《》，。；、！？：]+"#,
    )).expect("terminal path token pattern")
});

pub(super) fn candidates(row: &str) -> impl Iterator<Item = Candidate<'_>> {
    let could_name_a_file = row.contains('/')
        || cfg!(windows) && row.contains('\\')
        || row
            .as_bytes()
            .windows(2)
            .any(|pair| pair[0] == b'.' && !pair[1].is_ascii_whitespace());
    could_name_a_file
        .then(|| TOKENS.find_iter(row))
        .into_iter()
        .flatten()
        .flat_map(|token| {
            let (text, start, quoted) = token_text(token.as_str(), token.start());
            let whole = candidate(text, start, quoted);
            // Paired punctuation can enclose prose as well as a path. Scan the
            // contents when the whole quoted span could not name a file.
            let inside = if whole.is_none() && quoted { text } else { "" };
            whole
                .into_iter()
                .chain(TOKENS.find_iter(inside).filter_map(move |token| {
                    let (text, start, quoted) = token_text(token.as_str(), start + token.start());
                    candidate(text, start, quoted)
                }))
        })
}

fn candidate(text: &str, start: usize, quoted: bool) -> Option<Candidate<'_>> {
    let text = text.trim_end_matches(['.', ',', ':', ';']);
    let (path, at) = split_suffix(text)?;
    is_path(path, quoted).then_some(Candidate {
        bytes: start..start + text.len(),
        path,
        at,
    })
}

fn token_text(token: &str, start: usize) -> (&str, usize, bool) {
    if let Some((left, right)) = token.chars().next().and_then(quote_pair) {
        if let Some(inner) = token
            .strip_prefix(left)
            .and_then(|text| text.strip_suffix(right))
        {
            return (inner, start + left.len_utf8(), true);
        }
    }
    (token, start, false)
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

    // An implicit path needs a file-like last component. This keeps prose
    // such as and/or and feature/topic from sending disk probes.
    let Some((stem, extension)) = name.rsplit_once('.') else {
        return path.contains(separator)
            && (name.bytes().any(|byte| byte.is_ascii_uppercase())
                || matches!(name, "makefile" | "dockerfile"));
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

#[cfg(test)]
mod tests {
    use super::*;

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
            ("Don't read src/app.ts until it's ready.", &["src/app.ts"]),
            (
                "feature/x and/or 1/2 3:4 2026-12-10 2026/12/10 text/html",
                &[],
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
