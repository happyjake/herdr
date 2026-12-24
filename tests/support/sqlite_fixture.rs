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

/// A database of one table, `numbers (id INTEGER PRIMARY KEY, half INT)`, in
/// which row `n` holds `n / 2`. A page size of 65536 is written as SQLite does.
pub fn with_rows(page_size: usize, rows: u64) -> Vec<u8> {
    let mut pages = vec![Vec::new(), Vec::new()];
    // Each level is its pages' numbers with the last row under each.
    let mut level = Vec::new();
    let ids: Vec<u64> = (1..=rows).collect();
    for ids in ids.chunks((page_size - 8) / 12) {
        let cells: Vec<_> = ids
            .iter()
            .map(|id| {
                // An integer key is stored as null, before a two-byte integer.
                let mut cell = vec![5];
                cell.extend(varint(*id));
                cell.extend([3, 0, 2]);
                cell.extend(((id / 2) as u16).to_be_bytes());
                cell
            })
            .collect();
        pages.push(page(page_size, 0, 13, &cells, 0));
        level.push((pages.len() as u32, *ids.last().unwrap()));
    }
    let inner = |children: &[(u32, u64)]| {
        let (last, before) = children.split_last().unwrap();
        let cells: Vec<_> = before
            .iter()
            .map(|(page, id)| [page.to_be_bytes().to_vec(), varint(*id)].concat())
            .collect();
        page(page_size, 0, 5, &cells, last.0)
    };
    let fan_out = (page_size - 12) / 10;
    while level.len() > fan_out {
        let mut above = Vec::new();
        for children in level.chunks(fan_out) {
            pages.push(inner(children));
            above.push((pages.len() as u32, children.last().unwrap().1));
        }
        level = above;
    }
    pages[1] = inner(&level);

    let sql = "CREATE TABLE numbers (id INTEGER PRIMARY KEY, half INT)";
    let mut record = vec![6, 23, 27, 27, 1];
    record.extend(varint(13 + 2 * sql.len() as u64));
    record.extend(b"tablenumbersnumbers\x02");
    record.extend(sql.as_bytes());
    let mut cell = varint(record.len() as u64);
    cell.push(1);
    cell.extend(record);
    pages[0] = page(page_size, 100, 13, &[cell], 0);
    let stored_size = if page_size == 65536 { 1 } else { page_size } as u16;
    let first = &mut pages[0];
    first[..16].copy_from_slice(b"SQLite format 3\0");
    first[16..18].copy_from_slice(&stored_size.to_be_bytes());
    first[18..24].copy_from_slice(&[1, 1, 0, 64, 32, 32]);
    first[47] = 4;
    first[59] = 1;
    pages.concat()
}
