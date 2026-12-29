//! Checked box boundaries. Payloads are read only by the box that needs them.

use super::super::super::{display, MAX_READ_BYTES};
use super::{Outline, Source};

pub(super) const MAX_BOXES: usize = 32_768;

pub(super) type Tag = [u8; 4];

#[derive(Clone, Copy, Debug)]
pub(super) struct Atom {
    pub(super) tag: Tag,
    pub(super) start: u64,
    pub(super) body: u64,
    /// The end we can actually read, even when the declared size is longer.
    pub(super) end: u64,
    pub(super) size: u64,
}

impl Atom {
    pub(super) fn complete(self) -> bool {
        self.end - self.start == self.size
    }

    pub(super) fn len(self) -> u64 {
        self.end - self.body
    }
}

pub(super) struct Boxes {
    pub(super) atoms: Vec<Atom>,
    /// False for a damaged header, a short box, or an exhausted box budget.
    pub(super) complete: bool,
    pub(super) limited: bool,
}

pub(super) struct Reader<'a> {
    pub(super) source: &'a mut Source,
    pub(super) outline: Outline,
    remaining_boxes: usize,
}

impl<'a> Reader<'a> {
    pub(super) fn new(source: &'a mut Source) -> Self {
        Self {
            source,
            outline: Outline::default(),
            remaining_boxes: MAX_BOXES,
        }
    }

    pub(super) fn boxes(&mut self, mut at: u64, end: u64, max: usize) -> Boxes {
        let mut atoms = Vec::new();
        while at < end && atoms.len() < max && self.remaining_boxes != 0 {
            self.remaining_boxes -= 1;
            let Some(atom) = self.atom(at, end) else {
                break;
            };
            atoms.push(atom);
            if !atom.complete() {
                break;
            }
            at = atom.end;
        }
        let limited = at < end && (atoms.len() == max || self.remaining_boxes == 0);
        Boxes {
            atoms,
            complete: at == end,
            limited,
        }
    }

    pub(super) fn children(&mut self, atom: Atom, skip: u64) -> Boxes {
        self.boxes(atom.body + skip.min(atom.len()), atom.end, MAX_BOXES)
    }

    fn atom(&mut self, at: u64, end: u64) -> Option<Atom> {
        if end.checked_sub(at)? < 8 {
            return None;
        }
        let head = self.read(at, 8)?;
        let tag = word(&head, 4)?;
        let (size, header) = match u32_at(&head, 0)? {
            0 => (end - at, 8),
            1 if end - at >= 16 => (u64_at(&self.read(at + 8, 8)?, 0)?, 16),
            1 => return None,
            size => (u64::from(size), 8),
        };
        let header = header + if &tag == b"uuid" { 16 } else { 0 };
        if size < header {
            return None;
        }
        Some(Atom {
            tag,
            start: at,
            body: at + header.min(end - at),
            end: at + size.min(end - at),
            size,
        })
    }

    fn read(&mut self, at: u64, len: u64) -> Option<Vec<u8>> {
        if len > self.source.left || len > MAX_READ_BYTES {
            return None;
        }
        self.source.bytes(at, len).ok()
    }

    pub(super) fn bytes(&mut self, atom: Atom, at: u64, len: u64) -> Option<Vec<u8>> {
        if at.checked_add(len)? > atom.len() {
            return None;
        }
        self.read(atom.body + at, len)
    }

    pub(super) fn prefix(&mut self, atom: Atom, len: u64) -> Option<Vec<u8>> {
        self.bytes(atom, 0, len.min(atom.len()))
    }

    /// Read only the entries named by a bounded fixed-width table.
    pub(super) fn entries(
        &mut self,
        atom: Atom,
        at: u64,
        count: u32,
        width: u64,
    ) -> Option<Vec<u8>> {
        self.bytes(atom, at, u64::from(count).checked_mul(width)?)
    }

    pub(super) fn enter(&mut self, atom: Atom) {
        self.outline
            .enter(&tag_word(&atom.tag), atom.start, atom.size);
    }

    pub(super) fn leave(&mut self) {
        self.outline.leave();
    }
}

pub(super) fn tag_word(tag: &Tag) -> String {
    // QuickTime's legacy metadata keys use a literal copyright byte.
    if let [0xa9, rest @ ..] = tag {
        return format!("©{}", display(rest));
    }
    display(tag)
}

pub(super) fn word(bytes: &[u8], at: usize) -> Option<Tag> {
    array(bytes, at)
}

fn array<const N: usize>(bytes: &[u8], at: usize) -> Option<[u8; N]> {
    bytes.get(at..)?.first_chunk().copied()
}

pub(super) fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    array(bytes, at).map(u16::from_be_bytes)
}

pub(super) fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    array(bytes, at).map(u32::from_be_bytes)
}

pub(super) fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    array(bytes, at).map(u64::from_be_bytes)
}
