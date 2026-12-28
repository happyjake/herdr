//! The XML form.

use std::borrow::Cow;

use quick_xml::escape::resolve_xml_entity;
use quick_xml::events::Event;
use quick_xml::name::QName;
use quick_xml::Reader;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::super::{tree, xml};
use super::{too_deep, Container, Malformed, Node, Room};

/// How deep elements may nest in a document whose tree was cut at its depth.
/// The parser holds every open element's name.
const MAX_NESTING: usize = 512;

/// The document as UTF-8 without its byte order mark. UTF-16 always has one.
fn utf8(bytes: &[u8]) -> Cow<'_, [u8]> {
    let decode = |bytes: &[u8], unit: fn([u8; 2]) -> u16| {
        let units = bytes.chunks_exact(2).map(|pair| unit([pair[0], pair[1]]));
        let text: String = char::decode_utf16(units)
            .map(|ch| ch.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
        Cow::Owned(text.into_bytes())
    };
    match bytes {
        [0xff, 0xfe, rest @ ..] => decode(rest, u16::from_le_bytes),
        [0xfe, 0xff, rest @ ..] => decode(rest, u16::from_be_bytes),
        [0xef, 0xbb, 0xbf, rest @ ..] => Cow::Borrowed(rest),
        _ => Cow::Borrowed(bytes),
    }
}

/// Whether the document's type or its first element is a property list.
pub(super) fn matches(head: &[u8]) -> bool {
    let head = utf8(head);
    !xml::declares_other_encoding(&head) && xml::has_root(&head, b"plist")
}

pub(super) fn read(bytes: &[u8], room: &mut Room) -> Result<Option<Node>, Malformed> {
    let bytes = utf8(bytes);
    let text = std::str::from_utf8(&bytes).map_err(|error| {
        let prefix = std::str::from_utf8(&bytes[..error.valid_up_to()]).unwrap_or_default();
        tree::location(prefix, prefix.len(), "expected UTF-8 text")
    })?;
    if xml::declares_other_encoding(&bytes) {
        return Err(tree::location(text, 0, "expected a Unicode encoding"));
    }
    let mut reader = Reader::from_str(text);
    reader.config_mut().expand_empty_elements = true;
    let mut document = Document {
        reader,
        room,
        text,
        at: 0,
    };
    if document.open()? != Some("plist") {
        return Err(document.malformed("expected a property list root element"));
    }
    let first = document
        .open()?
        .ok_or_else(|| document.malformed("expected a property list value"))?;
    let value = document.value(first, 0)?;
    if !document.room.full {
        if document.open()?.is_some() {
            return Err(document.malformed("expected only one property list value"));
        }
        document.end()?;
    }
    Ok(value)
}

struct Document<'a, 'r> {
    reader: Reader<&'a [u8]>,
    room: &'r mut Room,
    text: &'a str,
    at: usize,
}

impl<'a> Document<'a, '_> {
    fn event(&mut self) -> Result<Event<'a>, Malformed> {
        self.at = self.reader.buffer_position() as usize;
        xml::event(&mut self.reader, self.text)
    }

    fn malformed(&self, reason: &'static str) -> Malformed {
        tree::location(self.text, self.at, reason)
    }

    /// The next element's name, or `None` at the end of the one around it.
    fn open(&mut self) -> Result<Option<&'a str>, Malformed> {
        loop {
            return match self.event()? {
                Event::Start(element) => Ok(Some(self.name(element.name())?)),
                Event::End(_) => Ok(None),
                event if is_between(&event) => continue,
                Event::Text(text) => Err(xml::stray_text(
                    self.text,
                    self.at,
                    &text,
                    "expected an element or a closing tag",
                )),
                _ => Err(self.malformed("expected an element or a closing tag")),
            };
        }
    }

    /// The document's end, with no element left.
    fn end(&mut self) -> Result<(), Malformed> {
        loop {
            return match self.event()? {
                Event::Eof => Ok(()),
                event if is_between(&event) => continue,
                Event::Text(text) => Err(xml::stray_text(
                    self.text,
                    self.at,
                    &text,
                    "expected the end of the document",
                )),
                _ => Err(self.malformed("expected the end of the document")),
            };
        }
    }

    /// One of the names a property list has.
    fn name(&self, name: QName) -> Result<&'static str, Malformed> {
        [
            "plist", "dict", "key", "array", "string", "integer", "real", "true", "false", "date",
            "data",
        ]
        .into_iter()
        .find(|known| *known == name.as_ref())
        .ok_or_else(|| self.malformed("unknown property list element"))
    }

    /// The value whose element was just opened, up to its end. `None` when
    /// there was no room for it.
    fn value(&mut self, name: &str, depth: usize) -> Result<Option<Node>, Malformed> {
        let dictionary = match name {
            "dict" => true,
            "array" => false,
            _ => return self.scalar(name),
        };
        match self.room.container(depth) {
            Container::Open => {}
            Container::NoRoom => return Ok(None),
            Container::TooDeep => {
                self.skip(depth)?;
                return Ok(too_deep(self.room));
            }
        }
        let mut entries = Vec::new();
        let mut items = Vec::new();
        while !self.room.full {
            let Some(mut name) = self.open()? else { break };
            if !self
                .room
                .next_item(!entries.is_empty() || !items.is_empty())
            {
                break;
            }
            let key = if dictionary {
                if name != "key" {
                    return Err(self.malformed("expected a dictionary key"));
                }
                let key = self.text()?;
                if !self.room.key(&key) {
                    break;
                }
                name = self
                    .open()?
                    .ok_or_else(|| self.malformed("expected a value after the dictionary key"))?;
                Some(key)
            } else {
                None
            };
            let Some(value) = self.value(name, depth + 1)? else {
                break;
            };
            match key {
                Some(key) => entries.push((key, value)),
                None => items.push(value),
            }
        }
        Ok(Some(if dictionary {
            Node::Object(entries)
        } else {
            Node::Array(items)
        }))
    }

    /// Pass the element just opened, `depth` containers down, up to its end.
    fn skip(&mut self, depth: usize) -> Result<(), Malformed> {
        let mut nested = depth + 1;
        while nested > depth {
            match self.event()? {
                Event::Start(_) if nested == MAX_NESTING => {
                    return Err(self.malformed("property list elements nest too deeply"))
                }
                Event::Start(_) => nested += 1,
                Event::End(_) => nested -= 1,
                Event::Eof => return Err(self.malformed("expected a closing tag")),
                _ => {}
            }
        }
        Ok(())
    }

    fn scalar(&mut self, name: &str) -> Result<Option<Node>, Malformed> {
        let at = self.at;
        let text = self.text()?;
        let bad = |reason| tree::location(self.text, at, reason);
        Ok(match name {
            "string" => self.room.text(text),
            "integer" => {
                let spelling = text.trim();
                let value =
                    integer(spelling).map_err(|_| bad("expected a property list integer"))?;
                self.room.integer(value, spelling)
            }
            "real" => {
                let spelling = text.trim();
                let value = spelling
                    .parse()
                    .map_err(|_| bad("expected a real number"))?;
                self.room.real(value, spelling)
            }
            "true" | "false" if text.trim().is_empty() => {
                self.room.value(Node::Scalar((name == "true").into()))
            }
            "true" | "false" => return Err(bad("a boolean element must be empty")),
            "date" => {
                let date = OffsetDateTime::parse(text.trim(), &Rfc3339)
                    .map_err(|_| bad("expected a date and time with a time zone"))?;
                self.room.date(date.unix_timestamp())
            }
            "data" => self.room.data(decoded_len(&text)),
            _ => return Err(bad("expected a property list value")),
        })
    }

    /// The text up to the end of the element just opened.
    fn text(&mut self) -> Result<String, Malformed> {
        let mut text = String::new();
        loop {
            match self.event()? {
                Event::Text(part) => text.push_str(&part.xml10_content()),
                Event::CData(part) => text.push_str(&part.xml10_content()),
                Event::GeneralRef(name) => match name
                    .resolve_char_ref()
                    .map_err(|_| self.malformed("expected a valid character reference"))?
                {
                    Some(ch) => text.push(ch),
                    None => text.push_str(
                        resolve_xml_entity(&name)
                            .ok_or_else(|| self.malformed("the entity is not declared"))?,
                    ),
                },
                Event::Comment(_) | Event::PI(_) => {}
                Event::End(_) => return Ok(text),
                _ => return Err(self.malformed("expected text or a closing tag")),
            }
        }
    }
}

/// What may stand between elements.
fn is_between(event: &Event) -> bool {
    match event {
        Event::Text(text) => text.trim_ascii().is_empty(),
        Event::Comment(_) | Event::Decl(_) | Event::PI(_) | Event::DocType(_) => true,
        _ => false,
    }
}

/// Decimal or hexadecimal, in the 64 bits a property list has with or without
/// a sign.
fn integer(text: &str) -> Result<i128, Malformed> {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let hexadecimal = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"));
    let (digits, radix) = hexadecimal.map_or((digits, 10), |digits| (digits, 16));
    // The number parser would take a second sign.
    if digits.starts_with(['+', '-']) {
        return Err(Malformed);
    }
    let number = i128::from(u64::from_str_radix(digits, radix).map_err(|_| Malformed)?);
    let number = if negative { -number } else { number };
    if number < i64::MIN.into() {
        return Err(Malformed);
    }
    Ok(number)
}

/// How many bytes base64 text stands for. White space and strange characters
/// count for nothing, as in the system's own reader.
fn decoded_len(text: &str) -> usize {
    let digit = |ch: &char| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '/' | '=');
    let digits = text.chars().filter(digit).count();
    let padding = text
        .chars()
        .rev()
        .filter(digit)
        .take_while(|ch| *ch == '=')
        .count();
    (digits / 4 * 3).saturating_sub(padding)
}
