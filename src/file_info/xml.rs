//! XML files as one tree.
//!
//! An element is an object: an attribute is a key that starts with `@`, its
//! text is `#text`, and a child element is a key of its own name. Neither mark
//! can start an XML name. Children that share a name are a list under it, and
//! so are the pieces of a text that children interrupt. An element with text
//! alone is that text, and an empty one is null. The space around a text goes,
//! and so do comments and processing instructions.

use quick_xml::escape::resolve_xml_entity;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use serde_json::{map::Entry, Map, Value};

use super::tree::{self, Room};
use super::{Malformed, Source};
use crate::api::schema::FormatInfo;

const TEXT: &str = "#text";
const VERSION: XmlVersion = XmlVersion::Implicit1_0;
const SPACE: [char; 4] = [' ', '\t', '\r', '\n'];

/// The parser runs in the helper alone, so this looks at the bytes by itself.
/// Property lists come first in the table, and an SVG is a picture.
pub(super) fn matches(head: &[u8]) -> bool {
    let document = head.strip_prefix(b"\xef\xbb\xbf").unwrap_or(head);
    tree::matches(head) && !declares_other_encoding(document) && !has_root(document, b"svg")
}

/// Whether a document's declaration names an encoding other than Unicode's own
/// two. Text in one of those is not told right, so no reader takes it.
pub(super) fn declares_other_encoding(document: &[u8]) -> bool {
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

/// Whether the document's type or its first element has this name. A document
/// whose start is cut off before either has none.
pub(super) fn has_root(document: &[u8], name: &[u8]) -> bool {
    let is_named = |rest: &[u8]| {
        rest.strip_prefix(name)
            .and_then(<[u8]>::first)
            .is_some_and(|after| after.is_ascii_whitespace() || matches!(after, b'>' | b'/' | b'['))
    };
    let mut rest = document;
    loop {
        rest = rest.trim_ascii_start();
        let next = if let Some(instruction) = rest.strip_prefix(b"<?") {
            after(instruction, b"?>")
        } else if let Some(comment) = rest.strip_prefix(b"<!--") {
            after(comment, b"-->")
        } else if let Some(doctype) = rest.strip_prefix(b"<!DOCTYPE") {
            if is_named(doctype.trim_ascii_start()) {
                return true;
            }
            after_doctype(doctype)
        } else {
            return rest.strip_prefix(b"<").is_some_and(is_named);
        };
        let Some(next) = next else {
            return false;
        };
        rest = next;
    }
}

fn after<'a>(text: &'a [u8], end: &[u8]) -> Option<&'a [u8]> {
    let at = text.windows(end.len()).position(|part| part == end)?;
    Some(&text[at + end.len()..])
}

/// What follows a document's type. Its end sign may also stand in a quoted
/// text, in a comment, and in the declarations between its brackets.
fn after_doctype(mut text: &[u8]) -> Option<&[u8]> {
    let mut declarations = false;
    while let [byte, rest @ ..] = text {
        text = match byte {
            b'<' if rest.starts_with(b"!--") => after(&rest[3..], b"-->")?,
            b'"' | b'\'' => after(rest, &[*byte])?,
            b'>' if !declarations => return Some(rest),
            _ => {
                declarations = (declarations || *byte == b'[') && *byte != b']';
                rest
            }
        };
    }
    None
}

pub(super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let text = tree::text(source)?;
    let text = tree::without_bom(&text);
    if declares_other_encoding(text.as_bytes()) {
        return Err(Malformed);
    }
    let mut reader = Reader::from_str(text);
    let mut open: Vec<Element> = Vec::new();
    let mut root = None;
    let mut doctype = false;
    loop {
        match reader.read_event()? {
            Event::Start(tag) => {
                if open.is_empty() && root.is_some() {
                    return Err(Malformed);
                }
                if open.len() == tree::MAX_DEPTH {
                    return Err(source.too_large());
                }
                if let Some(parent) = open.last_mut() {
                    parent.end_text();
                }
                open.push(Element::new(&tag, doctype)?);
            }
            Event::Empty(tag) => {
                if open.is_empty() && root.is_some() {
                    return Err(Malformed);
                }
                let element = Element::new(&tag, doctype)?;
                if let Some(parent) = open.last_mut() {
                    parent.end_text();
                }
                element.close(&mut open, &mut root);
            }
            Event::End(_) => {
                let mut element = open.pop().ok_or(Malformed)?;
                element.end_text();
                element.close(&mut open, &mut root);
            }
            Event::Text(text) => match open.last_mut() {
                Some(element) => element.text.push_str(&text.xml_content(VERSION)),
                None if text.trim_matches(SPACE).is_empty() => {}
                None => return Err(Malformed),
            },
            Event::CData(text) => {
                let element = open.last_mut().ok_or(Malformed)?;
                element.text.push_str(&text.xml_content(VERSION));
            }
            Event::GeneralRef(name) => {
                let text = &mut open.last_mut().ok_or(Malformed)?.text;
                if let Some(ch) = name.resolve_char_ref()? {
                    text.push(ch);
                } else if let Some(entity) = resolve_xml_entity(&name) {
                    text.push_str(entity);
                } else if doctype {
                    // The document's own entities stay as they are written.
                    text.push('&');
                    text.push_str(&name);
                    text.push(';');
                } else {
                    return Err(Malformed);
                }
            }
            Event::DocType(_) => doctype = true,
            Event::Decl(_) | Event::Comment(_) | Event::PI(_) => {}
            Event::Eof => break,
        }
    }
    let (name, value) = root.filter(|_| open.is_empty()).ok_or(Malformed)?;
    let mut room = Room::new();
    let value = Value::Object(Map::from_iter([(name, value)]));
    let value = room.cut(value).unwrap_or_default();
    tree::info(source, "XML".into(), value, &room)
}

/// An attribute's value in which the document's own entities stay as they are
/// written, as they do in the text of an element.
fn own_entities_as_text(value: &str) -> String {
    let mut pieces = value.split('&');
    let mut text = pieces.next().unwrap_or_default().to_owned();
    for piece in pieces {
        let own = piece
            .split_once(';')
            .is_some_and(|(name, _)| !name.starts_with('#') && resolve_xml_entity(name).is_none());
        text.push_str(if own { "&amp;" } else { "&" });
        text.push_str(piece);
    }
    text
}

struct Element {
    name: String,
    /// Attributes and children.
    entries: Map<String, Value>,
    /// The text since the last child.
    text: String,
    pieces: Vec<Value>,
}

impl Element {
    fn new(tag: &BytesStart, doctype: bool) -> Result<Self, Malformed> {
        let name = tag.name().as_ref().to_owned();
        if name.is_empty() {
            return Err(Malformed);
        }
        let mut entries = Map::new();
        for attribute in tag.attributes() {
            let mut attribute = attribute.map_err(|_| Malformed)?;
            if doctype {
                attribute.value = own_entities_as_text(&attribute.value).into();
            }
            let value = attribute.normalized_value(VERSION)?;
            let key = format!("@{}", attribute.key.as_ref());
            entries.insert(key, value.into_owned().into());
        }
        Ok(Self {
            name,
            entries,
            text: String::new(),
            pieces: Vec::new(),
        })
    }

    fn end_text(&mut self) {
        let text = std::mem::take(&mut self.text);
        let text = text.trim_matches(SPACE);
        if !text.is_empty() {
            self.pieces.push(text.into());
        }
    }

    fn close(self, open: &mut [Element], root: &mut Option<(String, Value)>) {
        let Self {
            name,
            mut entries,
            mut pieces,
            ..
        } = self;
        let text = match pieces.len() {
            0 => None,
            1 => pieces.pop(),
            _ => Some(pieces.into()),
        };
        let value = match text {
            text if entries.is_empty() && !matches!(text, Some(Value::Array(_))) => {
                text.unwrap_or_default()
            }
            Some(text) => {
                entries.insert(TEXT.into(), text);
                entries.into()
            }
            None => entries.into(),
        };
        let Some(parent) = open.last_mut() else {
            *root = Some((name, value));
            return;
        };
        match parent.entries.entry(name) {
            Entry::Vacant(entry) => {
                entry.insert(value);
            }
            Entry::Occupied(mut entry) => {
                // An element is never a list itself.
                if let Value::Array(items) = entry.get_mut() {
                    items.push(value);
                } else {
                    let first = entry.get_mut().take();
                    entry.insert(vec![first, value].into());
                }
            }
        }
    }
}
