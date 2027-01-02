//! What the readers of text formats share: the file as text, and a tree of
//! JSON that stays within an info.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{
    value::{to_raw_value, RawValue},
    Number, Value,
};

use super::{Malformed, Source, MAX_INFO_BYTES, MAX_PARSED_BYTES};
use crate::api::schema::{FileInfoDiagnostic, FormatInfo, InfoPart, TreeContents};

/// How deep an info's tree may nest.
pub(super) const MAX_DEPTH: usize = 64;
/// The most JSON a tree may take, with room left for the info around it.
pub(super) const MAX_TREE_BYTES: usize = MAX_INFO_BYTES - 1000;
/// The largest integer every JSON client holds exactly.
const MAX_EXACT_INTEGER: u64 = 1 << 53;

/// Whether a file's start can be the start of a text with something in it.
pub(super) fn matches(head: &[u8]) -> bool {
    let text = match std::str::from_utf8(head) {
        Ok(text) => text,
        // The head may end inside a character.
        Err(error) if error.error_len().is_none() => {
            std::str::from_utf8(&head[..error.valid_up_to()]).unwrap_or_default()
        }
        Err(_) => return false,
    };
    !text.contains('\0') && !without_bom(text).trim().is_empty()
}

/// The whole file as text.
pub(super) fn text(source: &mut Source) -> Result<String, Malformed> {
    if source.size > MAX_PARSED_BYTES {
        return Err(source.too_large());
    }
    let bytes = source.bytes(0, source.size)?;
    // A recognized file was judged by its head alone.
    let text = String::from_utf8(bytes).map_err(|error| {
        let at = error.utf8_error().valid_up_to();
        let prefix = std::str::from_utf8(&error.as_bytes()[..at]).unwrap_or_default();
        location(
            without_bom(prefix),
            without_bom(prefix).len(),
            "expected UTF-8 text",
        )
    })?;
    let document = without_bom(&text);
    if let Some(at) = document.find('\0') {
        return Err(location(document, at, "a null character is not allowed"));
    }
    Ok(text)
}

pub(super) fn without_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

pub(super) fn diagnostic(line: usize, column: usize, reason: &'static str) -> Malformed {
    Malformed {
        diagnostic: Some(Box::new(FileInfoDiagnostic {
            line: line.max(1),
            column: Some(column),
            reason: reason.into(),
        })),
    }
}

/// Convert a parser's byte offset to a line and character column.
pub(super) fn location(text: &str, at: usize, reason: &'static str) -> Malformed {
    let prefix = &text[..text.floor_char_boundary(at.min(text.len()))];
    let lines = prefix.bytes().filter(|&byte| byte == b'\n').count()
        + prefix
            .split('\r')
            .skip(1)
            .filter(|line| !line.starts_with('\n'))
            .count();
    let column = prefix.rsplit(['\n', '\r']).next().unwrap_or_default();
    diagnostic(lines + 1, column.chars().count() + 1, reason)
}

/// An object keeps its keys in order, including repeated keys. A number can
/// keep a JSON spelling alongside the value the legacy reply has always used.
#[derive(Clone, Debug)]
pub(super) enum Node {
    Scalar(Value),
    Clippable(String),
    // YAML aliases can share a long spelling for a short normalized number.
    Spelled(Number, Arc<RawValue>),
    ExactInteger(Arc<RawValue>),
    Array(Vec<Node>),
    Object(Vec<(String, Node)>),
}

impl Default for Node {
    fn default() -> Self {
        Self::Scalar(Value::Null)
    }
}

impl Node {
    pub(super) fn string(value: impl Into<String>) -> Self {
        Self::Scalar(Value::String(value.into()))
    }

    /// Store a decimal integer that may be wider than any machine integer.
    pub(super) fn exact_integer(digits: String) -> Option<Self> {
        let unsigned = digits.strip_prefix('-').unwrap_or(&digits);
        if !matches!(unsigned.as_bytes(), [b'0'] | [b'1'..=b'9', ..])
            || !unsigned.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        let raw = RawValue::from_string(digits).ok()?;
        Some(Self::ExactInteger(raw.into()))
    }

    /// JSON for a complete YAML key. A truncated document cannot name a key.
    pub(super) fn key_text(&self, encoding: Encoding) -> Option<String> {
        let mut writer = Writer::new(encoding);
        writer.write(self, 0);
        (!writer.room.cut).then_some(writer.text)
    }

    pub(super) fn legacy(&self) -> Value {
        match self {
            Self::Scalar(value) => value.clone(),
            Self::Clippable(value) => Value::String(value.clone()),
            Self::Spelled(value, _) => Value::Number(value.clone()),
            Self::ExactInteger(raw) => Value::String(raw.get().to_owned()),
            Self::Array(items) => Value::Array(items.iter().map(Self::legacy).collect()),
            Self::Object(entries) => Value::Object(
                entries
                    .iter()
                    .map(|(key, node)| (key.clone(), node.legacy()))
                    .collect(),
            ),
        }
    }

    pub(super) fn len(&self, encoding: Encoding) -> usize {
        let len = |count: usize, entries: usize| 2 + entries + count.saturating_sub(1);
        match self {
            Self::Scalar(Value::String(text)) | Self::Clippable(text) => encoding.string_len(text),
            Self::Scalar(value) => encoding.json_len(&value.to_string()),
            Self::Spelled(value, raw) => match encoding {
                Encoding::Legacy => value.to_string().len(),
                _ => raw.get().len(),
            },
            Self::ExactInteger(raw) => {
                raw.get().len() + 2 * usize::from(encoding != Encoding::Text)
            }
            Self::Array(items) => len(
                items.len(),
                items.iter().map(|item| item.len(encoding)).sum(),
            ),
            Self::Object(entries) => len(
                entries.len(),
                entries
                    .iter()
                    .map(|(key, value)| encoding.string_len(key) + 1 + value.len(encoding))
                    .sum(),
            ),
        }
    }
}

/// Text includes the escapes needed when a JSON document travels as a string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Encoding {
    Legacy,
    Raw,
    Text,
}

impl Encoding {
    pub(super) fn trailing_comma(self) -> usize {
        usize::from(self == Self::Legacy)
    }

    pub(super) fn leading_comma(self, has_previous: bool) -> usize {
        usize::from(self != Self::Legacy && has_previous)
    }

    pub(super) fn number(self, value: Number, spelling: &str) -> Node {
        if self != Self::Legacy && spelling.starts_with(|ch: char| ch == '-' || ch.is_ascii_digit())
        {
            if let Ok(raw) = RawValue::from_string(spelling.to_owned()) {
                return Node::Spelled(value, raw.into());
            }
        }
        Node::Scalar(Value::Number(value))
    }

    pub(super) fn integer(self, value: i128, spelling: &str) -> Node {
        if let Some(Value::Number(number)) = integer(value) {
            return self.number(number, spelling);
        }
        if self != Self::Legacy {
            if let Ok(raw) = to_raw_value(&value) {
                return Node::ExactInteger(raw.into());
            }
        }
        Node::string(value.to_string())
    }

    fn json_len(self, json: &str) -> usize {
        json.len()
            + if matches!(self, Self::Text) {
                json.bytes()
                    .filter(|byte| matches!(byte, b'\\' | b'"'))
                    .count()
            } else {
                0
            }
    }

    fn char_len(self, ch: char) -> usize {
        let quoted = matches!(self, Self::Text);
        match ch {
            '"' | '\\' => 2 + 2 * usize::from(quoted),
            '\u{8}' | '\u{c}' | '\n' | '\r' | '\t' => 2 + usize::from(quoted),
            '\0'..='\u{1f}' => 6 + usize::from(quoted),
            _ => ch.len_utf8(),
        }
    }

    pub(super) fn string_len(self, text: &str) -> usize {
        self.char_len('"') + text.chars().map(|ch| self.char_len(ch)).sum::<usize>()
    }

    /// Clip a string at a character boundary, leaving room for the quotes
    /// and ellipsis.
    pub(super) fn shorten(self, text: &str, left: usize) -> Option<String> {
        let mut keep = left.checked_sub(self.char_len('"') + '…'.len_utf8())?;
        let end =
            text.char_indices()
                .find_map(|(at, ch)| match keep.checked_sub(self.char_len(ch)) {
                    Some(rest) => {
                        keep = rest;
                        None
                    }
                    None => Some(at),
                })?;
        Some(format!("{}…", &text[..end]))
    }
}

struct Writer {
    room: Room,
    text: String,
    too_deep: bool,
}

impl Writer {
    fn new(encoding: Encoding) -> Self {
        Self {
            room: Room::with_encoding(encoding),
            text: String::new(),
            too_deep: false,
        }
    }

    /// The comma belongs to the next item. If that item fails, remove its
    /// comma and its key along with it. The room is already marked cut.
    fn item(&mut self, index: usize, write: impl FnOnce(&mut Self) -> bool) -> bool {
        let start = self.text.len();
        if index != 0 {
            if !self.room.take(1) {
                return false;
            }
            self.text.push(',');
        }
        if !write(self) {
            self.text.truncate(start);
            return false;
        }
        true
    }

    fn write(&mut self, node: &Node, depth: usize) -> bool {
        if self.room.cut {
            return false;
        }
        match node {
            Node::Scalar(value) => self.scalar(&value.to_string()),
            Node::ExactInteger(_) if self.room.encoding != Encoding::Text => {
                self.scalar(&node.legacy().to_string())
            }
            Node::Spelled(_, raw) | Node::ExactInteger(raw) => self.scalar(raw.get()),
            Node::Clippable(text) => {
                let encoding = self.room.encoding;
                let value = if !self.room.fits(encoding.string_len(text)) {
                    let shortened = encoding.shorten(text, self.room.left);
                    self.room.cut = true;
                    let Some(shortened) = shortened else {
                        return false;
                    };
                    Value::String(shortened)
                } else {
                    return self.scalar(&Value::String(text.clone()).to_string());
                };
                self.text.push_str(&value.to_string());
                true
            }
            Node::Array(items) => self.container('[', ']', depth, |writer| {
                for (index, item) in items.iter().enumerate() {
                    if !writer.item(index, |writer| writer.write(item, depth + 1)) {
                        break;
                    }
                }
            }),
            Node::Object(entries) => self.container('{', '}', depth, |writer| {
                for (index, (key, value)) in entries.iter().enumerate() {
                    if !writer.item(index, |writer| {
                        if !writer.room.key(key) {
                            return false;
                        }
                        writer
                            .text
                            .push_str(&Value::String(key.clone()).to_string());
                        writer.text.push(':');
                        writer.write(value, depth + 1)
                    }) {
                        break;
                    }
                }
            }),
        }
    }

    fn scalar(&mut self, json: &str) -> bool {
        if !self.room.take(self.room.encoding.json_len(json)) {
            return false;
        }
        self.text.push_str(json);
        true
    }

    fn container(
        &mut self,
        start: char,
        end: char,
        depth: usize,
        body: impl FnOnce(&mut Self),
    ) -> bool {
        if depth == MAX_DEPTH {
            self.room.cut = true;
            self.too_deep = true;
        }
        if !self.room.take(2) {
            return false;
        }
        self.text.push(start);
        body(self);
        self.text.push(end);
        true
    }
}

/// The info of a file that is one tree.
pub(super) fn info(
    source: &mut Source,
    title: String,
    node: Node,
    read_cut: Option<bool>,
) -> Result<FormatInfo, Malformed> {
    let (contents, cut) = if source.tree_encoding == Encoding::Legacy {
        let mut value = node.legacy();
        let cut = if let Some(cut) = read_cut {
            cut
        } else {
            let mut room = Room::new();
            value = room.cut(value).unwrap_or_default();
            room.cut
        };
        if depth(&value) > MAX_DEPTH {
            return Err(source.too_large());
        }
        (TreeContents::Value { value }, cut)
    } else {
        let mut writer = Writer::new(source.tree_encoding);
        if !writer.write(&node, 0) {
            writer.text.push_str("null");
        }
        if writer.too_deep {
            return Err(source.too_large());
        }
        (
            TreeContents::Text { text: writer.text },
            read_cut.unwrap_or(false) || writer.room.cut,
        )
    };
    Ok(FormatInfo {
        format: String::new(),
        title,
        parts: vec![InfoPart::Tree {
            title: None,
            contents,
            cut,
        }],
        pages: Default::default(),
        media: None,
    })
}

fn depth(value: &Value) -> usize {
    match value {
        Value::Array(items) => 1 + items.iter().map(depth).max().unwrap_or(0),
        Value::Object(entries) => 1 + entries.values().map(depth).max().unwrap_or(0),
        _ => 0,
    }
}

/// What is left of a tree's limit. Everything is paid for before it is kept.
/// Once something does not fit nothing more does. A legacy TOML or XML tree
/// spends its room in key order. The ordered writer spends it in file order.
pub(super) struct Room {
    left: usize,
    pub(super) cut: bool,
    pub(super) encoding: Encoding,
}

impl Room {
    pub(super) fn new() -> Self {
        Self::with_encoding(Encoding::Legacy)
    }

    pub(super) fn with_encoding(encoding: Encoding) -> Self {
        Self {
            left: MAX_TREE_BYTES,
            cut: false,
            encoding,
        }
    }

    pub(super) fn fits(&self, len: usize) -> bool {
        !self.cut && len <= self.left
    }

    pub(super) fn take(&mut self, len: usize) -> bool {
        if self.fits(len) {
            self.left -= len;
        } else {
            self.cut = true;
        }
        !self.cut
    }

    /// The brackets, plus the legacy reservation for a trailing comma.
    pub(super) fn container(&mut self) -> bool {
        self.take(2 + self.encoding.trailing_comma())
    }

    /// An object's key and its colon.
    pub(super) fn key(&mut self, key: &str) -> bool {
        self.take(self.encoding.string_len(key) + 1)
    }

    /// As much of a finished tree as fits.
    pub(super) fn cut(&mut self, value: Value) -> Option<Value> {
        match value {
            Value::Array(items) => self
                .container()
                .then(|| items.into_iter().map_while(|item| self.cut(item)).collect()),
            Value::Object(entries) => self.container().then(|| {
                entries
                    .into_iter()
                    .map_while(|(key, value)| {
                        let value = self.key(&key).then(|| self.cut(value))??;
                        Some((key, value))
                    })
                    .collect()
            }),
            scalar => self.value(scalar),
        }
    }

    /// A value and the comma after it.
    pub(super) fn value(&mut self, value: Value) -> Option<Value> {
        self.take(encoded_len(&value) + 1).then_some(value)
    }
}

fn encoded_len(value: &Value) -> usize {
    value.to_string().len()
}

/// An integer, or none when JSON clients would round it.
pub(super) fn integer(value: i128) -> Option<Value> {
    i64::try_from(value)
        .ok()
        .filter(|value| value.unsigned_abs() <= MAX_EXACT_INTEGER)
        .map(Value::from)
}

#[cfg(test)]
pub(in crate::file_info) mod tests {
    use super::*;

    pub(in crate::file_info) fn assert_tree_encodings(
        read: fn(&mut Source) -> Result<FormatInfo, Malformed>,
        bytes: &[u8],
        expected_text: &str,
        expected_quoted: &str,
    ) {
        for encoding in [Encoding::Legacy, Encoding::Text, Encoding::Raw] {
            let mut source = Source::new(std::io::Cursor::new(bytes.to_vec())).unwrap();
            source.tree_encoding = encoding;
            let info = read(&mut source).unwrap();
            let [InfoPart::Tree {
                contents,
                cut: false,
                ..
            }] = info.parts.as_slice()
            else {
                panic!("expected a complete tree");
            };
            match (encoding, contents) {
                (Encoding::Legacy, TreeContents::Value { value }) => {
                    assert_eq!(value.to_string(), expected_quoted);
                }
                (Encoding::Text | Encoding::Raw, TreeContents::Text { text }) => {
                    let raw: Box<RawValue> = serde_json::from_str(text).unwrap();
                    let expected = match encoding {
                        Encoding::Text => expected_text,
                        _ => expected_quoted,
                    };
                    assert_eq!(raw.get(), expected, "{encoding:?}");
                }
                _ => panic!("unexpected tree contents for {encoding:?}"),
            }
        }
    }

    #[test]
    fn a_text_is_recognized_by_a_start_that_may_end_inside_a_character() {
        for head in ["a: 1", "\u{feff}a", "é"] {
            assert!(matches(head.as_bytes()), "{head}");
        }
        assert!(matches(b"a\xc3"));
        for head in [
            &b""[..],
            b" \n\t",
            b"\xef\xbb\xbf\n",
            b"a\0b",
            b"a\xffb",
            b"\xc3",
        ] {
            assert!(!matches(head), "{head:?}");
        }
    }

    #[test]
    fn a_full_room_takes_nothing_more() {
        let mut room = Room::new();
        assert_eq!(room.value("a".into()), Some("a".into()));
        assert!(!room.take(MAX_TREE_BYTES));
        assert!(room.cut);
        assert_eq!(room.value(1.into()), None);
    }

    #[test]
    fn exact_integers_require_decimal_syntax() {
        for text in [
            "", "-", "+1", "01", "-01", "1_000", "0x10", "1.0", "1e2", "1 ", "١",
        ] {
            assert!(Node::exact_integer(text.into()).is_none(), "{text:?}");
        }
    }

    #[test]
    fn exact_integers_spend_only_the_bytes_they_write() {
        let digits = format!("-{}", "1234567890".repeat(40));
        let node = Node::exact_integer(digits.clone()).unwrap();
        assert_eq!(node.legacy(), digits);
        assert_eq!(node.len(Encoding::Legacy), digits.len() + 2);
        let quoted = format!(r#""{digits}""#);
        for (encoding, expected) in [(Encoding::Text, &digits), (Encoding::Raw, &quoted)] {
            assert_eq!(node.len(encoding), expected.len());
            let mut writer = Writer::new(encoding);
            writer.room.left = expected.len();
            assert!(writer.write(&node, 0));
            assert_eq!(writer.room.left, 0);
            assert_eq!(&writer.text, expected);

            let mut writer = Writer::new(encoding);
            writer.room.left = expected.len() - 1;
            assert!(!writer.write(&node, 0));
            assert!(writer.room.cut);
            assert!(writer.text.is_empty());
        }
    }

    #[test]
    fn integers_past_the_exact_range_are_left_to_the_caller() {
        assert_eq!(integer(1 << 53), Some((1_i64 << 53).into()));
        assert_eq!(integer(-(1 << 53)), Some((-(1_i64 << 53)).into()));
        assert_eq!(integer((1 << 53) + 1), None);
        assert_eq!(integer(i128::MIN), None);
    }
}
