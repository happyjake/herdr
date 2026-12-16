use std::collections::{HashMap, HashSet};
use std::ops::Range;

use crate::api::schema::{NamedFileMark, NamedFilePart, ReadFormat};

use super::super::super::{finder, plain_row};

const CANDIDATES: usize = 64;
pub(super) const MARKS: usize = 128;

pub(super) struct Mark {
    pub(super) word: String,
    pub(super) parts: Vec<NamedFilePart>,
}

fn is_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn candidate(word: &str) -> bool {
    (7..=40).contains(&word.len())
        && word
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        && word.bytes().any(|b| b.is_ascii_digit())
        && word.bytes().any(|b| matches!(b, b'a'..=b'f'))
}

fn part(line: usize, row: &str, bytes: Range<usize>, base: usize) -> NamedFilePart {
    let start = base + row[..bytes.start].encode_utf16().count();
    let word = &row[bytes];
    NamedFilePart {
        line,
        start,
        end: start + word.encode_utf16().count(),
        text: word.to_owned(),
    }
}

struct Scan {
    blocked: HashMap<usize, Vec<Range<usize>>>,
    words: HashSet<String>,
    marks: Vec<Mark>,
}

impl Scan {
    fn push(&mut self, word: String, parts: Vec<NamedFilePart>) {
        if !self.words.contains(&word) && self.words.len() == CANDIDATES {
            return;
        }
        if parts.iter().any(|part| {
            self.blocked.get(&part.line).is_some_and(|ranges| {
                ranges
                    .iter()
                    .any(|range| range.start < part.end && part.start < range.end)
            })
        }) {
            return;
        }
        self.words.insert(word.clone());
        self.marks.push(Mark { word, parts });
    }
}

pub(super) fn scan(
    text: &str,
    format: ReadFormat,
    cols: Option<u16>,
    files: &[NamedFileMark],
) -> Vec<Mark> {
    let plain: Vec<_> = text
        .split('\n')
        .map(|row| plain_row(row, format, &mut crate::pane::strip_ansi))
        .collect();
    let layouts: Vec<_> = plain
        .iter()
        .map(|row| finder::RowLayout::new(row))
        .collect();
    let edges = finder::RowLayout::wrap_edges(&layouts, cols);
    let mut scan = Scan {
        blocked: HashMap::new(),
        words: HashSet::new(),
        marks: Vec::new(),
    };
    for part in files.iter().flat_map(|file| &file.parts) {
        scan.blocked
            .entry(part.line)
            .or_default()
            .push(part.start..part.end);
    }
    // A word split by a wrap is judged as one candidate, including both parts.
    let mut joined = HashMap::new();
    for line in 1..plain.len() {
        if !edges[line - 1] || !layouts[line].can_continue() {
            continue;
        }
        let left = finder::RowBoundary::new(plain[line - 1].clone(), layouts[line - 1]);
        let right = finder::RowBoundary::new(plain[line].clone(), layouts[line]);
        let tail = left.tail();
        let head = &right.head;
        let start = tail.text.rfind(|ch: char| !is_word(ch)).map_or(0, |index| {
            index + tail.text[index..].chars().next().map_or(0, char::len_utf8)
        });
        let end = head
            .text
            .find(|ch: char| !is_word(ch))
            .unwrap_or(head.text.len());
        if start == tail.text.len() || end == 0 || tail.text.len() - start + end > 40 {
            continue;
        }
        let word = format!("{}{}", &tail.text[start..], &head.text[..end]);
        let parts = vec![
            part(
                line - 1,
                &tail.text,
                start..tail.text.len(),
                tail.utf16_start,
            ),
            part(line, &head.text, 0..end, head.utf16_start),
        ];
        joined.insert(line, (word, parts));
    }
    for (line, row) in plain.iter().enumerate().rev() {
        let mut end = row.len();
        for (index, delimiter) in row
            .char_indices()
            .rev()
            .filter(|(_, ch)| !is_word(*ch))
            .chain(std::iter::once((0, '\0')))
        {
            let start = if delimiter == '\0' {
                index
            } else {
                index + delimiter.len_utf8()
            };
            if let Some(word) = row.get(start..end).filter(|word| candidate(word)) {
                let part = part(line, row, start..end, 0);
                let fragment = [line, line + 1].into_iter().any(|line| {
                    joined
                        .get(&line)
                        .is_some_and(|(_, parts)| parts.contains(&part))
                });
                if !fragment {
                    scan.push(word.to_owned(), vec![part]);
                }
            }
            end = index;
        }
        if let Some((word, parts)) = joined.get(&line) {
            if candidate(word) {
                scan.push(word.clone(), parts.clone());
            }
        }
    }
    scan.marks
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const HASH: &str = "abcd1234abcdef00112233445566778899aabbcc";

    #[test]
    fn named_commits_scan_keeps_independent_log_words() {
        for text in [
            format!("{}done", "commit landed abcd1234\n".repeat(5)),
            "abcd1234 completed task\n".repeat(5),
        ] {
            assert_eq!(scan(&text, ReadFormat::Text, Some(119), &[]).len(), 5);
        }
    }

    #[test]
    fn named_commits_scan_validates_the_whole_wrapped_run() {
        let too_long = format!("{} {HASH}\n{}", "x".repeat(78), "a1".repeat(12));
        assert!(scan(&too_long, ReadFormat::Text, Some(119), &[]).is_empty());
    }

    #[test]
    fn named_commits_scan_joins_three_wrapped_rows() {
        let text = format!(
            "{} {}\n{}\n{}",
            "x".repeat(14),
            &HASH[..9],
            &HASH[9..33],
            &HASH[33..]
        );
        let marks = scan(&text, ReadFormat::Text, Some(24), &[]);
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].word, HASH);
        let parts: Vec<_> = marks[0]
            .parts
            .iter()
            .map(|part| (part.line, part.start, part.end))
            .collect();
        assert_eq!(parts, [(0, 15, 24), (1, 0, 24), (2, 0, 7)]);
    }

    #[test]
    fn named_commits_scan_scales_linearly_on_a_long_unwrapped_row() {
        let row = |n| {
            (0..n)
                .map(|i| format!("abcdef{i:034x} "))
                .collect::<String>()
        };
        let rows = [row(1000), row(2000)];
        let mut times = [[Duration::ZERO; 5]; 2];
        for sample in 0..5 {
            for (index, text) in rows.iter().enumerate() {
                let start = Instant::now();
                std::hint::black_box(scan(text, ReadFormat::Text, None, &[]));
                times[index][sample] = start.elapsed();
            }
        }
        times.iter_mut().for_each(|samples| samples.sort_unstable());
        assert!(
            times[1][2] < times[0][2] * 3,
            "medians: {:?}, {:?}",
            times[0][2],
            times[1][2]
        );
    }
}
