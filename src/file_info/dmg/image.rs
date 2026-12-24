//! The image around the volumes: the trailer at the end of the file, the
//! property list it points to, and the tables that say where each part of the
//! disk lies in the file and how it is packed.

use std::collections::VecDeque;
use std::io::{self, Read};

use base64::Engine as _;
use quick_xml::escape::resolve_xml_entity;
use quick_xml::events::Event;
use quick_xml::Reader;

use super::{be32, be64, lzfse, Parsed, Source, Stop, MAX_READ_BYTES};

pub(super) const SECTOR: u64 = 512;
const TRAILER_BYTES: u64 = 512;
const TRAILER: &[u8] = b"koly";
/// Where a table's list of chunks starts, and how long each of them is.
const CHUNKS_AT: usize = 204;
const CHUNK_BYTES: usize = 40;
/// The most partitions an image may have. A partition map itself holds 128.
const MAX_PARTITIONS: usize = 256;
/// The most a packed chunk may unpack to. Images are made with 1 MiB or less.
const MAX_CHUNK_BYTES: u64 = 16 * 1024 * 1024;
/// How many unpacked chunks are held at once.
const KEPT_CHUNKS: usize = 4;
/// The most memory unpacking one chunk may take beside it.
const UNPACK_KIB: u32 = 64 * 1024;

pub(super) struct Image<'a> {
    source: &'a mut Source,
    pub(super) partitions: Vec<Partition>,
    /// How long the whole disk is, as the trailer says.
    pub(super) sectors: u64,
    /// The chunks unpacked last, the oldest first.
    unpacked: VecDeque<(Chunk, Vec<u8>)>,
}

pub(super) struct Partition {
    pub(super) name: String,
    pub(super) bytes: u64,
    /// By sector.
    chunks: Vec<Chunk>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Packing {
    Zero,
    Raw,
    Zlib,
    Bzip2,
    Lzfse,
    Lzma,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Chunk {
    packing: Packing,
    /// Its place in the partition, in bytes.
    start: u64,
    len: u64,
    /// Its place in the file.
    offset: u64,
    packed: u64,
}

impl Partition {
    pub(super) fn packings(&self) -> impl Iterator<Item = Packing> + '_ {
        self.chunks.iter().map(|chunk| chunk.packing)
    }
}

impl<'a> Image<'a> {
    pub(super) fn open(source: &'a mut Source) -> Parsed<Self> {
        let at = source
            .size
            .checked_sub(TRAILER_BYTES)
            .ok_or(Stop::Invalid)?;
        let trailer = read(source, at, TRAILER_BYTES)?;
        if !trailer.starts_with(TRAILER) {
            return Err(Stop::Invalid);
        }
        let data = (be64(&trailer, 24)?, be64(&trailer, 32)?);
        if !source.holds(data.0, data.1) {
            return Err(Stop::Invalid);
        }
        let xml = read(source, be64(&trailer, 216)?, be64(&trailer, 224)?)?;
        let partitions = tables(&xml)?
            .into_iter()
            .map(|table| Partition::read(table, data))
            .collect::<Parsed<_>>()?;
        Ok(Self {
            source,
            partitions,
            sectors: be64(&trailer, 492)?,
            unpacked: VecDeque::new(),
        })
    }

    /// Exactly `len` bytes of a partition, unpacked.
    pub(super) fn read(&mut self, partition: usize, at: u64, len: u64) -> Parsed<Vec<u8>> {
        let table = self.partitions.get(partition).ok_or(Stop::Invalid)?;
        let end = at.checked_add(len).ok_or(Stop::Invalid)?;
        if end > table.bytes {
            return Err(Stop::Invalid);
        }
        if len > MAX_READ_BYTES {
            return Err(Stop::Limit);
        }
        let mut bytes = Vec::with_capacity(len as usize);
        while (bytes.len() as u64) < len {
            let at = at + bytes.len() as u64;
            let chunks = &self.partitions[partition].chunks;
            let next = chunks.partition_point(|chunk| chunk.start <= at);
            let chunk = *next
                .checked_sub(1)
                .and_then(|index| chunks.get(index))
                .filter(|chunk| at - chunk.start < chunk.len)
                .ok_or(Stop::Invalid)?;
            let skip = at - chunk.start;
            let piece = (chunk.len - skip).min(end - at);
            match chunk.packing {
                Packing::Zero => bytes.resize(bytes.len() + piece as usize, 0),
                Packing::Raw if skip + piece > chunk.packed => return Err(Stop::Invalid),
                Packing::Raw => bytes.extend(read(self.source, chunk.offset + skip, piece)?),
                _ => {
                    let unpacked = self.unpack(chunk)?;
                    bytes.extend(&unpacked[skip as usize..(skip + piece) as usize]);
                }
            }
        }
        Ok(bytes)
    }

    /// All of a packed chunk.
    fn unpack(&mut self, chunk: Chunk) -> Parsed<&[u8]> {
        // The same bytes of the file, packed the same way. Where they stand in
        // a partition says nothing of them.
        let chunk = Chunk { start: 0, ..chunk };
        let index = match self.unpacked.iter().position(|(kept, _)| *kept == chunk) {
            Some(index) => index,
            None => {
                if chunk.len > MAX_CHUNK_BYTES || chunk.packed > MAX_READ_BYTES {
                    return Err(Stop::Limit);
                }
                let packed = read(self.source, chunk.offset, chunk.packed)?;
                let bytes = unpack(chunk.packing, &packed, chunk.len as usize)?;
                if self.unpacked.len() == KEPT_CHUNKS {
                    self.unpacked.pop_front();
                }
                self.unpacked.push_back((chunk, bytes));
                self.unpacked.len() - 1
            }
        };
        Ok(&self.unpacked[index].1)
    }
}

/// Bytes of the file. A read past the run's budget is a limit and not damage.
fn read(source: &mut Source, offset: u64, len: u64) -> Parsed<Vec<u8>> {
    source.bytes(offset, len).map_err(|_| {
        if source.overdrawn {
            Stop::Limit
        } else {
            Stop::Invalid
        }
    })
}

/// Exactly `len` bytes out of a packed chunk.
fn unpack(packing: Packing, packed: &[u8], len: usize) -> Parsed<Vec<u8>> {
    let mut bytes = Vec::with_capacity(len);
    // A decoder that may not take the memory it needs says so by its error.
    let mut fill = |reader: &mut dyn Read| {
        let filled = reader.take(len as u64).read_to_end(&mut bytes);
        filled.map_err(|error| match error.kind() {
            io::ErrorKind::OutOfMemory => Stop::Limit,
            _ => Stop::Invalid,
        })
    };
    match packing {
        Packing::Zlib => fill(&mut flate2::read::ZlibDecoder::new(packed))?,
        Packing::Bzip2 => fill(&mut bzip2::read::BzDecoder::new(packed))?,
        Packing::Lzma => fill(&mut lzma_rust2::XzReader::new_mem_limit(
            packed, false, UNPACK_KIB,
        ))?,
        Packing::Lzfse => {
            bytes = lzfse::decode(packed, len)?;
            bytes.len()
        }
        Packing::Zero | Packing::Raw | Packing::Other => return Err(Stop::Invalid),
    };
    (bytes.len() == len).then_some(bytes).ok_or(Stop::Invalid)
}

struct Table {
    name: String,
    data: Vec<u8>,
}

impl Partition {
    /// `data` is the place in the file all chunks have to lie in.
    fn read(Table { name, data: table }: Table, data: (u64, u64)) -> Parsed<Self> {
        if !table.starts_with(b"mish") {
            return Err(Stop::Invalid);
        }
        let bytes = |sectors: u64| sectors.checked_mul(SECTOR).ok_or(Stop::Invalid);
        let base = be64(&table, 24)?;
        let count = be32(&table, 200)? as usize;
        let listed = table.get(CHUNKS_AT..).ok_or(Stop::Invalid)?;
        if count > listed.len() / CHUNK_BYTES {
            return Err(Stop::Invalid);
        }
        let mut chunks = Vec::new();
        for entry in listed.chunks_exact(CHUNK_BYTES).take(count) {
            let packing = match be32(entry, 0)? {
                0 | 2 => Packing::Zero,
                1 => Packing::Raw,
                0x8000_0005 => Packing::Zlib,
                0x8000_0006 => Packing::Bzip2,
                0x8000_0007 => Packing::Lzfse,
                0x8000_0008 => Packing::Lzma,
                // A remark, and the end of the list.
                0x7fff_fffe | 0xffff_ffff => continue,
                _ => Packing::Other,
            };
            let mut chunk = Chunk {
                packing,
                start: bytes(be64(entry, 8)?)?,
                len: bytes(be64(entry, 16)?)?,
                offset: 0,
                packed: 0,
            };
            chunk.start.checked_add(chunk.len).ok_or(Stop::Invalid)?;
            if packing != Packing::Zero {
                let at = base.checked_add(be64(entry, 24)?).ok_or(Stop::Invalid)?;
                chunk.packed = be64(entry, 32)?;
                let end = at.checked_add(chunk.packed);
                if end.is_none_or(|end| end > data.1) {
                    return Err(Stop::Invalid);
                }
                chunk.offset = data.0 + at;
            }
            if chunk.len != 0 {
                chunks.push(chunk);
            }
        }
        chunks.sort_by_key(|chunk| chunk.start);
        Ok(Self {
            name,
            bytes: bytes(be64(&table, 16)?)?,
            chunks,
        })
    }
}

/// The tables in the property list: the dictionaries of its `blkx` array, each
/// with a name and data. The info's own tree tells only how long data is.
fn tables(xml: &[u8]) -> Parsed<Vec<Table>> {
    let mut reader = Reader::from_str(std::str::from_utf8(xml).map_err(|_| Stop::Invalid)?);
    let mut tables = Vec::<Table>::new();
    let (mut key, mut text) = (String::new(), String::new());
    let mut inside = false;
    loop {
        match reader.read_event().map_err(|_| Stop::Invalid)? {
            Event::Start(element) => {
                text.clear();
                match element.name().as_ref() {
                    "array" => inside = key == "blkx",
                    "dict" if inside => {
                        if tables.len() == MAX_PARTITIONS {
                            return Err(Stop::Limit);
                        }
                        tables.push(Table {
                            name: String::new(),
                            data: Vec::new(),
                        });
                    }
                    _ => {}
                }
            }
            Event::Text(part) => text.push_str(&part.xml10_content()),
            Event::GeneralRef(name) => match name.resolve_char_ref().map_err(|_| Stop::Invalid)? {
                Some(ch) => text.push(ch),
                None => text.push_str(resolve_xml_entity(&name).ok_or(Stop::Invalid)?),
            },
            Event::End(element) => match (element.name().as_ref(), tables.last_mut()) {
                ("key", _) => key = std::mem::take(&mut text),
                ("array", _) => inside = false,
                ("string", Some(table)) if inside && key == "Name" => {
                    table.name = std::mem::take(&mut text);
                }
                ("data", Some(table)) if inside && key == "Data" => {
                    text.retain(|ch| !ch.is_ascii_whitespace());
                    table.data = base64::engine::general_purpose::STANDARD
                        .decode(&text)
                        .map_err(|_| Stop::Invalid)?;
                }
                _ => {}
            },
            // Every image has one, if only for its empty disk.
            Event::Eof if tables.is_empty() => return Err(Stop::Invalid),
            Event::Eof => return Ok(tables),
            _ => {}
        }
    }
}

/// How an encrypted image is locked, from its first bytes.
pub(super) fn cipher(source: &mut Source) -> Parsed<Option<&'static str>> {
    const AES: u32 = 0x8000_0001;
    let header = read(source, 0, 28)?;
    Ok(match (be32(&header, 20)?, be32(&header, 24)?) {
        (AES, 128) => Some("AES-128"),
        (AES, 256) => Some("AES-256"),
        _ => None,
    })
}

pub(super) const ENCRYPTED: &[u8] = b"encrcdsa";

/// Whether a file starts as an encrypted image. Every other image is told by
/// its end, see [`has_trailer`].
pub(in crate::file_info) fn matches(head: &[u8]) -> bool {
    head.starts_with(ENCRYPTED)
}

/// Whether a file of `size` bytes ends as an image does. `read_at` fills a
/// buffer from a place in it.
pub(in crate::file_info) fn has_trailer(
    size: u64,
    read_at: impl FnOnce(&mut [u8], u64) -> io::Result<()>,
) -> bool {
    let mut last = [0; TRAILER_BYTES as usize];
    let read = size
        .checked_sub(TRAILER_BYTES)
        .map(|at| read_at(&mut last, at));
    matches!(read, Some(Ok(()))) && last.starts_with(TRAILER)
}
