//! What the readers of text formats share: the file as text, and a tree of
//! JSON that stays within an info.

use serde_json::Value;

use super::{Malformed, Source, MAX_INFO_BYTES, MAX_PARSED_BYTES};
use crate::api::schema::{FormatInfo, InfoPart};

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
    let text = String::from_utf8(bytes).map_err(|_| Malformed)?;
    if text.contains('\0') {
        return Err(Malformed);
    }
    Ok(text)
}

pub(super) fn without_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

/// The info of a file that is one tree.
pub(super) fn info(
    source: &mut Source,
    title: String,
    value: Value,
    room: &Room,
) -> Result<FormatInfo, Malformed> {
    if depth(&value) > MAX_DEPTH {
        return Err(source.too_large());
    }
    Ok(FormatInfo {
        format: String::new(),
        title,
        parts: vec![InfoPart::Tree {
            title: None,
            value,
            cut: room.cut,
        }],
        pages: Default::default(),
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
/// Once something does not fit nothing more does. A YAML tree is paid for as the
/// file goes and so ends at one place in it. TOML and XML trees are paid for
/// when they are whole, with each object's keys in name order, and so lose the
/// names that sort last.
pub(super) struct Room {
    left: usize,
    pub(super) cut: bool,
}

impl Room {
    pub(super) fn new() -> Self {
        Self {
            left: MAX_TREE_BYTES,
            cut: false,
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

    /// The brackets of an array or an object, and the comma after it.
    pub(super) fn container(&mut self) -> bool {
        self.take("[],".len())
    }

    /// An object's key and its colon.
    pub(super) fn key(&mut self, key: &str) -> bool {
        self.take(encoded_len(&key.into()) + 1)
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

pub(super) fn encoded_len(value: &Value) -> usize {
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
mod tests {
    use super::*;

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
    fn integers_past_the_exact_range_are_left_to_the_caller() {
        assert_eq!(integer(1 << 53), Some((1_i64 << 53).into()));
        assert_eq!(integer(-(1 << 53)), Some((-(1_i64 << 53)).into()));
        assert_eq!(integer((1 << 53) + 1), None);
        assert_eq!(integer(i128::MIN), None);
    }
}
