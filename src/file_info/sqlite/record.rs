//! The values of one row.

use super::pages::{varint, Cell, Database, Encoding};
use super::Malformed;

/// Room for the types of the most columns a table can have.
const MAX_TYPES: u64 = 9 * 32_768;

pub(super) enum Value {
    Null,
    Integer(i64),
    Real(f64),
    /// A text's start, and whether that is not all of it.
    Text(String, bool),
    /// How many bytes it has.
    Blob(u64),
    /// Too far into the row to reach in time.
    Unreached,
}

/// Where one value stands in its row.
#[derive(Clone, Copy)]
pub(super) struct Field {
    kind: u64,
    at: u64,
    len: u64,
}

/// Where the values of a row stand. None when the list of them, which may be
/// long itself, was not reached in time.
pub(super) fn fields(
    database: &mut Database,
    cell: &mut Cell,
) -> Result<Option<Vec<Field>>, Malformed> {
    // The first nine bytes of a row are always on its own page.
    let Some(start) = cell.read(database, 0, cell.size.min(9))? else {
        return Ok(None);
    };
    let (header, first) = varint(&start)?;
    if header > cell.size || header > MAX_TYPES {
        return Err(Malformed);
    }
    let Some(header_bytes) = cell.read(database, 0, header)? else {
        return Ok(None);
    };
    let mut types = header_bytes.get(first..).ok_or(Malformed)?;
    let mut at = header;
    let mut fields = Vec::new();
    while !types.is_empty() {
        let (kind, taken) = varint(types)?;
        types = &types[taken..];
        let len = match kind {
            0 | 8 | 9 => 0,
            1..=4 => kind,
            5 => 6,
            6 | 7 => 8,
            10 | 11 => return Err(Malformed),
            _ => (kind - 12) / 2,
        };
        fields.push(Field { kind, at, len });
        at = at.checked_add(len).ok_or(Malformed)?;
    }
    if at > cell.size {
        return Err(Malformed);
    }
    Ok(Some(fields))
}

impl Field {
    /// The value, a text only as far as `max_text` bytes. The fields of a row
    /// are read in their order.
    pub(super) fn read(
        self,
        database: &mut Database,
        cell: &mut Cell,
        max_text: u64,
    ) -> Result<Value, Malformed> {
        let is_text = self.kind >= 13 && self.kind % 2 == 1;
        match self.kind {
            0 => return Ok(Value::Null),
            8 => return Ok(Value::Integer(0)),
            9 => return Ok(Value::Integer(1)),
            12.. if !is_text => return Ok(Value::Blob(self.len)),
            _ => {}
        }
        let len = if is_text {
            self.len.min(max_text)
        } else {
            self.len
        };
        let Some(bytes) = cell.read(database, self.at, len)? else {
            return Ok(Value::Unreached);
        };
        if is_text {
            return Ok(Value::Text(
                decode(database.encoding, &bytes),
                len < self.len,
            ));
        }
        let negative = bytes.first().is_some_and(|byte| byte & 0x80 != 0);
        let mut number = [if negative { 0xff } else { 0 }; 8];
        number[8 - bytes.len()..].copy_from_slice(&bytes);
        Ok(if self.kind == 7 {
            Value::Real(f64::from_be_bytes(number))
        } else {
            Value::Integer(i64::from_be_bytes(number))
        })
    }
}

fn decode(encoding: Encoding, bytes: &[u8]) -> String {
    let word: fn([u8; 2]) -> u16 = match encoding {
        Encoding::Utf8 => return String::from_utf8_lossy(bytes).into_owned(),
        Encoding::Utf16Le => u16::from_le_bytes,
        Encoding::Utf16Be => u16::from_be_bytes,
    };
    let words: Vec<_> = bytes
        .chunks_exact(2)
        .map(|pair| word([pair[0], pair[1]]))
        .collect();
    String::from_utf16_lossy(&words)
}
