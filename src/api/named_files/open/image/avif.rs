use std::io::{Read, Seek, SeekFrom};

const MAX_META_BYTES: u64 = 1024 * 1024;
const MAX_TOP_LEVEL_BOXES: usize = 128;

pub(super) fn dimensions(
    mut source: impl Read + Seek,
    prefix: &[u8],
    size: u64,
) -> Option<[u32; 2]> {
    let mut at = 0;
    let mut px = None;
    for _ in 0..MAX_TOP_LEVEL_BOXES {
        let mut header = [0; 8];
        read_at(&mut source, prefix, size, at, &mut header)?;
        let header = BoxHeader::parse(header, size.checked_sub(at)?, || {
            let mut extended = [0; 8];
            read_at(&mut source, prefix, size, at.checked_add(8)?, &mut extended)?;
            Some(extended)
        })?;
        if header.kind == *b"meta" {
            if px.is_some() || header.len > MAX_META_BYTES {
                return None;
            }
            let start = at + header.header_len;
            let end = at + header.len;
            let available = usize::try_from(start)
                .ok()
                .zip(usize::try_from(end).ok())
                .and_then(|(start, end)| prefix.get(start..end));
            px = Some(if let Some(data) = available {
                primary_dimensions(data)?
            } else {
                let mut data = vec![0; (end - start) as usize];
                read_at(&mut source, prefix, size, start, &mut data)?;
                primary_dimensions(&data)?
            });
        }
        at += header.len;
        if at == size {
            return px;
        }
    }
    None
}

fn read_at(
    reader: &mut (impl Read + Seek),
    prefix: &[u8],
    size: u64,
    at: u64,
    bytes: &mut [u8],
) -> Option<()> {
    if at.checked_add(bytes.len() as u64)? > size {
        return None;
    }
    let cached = usize::try_from(at)
        .ok()
        .and_then(|at| prefix.get(at..))
        .unwrap_or_default();
    let copied = bytes.len().min(cached.len());
    bytes[..copied].copy_from_slice(&cached[..copied]);
    if copied < bytes.len() {
        reader.seek(SeekFrom::Start(at + copied as u64)).ok()?;
        reader.read_exact(&mut bytes[copied..]).ok()?;
    }
    Some(())
}

struct BoxHeader {
    kind: [u8; 4],
    len: u64,
    header_len: u64,
}

impl BoxHeader {
    fn parse(
        bytes: [u8; 8],
        available: u64,
        extended: impl FnOnce() -> Option<[u8; 8]>,
    ) -> Option<Self> {
        let [a, b, c, d, w, x, y, z] = bytes;
        let (len, header_len) = match u32::from_be_bytes([a, b, c, d]) {
            0 => (available, 8),
            1 => (u64::from_be_bytes(extended()?), 16),
            len => (u64::from(len), 8),
        };
        (header_len <= len && len <= available).then_some(Self {
            kind: [w, x, y, z],
            len,
            header_len,
        })
    }
}

fn next_box<'a>(bytes: &mut &'a [u8]) -> Option<([u8; 4], &'a [u8])> {
    let header = BoxHeader::parse(*bytes.first_chunk()?, bytes.len() as u64, || {
        bytes.get(8..16)?.try_into().ok()
    })?;
    let (packet, rest) = bytes.split_at_checked(header.len as usize)?;
    *bytes = rest;
    Some((header.kind, &packet[header.header_len as usize..]))
}

fn primary_dimensions(data: &[u8]) -> Option<[u32; 2]> {
    let mut boxes = data.strip_prefix(&[0; 4])?; // meta FullBox header
    let mut primary = None;
    let mut iprp = None;
    while !boxes.is_empty() {
        let (kind, data) = next_box(&mut boxes)?;
        match &kind {
            b"pitm" if primary.is_none() => {
                primary = Some(match data {
                    [0, 0, 0, 0, a, b] => u32::from(u16::from_be_bytes([*a, *b])),
                    [1, 0, 0, 0, a, b, c, d] => u32::from_be_bytes([*a, *b, *c, *d]),
                    _ => return None,
                });
            }
            b"iprp" if iprp.is_none() => iprp = Some(data),
            b"pitm" | b"iprp" => return None,
            _ => {}
        }
    }
    let primary = primary.filter(|&id| id != 0)?;
    let mut boxes = iprp?;
    let mut properties = None;
    let mut associations = Vec::new();
    while !boxes.is_empty() {
        let (kind, data) = next_box(&mut boxes)?;
        match &kind {
            b"ipco" if properties.is_none() => properties = Some(data),
            b"ipco" => return None,
            b"ipma" => associate(data, primary, &mut associations)?,
            _ => {}
        }
    }
    associations.sort_unstable();
    associations.dedup();
    associated_dimensions(properties?, &associations)
}

fn take<const N: usize>(data: &mut &[u8]) -> Option<[u8; N]> {
    let (value, rest) = data.split_first_chunk()?;
    *data = rest;
    Some(*value)
}

fn associate(mut data: &[u8], primary: u32, associations: &mut Vec<usize>) -> Option<()> {
    let [version @ 0..=1, 0, 0, flags @ 0..=1] = take(&mut data)? else {
        return None;
    };
    let count = u32::from_be_bytes(take(&mut data)?);
    for _ in 0..count {
        let id = if version == 0 {
            u32::from(u16::from_be_bytes(take(&mut data)?))
        } else {
            u32::from_be_bytes(take(&mut data)?)
        };
        let [len] = take(&mut data)?;
        let width = usize::from(flags) + 1;
        let (indices, rest) = data.split_at_checked(usize::from(len) * width)?;
        data = rest;
        if id == primary {
            for index in indices.chunks_exact(width) {
                let index = if flags == 0 {
                    u16::from(index[0] & 0x7f)
                } else {
                    u16::from_be_bytes([index[0] & 0x7f, index[1]])
                };
                if index != 0 {
                    associations.push(usize::from(index));
                }
            }
        }
    }
    data.is_empty().then_some(())
}

fn associated_dimensions(mut properties: &[u8], mut indices: &[usize]) -> Option<[u32; 2]> {
    let mut index = 0;
    let mut px = None;
    while !properties.is_empty() {
        let (kind, data) = next_box(&mut properties)?;
        index += 1;
        if indices.first() == Some(&index) {
            indices = &indices[1..];
            if kind == *b"ispe" {
                let [0, 0, 0, 0, w1, w2, w3, w4, h1, h2, h3, h4] = *data else {
                    return None;
                };
                let size = super::dimensions(
                    u32::from_be_bytes([w1, w2, w3, w4]),
                    u32::from_be_bytes([h1, h2, h3, h4]),
                )?;
                if px.is_some_and(|previous| previous != size) {
                    return None;
                }
                px = Some(size);
            }
        }
    }
    if indices.is_empty() {
        px
    } else {
        None
    }
}
