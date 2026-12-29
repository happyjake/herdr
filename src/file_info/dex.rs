//! Android dex files.

use std::collections::HashSet;

use super::{display, Malformed, Source};
use crate::api::schema::{FormatInfo, InfoPart, InfoRow};

const HEADER: u64 = 0x70;
/// From version 41 on, a file may hold several dex files one after another,
/// and each header says how long the whole file is.
const CONTAINER: &[u8] = b"041";
const CONTAINER_HEADER: u64 = 0x78;
/// The most dex files in one file. Builds write a few dozen.
const MAX_FILES: u64 = 4096;
const LITTLE_ENDIAN: u32 = 0x1234_5678;
/// Where a header keeps the length and offset of each of its tables, with the
/// size of one item: strings, types, prototypes, fields, methods and classes.
const TABLES: [(usize, u64); 6] = [(56, 4), (64, 4), (72, 12), (80, 8), (88, 8), (96, 32)];

pub(super) fn matches(head: &[u8]) -> bool {
    head.starts_with(b"dex\n")
        && head
            .get(4..8)
            .is_some_and(|version| version[..3].iter().all(u8::is_ascii_digit) && version[3] == 0)
}

pub(super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let version = source.bytes(4, 3)?;
    let container = version.as_slice() >= CONTAINER;
    let header_size = if container { CONTAINER_HEADER } else { HEADER };
    let (mut files, mut classes, mut methods, mut strings) = (0_u64, 0_u64, 0_u64, 0_u64);
    // The dex files in one file may share a table of strings.
    let mut string_tables = HashSet::new();
    let mut start = 0;
    loop {
        let header = source.bytes(start, header_size)?;
        let word = |at: usize| -> Result<u32, Malformed> {
            let word = header.get(at..at + 4).ok_or(Malformed)?;
            Ok(u32::from_le_bytes(word.try_into().map_err(|_| Malformed)?))
        };
        let size = u64::from(word(32)?);
        if !matches(&header) || word(40)? != LITTLE_ENDIAN || size < header_size {
            return Err(Malformed);
        }
        let next = start + size;
        let end = if container {
            u64::from(word(112)?)
        } else {
            next
        };
        if next > end || end > source.size {
            return Err(Malformed);
        }
        for (at, item) in TABLES {
            if u64::from(word(at + 4)?) + u64::from(word(at)?) * item > end {
                return Err(Malformed);
            }
        }
        files += 1;
        if files > MAX_FILES {
            return Err(Malformed);
        }
        if string_tables.insert(word(60)?) {
            strings += u64::from(word(56)?);
        }
        methods += u64::from(word(88)?);
        classes += u64::from(word(96)?);
        if next == end {
            break;
        }
        start = next;
    }
    let mut rows = vec![
        InfoRow::new("Version", display(&version)),
        InfoRow::new("Classes", classes.to_string()),
        InfoRow::new("Methods", methods.to_string()),
        InfoRow::new("Strings", strings.to_string()),
    ];
    if files > 1 {
        rows.insert(1, InfoRow::new("Dex files", files.to_string()));
    }
    Ok(FormatInfo {
        format: String::new(),
        title: "Dex file".into(),
        parts: vec![InfoPart::Rows { title: None, rows }],
        pages: Default::default(),
        media: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(file: &[u8]) -> Result<FormatInfo, Malformed> {
        super::read(&mut Source::new(std::io::Cursor::new(file.to_vec())).unwrap())
    }

    #[test]
    fn a_dex_file_cut_anywhere_is_malformed() {
        let file = include_bytes!("../../tests/fixtures/file-info/dex/classes.dex");
        assert!(read(file).is_ok());
        for len in 0..file.len() {
            assert_eq!(read(&file[..len]), Err(Malformed), "cut at {len}");
        }
    }

    #[test]
    fn the_dex_files_in_one_file_are_counted_together() {
        let header = |classes: u32, methods: u32| {
            let mut header = vec![0; CONTAINER_HEADER as usize];
            header[..8].copy_from_slice(b"dex\n041\0");
            for (at, word) in [
                (32, CONTAINER_HEADER as u32),
                (40, LITTLE_ENDIAN),
                (56, 5),
                (60, 8),
                (88, methods),
                (96, classes),
                (112, 2 * CONTAINER_HEADER as u32),
            ] {
                header[at..at + 4].copy_from_slice(&word.to_le_bytes());
            }
            header
        };
        let mut file = header(1, 2);
        file.extend(header(3, 4));
        let info = read(&file).unwrap();
        let InfoPart::Rows { rows, .. } = &info.parts[0] else {
            panic!("{info:?}");
        };
        let rows: Vec<_> = rows
            .iter()
            .map(|row| (row.label.as_str(), row.value.as_str()))
            .collect();
        assert_eq!(
            rows,
            [
                ("Version", "041"),
                ("Dex files", "2"),
                ("Classes", "4"),
                ("Methods", "6"),
                ("Strings", "5"),
            ]
        );
        file.pop();
        assert_eq!(read(&file), Err(Malformed));
    }

    #[test]
    fn more_dex_files_than_a_build_holds_are_malformed() {
        let read = |count: u32| {
            let mut file = Vec::new();
            for index in 0..count {
                let mut header = vec![0; CONTAINER_HEADER as usize];
                header[..8].copy_from_slice(b"dex\n041\0");
                for (at, word) in [
                    (32, CONTAINER_HEADER as u32),
                    (40, LITTLE_ENDIAN),
                    (60, index),
                    (112, count * CONTAINER_HEADER as u32),
                ] {
                    header[at..at + 4].copy_from_slice(&word.to_le_bytes());
                }
                file.extend(header);
            }
            read(&file)
        };
        assert!(read(4096).is_ok());
        assert_eq!(read(4097), Err(Malformed));
    }
}
