//! APFS containers: from the superblock through the maps that say where an
//! object is now, to the tree that holds a volume's names.

use std::collections::{HashMap, HashSet};

use super::volume::{Catalog, Facts, Name, Room, UNKNOWN};
use super::{field, le16, le32, le64, Image, Parsed, Stop};

/// What an object says it is.
const VOLUME: u16 = 0x0d;
const MAP: u16 = 0x0b;
const TREE_ROOT: u16 = 2;
const TREE_NODE: u16 = 3;
/// The numbers of the folder that holds the top one, and of the top one.
const ABOVE_ROOT: u64 = 1;
const ROOT: u64 = 2;
/// How many volumes a container has room for.
const MAX_VOLUMES: usize = 100;
/// The most nodes one tree may have, and objects one map may tell of.
const MAX_NODES: usize = 1 << 18;
const MAX_DEPTH: usize = 16;

struct Container<'i, 'a> {
    image: &'i mut Image<'a>,
    partition: usize,
    block: u64,
}

struct Volume {
    name: String,
    encrypted: bool,
    /// Its names are not stored with a hash.
    plain_names: bool,
    /// Its tree is found through its map.
    mapped: bool,
    map: u64,
    root: u64,
}

impl Container<'_, '_> {
    fn object(&mut self, block: u64, kinds: &[u16]) -> Parsed<Vec<u8>> {
        let at = block.checked_mul(self.block).ok_or(Stop::Invalid)?;
        let bytes = self.image.read(self.partition, at, self.block)?;
        let kind = le16(&bytes, 24)?;
        kinds.contains(&kind).then_some(bytes).ok_or(Stop::Invalid)
    }

    /// Where the objects of the map at `block` are, each at its newest.
    fn map(&mut self, block: u64) -> Parsed<HashMap<u64, u64>> {
        const DELETED: u32 = 1;
        let map = self.object(block, &[MAP])?;
        let mut places = HashMap::new();
        self.walk(le64(&map, 48)?, Some, |key, value| {
            let (object, change) = (le64(key, 0)?, le64(key, 8)?);
            let place = (le32(value, 0)? & DELETED == 0).then_some(le64(value, 8)?);
            let newest = places.entry(object).or_insert((change, place));
            if newest.0 <= change {
                *newest = (change, place);
            }
            if places.len() > MAX_NODES {
                return Err(Stop::Limit);
            }
            Ok(())
        })?;
        Ok(places
            .into_iter()
            .filter_map(|(object, (_, place))| Some((object, place?)))
            .collect())
    }

    /// Every record of the tree at `root`, each node read once. A level is read
    /// in the order of its places, so that a packed piece is unpacked once.
    fn walk(
        &mut self,
        root: u64,
        place: impl Fn(u64) -> Option<u64>,
        mut leaf: impl FnMut(&[u8], &[u8]) -> Parsed<()>,
    ) -> Parsed<()> {
        let mut level = vec![root];
        let mut seen = HashSet::from([root]);
        for _ in 0..MAX_DEPTH {
            level.sort_unstable();
            let mut below = Vec::new();
            for block in level {
                let node = Node::new(self.object(block, &[TREE_ROOT, TREE_NODE])?)?;
                for index in 0..node.count {
                    let (key, value) = node.record(index)?;
                    if node.leaf {
                        leaf(key, value)?;
                        continue;
                    }
                    let block = place(le64(value, 0)?).ok_or(Stop::Invalid)?;
                    if !seen.insert(block) {
                        return Err(Stop::Invalid);
                    }
                    if seen.len() > MAX_NODES {
                        return Err(Stop::Limit);
                    }
                    below.push(block);
                }
            }
            if below.is_empty() {
                return Ok(());
            }
            level = below;
        }
        Err(Stop::Limit)
    }
}

struct Node {
    bytes: Vec<u8>,
    leaf: bool,
    /// Keys and values have the lengths a map's have, and only places are listed.
    fixed: bool,
    count: usize,
    /// Where the places are listed, and where keys start and values end.
    places: usize,
    keys: usize,
    values: usize,
}

impl Node {
    fn new(bytes: Vec<u8>) -> Parsed<Self> {
        const IS_ROOT: u16 = 1;
        const IS_LEAF: u16 = 2;
        const IS_FIXED: u16 = 4;
        const HEADER: usize = 56;
        // What a root says of its whole tree, at its end.
        const TREE_FACTS: usize = 40;
        let flags = le16(&bytes, 32)?;
        let places = HEADER + usize::from(le16(&bytes, 40)?);
        Ok(Self {
            leaf: flags & IS_LEAF != 0,
            fixed: flags & IS_FIXED != 0,
            count: le32(&bytes, 36)? as usize,
            places,
            keys: places + usize::from(le16(&bytes, 42)?),
            values: bytes.len() - if flags & IS_ROOT != 0 { TREE_FACTS } else { 0 },
            bytes,
        })
    }

    fn record(&self, index: usize) -> Parsed<(&[u8], &[u8])> {
        let word = |at: usize| {
            let at = self.places + index * if self.fixed { 4 } else { 8 } + at;
            // The list ends where the keys start.
            (at < self.keys)
                .then(|| le16(&self.bytes, at).map(usize::from))
                .ok_or(Stop::Invalid)?
        };
        let (key, key_len, value, value_len) = if self.fixed {
            (word(0)?, 16, word(2)?, if self.leaf { 16 } else { 8 })
        } else {
            (word(0)?, word(2)?, word(4)?, word(6)?)
        };
        let key = self.keys + key;
        let value = self.values.checked_sub(value).ok_or(Stop::Invalid)?;
        let range = |from: usize, len: usize| {
            let end = from + len;
            let bytes = self.bytes.get(from..end).filter(|_| end <= self.values);
            bytes.ok_or(Stop::Invalid)
        };
        Ok((range(key, key_len)?, range(value, value_len)?))
    }
}

/// The container and its volumes. The first block is a copy of the newest
/// superblock in every image whose volumes were detached before it was made.
fn volumes<'i, 'a>(
    image: &'i mut Image<'a>,
    partition: usize,
) -> Parsed<(Container<'i, 'a>, Vec<Volume>)> {
    let start = image.read(partition, 0, 4096)?;
    let block = le32(&start, 36)?;
    if !block.is_power_of_two() || !(4096..=65536).contains(&block) {
        return Err(Stop::Invalid);
    }
    let mut container = Container {
        image,
        partition,
        block: block.into(),
    };
    let places = container.map(le64(&start, 160)?)?;
    let mut volumes = Vec::new();
    for index in 0..MAX_VOLUMES {
        let number = le64(&start, 184 + 8 * index)?;
        if number == 0 {
            continue;
        }
        const PLAIN: u64 = 1;
        // Names compared without case, or without regard to their spelling.
        const HASHED: u64 = 1 | 8;
        const NOT_MAPPED: u32 = 0xc000_0000;
        let place = places.get(&number).ok_or(Stop::Invalid)?;
        let volume = container.object(*place, &[VOLUME])?;
        let name = &field::<256>(&volume, 704)?;
        let len = name.iter().position(|&byte| byte == 0);
        volumes.push(Volume {
            name: String::from_utf8_lossy(&name[..len.unwrap_or(name.len())]).into_owned(),
            encrypted: le64(&volume, 264)? & PLAIN == 0,
            plain_names: le64(&volume, 56)? & HASHED == 0,
            mapped: le32(&volume, 116)? & NOT_MAPPED == 0,
            map: le64(&volume, 128)?,
            root: le64(&volume, 136)?,
        });
    }
    if volumes.iter().any(|volume| volume.encrypted) {
        return Err(Stop::Encrypted);
    }
    // The tree of a sealed volume is another one.
    if volumes.iter().any(|volume| !volume.mapped) {
        return Err(Stop::Invalid);
    }
    Ok((container, volumes))
}

pub(super) fn names(image: &mut Image, partition: usize) -> Parsed<Vec<String>> {
    let (_, volumes) = volumes(image, partition)?;
    Ok(volumes.into_iter().map(|volume| volume.name).collect())
}

pub(super) fn catalogs(image: &mut Image, partition: usize, room: &Room) -> Parsed<Vec<Catalog>> {
    let (mut container, volumes) = volumes(image, partition)?;
    volumes
        .into_iter()
        .map(|volume| {
            let places = container.map(volume.map)?;
            let place = |number: u64| places.get(&number).copied();
            let mut catalog = Catalog::new(ROOT, room);
            let root = place(volume.root).ok_or(Stop::Invalid)?;
            container.walk(root, place, |key, value| {
                record(&mut catalog, volume.plain_names, key, value)
            })?;
            catalog.name = volume.name;
            Ok(catalog)
        })
        .collect()
}

fn record(catalog: &mut Catalog, plain_names: bool, key: &[u8], value: &[u8]) -> Parsed<()> {
    const INODE: u64 = 3;
    const NAME: u64 = 9;
    let head = le64(key, 0)?;
    let number = head & ((1 << 60) - 1);
    match head >> 60 {
        INODE => {
            // Kept once however many names it has. A folder's is not shown.
            catalog.facts(number, facts(value)?)
        }
        NAME => {
            const FOLDER: u16 = 4;
            let (at, len) = if plain_names {
                (10, le16(key, 8)?.into())
            } else {
                (12, le32(key, 8)? as usize & 0x3ff)
            };
            // The length counts the zero at the end.
            let name = len.checked_sub(1).and_then(|len| key.get(at..at + len));
            let name = Name::from_utf8(name.ok_or(Stop::Invalid)?);
            let entry = le64(value, 0)?;
            if le16(value, 16)? & 0xf != FOLDER {
                return catalog.file(entry, number, name);
            }
            // Beside the top folder is one the file system keeps for itself.
            if number == ABOVE_ROOT && entry != ROOT {
                catalog.hide(entry);
            }
            catalog.folder(entry, number, name)
        }
        _ => Ok(()),
    }
}

fn facts(inode: &[u8]) -> Parsed<Facts> {
    const KNOWS_UNPACKED_SIZE: u64 = 0x0004_0000;
    const COMPRESSED: u32 = 0x20;
    const DATA: u8 = 8;
    const IS_FILE: u16 = 0o100_000;
    let size = if le32(inode, 68)? & COMPRESSED != 0 {
        if le64(inode, 48)? & KNOWS_UNPACKED_SIZE != 0 {
            le64(inode, 84)?
        } else {
            UNKNOWN
        }
    } else if le16(inode, 80)? & 0o170_000 != IS_FILE {
        UNKNOWN
    } else {
        match extra(inode, DATA)? {
            Some(data) => le64(data, 0)?,
            None => 0,
        }
    };
    Ok(Facts {
        size,
        modified_ms: i128::from(le64(inode, 24)?) / 1_000_000,
    })
}

/// One of the fields an inode may have after the fixed ones.
fn extra(inode: &[u8], wanted: u8) -> Parsed<Option<&[u8]>> {
    const LIST: usize = 92;
    if inode.len() == LIST {
        return Ok(None);
    }
    let count = usize::from(le16(inode, LIST)?);
    let mut at = LIST + 4 + 4 * count;
    for index in 0..count {
        let entry = field::<4>(inode, LIST + 4 + 4 * index)?;
        let len = usize::from(le16(&entry, 2)?);
        if entry[0] == wanted {
            return inode.get(at..at + len).map(Some).ok_or(Stop::Invalid);
        }
        at += len.next_multiple_of(8);
    }
    Ok(None)
}
