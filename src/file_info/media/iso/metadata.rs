use super::super::{Media, MAX_TAGS};
use super::atom::{tag_word, u16_at, u32_at, MAX_BOXES};
use super::{Atom, Reader};

const MAX_TEXT: u64 = 4096;
const MAX_KEYS: u32 = 256;

pub(super) fn read(reader: &mut Reader<'_>, atom: Atom, media: &mut Media) {
    match &atom.tag {
        b"udta" => {
            for child in reader.children(atom, 0).atoms {
                reader.enter(child);
                if &child.tag == b"meta" {
                    meta(reader, child, media);
                } else if let Some(label) = old_label(child) {
                    for value in legacy(reader, child) {
                        add(media, label, value);
                    }
                }
                reader.leave();
            }
        }
        b"meta" => meta(reader, atom, media),
        _ => {}
    }
}

fn meta(reader: &mut Reader<'_>, atom: Atom, media: &mut Media) {
    let Some(head) = reader.bytes(atom, 0, 4) else {
        return;
    };
    // QuickTime also defined meta without the FullBox version and flags.
    let skip = if u32_at(&head, 0).is_some_and(|word| word < 8) {
        4
    } else {
        0
    };
    let children = reader.children(atom, skip).atoms;
    let keys = children
        .iter()
        .find(|child| &child.tag == b"keys")
        .and_then(|&keys| key_names(reader, keys))
        .unwrap_or_default();
    for child in children {
        reader.enter(child);
        if &child.tag == b"ilst" {
            items(reader, child, media, &keys);
        }
        if &child.tag == b"keys" {
            reader.outline.fact("keys", keys.len() as u64);
        }
        reader.leave();
    }
}

fn key_names(reader: &mut Reader<'_>, atom: Atom) -> Option<Vec<String>> {
    let head = reader.bytes(atom, 0, 8)?;
    let count = u32_at(&head, 4)?;
    let mut at = 8;
    let mut keys = Vec::new();
    for _ in 0..count.min(MAX_KEYS) {
        let head = reader.bytes(atom, at, 8)?;
        let size = u64::from(u32_at(&head, 0)?);
        let len = size.checked_sub(8)?;
        if at.checked_add(size)? > atom.len() {
            return None;
        }
        let key = if head.get(4..8) == Some(b"mdta") && len <= MAX_TEXT {
            super::super::super::display(&reader.bytes(atom, at + 8, len)?)
        } else {
            String::new()
        };
        keys.push(key);
        at += size;
    }
    Some(keys)
}

fn items(reader: &mut Reader<'_>, atom: Atom, media: &mut Media, keys: &[String]) {
    for item in reader.children(atom, 0).atoms {
        let index = u32::from_be_bytes(item.tag);
        let key = index
            .checked_sub(1)
            .and_then(|index| keys.get(index as usize))
            .filter(|key| !key.is_empty());
        let name = if let Some(key) = key {
            key.clone()
        } else {
            tag_word(&item.tag)
        };
        reader.outline.enter(&name, item.start, item.size);
        let label = old_label(item).or_else(|| key.map(|key| key_label(key)));
        for data in reader.boxes(item.body, item.end, MAX_BOXES).atoms {
            reader.enter(data);
            if let Some(label) = label.filter(|&label| {
                &data.tag == b"data" && (label == "Encoder" || media.tags.len() < MAX_TAGS)
            }) {
                if let Some(value) = value(reader, data, &item.tag) {
                    add(media, label, value);
                }
            }
            reader.leave();
        }
        reader.leave();
    }
}

fn value(reader: &mut Reader<'_>, data: Atom, tag: &[u8; 4]) -> Option<String> {
    let bytes = reader.prefix(data, 8 + MAX_TEXT)?;
    let body = bytes.get(8..)?;
    match u32_at(&bytes, 0)? {
        0 if matches!(tag, b"trkn" | b"disk") => {
            let number = u16_at(body, 2)?;
            let total = u16_at(body, 4)?;
            match (number, total) {
                (0, _) => None,
                (_, 0) => Some(number.to_string()),
                _ => Some(format!("{number}/{total}")),
            }
        }
        1 => text(body),
        2 => {
            let mut units = body
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&unit| u16::from_be_bytes(unit));
            let mut value = String::new();
            for ch in char::decode_utf16(&mut units) {
                value.push(ch.ok()?);
            }
            text(value.as_bytes())
        }
        _ => None,
    }
}

fn legacy(reader: &mut Reader<'_>, atom: Atom) -> Vec<String> {
    let Some(bytes) = reader.prefix(atom, MAX_TEXT) else {
        return Vec::new();
    };
    let mut left = bytes.as_slice();
    let mut values = Vec::new();
    while values.len() < MAX_TAGS {
        let Some(len) = u16_at(left, 0).filter(|&len| len != 0) else {
            break;
        };
        let Some((value, rest)) = left
            .get(4..)
            .and_then(|text| text.split_at_checked(usize::from(len)))
        else {
            break;
        };
        if let Some(value) = text(value) {
            values.push(value);
        }
        left = rest;
    }
    values
}

fn text(bytes: &[u8]) -> Option<String> {
    let value = std::str::from_utf8(bytes).ok()?.trim_matches('\0').trim();
    (!value.is_empty()).then(|| super::super::super::display(value.as_bytes()))
}

fn add(media: &mut Media, label: &str, value: String) {
    if label == "Encoder" {
        if media.writer.is_none() {
            media.writer = Some(value);
        }
    } else if media.tags.len() < MAX_TAGS {
        media.tags.push((label.into(), value));
    }
}

fn old_label(atom: Atom) -> Option<&'static str> {
    match &atom.tag {
        b"\xa9nam" => Some("Title"),
        b"\xa9ART" | b"\xa9aut" => Some("Artist"),
        b"aART" => Some("Album artist"),
        b"\xa9alb" => Some("Album"),
        b"trkn" => Some("Track"),
        b"disk" => Some("Disc"),
        b"\xa9cmt" | b"\xa9inf" => Some("Comment"),
        b"\xa9day" => Some("Date"),
        b"\xa9gen" => Some("Genre"),
        b"\xa9wrt" | b"\xa9com" => Some("Composer"),
        b"\xa9cpy" | b"cprt" => Some("Copyright"),
        b"\xa9des" | b"desc" | b"ldes" => Some("Description"),
        b"\xa9lyr" => Some("Lyrics"),
        b"\xa9too" | b"\xa9enc" | b"\xa9swr" => Some("Encoder"),
        _ => None,
    }
}

fn key_label(key: &str) -> &str {
    match key.strip_prefix("com.apple.quicktime.").unwrap_or(key) {
        "title" | "displayname" => "Title",
        "artist" | "author" => "Artist",
        "album_artist" => "Album artist",
        "album" => "Album",
        "comment" => "Comment",
        "date" | "creationdate" => "Date",
        "genre" => "Genre",
        "composer" => "Composer",
        "copyright" => "Copyright",
        "description" => "Description",
        "encoder" | "software" => "Encoder",
        _ => key,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::file_info::Source;

    #[test]
    fn binary_track_and_disc_numbers_keep_their_totals() {
        let mut bytes = Vec::new();
        for (tag, number, total) in [(b"trkn", 3, 10), (b"disk", 1, 2)] {
            bytes.extend(32_u32.to_be_bytes());
            bytes.extend(tag);
            bytes.extend(24_u32.to_be_bytes());
            bytes.extend(b"data");
            bytes.extend([0; 10]);
            bytes.extend([0, number, 0, total, 0, 0]);
        }
        let mut source = Source::new(Cursor::new(bytes)).unwrap();
        let size = source.size;
        let mut reader = Reader::new(&mut source);
        let mut media = Media::default();
        let ilst = Atom {
            tag: *b"ilst",
            start: 0,
            body: 0,
            end: size,
            size,
        };
        items(&mut reader, ilst, &mut media, &[]);
        assert_eq!(
            media.tags,
            [
                ("Track".into(), "3/10".into()),
                ("Disc".into(), "1/2".into())
            ]
        );
    }
}
