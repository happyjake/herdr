//! YAML files as one tree, by the core schema of YAML 1.2.
//!
//! A tag of the file's own is an object with the tag as its one key. An alias
//! is a copy of what its anchor names, so aliases alone can make a small file
//! endless; they are paid for before they are copied. So is what is kept for an
//! alias to copy.

use std::borrow::Cow;
use std::collections::HashMap;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use granit_parser::{ErrorKind, Event, Parser, ScalarStyle, Tag};
use serde_json::{Map, Number, Value};

use super::tree::{self, Room};
use super::{Malformed, Source};
use crate::api::schema::FormatInfo;

/// The most JSON one document may keep for its aliases. Anchored nodes side by
/// side are never more than the tree itself, so only a file whose anchors lie
/// inside each other can pass this.
const MAX_KEPT_BYTES: usize = tree::MAX_TREE_BYTES;

pub(super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let text = tree::text(source)?;
    let text = tree::without_bom(&text);
    let mut tree = Tree {
        room: Room::new(),
        open: Vec::new(),
        anchors: HashMap::new(),
        kept: 0,
        copied: 0,
        documents: Vec::new(),
    };
    let mut documents = 0;
    let mut parser = Parser::new_from_str(text);
    while let Some(event) = parser.next_event() {
        let (event, _) = event.map_err(|error| {
            // The parser reads ahead, and stops at a depth past the tree's.
            if matches!(error.kind(), ErrorKind::RecursionLimitExceeded) {
                source.too_large()
            } else {
                Malformed
            }
        })?;
        documents += usize::from(matches!(event, Event::DocumentStart { .. }));
        tree.event(event, text.len()).map_err(|stop| match stop {
            Stop::Malformed => Malformed,
            Stop::TooLarge => source.too_large(),
        })?;
    }
    let Tree {
        room,
        documents: mut values,
        ..
    } = tree;
    let (title, value) = if documents > 1 {
        (format!("YAML, {documents} documents"), values.into())
    } else {
        ("YAML".into(), values.pop().unwrap_or_default())
    };
    tree::info(source, title, value, &room)
}

enum Stop {
    Malformed,
    TooLarge,
}

struct Tree {
    room: Room,
    /// The containers around the next node, the outermost first.
    open: Vec<Open>,
    /// Finished nodes that have an anchor, and their length as JSON.
    anchors: HashMap<usize, (Value, usize)>,
    /// The length of all of them.
    kept: usize,
    /// How much of the tree is copies.
    copied: usize,
    documents: Vec<Value>,
}

struct Open {
    container: Container,
    anchor: usize,
    tag: Option<String>,
    /// Nothing of a container without room is kept.
    kept: bool,
}

enum Container {
    Sequence(Vec<Value>),
    Mapping {
        entries: Map<String, Value>,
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
                    entries: Map::new(),
                    key: Key::Next,
                };
                self.start(container, anchor_id, tag)?;
            }
            Event::SequenceEnd { .. } | Event::MappingEnd { .. } => {
                let open = self.open.pop().ok_or(Stop::Malformed)?;
                let value = match open.container {
                    Container::Sequence(items) => items.into(),
                    Container::Mapping { entries, .. } => entries.into(),
                };
                let value = open.kept.then_some(value);
                self.finish(value, open.anchor, open.tag)?;
            }
            Event::Scalar {
                value: text,
                style,
                anchor_id,
                tag,
                ..
            } => {
                let own_tag = own_tag(tag.as_deref());
                let value = if self.at_key() && own_tag.is_none() {
                    // A key stays as it is written: `1.10` is no number here.
                    text.into_owned().into()
                } else {
                    scalar(text, style, tag.as_deref())
                };
                let value = if self.at_key() {
                    Some(value)
                } else {
                    self.room.value(value)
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
        self.open.push(Open {
            container,
            anchor,
            tag: own_tag(tag.as_deref()),
            kept: self.room.container(),
        });
        Ok(())
    }

    fn copy(&mut self, anchor: usize, file_len: usize) -> Result<Option<Value>, Stop> {
        // An alias inside the node it names has no end.
        if self.open.iter().any(|open| open.anchor == anchor) {
            return Err(Stop::TooLarge);
        }
        if self.room.cut {
            return Ok(None);
        }
        let (value, len) = self.anchors.get(&anchor).ok_or(Stop::Malformed)?;
        self.copied += len;
        if self.room.take(len + 1) {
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
        value: Option<Value>,
        anchor: usize,
        tag: Option<String>,
    ) -> Result<(), Stop> {
        let value = match tag {
            Some(tag) => value
                .filter(|_| self.room.container() && self.room.key(&tag))
                .map(|value| Value::Object(Map::from_iter([(tag, value)]))),
            None => value,
        };
        if let Some(value) = value.as_ref().filter(|_| anchor != 0) {
            let len = tree::encoded_len(value);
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
            Container::Mapping { entries, key } => {
                *key = match (std::mem::replace(key, Key::Next), value) {
                    (Key::Next, Some(value)) => {
                        let name = match value {
                            Value::String(text) => text,
                            value => value.to_string(),
                        };
                        if entries.contains_key(&name) {
                            return Err(Stop::Malformed);
                        }
                        if self.room.key(&name) {
                            Key::Read(name)
                        } else {
                            Key::Dropped
                        }
                    }
                    (Key::Next, None) => Key::Dropped,
                    (Key::Read(name), Some(value)) => {
                        entries.insert(name, value);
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

fn scalar(text: Cow<str>, style: ScalarStyle, tag: Option<&Tag>) -> Value {
    let core = match tag.and_then(meaning) {
        Some(Meaning::Yaml(name)) => Some(name),
        _ => None,
    };
    let value = match (core, tag, style) {
        (Some("binary"), ..) => data(&text),
        (Some("null" | "bool" | "int" | "float"), ..) | (None, None, ScalarStyle::Plain { .. }) => {
            plain(&text)
        }
        _ => None,
    };
    value.unwrap_or_else(|| text.into_owned().into())
}

fn data(text: &str) -> Option<Value> {
    let packed: String = text.split_ascii_whitespace().collect();
    let bytes = STANDARD.decode(packed).ok()?;
    Some(format!("<data, {} bytes>", bytes.len()).into())
}

/// What a scalar without quotes says, or none when it is text or a number that
/// JSON cannot hold: that one stays as it is written.
fn plain(text: &str) -> Option<Value> {
    match text {
        "" | "~" | "null" | "Null" | "NULL" => return Some(Value::Null),
        "true" | "True" | "TRUE" => return Some(true.into()),
        "false" | "False" | "FALSE" => return Some(false.into()),
        _ => {}
    }
    let digits = |text: &str, radix| {
        text.chars()
            .all(|ch| ch.is_digit(radix))
            .then(|| i128::from_str_radix(text, radix).ok())
            .flatten()
            .and_then(tree::integer)
    };
    if let Some(hex) = text.strip_prefix("0x") {
        return digits(hex, 16);
    }
    if let Some(octal) = text.strip_prefix("0o") {
        return digits(octal, 8);
    }
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
    if unsigned.bytes().all(|byte| byte.is_ascii_digit()) {
        return text.parse().ok().and_then(tree::integer);
    }
    // Rust also reads words such as `inf`, which YAML spells otherwise.
    if !unsigned.starts_with(|ch: char| ch.is_ascii_digit() || ch == '.')
        || !unsigned
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'))
    {
        return None;
    }
    Number::from_f64(text.parse().ok()?).map(Value::Number)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
            assert_eq!(plain(text), Some(value), "{text}");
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
            assert_eq!(plain(text), None, "{text}");
        }
    }
}
