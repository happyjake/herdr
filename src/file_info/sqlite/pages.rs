//! The pages of a database file, the trees they form and the cells in them.

use std::collections::HashSet;
use std::time::Instant;

use super::{Malformed, Source};

pub(super) const MAGIC: &[u8] = b"SQLite format 3\0";
const HEADER: u64 = 100;
/// SQLite itself walks no deeper.
const MAX_DEPTH: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Encoding {
    Utf8,
    Utf16Le,
    Utf16Be,
}

pub(super) struct Database<'s> {
    pub(super) source: &'s mut Source,
    pub(super) page_size: u64,
    pub(super) encoding: Encoding,
    pub(super) user_version: i32,
    pub(super) wal: bool,
    /// What a page holds besides the bytes reserved at its end.
    usable: usize,
    pages: u64,
    /// When to stop looking for a value behind a long one.
    pub(super) chase_until: Instant,
}

impl<'s> Database<'s> {
    pub(super) fn open(source: &'s mut Source, chase_until: Instant) -> Result<Self, Malformed> {
        let header = source.bytes(0, HEADER)?;
        let word = |at| be_u32(&header, at);
        if !header.starts_with(MAGIC) {
            return Err(Malformed);
        }
        let page_size = match u64::from(be_u16(&header, 16)?) {
            1 => 65536,
            size => size,
        };
        let usable = page_size.saturating_sub(header[20].into());
        // A read version past 2 is a format still to come.
        if !page_size.is_power_of_two()
            || !(512..=65536).contains(&page_size)
            || usable < 480
            || !(1..=2).contains(&header[19])
        {
            return Err(Malformed);
        }
        let in_file = source.size / page_size;
        // The size in the header holds only when the last writer kept it.
        let pages = match u64::from(word(28)?) {
            stated if stated != 0 && word(24)? == word(92)? => stated,
            _ => in_file,
        };
        if pages == 0 || pages > in_file {
            return Err(Malformed);
        }
        let encoding = match word(56)? {
            // Zero until the first table is made.
            0 | 1 => Encoding::Utf8,
            2 => Encoding::Utf16Le,
            3 => Encoding::Utf16Be,
            _ => return Err(Malformed),
        };
        Ok(Self {
            page_size,
            encoding,
            user_version: word(60)? as i32,
            wal: header[18] == 2 || header[19] == 2,
            usable: usable as usize,
            pages,
            chase_until,
            source,
        })
    }

    fn offset(&self, page: u32) -> Result<u64, Malformed> {
        let page = u64::from(page);
        if page == 0 || page > self.pages {
            return Err(Malformed);
        }
        Ok((page - 1) * self.page_size)
    }

    fn page(&mut self, number: u32) -> Result<Page, Malformed> {
        let mut bytes = self.source.bytes(self.offset(number)?, self.page_size)?;
        bytes.truncate(self.usable);
        // The file's header stands before the first page's own.
        let start = if number == 1 { HEADER as usize } else { 0 };
        let head = Head::parse(&bytes[start..])?;
        let right = if head.leaf {
            0
        } else {
            be_u32(&bytes, start + 8)?
        };
        Ok(Page {
            pointers: start + if head.leaf { 8 } else { 12 },
            unclaimed: bytes.len(),
            bytes,
            head,
            right,
        })
    }

    /// Whether the read budget still holds a page and `reserve` more.
    fn affords(&self, reserve: u64) -> bool {
        self.source.left >= self.page_size.saturating_add(reserve)
    }

    /// Hand the rows of the tree at `root` to `each`, in order, until it
    /// returns false. Reads no page that leaves less than `reserve` of the read
    /// budget. Whether those were all the rows.
    pub(super) fn rows(
        &mut self,
        root: u32,
        reserve: u64,
        mut each: impl FnMut(&mut Self, Cell) -> Result<bool, Malformed>,
    ) -> Result<bool, Malformed> {
        if !self.affords(reserve) {
            return Ok(false);
        }
        let mut used = Used::new(self.pages);
        used.add(root)?;
        let root = self.page(root)?;
        let index = root.head.index;
        let mut path = vec![(root, 0)];
        while let Some((page, step)) = path.last_mut() {
            let at = *step;
            *step += 1;
            // On an inner page the children stand between the cells.
            let (cell, child) = match page.head.leaf {
                true => (Some(at), None),
                false if at % 2 == 0 => (None, Some(at / 2)),
                false => (index.then_some(at / 2), None),
            };
            if let Some(child) = child {
                let number = page.child(child)?;
                if path.len() == MAX_DEPTH {
                    return Err(Malformed);
                }
                used.add(number)?;
                if !self.affords(reserve) {
                    return Ok(false);
                }
                let page = self.page(number)?;
                if page.head.index != index {
                    return Err(Malformed);
                }
                path.push((page, 0));
            } else if at >= page.steps() {
                path.pop();
            } else if let Some(cell) = cell {
                let cell = page.cell(cell, self)?;
                if !each(self, cell)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// How many rows the tree at `root` holds, and whether all were counted
    /// before `until`. A leaf says its count in its first bytes, so no more of
    /// it is read.
    pub(super) fn count(&mut self, root: u32, until: Instant) -> Result<(u64, bool), Malformed> {
        let mut index = None;
        let mut used = Used::new(self.pages);
        let mut rows = 0;
        let mut left = vec![(root, 1)];
        while let Some((number, depth)) = left.pop() {
            if depth > MAX_DEPTH {
                return Err(Malformed);
            }
            used.add(number)?;
            // The first bytes of a page, and then maybe all of it.
            if Instant::now() >= until || !self.affords(self.page_size) {
                return Ok((rows, false));
            }
            let start = self.offset(number)? + if number == 1 { HEADER } else { 0 };
            let head = Head::parse(&self.source.bytes(start, 8)?)?;
            if *index.get_or_insert(head.index) != head.index {
                return Err(Malformed);
            }
            if head.leaf || head.index {
                rows += head.cells as u64;
            }
            if !head.leaf {
                let page = self.page(number)?;
                for child in 0..=page.head.cells {
                    left.push((page.child(child)?, depth + 1));
                }
            } else if head.cells * MIN_CELL > self.usable {
                return Err(Malformed);
            }
        }
        Ok((rows, true))
    }
}

/// The pages one walk has read, a bit each. A page has one place in a tree.
struct Used(Vec<u64>);

impl Used {
    fn new(pages: u64) -> Self {
        // A page number has 32 bits, whatever the file's size.
        Self(vec![0; (pages.min(u32::MAX.into()) / 64 + 1) as usize])
    }

    fn add(&mut self, page: u32) -> Result<(), Malformed> {
        let word = self.0.get_mut(page as usize / 64).ok_or(Malformed)?;
        let bit = 1 << (page % 64);
        if *word & bit != 0 {
            return Err(Malformed);
        }
        *word |= bit;
        Ok(())
    }
}

/// The least a cell takes on its page, its pointer included.
const MIN_CELL: usize = 6;

struct Head {
    leaf: bool,
    /// Keys in place of row numbers: an index, or a table without row numbers.
    index: bool,
    cells: usize,
}

impl Head {
    fn parse(bytes: &[u8]) -> Result<Self, Malformed> {
        let (leaf, index) = match bytes.first() {
            Some(2) => (false, true),
            Some(5) => (false, false),
            Some(10) => (true, true),
            Some(13) => (true, false),
            _ => return Err(Malformed),
        };
        Ok(Self {
            leaf,
            index,
            cells: be_u16(bytes, 3)?.into(),
        })
    }
}

struct Page {
    bytes: Vec<u8>,
    head: Head,
    /// Where the pointers to the cells start.
    pointers: usize,
    /// The child after the last cell.
    right: u32,
    /// What the cells handed out so far leave of the page. Cells never share
    /// bytes, so a page cannot hand out more than it holds.
    unclaimed: usize,
}

impl Page {
    fn steps(&self) -> usize {
        match self.head.leaf {
            true => self.head.cells,
            false => 2 * self.head.cells + 1,
        }
    }

    /// A cell's bytes, to the end of the page.
    fn at(&self, cell: usize) -> Result<&[u8], Malformed> {
        let end = self.pointers + 2 * self.head.cells;
        let start = be_u16(&self.bytes, self.pointers + 2 * cell)?.into();
        if start < end || self.head.cells * MIN_CELL > self.bytes.len() {
            return Err(Malformed);
        }
        self.bytes.get(start..).ok_or(Malformed)
    }

    fn child(&self, at: usize) -> Result<u32, Malformed> {
        if at == self.head.cells {
            return Ok(self.right);
        }
        be_u32(self.at(at)?, 0)
    }

    fn cell(&mut self, at: usize, database: &Database) -> Result<Cell<'_>, Malformed> {
        let usable = database.usable;
        let mut start = if self.head.leaf { 0 } else { 4 };
        let cell = self.at(at)?;
        let mut number = || {
            let (number, len) = varint(cell.get(start..).ok_or(Malformed)?)?;
            start += len;
            Ok::<_, Malformed>(number)
        };
        let size = number()?;
        let rowid = match self.head.index {
            true => None,
            false => Some(number()? as i64),
        };
        if size > database.pages * database.page_size {
            return Err(Malformed);
        }
        // How much of a long row stays on the page is fixed by the format.
        let most = if self.head.index {
            (usable - 12) * 64 / 255 - 23
        } else {
            usable - 35
        };
        let (local, spilled) = if size <= most as u64 {
            (size as usize, false)
        } else {
            let least = (usable - 12) * 32 / 255 - 23;
            let fitting = least + (size as usize - least) % (usable - 4);
            (if fitting <= most { fitting } else { least }, true)
        };
        let end = start + local;
        let next = if spilled { be_u32(cell, end)? } else { 0 };
        self.unclaimed = self.unclaimed.checked_sub(end).ok_or(Malformed)?;
        Ok(Cell {
            rowid,
            size,
            local: self.at(at)?.get(start..end).ok_or(Malformed)?,
            next,
            next_at: local as u64,
            passed: HashSet::new(),
        })
    }
}

/// One row: its start on the page, the rest in a chain of further pages.
pub(super) struct Cell<'p> {
    /// None in a table without row numbers.
    pub(super) rowid: Option<i64>,
    pub(super) size: u64,
    local: &'p [u8],
    /// The page of the chain reached so far, and where in the row it starts.
    next: u32,
    next_at: u64,
    /// The pages of the chain before that one.
    passed: HashSet<u32>,
}

impl Cell<'_> {
    /// `len` bytes of the row from `at`, which must not go back between calls
    /// and must end within the row. None when the way there takes too long or
    /// too much reading.
    pub(super) fn read(
        &mut self,
        database: &mut Database,
        mut at: u64,
        len: u64,
    ) -> Result<Option<Vec<u8>>, Malformed> {
        let end = at.checked_add(len).ok_or(Malformed)?;
        let local = self.local.len() as u64;
        let mut bytes = Vec::new();
        if at < local {
            bytes.extend_from_slice(&self.local[at as usize..end.min(local) as usize]);
            at = end.min(local);
        }
        let room = database.usable as u64 - 4;
        while at < end {
            if !database.affords(0) {
                return Ok(None);
            }
            if at >= self.next_at + room {
                if Instant::now() >= database.chase_until {
                    return Ok(None);
                }
                let start = database.offset(self.next)?;
                self.passed.insert(self.next);
                self.next = be_u32(&database.source.bytes(start, 4)?, 0)?;
                // Checked here, as the row may end on the page stepped onto.
                if self.passed.contains(&self.next) {
                    return Err(Malformed);
                }
                self.next_at += room;
                continue;
            }
            let within = at - self.next_at;
            let len = (end - at).min(room - within);
            let start = database.offset(self.next)? + 4 + within;
            bytes.extend(database.source.bytes(start, len)?);
            at += len;
        }
        Ok(Some(bytes))
    }
}

/// A number of one to nine bytes, and how many it took.
pub(super) fn varint(bytes: &[u8]) -> Result<(u64, usize), Malformed> {
    let mut number = 0;
    for (at, &byte) in bytes.iter().take(9).enumerate() {
        if at == 8 {
            return Ok((number << 8 | u64::from(byte), 9));
        }
        number = number << 7 | u64::from(byte & 0x7f);
        if byte < 0x80 {
            return Ok((number, at + 1));
        }
    }
    Err(Malformed)
}

fn be_u16(bytes: &[u8], at: usize) -> Result<u16, Malformed> {
    let bytes = bytes.get(at..at + 2).ok_or(Malformed)?;
    Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn be_u32(bytes: &[u8], at: usize) -> Result<u32, Malformed> {
    let bytes = bytes.get(at..at + 4).ok_or(Malformed)?;
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}
