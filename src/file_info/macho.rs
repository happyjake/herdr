//! Mach-O executables and libraries, thin and universal.

pub(super) mod signature;

use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};

use super::{Malformed, Names, Source};
use crate::api::schema::{FormatInfo, InfoPage, InfoPart, InfoRow};
use signature::Signature;

const FAT: u32 = 0xcafe_babe;
const FAT_64: u32 = 0xcafe_babf;
const THIN: u32 = 0xfeed_face;
const THIN_64: u32 = 0xfeed_facf;
/// A Java class starts like a universal file, and its version, from 45 up,
/// stands where the number of CPUs does.
const MAX_SLICES: u32 = 44;

/// A file for two systems at once states two.
const MAX_MINIMUMS: usize = 8;

const EXECUTABLE: u32 = 2;
/// The mark `strip` leaves, a local symbol of this type.
const STRIPPED_MARK: u8 = 0x3c;

pub(super) fn matches(head: &[u8]) -> bool {
    let word = |at: usize| {
        head.get(at..at + 4)
            .map(|word| u32::from_be_bytes([word[0], word[1], word[2], word[3]]))
    };
    match word(0) {
        Some(FAT | FAT_64) => word(4).is_some_and(|count| (1..=MAX_SLICES).contains(&count)),
        Some(magic) => is_thin(magic),
        None => false,
    }
}

fn is_thin(magic: u32) -> bool {
    [THIN, THIN_64].contains(&magic) || [THIN, THIN_64].contains(&magic.swap_bytes())
}

pub(super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let head = source.bytes(0, 8)?;
    let head = Fields::big(&head);
    let magic = head.u32(0)?;
    let wide = magic == FAT_64;
    let mut links = Links::default();
    if !wide && magic != FAT {
        let slice = Slice::read(source, 0, source.size, &mut links)?;
        let format = if slice.wide {
            "Mach-O 64-bit"
        } else {
            "Mach-O 32-bit"
        };
        return Ok(info(format, &[slice], links.names));
    }
    let count = head.u32(4)?;
    if !(1..=MAX_SLICES).contains(&count) {
        return Err(Malformed);
    }
    let entry = if wide { 32 } else { 20 };
    let index = source.bytes(8, u64::from(count) * entry)?;
    let slices = index
        .chunks_exact(entry as usize)
        .map(|arch| {
            let arch = Fields::big(arch);
            let (offset, size) = if wide {
                (arch.u64(8)?, arch.u64(16)?)
            } else {
                (arch.u32(8)?.into(), arch.u32(12)?.into())
            };
            let end = offset.checked_add(size).ok_or(Malformed)?;
            if size < 8 || end > source.size {
                return Err(Malformed);
            }
            if source.bytes(offset, 8)? == *b"!<arch>\n" {
                return Ok(Slice::static_library(arch.u32(0)?, arch.u32(4)?));
            }
            Slice::read(source, offset, size, &mut links)
        })
        .collect::<Result<Vec<_>, Malformed>>()?;
    Ok(info("Mach-O universal", &slices, links.names))
}

/// The libraries all slices load, each once.
#[derive(Default)]
struct Links {
    names: Names,
    /// A hash of each, which stays small where the names would not.
    seen: HashSet<u64>,
}

impl Links {
    fn add(&mut self, name: &[u8]) {
        let mut hasher = DefaultHasher::new();
        name.hash(&mut hasher);
        if self.seen.insert(hasher.finish()) {
            self.names.push(name);
        }
    }
}

/// What one CPU's part of the file holds.
struct Slice {
    cpu: String,
    kind: &'static str,
    wide: bool,
    loads: Option<Loads>,
}

/// What a slice's load commands say.
struct Loads {
    minimum: Vec<String>,
    build_id: Option<String>,
    stripped: bool,
    signature: Option<Signature>,
}

impl Slice {
    /// A static library holds object files, which carry none of the rest.
    fn static_library(cpu: u32, subtype: u32) -> Self {
        Self {
            cpu: cpu_name(cpu, subtype),
            kind: "static library",
            wide: false,
            loads: None,
        }
    }

    fn read(
        source: &mut Source,
        start: u64,
        size: u64,
        links: &mut Links,
    ) -> Result<Self, Malformed> {
        let mut at = |offset: u64, len: u64| {
            if offset.checked_add(len).ok_or(Malformed)? > size {
                return Err(Malformed);
            }
            source.bytes(start.checked_add(offset).ok_or(Malformed)?, len)
        };
        let header = at(0, 28)?;
        let magic = Fields::big(&header).u32(0)?;
        if !is_thin(magic) {
            return Err(Malformed);
        }
        let big = [THIN, THIN_64].contains(&magic);
        let header = Fields {
            bytes: &header,
            big,
        };
        let wide = header.u32(0)? == THIN_64;
        let filetype = header.u32(12)?;
        let commands = at(if wide { 32 } else { 28 }, header.u32(20)?.into())?;

        let mut minimum = Vec::new();
        let mut build_id = None;
        let mut symbols = None;
        let mut locals = None;
        let mut signature = None;
        let mut rest = commands.as_slice();
        for _ in 0..header.u32(16)? {
            let fields = Fields { bytes: rest, big };
            let (command, length) = (fields.u32(0)?, fields.u32(4)? as usize);
            if length < 8 || length > rest.len() {
                return Err(Malformed);
            }
            let (body, after) = rest.split_at(length);
            rest = after;
            let fields = Fields { bytes: body, big };
            match command {
                // LC_SEGMENT, LC_SEGMENT_64: a file cut short ends inside one.
                0x1 | 0x19 => {
                    let (offset, len) = if command == 0x1 {
                        (fields.u32(32)?.into(), fields.u32(36)?.into())
                    } else {
                        (fields.u64(40)?, fields.u64(48)?)
                    };
                    if offset.checked_add(len).is_none_or(|end| end > size) {
                        return Err(Malformed);
                    }
                }
                // LC_SYMTAB
                0x2 => symbols = Some((fields.u32(8)?, fields.u32(12)?)),
                // LC_DYSYMTAB
                0xb => locals = Some((fields.u32(8)?, fields.u32(12)?, fields.u32(20)?)),
                // LC_LOAD_DYLIB and its weak, reexported, lazy and upward forms
                0xc | 0x8000_0018 | 0x8000_001f | 0x20 | 0x8000_0023 => {
                    let start = fields.u32(8)? as usize;
                    // The name follows the command's own fields and ends in it.
                    if start < 24 {
                        return Err(Malformed);
                    }
                    let name = body.get(start..).ok_or(Malformed)?;
                    let end = name.iter().position(|&byte| byte == 0);
                    links.add(&name[..end.ok_or(Malformed)?]);
                }
                // LC_UUID
                0x1b => build_id = Some(uuid(body.get(8..24).ok_or(Malformed)?)),
                // LC_CODE_SIGNATURE
                0x1d => signature = Some((fields.u32(8)?, fields.u32(12)?)),
                // LC_VERSION_MIN_MACOSX, _IPHONEOS, _TVOS and _WATCHOS
                0x24 | 0x25 | 0x2f | 0x30 => {
                    let platform = match command {
                        0x24 => 1,
                        0x25 => 2,
                        0x2f => 3,
                        _ => 4,
                    };
                    minimum.push(minimum_os(platform, fields.u32(8)?));
                }
                // LC_BUILD_VERSION
                0x32 => minimum.push(minimum_os(fields.u32(8)?, fields.u32(12)?)),
                _ => {}
            }
            if minimum.len() > MAX_MINIMUMS {
                return Err(Malformed);
            }
        }
        // A command that was left unread may be the signature.
        if !rest.is_empty() {
            return Err(Malformed);
        }

        let stripped = match (symbols, locals) {
            (None | Some((_, 0)), _) => true,
            (Some(_), None) => false,
            (Some((table, _)), Some((first, count, exported))) => {
                // An executable keeps one export, the name of its own header.
                let only_exports = match count {
                    0 => true,
                    1 => {
                        let entry = if wide { 16 } else { 12 };
                        let mark = u64::from(table) + u64::from(first) * entry + 4;
                        at(mark, 1)? == [STRIPPED_MARK]
                    }
                    _ => false,
                };
                only_exports && (filetype != EXECUTABLE || exported <= 1)
            }
        };
        let signature = signature
            .map(|(offset, len)| {
                Signature::read(|from, count| {
                    if from.checked_add(count).ok_or(Malformed)? > u64::from(len) {
                        return Err(Malformed);
                    }
                    at(u64::from(offset) + from, count)
                })
            })
            .transpose()?;
        Ok(Self {
            cpu: cpu_name(header.u32(4)?, header.u32(8)?),
            kind: kind_name(filetype),
            wide,
            loads: Some(Loads {
                minimum,
                build_id,
                stripped,
                signature,
            }),
        })
    }
}

fn info(format: &str, slices: &[Slice], links: Names) -> FormatInfo {
    let kind = slices.first().map_or("file", |slice| slice.kind);
    let cpus: Vec<_> = slices.iter().map(|slice| slice.cpu.as_str()).collect();
    let mut rows = vec![
        InfoRow::new("Format", format),
        InfoRow::new("Type", across(slices, |slice| slice.kind.into())),
        InfoRow::new("CPU", cpus.join(" · ")),
    ];
    let mut parts = Vec::new();
    let mut pages = std::collections::BTreeMap::new();
    let loaded: Vec<_> = slices
        .iter()
        .filter_map(|slice| Some((slice.cpu.as_str(), slice.loads.as_ref()?)))
        .collect();
    if !loaded.is_empty() {
        let each = |value: &dyn Fn(&Loads) -> String| {
            join(loaded.iter().map(|(cpu, loads)| (*cpu, value(loads))))
        };
        rows.push(InfoRow::new(
            "Minimum OS",
            each(&|loads| {
                if loads.minimum.is_empty() {
                    "not stated".into()
                } else {
                    loads.minimum.join(" · ")
                }
            }),
        ));
        rows.push(match links.total {
            0 => InfoRow::new("Links", "none"),
            1 => InfoRow::new("Links", "1 library").to("links"),
            count => InfoRow::new("Links", format!("{count} libraries")).to("links"),
        });
        for (cpu, loads) in &loaded {
            if let Some(build_id) = &loads.build_id {
                let label = if slices.len() == 1 {
                    "Build ID".into()
                } else {
                    format!("Build ID ({cpu})")
                };
                rows.push(InfoRow::new(label, build_id).mono());
            }
        }
        let yes_no = |yes: bool| if yes { "yes" } else { "no" }.to_owned();
        rows.push(InfoRow::new(
            "Stripped",
            each(&|loads| yes_no(loads.stripped)),
        ));

        let mut signature = vec![InfoRow::new(
            "Signed by",
            each(&|loads| match &loads.signature {
                Some(signature) => signature.signer.clone(),
                None => "not signed".into(),
            }),
        )];
        let signatures = || {
            loaded
                .iter()
                .filter_map(|(_, loads)| loads.signature.as_ref())
        };
        // A name alone would read as a promise that the signature holds.
        if signatures().any(|signature| signature.named) {
            signature.push(InfoRow::new("Verified", "not checked"));
        }
        if signatures().next().is_some() {
            signature.push(InfoRow::new(
                "Hardened runtime",
                each(&|loads| yes_no(loads.signature.as_ref().is_some_and(|sig| sig.hardened))),
            ));
        }
        parts.push(InfoPart::Rows {
            title: Some("Signature".into()),
            rows: signature,
        });
        if links.total > 0 {
            pages.insert(
                "links".to_owned(),
                InfoPage {
                    title: "Links".into(),
                    parts: vec![links.into_list(None)],
                },
            );
        }
    }
    parts.insert(0, InfoPart::Rows { title: None, rows });
    FormatInfo {
        format: String::new(),
        title: format!("Mach-O {kind}"),
        parts,
        pages,
    }
}

fn across(slices: &[Slice], value: impl Fn(&Slice) -> String) -> String {
    join(
        slices
            .iter()
            .map(|slice| (slice.cpu.as_str(), value(slice))),
    )
}

/// One value when every CPU agrees, else each CPU's own.
fn join<'a>(values: impl Iterator<Item = (&'a str, String)>) -> String {
    let values: Vec<_> = values.collect();
    match values.as_slice() {
        [(_, first), rest @ ..] if rest.iter().all(|(_, value)| value == first) => first.clone(),
        _ => values
            .iter()
            .map(|(cpu, value)| format!("{value} ({cpu})"))
            .collect::<Vec<_>>()
            .join(" · "),
    }
}

fn cpu_name(cpu: u32, subtype: u32) -> String {
    // The top byte of a subtype holds flags.
    match (cpu, subtype & 0x00ff_ffff) {
        (0x7, _) => "i386".into(),
        (0x0100_0007, 8) => "x86_64h".into(),
        (0x0100_0007, 3) => "x86_64".into(),
        (0xc, 9) => "armv7".into(),
        (0xc, 11) => "armv7s".into(),
        (0xc, 12) => "armv7k".into(),
        (0x0100_000c, 2) => "arm64e".into(),
        (0x0100_000c, 0 | 1) => "arm64".into(),
        (0x0100_000c, 3) => "arm64.x1".into(),
        (0x0100_000c, 12) => "arm64e.x1".into(),
        (0x0200_000c, _) => "arm64_32".into(),
        (0x12, _) => "ppc".into(),
        (0x0100_0012, _) => "ppc64".into(),
        // A newer CPU of a known family must not pass for the plain one.
        (0x0100_0007, other) => format!("x86_64 (subtype {other})"),
        (0xc, other) => format!("arm (subtype {other})"),
        (0x0100_000c, other) => format!("arm64 (subtype {other})"),
        (cpu, _) => format!("CPU {cpu:#x}"),
    }
}

fn kind_name(filetype: u32) -> &'static str {
    match filetype {
        1 => "object file",
        EXECUTABLE => "executable",
        4 => "core dump",
        6 => "library",
        7 => "dynamic linker",
        8 => "bundle",
        9 => "library stub",
        10 => "debug symbols",
        11 => "kernel extension",
        12 => "kernel collection",
        _ => "file",
    }
}

fn minimum_os(platform: u32, version: u32) -> String {
    let name = match platform {
        1 => "macOS",
        2 => "iOS",
        3 => "tvOS",
        4 => "watchOS",
        5 => "bridgeOS",
        6 => "Mac Catalyst",
        7 => "iOS Simulator",
        8 => "tvOS Simulator",
        9 => "watchOS Simulator",
        10 => "DriverKit",
        11 => "visionOS",
        12 => "visionOS Simulator",
        _ => "unknown OS",
    };
    let (major, minor, patch) = (version >> 16, version >> 8 & 0xff, version & 0xff);
    if patch == 0 {
        format!("{name} {major}.{minor}")
    } else {
        format!("{name} {major}.{minor}.{patch}")
    }
}

fn uuid(bytes: &[u8]) -> String {
    let mut text = String::new();
    for (index, byte) in bytes.iter().enumerate() {
        if [4, 6, 8, 10].contains(&index) {
            text.push('-');
        }
        text.push_str(&format!("{byte:02X}"));
    }
    text
}

/// Integers in a file's own byte order.
#[derive(Clone, Copy)]
pub(super) struct Fields<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) big: bool,
}

impl<'a> Fields<'a> {
    fn big(bytes: &'a [u8]) -> Self {
        Self { bytes, big: true }
    }

    pub(super) fn little(bytes: &'a [u8]) -> Self {
        Self { bytes, big: false }
    }

    fn array<const N: usize>(self, at: usize) -> Result<[u8; N], Malformed> {
        at.checked_add(N)
            .and_then(|end| self.bytes.get(at..end)?.try_into().ok())
            .ok_or(Malformed)
    }

    pub(super) fn u16(self, at: usize) -> Result<u16, Malformed> {
        let bytes = self.array(at)?;
        Ok(if self.big {
            u16::from_be_bytes(bytes)
        } else {
            u16::from_le_bytes(bytes)
        })
    }

    pub(super) fn u32(self, at: usize) -> Result<u32, Malformed> {
        let bytes = self.array(at)?;
        Ok(if self.big {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        })
    }

    pub(super) fn u64(self, at: usize) -> Result<u64, Malformed> {
        let bytes = self.array(at)?;
        Ok(if self.big {
            u64::from_be_bytes(bytes)
        } else {
            u64::from_le_bytes(bytes)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cpu_is_named_with_its_subtype_and_without_its_flags() {
        for (cpu, subtype, name) in [
            (0x0100_0007, 3, "x86_64"),
            (0x0100_000c, 0, "arm64"),
            (0x0100_000c, 0x8000_0002, "arm64e"),
            (0x0100_000c, 0x8000_000c, "arm64e.x1"),
            (0x0100_000c, 19, "arm64 (subtype 19)"),
            (0x63, 0, "CPU 0x63"),
        ] {
            assert_eq!(cpu_name(cpu, subtype), name);
        }
    }

    #[test]
    fn a_big_endian_slice_reads_in_its_own_byte_order() {
        let mut file: Vec<u8> = [THIN, 0x12, 0, 6, 1, 16, 0, 0x24, 16, 0x000a_0401, 0]
            .iter()
            .flat_map(|word: &u32| word.to_be_bytes())
            .collect();
        assert!(matches(&file));
        let slice = |file: &[u8]| {
            let mut source = Source::new(std::io::Cursor::new(file.to_vec())).unwrap();
            read(&mut source)
        };
        let info = slice(&file).unwrap();
        let InfoPart::Rows { rows, .. } = &info.parts[0] else {
            panic!("{info:?}");
        };
        let values: Vec<_> = rows.iter().map(|row| row.value.as_str()).collect();
        assert_eq!(
            values,
            [
                "Mach-O 32-bit",
                "library",
                "ppc",
                "macOS 10.4.1",
                "none",
                "yes"
            ]
        );
        file.pop();
        assert_eq!(slice(&file), Err(Malformed));
    }

    #[test]
    fn a_universal_static_library_names_its_cpus() {
        let mut file: Vec<u8> = [FAT, 2, 0x0100_0007, 3, 48, 8, 0, 0x0100_000c, 0, 56, 8, 0]
            .iter()
            .flat_map(|word: &u32| word.to_be_bytes())
            .collect();
        file.extend_from_slice(b"!<arch>\n!<arch>\n");
        let info = read(&mut Source::new(std::io::Cursor::new(file)).unwrap()).unwrap();
        assert_eq!(info.title, "Mach-O static library");
        assert_eq!(info.parts.len(), 1);
        assert!(info.pages.is_empty());
    }

    #[test]
    fn a_universal_file_counts_its_own_cpus() {
        // The same static library for every CPU, so that each one reads well.
        let universal = |count: u32| {
            let start = 8 + count * 20;
            let mut file: Vec<u8> = [FAT, count]
                .into_iter()
                .chain((0..count).flat_map(|_| [0x0100_000c, 0, start, 8, 0]))
                .flat_map(u32::to_be_bytes)
                .collect();
            file.extend_from_slice(b"!<arch>\n");
            read(&mut Source::new(std::io::Cursor::new(file)).unwrap())
        };
        assert!(universal(1).is_ok());
        assert!(universal(MAX_SLICES).is_ok());
        assert_eq!(universal(0), Err(Malformed));
        assert_eq!(universal(MAX_SLICES + 1), Err(Malformed));
    }
}
