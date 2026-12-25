//! RAR, versions 4 and 5: a chain of blocks, each a header and the content it
//! packs. Only the headers are read.
//!
//! Written from the published descriptions of the two formats. The code that
//! unpacks RAR has a licence of its own, and none of it is used here.

use std::borrow::Cow;

use super::fields::{utf16, windows_time, Fields};
use super::{zip, Entry, File, Parsed, Sink as _, Stop, Tree};

const START_4: &[u8] = b"Rar!\x1a\x07\0";
const START_5: &[u8] = b"Rar!\x1a\x07\x01\0";
/// The longest header of version 5, by the format's own rule.
const MAX_HEADER_5: u64 = 2 * 1024 * 1024;

pub(crate) fn matches(head: &[u8]) -> bool {
    head.starts_with(START_4) || head.starts_with(START_5)
}

pub(super) fn walk(mut file: File, tree: &mut Tree) -> Parsed<bool> {
    let mut start = [0; START_5.len()];
    file.read_at(0, &mut start[..START_4.len()])?;
    if start.starts_with(START_4) {
        walk_4(file, tree)
    } else {
        walk_5(file, tree)
    }
}

/// Where the block after one starts, by the lengths of its header and content.
fn after(at: u64, header: u64, content: u64) -> Parsed<u64> {
    at.checked_add(header)
        .and_then(|end| end.checked_add(content))
        .ok_or(Stop::Invalid)
}

fn walk_4(mut file: File, tree: &mut Tree) -> Parsed<bool> {
    let mut at = START_4.len() as u64;
    // Set by a file that starts or goes on in another volume.
    let mut cut = false;
    // Before version 3 no block marked the end.
    while at != file.size() {
        let mut header = vec![0; 7];
        file.read_at(at, &mut header)?;
        let mut fields = Fields(&header[2..]);
        let (kind, flags, len) = (fields.u8()?, fields.u16()?, fields.u16()?);
        if !(0x72..=0x7b).contains(&kind) || len < 7 {
            return Err(Stop::Invalid);
        }
        header.resize(usize::from(len), 0);
        file.read_at(at, &mut header)?;
        let mut fields = Fields(&header[7..]);
        let mut content = 0;
        match kind {
            0x73 if flags & 0x80 != 0 => return Err(Stop::Encrypted),
            0x7b => return Ok(cut || flags & 1 != 0),
            // A file, or something about one or the archive in the same shape.
            0x74 | 0x7a => {
                let mut packed = u64::from(fields.u32()?);
                let mut size = u64::from(fields.u32()?);
                // The system and the checksum.
                fields.take(5)?;
                let (clock, date) = (fields.u16()?, fields.u16()?);
                // The version and the method.
                fields.take(2)?;
                let name_len = fields.u16()?;
                fields.take(4)?;
                if flags & 0x100 != 0 {
                    packed |= u64::from(fields.u32()?) << 32;
                    size |= u64::from(fields.u32()?) << 32;
                }
                content = packed;
                if kind == 0x74 {
                    let (name, stored) = name_4(fields.take(name_len.into())?, flags & 0x200 != 0);
                    if name.is_empty() {
                        return Err(Stop::Invalid);
                    }
                    cut |= flags & 3 != 0;
                    tree.push(Entry {
                        name: &name,
                        stored: &stored,
                        // The separator on every system.
                        backslashes: true,
                        dir: flags & 0xe0 == 0xe0,
                        size,
                        packed: Some(packed),
                        modified_ms: zip::dos_date(date, clock).map(i128::from),
                    })?;
                }
            }
            _ if flags & 0x8000 != 0 => content = fields.u32()?.into(),
            _ => {}
        }
        at = after(at, len.into(), content)?;
    }
    Ok(cut)
}

/// A name as text, and the bytes that tell it from others.
fn name_4(name: &[u8], unicode: bool) -> (Cow<'_, str>, Cow<'_, [u8]>) {
    if !unicode {
        let text = zip::decode_name(name, 0, Tree::NAME_BYTES);
        return (text, name.into());
    }
    let Some(end) = name.iter().position(|&byte| byte == 0) else {
        return (String::from_utf8_lossy(name), name.into());
    };
    let (text, stored) = utf16(wide_name(&name[..end], &name[end + 1..]));
    (text.into(), stored.into())
}

/// A name in UTF-16, written as its differences from the `plain` name before
/// it: two bits for each step, four steps to a byte, and the bytes they need.
fn wide_name(plain: &[u8], coded: &[u8]) -> Vec<u16> {
    let mut coded = coded.iter().map(|&byte| u16::from(byte));
    let mut wide = Vec::new();
    let mut read = || -> Option<()> {
        // The upper byte that most characters of the name share.
        let upper = coded.next()? << 8;
        loop {
            let steps = coded.next()?;
            for shift in [6, 4, 2, 0] {
                let next = coded.next()?;
                match steps >> shift & 3 {
                    0 => wide.push(next),
                    1 => wide.push(upper | next),
                    2 => wide.push(coded.next()? << 8 | next),
                    _ => {
                        // A run of the plain name, moved by an offset or not.
                        let moved = (next & 0x80 != 0).then(|| coded.next());
                        let run = plain.iter().skip(wide.len()).map(|&byte| u16::from(byte));
                        let run = run.take(usize::from(next & 0x7f) + 2);
                        match moved {
                            Some(by) => {
                                let by = by?;
                                wide.extend(run.map(|byte| upper | (byte + by) & 0xff));
                            }
                            None => wide.extend(run),
                        }
                    }
                }
            }
        }
    };
    // The name ends where its bytes do.
    let _ = read();
    wide
}

fn walk_5(mut file: File, tree: &mut Tree) -> Parsed<bool> {
    let mut at = START_5.len() as u64;
    let mut cut = false;
    loop {
        // The checksum, then the header's length in at most three bytes. No
        // block is shorter than this.
        let mut start = [0; 7];
        file.read_at(at, &mut start)?;
        let mut fields = Fields(&start[4..]);
        let len = number(&mut fields)?;
        if len == 0 || len > MAX_HEADER_5 {
            return Err(Stop::Invalid);
        }
        let head = (start.len() - fields.0.len()) as u64;
        let mut header = vec![0; len as usize];
        file.read_at(at + head, &mut header)?;
        let mut fields = Fields(&header);
        let (kind, flags) = (number(&mut fields)?, number(&mut fields)?);
        let extra = if flags & 1 != 0 {
            number(&mut fields)?
        } else {
            0
        };
        let content = if flags & 2 != 0 {
            number(&mut fields)?
        } else {
            0
        };
        match kind {
            2 => {
                cut |= flags & 0x18 != 0;
                push_5(fields, extra, content, tree)?;
            }
            4 => return Err(Stop::Encrypted),
            5 => return Ok(cut || number(&mut fields)? & 1 != 0),
            _ => {}
        }
        at = after(at + head, len, content)?;
    }
}

fn push_5(mut fields: Fields<'_>, extra: u64, packed: u64, tree: &mut Tree) -> Parsed<()> {
    let flags = number(&mut fields)?;
    let size = number(&mut fields)?;
    let _attributes = number(&mut fields)?;
    let mut modified_ms = None;
    if flags & 2 != 0 {
        modified_ms = Some(i128::from(fields.u32()?) * 1000);
    }
    if flags & 4 != 0 {
        let _checksum = fields.u32()?;
    }
    let (_method, _system) = (number(&mut fields)?, number(&mut fields)?);
    let len = number(&mut fields)?;
    let name = fields.take(len)?;
    if name.is_empty() {
        return Err(Stop::Invalid);
    }
    // Records after the name, the last bytes of the header.
    let skipped = (fields.0.len() as u64).checked_sub(extra);
    fields.take(skipped.ok_or(Stop::Invalid)?)?;
    tree.push(Entry {
        name: &String::from_utf8_lossy(name),
        stored: name,
        backslashes: false,
        dir: flags & 1 != 0,
        // A file packed from a stream does not tell its size.
        size: if flags & 8 != 0 { u64::MAX } else { size },
        packed: Some(packed),
        modified_ms: modified_ms.or_else(|| modified_5(fields)),
    })?;
    Ok(())
}

/// The time of the last change, when a record holds it. One that does not
/// read tells no time.
fn modified_5(mut records: Fields<'_>) -> Option<i128> {
    while !records.0.is_empty() {
        let len = number(&mut records).ok()?;
        let mut record = Fields(records.take(len).ok()?);
        if number(&mut record).ok()? != 3 {
            continue;
        }
        let flags = number(&mut record).ok()?;
        return match flags & 3 {
            2 => record.u64().ok().map(windows_time),
            3 => record.u32().ok().map(|time| i128::from(time) * 1000),
            _ => None,
        };
    }
    None
}

/// A number of seven bits a byte, the lowest first.
fn number(fields: &mut Fields<'_>) -> Parsed<u64> {
    let mut number = 0;
    for shift in (0..64).step_by(7) {
        let byte = fields.u8()?;
        number |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(number);
        }
    }
    Err(Stop::Invalid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(name: &[u8], unicode: bool) -> (String, Vec<u8>) {
        let (text, stored) = name_4(name, unicode);
        (text.into(), stored.into())
    }

    #[test]
    fn a_version_4_name_reads_in_each_of_its_writings() {
        assert_eq!(shown(b"a\x82", false), ("aé".into(), b"a\x82".to_vec()));
        let chinese = b"\xb1\xb1\x81\\";
        assert_eq!(shown(chinese, false), ("北乗".into(), chinese.to_vec()));
        let utf8 = "дом.txt".as_bytes();
        assert_eq!(shown(utf8, true), ("дом.txt".into(), utf8.to_vec()));
        // Three letters that share an upper byte, then a run of the plain name.
        let coded = b"???.txt\0\x04\x57\x34\x3e\x3c\x02";
        assert_eq!(shown(coded, true).0, "дом.txt");
        // A plain letter, two whole characters, and a run moved by one.
        let coded = b"a??xyz\0\x04\x2b\x61\x2d\x4e\x87\x65\x81\x01";
        assert_eq!(shown(coded, true).0, "a中文\u{479}\u{47a}\u{47b}");
        // Names that differ in a lone half of a pair show the same.
        let [one, other] =
            [b"?\0\0\x80\x00\xd8", b"?\0\0\x80\x01\xd8"].map(|name| shown(name, true));
        assert_eq!((one.0.as_str(), other.0.as_str()), ("\u{fffd}", "\u{fffd}"));
        assert_ne!(one.1, other.1);
        // So does the character that stands for them, which is stored too.
        let shown_as = shown(b"?\0\0\x80\xfd\xff", true);
        assert_eq!(shown_as, ("\u{fffd}".into(), "\u{fffd}".into()));
        // One that ends inside a step keeps what was read.
        assert_eq!(shown(b"ab\0\x04\x00\x61", true).0, "a");
        assert_eq!(shown(b"ab\0", true).0, "");
    }

    #[test]
    fn a_number_ends_within_ten_bytes() {
        let read = |bytes: &[u8]| number(&mut Fields(bytes));
        assert_eq!(read(b"\x05"), Ok(5));
        assert_eq!(read(b"\x80\x01"), Ok(128));
        assert_eq!(read(&[0xff; 9]), Err(Stop::Invalid));
        assert_eq!(read(&[[0x80; 10], [0; 10]].concat()), Err(Stop::Invalid));
    }

    #[test]
    fn a_version_5_time_can_be_in_a_record() {
        let record = |bytes: &[u8]| modified_5(Fields(bytes));
        assert_eq!(record(b"\x02\x09\x00\x06\x03\x03\x01\0\0\0"), Some(1000));
        let mut windows = b"\x0a\x03\x02".to_vec();
        windows.extend(116_444_736_010_000_000_u64.to_le_bytes());
        assert_eq!(record(&windows), Some(1000));
        // Only the time of the last read, and a record past the header.
        assert_eq!(record(b"\x06\x03\x09\x01\0\0\0"), None);
        assert_eq!(record(b"\x46\x03\x03\x01\0\0\0"), None);
    }
}
