//! XML files as one tree.
//!
//! An element is an object: an attribute is a key that starts with `@`, its
//! text is `#text`, and a child element is a key of its own name. Neither mark
//! can start an XML name. Children that share a name are a list under it, and
//! so are the pieces of a text that children interrupt. An element with text
//! alone is that text, and an empty one is null. The space around a text goes,
//! and so do comments and processing instructions.

use std::collections::HashMap;

use quick_xml::errors::{IllFormedError, SyntaxError};
use quick_xml::escape::resolve_xml_entity;
use quick_xml::events::attributes::AttrError;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Error, Reader, XmlVersion};

use super::tree::{self, Node};
use super::{Malformed, Source};
use crate::api::schema::FormatInfo;

const TEXT: &str = "#text";
const VERSION: XmlVersion = XmlVersion::Implicit1_0;
const SPACE: [char; 4] = [' ', '\t', '\r', '\n'];

pub(super) fn stray_text(document: &str, at: usize, text: &str, reason: &'static str) -> Malformed {
    let whitespace = text.len() - text.trim_start_matches(SPACE).len();
    tree::location(document, at + whitespace, reason)
}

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

/// Get an event while the parser still knows where it stopped. Some error
/// variants carry element or attribute names, so use only their kind.
pub(super) fn event<'a>(
    reader: &mut Reader<&'a [u8]>,
    document: &str,
) -> Result<Event<'a>, Malformed> {
    reader.read_event().map_err(|error| {
        let reason = match error {
            Error::IllFormed(IllFormedError::MismatchedEndTag { .. }) => {
                "the closing tag must match the opening tag"
            }
            Error::IllFormed(IllFormedError::UnmatchedEndTag(_)) => {
                "a closing tag needs a matching opening tag"
            }
            Error::IllFormed(IllFormedError::UnclosedReference) => {
                "expected a semicolon after the reference"
            }
            Error::Syntax(SyntaxError::UnclosedTag) => "expected the end of the tag",
            Error::Syntax(
                SyntaxError::UnclosedSingleQuotedAttributeValue
                | SyntaxError::UnclosedDoubleQuotedAttributeValue,
            ) => "expected a closing quote for the attribute",
            Error::Syntax(SyntaxError::UnclosedComment) => "expected the end of the comment",
            Error::Syntax(SyntaxError::UnclosedCData) => "expected the end of the CDATA section",
            _ => "expected valid XML markup",
        };
        tree::location(document, reader.error_position() as usize, reason)
    })
}

pub(super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let text = tree::text(source)?;
    let text = tree::without_bom(&text);
    if declares_other_encoding(text.as_bytes()) {
        return Err(tree::location(text, 0, "expected a Unicode encoding"));
    }
    let mut reader = Reader::from_str(text);
    let mut open: Vec<Element> = Vec::new();
    let mut root = None;
    let mut doctype = false;
    loop {
        let at = reader.buffer_position() as usize;
        let malformed = |reason| tree::location(text, at, reason);
        match event(&mut reader, text)? {
            Event::Start(_) | Event::Empty(_) if open.is_empty() && root.is_some() => {
                return Err(malformed("expected only one root element"));
            }
            Event::Start(tag) => {
                if open.len() == tree::MAX_DEPTH {
                    return Err(source.too_large());
                }
                if let Some(parent) = open.last_mut() {
                    parent.end_text();
                }
                open.push(Element::new(&tag, doctype, text, at)?);
            }
            Event::Empty(tag) => {
                let element = Element::new(&tag, doctype, text, at)?;
                if let Some(parent) = open.last_mut() {
                    parent.end_text();
                }
                element.close(&mut open, &mut root);
            }
            Event::End(_) => {
                let mut element = open
                    .pop()
                    .ok_or_else(|| malformed("a closing tag needs a matching opening tag"))?;
                element.end_text();
                element.close(&mut open, &mut root);
            }
            Event::Text(content) => match open.last_mut() {
                Some(element) => element.text.push_str(&content.xml_content(VERSION)),
                None if content.trim_matches(SPACE).is_empty() => {}
                None => {
                    return Err(stray_text(
                        text,
                        at,
                        &content,
                        "text must be inside the root element",
                    ))
                }
            },
            Event::CData(text) => {
                let element = open
                    .last_mut()
                    .ok_or_else(|| malformed("cdata must be inside the root element"))?;
                element.text.push_str(&text.xml_content(VERSION));
            }
            Event::GeneralRef(name) => {
                let text = &mut open
                    .last_mut()
                    .ok_or_else(|| malformed("a reference must be inside the root element"))?
                    .text;
                if let Some(ch) = name
                    .resolve_char_ref()
                    .map_err(|_| malformed("expected a valid character reference"))?
                {
                    text.push(ch);
                } else if let Some(entity) = resolve_xml_entity(&name) {
                    text.push_str(entity);
                } else if doctype {
                    // The document's own entities stay as they are written.
                    text.push('&');
                    text.push_str(&name);
                    text.push(';');
                } else {
                    return Err(malformed("the entity is not declared"));
                }
            }
            Event::DocType(_) => doctype = true,
            Event::Decl(_) | Event::Comment(_) | Event::PI(_) => {}
            Event::Eof => {
                if !open.is_empty() {
                    return Err(malformed("expected a closing tag"));
                }
                break;
            }
        }
    }
    let (name, value) =
        root.ok_or_else(|| tree::location(text, text.len(), "expected a root element"))?;
    tree::info(
        source,
        "XML".into(),
        Node::Object(vec![(name, value)]),
        None,
    )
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
    entries: Vec<(String, Node)>,
    children: HashMap<String, usize>,
    /// The text since the last child, and the pieces read before it.
    text: String,
    pieces: Vec<Node>,
    text_at: Option<usize>,
}

impl Element {
    fn new(tag: &BytesStart, doctype: bool, text: &str, at: usize) -> Result<Self, Malformed> {
        let name = tag.name().as_ref().to_owned();
        if name.is_empty() {
            return Err(tree::location(text, at, "expected an element name"));
        }
        let mut entries = Vec::new();
        for attribute in tag.attributes() {
            let mut attribute = attribute.map_err(|error| {
                let (offset, reason) = match error {
                    AttrError::ExpectedName(offset) => (offset, "expected an attribute name"),
                    AttrError::ExpectedEq(offset) => {
                        (offset, "expected an equals sign after the attribute name")
                    }
                    AttrError::ExpectedValue(offset) | AttrError::UnquotedValue(offset) => {
                        (offset, "expected a quoted attribute value")
                    }
                    AttrError::ExpectedQuote(offset, _) => {
                        (offset, "expected a closing quote for the attribute")
                    }
                    AttrError::Duplicated(offset, _) => {
                        (offset, "this attribute is already defined")
                    }
                };
                // The attribute iterator counts from just after the opening `<`.
                tree::location(text, at + 1 + offset, reason)
            })?;
            if doctype {
                attribute.value = own_entities_as_text(&attribute.value).into();
            }
            let value = attribute
                .normalized_value(VERSION)
                .map_err(|_| tree::location(text, at, "expected a valid attribute value"))?;
            let key = format!("@{}", attribute.key.as_ref());
            entries.push((key, Node::string(value.into_owned())));
        }
        Ok(Self {
            name,
            entries,
            children: HashMap::new(),
            text: String::new(),
            pieces: Vec::new(),
            text_at: None,
        })
    }

    fn end_text(&mut self) {
        let text = std::mem::take(&mut self.text);
        let text = text.trim_matches(SPACE);
        if !text.is_empty() {
            self.text_at.get_or_insert(self.entries.len());
            self.pieces.push(Node::string(text));
        }
    }

    fn close(self, open: &mut [Element], root: &mut Option<(String, Node)>) {
        let Self {
            name,
            mut entries,
            mut pieces,
            text_at,
            ..
        } = self;
        let value = if entries.is_empty() && pieces.len() <= 1 {
            pieces.pop().unwrap_or_default()
        } else {
            if let Some(at) = text_at {
                let text = if pieces.len() == 1 {
                    pieces.pop().unwrap_or_default()
                } else {
                    Node::Array(pieces)
                };
                entries.insert(at, (TEXT.into(), text));
            }
            Node::Object(entries)
        };
        let Some(parent) = open.last_mut() else {
            *root = Some((name, value));
            return;
        };
        if let Some(&at) = parent.children.get(&name) {
            let child = &mut parent.entries[at].1;
            // An element is never a list itself.
            if let Node::Array(items) = child {
                items.push(value);
            } else {
                let first = std::mem::take(child);
                *child = Node::Array(vec![first, value]);
            }
        } else {
            parent.children.insert(name.clone(), parent.entries.len());
            parent.entries.push((name, value));
        }
    }
}
