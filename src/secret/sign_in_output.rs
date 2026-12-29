use std::ops::Range;

use super::run::Output;
use crate::pane::AnsiStripper;
use crate::password_request::{
    sign_in_site, valid_sign_in_word_char, SIGN_IN_WORD_CHARS, SIGN_IN_WORD_LINES,
};
use crate::web_url::web_url_ranges;

/// Keep context around the first link and assemble partial lines separately
/// for each pipe so that writes to the other pipe cannot split a URL.
#[derive(Default)]
pub(super) struct Transcript {
    streams: [Stream; 2],
    lines: Vec<Line>,
    sequence: u64,
    confirmed: Option<(u64, u64)>,
}

#[derive(Default)]
struct Stream {
    ansi: AnsiStripper,
    utf8_tail: Vec<u8>,
    line: Option<Line>,
}

struct Line {
    number: u64,
    text: String,
    scanned: usize,
    link: Option<Link>,
    complete_link: bool,
}

struct Link {
    bytes: Range<usize>,
    observed: u64,
}

impl Transcript {
    pub(super) fn push(&mut self, source: Output, bytes: &[u8]) {
        let index = match source {
            Output::Stdout => 0,
            Output::Stderr => 1,
        };
        let plain = self.streams[index].decode(bytes);
        for piece in plain.split_inclusive('\n') {
            self.sequence += 1;
            let line = self.streams[index].line.get_or_insert_with(|| Line {
                number: self.sequence,
                text: String::new(),
                scanned: 0,
                link: None,
                complete_link: false,
            });
            let complete = piece.ends_with('\n');
            line.push(
                piece.strip_suffix('\n').unwrap_or(piece),
                complete,
                self.sequence,
            );
            if let Some(link) = line.link.as_ref().filter(|link| {
                line.complete_link
                    && self
                        .confirmed
                        .is_none_or(|(_, order)| link.observed < order)
            }) {
                self.confirmed = Some((line.number, link.observed));
            }
            if complete {
                let Some(line) = self.streams[index].line.take() else {
                    continue;
                };
                self.retain(line);
            }
        }
    }

    fn retain(&mut self, line: Line) {
        let confirmed = self.confirmed.map(|(number, _)| number);
        if confirmed != Some(line.number) && line.text.chars().count() > SIGN_IN_WORD_CHARS {
            return;
        }
        let index = self
            .lines
            .partition_point(|previous| previous.number < line.number);
        self.lines.insert(index, line);
        // Keep the nearest lines around the confirmed link and both partial
        // lines, which can still finish with a link of their own. Also keep
        // the newest lines for a link we have yet to see.
        let mut keep = vec![false; self.lines.len()];
        for number in confirmed
            .into_iter()
            .chain(self.partial_lines().map(|line| line.number))
            .chain([u64::MAX])
        {
            let index = self.lines.partition_point(|line| line.number < number);
            let start = index.saturating_sub(SIGN_IN_WORD_LINES - 1);
            let end = (index + SIGN_IN_WORD_LINES).min(keep.len());
            keep[start..end].fill(true);
        }
        let mut keep = keep.into_iter();
        self.lines.retain(|_| keep.next() == Some(true));
    }

    pub(super) fn has_link(&self) -> bool {
        self.confirmed.is_some() || self.partial_lines().any(|line| line.link.is_some())
    }

    fn partial_lines(&self) -> impl Iterator<Item = &Line> {
        self.streams
            .iter()
            .filter_map(|stream| stream.line.as_ref())
    }

    fn selected_link(&self) -> Option<(&Line, &Link)> {
        let confirmed = self
            .confirmed
            .and_then(|(number, _)| self.lines.iter().find(|line| line.number == number));
        // A link ending at a read boundary may still grow. Keep its place
        // ahead of later links on either stream while its spelling settles.
        self.partial_lines()
            .chain(confirmed)
            .filter_map(|line| Some((line, line.link.as_ref()?)))
            .min_by_key(|(_, link)| link.observed)
    }

    pub(super) fn request_text(&self) -> Option<(&str, String)> {
        let (anchor, found) = self.selected_link()?;
        let link = &anchor.text[found.bytes.clone()];
        let mut lines: Vec<_> = self.lines.iter().chain(self.partial_lines()).collect();
        lines.sort_unstable_by_key(|line| line.number);
        let first = lines.iter().position(|line| !line.text.is_empty())?;
        let last = lines.iter().rposition(|line| !line.text.is_empty())?;
        let lines = &lines[first..=last];
        let index = lines.partition_point(|line| line.number < anchor.number);
        let anchor_text = link_line_text(&anchor.text, found.bytes.clone());
        let mut remaining = SIGN_IN_WORD_CHARS - anchor_text.chars().count();
        let mut count = 1;
        let mut picked = vec![(index, anchor_text)];
        for (offset, line) in lines
            .iter()
            .enumerate()
            .skip(index + 1)
            .chain(lines[..index].iter().enumerate().rev())
        {
            if count == SIGN_IN_WORD_LINES {
                break;
            }
            let text = line.text.as_str();
            let length = text.chars().count() + 1;
            if length <= remaining {
                remaining -= length;
                count += 1;
                picked.push((offset, text));
            }
        }
        picked.sort_unstable_by_key(|(offset, _)| *offset);
        let words = picked
            .into_iter()
            .map(|(_, text)| text)
            .collect::<Vec<_>>()
            .join("\n");
        Some((link, words.trim_matches('\n').to_owned()))
    }
}

impl Stream {
    fn decode(&mut self, bytes: &[u8]) -> String {
        self.utf8_tail.extend_from_slice(bytes);
        let mut plain = String::with_capacity(self.utf8_tail.len());
        let mut pending = 0;
        let mut chunks = self.utf8_tail.utf8_chunks().peekable();
        while let Some(chunk) = chunks.next() {
            // The link scanner and the request use the same plain text.
            plain.extend(chunk.valid().chars().filter_map(|ch| {
                if !self.ansi.keep(ch) {
                    return None;
                }
                let ch = if ch == '\t' { ' ' } else { ch };
                valid_sign_in_word_char(ch).then_some(ch)
            }));
            let invalid = chunk.invalid();
            if invalid.is_empty() {
                continue;
            }
            if chunks.peek().is_none()
                && std::str::from_utf8(invalid).is_err_and(|error| error.error_len().is_none())
            {
                pending = invalid.len();
            } else if self.ansi.keep('�') {
                plain.push('�');
            }
        }
        self.utf8_tail.drain(..self.utf8_tail.len() - pending);
        plain
    }
}

impl Line {
    fn push(&mut self, text: &str, complete: bool, order: u64) {
        let start = self.text.len();
        self.text.push_str(text);
        if self.complete_link {
            return;
        }
        let boundary = if complete {
            self.text.len()
        } else if let Some((offset, ch)) =
            text.char_indices().rev().find(|(_, ch)| ch.is_whitespace())
        {
            start + offset + ch.len_utf8()
        } else {
            self.scanned
        };
        self.link = find_link(&self.text[self.scanned..]).map(|bytes| {
            let bytes = self.scanned + bytes.start..self.scanned + bytes.end;
            let observed = self
                .link
                .as_ref()
                .filter(|link| link.bytes.start == bytes.start)
                .map_or(order, |link| link.observed);
            self.complete_link = bytes.end <= boundary;
            Link { bytes, observed }
        });
        self.scanned = boundary;
    }
}

fn find_link(text: &str) -> Option<Range<usize>> {
    web_url_ranges(text).find(|range| sign_in_site(&text[range.clone()]).is_some())
}

fn link_line_text(line: &str, link: Range<usize>) -> &str {
    if line.chars().count() <= SIGN_IN_WORD_CHARS {
        return line;
    }
    // If the link's line alone exceeds the limit, keep the full URL and
    // as much context from that line as fits.
    let remaining = SIGN_IN_WORD_CHARS - line[link.clone()].chars().count();
    let end = line[link.end..]
        .char_indices()
        .nth(remaining)
        .map_or(line.len(), |(offset, _)| link.end + offset);
    let remaining = remaining - line[link.end..end].chars().count();
    let start = line[..link.start]
        .char_indices()
        .rev()
        .nth(remaining.saturating_sub(1))
        .map_or(0, |(offset, _)| offset);
    &line[if remaining == 0 { link.start } else { start }..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_in_words_clean_both_streams_across_reads() {
        let mut transcript = Transcript::default();
        transcript.push(Output::Stderr, b"\r\n\x1b]0;https://hidden.example/\x07");
        transcript.push(Output::Stderr, b"code\t: (ABCD-1234)\r");
        transcript.push(Output::Stderr, b"\n");
        transcript.push(Output::Stdout, b"Open (\x1b[3");
        transcript.push(Output::Stdout, b"4mhttps://exa");
        transcript.push(Output::Stdout, b"mple.com/\xc3");
        transcript.push(Output::Stdout, b"\xa9\x1b[0m).\n");
        transcript.push(
            Output::Stderr,
            "\u{9b}32mclear\u{9b}0m\u{202e} text\u{2028}\u{2067}\x1b(B\x1bPdiscard\x1b\\\n\n"
                .as_bytes(),
        );
        let (link, words) = transcript.request_text().unwrap();
        assert_eq!(link, "https://example.com/é");
        assert_eq!(
            words,
            "code : (ABCD-1234)\nOpen (https://example.com/é).\nclear text"
        );
    }

    #[test]
    fn sign_in_finds_link_with_bell_or_bidi_isolate_and_separates_tabs() {
        let mut bell = Transcript::default();
        bell.push(Output::Stderr, b"Open https://example.com/device\x07\n");
        assert_eq!(
            bell.request_text().as_ref().map(|(link, _)| *link),
            Some("https://example.com/device")
        );

        let mut bidi = Transcript::default();
        bidi.push(
            Output::Stdout,
            "Open \u{2066}https://example.com/device\u{2069}\n".as_bytes(),
        );
        assert_eq!(
            bidi.request_text().as_ref().map(|(link, _)| *link),
            Some("https://example.com/device")
        );

        let mut tabbed = Transcript::default();
        tabbed.push(Output::Stderr, b"https://example.com/device\tABCD-1234\n");
        let (link, words) = tabbed.request_text().unwrap();
        assert_eq!(link, "https://example.com/device");
        assert_eq!(words, "https://example.com/device ABCD-1234");
        tabbed.push(Output::Stderr, b"Code\tABCD-1234\n");
        assert_eq!(
            tabbed.request_text().unwrap().1,
            "https://example.com/device ABCD-1234\nCode ABCD-1234"
        );
    }

    #[test]
    fn sign_in_ignores_bad_links_and_keeps_a_split_url_whole() {
        let mut transcript = Transcript::default();
        let bad = format!(
            "http://example.com/ https://user@example.com/ https://example.com/{}\n",
            "é".repeat(2000)
        );
        transcript.push(Output::Stdout, bad.as_bytes());
        assert!(!transcript.has_link());
        transcript.push(Output::Stderr, b"https://exa");
        assert!(transcript.has_link());
        transcript.push(Output::Stdout, b"Other stream\n");
        transcript.push(Output::Stderr, b"mple.com/activate");
        let (link, words) = transcript.request_text().unwrap();
        assert_eq!(link, "https://example.com/activate");
        assert_eq!(words, "https://example.com/activate\nOther stream");
    }

    #[test]
    fn sign_in_keeps_the_first_link_across_interleaved_reads() {
        let mut transcript = Transcript::default();
        transcript.push(Output::Stderr, b"https://first.ex");
        transcript.push(Output::Stdout, b"https://second.example/\n");
        transcript.push(Output::Stderr, b"ample/activate\tOpen it now\r\n");
        let (link, words) = transcript.request_text().unwrap();
        assert_eq!(link, "https://first.example/activate");
        assert_eq!(
            words,
            "https://first.example/activate Open it now\nhttps://second.example/"
        );
    }

    #[test]
    fn sign_in_words_keep_the_link_then_later_and_nearby_earlier_lines() {
        let mut transcript = Transcript::default();
        for index in 0..30 {
            transcript.push(Output::Stdout, format!("before {index}\n").as_bytes());
        }
        transcript.push(Output::Stdout, b"Open https://example.com/\n");
        for index in 0..5 {
            transcript.push(Output::Stderr, format!("after {index}\n").as_bytes());
        }
        let (_, words) = transcript.request_text().unwrap();
        let expected: Vec<_> = (16..30)
            .map(|index| format!("before {index}"))
            .chain(["Open https://example.com/".to_owned()])
            .chain((0..5).map(|index| format!("after {index}")))
            .collect();
        assert_eq!(words, expected.join("\n"));
    }

    #[test]
    fn sign_in_words_limit_counts_unicode_and_keeps_the_whole_link_on_a_long_line() {
        let mut transcript = Transcript::default();
        transcript.push(Output::Stdout, "é".repeat(2200).as_bytes());
        transcript.push(Output::Stdout, b" Open https://example.com/).\n");
        let (link, words) = transcript.request_text().unwrap();
        assert_eq!(link, "https://example.com/");
        assert_eq!(words.chars().count(), 2000);
        assert!(words.ends_with(" Open https://example.com/)."));

        let mut transcript = Transcript::default();
        transcript.push(Output::Stdout, b"earlier\nhttps://example.com/\n");
        let later = "é".repeat(1979);
        transcript.push(Output::Stderr, later.as_bytes());
        let (_, words) = transcript.request_text().unwrap();
        assert_eq!(words, format!("https://example.com/\n{later}"));
        assert_eq!(words.chars().count(), 2000);
    }

    #[test]
    fn sign_in_words_keep_the_link_and_trim_a_long_suffix_on_its_line() {
        let mut transcript = Transcript::default();
        transcript.push(
            Output::Stdout,
            format!("Open https://example.com/ {}\n", "é".repeat(2200)).as_bytes(),
        );
        let (link, words) = transcript.request_text().unwrap();
        assert_eq!(link, "https://example.com/");
        assert_eq!(words, format!("https://example.com/ {}", "é".repeat(1979)));
        assert_eq!(words.chars().count(), 2000);
    }
}
