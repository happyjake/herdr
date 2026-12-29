//! Java class files.

use super::{display, Malformed, Source};
use crate::api::schema::{FormatInfo, InfoPart, InfoRow};

const MAGIC: [u8; 4] = [0xca, 0xfe, 0xba, 0xbe];
/// The first version. A universal Mach-O file starts with the same four bytes
/// and has its number of CPUs here, which is never this high.
const FIRST_VERSION: u16 = 45;
/// The minor version of a class that uses a release's preview features.
const PREVIEW: u16 = 0xffff;

pub(super) fn matches(head: &[u8]) -> bool {
    head.starts_with(&MAGIC)
        && head
            .get(6..8)
            .is_some_and(|major| u16::from_be_bytes([major[0], major[1]]) >= FIRST_VERSION)
}

pub(super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    // The counts in a class keep a real one far below what one read may hold.
    let file = source.bytes(0, source.size)?;
    let mut rest = Bytes(&file);
    rest.take(4)?;
    let (minor, major) = (rest.u16()?, rest.u16()?);
    let constants = constants(&mut rest)?;
    rest.take(2)?;
    let class = class_name(&constants, rest.u16()?)?;
    // Only `java.lang.Object` and a module's description have no super class.
    let super_class = match rest.u16()? {
        0 => "none".into(),
        index => class_name(&constants, index)?,
    };
    let interfaces = rest.u16()?;
    rest.take(usize::from(interfaces) * 2)?;
    let fields = members(&mut rest)?;
    let methods = members(&mut rest)?;
    attributes(&mut rest)?;
    // Counts that lie would end the walk early and leave some of these out.
    if !rest.0.is_empty() {
        return Err(Malformed);
    }
    Ok(FormatInfo {
        format: String::new(),
        title: "Java class".into(),
        parts: vec![InfoPart::Rows {
            title: None,
            rows: vec![
                InfoRow::new("Class", class),
                InfoRow::new("Super class", super_class),
                InfoRow::new("Java version", java_version(major, minor)),
                InfoRow::new("Fields", fields.to_string()),
                InfoRow::new("Methods", methods.to_string()),
            ],
        }],
        pages: Default::default(),
        media: None,
    })
}

/// The constants a class's name is found through.
enum Constant<'a> {
    Text(&'a [u8]),
    Class(u16),
    Other,
}

fn constants<'a>(rest: &mut Bytes<'a>) -> Result<Vec<Constant<'a>>, Malformed> {
    let count = usize::from(rest.u16()?);
    // Index 0 stands for no constant.
    let mut constants = vec![Constant::Other];
    while constants.len() < count {
        let tag = rest.take(1)?[0];
        let constant = match tag {
            1 => {
                let len = rest.u16()?;
                Constant::Text(rest.take(len.into())?)
            }
            7 => Constant::Class(rest.u16()?),
            3..=6 | 8..=12 | 15..=20 => {
                rest.take(match tag {
                    5 | 6 => 8,
                    8 | 16 | 19 | 20 => 2,
                    15 => 3,
                    _ => 4,
                })?;
                Constant::Other
            }
            _ => return Err(Malformed),
        };
        constants.push(constant);
        // A long and a double take two places.
        if matches!(tag, 5 | 6) {
            constants.push(Constant::Other);
        }
    }
    Ok(constants)
}

fn class_name(constants: &[Constant], index: u16) -> Result<String, Malformed> {
    let Some(Constant::Class(name)) = constants.get(usize::from(index)) else {
        return Err(Malformed);
    };
    match constants.get(usize::from(*name)) {
        Some(Constant::Text(name)) => Ok(display(name).replace('/', ".")),
        _ => Err(Malformed),
    }
}

/// Walk the fields or the methods, and count them.
fn members(rest: &mut Bytes) -> Result<u16, Malformed> {
    let count = rest.u16()?;
    for _ in 0..count {
        rest.take(6)?;
        attributes(rest)?;
    }
    Ok(count)
}

fn attributes(rest: &mut Bytes) -> Result<(), Malformed> {
    for _ in 0..rest.u16()? {
        rest.take(2)?;
        let len = u32::from_be_bytes(rest.array()?);
        rest.take(len as usize)?;
    }
    Ok(())
}

fn java_version(major: u16, minor: u16) -> String {
    let release = match major {
        45..=48 => format!("1.{}", major - 44),
        _ => (major - 44).to_string(),
    };
    let preview = if minor == PREVIEW {
        " with preview features"
    } else {
        ""
    };
    format!("{release}{preview} (class file {major}.{minor})")
}

/// What is left of the file to read, in its big-endian order.
struct Bytes<'a>(&'a [u8]);

impl<'a> Bytes<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], Malformed> {
        let (taken, rest) = self.0.split_at_checked(len).ok_or(Malformed)?;
        self.0 = rest;
        Ok(taken)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], Malformed> {
        self.take(N)?.try_into().map_err(|_| Malformed)
    }

    fn u16(&mut self) -> Result<u16, Malformed> {
        Ok(u16::from_be_bytes(self.array()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_class_is_told_from_a_universal_executable_by_its_version() {
        assert!(matches(b"\xca\xfe\xba\xbe\x00\x03\x00\x2d"));
        assert!(matches(b"\xca\xfe\xba\xbe\xff\xff\x00\x41"));
        assert!(!matches(b"\xca\xfe\xba\xbe\x00\x00\x00\x02"));
        assert!(!matches(b"\xca\xfe\xba\xbe\x00\x00"));
    }

    #[test]
    fn a_class_version_names_its_java_release() {
        for (major, minor, version) in [
            (45, 3, "1.1 (class file 45.3)"),
            (48, 0, "1.4 (class file 48.0)"),
            (49, 0, "5 (class file 49.0)"),
            (52, 0, "8 (class file 52.0)"),
            (
                65,
                PREVIEW,
                "21 with preview features (class file 65.65535)",
            ),
        ] {
            assert_eq!(java_version(major, minor), version);
        }
    }

    #[test]
    fn a_class_that_goes_on_after_its_end_is_malformed() {
        let mut file =
            include_bytes!("../../tests/fixtures/file-info/class/Counter.class").to_vec();
        let mut read = |methods: u8| {
            // The low byte of the count of methods.
            file[0x474] = methods;
            read(&mut Source::new(std::io::Cursor::new(file.clone())).unwrap())
        };
        assert!(read(9).is_ok());
        // The eighth method then passes for the class's own attributes.
        assert_eq!(read(7), Err(Malformed));
    }

    #[test]
    fn a_class_cut_anywhere_is_malformed() {
        let file = include_bytes!("../../tests/fixtures/file-info/class/Counter.class");
        let read = |len: usize| {
            read(&mut Source::new(std::io::Cursor::new(file[..len].to_vec())).unwrap())
        };
        assert!(read(file.len()).is_ok());
        for len in 0..file.len() {
            assert_eq!(read(len), Err(Malformed), "cut at {len}");
        }
    }
}
