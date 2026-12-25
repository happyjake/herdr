use std::io::{Read, Seek};

use crate::file_info::listing::packed;

use super::{Entry, Parsed, Sink, Source, Stop};

pub(crate) const BLOCK: u64 = 512;
pub(super) const INFLATED_BYTES: u64 = 16 * 1024 * 1024;
/// The most extended metadata one entry holds in memory.
const ATTRIBUTE_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) trait Stream {
    fn check_read(&self, len: u64) -> Parsed<()>;
    fn read(&mut self, bytes: &mut [u8]) -> Parsed<()>;
    fn skip(&mut self, len: u64) -> Parsed<()>;
    fn finish(&mut self) -> Parsed<()>;
}

impl<R: Read + Seek> Stream for Source<'_, R> {
    fn check_read(&self, len: u64) -> Parsed<()> {
        if len > self.size - self.position {
            return Err(Stop::Eof);
        }
        if len > self.available(self.position) {
            return Err(Stop::Limit);
        }
        Ok(())
    }

    fn read(&mut self, bytes: &mut [u8]) -> Parsed<()> {
        self.read_at(self.position, bytes)
    }

    fn skip(&mut self, len: u64) -> Parsed<()> {
        if len > self.size - self.position {
            return Err(Stop::Eof);
        }
        self.position += len;
        Ok(())
    }

    fn finish(&mut self) -> Parsed<()> {
        Ok(())
    }
}

/// A compressed tar, read forward within a limit.
pub(crate) struct Inflated<D> {
    decoder: D,
    left: u64,
}

impl<'a> Inflated<Box<dyn Read + 'a>> {
    pub(crate) fn gzip(source: impl Read + 'a, limit: u64) -> Parsed<Self> {
        Ok(Self::new(packed::by_ending(b".gz", source)?, limit))
    }
}

impl<D: Read> Inflated<D> {
    /// A tar as its decoder gives it.
    pub(crate) fn new(decoder: D, limit: u64) -> Self {
        Self {
            decoder,
            left: limit,
        }
    }
}

impl<D: Read> Stream for Inflated<D> {
    fn check_read(&self, len: u64) -> Parsed<()> {
        if len > self.left {
            return Err(Stop::Limit);
        }
        Ok(())
    }

    fn read(&mut self, bytes: &mut [u8]) -> Parsed<()> {
        self.check_read(bytes.len() as u64)?;
        self.decoder.read_exact(bytes)?;
        self.left -= bytes.len() as u64;
        Ok(())
    }

    fn skip(&mut self, mut len: u64) -> Parsed<()> {
        let mut buf = [0; 8192];
        while len != 0 {
            let take = len.min(self.left).min(buf.len() as u64) as usize;
            if take == 0 {
                return Err(Stop::Limit);
            }
            self.read(&mut buf[..take])?;
            len -= take as u64;
        }
        Ok(())
    }

    fn finish(&mut self) -> Parsed<()> {
        // Read the compressed trailer even when the tar terminator has already been seen.
        let mut buf = [0; 8192];
        while self.left != 0 {
            let take = self.left.min(buf.len() as u64) as usize;
            let got = self.decoder.read(&mut buf[..take])?;
            if got == 0 {
                return Ok(());
            }
            self.left -= got as u64;
        }
        Err(Stop::Limit)
    }
}

/// Hand over every entry from the start. Whether the walk ended early: the
/// sink wanted no more, or the rest cannot be read.
pub(crate) fn walk<S: Sink>(mut stream: impl Stream, sink: &mut S) -> Parsed<bool> {
    let mut defaults = Attributes::default();
    let mut next = Attributes::default();
    let mut pending = false;
    loop {
        let mut header = [0; BLOCK as usize];
        stream.read(&mut header)?;
        if header.iter().all(|&byte| byte == 0) {
            stream.read(&mut header)?;
            if pending || header.iter().any(|&byte| byte != 0) {
                return Err(Stop::Invalid);
            }
            stream.finish()?;
            return Ok(false);
        }
        check_header(&header)?;
        let raw_size = u64::try_from(number(&header[124..136]).ok_or(Stop::Invalid)?)
            .map_err(|_| Stop::Invalid)?;
        let kind = header[156];
        if matches!(kind, b'L' | b'K' | b'x' | b'g') {
            match kind {
                b'L' => {
                    let mut name = vec![0; raw_size.min(S::NAME_BYTES as u64) as usize];
                    stream.read(&mut name)?;
                    next.name = Some(field(&name).to_vec());
                    stream.skip(padded(raw_size)? - name.len() as u64)?;
                }
                b'K' => stream.skip(padded(raw_size)?)?,
                _ => {
                    stream.check_read(raw_size)?;
                    if raw_size > ATTRIBUTE_BYTES {
                        return Err(Stop::Limit);
                    }
                    let mut attributes =
                        vec![0; usize::try_from(raw_size).map_err(|_| Stop::Invalid)?];
                    stream.read(&mut attributes)?;
                    parse_pax(
                        &attributes,
                        if kind == b'g' {
                            &mut defaults
                        } else {
                            &mut next
                        },
                        S::NAME_BYTES,
                    )?;
                    stream.skip(padded(raw_size)? - raw_size)?;
                }
            }
            pending |= kind != b'g';
            continue;
        }

        let attrs = std::mem::take(&mut next);
        let stored_size = attrs.size.or(defaults.size).unwrap_or(raw_size);
        let mut name = attrs.name.as_deref().or(defaults.name.as_deref());
        if defaults.sparse.is_some() {
            return Ok(true);
        }
        let logical_size = match (kind, attrs.sparse.as_ref()) {
            (b'S', None) => {
                let Some(size) = old_gnu_sparse_size(&mut stream, &header)? else {
                    return Ok(true);
                };
                size
            }
            (b'0' | 0, Some(sparse)) => {
                let Some((sparse_name, size)) = sparse.display() else {
                    return Ok(true);
                };
                name = sparse_name.or(name);
                size
            }
            (_, Some(_)) => return Ok(true),
            (_, None) => stored_size,
        };
        let sparse = kind == b'S' || attrs.sparse.is_some();
        let padding = padded(stored_size)? - stored_size;
        let short_name;
        let name = if let Some(name) = name {
            name
        } else {
            short_name = header_name(&header);
            &short_name
        };
        if name.is_empty() {
            return Err(Stop::Invalid);
        }
        let modified_ms = attrs.modified_ms.or(defaults.modified_ms).or_else(|| {
            let raw = &header[136..148];
            (!raw.iter().all(|&byte| matches!(byte, 0 | b' ')))
                .then(|| number(raw)?.checked_mul(1000))
                .flatten()
        });
        let entry = Entry {
            name: &String::from_utf8_lossy(name),
            stored: name,
            backslashes: false,
            dir: kind == b'5',
            size: logical_size,
            packed: None,
            modified_ms,
        };
        if !sink.push(entry)? {
            return Ok(true);
        }
        let read = match sink.content((!sparse).then_some(stored_size)) {
            Some(content) => copy(&mut stream, stored_size, content),
            None => stream.skip(stored_size),
        };
        match read {
            Err(Stop::Eof) => return Ok(true),
            result => result?,
        }
        stream.skip(padding)?;
        pending = false;
    }
}

/// Read a piece at a time, whatever size the header claims.
fn copy(stream: &mut impl Stream, mut len: u64, content: &mut Vec<u8>) -> Parsed<()> {
    let mut buf = [0; 8192];
    while len != 0 {
        let piece = &mut buf[..len.min(8192) as usize];
        stream.read(piece)?;
        content.extend_from_slice(piece);
        len -= piece.len() as u64;
    }
    Ok(())
}

fn old_gnu_sparse_size(
    stream: &mut impl Stream,
    header: &[u8; BLOCK as usize],
) -> Parsed<Option<u64>> {
    let real_size = &header[483..495];
    if header[257..265] != *b"ustar  \0" || field(real_size).is_empty() {
        return Ok(None);
    }
    let Some(size) = number(real_size).filter(|&size| size >= 0) else {
        return Ok(None);
    };
    let mut extended = header[482];
    loop {
        match extended {
            0 | b'0' => return Ok(Some(u64::try_from(size).unwrap_or(u64::MAX))),
            1 | b'1' => {
                let mut block = [0; BLOCK as usize];
                match stream.read(&mut block) {
                    Err(Stop::Eof) => return Ok(None),
                    result => result?,
                }
                extended = block[504];
            }
            _ => return Ok(None),
        }
    }
}

fn padded(size: u64) -> Parsed<u64> {
    let blocks = size.div_ceil(BLOCK);
    blocks.checked_mul(BLOCK).ok_or(Stop::Invalid)
}

pub(crate) fn valid_header_prefix(prefix: &[u8]) -> bool {
    prefix
        .first_chunk::<{ BLOCK as usize }>()
        .is_some_and(|header| check_header(header).is_ok())
}

fn check_header(header: &[u8; BLOCK as usize]) -> Parsed<()> {
    if header[148..156] == [0; 8] {
        return Err(Stop::Invalid);
    }
    let expected = number(&header[148..156]).ok_or(Stop::Invalid)?;
    let unsigned: i128 = header[..148]
        .iter()
        .chain(&header[156..])
        .map(|&byte| i128::from(byte))
        .sum();
    let signed: i128 = header[..148]
        .iter()
        .chain(&header[156..])
        .map(|&byte| i128::from(byte as i8))
        .sum();
    if expected != unsigned + 8 * i128::from(b' ') && expected != signed + 8 * i128::from(b' ') {
        return Err(Stop::Invalid);
    }
    Ok(())
}

fn number(raw: &[u8]) -> Option<i128> {
    let (&first, rest) = raw.split_first()?;
    if first & 0x80 != 0 {
        // GNU binary numbers are signed, with the top bit marking the encoding.
        let value = i128::from(first & 0x7f) - if first & 0x40 == 0 { 0 } else { 128 };
        rest.iter().try_fold(value, |value, &byte| {
            value.checked_mul(256)?.checked_add(i128::from(byte))
        })
    } else {
        let digits = raw.trim_ascii_start();
        let end = digits
            .iter()
            .position(|byte| !matches!(byte, b'0'..=b'7'))
            .unwrap_or(digits.len());
        if digits[end..].iter().any(|&byte| !matches!(byte, 0 | b' ')) {
            return None;
        }
        digits[..end].iter().try_fold(0i128, |value, &byte| {
            value.checked_mul(8)?.checked_add(i128::from(byte - b'0'))
        })
    }
}

fn field(raw: &[u8]) -> &[u8] {
    raw.split(|&byte| byte == 0).next().unwrap_or_default()
}

fn header_name(header: &[u8; BLOCK as usize]) -> Vec<u8> {
    let mut name = Vec::new();
    if header[257..263] == *b"ustar\0" {
        name.extend(field(&header[345..500]));
        if !name.is_empty() {
            name.push(b'/');
        }
    }
    name.extend(field(&header[..100]));
    name
}

#[derive(Default)]
struct Attributes {
    name: Option<Vec<u8>>,
    size: Option<u64>,
    modified_ms: Option<i128>,
    sparse: Option<PaxSparse>,
}

#[derive(Default)]
struct PaxSparse {
    name: Option<Vec<u8>>,
    size: Option<u64>,
    real_size: Option<u64>,
    major: Option<u64>,
    minor: Option<u64>,
    has_map: bool,
    unsupported: bool,
}

impl PaxSparse {
    fn read(&mut self, key: &[u8], value: &[u8], name_bytes: usize) -> Option<()> {
        match key {
            b"name" => self.name = bounded_name(value, name_bytes),
            b"size" => self.size = Some(decimal_text(value)?.parse().unwrap_or(u64::MAX)),
            b"realsize" => self.real_size = Some(decimal_text(value)?.parse().unwrap_or(u64::MAX)),
            b"major" => self.major = Some(decimal(value)?),
            b"minor" => self.minor = Some(decimal(value)?),
            b"map" => self.has_map = true,
            // The tar header's stored size already includes the sparse payload.
            b"numblocks" | b"offset" | b"numbytes" => {}
            _ => return None,
        }
        Some(())
    }

    fn display(&self) -> Option<(Option<&[u8]>, u64)> {
        let name_required = match (self.major, self.minor) {
            (None, None) => self.has_map,
            (Some(0), Some(0)) => false,
            (Some(0), Some(1)) | (Some(1), Some(0)) => true,
            _ => return None,
        };
        if self.unsupported || (name_required && self.name.is_none()) {
            return None;
        }
        Some((self.name.as_deref(), self.real_size.or(self.size)?))
    }
}

fn bounded_name(bytes: &[u8], most: usize) -> Option<Vec<u8>> {
    (!bytes.is_empty()).then(|| bytes[..bytes.len().min(most)].to_vec())
}

fn parse_pax(mut bytes: &[u8], attrs: &mut Attributes, name_bytes: usize) -> Parsed<()> {
    while !bytes.is_empty() {
        // A decimal length fitting this record can have at most 20 digits.
        let space = bytes
            .iter()
            .take(21)
            .position(|&byte| byte == b' ')
            .ok_or(Stop::Invalid)?;
        let end: usize = decimal(&bytes[..space]).ok_or(Stop::Invalid)?;
        let field = bytes
            .get(space + 1..end)
            .and_then(|record| record.strip_suffix(b"\n"))
            .ok_or(Stop::Invalid)?;
        bytes = &bytes[end..];
        let equal = field
            .iter()
            .position(|&byte| byte == b'=')
            .ok_or(Stop::Invalid)?;
        let value = &field[equal + 1..];
        let key = &field[..equal];
        match key {
            b"path" => attrs.name = bounded_name(value, name_bytes),
            b"size" => {
                attrs.size = if value.is_empty() {
                    None
                } else {
                    Some(decimal(value).ok_or(Stop::Invalid)?)
                }
            }
            b"mtime" => {
                attrs.modified_ms = if value.is_empty() {
                    None
                } else {
                    Some(pax_time(value).ok_or(Stop::Invalid)?)
                }
            }
            _ => {
                if let Some(key) = key.strip_prefix(b"GNU.sparse.") {
                    let sparse = attrs.sparse.get_or_insert_with(PaxSparse::default);
                    sparse.unsupported |= sparse.read(key, value, name_bytes).is_none();
                }
            }
        }
    }
    Ok(())
}

fn decimal<T: std::str::FromStr>(bytes: &[u8]) -> Option<T> {
    decimal_text(bytes)?.parse().ok()
}

fn decimal_text(bytes: &[u8]) -> Option<&str> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(bytes).ok()
}

fn pax_time(bytes: &[u8]) -> Option<i128> {
    let (negative, data) = if let Some(data) = bytes.strip_prefix(b"-") {
        (true, data)
    } else {
        (false, bytes)
    };
    let mut parts = data.splitn(2, |&byte| byte == b'.');
    let seconds = decimal_text(parts.next()?)?
        .parse::<i128>()
        .unwrap_or(i128::MAX);
    let fraction = parts.next().unwrap_or_default();
    if !fraction.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let ms = fraction
        .iter()
        .copied()
        .chain(b"000".iter().copied())
        .take(3)
        .fold(0, |ms, byte| ms * 10 + i128::from(byte - b'0'));
    let time = seconds.saturating_mul(1000).saturating_add(ms);
    Some(if negative { -time } else { time })
}
