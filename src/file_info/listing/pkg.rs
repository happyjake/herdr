//! An installer package of the Mac: a `xar` archive, whose compressed table of
//! contents in XML names its parts.
//!
//! What a package installs is one of those parts, a compressed `cpio` archive
//! named `Payload`. Its files are listed in a folder of that name, and so are
//! the install scripts in `Scripts`. A part that does not read as one stays
//! the file it is.

use std::cell::Cell;
use std::io::{BufRead, BufReader, Read};

use base64::Engine as _;
use quick_xml::escape::resolve_xml_entity;
use quick_xml::events::Event;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::packed::{ended, payload, Part};
use super::{
    Entry, File, Parsed, Sink, Stop, Tree, Under, MAX_FOLDERS, MAX_PATH_BYTES, NODE_BYTES,
    TREE_BYTES,
};

const START: u64 = 28;
/// The largest table of contents, unpacked. It names parts, not files.
const MAX_TABLE: u64 = 16 * 1024 * 1024;
/// The most parts. The tree holds no more.
const MAX_PARTS: usize = TREE_BYTES / NODE_BYTES;
/// How deep elements may nest: each folder is one, and few surround them.
const MAX_NESTING: usize = MAX_FOLDERS + 16;

/// Whether a file starts as the archive a package is.
pub(crate) fn matches(head: &[u8]) -> bool {
    head.starts_with(b"xar!")
}

pub(super) fn walk(mut file: File, tree: &mut Tree) -> Parsed<bool> {
    let mut start = [0; START as usize];
    file.read_at(0, &mut start)?;
    let start_len = u64::from(u16::from_be_bytes([start[4], start[5]]));
    let number = |at: usize| {
        let mut number = [0; 8];
        number.copy_from_slice(&start[at..at + 8]);
        u64::from_be_bytes(number)
    };
    let (packed, size) = (number(8), number(16));
    if size > MAX_TABLE {
        return Err(Stop::Limit);
    }
    let heap = start_len.checked_add(packed).ok_or(Stop::Invalid)?;
    let short = Cell::new(false);
    let table = Part::new(&mut file, start_len, packed, &short)?;
    let table = flate2::read::ZlibDecoder::new(table).take(MAX_TABLE);
    let parts = parts(BufReader::new(table))?;

    let mut room = TREE_BYTES;
    let mut paths: Vec<(String, Vec<u8>)> = Vec::new();
    for part in &parts {
        if part.name.is_empty() {
            return Err(Stop::Invalid);
        }
        let mut stored = Vec::new();
        if let Some((_, folder)) = part.folder.and_then(|folder| paths.get(folder)) {
            stored.extend(folder);
            stored.push(b'/');
        }
        stored.extend(&part.name);
        let text = String::from_utf8_lossy(&stored).into_owned();
        // Parts with one path cost the tree nothing more, and are held here.
        room = room
            .checked_sub(text.len() + stored.len())
            .ok_or(Stop::Limit)?;
        tree.push(part.entry(&text, &stored, part.dir))?;
        paths.push((text, stored));
    }
    let mut cut = false;
    for (part, (text, stored)) in parts.iter().zip(&paths) {
        if part.dir || !matches!(part.name.as_slice(), b"Payload" | b"Scripts") {
            continue;
        }
        let at = heap.checked_add(part.at).ok_or(Stop::Invalid)?;
        let short = Cell::new(false);
        let mut folder = Under::new(tree, text, stored);
        let walked = Part::new(&mut file, at, part.len, &short).and_then(|content| {
            let content: Box<dyn Read> = if part.zlib {
                Box::new(flate2::read::ZlibDecoder::new(content))
            } else {
                Box::new(content)
            };
            cpio(payload(content)?, &mut folder)
        });
        match ended(walked, &short) {
            Ok(ended_early) => {
                cut |= ended_early;
                // It reads, so it is a folder even when it holds nothing.
                tree.push(part.entry(text, stored, true))?;
            }
            // The file ends before the part, or the part before its own end.
            Err(Stop::Eof) if short.get() || folder.pushed => cut = true,
            Err(Stop::Eof | Stop::Invalid) if !folder.pushed => {}
            Err(stop) => return Err(stop),
        }
    }
    Ok(cut)
}

/// A file or folder the table of contents names.
#[derive(Default)]
struct Named {
    /// The place of its folder in the table.
    folder: Option<usize>,
    name: Vec<u8>,
    dir: bool,
    /// Where its content is after the table, and how long it is there.
    at: u64,
    len: u64,
    size: u64,
    zlib: bool,
    modified_ms: Option<i128>,
}

impl Named {
    fn entry<'a>(&self, text: &'a str, stored: &'a [u8], dir: bool) -> Entry<'a> {
        Entry {
            name: text,
            stored,
            backslashes: false,
            dir,
            size: self.size,
            packed: Some(self.len),
            modified_ms: self.modified_ms,
        }
    }
}

/// The elements that are read.
#[derive(Clone, Copy, PartialEq)]
enum Element {
    File,
    Name { base64: bool },
    Type,
    Modified,
    Data,
    Offset,
    Length,
    Size,
    Other,
}

/// The parts in the table's order, so a folder comes before what it holds.
fn parts(table: impl BufRead) -> Parsed<Vec<Named>> {
    let mut reader = quick_xml::Reader::from_reader(table);
    reader.config_mut().expand_empty_elements = true;
    let mut parts: Vec<Named> = Vec::new();
    let mut open: Vec<Element> = Vec::new();
    // The files around the place that is read, by their places.
    let mut files: Vec<usize> = Vec::new();
    let mut text = String::new();
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        let event = reader.read_event_into(&mut buffer);
        match event.map_err(|_| Stop::Invalid)? {
            Event::Start(element) => {
                if open.len() == MAX_NESTING {
                    return Err(Stop::Limit);
                }
                let around = open.last().copied();
                let attribute = |name: &str, value: &str| {
                    let found = element.try_get_attribute(name).ok().flatten();
                    found.is_some_and(|found| found.value.as_ref() == value)
                };
                let name = element.name();
                let element = match (around, name.as_ref()) {
                    (_, "file") => {
                        if parts.len() == MAX_PARTS {
                            return Err(Stop::Limit);
                        }
                        let folder = files.last().copied();
                        files.push(parts.len());
                        parts.push(Named {
                            folder,
                            ..Named::default()
                        });
                        Element::File
                    }
                    (Some(Element::File), "name") => Element::Name {
                        base64: attribute("enctype", "base64"),
                    },
                    (Some(Element::File), "type") => Element::Type,
                    (Some(Element::File), "mtime") => Element::Modified,
                    (Some(Element::File), "data") => Element::Data,
                    (Some(Element::Data), "offset") => Element::Offset,
                    (Some(Element::Data), "length") => Element::Length,
                    (Some(Element::Data), "size") => Element::Size,
                    (Some(Element::Data), "encoding") => {
                        if let Some(part) = files.last().and_then(|&at| parts.get_mut(at)) {
                            // What the format calls gzip is zlib.
                            part.zlib = attribute("style", "application/x-gzip");
                        }
                        Element::Other
                    }
                    _ => Element::Other,
                };
                open.push(element);
                text.clear();
            }
            Event::End(_) => {
                let element = open.pop().ok_or(Stop::Invalid)?;
                if element == Element::File {
                    files.pop();
                } else if let Some(part) = files.last().and_then(|&at| parts.get_mut(at)) {
                    let number = || text.trim().parse().map_err(|_| Stop::Invalid);
                    match element {
                        Element::Name { base64: true } => {
                            part.name = base64::engine::general_purpose::STANDARD
                                .decode(text.trim())
                                .map_err(|_| Stop::Invalid)?;
                        }
                        Element::Name { base64: false } => part.name = text.as_bytes().to_vec(),
                        Element::Type => part.dir = text.trim() == "directory",
                        Element::Modified => {
                            part.modified_ms = OffsetDateTime::parse(text.trim(), &Rfc3339)
                                .ok()
                                .map(|time| time.unix_timestamp_nanos() / 1_000_000);
                        }
                        Element::Offset => part.at = number()?,
                        Element::Length => part.len = number()?,
                        Element::Size => part.size = number()?,
                        Element::File | Element::Data | Element::Other => {}
                    }
                }
                text.clear();
            }
            Event::Text(part) => text.push_str(&part.xml10_content()),
            Event::CData(part) => text.push_str(&part.xml10_content()),
            Event::GeneralRef(name) => match name.resolve_char_ref().map_err(|_| Stop::Invalid)? {
                Some(ch) => text.push(ch),
                None => text.push_str(resolve_xml_entity(&name).ok_or(Stop::Invalid)?),
            },
            Event::Eof if open.is_empty() => return Ok(parts),
            Event::Eof => return Err(Stop::Invalid),
            Event::Empty(_)
            | Event::Decl(_)
            | Event::PI(_)
            | Event::DocType(_)
            | Event::Comment(_) => {}
        }
    }
}

/// Hand over every entry of a payload: a `cpio` archive with its numbers in
/// octal text.
fn cpio(mut content: impl Read, sink: &mut impl Sink) -> Parsed<bool> {
    loop {
        let mut header = [0; 76];
        content.read_exact(&mut header)?;
        if header[..6] != *b"070707" {
            return Err(Stop::Invalid);
        }
        let number = |from: usize, to: usize| {
            let digits = std::str::from_utf8(&header[from..to]).ok();
            digits
                .and_then(|digits| u64::from_str_radix(digits, 8).ok())
                .ok_or(Stop::Invalid)
        };
        let (mode, modified) = (number(18, 24)?, number(48, 59)?);
        let (name_len, size) = (number(59, 65)?, number(65, 76)?);
        // Its last byte is a zero.
        if name_len > MAX_PATH_BYTES as u64 + 1 {
            return Err(Stop::Limit);
        }
        let mut name = vec![0; name_len as usize];
        content.read_exact(&mut name)?;
        let name = name.strip_suffix(b"\0").ok_or(Stop::Invalid)?;
        if name == b"TRAILER!!!" {
            return Ok(false);
        }
        if name.is_empty() {
            return Err(Stop::Invalid);
        }
        sink.push(Entry {
            name: &String::from_utf8_lossy(name),
            stored: name,
            backslashes: false,
            dir: mode & 0o170_000 == 0o040_000,
            size,
            packed: None,
            modified_ms: Some(i128::from(modified) * 1000),
        })?;
        let skipped = std::io::copy(&mut (&mut content).take(size), &mut std::io::sink())?;
        if skipped != size {
            return Err(Stop::Eof);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write as _};

    use super::super::{within, Source};
    use super::*;

    #[test]
    fn a_table_names_a_bounded_number_of_parts() {
        let count = |count: usize| {
            let table = "<x>".to_owned() + &"<file/>".repeat(count) + "</x>";
            parts(table.as_bytes()).map(|parts| parts.len())
        };
        assert_eq!(count(MAX_PARTS), Ok(MAX_PARTS));
        assert_eq!(count(MAX_PARTS + 1), Err(Stop::Limit));
    }

    #[test]
    fn parts_of_one_path_are_held_within_a_bound() {
        let list = |count: usize| {
            let folder = "a".repeat(4000);
            let table = format!("<file><name>{folder}</name>")
                + &"<file><name>b</name></file>".repeat(count)
                + "</file>";
            let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), Default::default());
            encoder.write_all(table.as_bytes()).unwrap();
            let packed = encoder.finish().unwrap();
            let mut bytes = b"xar!\0\x1c\0\x01".to_vec();
            bytes.extend((packed.len() as u64).to_be_bytes());
            bytes.extend((table.len() as u64).to_be_bytes());
            bytes.extend([0; 4]);
            bytes.extend(packed);
            let source = Source::new(Cursor::new(bytes)).unwrap();
            walk(within(source, u64::MAX), &mut Tree::new(TREE_BYTES))
        };
        // Each path takes 4,002 bytes, twice.
        let fit = TREE_BYTES / 8004 - 1;
        assert_eq!(list(fit), Ok(false));
        assert_eq!(list(fit + 1), Err(Stop::Limit));
    }

    #[test]
    fn a_table_names_its_files_and_not_what_belongs_to_them() {
        let table = "<?xml version=\"1.0\"?><xar><toc><checksum><size>20</size></checksum>\
            <file id=\"1\"><name>a &amp; b&#46;pkg</name><type>directory</type>\
            <file id=\"2\"><ea id=\"0\"><name>note</name><size>9</size></ea>\
            <data><size>7</size><offset>20</offset><length>5</length>\
            <encoding style=\"application/x-gzip\"/></data>\
            <name enctype=\"base64\">/2E=</name><type>file</type>\
            <mtime>1970-01-01T00:00:02Z</mtime></file></file>\
            <file><name>last</name></file></toc></xar>";
        let parts = parts(table.as_bytes()).unwrap();
        let [folder, file, last] = &parts[..] else {
            panic!("{}", parts.len());
        };
        assert_eq!(
            (folder.name.as_slice(), folder.dir),
            (&b"a & b.pkg"[..], true)
        );
        assert_eq!((file.name.as_slice(), file.dir), (&b"\xffa"[..], false));
        assert_eq!((file.at, file.len, file.size, file.zlib), (20, 5, 7, true));
        assert_eq!((file.folder, file.modified_ms), (Some(0), Some(2000)));
        assert_eq!((last.folder, last.zlib), (None, false));
    }
}
