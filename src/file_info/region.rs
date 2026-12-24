//! A place the file gives for one of its parts. What is read from a region
//! stays inside it, whatever counts and offsets the part itself holds.

use std::collections::{hash_map::Entry, HashMap};

use super::{Malformed, Source};

/// The longest text read, as long as a path may be on the systems that load it.
const MAX_TEXT_BYTES: u64 = 4096;
const BLOCK_BYTES: u64 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Region {
    offset: u64,
    len: u64,
}

impl Region {
    /// The file has to hold all of it.
    pub(super) fn new(source: &Source, offset: u64, len: u64) -> Result<Self, Malformed> {
        source
            .holds(offset, len)
            .then_some(Self { offset, len })
            .ok_or(Malformed)
    }

    pub(super) fn is_empty(self) -> bool {
        self.len == 0
    }

    /// What is left of it from `at` on.
    pub(super) fn after(self, at: u64) -> Result<Self, Malformed> {
        Ok(Self {
            offset: self.offset.checked_add(at).ok_or(Malformed)?,
            len: self.len.checked_sub(at).ok_or(Malformed)?,
        })
    }

    /// Its first `len` bytes.
    pub(super) fn first(self, len: u64) -> Result<Self, Malformed> {
        (len <= self.len)
            .then_some(Self { len, ..self })
            .ok_or(Malformed)
    }

    pub(super) fn bytes(self, source: &mut Source) -> Result<Vec<u8>, Malformed> {
        source.bytes(self.offset, self.len)
    }
}

/// Texts that end in a zero byte. Many references may name one text or its
/// neighbours, so each block of the file is read once.
#[derive(Default)]
pub(super) struct Texts {
    blocks: HashMap<u64, Vec<u8>>,
}

impl Texts {
    /// The text a region starts with. Its zero byte has to be in the region.
    pub(super) fn read(
        &mut self,
        source: &mut Source,
        region: Region,
    ) -> Result<Vec<u8>, Malformed> {
        let mut at = region.offset;
        let end = at + region.len.min(MAX_TEXT_BYTES);
        let mut text = Vec::new();
        while at < end {
            let start = at - at % BLOCK_BYTES;
            let block = match self.blocks.entry(start) {
                Entry::Occupied(block) => block.into_mut(),
                Entry::Vacant(place) => {
                    let len = BLOCK_BYTES.min(source.size - start);
                    place.insert(source.bytes(start, len)?)
                }
            };
            let to = block.len().min((end - start) as usize);
            let piece = block.get((at - start) as usize..to).ok_or(Malformed)?;
            if let Some(zero) = piece.iter().position(|&byte| byte == 0) {
                text.extend(&piece[..zero]);
                return Ok(text);
            }
            text.extend(piece);
            at = start + BLOCK_BYTES;
        }
        Err(Malformed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(bytes: Vec<u8>) -> Source {
        Source::new(std::io::Cursor::new(bytes)).unwrap()
    }

    #[test]
    fn a_region_gives_nothing_outside_itself() {
        let mut source = source(b"0123456789".to_vec());
        assert_eq!(Region::new(&source, 8, 3), Err(Malformed));
        let region = Region::new(&source, 2, 5).unwrap();
        assert_eq!(region.bytes(&mut source).unwrap(), b"23456");
        let rest = region.after(3).unwrap();
        assert_eq!(rest.bytes(&mut source).unwrap(), b"56");
        assert_eq!(rest.first(3), Err(Malformed));
        assert_eq!(region.after(6), Err(Malformed));
    }

    #[test]
    fn a_text_ends_inside_its_region() {
        let mut bytes = vec![b'a'; 10_000];
        bytes[4100] = 0;
        let mut source = source(bytes);
        let mut texts = Texts::default();
        let mut len = |offset, len| {
            let region = Region::new(&source, offset, len).unwrap();
            texts.read(&mut source, region).map(|text| text.len())
        };
        assert_eq!(len(4090, 11), Ok(10));
        assert_eq!(len(4090, 10), Err(Malformed));
        assert_eq!(len(4100, 1), Ok(0));
        assert_eq!(len(4100, 0), Err(Malformed));
        assert_eq!(len(5, 9000), Ok(4095));
        assert_eq!(len(4, 9000), Err(Malformed));
        assert_eq!(len(9990, 10), Err(Malformed));
        assert_eq!(super::super::READ_BUDGET - source.left, 10_000);
    }
}
