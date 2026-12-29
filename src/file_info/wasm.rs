//! WebAssembly modules, and the components that wrap them.

use std::collections::BTreeMap;

use super::{display, Malformed, Names, Source, MAX_INFO_BYTES};
use crate::api::schema::{FormatInfo, InfoCell, InfoPage, InfoPart, InfoRow};

const MAGIC: &[u8] = b"\0asm";
const MODULE: [u8; 4] = [1, 0, 0, 0];
/// A component has a version of its own, and says it is one in the last half.
const COMPONENT: [u8; 4] = [0x0d, 0, 1, 0];
/// The longest a section's id and length get, and the length of a name.
const SECTION_HEAD: u64 = 6;
const NAME_LENGTH: u64 = 5;

pub(super) fn matches(head: &[u8]) -> bool {
    head.starts_with(MAGIC)
}

type Row = Vec<Option<InfoCell>>;

/// Rows on their way into a table, kept only as far as one info can carry
/// them and counted to the end, as [`Names`] does for a list.
#[derive(Default)]
struct Rows {
    kept: Vec<Row>,
    kept_bytes: usize,
    total: u64,
}

impl Rows {
    fn push(&mut self, row: Row) {
        // The least JSON the row takes, with its brackets, quotes and commas.
        let cells = row.iter().map(|cell| match cell {
            Some(InfoCell::Text(text)) => text.len() + 3,
            Some(InfoCell::Number(_)) | None => 2,
        });
        self.kept_bytes = self.kept_bytes.saturating_add(cells.sum::<usize>() + 2);
        if self.kept_bytes <= MAX_INFO_BYTES {
            self.kept.push(row);
        }
        self.total += 1;
    }

    fn into_table(self, columns: &[&str]) -> InfoPart {
        InfoPart::Table {
            title: None,
            columns: columns.iter().map(|&column| column.into()).collect(),
            total: (self.total > self.kept.len() as u64).then_some(self.total),
            rows: self.kept,
            cut: false,
        }
    }
}

#[derive(Default)]
struct Found {
    imports: Rows,
    exports: Rows,
    memories: Names,
    custom: Rows,
    /// The modules a component holds.
    modules: u64,
}

pub(super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let version = source.bytes(4, 4)?;
    let component = version == COMPONENT;
    if !component && version != MODULE {
        return Err(Malformed);
    }
    let mut found = Found::default();
    let mut at = 8;
    while at < source.size {
        let head = source.bytes(at, SECTION_HEAD.min(source.size - at))?;
        let mut rest = Bytes(&head);
        let id = rest.byte()?;
        let len = rest.number()?;
        let start = at + (head.len() - rest.0.len()) as u64;
        at = start.checked_add(len).ok_or(Malformed)?;
        if at > source.size {
            return Err(Malformed);
        }
        // Only what is shown is read: code and data can be very long.
        match (component, id) {
            (_, 0) => found.custom.push(custom(source, start, len)?),
            (false, 2) => section(source, start, len, |rest| found.import(rest))?,
            (false, 5) => section(source, start, len, |rest| {
                found.memories.push(memory(rest)?.as_bytes());
                Ok(())
            })?,
            (false, 7) => section(source, start, len, |rest| {
                let name = rest.name()?;
                let kind = core_kind(rest.byte()?)?;
                rest.number()?;
                found.exports.push(vec![text(name), text(kind)]);
                Ok(())
            })?,
            (false, 1..=13) | (true, 2..=9 | 12) => {}
            (true, 1) => found.modules += 1,
            (true, 10) => {
                component_section(source, start, len, &mut found.imports, |rest, tagged| {
                    let name = rest.extern_name()?;
                    let kind = extern_type(rest, tagged)?;
                    Ok(vec![text(name), text(kind)])
                })?;
            }
            (true, 11) => {
                component_section(source, start, len, &mut found.exports, |rest, tagged| {
                    let name = rest.extern_name()?;
                    let kind = component_kind(rest.byte()?)?;
                    if kind == "module" {
                        // Which core thing it is. Only a module can be one.
                        rest.byte()?;
                    }
                    rest.number()?;
                    if rest.byte()? != 0 {
                        extern_type(rest, tagged)?;
                    }
                    Ok(vec![text(name), text(kind)])
                })?;
            }
            _ => return Err(Malformed),
        }
    }
    Ok(info(component, version[0], found))
}

impl Found {
    fn import(&mut self, rest: &mut Bytes) -> Result<(), Malformed> {
        let module = rest.name()?;
        let name = rest.name()?;
        let kind = rest.byte()?;
        match kind {
            0 => {
                rest.number()?;
            }
            1 => {
                value_type(rest)?;
                limits(rest)?;
            }
            2 => {
                let memory = memory(rest)? + ", imported";
                self.memories.push(memory.as_bytes());
            }
            3 => {
                value_type(rest)?;
                rest.byte()?;
            }
            _ => {
                rest.byte()?;
                rest.number()?;
            }
        }
        let kind = core_kind(kind)?;
        self.imports
            .push(vec![text(module), text(name), text(kind)]);
        Ok(())
    }
}

/// Read every item of a section, which must fill it exactly.
fn section(
    source: &mut Source,
    start: u64,
    len: u64,
    item: impl FnMut(&mut Bytes) -> Result<(), Malformed>,
) -> Result<(), Malformed> {
    items(&source.bytes(start, len)?, item)
}

/// Read a component's imports or exports. Encoders write the type of a value
/// alone: a primitive's code or a type's index. The format's text puts a byte
/// before it, 0 or 1, which are indexes too. So the text's
/// reading is taken only when the encoders' does not fill the section exactly.
fn component_section(
    source: &mut Source,
    start: u64,
    len: u64,
    rows: &mut Rows,
    row: impl Fn(&mut Bytes, bool) -> Result<Row, Malformed>,
) -> Result<(), Malformed> {
    let bytes = source.bytes(start, len)?;
    let tagged = items(&bytes, |rest| row(rest, false).map(drop)).is_err();
    items(&bytes, |rest| {
        rows.push(row(rest, tagged)?);
        Ok(())
    })
}

fn items(
    bytes: &[u8],
    mut item: impl FnMut(&mut Bytes) -> Result<(), Malformed>,
) -> Result<(), Malformed> {
    let mut rest = Bytes(bytes);
    for _ in 0..rest.number()? {
        item(&mut rest)?;
    }
    if rest.0.is_empty() {
        Ok(())
    } else {
        Err(Malformed)
    }
}

/// A custom section's name and the length of what follows it.
fn custom(source: &mut Source, start: u64, len: u64) -> Result<Row, Malformed> {
    let head = source.bytes(start, len.min(NAME_LENGTH))?;
    let mut rest = Bytes(&head);
    let name = rest.number()?;
    let before = (head.len() - rest.0.len()) as u64;
    let left = (len - before).checked_sub(name).ok_or(Malformed)?;
    let name = source.bytes(start + before, name)?;
    Ok(vec![
        text(display(&name)),
        Some(InfoCell::Number(left.into())),
    ])
}

fn value_type(rest: &mut Bytes) -> Result<(), Malformed> {
    // A reference that names what it refers to.
    if matches!(rest.byte()?, 0x63 | 0x64) {
        rest.number()?;
    }
    Ok(())
}

struct Limits {
    minimum: u64,
    maximum: Option<u64>,
    shared: bool,
    /// The size of a page, as a power of two.
    page: u64,
}

fn limits(rest: &mut Bytes) -> Result<Limits, Malformed> {
    let flags = rest.byte()?;
    if flags > 0xf {
        return Err(Malformed);
    }
    Ok(Limits {
        minimum: rest.number()?,
        maximum: (flags & 1 != 0).then(|| rest.number()).transpose()?,
        shared: flags & 2 != 0,
        page: if flags & 8 != 0 { rest.number()? } else { 16 },
    })
}

fn memory(rest: &mut Bytes) -> Result<String, Malformed> {
    let limits = limits(rest)?;
    if limits.page > 63 {
        return Err(Malformed);
    }
    let size = |pages: u64| size(u128::from(pages) << limits.page);
    let start = size(limits.minimum);
    let most = match limits.maximum {
        Some(maximum) => format!("{} at most", size(maximum)),
        None => "no maximum".into(),
    };
    let shared = if limits.shared { ", shared" } else { "" };
    Ok(format!("{start} at start, {most}{shared}"))
}

/// A size in the largest unit that says it exactly.
fn size(mut bytes: u128) -> String {
    let mut units = ["bytes", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"].into_iter();
    let mut unit = units.next().unwrap_or_default();
    while bytes != 0 && bytes.is_multiple_of(1024) {
        let Some(larger) = units.next() else {
            break;
        };
        unit = larger;
        bytes /= 1024;
    }
    format!("{bytes} {unit}")
}

fn core_kind(kind: u8) -> Result<&'static str, Malformed> {
    ["function", "table", "memory", "global", "tag"]
        .get(usize::from(kind))
        .copied()
        .ok_or(Malformed)
}

fn component_kind(kind: u8) -> Result<&'static str, Malformed> {
    [
        "module",
        "function",
        "value",
        "type",
        "component",
        "instance",
    ]
    .get(usize::from(kind))
    .copied()
    .ok_or(Malformed)
}

/// What a component's import or export is, with its type passed over. `tagged`
/// says that a byte stands before the type of a value.
fn extern_type(rest: &mut Bytes, tagged: bool) -> Result<&'static str, Malformed> {
    let kind = component_kind(rest.byte()?)?;
    match kind {
        "module" => {
            rest.byte()?;
            rest.number()?;
        }
        "value" => {
            if tagged && rest.byte()? > 1 {
                return Err(Malformed);
            }
            rest.number()?;
        }
        "type" => {
            // Equal to a type that follows, or any resource.
            if rest.byte()? == 0 {
                rest.number()?;
            }
        }
        _ => {
            rest.number()?;
        }
    }
    Ok(kind)
}

fn text(text: impl Into<String>) -> Option<InfoCell> {
    Some(InfoCell::Text(text.into()))
}

fn info(component: bool, version: u8, found: Found) -> FormatInfo {
    let mut pages = BTreeMap::new();
    let mut page = |key: &str, title: &str, count: u64, part: InfoPart| {
        if count == 0 {
            return InfoRow::new(title, "none");
        }
        pages.insert(
            key.to_owned(),
            InfoPage {
                title: title.into(),
                parts: vec![part],
            },
        );
        InfoRow::new(title, count.to_string()).to(key)
    };

    let mut rows = vec![InfoRow::new("Version", version.to_string())];
    if component {
        rows.push(InfoRow::new("Modules", found.modules.to_string()));
    }
    let columns: &[_] = if component {
        &["Name", "Kind"]
    } else {
        &["Module", "Name", "Kind"]
    };
    rows.push(page(
        "imports",
        "Imports",
        found.imports.total,
        found.imports.into_table(columns),
    ));
    rows.push(page(
        "exports",
        "Exports",
        found.exports.total,
        found.exports.into_table(&["Name", "Kind"]),
    ));
    if !component {
        rows.push(match found.memories.kept.as_slice() {
            [memory] => InfoRow::new("Memory", memory),
            _ => page(
                "memories",
                "Memories",
                found.memories.total,
                found.memories.into_list(None),
            ),
        });
    }
    rows.push(page(
        "custom",
        "Custom sections",
        found.custom.total,
        found.custom.into_table(&["Name", "Bytes"]),
    ));
    let kind = if component { "component" } else { "module" };
    FormatInfo {
        format: String::new(),
        title: format!("WebAssembly {kind}"),
        parts: vec![InfoPart::Rows { title: None, rows }],
        pages,
        media: None,
    }
}

/// What is left of a section to read.
struct Bytes<'a>(&'a [u8]);

impl Bytes<'_> {
    fn byte(&mut self) -> Result<u8, Malformed> {
        let (&byte, rest) = self.0.split_first().ok_or(Malformed)?;
        self.0 = rest;
        Ok(byte)
    }

    /// An integer of seven bits a byte, the lowest first.
    fn number(&mut self) -> Result<u64, Malformed> {
        let mut number = 0;
        for shift in (0..64).step_by(7) {
            let byte = self.byte()?;
            number |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(number);
            }
        }
        Err(Malformed)
    }

    fn name(&mut self) -> Result<String, Malformed> {
        let len = usize::try_from(self.number()?).map_err(|_| Malformed)?;
        let (name, rest) = self.0.split_at_checked(len).ok_or(Malformed)?;
        self.0 = rest;
        Ok(display(name))
    }

    /// The name of a component's import or export, with its attributes passed
    /// over.
    fn extern_name(&mut self) -> Result<String, Malformed> {
        let form = self.byte()?;
        let name = self.name()?;
        match form {
            0 | 1 => {}
            2 => {
                for _ in 0..self.number()? {
                    self.byte()?;
                    self.name()?;
                }
            }
            _ => return Err(Malformed),
        }
        Ok(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(file: &[u8]) -> Result<FormatInfo, Malformed> {
        super::read(&mut Source::new(std::io::Cursor::new(file.to_vec())).unwrap())
    }

    fn module(sections: &[(u8, &[u8])]) -> Vec<u8> {
        let mut file = [MAGIC, &MODULE].concat();
        for (id, body) in sections {
            file.extend([*id, body.len() as u8]);
            file.extend(*body);
        }
        file
    }

    fn rows(info: &FormatInfo) -> Vec<(&str, &str)> {
        let InfoPart::Rows { rows, .. } = &info.parts[0] else {
            panic!("{info:?}");
        };
        rows.iter()
            .map(|row| (row.label.as_str(), row.value.as_str()))
            .collect()
    }

    #[test]
    fn a_module_that_holds_nothing_says_so() {
        let info = read(&module(&[])).unwrap();
        assert_eq!(
            rows(&info),
            [
                ("Version", "1"),
                ("Imports", "none"),
                ("Exports", "none"),
                ("Memories", "none"),
                ("Custom sections", "none"),
            ]
        );
        assert!(info.pages.is_empty());
    }

    #[test]
    fn every_kind_of_import_is_read_to_its_end() {
        let import = b"\x05\
            \x01a\x01f\x00\x80\x01\
            \x01a\x01t\x01\x63\x05\x01\x01\x02\
            \x01a\x01m\x02\x04\x01\
            \x01a\x01g\x03\x64\x07\x01\
            \x01a\x01e\x04\x00\x03";
        let info = read(&module(&[(2, import)])).unwrap();
        let InfoPart::Table { rows, .. } = &info.pages["imports"].parts[0] else {
            panic!("{info:?}");
        };
        let expected: Vec<Row> = [
            ("f", "function"),
            ("t", "table"),
            ("m", "memory"),
            ("g", "global"),
            ("e", "tag"),
        ]
        .map(|(name, kind)| vec![text("a"), text(name), text(kind)])
        .into();
        assert_eq!(*rows, expected);
    }

    #[test]
    fn several_memories_are_a_page_with_their_sizes() {
        // Two memories: 64-bit with no maximum, and one with pages of a byte.
        let memories = b"\x02\x04\x80\x80\x04\x09\x00\x81\x08\x00";
        let info = read(&module(&[(5, memories)])).unwrap();
        assert_eq!(rows(&info)[3], ("Memories", "2"));
        assert_eq!(
            info.pages["memories"].parts,
            [InfoPart::List {
                title: None,
                items: vec![
                    "4 GiB at start, no maximum".into(),
                    "0 bytes at start, 1025 bytes at most".into(),
                ],
                total: None,
                cut: false,
            }]
        );
    }

    #[test]
    fn long_sections_are_counted_whole_and_kept_only_in_part() {
        const COUNT: u32 = 200_000;
        let number = |mut number: u32| {
            let mut bytes = Vec::new();
            while number > 0x7f {
                bytes.push(number as u8 | 0x80);
                number >>= 7;
            }
            bytes.push(number as u8);
            bytes
        };
        let mut file = [MAGIC, &MODULE].concat();
        // Functions with no name, and memories of one page.
        for (id, item) in [(2, &[0; 4][..]), (5, &[0, 1]), (7, &[0; 3])] {
            let body = [number(COUNT), item.repeat(COUNT as usize)].concat();
            file.push(id);
            file.extend(number(body.len() as u32));
            file.extend(body);
        }
        // Custom sections, which hold only an empty name.
        file.extend([0, 1, 0].repeat(COUNT as usize));
        let info = read(&file).unwrap();
        for (row, page) in [
            (1, "imports"),
            (2, "exports"),
            (3, "memories"),
            (4, "custom"),
        ] {
            assert_eq!(rows(&info)[row].1, "200000", "{page}");
            let part = &info.pages[page].parts[0];
            let (kept, total) = match part {
                InfoPart::Table { rows, total, .. } => (rows.len(), *total),
                InfoPart::List { items, total, .. } => (items.len(), *total),
                _ => unreachable!(),
            };
            assert_eq!(total, Some(COUNT.into()), "{page}");
            assert!(kept < COUNT as usize, "{page}: {kept}");
            // As much as an info can carry is there for the cut to choose from.
            assert!(
                serde_json::to_vec(part).unwrap().len() > super::super::MAX_INFO_BYTES,
                "{page}: {kept}"
            );
        }
    }

    #[test]
    fn a_components_value_imports_are_read_to_their_end() {
        let imports = |body: &[u8]| -> Result<Vec<Row>, Malformed> {
            let mut file = [MAGIC, &COMPONENT, &[10, body.len() as u8]].concat();
            file.extend(body);
            let info = read(&file)?;
            let InfoPart::Table { rows, .. } = &info.pages["imports"].parts[0] else {
                panic!("{info:?}");
            };
            Ok(rows.clone())
        };
        let value = vec![text("x"), text("value")];
        // A 32-bit integer as encoders write it, and as the format's text does.
        assert_eq!(imports(b"\x01\x00\x01x\x02\x79"), Ok(vec![value.clone()]));
        assert_eq!(
            imports(b"\x01\x00\x01x\x02\x01\x79"),
            Ok(vec![value.clone()])
        );
        // The import after one is whole.
        let function = vec![text("f"), text("function")];
        assert_eq!(
            imports(b"\x02\x00\x01x\x02\x79\x00\x01f\x01\x00"),
            Ok(vec![value.clone(), function.clone()])
        );
        assert_eq!(
            imports(b"\x02\x00\x01x\x02\x00\x05\x00\x01f\x01\x00"),
            Ok(vec![value.clone(), function.clone()])
        );
        // The types with index 0 and 1, whose numbers are the text's bytes.
        for import in [b"\x00\x01x\x02\x00", b"\x00\x01x\x02\x01"] {
            assert_eq!(
                imports(&[&b"\x01"[..], import].concat()),
                Ok(vec![value.clone()])
            );
            assert_eq!(
                imports(&[&b"\x02"[..], import, b"\x00\x01f\x01\x00"].concat()),
                Ok(vec![value.clone(), function.clone()])
            );
        }
    }

    #[test]
    fn a_section_that_does_not_add_up_is_malformed() {
        for (id, body) in [
            (2, &b"\x01\x01a\x01f\x05\x00"[..]),
            (5, b"\x01\x00\x01\x00"),
            (5, b"\x02\x00\x01"),
            (5, b"\x01\x10\x01"),
            (5, b"\x01\x08\x01\x40"),
            (7, b"\xff\xff\xff\xff\x0f"),
            (0, b"\x05name"),
            (14, b""),
        ] {
            assert_eq!(
                read(&module(&[(id, body)])),
                Err(Malformed),
                "{id} {body:?}"
            );
        }
    }

    /// A module has no length of its own, so one cut between two sections is
    /// a shorter module. Any other cut is told.
    #[test]
    fn a_module_cut_inside_a_section_is_malformed() {
        for file in [
            &include_bytes!("../../tests/fixtures/file-info/wasm/counter.wasm")[..],
            include_bytes!("../../tests/fixtures/file-info/wasm/counter.component.wasm"),
        ] {
            let mut ends = vec![8];
            while let Some(&at) = ends.last().filter(|&&at| at < file.len()) {
                let mut rest = Bytes(&file[at + 1..]);
                let len = rest.number().unwrap() as usize;
                ends.push(file.len() - rest.0.len() + len);
            }
            for len in 0..=file.len() {
                assert_eq!(
                    read(&file[..len]).is_ok(),
                    ends.contains(&len),
                    "cut at {len}"
                );
            }
        }
    }
}
