//! Property lists, binary and XML, as one tree.

mod binary;
mod xml;

use serde_json::{Number, Value};
use time::OffsetDateTime;

use super::tree::{self, Encoding, Node, MAX_DEPTH, MAX_TREE_BYTES};
use super::{Malformed, Source, MAX_READ_BYTES};
use crate::api::schema::FormatInfo;

/// Property lists count time from the start of 2001.
const EPOCH: i64 = 978_307_200;

pub(super) fn matches(head: &[u8]) -> bool {
    head.starts_with(binary::MAGIC) || xml::matches(head)
}

pub(super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    // The whole file is held, so the largest one is what a run may read.
    if source.size > source.left {
        source.overdrawn = true;
        return Err(Malformed);
    }
    let mut bytes = Vec::with_capacity(source.size as usize);
    while (bytes.len() as u64) < source.size {
        let at = bytes.len() as u64;
        bytes.extend(source.bytes(at, (source.size - at).min(MAX_READ_BYTES))?);
    }
    let title = if bytes.starts_with(binary::MAGIC) {
        "Binary property list"
    } else {
        "XML property list"
    };
    let (node, cut) = parse(&bytes, MAX_TREE_BYTES, source.tree_encoding)?;
    tree::info(source, title.into(), node, Some(cut))
}

/// A property list as legacy JSON. Dates are ISO text, data is `<data, N bytes>`,
/// and large integers are strings.
#[derive(Debug, PartialEq)]
pub(super) struct Tree {
    pub(super) value: Value,
    /// Something was left out: the tree reached its limit, or nests too deep.
    pub(super) cut: bool,
}

/// Read a whole property list, binary or XML, into at most `limit` bytes of JSON.
pub(super) fn tree(bytes: &[u8], limit: usize) -> Result<Tree, Malformed> {
    // A location in embedded metadata is not a location in the outer file.
    let (node, cut) = parse(bytes, limit, Encoding::Legacy).map_err(|_| Malformed)?;
    Ok(Tree {
        value: node.legacy(),
        cut,
    })
}

fn parse(bytes: &[u8], limit: usize, encoding: Encoding) -> Result<(Node, bool), Malformed> {
    let mut room = Room {
        left: limit,
        encoding,
        full: false,
        cut: false,
    };
    let value = if bytes.starts_with(binary::MAGIC) {
        binary::read(bytes, &mut room)?
    } else {
        xml::read(bytes, &mut room)?
    };
    Ok((value.unwrap_or_default(), room.cut))
}

/// What is left of a tree's limit. Each value is paid for before it is kept,
/// so a small file that repeats itself cannot grow into a large tree. Once the
/// room is full, reading stops with what is there.
struct Room {
    left: usize,
    encoding: Encoding,
    full: bool,
    cut: bool,
}

impl Room {
    fn take(&mut self, len: usize) -> bool {
        if self.full || len > self.left {
            self.full = true;
            self.cut = true;
            return false;
        }
        self.left -= len;
        true
    }

    fn next_item(&mut self, has_previous: bool) -> bool {
        self.take(self.encoding.leading_comma(has_previous))
    }

    fn value(&mut self, value: Node) -> Option<Node> {
        self.take(value.len(self.encoding) + self.encoding.trailing_comma())
            .then_some(value)
    }

    /// Text that does not fit ends where the room does.
    fn text(&mut self, text: String) -> Option<Node> {
        if self.full {
            return None;
        }
        let left = self.left;
        let comma = self.encoding.trailing_comma();
        if self.take(self.encoding.string_len(&text) + comma) {
            Some(Node::Clippable(text))
        } else {
            self.encoding
                .shorten(&text, left.saturating_sub(comma))
                .map(Node::Clippable)
        }
    }

    /// The start of an array or a dictionary, `depth` containers down.
    fn container(&mut self, depth: usize) -> Container {
        if depth >= MAX_DEPTH {
            self.cut = true;
            return Container::TooDeep;
        }
        if self.take(2 + self.encoding.trailing_comma()) {
            Container::Open
        } else {
            Container::NoRoom
        }
    }

    /// A dictionary's key and its colon.
    fn key(&mut self, key: &str) -> bool {
        self.take(self.encoding.string_len(key) + 1)
    }

    fn integer(&mut self, value: i128, spelling: &str) -> Option<Node> {
        self.value(self.encoding.integer(value, spelling))
    }

    /// A keyed archive's reference to an object, as the XML form spells it.
    fn reference(&mut self, id: i128, depth: usize) -> Option<Node> {
        const KEY: &str = "CF$UID";
        match self.container(depth) {
            Container::Open if self.key(KEY) => {}
            Container::TooDeep => return too_deep(self),
            Container::Open | Container::NoRoom => return None,
        }
        let id = self.integer(id, "")?;
        Some(Node::Object(vec![(KEY.to_owned(), id)]))
    }

    fn real(&mut self, value: f64, spelling: &str) -> Option<Node> {
        let number = Number::from_f64(value).map(|number| self.encoding.number(number, spelling));
        self.value(number.unwrap_or_else(|| {
            let name = if value.is_nan() {
                "NaN"
            } else if value > 0.0 {
                "Infinity"
            } else {
                "-Infinity"
            };
            Node::string(name)
        }))
    }

    fn date(&mut self, unix_seconds: i64) -> Option<Node> {
        let text = match OffsetDateTime::from_unix_timestamp(unix_seconds) {
            Ok(date) => format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
                date.year(),
                u8::from(date.month()),
                date.day(),
                date.hour(),
                date.minute(),
                date.second()
            ),
            // No calendar goes this far.
            Err(_) => format!(
                "<date, {} seconds from 2001>",
                unix_seconds.saturating_sub(EPOCH)
            ),
        };
        self.value(Node::string(text))
    }

    fn data(&mut self, len: usize) -> Option<Node> {
        self.value(Node::string(format!("<data, {len} bytes>")))
    }
}

enum Container {
    Open,
    NoRoom,
    TooDeep,
}

/// Stands for a container that nests too deep.
fn too_deep(room: &mut Room) -> Option<Node> {
    room.text("…".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        std::fs::read(folder.join("tests/fixtures/file-info/plist").join(name)).unwrap()
    }

    fn fixtures() -> [Vec<u8>; 5] {
        [
            "Info.plist",
            "Info-xml.plist",
            "Info-utf16.plist",
            "values",
            "values-xml",
        ]
        .map(fixture)
    }

    /// A binary list of `objects`, the first of them on top.
    fn binary(objects: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = binary::MAGIC.to_vec();
        let mut table = Vec::new();
        for object in objects {
            table.extend((bytes.len() as u32).to_be_bytes());
            bytes.extend(object);
        }
        let table_at = bytes.len() as u64;
        bytes.extend(table);
        bytes.extend([0, 0, 0, 0, 0, 0, 4, 1]);
        for number in [objects.len() as u64, 0, table_at] {
            bytes.extend(number.to_be_bytes());
        }
        bytes
    }

    fn xml(value: &str) -> Vec<u8> {
        format!("<plist>{value}</plist>").into_bytes()
    }

    fn encoded(value: &Value) -> usize {
        serde_json::to_vec(value).unwrap().len()
    }

    fn depth(value: &Value) -> usize {
        match value {
            Value::Array(items) => 1 + items.iter().map(depth).max().unwrap_or(0),
            Value::Object(entries) => 1 + entries.values().map(depth).max().unwrap_or(0),
            _ => 0,
        }
    }

    #[test]
    fn both_forms_are_recognized_by_their_bytes() {
        for bytes in fixtures() {
            assert!(matches(&bytes));
        }
        for text in [
            "<plist>",
            "<plist/>",
            "\u{feff}<?xml version=\"1.0\"?>\r\n<!-- a > b --><plist version=\"1.0\">",
            "<!DOCTYPE plist PUBLIC \"\"",
        ] {
            assert!(matches(text.as_bytes()), "{text}");
        }
        // An odd length, as the first bytes of a longer file may have.
        assert!(matches(b"\xfe\xff\0<\0p\0l\0i\0s\0t\0>\0"));
        for text in [
            "",
            "bplist",
            "bplist16",
            "plist",
            "{ a = b; }",
            "<plists>",
            "<dict/>",
            "<?xml version=\"1.0\"?><svg><plist/></svg>",
            "<!-- <plist> ",
            "<!DOCTYPE html>",
        ] {
            assert!(!matches(text.as_bytes()), "{text}");
        }
    }

    #[test]
    fn a_tree_stays_within_any_limit_and_says_when_it_was_cut() {
        for bytes in fixtures() {
            let whole = tree(&bytes, usize::MAX).unwrap();
            assert!(!whole.cut);
            let len = encoded(&whole.value);
            for limit in 4..len + 2 {
                let part = tree(&bytes, limit).unwrap();
                let part_len = encoded(&part.value);
                assert!(part_len <= limit, "{part_len} of {limit}");
                assert_eq!(part.cut, part.value != whole.value, "{limit}");
            }
            assert_eq!(tree(&bytes, len + 100), Ok(whole));
        }
    }

    #[test]
    fn text_that_does_not_fit_ends_with_a_sign() {
        let long = "é\"".repeat(100);
        let part = tree(&xml(&format!("<string>{long}</string>")), 30).unwrap();
        assert_eq!(part.value, format!("{}…", "é\"".repeat(6)));
        assert!(part.cut);
    }

    #[test]
    fn a_tree_nests_no_deeper_than_an_info_may() {
        let nested = |levels: usize| {
            let arrays: Vec<_> = (0..levels)
                .map(|level| match level + 1 {
                    next if next == levels => vec![0xa0],
                    next => vec![0xa1, next as u8],
                })
                .collect();
            [
                binary(&arrays),
                xml(&("<array>".repeat(levels) + &"</array>".repeat(levels))),
            ]
        };
        for bytes in nested(MAX_DEPTH) {
            let whole = tree(&bytes, MAX_TREE_BYTES).unwrap();
            assert_eq!((depth(&whole.value), whole.cut), (MAX_DEPTH, false));
        }
        for bytes in nested(MAX_DEPTH + 20) {
            let part = tree(&bytes, MAX_TREE_BYTES).unwrap();
            assert_eq!((depth(&part.value), part.cut), (MAX_DEPTH, true));
        }
        // The rest of the document is still read, and still has to be right.
        let deep = "<array>".repeat(70) + &"</array>".repeat(70);
        let part = tree(&xml(&format!("<array>{deep}<true/></array>")), 1000).unwrap();
        assert_eq!(part.value[1], true);
        let broken = xml(&format!("<array>{deep}<true></array>"));
        assert_eq!(tree(&broken, 1000), Err(Malformed));
    }

    #[test]
    fn a_document_that_nests_without_end_is_malformed() {
        let nested = |levels: usize| xml(&("<array>".repeat(levels) + &"</array>".repeat(levels)));
        let part = tree(&nested(512), MAX_TREE_BYTES).unwrap();
        assert_eq!((depth(&part.value), part.cut), (MAX_DEPTH, true));
        assert_eq!(tree(&nested(513), MAX_TREE_BYTES), Err(Malformed));
        // Elements side by side do not nest.
        let wide = "<array>".repeat(70) + &"<array></array>".repeat(600) + &"</array>".repeat(70);
        assert!(tree(&xml(&wide), MAX_TREE_BYTES).unwrap().cut);
    }

    #[test]
    fn a_document_in_another_encoding_is_not_read() {
        let document = |declaration: &str| {
            format!("<?xml {declaration}?>\n<plist><string>é</string></plist>").into_bytes()
        };
        for declaration in [
            "version=\"1.0\"",
            "version=\"1.0\" encoding=\"UTF-8\"",
            "version='1.0' encoding = 'utf-8' standalone='yes'",
            "version=\"1.0\" encoding=\"utf-16\"",
        ] {
            let bytes = document(declaration);
            assert!(matches(&bytes), "{declaration}");
            assert_eq!(tree(&bytes, 1000).unwrap().value, "é", "{declaration}");
        }
        for declaration in [
            "version=\"1.0\" encoding=\"ISO-8859-1\"",
            "version='1.0' encoding = 'windows-1252' standalone='yes'",
            "encoding=\"\"",
        ] {
            let bytes = document(declaration);
            assert!(!matches(&bytes), "{declaration}");
            assert_eq!(tree(&bytes, 1000), Err(Malformed), "{declaration}");
        }
        // Only the declaration names the document's encoding.
        assert!(matches(b"<?tool encoding=\"ISO-8859-1\"?><plist>"));
    }

    #[test]
    fn a_date_no_calendar_reaches_is_told_in_seconds() {
        let date = |seconds: f64| {
            let mut object = vec![0x33];
            object.extend(seconds.to_be_bytes());
            tree(&binary(&[object]), 1000).map(|tree| tree.value)
        };
        assert_eq!(date(-0.5), Ok("2000-12-31T23:59:59Z".into()));
        assert_eq!(
            date(1e12),
            Ok("<date, 1000000000000 seconds from 2001>".into())
        );
        assert_eq!(
            date(-1e300),
            Ok(format!("<date, {} seconds from 2001>", i64::MIN).into())
        );
        assert_eq!(date(f64::NAN), Err(Malformed));
    }

    #[test]
    fn a_small_file_that_repeats_itself_stays_small() {
        let mut objects: Vec<_> = (1..60)
            .map(|next| vec![0xa4, next, next, next, next])
            .collect();
        objects.push(vec![0x09]);
        let part = tree(&binary(&objects), MAX_TREE_BYTES).unwrap();
        assert!(part.cut);
        assert!(encoded(&part.value) <= MAX_TREE_BYTES);
    }

    #[test]
    fn damaged_files_end_in_an_answer() {
        for bytes in fixtures() {
            let binary = bytes.starts_with(binary::MAGIC);
            // Only the newline after an XML file's last tag can be missed.
            let missed = match bytes[..] {
                [0xff, 0xfe, ..] => 2,
                _ if binary => 0,
                _ => 1,
            };
            for len in 0..bytes.len() {
                let part = tree(&bytes[..len], MAX_TREE_BYTES);
                if len + missed < bytes.len() {
                    assert_eq!(part, Err(Malformed), "{len}");
                }
            }
            for at in 0..bytes.len() {
                for flip in [0x01, 0x10, 0x80, 0xff] {
                    let mut damaged = bytes.clone();
                    damaged[at] ^= flip;
                    let _ = tree(&damaged, MAX_TREE_BYTES);
                }
            }
        }
    }

    #[test]
    fn xml_large_integers_use_canonical_decimal() {
        let bytes = xml(concat!(
            "<array>",
            "<integer>+0009007199254740993</integer>",
            "<integer>-9007199254740993</integer>",
            "<integer>0X8000000000000000</integer>",
            "<integer>18446744073709551615</integer>",
            "</array>",
        ));
        tree::tests::assert_tree_encodings(
            read,
            &bytes,
            r#"[9007199254740993,-9007199254740993,9223372036854775808,18446744073709551615]"#,
            r#"["9007199254740993","-9007199254740993","9223372036854775808","18446744073709551615"]"#,
        );
    }

    #[test]
    fn binary_large_integers_keep_their_signed_and_unsigned_ranges() {
        let narrow = |value: i64| [&[0x13][..], &value.to_be_bytes()].concat();
        let wide = |value: i128| [&[0x14][..], &value.to_be_bytes()].concat();
        let bytes = binary(&[
            vec![0xa7, 1, 2, 3, 4, 5, 6, 7],
            narrow(9_007_199_254_740_993),
            narrow(-9_007_199_254_740_993),
            wide(i128::from(i64::MAX) + 1),
            wide(i128::from(u64::MAX)),
            wide(i128::from(u64::MAX) + 1),
            wide(i128::MIN),
            wide(i128::MAX),
        ]);
        tree::tests::assert_tree_encodings(
            read,
            &bytes,
            r#"[9007199254740993,-9007199254740993,9223372036854775808,18446744073709551615,18446744073709551616,-170141183460469231731687303715884105728,170141183460469231731687303715884105727]"#,
            r#"["9007199254740993","-9007199254740993","9223372036854775808","18446744073709551615","18446744073709551616","-170141183460469231731687303715884105728","170141183460469231731687303715884105727"]"#,
        );
    }

    #[test]
    fn xml_values_read_as_the_system_reads_them() {
        for (value, expected) in [
            ("<integer>0x1F</integer>", Value::from(31)),
            ("<integer>-0x10</integer>", (-16).into()),
            ("<integer>+5</integer>", 5.into()),
            ("<real>-infinity</real>", "-Infinity".into()),
            ("<data> aGVs\n bG8= </data>", "<data, 5 bytes>".into()),
            ("<data/>", "<data, 0 bytes>".into()),
            ("<string/>", "".into()),
            (
                "<string> a<![CDATA[<b>]]>&lt;&#65;&#x42;<!-- c --> </string>",
                " a<b><AB ".into(),
            ),
        ] {
            let read = tree(&xml(value), 1000).unwrap();
            assert_eq!(read.value, expected, "{value}");
        }
        for value in [
            "<integer>18446744073709551616</integer>",
            "<integer>-9223372036854775809</integer>",
            "<integer>--1</integer>",
            "<integer/>",
            "<real>one</real>",
            "<date>2024-01-02</date>",
            "<true>x</true>",
            "<array>words</array>",
            "<key>a</key>",
            "<plist/>",
            "<string><string/></string>",
        ] {
            assert_eq!(tree(&xml(value), 1000), Err(Malformed), "{value}");
        }
    }
}
