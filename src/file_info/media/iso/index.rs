//! Check indexed sample extents without opening the media data.

use super::atom::{u32_at, u64_at};
use super::{Atom, Reader};

#[derive(Default)]
pub(super) struct Index {
    sizes: Option<Atom>,
    chunks: Option<Atom>,
    mapping: Option<Atom>,
}

impl Index {
    pub(super) fn note(&mut self, atom: Atom) {
        match &atom.tag {
            b"stsz" | b"stz2" => self.sizes = Some(atom),
            b"stco" | b"co64" => self.chunks = Some(atom),
            b"stsc" => self.mapping = Some(atom),
            _ => {}
        }
    }

    pub(super) fn past_end(&self, reader: &mut Reader<'_>) -> bool {
        self.check(reader).unwrap_or(false)
    }

    fn check(&self, reader: &mut Reader<'_>) -> Option<bool> {
        let sizes = SampleSizes::read(reader, self.sizes?)?;
        if sizes.count == 0 {
            return Some(false);
        }
        let chunks = self.chunks?;
        let wide = &chunks.tag == b"co64";
        let width = if wide { 8 } else { 4 };
        let chunks_count = count(reader, chunks)?;
        let offsets = reader.entries(chunks, 8, chunks_count, width)?;
        let map = self.mapping?;
        let entries = count_entries(reader, map)?;
        let mut entries = entries.as_chunks::<12>().0.iter();
        let mut entry = entries.next()?;
        if u32_at(entry, 0)? != 1 {
            return None;
        }
        let mut next = entries.next();
        let mut sample = 0u32;
        let mut short = false;
        for (index, offset) in offsets.chunks_exact(width as usize).enumerate() {
            let chunk = index as u32 + 1;
            if let Some(following) = next {
                match u32_at(following, 0)?.cmp(&chunk) {
                    std::cmp::Ordering::Equal => {
                        entry = following;
                        next = entries.next();
                    }
                    std::cmp::Ordering::Less => return None,
                    std::cmp::Ordering::Greater => {}
                }
            }
            let offset = if wide {
                u64_at(offset, 0)?
            } else {
                u64::from(u32_at(offset, 0)?)
            };
            let end = sample.checked_add(u32_at(entry, 4).filter(|&n| n > 0)?)?;
            let bytes = sizes.sum(sample, end)?;
            short |= offset
                .checked_add(bytes)
                .is_none_or(|end| end > reader.source.size);
            sample = end;
        }
        (next.is_none() && sample == sizes.count).then_some(short)
    }
}

fn count(reader: &mut Reader<'_>, atom: Atom) -> Option<u32> {
    u32_at(&reader.bytes(atom, 0, 8)?, 4)
}

fn count_entries(reader: &mut Reader<'_>, atom: Atom) -> Option<Vec<u8>> {
    let count = count(reader, atom)?;
    reader.entries(atom, 8, count, 12)
}

struct SampleSizes {
    count: u32,
    fixed: u32,
    bits: u8,
    entries: Vec<u8>,
}

impl SampleSizes {
    fn read(reader: &mut Reader<'_>, atom: Atom) -> Option<Self> {
        let head = reader.bytes(atom, 0, 12)?;
        let count = u32_at(&head, 8)?;
        let fixed = if &atom.tag == b"stsz" {
            u32_at(&head, 4)?
        } else {
            0
        };
        let bits = if &atom.tag == b"stsz" {
            32
        } else {
            *head.get(7)?
        };
        if !matches!(bits, 4 | 8 | 16 | 32) {
            return None;
        }
        let entries = if fixed == 0 {
            reader.bytes(atom, 12, (u64::from(count) * u64::from(bits)).div_ceil(8))?
        } else {
            Vec::new()
        };
        Some(Self {
            count,
            fixed,
            bits,
            entries,
        })
    }

    fn sum(&self, start: u32, end: u32) -> Option<u64> {
        if end > self.count {
            return None;
        }
        if self.fixed > 0 {
            return Some(u64::from(end - start) * u64::from(self.fixed));
        }
        (start as usize..end as usize).try_fold(0u64, |sum, index| {
            let size = match self.bits {
                4 => {
                    let byte = *self.entries.get(index / 2)?;
                    u32::from(if index.is_multiple_of(2) {
                        byte >> 4
                    } else {
                        byte & 15
                    })
                }
                8 => u32::from(*self.entries.get(index)?),
                16 => u32::from(super::atom::u16_at(&self.entries, index * 2)?),
                _ => u32_at(&self.entries, index * 4)?,
            };
            sum.checked_add(u64::from(size))
        })
    }
}
