//! Bounded, seek-based EBML reads. Element sizes are never allocation sizes.

use super::{Malformed, Source};

const MAX_READS: usize = 240_000;
const MAX_BYTES: u64 = 16 * 1024 * 1024;

pub(super) const HEADER: u32 = 0x1a45dfa3;
pub(super) const SEGMENT: u32 = 0x18538067;
pub(super) const CLUSTER: u32 = 0x1f43b675;
pub(super) const INFO: u32 = 0x1549a966;
pub(super) const TRACKS: u32 = 0x1654ae6b;
pub(super) const TAGS: u32 = 0x1254c367;
pub(super) const CUES: u32 = 0x1c53bb6b;
pub(super) const SEEK_HEAD: u32 = 0x114d9b74;
pub(super) const CHAPTERS: u32 = 0x1043a770;
pub(super) const ATTACHMENTS: u32 = 0x1941a469;
pub(super) const VOID: u32 = 0xec;
pub(super) const CRC: u32 = 0xbf;

pub(super) struct Reader<'a> {
    pub(super) source: &'a mut Source,
    reads: usize,
    frame_head_reads: usize,
    left: u64,
    pub(super) cut_short: bool,
}

impl<'a> Reader<'a> {
    pub(super) fn new(source: &'a mut Source) -> Self {
        Self {
            source,
            reads: MAX_READS,
            frame_head_reads: super::blocks::MAX_BLOCKS * super::visibility::MAX_HEAD_READS,
            left: MAX_BYTES,
            cut_short: false,
        }
    }

    pub(super) fn read(&mut self, at: u64, len: u64, end: u64) -> Result<Vec<u8>, Malformed> {
        self.read_bounded(at, len, end, false)
    }

    pub(super) fn read_frame_head(
        &mut self,
        at: u64,
        len: u64,
        end: u64,
    ) -> Result<Vec<u8>, Malformed> {
        self.read_bounded(at, len, end, true)
    }

    fn read_bounded(
        &mut self,
        at: u64,
        len: u64,
        end: u64,
        frame_head: bool,
    ) -> Result<Vec<u8>, Malformed> {
        if at > end || len > end - at {
            return Err(Malformed);
        }
        if len == 0 {
            return Ok(Vec::new());
        }
        let reads = if frame_head {
            &mut self.frame_head_reads
        } else {
            &mut self.reads
        };
        *reads = reads.checked_sub(1).ok_or(Malformed)?;
        self.left = self.left.checked_sub(len).ok_or(Malformed)?;
        self.source.bytes(at, len)
    }

    fn byte(&mut self, at: u64, end: u64) -> Result<u8, Malformed> {
        self.read(at, 1, end)?.first().copied().ok_or(Malformed)
    }

    pub(super) fn vint(&mut self, at: &mut u64, end: u64) -> Result<(u64, u32), Malformed> {
        let first = self.byte(*at, end)?;
        let width = width(first)?;
        let rest = self.read(*at + 1, u64::from(width - 1), end)?;
        *at += u64::from(width);
        Ok((
            integer(u64::from(first & ((0xffu16 >> width) as u8)), &rest),
            width,
        ))
    }

    pub(super) fn next(&mut self, cursor: &mut Cursor) -> Result<Option<Element>, Malformed> {
        if cursor.at >= cursor.end {
            return Ok(None);
        }
        let at = cursor.at;
        let first = self.byte(at, cursor.end)?;
        let id_width = width(first)?;
        if id_width > 4 {
            return Err(Malformed);
        }
        let id_tail = self.read(at + 1, u64::from(id_width), cursor.end)?;
        let (&size_first, id_tail) = id_tail.split_last().ok_or(Malformed)?;
        let id = integer(u64::from(first), id_tail) as u32;
        let size_width = width(size_first)?;
        let size_at = at + u64::from(id_width) + 1;
        let tail = self.read(size_at, u64::from(size_width - 1), cursor.end)?;
        let size = integer(
            u64::from(size_first & ((0xffu16 >> size_width) as u8)),
            &tail,
        );
        let data = size_at + u64::from(size_width - 1);
        let declared = if size == max_vint(size_width) {
            None
        } else {
            let end = data.checked_add(size).ok_or(Malformed)?;
            if end > self.source.size {
                self.cut_short = true;
            }
            if end > cursor.end && cursor.end != self.source.size {
                return Err(Malformed);
            }
            Some(end)
        };
        let end = declared.unwrap_or(cursor.end).min(cursor.end);
        cursor.at = end;
        Ok(Some(Element {
            id,
            at,
            data,
            end,
            declared,
        }))
    }
}

fn width(byte: u8) -> Result<u32, Malformed> {
    (byte != 0)
        .then(|| byte.leading_zeros() + 1)
        .ok_or(Malformed)
}

pub(super) fn max_vint(width: u32) -> u64 {
    (1 << (7 * width)) - 1
}

fn integer(first: u64, tail: &[u8]) -> u64 {
    tail.iter()
        .fold(first, |value, &byte| (value << 8) | u64::from(byte))
}

pub(super) struct Cursor {
    pub(super) at: u64,
    pub(super) end: u64,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Element {
    pub(super) id: u32,
    pub(super) at: u64,
    pub(super) data: u64,
    pub(super) end: u64,
    pub(super) declared: Option<u64>,
}

impl Element {
    pub(super) fn children(self) -> Cursor {
        Cursor {
            at: self.data,
            end: self.end,
        }
    }

    pub(super) fn size(self) -> u64 {
        self.declared.unwrap_or(self.end) - self.at
    }

    pub(super) fn complete(self) -> bool {
        self.declared == Some(self.end)
    }

    fn payload(self, reader: &mut Reader<'_>, max: u64) -> Option<Vec<u8>> {
        let len = self.end - self.data;
        (self.complete() && len <= max)
            .then(|| reader.read(self.data, len, self.end).ok())
            .flatten()
    }

    pub(super) fn private(self, reader: &mut Reader<'_>) -> Option<Vec<u8>> {
        self.payload(reader, 64 * 1024)
    }

    pub(super) fn text(self, reader: &mut Reader<'_>) -> Option<String> {
        let bytes = self.payload(reader, 4096)?;
        let text = std::str::from_utf8(&bytes).ok()?.trim_end_matches('\0');
        (!text.is_empty()).then(|| text.to_owned())
    }

    pub(super) fn uint(self, reader: &mut Reader<'_>) -> Option<u64> {
        self.payload(reader, 8).map(|bytes| integer(0, &bytes))
    }

    pub(super) fn signed(self, reader: &mut Reader<'_>) -> Option<i64> {
        let bytes = self.payload(reader, 8)?;
        let first = if bytes.first().is_some_and(|byte| byte & 0x80 != 0) {
            u64::MAX
        } else {
            0
        };
        Some(integer(first, &bytes) as i64)
    }

    pub(super) fn float(self, reader: &mut Reader<'_>) -> Option<f64> {
        let bytes = self.payload(reader, 8)?;
        let value = match bytes.as_slice() {
            [a, b, c, d] => f64::from(f32::from_be_bytes([*a, *b, *c, *d])),
            bytes => f64::from_be_bytes(bytes.try_into().ok()?),
        };
        value.is_finite().then_some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eight_byte_unknown_size_and_a_cut_known_size_are_distinct() {
        let bytes = [0xec, 1, 255, 255, 255, 255, 255, 255, 255, 0xec, 0x83, 0];
        let mut source = Source::new(std::io::Cursor::new(bytes)).unwrap();
        let mut reader = Reader::new(&mut source);
        let mut cursor = Cursor {
            at: 0,
            end: bytes.len() as u64,
        };
        let unknown = reader.next(&mut cursor).unwrap().unwrap();
        assert_eq!(unknown.declared, None);
        assert!(!reader.cut_short);
        cursor.at = unknown.data;
        let cut = reader.next(&mut cursor).unwrap().unwrap();
        assert_eq!(cut.declared, Some(14));
        assert_eq!(cut.end, 12);
        assert!(reader.cut_short);
    }
}
