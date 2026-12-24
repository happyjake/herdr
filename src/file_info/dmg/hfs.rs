//! HFS+ and HFSX volumes: the leaves of the catalog, which are one list.

use std::collections::HashSet;

use super::volume::{Catalog, Facts, Name, Room, UNKNOWN};
use super::{be16, be32, be64, field, Image, Parsed, Stop};

/// The numbers of the folder that holds the top one, and of the top one.
const ABOVE_ROOT: u32 = 1;
const ROOT: u32 = 2;
const NODE_HEADER: usize = 14;
/// The folder that holds the files hard links stand for.
const LINKED_FILES: &str = "\0\0\0\0HFS+ Private Data";
const LINKED_FOLDERS: &str = ".HFS+ Private Directory Data\r";
/// The journal, two files at the top that no system shows.
const JOURNAL: [&str; 2] = [".journal", ".journal_info_block"];
/// Where the numbers of linked files start here. Catalog numbers are shorter.
const LINKED: u64 = 1 << 32;
/// Time is counted from the start of 1904.
const EPOCH: i128 = 2_082_844_800;
/// A flag of a file whose size only its attributes tell.
const COMPRESSED: u8 = 0x20;

/// A file of the volume, by the places of its first eight pieces.
struct Fork {
    len: u64,
    block: u64,
    pieces: [(u64, u64); 8],
}

impl Fork {
    /// The catalog, as the volume's header describes it.
    fn catalog(image: &mut Image, partition: usize) -> Parsed<Self> {
        let header = image.read(partition, 1024, 512)?;
        let mut pieces = [(0, 0); 8];
        for (index, piece) in pieces.iter_mut().enumerate() {
            let at = 288 + 8 * index;
            *piece = (be32(&header, at)?.into(), be32(&header, at + 4)?.into());
        }
        Ok(Self {
            len: be64(&header, 272)?,
            block: be32(&header, 40)?.into(),
            pieces,
        })
    }

    fn read(
        &self,
        image: &mut Image,
        partition: usize,
        mut at: u64,
        len: usize,
    ) -> Parsed<Vec<u8>> {
        let end = at.checked_add(len as u64);
        if end.is_none_or(|end| end > self.len) {
            return Err(Stop::Invalid);
        }
        let mut bytes = Vec::with_capacity(len);
        for &(start, count) in &self.pieces {
            // Both factors have 32 bits.
            let (start, count) = (start * self.block, count * self.block);
            if at >= count {
                at -= count;
                continue;
            }
            let piece = (count - at).min((len - bytes.len()) as u64);
            let from = start.checked_add(at).ok_or(Stop::Invalid)?;
            bytes.extend(image.read(partition, from, piece)?);
            at = 0;
            if bytes.len() == len {
                return Ok(bytes);
            }
        }
        // More pieces are listed elsewhere, which is not followed.
        Err(Stop::Limit)
    }
}

/// The catalog's leaves, each read once.
struct Leaves<'i, 'a> {
    image: &'i mut Image<'a>,
    partition: usize,
    fork: Fork,
    node_bytes: usize,
    next: u32,
    seen: HashSet<u32>,
}

impl<'i, 'a> Leaves<'i, 'a> {
    fn new(image: &'i mut Image<'a>, partition: usize) -> Parsed<Self> {
        let fork = Fork::catalog(image, partition)?;
        let header = fork.read(image, partition, 0, 512)?;
        let node_bytes = usize::from(be16(&header, NODE_HEADER + 18)?);
        if !node_bytes.is_power_of_two() || node_bytes < 512 {
            return Err(Stop::Invalid);
        }
        Ok(Self {
            image,
            partition,
            fork,
            node_bytes,
            next: be32(&header, NODE_HEADER + 10)?,
            seen: HashSet::new(),
        })
    }

    fn next(&mut self) -> Parsed<Option<Leaf>> {
        const IS_LEAF: u8 = 0xff;
        if self.next == 0 {
            return Ok(None);
        }
        if !self.seen.insert(self.next) {
            return Err(Stop::Invalid);
        }
        let at = u64::from(self.next) * self.node_bytes as u64;
        let bytes = self
            .fork
            .read(self.image, self.partition, at, self.node_bytes)?;
        if bytes[8] != IS_LEAF {
            return Err(Stop::Invalid);
        }
        self.next = be32(&bytes, 0)?;
        Ok(Some(Leaf {
            count: be16(&bytes, 10)?.into(),
            bytes,
        }))
    }
}

struct Leaf {
    bytes: Vec<u8>,
    count: usize,
}

struct Record<'a> {
    parent: u32,
    name: Name,
    data: &'a [u8],
}

impl Leaf {
    fn record(&self, index: usize) -> Parsed<Record<'_>> {
        // The places of the records are listed from the end of the node.
        let place = |index: usize| {
            let at = self.bytes.len().checked_sub(2 * (index + 1));
            let at = at.ok_or(Stop::Invalid)?;
            be16(&self.bytes, at).map(usize::from)
        };
        let record = self
            .bytes
            .get(place(index)?..place(index + 1)?)
            .ok_or(Stop::Invalid)?;
        let (key, data) = record
            .get(2..)
            .and_then(|rest| rest.split_at_checked(be16(record, 0).ok()?.into()))
            .ok_or(Stop::Invalid)?;
        let units = key
            .get(6..6 + 2 * usize::from(be16(key, 4)?))
            .ok_or(Stop::Invalid)?;
        let units = units.chunks_exact(2);
        Ok(Record {
            parent: be32(key, 0)?,
            name: Name::from_utf16(units.map(|unit| u16::from_be_bytes([unit[0], unit[1]]))),
            data,
        })
    }
}

/// The volume's name, which is its top folder's. That record comes first.
pub(super) fn name(image: &mut Image, partition: usize) -> Parsed<String> {
    let leaf = Leaves::new(image, partition)?.next()?;
    let leaf = leaf.ok_or(Stop::Invalid)?;
    let first = leaf.record(0)?;
    (first.parent == ABOVE_ROOT)
        .then(|| first.name.text().to_owned())
        .ok_or(Stop::Invalid)
}

pub(super) fn catalog(image: &mut Image, partition: usize, room: &Room) -> Parsed<Catalog> {
    const FOLDER: u16 = 1;
    const FILE: u16 = 2;
    let mut leaves = Leaves::new(image, partition)?;
    let mut catalog = Catalog::new(ROOT.into(), room);
    let mut linked_files = None;
    while let Some(leaf) = leaves.next()? {
        for index in 0..leaf.count {
            let Record { parent, name, data } = leaf.record(index)?;
            match be16(data, 0)? {
                FOLDER => {
                    let number = be32(data, 8)?;
                    if parent == ABOVE_ROOT {
                        catalog.name = name.text().to_owned();
                        continue;
                    }
                    if parent == ROOT && name.text() == LINKED_FILES {
                        linked_files = Some(number);
                        catalog.hide(number.into());
                    } else if parent == ROOT && name.text() == LINKED_FOLDERS {
                        catalog.hide(number.into());
                    }
                    catalog.folder(number.into(), parent.into(), name)?;
                }
                FILE if parent == ROOT && JOURNAL.contains(&name.text()) => {}
                FILE => {
                    let facts = Facts {
                        size: if field::<1>(data, 41)?[0] & COMPRESSED == 0 {
                            be64(data, 88)?
                        } else {
                            UNKNOWN
                        },
                        modified_ms: (i128::from(be32(data, 16)?) - EPOCH) * 1000,
                    };
                    let mut number = u64::from(be32(data, 8)?);
                    if linked_files == Some(parent) {
                        // Its name ends in the number links know it by.
                        let linked = name.text().strip_prefix("iNode");
                        if let Some(linked) = linked.and_then(|number| number.parse::<u32>().ok()) {
                            catalog.facts(LINKED | u64::from(linked), facts)?;
                        }
                        continue;
                    }
                    if &field::<8>(data, 48)? == b"hlnkhfs+" {
                        number = LINKED | u64::from(be32(data, 44)?);
                    } else {
                        catalog.facts(number, facts)?;
                    }
                    catalog.file(number, parent.into(), name)?;
                }
                // The way back from a number to its record.
                _ => {}
            }
        }
    }
    Ok(catalog)
}
