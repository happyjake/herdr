//! Discover path candidates in plain terminal rows without consulting disk.

use std::{borrow::Cow, ops::Range, sync::LazyLock};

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
        concat!(
            url_prefix!(),
            r#"(?:[^\s<>"'`“”‘’「」『』，。；、！？：]|'[[:alnum:]])*"#
        )
    };
}

static URL_START: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(r"\A", url_prefix!())).expect("terminal URL prefix pattern")
});

static EMBEDDED_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(r"[=:(\[{,;]", url_prefix!())).expect("terminal embedded URL pattern")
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

const QUOTE_MARKERS: &[char] = &['"', '\'', '`', '“', '”', '‘', '’', '「', '」', '『', '』'];

static QUOTE_TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(url_token!(), r#"|["'`“”‘’「」『』]"#))
        .expect("terminal quote token pattern")
});

pub(super) const MAX_ROW_BYTES: usize = 4096;

pub(super) fn bounded_row(row: &str) -> &str {
    &row[..row.floor_char_boundary(MAX_ROW_BYTES)]
}

// Painted boxes can leave up to four cells of padding after a wrapped word.
const RAIL_PADDING: usize = 4;
const REFLOWED_MARGIN: usize = 2;
const MIN_REFLOWED_WIDTH: usize = 20;
const SIDE_RAILS: &[char] = &['│', '┃', '║', '┆', '┊', '╎', '╏', '|'];
const CORNERS: &[char] = &[
    '├', '└', '┌', '┬', '╰', '╭', '┣', '┗', '┏', '╠', '╚', '╔', '⎿',
];
const HORIZONTAL_RULE: &[char] = &['─', '━', '═'];
const LEFT_CAPS: &[char] = &['╭', '╰', '┌', '└', '├', '┏', '┗', '┣', '╔', '╚', '╠'];
const RIGHT_CAPS: &[char] = &['╮', '╯', '┐', '┘', '┤', '┓', '┛', '┫', '╗', '╝', '╣'];

fn is_box_rule(row: &str) -> bool {
    let row = row.trim_start();
    let is_rule_glyph = |ch| "╭╮╰╯┌┐└┘├┤┬┴┼┏┓┗┛┣┫┳┻╋╔╗╚╝╠╣╦╩╬─━═".contains(ch);
    if !row.starts_with(is_rule_glyph) {
        return false;
    }
    let row = row.trim_end();
    if row
        .chars()
        .all(|ch| ch.is_whitespace() || is_rule_glyph(ch))
    {
        return true;
    }
    // A title can interrupt the horizontal rule between the two caps.
    let mut chars = row.chars();
    chars.next().is_some_and(|ch| LEFT_CAPS.contains(&ch))
        && chars.next().is_some_and(|ch| HORIZONTAL_RULE.contains(&ch))
        && chars.next_back().is_some_and(|ch| RIGHT_CAPS.contains(&ch))
        && chars
            .next_back()
            .is_some_and(|ch| HORIZONTAL_RULE.contains(&ch))
}

#[derive(Clone, Copy, Default)]
pub(super) struct RowLayout {
    start: usize,
    end: usize,
    width: usize,
    rail_edge: Option<bool>,
    continuation: bool,
    numeric_head: NumericHead,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum NumericHead {
    #[default]
    Other,
    Suffix,
    Statement,
}

impl RowLayout {
    pub(super) fn new(row: &str) -> Self {
        if is_box_rule(row) {
            return Self::default();
        }
        let trimmed = row.trim_end();
        let start = row.len() - skip_gutter(row).len();
        let rail = trimmed.chars().next_back().filter(|ch| {
            SIDE_RAILS.contains(ch) && (*ch != '|' || row.trim_start().starts_with('|'))
        });
        let inside = rail.map_or(trimmed, |rail| &trimmed[..trimmed.len() - rail.len_utf8()]);
        let end = inside.trim_end().len();
        let Some(body) = row.get(start..end).filter(|body| !body.is_empty()) else {
            return Self::default();
        };
        if rail == Some('|')
            && body
                .chars()
                .all(|ch| ch.is_whitespace() || "|-:".contains(ch))
        {
            return Self::default();
        }
        let head = bounded_row(body);
        let word = head.split_whitespace().next().unwrap_or_default();
        let numeric_head = numeric_head(word, &head[word.len()..]);
        Self {
            start,
            end,
            width: row[..end].width(),
            rail_edge: rail.map(|_| inside[end..].width() <= RAIL_PADDING),
            continuation: continuation_head(word, numeric_head),
            numeric_head,
        }
    }

    pub(super) fn wrap_edges(layouts: &[Self], cols: Option<u16>) -> Vec<bool> {
        use std::collections::HashMap;
        let mut widths = HashMap::new();
        for row in layouts
            .iter()
            .filter(|row| row.rail_edge.is_none() && row.width >= MIN_REFLOWED_WIDTH)
        {
            *widths.entry(row.width).or_insert(0_usize) += 1;
        }
        layouts
            .iter()
            .map(|row| {
                row.width != 0
                    && row.rail_edge.unwrap_or_else(|| {
                        Some(row.width) == cols.map(usize::from)
                            || row.width >= MIN_REFLOWED_WIDTH
                                && (row.width.saturating_sub(REFLOWED_MARGIN)
                                    ..=row.width + REFLOWED_MARGIN)
                                    .filter_map(|width| widths.get(&width))
                                    .sum::<usize>()
                                    >= 4
                    })
            })
            .collect()
    }

    pub(super) fn can_continue(self) -> bool {
        self.continuation
    }

    pub(super) fn body(self) -> Range<usize> {
        self.start..self.end
    }

    pub(super) fn physical_wrap_edge(self, cols: Option<u16>) -> bool {
        self.width != 0
            && self
                .rail_edge
                .unwrap_or_else(|| Some(self.width) == cols.map(usize::from))
    }

    pub(super) fn continues_suffix_near_edge(self, next: Self, cols: Option<u16>) -> bool {
        // A numeric tail can still belong to a suffix one cell short of
        // the pane edge. Wider gaps still need independent wrap evidence.
        self.rail_edge.is_none()
            && self.width != 0
            && Some(self.width + 1) == cols.map(usize::from)
            && next.numeric_head == NumericHead::Suffix
    }

    pub(super) fn uncertain_suffix_end(
        self,
        next: Option<Self>,
        cols: Option<u16>,
    ) -> Option<usize> {
        // A numeric statement or list item is independent of the left row.
        (self.rail_edge.is_none()
            && self.width != 0
            && Some(self.width) == cols.map(usize::from)
            && !next.is_some_and(|row| row.numeric_head == NumericHead::Statement))
        .then_some(self.end)
    }
}

fn skip_gutter(row: &str) -> &str {
    let mut rest = row.trim_start();
    loop {
        if let Some(tail) = rest.strip_prefix(SIDE_RAILS) {
            rest = tail.trim_start();
        } else if let Some(tail) = rest.strip_prefix(CORNERS) {
            rest = tail.trim_start_matches(['─', '━', '═', '-']).trim_start();
        } else {
            return rest;
        }
    }
}

fn continuation_head(word: &str, numeric: NumericHead) -> bool {
    let numbered_bullet = numeric == NumericHead::Statement && word.ends_with(['.', ')']);
    !URL_START.is_match(word.trim_start_matches(['[', '(']))
        && !numbered_bullet
        && !matches!(word, "-" | "+" | "–" | "—" | "+++" | "---")
        && !word.starts_with(['*', '•', '●', '◦', '▪', '‣', '·', '>', '#'])
}

fn closing_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '.' | ','
            | ':'
            | ';'
            | '!'
            | '?'
            | ')'
            | ']'
            | '}'
            | '"'
            | '\''
            | '`'
            | '”'
            | '’'
            | '」'
            | '』'
            | '，'
            | '。'
            | '；'
            | '！'
            | '？'
    )
}

fn numeric_head(word: &str, remaining: &str) -> NumericHead {
    let digits = word.trim_end_matches(closing_punctuation);
    if digits.is_empty() || !digits.bytes().all(|ch| ch.is_ascii_digit()) {
        NumericHead::Other
    } else if remaining
        .trim_start_matches(|ch: char| ch.is_whitespace() || closing_punctuation(ch))
        .is_empty()
    {
        NumericHead::Suffix
    } else {
        NumericHead::Statement
    }
}

pub(super) struct BoundaryPart<'a> {
    pub(super) text: Cow<'a, str>,
    pub(super) utf16_start: usize,
}

pub(super) struct RowBoundary<'a> {
    pub(super) head: BoundaryPart<'a>,
    tail: Option<BoundaryPart<'a>>,
    head_cut: bool,
}

impl<'a> RowBoundary<'a> {
    pub(super) fn new(row: Cow<'a, str>, layout: RowLayout) -> Self {
        let body = &row[layout.start..layout.end];
        let utf16_start = row[..layout.start].encode_utf16().count();
        if body.len() <= MAX_ROW_BYTES {
            let text = match row {
                Cow::Borrowed(row) => Cow::Borrowed(&row[layout.start..layout.end]),
                Cow::Owned(mut row) if row.capacity() <= MAX_ROW_BYTES => {
                    row.truncate(layout.end);
                    row.drain(..layout.start);
                    Cow::Owned(row)
                }
                Cow::Owned(row) => Cow::Owned(row[layout.start..layout.end].to_owned()),
            };
            return Self {
                head: BoundaryPart { text, utf16_start },
                tail: None,
                head_cut: false,
            };
        }

        let head_end = bounded_row(body).len();
        let mut tail_start = body.ceil_char_boundary(body.len() - MAX_ROW_BYTES);
        if !body[..tail_start].ends_with(char::is_whitespace) {
            // Skip the first partial token when the suffix starts within a word.
            tail_start += body[tail_start..]
                .find(char::is_whitespace)
                .unwrap_or(body.len() - tail_start);
        }
        let slice = |range: Range<usize>| match &row {
            Cow::Borrowed(row) => Cow::Borrowed(&row[range]),
            Cow::Owned(row) => Cow::Owned(row[range].to_owned()),
        };
        Self {
            head: BoundaryPart {
                text: slice(layout.start..layout.start + head_end),
                utf16_start,
            },
            tail: Some(BoundaryPart {
                text: slice(layout.start + tail_start..layout.end),
                utf16_start: utf16_start + body[..tail_start].encode_utf16().count(),
            }),
            head_cut: !body[head_end..].starts_with(char::is_whitespace),
        }
    }

    pub(super) fn tail(&self) -> &BoundaryPart<'a> {
        self.tail.as_ref().unwrap_or(&self.head)
    }
}

pub(super) struct WrappedText<'a> {
    text: String,
    split: usize,
    first_start: usize,
    second: &'a str,
    cut_right: bool,
}

impl WrappedText<'_> {
    pub(super) fn candidates(
        &self,
    ) -> impl Iterator<Item = (Candidate<'_>, Range<usize>, Range<usize>)> {
        alternatives_in(&self.text, self.cut_right)
            .into_iter()
            .flat_map(Alternatives::candidates)
            .filter_map(|candidate| {
                let Range { start, end } = candidate.bytes;
                (start < self.split
                    && self.split < end
                    && continues_candidate(&self.text[start..self.split], &candidate, self.second))
                .then(|| {
                    let first = start + self.first_start..self.split + self.first_start;
                    let second = 0..end - self.split;
                    (candidate, first, second)
                })
            })
    }
}

pub(super) fn wrapped_text<'a>(
    first: &RowBoundary<'_>,
    second: &'a RowBoundary<'_>,
) -> Option<WrappedText<'a>> {
    let left = first.tail().text.as_ref();
    if left.is_empty() {
        return None;
    }
    let right = second.head.text.as_ref();
    let (tail_start, head_end) = boundary_group(left, right);
    let tail = &left[tail_start..];
    let mut text = String::with_capacity(tail.len() + head_end);
    text.push_str(tail);
    text.push_str(&right[..head_end]);
    Some(WrappedText {
        text,
        split: tail.len(),
        first_start: tail_start,
        second: right,
        cut_right: head_end == right.len() && second.head_cut,
    })
}

fn boundary_group(left: &str, right: &str) -> (usize, usize) {
    if left.contains(QUOTE_MARKERS) {
        let mut open = None;
        for (index, marker) in quote_markers(left) {
            match open {
                Some((_, closer)) if closer == marker => open = None,
                None => open = quote_pair(marker).map(|(_, closer)| (index, closer)),
                _ => {}
            }
        }
        if let Some((start, closer)) = open {
            if let Some((end, _)) = quote_markers(right).find(|&(_, marker)| marker == closer) {
                return (start, end + closer.len_utf8());
            }
        }
    }
    let last_word = left.split_whitespace().next_back().unwrap_or_default();
    let first_word = right.split_whitespace().next().unwrap_or_default();
    (left.len() - last_word.len(), first_word.len())
}

fn quote_markers(text: &str) -> impl Iterator<Item = (usize, char)> + '_ {
    QUOTE_TOKENS.find_iter(text).filter_map(|token| {
        let ch = token.as_str().chars().next()?;
        (ch.len_utf8() == token.len() && !in_word_apostrophe(text, token, ch))
            .then_some((token.start(), ch))
    })
}

fn in_word_apostrophe(text: &str, token: regex::Match<'_>, ch: char) -> bool {
    matches!(ch, '\'' | '’')
        && text[..token.start()]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric)
        && text[token.end()..]
            .chars()
            .next()
            .is_some_and(char::is_alphanumeric)
}

fn continues_candidate(left: &str, joined: &Candidate<'_>, second: &str) -> bool {
    let word = second.split_whitespace().next().unwrap_or_default();
    let rest = &second[word.len()..];
    if joined.at.is_some() && numeric_head(word, rest) == NumericHead::Statement {
        return false;
    }
    let rest = rest.trim_start_matches(|ch: char| ch.is_whitespace() || closing_punctuation(ch));
    let bare = word.trim_end_matches(['.', ',', ':', ';', '!', '?', ')', ']']);
    let prose_word = !bare.is_empty()
        && bare.chars().all(char::is_alphabetic)
        && (!rest.is_empty() || word.ends_with(['.', '!', '?']));
    if !prose_word {
        return true;
    }
    let name = left.rsplit(['/', '\\']).next().unwrap_or_default();
    let has_extension = |name: &str| {
        name.rsplit_once('.')
            .is_some_and(|(_, tail)| !tail.is_empty())
    };
    let joined_name = joined.path.rsplit(['/', '\\']).next().unwrap_or_default();
    left.ends_with(['-', '_', '.'])
        || !has_extension(name) && has_extension(joined_name)
        || bare.chars().all(char::is_uppercase)
            && (left.ends_with('/') || name.ends_with(char::is_uppercase))
            && !word.ends_with(['.', '!', '?'])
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
        EMBEDDED_URL
            .find(text)
            .map_or(text, |url| &text[..url.start()])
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
    if is_box_rule(row) {
        return Vec::new();
    }
    let text = bounded_row(row);
    alternatives_in(text, text.len() != row.len())
}

fn alternatives_in(text: &str, cut_right: bool) -> Vec<Alternatives<'_>> {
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
        if cut_right && token.end() == text.len() {
            break;
        }
        let word = token.as_str();
        let mut chars = word.chars();
        if let Some(character) = chars.next().filter(|_| chars.next().is_none()) {
            if in_word_apostrophe(text, token, character) {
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
    let text = trim_punctuation(text);
    let wrappers = wrapping_brackets(text)?;
    let text = trim_punctuation(&text[wrappers..text.len() - wrappers]);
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

fn trim_punctuation(text: &str) -> &str {
    let path = text.trim_end_matches([',', ':', ';']);
    if path.ends_with("/.")
        || path.ends_with("/..")
        || cfg!(windows) && (path.ends_with("\\.") || path.ends_with("\\.."))
    {
        path
    } else {
        text.trim_end_matches(['.', ',', ':', ';'])
    }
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
    if path.ends_with(separator) {
        return true;
    }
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

    #[test]
    fn named_files_dividers_have_no_content_or_wrap_width() {
        for row in [
            "╭─ docs/report.md ─────╮",
            "┌── Example ───┐",
            "╔═ Output ═════╗",
            "├──────┤",
            "┣━━┳━━━┫",
            "╠══╬═══╣",
            "┬─┴─┼",
        ] {
            let layout = RowLayout::new(row);
            assert_eq!(layout.width, 0, "{row}");
            assert!(!layout.can_continue(), "{row}");
            assert!(alternatives(row).is_empty(), "{row}");
        }
    }

    #[test]
    fn named_files_wide_wrap_only_tokenizes_the_split_group() {
        let row = "a/b ".repeat(1020);
        let layout = RowLayout::new(&row);
        let layouts = vec![layout; 1000];
        assert!(RowLayout::wrap_edges(&layouts, Some(4080))[0]);
        let boundary = RowBoundary::new(Cow::Borrowed(&row), layout);
        let joined = wrapped_text(&boundary, &boundary).unwrap();
        assert_eq!(joined.text.len(), "a/ba/b".len());
        let (candidate, first, second) = joined.candidates().next().unwrap();
        assert_eq!(candidate.path, "a/ba/b");
        assert_eq!(first, 4076..4079);
        assert_eq!(second, 0..3);
    }

    fn candidates(row: &str) -> impl Iterator<Item = Candidate<'_>> {
        alternatives(row)
            .into_iter()
            .filter_map(|group| group.candidates().next())
    }

    /// CPU time the calling thread has used so far.
    #[cfg(unix)]
    fn thread_cpu_time() -> std::time::Duration {
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `now` is a valid, writable timespec for the call to fill.
        let status = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut now) };
        assert_eq!(status, 0, "{}", std::io::Error::last_os_error());
        std::time::Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
    }

    /// Without a per-thread clock, the wall clock since the first call.
    #[cfg(not(unix))]
    fn thread_cpu_time() -> std::time::Duration {
        static FIRST: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        FIRST.get_or_init(std::time::Instant::now).elapsed()
    }

    #[test]
    fn named_files_finder_caps_rows_and_scales_linearly_with_unclosed_quotes() {
        use std::hint::black_box;
        use std::time::Duration;

        let hostile = |quotes| format!("{}/..", "“x ".repeat(quotes));
        let small = hostile(144);
        let large = hostile(720);
        // CPU time, not wall time: on a busy machine the longer run loses more
        // of its wall time to waiting for a core, which is not work it did.
        let measure = |row: &str, repetitions| {
            let started = thread_cpu_time();
            for _ in 0..repetitions {
                assert_eq!(candidates(black_box(row)).count(), 0);
            }
            thread_cpu_time() - started
        };
        measure(&small, 1);
        measure(&large, 1);
        // Alternate the two so both are measured under the same conditions.
        let (mut small_time, mut large_time) = (Duration::MAX, Duration::MAX);
        for _ in 0..5 {
            small_time = small_time.min(measure(&small, 32));
            large_time = large_time.min(measure(&large, 32));
        }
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
            "URL=https://host.invalid/(report.md)",
            "https://host.invalid/o'reilly/(report.md)",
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
