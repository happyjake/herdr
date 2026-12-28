//! The binary form: objects that name each other by number, a table of their
//! offsets, and a trailer that says where the table is.

use super::{too_deep, Container, Malformed, Node, Room, EPOCH};

/// The older and newer binary versions are other formats.
pub(super) const MAGIC: &[u8] = b"bplist00";
const TRAILER_BYTES: usize = 32;

pub(super) fn read(bytes: &[u8], room: &mut Room) -> Result<Option<Node>, Malformed> {
    let trailer_at = bytes.len().checked_sub(TRAILER_BYTES).ok_or(Malformed)?;
    let trailer = &bytes[trailer_at..];
    let (offset_size, reference_size) = (trailer[6].into(), trailer[7].into());
    if !(1..=8).contains(&offset_size) || !(1..=8).contains(&reference_size) {
        return Err(Malformed);
    }
    let count = index(&trailer[8..16])?;
    let top = index(&trailer[16..24])?;
    let table_at = index(&trailer[24..32])?;
    let table_len = count.checked_mul(offset_size).ok_or(Malformed)?;
    let table = bytes[..trailer_at]
        .get(table_at..)
        .and_then(|rest| rest.get(..table_len))
        .ok_or(Malformed)?;
    let mut objects = Objects {
        bytes: bytes.get(..table_at).ok_or(Malformed)?,
        table,
        offset_size,
        reference_size,
        open: Vec::new(),
        room,
    };
    objects.value(top)
}

struct Objects<'a> {
    /// Everything before the offset table.
    bytes: &'a [u8],
    table: &'a [u8],
    offset_size: usize,
    reference_size: usize,
    /// The containers around the object being read, by number.
    open: Vec<usize>,
    room: &'a mut Room,
}

impl<'a> Objects<'a> {
    /// `None` when there was no room for the object.
    fn value(&mut self, object: usize) -> Result<Option<Node>, Malformed> {
        let (marker, at) = self.marker(object)?;
        let low = marker & 0x0f;
        let sized = |max: u8| {
            (low <= max)
                .then(|| self.slice(at, 1 << low))
                .ok_or(Malformed)?
        };
        Ok(match marker >> 4 {
            0x0 => match low {
                0x0 => self.room.value(Node::default()),
                0x8 => self.room.value(Node::Scalar(false.into())),
                0x9 => self.room.value(Node::Scalar(true.into())),
                _ => return Err(Malformed),
            },
            0x1 => {
                let bytes = sized(4)?;
                let number = big_endian(bytes);
                // Only the longer forms have a sign.
                let number = match bytes.len() {
                    8 => i128::from(number as u64 as i64),
                    _ => number as i128,
                };
                self.room.integer(number, "")
            }
            0x2 => match *sized(3)? {
                [a, b, c, d] => self.room.real(f32::from_be_bytes([a, b, c, d]).into(), ""),
                [a, b, c, d, e, f, g, h] => self
                    .room
                    .real(f64::from_be_bytes([a, b, c, d, e, f, g, h]), ""),
                _ => return Err(Malformed),
            },
            0x3 => {
                let bytes = sized(3)?;
                let seconds = f64::from_bits(big_endian(bytes) as u64);
                if low != 3 || !seconds.is_finite() {
                    return Err(Malformed);
                }
                // The cast stops at the ends of the range.
                self.room
                    .date((seconds.floor() as i64).saturating_add(EPOCH))
            }
            0x4 => {
                let (len, at) = self.len(low, at)?;
                self.slice(at, len)?;
                self.room.data(len)
            }
            0x5 | 0x6 => {
                let text = self.text(object)?;
                self.room.text(text)
            }
            0x8 => {
                let id = big_endian(self.slice(at, usize::from(low) + 1)?);
                self.room
                    .reference(i128::try_from(id).map_err(|_| Malformed)?, self.open.len())
            }
            0xa | 0xc => {
                let (len, at) = self.len(low, at)?;
                self.container(object, at, len, false)?
            }
            0xd => {
                let (len, at) = self.len(low, at)?;
                self.container(object, at, len, true)?
            }
            _ => return Err(Malformed),
        })
    }

    fn container(
        &mut self,
        object: usize,
        at: usize,
        len: usize,
        dictionary: bool,
    ) -> Result<Option<Node>, Malformed> {
        // A container inside itself has no end.
        if self.open.contains(&object) {
            return Err(Malformed);
        }
        let size = len.checked_mul(self.reference_size).ok_or(Malformed)?;
        let first = self.slice(at, size)?;
        let second = if dictionary {
            self.slice(at + size, size)?
        } else {
            first
        };
        match self.room.container(self.open.len()) {
            Container::Open => {}
            Container::NoRoom => return Ok(None),
            Container::TooDeep => return Ok(too_deep(self.room)),
        }
        self.open.push(object);
        let mut entries = Vec::new();
        let mut items = Vec::new();
        let references = first
            .chunks_exact(self.reference_size)
            .zip(second.chunks_exact(self.reference_size));
        for (key, value) in references {
            if !self
                .room
                .next_item(!entries.is_empty() || !items.is_empty())
            {
                break;
            }
            let key = if dictionary {
                let key = self.text(index(key)?)?;
                if !self.room.key(&key) {
                    break;
                }
                Some(key)
            } else {
                None
            };
            let Some(value) = self.value(index(value)?)? else {
                break;
            };
            match key {
                Some(key) => {
                    entries.push((key, value));
                }
                None => items.push(value),
            }
            if self.room.full {
                break;
            }
        }
        self.open.pop();
        Ok(Some(if dictionary {
            Node::Object(entries)
        } else {
            Node::Array(items)
        }))
    }

    fn text(&self, object: usize) -> Result<String, Malformed> {
        let (marker, at) = self.marker(object)?;
        let (len, at) = self.len(marker & 0x0f, at)?;
        match marker >> 4 {
            0x5 => Ok(String::from_utf8_lossy(self.slice(at, len)?).into_owned()),
            0x6 => {
                let bytes = self.slice(at, len.checked_mul(2).ok_or(Malformed)?)?;
                let units = bytes
                    .chunks_exact(2)
                    .map(|unit| u16::from_be_bytes([unit[0], unit[1]]));
                Ok(char::decode_utf16(units)
                    .map(|ch| ch.unwrap_or(char::REPLACEMENT_CHARACTER))
                    .collect())
            }
            _ => Err(Malformed),
        }
    }

    /// An object's marker, and where what follows it starts.
    fn marker(&self, object: usize) -> Result<(u8, usize), Malformed> {
        let entry = object.checked_mul(self.offset_size).ok_or(Malformed)?;
        let entry = self
            .table
            .get(entry..)
            .and_then(|rest| rest.get(..self.offset_size))
            .ok_or(Malformed)?;
        let at = index(entry)?;
        // Objects lie between the magic and the offset table.
        if at < MAGIC.len() {
            return Err(Malformed);
        }
        let marker = *self.bytes.get(at).ok_or(Malformed)?;
        Ok((marker, at + 1))
    }

    /// The count in a marker, or in the integer that follows it, and where the
    /// contents start.
    fn len(&self, low: u8, at: usize) -> Result<(usize, usize), Malformed> {
        if low != 0x0f {
            return Ok((low.into(), at));
        }
        let marker = self.slice(at, 1)?[0];
        if !(0x10..=0x13).contains(&marker) {
            return Err(Malformed);
        }
        let size = 1 << (marker & 0x0f);
        Ok((index(self.slice(at + 1, size)?)?, at + 1 + size))
    }

    fn slice(&self, at: usize, len: usize) -> Result<&'a [u8], Malformed> {
        self.bytes
            .get(at..)
            .and_then(|rest| rest.get(..len))
            .ok_or(Malformed)
    }
}

/// At most 16 bytes as one number.
fn big_endian(bytes: &[u8]) -> u128 {
    bytes
        .iter()
        .fold(0, |number, byte| number << 8 | u128::from(*byte))
}

fn index(bytes: &[u8]) -> Result<usize, Malformed> {
    usize::try_from(big_endian(bytes)).map_err(|_| Malformed)
}
