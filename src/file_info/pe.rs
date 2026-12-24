//! Windows PE executables and libraries.

use super::links::{name, Links};
use super::macho::{signature::signer, Fields};
use super::{Malformed, Source};
use crate::api::schema::{FormatInfo, InfoPart, InfoRow};

const I386: u16 = 0x14c;
const LIBRARY: u16 = 0x2000;

const IMPORTS: u32 = 1;
const CERTIFICATES: u32 = 4;
const DEBUG: u32 = 6;
const DELAYED_IMPORTS: u32 = 13;
const MANAGED: u32 = 14;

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
    if let Some((address, _)) = image.directory(IMPORTS)? {
        let mut at = image.offset(address).ok_or(Malformed)?;
        loop {
            let entry = source.bytes(at, 20)?;
            let entry = Fields::little(&entry);
            let address = entry.u32(12)?;
            if address == 0 || entry.u32(16)? == 0 {
                break;
            }
            let offset = image.offset(address).ok_or(Malformed)?;
            links.push(name(source, offset)?);
            at += 20;
        }
    }
    if let Some((address, _)) = image.directory(DELAYED_IMPORTS)? {
        let mut at = image.offset(address).ok_or(Malformed)?;
        loop {
            let entry = source.bytes(at, 32)?;
            let entry = Fields::little(&entry);
            let mut address = entry.u32(4)?;
            if address == 0 {
                break;
            }
            // Old linkers wrote whole addresses here.
            if entry.u32(0)? & 1 == 0 {
                address = address.wrapping_sub(image.base);
            }
            let offset = image.offset(address).ok_or(Malformed)?;
            links.push(name(source, offset)?);
            at += 32;
        }
    }

    let cpu = if machine == I386 && image.runs_on_any_cpu(source)? {
        "any CPU (.NET)".into()
    } else if let Some((cpu, system)) = compiled_dotnet(machine) {
        format!("{cpu} (.NET for {system})")
    } else {
        cpu_name(machine).map_or_else(|| format!("CPU {machine:#x}"), str::to_owned)
    };
    let timestamp = if image.is_reproducible(source) {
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
    // Unlike every other directory, this one gives a place in the file.
    if let Some((offset, _)) = image.directory(CERTIFICATES)? {
        let len = Fields::little(&source.bytes(offset.into(), 8)?).u32(0)?;
        let len = len.checked_sub(8).ok_or(Malformed)?;
        let message = source.bytes(u64::from(offset) + 8, len.into())?;
        parts.push(InfoPart::Rows {
            title: Some("Signature".into()),
            rows: vec![InfoRow::new(
                "Signed by",
                signer(&message).unwrap_or_else(|| "unreadable certificate".into()),
            )],
        });
    }
    let mut info = FormatInfo {
        format: String::new(),
        title: format!("PE {kind}"),
        parts,
        pages: Default::default(),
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

    /// The address and size of one of the tables the header lists.
    fn directory(&self, index: u32) -> Result<Option<(u32, u32)>, Malformed> {
        let fields = Fields::little(&self.header);
        let count = if self.wide { 108 } else { 92 };
        if index >= fields.u32(count)? {
            return Ok(None);
        }
        let at = count + 4 + index as usize * 8;
        let (address, size) = (fields.u32(at)?, fields.u32(at + 4)?);
        Ok((address != 0 && size != 0).then_some((address, size)))
    }

    /// Where in the file the byte at an address in memory comes from.
    fn offset(&self, address: u32) -> Option<u64> {
        self.sections
            .iter()
            .find_map(|section| {
                let inside = address.checked_sub(section.address)?;
                (inside < section.size).then(|| u64::from(section.offset) + u64::from(inside))
            })
            .or_else(|| (address < self.headers_size).then(|| address.into()))
    }

    /// A .NET program in portable code carries a 32-bit x86 header and runs on
    /// every CPU, unless it asks for a 32-bit one.
    fn runs_on_any_cpu(&self, source: &mut Source) -> Result<bool, Malformed> {
        const PORTABLE: u32 = 0x1;
        const NEEDS_32_BIT: u32 = 0x2;
        const PREFERS_32_BIT: u32 = 0x2_0000;

        let Some((address, _)) = self.directory(MANAGED)? else {
            return Ok(false);
        };
        let offset = self.offset(address).ok_or(Malformed)?;
        let flags = Fields::little(&source.bytes(offset, 20)?).u32(16)?;
        Ok(flags & PORTABLE != 0 && (flags & NEEDS_32_BIT == 0 || flags & PREFERS_32_BIT != 0))
    }

    fn is_reproducible(&self, source: &mut Source) -> bool {
        const REPRODUCIBLE: u32 = 16;

        let Ok(Some((address, size))) = self.directory(DEBUG) else {
            return false;
        };
        let Some(entries) = self
            .offset(address)
            .and_then(|offset| source.bytes(offset, size.into()).ok())
        else {
            return false;
        };
        entries
            .chunks_exact(28)
            .any(|entry| Fields::little(entry).u32(12) == Ok(REPRODUCIBLE))
    }
}

fn timestamp(seconds: u32) -> String {
    match time::OffsetDateTime::from_unix_timestamp(seconds.into()) {
        Ok(at) if seconds != 0 => format!(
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
            file[directory..directory + 8].copy_from_slice(&[0x40, 0, 0, 0, 20, 0, 0, 0]);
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
        file[at..at + 4].fill(0);
        assert_eq!(value(&file, "Timestamp").unwrap(), "none");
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
