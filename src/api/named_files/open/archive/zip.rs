use std::borrow::Cow;
use std::io::{self, Read, Seek, SeekFrom};

use super::{Entry, Parsed, Sink, Source, Stop};

const END: usize = 22;
const LOCAL: u64 = 30;
const CENTRAL: u64 = 46;
/// The most a search for one entry reads past the sniffed bytes. An archive
/// with a larger index is not one of the packages this looks for.
const SEARCH_BYTES: u64 = 1024 * 1024;
const ENCRYPTED_FLAG: u16 = 1;
const UTF8_FLAG: u16 = 1 << 11;
const CP437_HIGH: [char; 128] = [
    'Ç', 'ü', 'é', 'â', 'ä', 'à', 'å', 'ç', 'ê', 'ë', 'è', 'ï', 'î', 'ì', 'Ä', 'Å', 'É', 'æ', 'Æ',
    'ô', 'ö', 'ò', 'û', 'ù', 'ÿ', 'Ö', 'Ü', '¢', '£', '¥', '₧', 'ƒ', 'á', 'í', 'ó', 'ú', 'ñ', 'Ñ',
    'ª', 'º', '¿', '⌐', '¬', '½', '¼', '¡', '«', '»', '░', '▒', '▓', '│', '┤', '╡', '╢', '╖', '╕',
    '╣', '║', '╗', '╝', '╜', '╛', '┐', '└', '┴', '┬', '├', '─', '┼', '╞', '╟', '╚', '╔', '╩', '╦',
    '╠', '═', '╬', '╧', '╨', '╤', '╥', '╙', '╘', '╒', '╓', '╫', '╪', '┘', '┌', '█', '▄', '▌', '▐',
    '▀', 'α', 'ß', 'Γ', 'π', 'Σ', 'σ', 'µ', 'τ', 'Φ', 'Θ', 'Ω', 'δ', '∞', 'φ', 'ε', '∩', '≡', '±',
    '≥', '≤', '⌠', '⌡', '÷', '≈', '°', '∙', '·', '√', 'ⁿ', '²', '■', '\u{00a0}',
];

/// Where an entry's content is, and how to read it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Place {
    local: u64,
    pub(crate) packed: u64,
    size: u64,
    pub(crate) method: u16,
    pub(crate) encrypted: bool,
}

/// The packed bytes of an entry [`walk`] found in the same file.
pub(crate) fn packed<'a, R: Read + Seek>(
    reader: &'a mut R,
    place: &Place,
) -> io::Result<io::Take<&'a mut R>> {
    let mut header = [0; LOCAL as usize];
    reader.seek(SeekFrom::Start(place.local))?;
    reader.read_exact(&mut header)?;
    // The walk checked that all of this lies before the index.
    let names = u64::from(le16(&header, 26)) + u64::from(le16(&header, 28));
    reader.seek(SeekFrom::Start(place.local + LOCAL + names))?;
    Ok(reader.take(place.packed))
}

struct Directory {
    start: u64,
    end: u64,
    count: u64,
}

/// Whether the index of a zip names an entry, wherever in the index it is.
/// An index past the search limit answers no, as a damaged one does.
pub(in super::super) fn holds(
    reader: impl Read + Seek,
    prefix: &[u8],
    size: u64,
    entry: &[u8],
) -> bool {
    let mut source = Source {
        reader,
        prefix,
        size,
        left: SEARCH_BYTES,
        position: 0,
    };
    find(&mut source, |name| name == entry).unwrap_or(false)
}

/// Whether the index names an entry that `wanted` takes. Reads the index alone,
/// within the source's limit.
pub(crate) fn find(
    source: &mut Source<'_, impl Read + Seek>,
    wanted: impl Fn(&[u8]) -> bool,
) -> Parsed<bool> {
    let directory = directory(source)?;
    let len = directory.end - directory.start;
    if len > source.available(directory.start) {
        return Err(Stop::Limit);
    }
    // The limit just checked bounds this allocation.
    let mut index = vec![0; len as usize];
    source.read_at(directory.start, &mut index)?;
    let mut rest = index.as_slice();
    for _ in 0..directory.count {
        let header = rest.get(..CENTRAL as usize).ok_or(Stop::Invalid)?;
        if header[..4] != *b"PK\x01\x02" {
            return Err(Stop::Invalid);
        }
        let name_end = CENTRAL as usize + usize::from(le16(header, 28));
        let end = name_end + usize::from(le16(header, 30)) + usize::from(le16(header, 32));
        // A record the index cuts short names nothing.
        let next = rest.get(end..).ok_or(Stop::Invalid)?;
        if rest.get(CENTRAL as usize..name_end).is_some_and(&wanted) {
            return Ok(true);
        }
        rest = next;
    }
    Ok(false)
}

/// Hand over every entry of the index. Whether the sink wanted no more.
pub(crate) fn walk<S: Sink>(
    mut source: Source<'_, impl Read + Seek>,
    sink: &mut S,
) -> Parsed<bool> {
    let directory = directory(&mut source)?;
    sink.total(directory.count);
    let mut at = directory.start;
    for _ in 0..directory.count {
        if sink.full() {
            return Ok(true);
        }
        let meta = at
            .checked_add(CENTRAL)
            .filter(|&end| end <= directory.end)
            .ok_or(Stop::Invalid)?;
        let mut header = [0; CENTRAL as usize];
        source.read_at(at, &mut header)?;
        if header[..4] != *b"PK\x01\x02" {
            return Err(Stop::Invalid);
        }
        let name_len = usize::from(le16(&header, 28));
        let extra_len = usize::from(le16(&header, 30));
        let meta_len = name_len + extra_len + usize::from(le16(&header, 32));
        at = meta
            .checked_add(meta_len as u64)
            .filter(|&end| end <= directory.end)
            .ok_or(Stop::Invalid)?;
        if name_len == 0 {
            return Err(Stop::Invalid);
        }
        let mut fields = vec![0; meta_len];
        source.read_at(meta, &mut fields)?;
        let name = &fields[..name_len];
        let mut size = u64::from(le32(&header, 24));
        let mut compressed = u64::from(le32(&header, 20));
        let mut local = u64::from(le32(&header, 42));
        let mut disk = u32::from(le16(&header, 34));
        let mut modified_ms = None;
        let mut unicode_name = None;
        let mut name_crc = None;
        let mut zip64 = false;
        let mut extra = &fields[name_len..name_len + extra_len];
        while !extra.is_empty() {
            let head = extra.get(..4).ok_or(Stop::Invalid)?;
            let end = 4 + usize::from(le16(head, 2));
            let data = extra.get(4..end).ok_or(Stop::Invalid)?;
            extra = &extra[end..];
            match le16(head, 0) {
                0x0001 if !zip64 => {
                    let mut data = data;
                    for field in [&mut size, &mut compressed, &mut local] {
                        if *field == u64::from(u32::MAX) {
                            *field = le64(data.get(..8).ok_or(Stop::Invalid)?, 0);
                            data = &data[8..];
                        }
                    }
                    if disk == u32::from(u16::MAX) {
                        disk = le32(data.get(..4).ok_or(Stop::Invalid)?, 0);
                    }
                    zip64 = true;
                }
                0x5455 if data.len() >= 5 && data[0] & 1 != 0 => {
                    modified_ms = Some(i64::from(le32(data, 1) as i32) * 1000);
                }
                0x7075 if unicode_name.is_none() => {
                    unicode_name = unicode_path(data, name, &mut name_crc);
                }
                _ => {}
            }
        }
        if disk != 0 || (!zip64 && [size, compressed, local].contains(&u64::from(u32::MAX))) {
            return Err(Stop::Invalid);
        }
        validate_local(&mut source, local, compressed, directory.start)?;
        let modified_ms = modified_ms.or_else(|| dos_date(le16(&header, 14), le16(&header, 12)));
        let attributes = le32(&header, 38);
        let dir =
            name.ends_with(b"/") || attributes & 0x10 != 0 || attributes >> 16 & 0xf000 == 0x4000;
        let stored = unicode_name.map_or(name, str::as_bytes);
        let name = unicode_name.map_or_else(
            || decode_name(name, le16(&header, 8), S::NAME_BYTES),
            Cow::Borrowed,
        );
        let entry = Entry {
            // Some writers on Windows use the separator of their own paths.
            backslashes: header[5] == 0 && !name.contains('/'),
            name: &name,
            stored,
            dir,
            size,
            packed: Some(compressed),
            modified_ms: modified_ms.map(i128::from),
        };
        let flags = le16(&header, 8);
        sink.place(Place {
            local,
            packed: compressed,
            size,
            method: le16(&header, 10),
            encrypted: flags & ENCRYPTED_FLAG != 0,
        });
        if !sink.push(entry)? {
            return Ok(true);
        }
    }
    if at != directory.end {
        // A central-directory digital signature can follow the entries.
        let remaining = directory.end - at;
        if remaining < 6 {
            return Err(Stop::Invalid);
        }
        let mut signature = [0; 6];
        source.read_at(at, &mut signature)?;
        if signature[..4] != *b"PK\x05\x05" || remaining != 6 + u64::from(le16(&signature, 4)) {
            return Err(Stop::Invalid);
        }
    }
    Ok(false)
}

/// Where the index starts, which is where the entries end.
pub(crate) fn index_start(source: &mut Source<'_, impl Read + Seek>) -> Parsed<u64> {
    Ok(directory(source)?.start)
}

/// One entry's content. More than `most` bytes are a limit, whatever size the
/// index states, and a content of another size than stated is not valid.
pub(crate) fn content(
    source: &mut Source<'_, impl Read + Seek>,
    place: Place,
    most: u64,
) -> Parsed<Vec<u8>> {
    if place.encrypted {
        return Err(Stop::Invalid);
    }
    if place.size > most {
        return Err(Stop::Limit);
    }
    // Leaves the source where the names end and the content starts.
    let mut header = [0; LOCAL as usize];
    source.read_at(place.local, &mut header)?;
    source.position += u64::from(le16(&header, 26)) + u64::from(le16(&header, 28));
    let packed = source.take(place.packed);
    let mut bytes = Vec::new();
    match place.method {
        0 => packed.take(most + 1).read_to_end(&mut bytes)?,
        8 => flate2::read::DeflateDecoder::new(packed)
            .take(most + 1)
            .read_to_end(&mut bytes)?,
        _ => return Err(Stop::Invalid),
    };
    match bytes.len() as u64 {
        len if len > most => Err(Stop::Limit),
        len if len == place.size => Ok(bytes),
        _ => Err(Stop::Invalid),
    }
}

pub(crate) fn decode_name(name: &[u8], flags: u16, most: usize) -> Cow<'_, str> {
    if flags & UTF8_FLAG != 0 {
        String::from_utf8_lossy(&name[..name.len().min(most)])
    } else if let Ok(name) = std::str::from_utf8(name) {
        Cow::Borrowed(name)
    } else if let Some(text) = chinese(name, most) {
        Cow::Owned(text)
    } else {
        Cow::Owned(
            name.iter()
                .take(most)
                .map(|&byte| {
                    if byte.is_ascii() {
                        char::from(byte)
                    } else {
                        CP437_HIGH[usize::from(byte - 128)]
                    }
                })
                .collect(),
        )
    }
}

/// A name in GB18030, which Windows writes in China without a word about it, up
/// to the character that reaches `most` bytes. At least one character has to be
/// a common Chinese one. In code page 437 its two bytes are lines, Greek letters,
/// or signs side by side, which no name is made of.
fn chinese(name: &[u8], most: usize) -> Option<String> {
    let (mut rest, mut common) = (name, false);
    while let [lead, others @ ..] = rest {
        common |= (0xb0..=0xf7).contains(lead) && others.first() >= Some(&0xa1);
        rest = rest.get(gb18030_len(rest)..)?;
    }
    if !common {
        return None;
    }
    let mut text = encoding_rs::GB18030
        .decode_without_bom_handling_and_without_replacement(name)?
        .into_owned();
    text.truncate(text.ceil_char_boundary(most));
    Some(text)
}

/// How many bytes the first character of these takes, if they are GB18030.
fn gb18030_len(bytes: &[u8]) -> usize {
    match bytes {
        [..=0x80, ..] | [_] | [] => 1,
        [_, b'0'..=b'9', ..] => 4,
        _ => 2,
    }
}

/// Turn the backslashes that divide a stored path into slashes. In Chinese a
/// character can hold the byte of one, and `text`, the path read from these
/// bytes, then has fewer.
pub(crate) fn divide_at_backslashes(stored: &mut [u8], text: &str) {
    let backslashes = |bytes: &[u8]| bytes.iter().filter(|&&byte| byte == b'\\').count();
    let chinese = backslashes(stored) != backslashes(text.as_bytes());
    let mut at = 0;
    while at < stored.len() {
        let len = if chinese {
            gb18030_len(&stored[at..])
        } else {
            1
        };
        if stored[at] == b'\\' {
            stored[at] = b'/';
        }
        at += len;
    }
}

fn unicode_path<'a>(data: &'a [u8], name: &[u8], name_crc: &mut Option<u32>) -> Option<&'a str> {
    let [1, a, b, c, d, path @ ..] = data else {
        return None;
    };
    let path = std::str::from_utf8(path)
        .ok()
        .filter(|path| !path.is_empty())?;
    let crc = name_crc.get_or_insert_with(|| {
        let mut crc = flate2::Crc::new();
        crc.update(name);
        crc.sum()
    });
    (*crc == u32::from_le_bytes([*a, *b, *c, *d])).then_some(path)
}

fn validate_local(
    source: &mut Source<'_, impl Read + Seek>,
    at: u64,
    compressed: u64,
    directory: u64,
) -> Parsed<()> {
    let header_end = at
        .checked_add(LOCAL)
        .filter(|&end| end <= directory)
        .ok_or(Stop::Invalid)?;
    let mut header = [0; LOCAL as usize];
    source.read_at(at, &mut header)?;
    let data = header_end.checked_add(u64::from(le16(&header, 26)) + u64::from(le16(&header, 28)));
    if header[..4] != *b"PK\x03\x04"
        || data
            .and_then(|start| start.checked_add(compressed))
            .is_none_or(|end| end > directory)
    {
        return Err(Stop::Invalid);
    }
    Ok(())
}

fn directory(source: &mut Source<'_, impl Read + Seek>) -> Parsed<Directory> {
    let len = source.size.min(END as u64 + u64::from(u16::MAX)) as usize;
    let start = source.size - len as u64;
    let mut tail = vec![0; len];
    source.read_at(start, &mut tail)?;
    // Prefer the outer record when a comment contains an EOCD of its own.
    for (offset, record) in tail.windows(END).enumerate() {
        if record[..4] == *b"PK\x05\x06"
            && offset + END + usize::from(le16(record, 20)) == tail.len()
        {
            match end_record(source, start + offset as u64, record) {
                Ok(directory) => return Ok(directory),
                Err(Stop::Invalid) => continue,
                Err(stop) => return Err(stop),
            }
        }
    }
    Err(Stop::Invalid)
}

fn end_record(
    source: &mut Source<'_, impl Read + Seek>,
    at: u64,
    record: &[u8],
) -> Parsed<Directory> {
    let zip64_disks = match (le16(record, 4), le16(record, 6)) {
        (0, 0) => false,
        (u16::MAX, u16::MAX) => true,
        _ => return Err(Stop::Invalid),
    };
    if le16(record, 8) != le16(record, 10) {
        return Err(Stop::Invalid);
    }
    let count = u64::from(le16(record, 10));
    let bytes = u64::from(le32(record, 12));
    let start = u64::from(le32(record, 16));
    let (start, bytes, count, end) = if !zip64_disks && start.checked_add(bytes) == Some(at) {
        (start, bytes, count, at)
    } else {
        // ZIP64 writers can leave the classic fields populated when they fit.
        let (start64, bytes64, count64, end) = zip64_end(source, at)?;
        if (start != u64::from(u32::MAX) && start != start64)
            || (bytes != u64::from(u32::MAX) && bytes != bytes64)
            || (count != u64::from(u16::MAX) && count != count64)
        {
            return Err(Stop::Invalid);
        }
        (start64, bytes64, count64, end)
    };
    if start.checked_add(bytes) != Some(end) || count > bytes / CENTRAL {
        return Err(Stop::Invalid);
    }
    Ok(Directory { start, end, count })
}

fn zip64_end(source: &mut Source<'_, impl Read + Seek>, at: u64) -> Parsed<(u64, u64, u64, u64)> {
    let locator_at = at.checked_sub(20).ok_or(Stop::Invalid)?;
    let mut locator = [0; 20];
    source.read_at(locator_at, &mut locator)?;
    if locator[..4] != *b"PK\x06\x07" || le32(&locator, 4) != 0 || le32(&locator, 16) != 1 {
        return Err(Stop::Invalid);
    }
    let at = le64(&locator, 8);
    if at.checked_add(56).is_none_or(|end| end > locator_at) {
        return Err(Stop::Invalid);
    }
    let mut record = [0; 56];
    source.read_at(at, &mut record)?;
    let record_size = le64(&record, 4);
    let count = le64(&record, 32);
    if record[..4] != *b"PK\x06\x06"
        || record_size < 44
        || at
            .checked_add(12)
            .and_then(|head| head.checked_add(record_size))
            != Some(locator_at)
        || le32(&record, 16) != 0
        || le32(&record, 20) != 0
        || le64(&record, 24) != count
    {
        return Err(Stop::Invalid);
    }
    Ok((le64(&record, 48), le64(&record, 40), count, at))
}

pub(crate) fn dos_date(date: u16, clock: u16) -> Option<i64> {
    let year = 1980 + i32::from(date >> 9);
    let month = time::Month::try_from(((date >> 5) & 15) as u8).ok()?;
    let date = time::Date::from_calendar_date(year, month, (date & 31) as u8).ok()?;
    let stamp = date
        .with_hms(
            (clock >> 11) as u8,
            ((clock >> 5) & 63) as u8,
            ((clock & 31) * 2) as u8,
        )
        .ok()?;
    Some(stamp.assume_utc().unix_timestamp() * 1000)
}

// Callers supply the fixed record above or a slice checked to contain the field.
fn le16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn le32(bytes: &[u8], at: usize) -> u32 {
    u32::from(le16(bytes, at)) | u32::from(le16(bytes, at + 2)) << 16
}

fn le64(bytes: &[u8], at: usize) -> u64 {
    u64::from(le32(bytes, at)) | u64::from(le32(bytes, at + 4)) << 32
}
