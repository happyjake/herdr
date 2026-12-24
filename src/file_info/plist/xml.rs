//! The XML form.

use std::borrow::Cow;

use quick_xml::escape::resolve_xml_entity;
use quick_xml::events::Event;
use quick_xml::name::QName;
use quick_xml::Reader;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::{too_deep, Container, Malformed, Map, Room, Value};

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

/// Whether the document's declaration names an encoding [`utf8`] does not read.
fn declares_other_encoding(document: &[u8]) -> bool {
    let Some(declaration) = document
        .trim_ascii_start()
        .strip_prefix(b"<?xml")
        .filter(|rest| rest.first().is_some_and(u8::is_ascii_whitespace))
    else {
        return false;
    };
    let mut parts = declaration.split(|byte| matches!(byte, b'"' | b'\''));
    // A name with its equals sign, then a value, up to the end of the declaration.
    while let (Some(name), Some(value)) = (parts.next(), parts.next()) {
        if name.contains(&b'>') {
            break;
        }
        let name = name.trim_ascii().strip_suffix(b"=").unwrap_or(name);
        if name.trim_ascii() == b"encoding" {
            return !(value.eq_ignore_ascii_case(b"utf-8")
                || value.eq_ignore_ascii_case(b"utf-16"));
        }
    }
    false
}

impl From<quick_xml::Error> for Malformed {
    fn from(_: quick_xml::Error) -> Self {
        Self
    }
}

/// Whether the document's type or its first element is a property list.
pub(super) fn matches(head: &[u8]) -> bool {
    let head = utf8(head);
    if declares_other_encoding(&head) {
        return false;
    }
    let mut rest = &*head;
    loop {
        rest = rest.trim_ascii_start();
        let end: &[u8] = if rest.starts_with(b"<?") {
            b"?>"
        } else if rest.starts_with(b"<!--") {
            b"-->"
        } else {
            break;
        };
        let Some(at) = rest.windows(end.len()).position(|part| part == end) else {
            return false;
        };
        rest = &rest[at + end.len()..];
    }
    let name = rest
        .strip_prefix(b"<!DOCTYPE")
        .map(<[u8]>::trim_ascii_start)
        .or_else(|| rest.strip_prefix(b"<"));
    name.and_then(|name| name.strip_prefix(b"plist"))
        .and_then(<[u8]>::first)
        .is_some_and(|after| after.is_ascii_whitespace() || matches!(after, b'>' | b'/' | b'['))
}

pub(super) fn read(bytes: &[u8], room: &mut Room) -> Result<Option<Value>, Malformed> {
    let bytes = utf8(bytes);
    if declares_other_encoding(&bytes) {
        return Err(Malformed);
    }
    let mut reader = Reader::from_str(std::str::from_utf8(&bytes).map_err(|_| Malformed)?);
    reader.config_mut().expand_empty_elements = true;
    let mut document = Document { reader, room };
    if document.open()? != Some("plist") {
        return Err(Malformed);
    }
    let first = document.open()?.ok_or(Malformed)?;
    let value = document.value(first, 0)?;
    // A tree that is full stopped in the middle of the document.
    if !document.room.full {
        if document.open()?.is_some() {
            return Err(Malformed);
        }
        document.end()?;
    }
    Ok(value)
}

struct Document<'a, 'r> {
    reader: Reader<&'a [u8]>,
    room: &'r mut Room,
}

impl<'a> Document<'a, '_> {
    /// The next element's name, or `None` at the end of the one around it.
    fn open(&mut self) -> Result<Option<&'a str>, Malformed> {
        loop {
            return match self.reader.read_event()? {
                Event::Start(element) => Ok(Some(self.name(element.name())?)),
                Event::End(_) => Ok(None),
                event if is_between(&event) => continue,
                _ => Err(Malformed),
            };
        }
    }

    /// The document's end, with no element left.
    fn end(&mut self) -> Result<(), Malformed> {
        loop {
            return match self.reader.read_event()? {
                Event::Eof => Ok(()),
                event if is_between(&event) => continue,
                _ => Err(Malformed),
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
        .ok_or(Malformed)
    }

    /// The value whose element was just opened, up to its end. `None` when
    /// there was no room for it.
    fn value(&mut self, name: &str, depth: usize) -> Result<Option<Value>, Malformed> {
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
        let mut entries = Map::new();
        let mut items = Vec::new();
        while let Some(mut name) = self.open()? {
            let key = if dictionary {
                if name != "key" {
                    return Err(Malformed);
                }
                let key = self.text()?;
                name = self.open()?.ok_or(Malformed)?;
                if !self.room.key(&key) {
                    break;
                }
                Some(key)
            } else {
                None
            };
            let Some(value) = self.value(name, depth + 1)? else {
                break;
            };
            match key {
                Some(key) => {
                    entries.insert(key, value);
                }
                None => items.push(value),
            }
            if self.room.full {
                break;
            }
        }
        Ok(Some(if dictionary {
            Value::Object(entries)
        } else {
            Value::Array(items)
        }))
    }

    /// Pass the element just opened, `depth` containers down, up to its end.
    fn skip(&mut self, depth: usize) -> Result<(), Malformed> {
        let mut nested = depth + 1;
        while nested > depth {
            match self.reader.read_event()? {
                Event::Start(_) if nested == MAX_NESTING => return Err(Malformed),
                Event::Start(_) => nested += 1,
                Event::End(_) => nested -= 1,
                Event::Eof => return Err(Malformed),
                _ => {}
            }
        }
        Ok(())
    }

    fn scalar(&mut self, name: &str) -> Result<Option<Value>, Malformed> {
        let text = self.text()?;
        Ok(match name {
            "string" => self.room.text(text),
            "integer" => self.room.integer(integer(text.trim())?),
            "real" => {
                let value = text.trim().parse().map_err(|_| Malformed)?;
                self.room.real(value)
            }
            "true" | "false" if text.trim().is_empty() => self.room.value((name == "true").into()),
            "date" => {
                let date = OffsetDateTime::parse(text.trim(), &Rfc3339).map_err(|_| Malformed)?;
                self.room.date(date.unix_timestamp())
            }
            "data" => self.room.data(decoded_len(&text)),
            _ => return Err(Malformed),
        })
    }

    /// The text up to the end of the element just opened.
    fn text(&mut self) -> Result<String, Malformed> {
        let mut text = String::new();
        loop {
            match self.reader.read_event()? {
                Event::Text(part) => text.push_str(&part.xml10_content()),
                Event::CData(part) => text.push_str(&part.xml10_content()),
                Event::GeneralRef(name) => match name.resolve_char_ref()? {
                    Some(ch) => text.push(ch),
                    None => text.push_str(resolve_xml_entity(&name).ok_or(Malformed)?),
                },
                Event::Comment(_) | Event::PI(_) => {}
                Event::End(_) => return Ok(text),
                _ => return Err(Malformed),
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
