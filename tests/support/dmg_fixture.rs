//! Disk images made to order. The real ones are in `fixtures/file-info/dmg`.

use base64::Engine as _;

pub const ZERO: u32 = 2;
pub const RAW: u32 = 1;
pub const ZLIB: u32 = 0x8000_0005;
pub const SECTOR: usize = 512;

pub struct Image {
    data: Vec<u8>,
    tables: String,
    /// How long the trailer says the disk is.
    pub sectors: u64,
}

impl Image {
    /// An image that starts as a real one does, with a packed boot record.
    pub fn new() -> Self {
        let mut image = Self::raw_first();
        image.table("Boot (MBR : 0)", 1, &[(ZLIB, 1, &zlib(&[0; SECTOR]))]);
        image
    }

    /// An image without that record, which starts with the next partition.
    pub fn raw_first() -> Self {
        Self {
            data: Vec::new(),
            tables: String::new(),
            sectors: 0,
        }
    }

    /// A partition of `sectors` with chunks of a kind, a length in sectors, and
    /// their bytes in the file.
    pub fn table(&mut self, name: &str, sectors: u64, chunks: &[(u32, u64, &[u8])]) {
        let mut placed = Vec::new();
        for (kind, sectors, bytes) in chunks {
            let place = (self.data.len() as u64, bytes.len() as u64);
            placed.push((*kind, *sectors, place));
            self.data.extend(*bytes);
        }
        self.table_at(name, sectors, &placed);
    }

    /// Where the next bytes go.
    pub fn end(&self) -> u64 {
        self.data.len() as u64
    }

    /// A partition whose chunks are bytes the image already has, each by the
    /// offset and length of them.
    pub fn table_at(&mut self, name: &str, sectors: u64, chunks: &[(u32, u64, (u64, u64))]) {
        self.sectors += sectors;
        let mut table = b"mish\0\0\0\x01".to_vec();
        for number in [0, sectors, 0] {
            table.extend(u64::to_be_bytes(number));
        }
        table.resize(200, 0);
        table.extend((chunks.len() as u32).to_be_bytes());
        let mut at = 0;
        for (kind, sectors, (offset, packed)) in chunks {
            table.extend(kind.to_be_bytes());
            table.extend([0; 4]);
            for number in [at, *sectors, *offset, *packed] {
                table.extend(number.to_be_bytes());
            }
            at += sectors;
        }
        let table = base64::engine::general_purpose::STANDARD.encode(table);
        self.tables += &format!(
            "<dict><key>Data</key><data>\n{table}\n</data><key>Name</key><string>{name}</string></dict>"
        );
    }

    /// A partition whose bytes are in the file as they are.
    pub fn raw(mut self, name: &str, bytes: &[u8]) -> Self {
        let sectors = (bytes.len() / SECTOR) as u64;
        self.table(name, sectors, &[(RAW, sectors, bytes)]);
        self
    }

    pub fn finish(self) -> Vec<u8> {
        let xml = format!(
            "<plist><dict><key>resource-fork</key><dict><key>blkx</key><array>{}</array></dict></dict></plist>",
            self.tables
        );
        let mut trailer = [0; 512];
        trailer[..4].copy_from_slice(b"koly");
        let data = self.data.len() as u64;
        for (at, number) in [
            (32, data),
            (216, data),
            (224, xml.len() as u64),
            (492, self.sectors),
        ] {
            trailer[at..at + 8].copy_from_slice(&number.to_be_bytes());
        }
        [&self.data, xml.as_bytes(), &trailer].concat()
    }
}

pub fn zlib(bytes: &[u8]) -> Vec<u8> {
    use std::io::Write as _;
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), Default::default());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

const NODE: usize = 32 * 1024;

/// An HFS+ volume with these leaves in its catalog, each with the number of the
/// next one, counted from 1. Every other part of the volume is missing.
pub fn hfs(leaves: &[(u32, Vec<Vec<u8>>)]) -> Vec<u8> {
    let mut volume = vec![0; NODE * (leaves.len() + 2)];
    let nodes = leaves.len() as u32 + 1;
    let header = &mut volume[1024..];
    header[..2].copy_from_slice(b"H+");
    for (at, number) in [
        (40, NODE as u32),
        (276, nodes * NODE as u32),
        (288, 1),
        (292, nodes),
    ] {
        header[at..at + 4].copy_from_slice(&number.to_be_bytes());
    }
    let tree = &mut volume[NODE..];
    tree[24..28].copy_from_slice(&1_u32.to_be_bytes());
    tree[32..34].copy_from_slice(&(NODE as u16).to_be_bytes());
    for ((next, records), node) in leaves.iter().zip(volume[2 * NODE..].chunks_mut(NODE)) {
        node[..4].copy_from_slice(&next.to_be_bytes());
        node[8] = 0xff;
        node[10..12].copy_from_slice(&(records.len() as u16).to_be_bytes());
        let mut at = 14;
        for index in 0..=records.len() {
            let place = NODE - 2 * (index + 1);
            node[place..place + 2].copy_from_slice(&(at as u16).to_be_bytes());
            if let Some(record) = records.get(index) {
                node[at..at + record.len()].copy_from_slice(record);
                at += record.len();
            }
        }
    }
    volume
}

/// A catalog's record of a folder. The top one is number 2 in number 1.
pub fn folder(parent: u32, name: &str, number: u32) -> Vec<u8> {
    let mut data = [0; 88];
    data[1] = 1;
    data[8..12].copy_from_slice(&number.to_be_bytes());
    record(parent, name, &data)
}

/// A catalog's record of a file, with its number and flags.
pub fn file(parent: u32, name: &str, number: u32, size: u64, flags: u8) -> Vec<u8> {
    let mut data = [0; 248];
    data[1] = 2;
    data[8..12].copy_from_slice(&number.to_be_bytes());
    data[41] = flags;
    data[88..96].copy_from_slice(&size.to_be_bytes());
    record(parent, name, &data)
}

fn record(parent: u32, name: &str, data: &[u8]) -> Vec<u8> {
    let name: Vec<_> = name.encode_utf16().collect();
    let mut record = (6 + 2 * name.len() as u16).to_be_bytes().to_vec();
    record.extend(parent.to_be_bytes());
    record.extend((name.len() as u16).to_be_bytes());
    record.extend(name.iter().flat_map(|unit| unit.to_be_bytes()));
    record.extend(data);
    record
}
