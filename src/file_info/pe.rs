//! Windows PE executables and libraries.

use super::links::Links;
use super::macho::{signature::signer, Fields};
use super::region::{Region, Texts};
use super::{Malformed, Source};
use crate::api::schema::{FormatInfo, InfoPart, InfoRow};

const I386: u16 = 0x14c;
const LIBRARY: u16 = 0x2000;

const IMPORTS: u32 = 1;
const CERTIFICATES: u32 = 4;
const DEBUG: u32 = 6;
const DELAYED_IMPORTS: u32 = 13;
const MANAGED: u32 = 14;

/// The most sections Windows loads.
const MAX_SECTIONS: u16 = 96;

pub(super) fn matches(head: &[u8]) -> bool {
    let start = Fields::little(head).u32(0x3c).map(|start| start as usize);
    head.starts_with(b"MZ")
        && start.is_ok_and(|at| head.get(at..).is_some_and(|pe| pe.starts_with(b"PE\0\0")))
}

pub(super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let start = u64::from(Fields::little(&source.bytes(0x3c, 4)?).u32(0)?);
    let header = source.bytes(start, 24)?;
    let header = Fields::little(&header);
    let machine = header.u16(4)?;
    let kind = if header.u16(22)? & LIBRARY != 0 {
        "library"
    } else {
        "executable"
    };
    let image = Image::read(source, start + 24, header.u16(6)?, header.u16(20)?)?;

    let mut links = Links::default();
    let mut texts = Texts::default();
    for (directory, record) in [(IMPORTS, 20), (DELAYED_IMPORTS, 32)] {
        let Some(table) = image.directory(source, directory)? else {
            continue;
        };
        let table = table.bytes(source)?;
        let mut records = table.chunks_exact(record);
        loop {
            // The list ends at a record of zeros, inside its table.
            let record = records.next().ok_or(Malformed)?;
            if record.iter().all(|&byte| byte == 0) {
                break;
            }
            let record = Fields::little(record);
            let mut address = record.u32(if directory == IMPORTS { 12 } else { 4 })?;
            // Old linkers wrote whole addresses in the delayed list.
            if directory == DELAYED_IMPORTS && record.u32(0)? & 1 == 0 {
                address = address.wrapping_sub(image.base);
            }
            let name = image.region(source, address)?;
            links.add(&texts.read(source, name)?);
        }
    }

    let cpu = if machine == I386 && image.runs_on_any_cpu(source)? {
        "any CPU (.NET)".into()
    } else if let Some((cpu, system)) = compiled_dotnet(machine) {
        format!("{cpu} (.NET for {system})")
    } else {
        cpu_name(machine).map_or_else(|| format!("CPU {machine:#x}"), str::to_owned)
    };
    let timestamp = if image.is_reproducible(source)? {
        // The linker put a hash of the file where the time goes.
        "none (reproducible build)".into()
    } else {
        timestamp(header.u32(8)?)
    };
    let mut parts = vec![InfoPart::Rows {
        title: None,
        rows: vec![
            InfoRow::new("Format", if image.wide { "PE 64-bit" } else { "PE 32-bit" }),
            InfoRow::new("Type", kind),
            InfoRow::new("CPU", cpu),
            InfoRow::new("Subsystem", subsystem_name(image.subsystem)),
            links.row(),
            InfoRow::new("Timestamp", timestamp),
        ],
    }];
    if let Some(rows) = image.signature(source)? {
        parts.push(InfoPart::Rows {
            title: Some("Signature".into()),
            rows,
        });
    }
    let mut info = FormatInfo {
        format: String::new(),
        title: format!("PE {kind}"),
        parts,
        pages: Default::default(),
        media: None,
    };
    links.add_page(&mut info);
    Ok(info)
}

/// The header that says how the file is laid out in memory.
struct Image {
    header: Vec<u8>,
    wide: bool,
    base: u32,
    subsystem: u16,
    headers_size: u32,
    sections: Vec<Section>,
}

struct Section {
    address: u32,
    offset: u32,
    size: u32,
}

impl Image {
    fn read(source: &mut Source, start: u64, count: u16, len: u16) -> Result<Self, Malformed> {
        if count > MAX_SECTIONS {
            return Err(Malformed);
        }
        let header = source.bytes(start, len.into())?;
        let fields = Fields::little(&header);
        let wide = match fields.u16(0)? {
            0x10b => false,
            0x20b => true,
            _ => return Err(Malformed),
        };
        let table = source.bytes(start + u64::from(len), u64::from(count) * 40)?;
        let sections = table
            .chunks_exact(40)
            .map(|entry| {
                let entry = Fields::little(entry);
                Ok(Section {
                    address: entry.u32(12)?,
                    size: entry.u32(16)?,
                    offset: entry.u32(20)?,
                })
            })
            // A section with no place in the file starts as zeros.
            .filter(|section| section.as_ref().map_or(true, |section| section.offset != 0))
            .collect::<Result<Vec<_>, Malformed>>()?;
        if !sections
            .iter()
            .all(|section| source.holds(section.offset.into(), section.size.into()))
        {
            return Err(Malformed);
        }
        Ok(Self {
            wide,
            base: fields.u32(if wide { 24 } else { 28 })?,
            subsystem: fields.u16(68)?,
            headers_size: fields.u32(60)?,
            sections,
            header,
        })
    }

    /// The address and size the header gives for one of its tables.
    fn entry(&self, index: u32) -> Result<Option<(u32, u32)>, Malformed> {
        let fields = Fields::little(&self.header);
        let count = if self.wide { 108 } else { 92 };
        if index >= fields.u32(count)? {
            return Ok(None);
        }
        let at = count + 4 + index as usize * 8;
        match (fields.u32(at)?, fields.u32(at + 4)?) {
            (0, 0) => Ok(None),
            (0, _) => Err(Malformed),
            entry => Ok(Some(entry)),
        }
    }

    /// Where one of the header's tables lies in the file.
    fn directory(&self, source: &Source, index: u32) -> Result<Option<Region>, Malformed> {
        self.entry(index)?
            .map(|(address, size)| self.region(source, address)?.first(size.into()))
            .transpose()
    }

    /// Where in the file the bytes at an address in memory come from, up to
    /// the end of their section.
    fn region(&self, source: &Source, address: u32) -> Result<Region, Malformed> {
        let headers = Section {
            address: 0,
            offset: 0,
            size: self.headers_size,
        };
        let (section, inside) = self
            .sections
            .iter()
            .chain([&headers])
            .find_map(|section| {
                let inside = address.checked_sub(section.address)?;
                (inside < section.size).then_some((section, inside))
            })
            .filter(|_| address != 0)
            .ok_or(Malformed)?;
        Region::new(source, section.offset.into(), section.size.into())?.after(inside.into())
    }

    /// Who the first signature names, when the file carries certificates.
    fn signature(&self, source: &mut Source) -> Result<Option<Vec<InfoRow>>, Malformed> {
        const SIGNED_DATA: u16 = 2;

        // Unlike every other table, this one gives a place in the file.
        let Some((offset, size)) = self.entry(CERTIFICATES)? else {
            return Ok(None);
        };
        let table = Region::new(source, offset.into(), size.into())?.bytes(source)?;
        let mut rest = table.as_slice();
        let mut message = None;
        while !rest.is_empty() {
            let fields = Fields::little(rest);
            let (len, kind) = (fields.u32(0)? as usize, fields.u16(6)?);
            let record = rest.get(8..len).ok_or(Malformed)?;
            if kind == SIGNED_DATA && message.is_none() {
                message = Some(record);
            }
            // Records start at multiples of eight.
            rest = rest.get(len.next_multiple_of(8)..).unwrap_or_default();
        }
        if table.is_empty() {
            return Ok(None);
        }
        Ok(Some(match message.and_then(signer) {
            Some(name) => vec![
                InfoRow::new("Signed by", name),
                InfoRow::new("Verified", "not checked"),
            ],
            None => vec![InfoRow::new("Signed by", "unreadable certificate")],
        }))
    }

    /// A .NET program in portable code carries a 32-bit x86 header and runs on
    /// every CPU, unless it asks for a 32-bit one.
    fn runs_on_any_cpu(&self, source: &mut Source) -> Result<bool, Malformed> {
        const HEADER_BYTES: u32 = 72;
        const PORTABLE: u32 = 0x1;
        const NEEDS_32_BIT: u32 = 0x2;
        const PREFERS_32_BIT: u32 = 0x2_0000;

        let Some(header) = self.directory(source, MANAGED)? else {
            return Ok(false);
        };
        let header = header.first(HEADER_BYTES.into())?.bytes(source)?;
        let header = Fields::little(&header);
        if header.u32(0)? < HEADER_BYTES {
            return Err(Malformed);
        }
        let flags = header.u32(16)?;
        Ok(flags & PORTABLE != 0 && (flags & NEEDS_32_BIT == 0 || flags & PREFERS_32_BIT != 0))
    }

    fn is_reproducible(&self, source: &mut Source) -> Result<bool, Malformed> {
        const REPRODUCIBLE: u32 = 16;

        let Some(table) = self.directory(source, DEBUG)? else {
            return Ok(false);
        };
        let table = table.bytes(source)?;
        let records = table.chunks_exact(28);
        if !records.remainder().is_empty() {
            return Err(Malformed);
        }
        Ok(records
            .into_iter()
            .any(|record| Fields::little(record).u32(12) == Ok(REPRODUCIBLE)))
    }
}

fn timestamp(seconds: u32) -> String {
    match time::OffsetDateTime::from_unix_timestamp(seconds.into()) {
        Ok(at) if !matches!(seconds, 0 | u32::MAX) => format!(
            "{}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
            at.year(),
            u8::from(at.month()),
            at.day(),
            at.hour(),
            at.minute(),
            at.second()
        ),
        _ => "none".into(),
    }
}

/// The CPU and system of .NET code compiled for a system other than Windows,
/// whose own number is mixed into the CPU's so that Windows does not load it.
fn compiled_dotnet(machine: u16) -> Option<(&'static str, &'static str)> {
    [(0x7b79, "Linux"), (0x4644, "macOS"), (0xadc4, "FreeBSD")]
        .into_iter()
        .find_map(|(mixed, system)| Some((cpu_name(machine ^ mixed)?, system)))
}

fn cpu_name(machine: u16) -> Option<&'static str> {
    Some(match machine {
        I386 => "i386",
        0x8664 => "x86_64",
        0xaa64 => "arm64",
        0x1c0 | 0x1c2 | 0x1c4 => "arm",
        0x200 => "ia64",
        0xebc => "EFI byte code",
        0x5032 => "riscv32",
        0x5064 => "riscv64",
        0x6232 => "loongarch32",
        0x6264 => "loongarch64",
        _ => return None,
    })
}

fn subsystem_name(subsystem: u16) -> String {
    match subsystem {
        1 => "native",
        2 => "Windows GUI",
        3 => "Windows console",
        5 => "OS/2 console",
        7 => "POSIX console",
        9 => "Windows CE",
        10 => "EFI application",
        11 => "EFI boot driver",
        12 => "EFI runtime driver",
        13 => "EFI ROM",
        14 => "Xbox",
        16 => "Windows boot application",
        _ => return format!("unknown ({subsystem})"),
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: &[u8] = include_bytes!("../../tests/fixtures/file-info/pe/app.exe");
    const DLL: &[u8] = include_bytes!("../../tests/fixtures/file-info/pe/answer.dll");

    fn info_of(file: &[u8]) -> Result<FormatInfo, Malformed> {
        read(&mut Source::new(std::io::Cursor::new(file.to_vec())).unwrap())
    }

    fn value(file: &[u8], label: &str) -> Result<String, Malformed> {
        let info = info_of(file)?;
        let rows = info.parts.iter().flat_map(|part| match part {
            InfoPart::Rows { rows, .. } => rows.as_slice(),
            _ => &[],
        });
        let row = rows.into_iter().find(|row| row.label == label);
        Ok(row.unwrap_or_else(|| panic!("{info:?}")).value.clone())
    }

    fn start(file: &[u8]) -> usize {
        Fields::little(file).u32(0x3c).unwrap() as usize
    }

    #[test]
    fn a_program_for_dos_is_not_one_for_windows() {
        assert!(matches(APP));
        let mut dos = APP[..64].to_vec();
        assert!(!matches(&dos));
        dos[0x3c..].fill(0xff);
        assert!(!matches(&dos));
        assert!(!matches(b"MZ"));
    }

    #[test]
    fn portable_dotnet_code_runs_on_any_cpu() {
        for (flags, cpu) in [
            (0x1_u32, "any CPU (.NET)"),
            (0x2_0003, "any CPU (.NET)"),
            (0x3, "i386"),
            (0x0, "i386"),
        ] {
            let mut file = DLL.to_vec();
            // Put the .NET header over the text of the DOS program.
            let directory = start(&file) + 24 + 96 + 14 * 8;
            file[directory..directory + 8].copy_from_slice(&[0x40, 0, 0, 0, 72, 0, 0, 0]);
            file[0x40] = 72;
            file[0x41..0x44].fill(0);
            file[0x50..0x54].copy_from_slice(&flags.to_le_bytes());
            assert_eq!(value(&file, "CPU").unwrap(), cpu, "{flags:#x}");
        }
    }

    #[test]
    fn dotnet_code_compiled_for_another_system_names_both() {
        for (machine, cpu) in [
            (0x8664_u16 ^ 0x7b79, "x86_64 (.NET for Linux)"),
            (0xaa64 ^ 0x4644, "arm64 (.NET for macOS)"),
            (0xaa64, "arm64"),
            (0x1234, "CPU 0x1234"),
        ] {
            let mut file = APP.to_vec();
            let at = start(&file) + 4;
            file[at..at + 2].copy_from_slice(&machine.to_le_bytes());
            assert_eq!(value(&file, "CPU").unwrap(), cpu);
        }
    }

    fn patched(file: &[u8], patches: &[(usize, &[u8])]) -> Vec<u8> {
        let mut file = file.to_vec();
        for (at, bytes) in patches {
            file[*at..at + bytes.len()].copy_from_slice(bytes);
        }
        file
    }

    #[test]
    fn what_is_shown_lies_where_the_file_says() {
        let mut accepted = Vec::new();
        for (what, file, patches) in [
            (
                "imports of no whole record",
                APP,
                &[(0x10c, &[1, 0][..])][..],
            ),
            ("imports with no end", APP, &[(0x10c, &[40, 0])]),
            ("an import with no name", APP, &[(0x680, &[0; 4])]),
            ("delayed imports of no whole record", APP, &[(0x16c, &[1])]),
            ("delayed imports with no end", APP, &[(0x16c, &[32])]),
            (
                "a name that runs out of its section",
                APP,
                &[(0x680, &[0xff, 0x21]), (0x7ff, b"X")],
            ),
            ("a signature past its table", APP, &[(0x124, &[8, 0])]),
            (
                "a .NET header of one byte",
                DLL,
                &[(0x160, &[0x40, 0, 0, 0, 1])],
            ),
            ("half a debug record", DLL, &[(0x124, &[27])]),
            (
                "debug records of no section",
                DLL,
                &[(0x120, &[0, 0, 0xff])],
            ),
        ] {
            assert!(info_of(file).is_ok());
            if info_of(&patched(file, patches)) != Err(Malformed) {
                accepted.push(what);
            }
        }
        assert_eq!(accepted, Vec::<&str>::new());
    }

    #[test]
    fn the_import_list_ends_at_an_empty_record() {
        // The second field an import may leave empty, its address table.
        let file = patched(APP, &[(0x684, &[0; 4])]);
        assert_eq!(value(&file, "Links").unwrap(), "3 libraries");
    }

    #[test]
    fn the_signer_comes_from_a_record_of_signed_data() {
        const X509: u8 = 1;
        let only = patched(APP, &[(0xe06, &[X509])]);
        assert_eq!(value(&only, "Signed by").unwrap(), "unreadable certificate");

        // Another record before it, whose length is no multiple of eight.
        let mut file = APP[..0xe00].to_vec();
        file.extend([12, 0, 0, 0, 0, 2, X509, 0, 1, 2, 3, 4, 0, 0, 0, 0]);
        file.extend(&APP[0xe00..]);
        let size = (file.len() - 0xe00) as u32;
        let file = patched(&file, &[(0x124, &size.to_le_bytes())]);
        assert_eq!(value(&file, "Signed by").unwrap(), "Example Corp");
        assert_eq!(value(&file, "Verified").unwrap(), "not checked");
    }

    #[test]
    fn an_image_has_at_most_96_sections() {
        const ROOM: u32 = 0x1000;
        let with_sections = |count: u8| {
            let start = start(APP);
            let table = start + 24 + 240;
            let own = usize::from(APP[start + 6]);
            let end = table + own * 40;
            let mut file = APP[..end].to_vec();
            file.extend([0; ROOM as usize]);
            file.extend(&APP[end..]);
            file[start + 6] = count;
            let places = (0..own).map(|index| table + index * 40 + 20);
            for at in places.chain([start + 24 + 112 + 4 * 8]) {
                let place = Fields::little(&file).u32(at).unwrap() + ROOM;
                file[at..at + 4].copy_from_slice(&place.to_le_bytes());
            }
            info_of(&file)
        };
        assert_eq!(with_sections(96), info_of(APP));
        assert_eq!(with_sections(97), Err(Malformed));
    }

    #[test]
    fn any_cut_is_malformed() {
        for len in start(APP) + 4..APP.len() {
            assert_eq!(info_of(&APP[..len]), Err(Malformed), "cut at {len}");
        }
    }

    #[test]
    fn a_time_that_was_left_out_is_not_shown_as_1970() {
        let mut file = APP.to_vec();
        let at = start(&file) + 8;
        for absent in [0, 0xff] {
            file[at..at + 4].fill(absent);
            assert_eq!(value(&file, "Timestamp").unwrap(), "none");
        }
    }

    #[test]
    fn a_signature_without_a_readable_certificate_says_so() {
        let mut file = APP.to_vec();
        let at = Fields::little(&file)
            .u32(start(&file) + 24 + 112 + 4 * 8)
            .unwrap() as usize;
        file[at + 9] = 0;
        assert_eq!(value(&file, "Signed by").unwrap(), "unreadable certificate");
        file.truncate(at + 100);
        assert_eq!(value(&file, "Signed by"), Err(Malformed));
    }

    #[test]
    fn a_damaged_file_never_panics() {
        for file in [APP, DLL] {
            for at in 0..file.len() {
                for byte in [0, 0x7f, 0xff] {
                    let mut damaged = file.to_vec();
                    damaged[at] = byte;
                    let _ = info_of(&damaged);
                }
            }
        }
    }
}
