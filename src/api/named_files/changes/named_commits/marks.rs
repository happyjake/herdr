use std::collections::HashMap;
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

#[derive(Clone, Copy)]
struct Piece<'a> {
    line: usize,
    byte: usize,
    end: usize,
    text: &'a str,
}

impl Piece<'_> {
    fn start(self) -> usize {
        self.end - self.text.len()
    }

    fn mark(self) -> NamedFilePart {
        NamedFilePart {
            line: self.line,
            start: self.start(),
            end: self.end,
            text: self.text.to_owned(),
        }
    }
}

struct Scan {
    blocked: HashMap<usize, Vec<Range<usize>>>,
    words: HashMap<String, usize>,
    marks: Vec<Mark>,
}

impl Scan {
    fn push(&mut self, pieces: &[Piece<'_>], len: usize) {
        if !(7..=40).contains(&len) {
            return;
        }
        let mut joined = [0; 40];
        let word = if let [one] = pieces {
            one.text
        } else {
            let mut start = 0;
            for piece in pieces.iter().rev() {
                let end = start + piece.text.len();
                joined[start..end].copy_from_slice(piece.text.as_bytes());
                start = end;
            }
            let Ok(word) = std::str::from_utf8(&joined[..len]) else {
                return;
            };
            word
        };
        if self
            .words
            .get(word)
            .map_or(self.words.len() == CANDIDATES, |&count| count == MARKS)
            || !word.bytes().any(|byte| byte.is_ascii_digit())
            || !word.bytes().any(|byte| byte.is_ascii_lowercase())
            || word.bytes().any(|byte| byte.is_ascii_uppercase())
            || pieces.iter().any(|piece| {
                self.blocked.get(&piece.line).is_some_and(|ranges| {
                    ranges
                        .iter()
                        .any(|range| range.start < piece.end && piece.start() < range.end)
                })
            })
        {
            return;
        }
        *self.words.entry(word.to_owned()).or_default() += 1;
        self.marks.push(Mark {
            word: word.to_owned(),
            parts: pieces.iter().rev().map(|piece| piece.mark()).collect(),
        });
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
    // Matching row lengths can suggest an edge for a path. A column of
    // complete hashes has the same shape, so a hex join needs an edge.
    let edges: Vec<_> = layouts
        .iter()
        .map(|layout| layout.physical_wrap_edge(cols))
        .collect();
    let mut scan = Scan {
        blocked: HashMap::new(),
        words: HashMap::new(),
        marks: Vec::new(),
    };
    for part in files.iter().flat_map(|file| &file.parts) {
        scan.blocked
            .entry(part.line)
            .or_default()
            .push(part.start..part.end);
    }
    // Keep the boundary of even an overlong run, so none of its component
    // words can be mistaken for an independent candidate.
    let mut head: Option<Piece<'_>> = None;
    let mut pieces = Vec::new();
    let mut len = 0_usize;
    for (line, row) in plain.iter().enumerate().rev() {
        let mut word: Option<(usize, usize, usize)> = None;
        let mut position = if row.is_ascii() {
            row.len()
        } else {
            row.encode_utf16().count()
        };
        for (byte, ch) in row.char_indices().rev().chain(std::iter::once((0, '\0'))) {
            if is_word(ch) {
                word.get_or_insert((byte + ch.len_utf8(), position, byte)).2 = byte;
            } else if let Some((end, utf16_end, start)) = word.take() {
                let word = &row[start..end];
                let hex = word.bytes().all(|byte| byte.is_ascii_hexdigit());
                let joins = hex
                    && head.is_some_and(|next| {
                        next.line == line + 1
                            && edges[line]
                            && layouts[next.line].can_continue()
                            && end == layouts[line].body().end
                            && next.byte == layouts[next.line].body().start
                    });
                if !joins {
                    scan.push(&pieces, len);
                    pieces.clear();
                    len = 0;
                    head = None;
                }
                if hex {
                    let piece = Piece {
                        text: word,
                        line,
                        byte: start,
                        end: utf16_end,
                    };
                    len = len.saturating_add(word.len());
                    if len <= 40 {
                        pieces.push(piece);
                    }
                    head = Some(piece);
                }
            }
            position = position.saturating_sub(ch.len_utf16());
        }
    }
    scan.push(&pieces, len);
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
        assert_eq!(
            scan(
                &format!("{HASH}\n").repeat(5),
                ReadFormat::Text,
                Some(119),
                &[]
            )
            .len(),
            5
        );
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
        let small = row(512);
        let large = row(4096);
        let measure = |text: &str| {
            let start = Instant::now();
            std::hint::black_box(scan(text, ReadFormat::Text, None, &[]));
            start.elapsed()
        };
        let (mut small_time, mut large_time) = (Duration::MAX, Duration::MAX);
        for _ in 0..7 {
            small_time = small_time.min(measure(&small));
            large_time = large_time.min(measure(&large));
        }
        // The best samples limit scheduling noise. With 8× as many words,
        // linear work grows 8× and quadratic work grows 64×.
        assert!(
            large_time < small_time * 24,
            "{small_time:?} vs {large_time:?} for 8× as many words"
        );
    }
}
