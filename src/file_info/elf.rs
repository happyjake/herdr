//! ELF executables, libraries and object files.

use super::links::Links;
use super::macho::Fields;
use super::region::{Region, Texts};
use super::{display, Malformed, Source};
use crate::api::schema::{FormatInfo, InfoPart, InfoRow};

const OBJECT: u16 = 1;
const EXECUTABLE: u16 = 2;
const SHARED: u16 = 3;
const CORE: u16 = 4;

/// A section that takes memory and has no bytes in the file.
const NO_BYTES: u32 = 8;
const NOTES: u32 = 7;
const SYMBOLS: u32 = 2;
/// The flags of a section that is loaded and holds code.
const CODE: u64 = 0x2 | 0x4;

pub(super) fn matches(head: &[u8]) -> bool {
    head.starts_with(b"\x7fELF")
}

pub(super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let ident = source.bytes(0, 16)?;
    let class = match ident[4] {
        1 => Class { wide: false },
        2 => Class { wide: true },
        _ => return Err(Malformed),
    };
    let big = match ident[5] {
        1 => false,
        2 => true,
        _ => return Err(Malformed),
    };
    let header_size = class.pick(52, 64);
    let header = source.bytes(0, header_size.into())?;
    let header = Fields {
        bytes: &header,
        big,
    };
    let version = header.u32(20)?;
    if ident[6] != 1 || version != 1 || header.u16(class.pick(40, 52))? != header_size {
        return Err(Malformed);
    }
    let kind = header.u16(16)?;
    let mut rows = vec![
        InfoRow::new("Format", class.pick("ELF 32-bit", "ELF 64-bit")),
        InfoRow::new("CPU", cpu_name(header.u16(18)?, class.wide, big)),
    ];
    // A core dump holds a program's memory, not the program.
    if kind == CORE {
        return Ok(info("core dump", rows, Links::default()));
    }

    let (sections, first) = sections(source, class, header)?;
    let segments = segments(source, class, header, first)?;
    // Without sections, only the segments tell a file that was cut short.
    if sections.is_empty()
        && segments
            .iter()
            .any(|segment| segment.kind == 1 && !source.holds(segment.offset, segment.size))
    {
        return Err(Malformed);
    }

    // Debug symbols split off a program keep its headers and none of its code.
    let mut code = sections
        .iter()
        .filter(|section| section.flags & CODE == CODE)
        .peekable();
    let debug = code.peek().is_some() && code.all(|section| section.kind == NO_BYTES);

    let notes: Vec<_> = if sections.iter().any(|section| section.kind == NOTES) {
        sections
            .iter()
            .filter(|section| section.kind == NOTES)
            .map(|section| (section.offset, section.size))
            .collect()
    } else {
        segments
            .iter()
            .filter(|segment| segment.kind == 4 && !debug)
            .map(|segment| (segment.offset, segment.size))
            .collect()
    };
    let build_id = notes.into_iter().find_map(|(offset, size)| {
        let notes = source.bytes(offset, size).ok()?;
        build_id(Fields { bytes: &notes, big })
    });
    let build_id = build_id.map(|id| InfoRow::new("Build ID", id).mono());
    if debug {
        rows.extend(build_id);
        return Ok(info("debug symbols", rows, Links::default()));
    }

    let mut links = Links::default();
    let mut kind_name = match kind {
        OBJECT => "object file",
        EXECUTABLE => "executable",
        SHARED => "library",
        _ => "file",
    };
    if matches!(kind, EXECUTABLE | SHARED) {
        let mut texts = Texts::default();
        let interpreter = segments
            .iter()
            .find(|segment| segment.kind == 3)
            .map(|segment| {
                let region = Region::new(source, segment.offset, segment.size)?;
                texts.read(source, region).map(|text| display(&text))
            })
            .transpose()?;
        let dynamic = Dynamic::read(source, class, big, &segments, &mut texts, &mut links)?;
        // An executable that loads at any address has a library's type. Older
        // linkers do not mark it, but only a library gives itself a name.
        if dynamic.executable || (interpreter.is_some() && !dynamic.named) {
            kind_name = "executable";
        }
        rows.push(InfoRow::new(
            "Interpreter",
            interpreter.unwrap_or_else(|| "none".into()),
        ));
        rows.push(links.row());
    }
    rows.extend(build_id);
    let stripped = !sections.iter().any(|section| section.kind == SYMBOLS);
    rows.push(InfoRow::new(
        "Stripped",
        if stripped { "yes" } else { "no" },
    ));
    Ok(info(kind_name, rows, links))
}

fn info(kind: &str, mut rows: Vec<InfoRow>, links: Links) -> FormatInfo {
    rows.insert(1, InfoRow::new("Type", kind));
    let mut info = FormatInfo {
        format: String::new(),
        title: format!("ELF {kind}"),
        parts: vec![InfoPart::Rows { title: None, rows }],
        pages: Default::default(),
        media: None,
    };
    links.add_page(&mut info);
    info
}

/// Whether a file's addresses and offsets take four bytes or eight.
#[derive(Clone, Copy)]
struct Class {
    wide: bool,
}

impl Class {
    fn pick<T>(self, narrow: T, wide: T) -> T {
        if self.wide {
            wide
        } else {
            narrow
        }
    }

    /// The word at one of two places, by the class.
    fn word(self, fields: Fields, narrow: usize, wide: usize) -> Result<u64, Malformed> {
        if self.wide {
            fields.u64(wide)
        } else {
            fields.u32(narrow).map(u64::from)
        }
    }
}

struct Section {
    kind: u32,
    flags: u64,
    offset: u64,
    size: u64,
}

/// The counts too large for the header, which the first section holds.
#[derive(Default)]
struct First {
    segments: u32,
}

fn sections(
    source: &mut Source,
    class: Class,
    header: Fields,
) -> Result<(Vec<Section>, First), Malformed> {
    let start = class.word(header, 32, 40)?;
    let entry = u64::from(header.u16(class.pick(46, 58))?);
    let count = header.u16(class.pick(48, 60))?;
    if start == 0 && count == 0 {
        return Ok(Default::default());
    }
    if start == 0 || entry != class.pick(40, 64) {
        return Err(Malformed);
    }
    let first = source.bytes(start, entry)?;
    let first = Fields {
        bytes: &first,
        big: header.big,
    };
    let count = match count {
        0 => class.word(first, 20, 32)?,
        count => count.into(),
    };
    if count == 0 {
        return Err(Malformed);
    }
    let first = First {
        segments: first.u32(class.pick(28, 44))?,
    };
    let table = source.bytes(start, count.checked_mul(entry).ok_or(Malformed)?)?;
    let sections = table
        .chunks_exact(entry as usize)
        .map(|bytes| {
            let fields = Fields {
                bytes,
                big: header.big,
            };
            let section = Section {
                kind: fields.u32(4)?,
                flags: class.word(fields, 8, 8)?,
                offset: class.word(fields, 16, 24)?,
                size: class.word(fields, 20, 32)?,
            };
            let absent = matches!(section.kind, 0 | NO_BYTES);
            if !absent && !source.holds(section.offset, section.size) {
                return Err(Malformed);
            }
            Ok(section)
        })
        .collect::<Result<_, Malformed>>()?;
    Ok((sections, first))
}

struct Segment {
    kind: u32,
    offset: u64,
    address: u64,
    size: u64,
}

fn segments(
    source: &mut Source,
    class: Class,
    header: Fields,
    first: First,
) -> Result<Vec<Segment>, Malformed> {
    let count = match header.u16(class.pick(44, 56))? {
        0 => return Ok(Vec::new()),
        0xffff if first.segments == 0 => return Err(Malformed),
        0xffff => first.segments.into(),
        count => u64::from(count),
    };
    let entry = u64::from(header.u16(class.pick(42, 54))?);
    let start = class.word(header, 28, 32)?;
    if start == 0 || entry != class.pick(32, 56) {
        return Err(Malformed);
    }
    source
        .bytes(start, count * entry)?
        .chunks_exact(entry as usize)
        .map(|bytes| {
            let fields = Fields {
                bytes,
                big: header.big,
            };
            Ok(Segment {
                kind: fields.u32(0)?,
                offset: class.word(fields, 4, 8)?,
                address: class.word(fields, 8, 16)?,
                size: class.word(fields, 16, 32)?,
            })
        })
        .collect()
}

/// What the dynamic segment says of the file itself.
#[derive(Default)]
struct Dynamic {
    executable: bool,
    named: bool,
}

impl Dynamic {
    fn read(
        source: &mut Source,
        class: Class,
        big: bool,
        segments: &[Segment],
        texts: &mut Texts,
        links: &mut Links,
    ) -> Result<Self, Malformed> {
        let mut dynamic = Self::default();
        let Some(segment) = segments.iter().find(|segment| segment.kind == 2) else {
            return Ok(dynamic);
        };
        let table = Region::new(source, segment.offset, segment.size)?.bytes(source)?;
        let mut needed = Vec::new();
        let mut strings = None;
        let mut strings_size = None;
        let mut ended = false;
        for bytes in table.chunks_exact(class.pick(8, 16)) {
            let fields = Fields { bytes, big };
            let value = class.word(fields, 4, 8)?;
            match class.word(fields, 0, 0)? {
                0 => {
                    ended = true;
                    break;
                }
                1 => needed.push(value),
                5 => strings = Some(value),
                10 => strings_size = Some(value),
                14 => dynamic.named = true,
                0x6fff_fffb => dynamic.executable = value & 0x0800_0000 != 0,
                _ => {}
            }
        }
        if !ended {
            return Err(Malformed);
        }
        if needed.is_empty() {
            return Ok(dynamic);
        }
        let (address, size) = strings.zip(strings_size).ok_or(Malformed)?;
        let (segment, inside) = segments
            .iter()
            .filter(|segment| segment.kind == 1)
            .find_map(|segment| {
                let inside = address.checked_sub(segment.address)?;
                (inside < segment.size).then_some((segment, inside))
            })
            .ok_or(Malformed)?;
        let strings = Region::new(source, segment.offset, segment.size)?
            .after(inside)?
            .first(size)?;
        for at in needed {
            links.add(&texts.read(source, strings.after(at)?)?);
        }
        Ok(dynamic)
    }
}

/// The build id among a section's notes.
fn build_id(notes: Fields) -> Option<String> {
    const BUILD_ID: u32 = 3;
    const MAX_BYTES: usize = 64;

    let mut at = 0;
    loop {
        let owner = notes.u32(at).ok()? as usize;
        let len = notes.u32(at + 4).ok()? as usize;
        let kind = notes.u32(at + 8).ok()?;
        let body = at + 12 + owner.next_multiple_of(4);
        if kind == BUILD_ID && notes.bytes.get(at + 12..at + 12 + owner)? == b"GNU\0" {
            let id = notes.bytes.get(body..body + len)?;
            return (1..=MAX_BYTES)
                .contains(&len)
                .then(|| id.iter().map(|byte| format!("{byte:02x}")).collect());
        }
        at = body + len.next_multiple_of(4);
    }
}

fn cpu_name(machine: u16, wide: bool, big: bool) -> String {
    match (machine, wide, big) {
        (2 | 18, ..) => "sparc",
        (43, ..) => "sparc64",
        (3, ..) => "i386",
        (4, ..) => "m68k",
        (8, false, true) => "mips",
        (8, false, false) => "mipsel",
        (8, true, true) => "mips64",
        (8, true, false) => "mips64el",
        (20, ..) => "ppc",
        (21, _, true) => "ppc64",
        (21, _, false) => "ppc64le",
        (22, true, _) => "s390x",
        (22, false, _) => "s390",
        (40, _, false) => "arm",
        (40, _, true) => "arm (big-endian)",
        (42, ..) => "sh",
        (50, ..) => "ia64",
        (62, true, _) => "x86_64",
        // 64-bit code with 32-bit addresses.
        (62, false, _) => "x86_64 (x32)",
        (83, ..) => "avr",
        (94, ..) => "xtensa",
        (105, ..) => "msp430",
        (164, ..) => "hexagon",
        (183, true, false) => "arm64",
        (183, true, true) => "arm64 (big-endian)",
        (183, false, _) => "arm64 (32-bit)",
        (190, ..) => "nvidia cuda",
        (224, ..) => "amdgpu",
        (243, false, _) => "riscv32",
        (243, true, _) => "riscv64",
        (247, ..) => "bpf",
        (258, false, _) => "loongarch32",
        (258, true, _) => "loongarch64",
        _ => return format!("CPU {machine:#x}"),
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: &[u8] = include_bytes!("../../tests/fixtures/file-info/elf/app");
    const LIBRARY: &[u8] = include_bytes!("../../tests/fixtures/file-info/elf/libanswer.so");

    fn rows(file: &[u8]) -> Result<Vec<(String, String)>, Malformed> {
        let info = read(&mut Source::new(std::io::Cursor::new(file.to_vec())).unwrap())?;
        let InfoPart::Rows { rows, .. } = &info.parts[0] else {
            panic!("{info:?}");
        };
        Ok(rows
            .iter()
            .map(|row| (row.label.clone(), row.value.clone()))
            .collect())
    }

    fn value(file: &[u8], label: &str) -> Option<String> {
        let mut rows = rows(file).unwrap().into_iter();
        Some(rows.find(|row| row.0 == label)?.1)
    }

    fn u64_at(file: &[u8], at: usize) -> usize {
        u64::from_le_bytes(file[at..at + 8].try_into().unwrap()) as usize
    }

    /// Give every dynamic entry with one tag another.
    fn retag(file: &mut [u8], from: u64, to: u64) {
        let segment = (u64_at(file, 32)..)
            .step_by(56)
            .find(|&at| file[at..at + 4] == [2, 0, 0, 0])
            .unwrap();
        let mut at = u64_at(file, segment + 8);
        while u64_at(file, at) != 0 {
            if u64_at(file, at) as u64 == from {
                file[at..at + 8].copy_from_slice(&to.to_le_bytes());
            }
            at += 16;
        }
    }

    #[test]
    fn an_unmarked_executable_is_told_from_a_library_by_its_interpreter() {
        const FLAGS: u64 = 0x6fff_fffb;
        const IGNORED: u64 = 0x6fff_0000;
        let mut unmarked = APP.to_vec();
        retag(&mut unmarked, FLAGS, IGNORED);
        assert_eq!(value(&unmarked, "Type").unwrap(), "executable");
        // A C library names an interpreter, so that it can be run.
        retag(&mut unmarked, IGNORED, 14);
        assert_eq!(value(&unmarked, "Type").unwrap(), "library");
    }

    #[test]
    fn a_file_without_sections_reads_by_its_segments() {
        let mut bare = LIBRARY.to_vec();
        bare[40..48].fill(0);
        bare[58..64].fill(0);
        assert_eq!(rows(&bare), rows(LIBRARY));
        let last = (0..usize::from(bare[56]))
            .map(|index| u64_at(&bare, 32) + index * 56)
            .filter(|&at| bare[at..at + 4] == [1, 0, 0, 0])
            .map(|at| u64_at(&bare, at + 8) + u64_at(&bare, at + 32))
            .max()
            .unwrap();
        assert!(rows(&bare[..last]).is_ok());
        assert_eq!(rows(&bare[..last - 1]), Err(Malformed));
    }

    #[test]
    fn split_debug_symbols_show_no_interpreter_and_no_links() {
        let mut debug = APP.to_vec();
        let start = u64_at(&debug, 40);
        for at in (start..debug.len()).step_by(64) {
            if u64_at(&debug, at + 8) as u64 & CODE == CODE {
                debug[at + 4] = NO_BYTES as u8;
            }
        }
        let labels: Vec<_> = rows(&debug).unwrap().into_iter().map(|row| row.0).collect();
        assert_eq!(labels, ["Format", "Type", "CPU", "Build ID"]);
        assert_eq!(value(&debug, "Type").unwrap(), "debug symbols");
    }

    #[test]
    fn a_core_dump_shows_its_cpu_alone() {
        let mut core = APP[..64].to_vec();
        core[16] = CORE as u8;
        assert_eq!(rows(&core).unwrap().len(), 3);
    }

    #[test]
    fn a_cpu_is_named_with_its_size_and_byte_order() {
        for (machine, wide, big, name) in [
            (62, true, false, "x86_64"),
            (183, true, false, "arm64"),
            (8, false, false, "mipsel"),
            (21, true, false, "ppc64le"),
            (243, true, false, "riscv64"),
            (0xabc, true, false, "CPU 0xabc"),
        ] {
            assert_eq!(cpu_name(machine, wide, big), name);
        }
    }

    fn patched(patches: &[(usize, &[u8])]) -> Vec<u8> {
        let mut file = APP.to_vec();
        for (at, bytes) in patches {
            file[*at..at + bytes.len()].copy_from_slice(bytes);
        }
        file
    }

    /// The executable with another dynamic array and string table, and one
    /// load segment that holds the whole file.
    fn with_libraries(strings: &[u8], needed: &[u64]) -> Vec<u8> {
        let mut file = APP.to_vec();
        let table = file.len();
        file.extend(strings);
        let dynamic = file.len();
        let entries = needed.iter().map(|&at| (1, at));
        let ends = [(5, table as u64), (10, strings.len() as u64), (0, 0)];
        for (tag, value) in entries.chain(ends) {
            file.extend(u64::to_le_bytes(tag));
            file.extend(value.to_le_bytes());
        }
        let size = file.len();
        let mut put = |at: usize, value: usize| {
            file[at..at + 8].copy_from_slice(&(value as u64).to_le_bytes());
        };
        let segment = |kind: u8| {
            (u64_at(APP, 32)..)
                .step_by(56)
                .find(|&at| APP[at..at + 4] == [kind, 0, 0, 0])
                .unwrap()
        };
        put(segment(1) + 32, size);
        put(segment(2) + 8, dynamic);
        put(segment(2) + 32, size - dynamic);
        file
    }

    #[test]
    fn what_is_shown_lies_where_the_file_says() {
        let mut accepted = Vec::new();
        let mut check = |what: &str, file: &[u8]| {
            if rows(file) != Err(Malformed) {
                accepted.push(what.to_owned());
            }
        };
        assert!(rows(&patched(&[])).is_ok());
        for (what, patches) in [
            (
                "a library name past the string table",
                &[(0x3c8, &[0xb4, 1][..])][..],
            ),
            ("an interpreter with no end", &[(0x98, &[1])]),
            ("a dynamic array of no whole record", &[(0x1b0, &[7, 0])]),
            ("a dynamic array with no end", &[(0x1b0, &[0xd0, 0])]),
            ("program headers with no place", &[(0x20, &[0])]),
            ("program headers of another size", &[(0x36, &[64])]),
            ("a program header count left out", &[(0x38, &[0xff, 0xff])]),
            ("sections of no size", &[(0x3a, &[0])]),
            ("sections with no place", &[(0x28, &[0, 0])]),
            ("a section count left out", &[(0x3c, &[0])]),
            ("no version", &[(6, &[0])]),
            ("another version", &[(20, &[2])]),
            ("a header of another size", &[(52, &[52])]),
        ] {
            check(what, &patched(patches));
        }
        for (what, tag) in [("place", 5), ("size", 10)] {
            let mut file = APP.to_vec();
            retag(&mut file, tag, 0x6fff_0000);
            check(&format!("a string table with no {what}"), &file);
        }
        let mut file = with_libraries(b"\0a.so\0", &[1]);
        assert_eq!(value(&file, "Links").unwrap(), "1 library");
        let size = file.len() - 24;
        file[size..size + 8].copy_from_slice(&4096_u64.to_le_bytes());
        check("a string table past its segment", &file);
        let mut zeros = vec![0; 64];
        zeros[..6].copy_from_slice(b"\x7fELF\x02\x01");
        check("a magic number and zeros", &zeros);
        assert_eq!(accepted, Vec::<String>::new());
    }

    #[test]
    fn a_library_named_many_times_is_read_once() {
        let file = with_libraries(b"\0a.so\0", &[1; 20_000]);
        assert_eq!(value(&file, "Links").unwrap(), "1 library");
    }

    #[test]
    fn libraries_past_what_an_info_holds_are_counted_once() {
        let strings = (0..260)
            .map(|index| format!("{index:04}{}\0", "n".repeat(4000)))
            .collect::<String>();
        let needed: Vec<_> = (0..260).chain([259, 0]).map(|index| index * 4005).collect();
        let file = with_libraries(strings.as_bytes(), &needed);
        let info = read(&mut Source::new(std::io::Cursor::new(file.clone())).unwrap()).unwrap();
        assert_eq!(value(&file, "Links").unwrap(), "260 libraries");
        let InfoPart::List { items, total, .. } = &info.pages["links"].parts[0] else {
            panic!();
        };
        assert!(items.len() < 260);
        assert_eq!(*total, Some(260));
    }

    #[test]
    fn any_cut_is_malformed() {
        for file in [APP, LIBRARY] {
            for len in 4..file.len() {
                assert_eq!(rows(&file[..len]), Err(Malformed), "cut at {len}");
            }
        }
    }

    #[test]
    fn a_damaged_file_never_panics() {
        for file in [APP, LIBRARY] {
            for at in 0..file.len() {
                for byte in [0, 0x7f, 0xff] {
                    let mut damaged = file.to_vec();
                    damaged[at] = byte;
                    let _ = rows(&damaged);
                }
            }
        }
    }
}
