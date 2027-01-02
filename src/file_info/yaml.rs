//! YAML files as one tree, by the core schema of YAML 1.2.
//!
//! A tag of the file's own is an object with the tag as its one key. An alias
//! is a copy of what its anchor names, so aliases alone can make a small file
//! endless; they are paid for before they are copied. So is what is kept for an
//! alias to copy.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use granit_parser::{ErrorKind, Event, Parser, ScalarStyle, ScanError, Tag};
use serde_json::{Number, Value};

use super::tree::{self, Encoding, Node, Room};
use super::{Malformed, Source};
use crate::api::schema::FormatInfo;

/// The most JSON one document may keep for its aliases. Anchored nodes side by
/// side are never more than the tree itself, so only a file whose anchors lie
/// inside each other can pass this.
const MAX_KEPT_BYTES: usize = tree::MAX_TREE_BYTES;

pub(super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let text = tree::text(source)?;
    let text = tree::without_bom(&text);
    let (documents, node, cut) =
        parse(text, Room::with_encoding(source.tree_encoding)).map_err(|error| match error {
            ReadError::Malformed(error) => error,
            ReadError::TooLarge => source.too_large(),
        })?;
    let title = if documents > 1 {
        format!("YAML, {documents} documents")
    } else {
        "YAML".into()
    };
    tree::info(source, title, node, Some(cut))
}

enum ReadError {
    Malformed(Malformed),
    TooLarge,
}

fn parse(text: &str, room: Room) -> Result<(usize, Node, bool), ReadError> {
    let mut tree = Tree {
        room,
        open: Vec::new(),
        anchors: HashMap::new(),
        kept: 0,
        copied: 0,
        documents: Vec::new(),
    };
    let mut documents = 0;
    let mut parser = Parser::new_from_str(text);
    while let Some(event) = parser.next_event() {
        let (event, span) = event.map_err(|error| {
            // The parser reads ahead, and stops at a depth past the tree's.
            if matches!(error.kind(), ErrorKind::RecursionLimitExceeded) {
                ReadError::TooLarge
            } else {
                ReadError::Malformed(diagnostic(text, &error))
            }
        })?;
        if matches!(event, Event::DocumentStart { .. }) {
            documents += 1;
            if documents > 1 && tree.room.encoding != Encoding::Legacy {
                // A second document wraps the stream in an array.
                tree.room.take(if documents == 2 { 3 } else { 1 });
            }
        }
        tree.event(event, text.len()).map_err(|stop| match stop {
            Stop::Malformed(reason) => ReadError::Malformed(tree::diagnostic(
                span.start.line(),
                span.start.col() + 1,
                reason,
            )),
            Stop::TooLarge => ReadError::TooLarge,
        })?;
    }
    let Tree {
        room,
        documents: mut values,
        ..
    } = tree;
    let value = if documents > 1 {
        Node::Array(values)
    } else {
        values.pop().unwrap_or_default()
    };
    Ok((documents, value, room.cut))
}

fn diagnostic(text: &str, error: &ScanError) -> Malformed {
    let marker = error.marker();
    let reason = reason(error.kind());
    let plain = matches!(error.kind(), ErrorKind::TabInPlainScalar);
    if !plain
        && !matches!(
            error.kind(),
            ErrorKind::TabInBlockIndentation
                | ErrorKind::TabInIndentation
                | ErrorKind::TabAtBlockScalarStart
                | ErrorKind::TabNotAllowed
        )
    {
        return tree::diagnostic(marker.line(), marker.col() + 1, reason);
    }
    let Some(at) = marker.byte_offset().filter(|&at| text.is_char_boundary(at)) else {
        return Malformed;
    };
    if text.as_bytes().get(at) == Some(&b'\t') && !plain {
        return tree::location(text, at, reason);
    }
    let indent_tab = |line: &str| {
        let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
        (indent < line.trim_end_matches(['\n', '\r']).len())
            .then(|| line[..indent].find('\t'))
            .flatten()
    };
    if plain {
        // This error marks the scalar's beginning. Use a tab only when
        // there is one possible indentation line after that place.
        let mut lines = text[at..].split_inclusive(['\n', '\r']);
        let mut start = at + lines.next().map_or(0, str::len);
        let mut tabs = lines.filter_map(|line| {
            let tab = indent_tab(line).map(|tab| start + tab);
            start += line.len();
            tab
        });
        if let (Some(tab), None) = (tabs.next(), tabs.next()) {
            return tree::location(text, tab, reason);
        }
    } else {
        let start = text[..at].rfind(['\n', '\r']).map_or(0, |at| at + 1);
        let line = text[start..].split(['\n', '\r']).next().unwrap_or_default();
        if let Some(tab) = indent_tab(line) {
            return tree::location(text, start + tab, reason);
        }
    }
    Malformed
}

/// Parser diagnostics may contain arbitrary source text. Only classify them.
fn reason(kind: &ErrorKind) -> &'static str {
    match kind {
        ErrorKind::UnexpectedEofFlowSequence | ErrorKind::ExpectedFlowSequenceSeparator => {
            "expected a comma or a closing bracket in the sequence"
        }
        ErrorKind::UnexpectedEofFlowMapping | ErrorKind::ExpectedFlowMappingSeparator => {
            "expected a comma or a closing brace in the mapping"
        }
        ErrorKind::UnclosedFlowCollection { .. }
        | ErrorKind::MismatchedFlowCollectionEnd { .. } => {
            "expected the matching closing bracket or brace"
        }
        ErrorKind::UnknownAnchor => "an alias needs a preceding anchor",
        ErrorKind::UnclosedQuotedScalar => "expected a closing quote",
        ErrorKind::UnknownQuotedScalarEscape | ErrorKind::InvalidQuotedScalarHexEscape => {
            "invalid escape in a quoted value"
        }
        ErrorKind::InvalidIndentation | ErrorKind::InvalidBlockScalarIndent => {
            "invalid indentation"
        }
        ErrorKind::TabInBlockIndentation
        | ErrorKind::TabInIndentation
        | ErrorKind::TabInPlainScalar
        | ErrorKind::TabAtBlockScalarStart
        | ErrorKind::TabNotAllowed => "use spaces to indent a line",
        ErrorKind::SimpleKeyExpected => "expected a colon after the key",
        ErrorKind::ExpectedBlockMappingKey => "expected a mapping key",
        _ => "expected valid YAML syntax",
    }
}

enum Stop {
    Malformed(&'static str),
    TooLarge,
}

struct Tree {
    room: Room,
    /// The containers around the next node, the outermost first.
    open: Vec<Open>,
    /// Finished nodes that have an anchor, and their length as JSON.
    anchors: HashMap<usize, (Node, usize)>,
    /// The length of all of them.
    kept: usize,
    /// How much of the tree is copies.
    copied: usize,
    documents: Vec<Node>,
}

struct Open {
    container: Container,
    anchor: usize,
    tag: Option<String>,
    /// Nothing of a container without room is kept.
    kept: bool,
}

enum Container {
    Sequence(Vec<Node>),
    Mapping {
        entries: Vec<(String, Node)>,
        names: HashSet<String>,
        canonical_keys: HashSet<String>,
        key: Key,
    },
}

enum Key {
    Next,
    Read(String),
    /// There was no room for it, so its value goes too.
    Dropped,
}

impl Tree {
    fn event(&mut self, event: Event, file_len: usize) -> Result<(), Stop> {
        match event {
            Event::SequenceStart { anchor_id, tag, .. } => {
                self.start(Container::Sequence(Vec::new()), anchor_id, tag)?;
            }
            Event::MappingStart { anchor_id, tag, .. } => {
                let container = Container::Mapping {
                    entries: Vec::new(),
                    names: HashSet::new(),
                    canonical_keys: HashSet::new(),
                    key: Key::Next,
                };
                self.start(container, anchor_id, tag)?;
            }
            Event::SequenceEnd { .. } | Event::MappingEnd { .. } => {
                let open = self
                    .open
                    .pop()
                    .ok_or(Stop::Malformed("expected an open collection"))?;
                let value = match open.container {
                    Container::Sequence(items) => Node::Array(items),
                    Container::Mapping { entries, .. } => Node::Object(entries),
                };
                // A partial value may be shown, but cannot stand as a key.
                let value = (open.kept && !(self.at_key() && self.room.cut)).then_some(value);
                self.finish(value, open.anchor, open.tag)?;
            }
            Event::Scalar {
                value: text,
                style,
                anchor_id,
                tag,
                ..
            } => {
                let at_key = self.at_key();
                let own_tag = own_tag(tag.as_deref());
                let value = if at_key && own_tag.is_none() {
                    // A key stays as it is written: `1.10` is no number here.
                    Some(Node::string(text.into_owned()))
                } else if self.room.cut {
                    // Keep validating the YAML structure without building values
                    // that cannot appear in this reply.
                    None
                } else {
                    let value = scalar(text, style, tag.as_deref(), self.room.encoding);
                    (at_key
                        || self
                            .room
                            .take(value.len(self.room.encoding) + self.value_comma()))
                    .then_some(value)
                };
                self.finish(value, anchor_id, own_tag)?;
            }
            Event::Alias { anchor_id, .. } => {
                let value = self.copy(anchor_id, file_len)?;
                self.finish(value, 0, None)?;
            }
            // An anchor ends with its document.
            Event::DocumentStart { .. } => {
                self.anchors.clear();
                self.kept = 0;
            }
            // The ends of a document and of the stream.
            _ => {}
        }
        Ok(())
    }

    fn start(
        &mut self,
        container: Container,
        anchor: usize,
        tag: Option<Cow<Tag>>,
    ) -> Result<(), Stop> {
        if self.open.len() == tree::MAX_DEPTH {
            return Err(Stop::TooLarge);
        }
        let kept = self.room.take(self.sequence_comma()) && self.room.container();
        self.open.push(Open {
            container,
            anchor,
            tag: own_tag(tag.as_deref()),
            kept,
        });
        Ok(())
    }

    fn copy(&mut self, anchor: usize, file_len: usize) -> Result<Option<Node>, Stop> {
        // An alias inside the node it names has no end.
        if self.open.iter().any(|open| open.anchor == anchor) {
            return Err(Stop::TooLarge);
        }
        if self.room.cut {
            return Ok(None);
        }
        let (value, len) = self
            .anchors
            .get(&anchor)
            .ok_or(Stop::Malformed("an alias needs a preceding anchor"))?;
        self.copied += len;
        if self.room.take(len + self.value_comma()) {
            return Ok(Some(value.clone()));
        }
        // A long file is cut where the room ends. One that is mostly copies of
        // itself is refused: the whole of it may be beyond any reading.
        if self.copied > file_len {
            Err(Stop::TooLarge)
        } else {
            Ok(None)
        }
    }

    fn sequence_comma(&self) -> usize {
        self.room.encoding.leading_comma(matches!(
            self.open.last(),
            Some(Open { container: Container::Sequence(items), .. }) if !items.is_empty()
        ))
    }

    fn value_comma(&self) -> usize {
        self.room.encoding.trailing_comma() + self.sequence_comma()
    }

    fn at_key(&self) -> bool {
        matches!(
            self.open.last(),
            Some(Open {
                container: Container::Mapping { key: Key::Next, .. },
                ..
            })
        )
    }

    /// Put a finished node where it belongs. None is a node without room.
    fn finish(
        &mut self,
        value: Option<Node>,
        anchor: usize,
        tag: Option<String>,
    ) -> Result<(), Stop> {
        let value = match tag {
            Some(tag) => value
                .filter(|_| self.room.container() && self.room.key(&tag))
                .map(|value| Node::Object(vec![(tag, value)])),
            None => value,
        };
        if let Some(value) = value.as_ref().filter(|_| anchor != 0) {
            let len = value.len(self.room.encoding);
            self.kept += len;
            if self.kept > MAX_KEPT_BYTES {
                return Err(Stop::TooLarge);
            }
            self.anchors.insert(anchor, (value.clone(), len));
        }
        let Some(open) = self.open.last_mut() else {
            self.documents.extend(value);
            return Ok(());
        };
        match &mut open.container {
            Container::Sequence(items) => items.extend(value),
            Container::Mapping {
                entries,
                names,
                canonical_keys,
                key,
            } => {
                *key = match (std::mem::replace(key, Key::Next), value) {
                    (Key::Next, Some(value)) => {
                        let ordered = self.room.encoding != Encoding::Legacy;
                        let (name, canonical) = match value {
                            Node::Scalar(Value::String(text)) => (Some(text), None),
                            node if ordered => (
                                node.key_text(self.room.encoding),
                                Some(node.legacy().to_string()),
                            ),
                            node => (Some(node.legacy().to_string()), None),
                        };
                        let Some(name) = name else {
                            *key = Key::Dropped;
                            self.room.cut = true;
                            return Ok(());
                        };
                        if !names.insert(name.clone())
                            || (ordered
                                && !canonical_keys
                                    .insert(canonical.unwrap_or_else(|| name.clone())))
                        {
                            return Err(Stop::Malformed(
                                "a key appears more than once in the mapping",
                            ));
                        }
                        let comma = self.room.encoding.leading_comma(!entries.is_empty());
                        if self.room.take(comma) && self.room.key(&name) {
                            Key::Read(name)
                        } else {
                            Key::Dropped
                        }
                    }
                    (Key::Next, None) => Key::Dropped,
                    (Key::Read(name), Some(value)) => {
                        entries.push((name, value));
                        Key::Next
                    }
                    (Key::Read(_) | Key::Dropped, _) => Key::Next,
                };
            }
        }
        Ok(())
    }
}

/// The types of YAML's own tag repository. They say how to read a node, and the
/// tree shows it read.
const YAML_TYPES: [&str; 15] = [
    "binary",
    "bool",
    "float",
    "int",
    "map",
    "merge",
    "null",
    "omap",
    "pairs",
    "seq",
    "set",
    "str",
    "timestamp",
    "value",
    "yaml",
];

/// What a tag says, however it is written.
enum Meaning {
    Yaml(&'static str),
    /// The file's own, as `!name`, `!!name` or a whole URI.
    Own(String),
}

fn meaning(tag: &Tag) -> Option<Meaning> {
    let name = format!("{}{}", tag.handle(), tag.suffix());
    // A bare `!` only says that a scalar is text.
    if name == "!" {
        return None;
    }
    let Some(short) = name.strip_prefix("tag:yaml.org,2002:") else {
        return Some(Meaning::Own(name));
    };
    let known = YAML_TYPES.into_iter().find(|known| *known == short);
    Some(known.map_or_else(|| Meaning::Own(format!("!!{short}")), Meaning::Yaml))
}

/// A tag that is not one of YAML's own.
fn own_tag(tag: Option<&Tag>) -> Option<String> {
    match meaning(tag?)? {
        Meaning::Own(name) => Some(name),
        Meaning::Yaml(_) => None,
    }
}

fn scalar(text: Cow<str>, style: ScalarStyle, tag: Option<&Tag>, encoding: Encoding) -> Node {
    let core = match tag.and_then(meaning) {
        Some(Meaning::Yaml(name)) => Some(name),
        _ => None,
    };
    let value = match (core, tag, style) {
        (Some("binary"), ..) => data(&text).map(Node::Scalar),
        (Some("null" | "bool" | "int" | "float"), ..) | (None, None, ScalarStyle::Plain { .. }) => {
            plain(&text, encoding)
        }
        _ => None,
    };
    value.unwrap_or_else(|| Node::string(text.into_owned()))
}

fn data(text: &str) -> Option<Value> {
    let packed: String = text.split_ascii_whitespace().collect();
    let bytes = STANDARD.decode(packed).ok()?;
    Some(format!("<data, {} bytes>", bytes.len()).into())
}

/// What a scalar without quotes says, or none when it stays as written.
fn plain(text: &str, encoding: Encoding) -> Option<Node> {
    match text {
        "" | "~" | "null" | "Null" | "NULL" => return Some(Node::default()),
        "true" | "True" | "TRUE" => return Some(Node::Scalar(true.into())),
        "false" | "False" | "FALSE" => return Some(Node::Scalar(false.into())),
        _ => {}
    }
    let integer = |value| match encoding {
        Encoding::Text => Some(encoding.integer(value, text)),
        // YAML keeps oversized integers' original spelling in older replies.
        _ => match tree::integer(value) {
            Some(Value::Number(number)) => Some(encoding.number(number, text)),
            _ => None,
        },
    };
    let radix = text
        .strip_prefix("0x")
        .map(|digits| (digits, 16))
        .or_else(|| text.strip_prefix("0o").map(|digits| (digits, 8)));
    if let Some((digits, radix)) = radix {
        if digits.starts_with(['+', '-']) {
            return None;
        }
        return integer(i128::from_str_radix(digits, radix).ok()?);
    }
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
    if unsigned.bytes().all(|byte| byte.is_ascii_digit()) {
        if let Ok(value) = text.parse() {
            return integer(value);
        }
        if encoding == Encoding::Text {
            let sign = if text.starts_with('-') { "-" } else { "" };
            let digits = unsigned.trim_start_matches('0');
            return Node::exact_integer(format!("{sign}{digits}"));
        }
        return None;
    }
    // Rust also reads words such as `inf`, which YAML spells otherwise.
    if !unsigned.starts_with(|ch: char| ch.is_ascii_digit() || ch == '.')
        || !unsigned
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'))
    {
        return None;
    }
    Number::from_f64(text.parse().ok()?).map(|number| encoding.number(number, text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn large_integers_are_bare_decimal_in_ordered_trees() {
        let input = b"[+0009007199254740993, -9007199254740993, 0x8000000000000000, \
                      0o2000000000000000000000, 170141183460469231731687303715884105728, \
                      -000170141183460469231731687303715884105729, 9_007_199_254_740_993]";
        tree::tests::assert_tree_encodings(
            read,
            input,
            r#"[9007199254740993,-9007199254740993,9223372036854775808,18446744073709551616,170141183460469231731687303715884105728,-170141183460469231731687303715884105729,"9_007_199_254_740_993"]"#,
            r#"["+0009007199254740993","-9007199254740993","0x8000000000000000","0o2000000000000000000000","170141183460469231731687303715884105728","-000170141183460469231731687303715884105729","9_007_199_254_740_993"]"#,
        );
    }

    #[test]
    fn large_integer_alias_keys_follow_the_tree_encoding() {
        tree::tests::assert_tree_encodings(
            read,
            b"[&id +0009007199254740993, {*id : value}]",
            r#"[9007199254740993,{"9007199254740993":"value"}]"#,
            r#"["+0009007199254740993",{"+0009007199254740993":"value"}]"#,
        );
    }

    #[test]
    fn plain_scalars_follow_the_core_schema() {
        for (text, value) in [
            ("", json!(null)),
            ("~", json!(null)),
            ("True", json!(true)),
            ("-12", json!(-12)),
            ("+7", json!(7)),
            ("010", json!(10)),
            ("0x1F", json!(31)),
            ("0o17", json!(15)),
            ("1.50", json!(1.5)),
            (".5", json!(0.5)),
            ("-2e3", json!(-2000.0)),
        ] {
            assert_eq!(
                plain(text, Encoding::Legacy).map(|node| node.legacy()),
                Some(value),
                "{text}"
            );
        }
        for text in [
            "yes",
            "-",
            "+",
            ".",
            "1.2.3",
            "1_000",
            "12:30",
            "2026-01-02",
            "0x",
            "0xg",
            "-0x1",
            ".inf",
            "-.INF",
            ".nan",
            "inf",
            "nan",
            "1e400",
            "9007199254740993",
            "123456789012345678901234567890123456789012345",
        ] {
            assert!(plain(text, Encoding::Legacy).is_none(), "{text}");
        }
    }
}
