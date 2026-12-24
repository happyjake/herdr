//! WOFF2: every table in one Brotli stream, the outlines in a form of their own.

use super::{inflate, is_held, skip, Tables, Tag, WANTED};
use crate::file_info::{Malformed, Source};

/// The tables a directory names by number. The number 63 is followed by a tag.
const KNOWN: [&Tag; 63] = [
    b"cmap", b"head", b"hhea", b"hmtx", b"maxp", b"name", b"OS/2", b"post", b"cvt ", b"fpgm",
    b"glyf", b"loca", b"prep", b"CFF ", b"VORG", b"EBDT", b"EBLC", b"gasp", b"hdmx", b"kern",
    b"LTSH", b"PCLT", b"VDMX", b"vhea", b"vmtx", b"BASE", b"GDEF", b"GPOS", b"GSUB", b"EBSC",
    b"JSTF", b"MATH", b"CBDT", b"CBLC", b"COLR", b"CPAL", b"SVG ", b"sbix", b"acnt", b"avar",
    b"bdat", b"bloc", b"bsln", b"cvar", b"fdsc", b"feat", b"fmtx", b"fvar", b"gvar", b"hsty",
    b"just", b"lcar", b"mort", b"morx", b"opbd", b"prop", b"trak", b"Zapf", b"Silf", b"Glat",
    b"Gloc", b"Feat", b"Sill",
];
const HEADER: u64 = 48;
/// The longest a directory entry gets: flags, a tag and two lengths.
const MAX_ENTRY: u64 = 15;

struct Entry {
    tag: Tag,
    transformed: bool,
    /// The table's length in the stream.
    len: u64,
}

pub(super) fn tables(source: &mut Source) -> Result<Tables, Malformed> {
    let header = source.bytes(0, HEADER)?;
    let mut header = Bytes(&header);
    header.take(8)?;
    let length = header.u32()?;
    let count = header.u16()?;
    header.take(6)?;
    let packed = u64::from(header.u32()?);
    if u64::from(length) > source.size || count == 0 {
        return Err(Malformed);
    }
    let most = (u64::from(count) * MAX_ENTRY).min(source.size - HEADER);
    let directory = source.bytes(HEADER, most)?;
    let mut rest = Bytes(&directory);
    let entries = (0..count)
        .map(|_| Entry::read(&mut rest))
        .collect::<Result<Vec<_>, _>>()?;
    let start = HEADER + (directory.len() - rest.0.len()) as u64;
    let stream = super::read_long(source, start, packed)?;

    let mut stream = brotli_decompressor::Decompressor::new(stream.as_slice(), 64 * 1024);
    let mut tables = Tables::default();
    let mut transformed = Vec::new();
    for entry in entries {
        let wanted = WANTED.contains(&&entry.tag) && !tables.contains_key(&entry.tag);
        if !wanted || !is_held(&entry.tag, entry.len)? {
            skip(&mut stream, entry.len)?;
            continue;
        }
        tables.insert(entry.tag, inflate(&mut stream, entry.len)?);
        if entry.transformed {
            transformed.push(entry.tag);
        }
    }
    if transformed.contains(b"hmtx") {
        let hhea = tables.get(b"hhea").ok_or(Malformed)?;
        let metrics = Bytes(hhea.get(34..).ok_or(Malformed)?).u16()?;
        let advances = advances(tables.get(b"hmtx").ok_or(Malformed)?, metrics)?;
        tables.insert(*b"hmtx", advances);
    }
    if transformed.contains(b"glyf") {
        let (glyf, loca) = outlines(tables.get(b"glyf").ok_or(Malformed)?)?;
        tables.insert(*b"glyf", glyf);
        tables.insert(*b"loca", loca);
        // The offsets rebuilt here are the long form, whatever they were.
        let head = tables.get_mut(b"head").ok_or(Malformed)?;
        head.get_mut(50..52)
            .ok_or(Malformed)?
            .copy_from_slice(&[0, 1]);
    }
    Ok(tables)
}

impl Entry {
    fn read(bytes: &mut Bytes) -> Result<Self, Malformed> {
        let flags = bytes.u8()?;
        let tag = match KNOWN.get(usize::from(flags & 63)) {
            Some(tag) => **tag,
            None => bytes.take(4)?.try_into().map_err(|_| Malformed)?,
        };
        // For these two the number 3 means as they are; for all others 0 does.
        let transformed = match &tag {
            b"glyf" | b"loca" => flags >> 6 != 3,
            _ => flags >> 6 != 0,
        };
        let mut len = bytes.base128()?;
        if transformed {
            len = bytes.base128()?;
        }
        Ok(Self {
            tag,
            transformed,
            len: len.into(),
        })
    }
}

/// An `hmtx` table with the advances of a transformed one. Its side bearings,
/// which no picture needs, are zero.
fn advances(table: &[u8], metrics: u16) -> Result<Vec<u8>, Malformed> {
    let mut table = Bytes(table);
    table.u8()?;
    let advances = table.take(usize::from(metrics) * 2)?;
    Ok(advances
        .chunks_exact(2)
        .flat_map(|advance| [advance[0], advance[1], 0, 0])
        .collect())
}

/// Plain `glyf` and long `loca` tables from a transformed `glyf`. The bounding
/// boxes and instructions, which no picture needs, are left out.
fn outlines(table: &[u8]) -> Result<(Vec<u8>, Vec<u8>), Malformed> {
    let mut table = Bytes(table);
    table.take(4)?;
    let glyphs = table.u16()?;
    table.take(2)?;
    let mut lengths = [0; 5];
    for len in &mut lengths {
        *len = table.u32()? as usize;
    }
    // The bounding boxes' and the instructions' lengths.
    table.take(8)?;
    let mut stream = |at: usize| table.take(lengths[at]).map(Bytes);
    let mut contours = stream(0)?;
    let mut points = stream(1)?;
    let mut flags = stream(2)?;
    let mut places = stream(3)?;
    let mut composites = stream(4)?;

    let mut glyf = Vec::new();
    let mut loca = vec![0; 4];
    for _ in 0..glyphs {
        let count = contours.u16()?;
        if count > 0 {
            glyf.extend_from_slice(&count.to_be_bytes());
            glyf.extend_from_slice(&[0; 8]);
        }
        match count {
            0 => {}
            0xffff => composite(&mut composites, &mut places, &mut glyf)?,
            0x8000.. => return Err(Malformed),
            _ => simple(count, &mut points, &mut flags, &mut places, &mut glyf)?,
        }
        let end = u32::try_from(glyf.len()).map_err(|_| Malformed)?;
        loca.extend_from_slice(&end.to_be_bytes());
    }
    Ok((glyf, loca))
}

fn simple(
    contours: u16,
    points: &mut Bytes,
    flags: &mut Bytes,
    places: &mut Bytes,
    glyf: &mut Vec<u8>,
) -> Result<(), Malformed> {
    let mut count = 0_u16;
    for _ in 0..contours {
        count = count.checked_add(points.short()?).ok_or(Malformed)?;
        let last = count.checked_sub(1).ok_or(Malformed)?;
        glyf.extend_from_slice(&last.to_be_bytes());
    }
    // No instructions.
    glyf.extend_from_slice(&[0; 2]);
    let flags = flags.take(count.into())?;
    // The first bit says that a point is on the curve. Without the others
    // each step is a whole word.
    glyf.extend(flags.iter().map(|flag| u8::from(flag & 0x80 == 0)));
    let mut down = Vec::with_capacity(flags.len() * 2);
    for flag in flags {
        let (x, y) = step(flag & 0x7f, places)?;
        glyf.extend_from_slice(&x.to_be_bytes());
        down.extend_from_slice(&y.to_be_bytes());
    }
    glyf.append(&mut down);
    // The length of the instructions left out.
    places.short()?;
    Ok(())
}

/// The way from one point to the next.
fn step(flag: u8, places: &mut Bytes) -> Result<(i16, i16), Malformed> {
    let flag = u16::from(flag);
    let signed = |positive: u16, value: u16| {
        if positive & 1 == 1 {
            value as i16
        } else {
            (value as i16).wrapping_neg()
        }
    };
    let mut byte = || places.u8().map(u16::from);
    Ok(match flag {
        0..=9 => (0, signed(flag, ((flag & 14) << 7) + byte()?)),
        10..=19 => (signed(flag, (((flag - 10) & 14) << 7) + byte()?), 0),
        20..=83 => {
            let (high, low) = (flag - 20, byte()?);
            (
                signed(flag, 1 + (high & 0x30) + (low >> 4)),
                signed(flag >> 1, 1 + ((high & 0x0c) << 2) + (low & 0x0f)),
            )
        }
        84..=119 => {
            let high = flag - 84;
            (
                signed(flag, 1 + ((high / 12) << 8) + byte()?),
                signed(flag >> 1, 1 + (((high % 12) >> 2) << 8) + byte()?),
            )
        }
        120..=123 => {
            let (first, middle, last) = (byte()?, byte()?, byte()?);
            (
                signed(flag, (first << 4) + (middle >> 4)),
                signed(flag >> 1, ((middle & 0x0f) << 8) + last),
            )
        }
        _ => {
            let x = (byte()? << 8) + byte()?;
            (signed(flag, x), signed(flag >> 1, (byte()? << 8) + byte()?))
        }
    })
}

/// A glyph made of others is stored as it is in a plain table.
fn composite(
    composites: &mut Bytes,
    places: &mut Bytes,
    glyf: &mut Vec<u8>,
) -> Result<(), Malformed> {
    const WORDS: u16 = 1;
    const SCALE: u16 = 1 << 3;
    const MORE: u16 = 1 << 5;
    const TWO_SCALES: u16 = 1 << 6;
    const MATRIX: u16 = 1 << 7;
    const INSTRUCTIONS: u16 = 1 << 8;
    let mut instructions = false;
    loop {
        let flags = composites.u16()?;
        instructions |= flags & INSTRUCTIONS != 0;
        let scale = if flags & SCALE != 0 {
            2
        } else if flags & TWO_SCALES != 0 {
            4
        } else if flags & MATRIX != 0 {
            8
        } else {
            0
        };
        let rest = 2 + if flags & WORDS != 0 { 4 } else { 2 } + scale;
        glyf.extend_from_slice(&flags.to_be_bytes());
        glyf.extend_from_slice(composites.take(rest)?);
        if flags & MORE == 0 {
            break;
        }
    }
    if instructions {
        places.short()?;
    }
    Ok(())
}

/// Bytes read from the front.
struct Bytes<'a>(&'a [u8]);

impl<'a> Bytes<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], Malformed> {
        let (taken, rest) = self.0.split_at_checked(len).ok_or(Malformed)?;
        self.0 = rest;
        Ok(taken)
    }

    fn u8(&mut self) -> Result<u8, Malformed> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, Malformed> {
        let bytes = self.take(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> Result<u32, Malformed> {
        Ok((u32::from(self.u16()?) << 16) | u32::from(self.u16()?))
    }

    /// `UIntBase128`: seven bits a byte, no leading zeros.
    fn base128(&mut self) -> Result<u32, Malformed> {
        let mut value = 0_u32;
        for index in 0..5 {
            let byte = self.u8()?;
            if (index == 0 && byte == 0x80) || value >> 25 != 0 {
                return Err(Malformed);
            }
            value = (value << 7) | u32::from(byte & 0x7f);
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(Malformed)
    }

    /// `255UInt16`: one byte for a small number, else up to three.
    fn short(&mut self) -> Result<u16, Malformed> {
        Ok(match self.u8()? {
            253 => self.u16()?,
            254 => u16::from(self.u8()?) + 506,
            255 => u16::from(self.u8()?) + 253,
            byte => byte.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_of_each_length_are_read() {
        for (bytes, value) in [
            (&[0x3f][..], Ok(63)),
            (&[0x81, 0x00], Ok(128)),
            (&[0x8f, 0xff, 0xff, 0xff, 0x7f], Ok(u32::MAX)),
            (&[0x9f, 0xff, 0xff, 0xff, 0x7f], Err(Malformed)),
            (&[0x80, 0x01], Err(Malformed)),
            (&[0x81], Err(Malformed)),
        ] {
            assert_eq!(Bytes(bytes).base128(), value, "{bytes:x?}");
        }
        for (bytes, value) in [
            (&[252][..], Ok(252)),
            (&[255, 0], Ok(253)),
            (&[254, 0], Ok(506)),
            (&[253, 2, 1], Ok(513)),
            (&[253, 2], Err(Malformed)),
        ] {
            assert_eq!(Bytes(bytes).short(), value, "{bytes:x?}");
        }
    }

    #[test]
    fn a_step_of_each_form_is_read() {
        for (flag, bytes, way) in [
            (0, &[5][..], (0, -5)),
            (3, &[5], (0, 261)),
            (11, &[7], (7, 0)),
            (12, &[7], (-263, 0)),
            (23, &[0x21], (3, 2)),
            (20 + 0x3c, &[0x21], (-51, -50)),
            (87, &[1, 2], (2, 3)),
            (119, &[1, 2], (514, 515)),
            (123, &[0x12, 0x34, 0x56], (0x123, 0x456)),
            (127, &[0x12, 0x34, 0x01, 0x02], (0x1234, 0x102)),
        ] {
            assert_eq!(step(flag, &mut Bytes(bytes)), Ok(way), "{flag}");
        }
        assert_eq!(step(127, &mut Bytes(&[1, 2, 3])), Err(Malformed));
    }
}
