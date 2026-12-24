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

/// Property lists and SVG pictures are XML that has a reading of its own.
const OTHER_ROOTS: [&str; 2] = ["plist", "svg"];

pub(super) fn matches(head: &[u8]) -> bool {
    if !tree::matches(head) {
        return false;
    }
    let head = String::from_utf8_lossy(head);
    let mut reader = Reader::from_str(tree::without_bom(&head));
    loop {
        match reader.read_event() {
            Ok(Event::Start(root) | Event::Empty(root)) => {
                return !OTHER_ROOTS.contains(&root.name().as_ref());
            }
            // A root past the head is any other root.
            Ok(Event::Eof) | Err(_) => return true,
            Ok(_) => {}
        }
    }
}

pub(super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let text = tree::text(source)?;
    let mut reader = Reader::from_str(tree::without_bom(&text));
    let mut open: Vec<Element> = Vec::new();
    let mut root = None;
    let mut doctype = false;
    loop {
        match reader.read_event().map_err(|_| Malformed)? {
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
                if let Some(ch) = name.resolve_char_ref().map_err(|_| Malformed)? {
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
            let attribute = attribute.map_err(|_| Malformed)?;
            let value = match attribute.normalized_value(VERSION) {
                Ok(value) => value,
                Err(_) if doctype => attribute.value.clone(),
                Err(_) => return Err(Malformed),
            };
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
