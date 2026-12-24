//! Databases built page by page. SQLite finds those with rows sound.

// Each test program uses a part of these.
#![allow(dead_code)]

fn varint(number: u64) -> Vec<u8> {
    let mut bytes = vec![(number & 0x7f) as u8];
    let mut rest = number >> 7;
    while rest > 0 {
        bytes.insert(0, (rest & 0x7f) as u8 | 0x80);
        rest >>= 7;
    }
    bytes
}

/// A page's bytes: its header at `start`, then the cells from its end.
fn page(size: usize, start: usize, kind: u8, cells: &[Vec<u8>], right: u32) -> Vec<u8> {
    let mut page = vec![0; size];
    let mut at = size;
    let mut pointer = start + if kind == 5 { 12 } else { 8 };
    page[start] = kind;
    page[start + 3..start + 5].copy_from_slice(&(cells.len() as u16).to_be_bytes());
    if kind == 5 {
        page[start + 8..start + 12].copy_from_slice(&right.to_be_bytes());
    }
    for cell in cells {
        at -= cell.len();
        page[at..at + cell.len()].copy_from_slice(cell);
        page[pointer..pointer + 2].copy_from_slice(&(at as u16).to_be_bytes());
        pointer += 2;
    }
    assert!(pointer <= at);
    page[start + 5..start + 7].copy_from_slice(&(at as u16).to_be_bytes());
    page
}

struct Builder {
    page_size: usize,
    pages: Vec<Vec<u8>>,
}

impl Builder {
    fn new(page_size: usize, reserved: usize) -> Self {
        Self {
            page_size,
            pages: vec![Vec::new(); reserved],
        }
    }

    /// A row's cell in a leaf of kind 13, or of kind 10 when it has no number.
    /// What the page has no room for goes to a chain of further pages.
    fn cell(&mut self, row: Option<u64>, payload: &[u8]) -> Vec<u8> {
        let size = self.page_size;
        let mut cell = varint(payload.len() as u64);
        cell.extend(row.map(varint).unwrap_or_default());
        let most = match row {
            Some(_) => size - 35,
            None => (size - 12) * 64 / 255 - 23,
        };
        if payload.len() <= most {
            cell.extend(payload);
            return cell;
        }
        let least = (size - 12) * 32 / 255 - 23;
        let fitting = least + (payload.len() - least) % (size - 4);
        let local = if fitting <= most { fitting } else { least };
        cell.extend(&payload[..local]);
        cell.extend((self.pages.len() as u32 + 1).to_be_bytes());
        let mut pieces = payload[local..].chunks(size - 4).peekable();
        while let Some(piece) = pieces.next() {
            let next = match pieces.peek() {
                Some(_) => self.pages.len() as u32 + 2,
                None => 0,
            };
            let mut page = next.to_be_bytes().to_vec();
            page.extend(piece);
            page.resize(size, 0);
            self.pages.push(page);
        }
        cell
    }

    /// Put rows of a numbered table, 1 and up, into a tree with its root at
    /// the page `root`.
    fn tree(&mut self, root: usize, cells: Vec<Vec<u8>>) {
        let size = self.page_size;
        let start = if root == 1 { 100 } else { 0 };
        let needed = |cells: &[Vec<u8>]| cells.iter().map(|cell| cell.len() + 2).sum::<usize>();
        if start + 8 + needed(&cells) <= size {
            self.pages[root - 1] = page(size, start, 13, &cells, 0);
            return;
        }
        // Each level is its pages' numbers with the last row under each.
        let mut level = Vec::new();
        let mut leaf = Vec::new();
        let mut row = 0;
        let mut cells = cells.into_iter().peekable();
        while let Some(cell) = cells.next() {
            row += 1;
            leaf.push(cell);
            let next = cells.peek().map(|next| next.len() + 2);
            if next.is_none_or(|next| 8 + needed(&leaf) + next > size) {
                self.pages.push(page(size, 0, 13, &leaf, 0));
                level.push((self.pages.len() as u32, row));
                leaf.clear();
            }
        }
        let inner = |start: usize, children: &[(u32, u64)]| {
            let (last, before) = children.split_last().unwrap();
            let cells: Vec<_> = before
                .iter()
                .map(|(page, id)| [page.to_be_bytes().to_vec(), varint(*id)].concat())
                .collect();
            page(size, start, 5, &cells, last.0)
        };
        let fan_out = (size - 100 - 12) / 10;
        while level.len() > fan_out {
            let mut above = Vec::new();
            for children in level.chunks(fan_out) {
                self.pages.push(inner(0, children));
                above.push((self.pages.len() as u32, children.last().unwrap().1));
            }
            level = above;
        }
        self.pages[root - 1] = inner(start, &level);
    }

    /// The schema's kinds, names, root pages and statements, and the header.
    fn finish(mut self, schema: &[(&str, &str, u8, &str)]) -> Vec<u8> {
        let mut cells = Vec::new();
        for (row, (kind, name, root, sql)) in (1..).zip(schema) {
            let text = |text: &str| varint(13 + 2 * text.len() as u64);
            let types = [text(kind), text(name), text(name), vec![1], text(sql)].concat();
            let mut record = vec![types.len() as u8 + 1];
            record.extend(types);
            record.extend([kind.as_bytes(), name.as_bytes(), name.as_bytes()].concat());
            record.push(*root);
            record.extend(sql.as_bytes());
            cells.push(self.cell(Some(row), &record));
        }
        self.tree(1, cells);
        let page_size = self.page_size;
        // The one size that two bytes cannot hold is written as 1.
        let stored_size = if page_size == 65536 { 1 } else { page_size } as u16;
        let first = &mut self.pages[0];
        first[..16].copy_from_slice(b"SQLite format 3\0");
        first[16..18].copy_from_slice(&stored_size.to_be_bytes());
        first[18..24].copy_from_slice(&[1, 1, 0, 64, 32, 32]);
        first[47] = 4;
        first[59] = 1;
        self.pages.concat()
    }
}

/// A database of one table, `numbers (id INTEGER PRIMARY KEY, half INT)`, in
/// which row `n` holds `n / 2`.
pub fn with_rows(page_size: usize, rows: u64) -> Vec<u8> {
    let rows: Vec<_> = (1..=rows)
        .map(|id| {
            // An integer key is stored as null, before a two-byte integer.
            let half = ((id / 2) as u16).to_be_bytes();
            vec![3, 0, 2, half[0], half[1]]
        })
        .collect();
    let sql = "CREATE TABLE numbers (id INTEGER PRIMARY KEY, half INT)";
    table(page_size, "numbers", sql, false, &rows)
}

/// A database of the table `t` with these rows. One without row numbers must
/// fit on one page.
pub fn with_table(page_size: usize, sql: &str, without_rowid: bool, rows: &[Vec<u8>]) -> Vec<u8> {
    table(page_size, "t", sql, without_rowid, rows)
}

fn table(
    page_size: usize,
    name: &str,
    sql: &str,
    without_rowid: bool,
    rows: &[Vec<u8>],
) -> Vec<u8> {
    let mut builder = Builder::new(page_size, 2);
    let cells: Vec<_> = (1..)
        .zip(rows)
        .map(|(id, row)| builder.cell((!without_rowid).then_some(id), row))
        .collect();
    if without_rowid {
        builder.pages[1] = page(page_size, 0, 10, &cells, 0);
    } else {
        builder.tree(2, cells);
    }
    builder.finish(&[("table", name, 2, sql)])
}

/// A database whose schema has these kinds, names and statements, none of
/// which has a tree of its own.
pub fn with_schema(page_size: usize, objects: &[(&str, &str, &str)]) -> Vec<u8> {
    let schema: Vec<_> = objects
        .iter()
        .map(|&(kind, name, sql)| (kind, name, 0, sql))
        .collect();
    Builder::new(page_size, 1).finish(&schema)
}

/// A table that is one leaf below as many pages as make `levels` with it. Not
/// a tree SQLite would make.
pub fn nested(levels: usize) -> Vec<u8> {
    let mut builder = Builder::new(512, 1);
    for level in 1..levels {
        let child = level as u32 + 2;
        builder.pages.push(page(512, 0, 5, &[], child));
    }
    builder.pages.push(page(512, 0, 13, &[], 0));
    builder.finish(&[("table", "t", 2, "CREATE TABLE t (a)")])
}
