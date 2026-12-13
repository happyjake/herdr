use std::io::{BufReader, Read, Seek};

use flate2::bufread::MultiGzDecoder;

use super::{Index, Parsed, Source, Stop, RAW_NAME_BYTES};

const BLOCK: u64 = 512;
const INFLATED_BYTES: u64 = 16 * 1024 * 1024;

pub(super) trait Stream {
    fn check_read(&self, len: u64) -> Parsed<()>;
    fn read(&mut self, bytes: &mut [u8]) -> Parsed<()>;
    fn skip(&mut self, len: u64) -> Parsed<()>;
    fn finish(&mut self) -> Parsed<()>;
}

impl<R: Read + Seek> Stream for Source<'_, R> {
    fn check_read(&self, len: u64) -> Parsed<()> {
        if len > self.size - self.position {
            return Err(Stop::Invalid);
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
        self.position = self
            .position
            .checked_add(len)
            .filter(|&end| end <= self.size)
            .ok_or(Stop::Invalid)?;
        Ok(())
    }

    fn finish(&mut self) -> Parsed<()> {
        Ok(())
    }
}

pub(super) struct Gzip<R: Read> {
    decoder: MultiGzDecoder<BufReader<R>>,
    left: u64,
}

impl<R: Read> Gzip<R> {
    pub(super) fn new(source: R) -> Self {
        Self {
            decoder: MultiGzDecoder::new(BufReader::new(source)),
            left: INFLATED_BYTES,
        }
    }
}

impl<R: Read> Stream for Gzip<R> {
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
        self.check_read(len)?;
        let mut buf = [0; 8192];
        while len != 0 {
            let take = len.min(buf.len() as u64) as usize;
            self.read(&mut buf[..take])?;
            len -= take as u64;
        }
        Ok(())
    }

    fn finish(&mut self) -> Parsed<()> {
        // Read the gzip trailer even when the tar terminator has already been seen.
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

pub(super) fn walk(mut stream: impl Stream, index: &mut Index) -> Parsed<bool> {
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
                    let mut name = [0; RAW_NAME_BYTES];
                    let take = raw_size.min(name.len() as u64) as usize;
                    stream.read(&mut name[..take])?;
                    let raw = field(&name[..take]);
                    next.name = Some(Name {
                        bytes: raw.to_vec(),
                        clipped: raw.len() == take && raw_size > take as u64,
                    });
                    stream.skip(padded(raw_size)? - take as u64)?;
                }
                b'K' => stream.skip(padded(raw_size)?)?,
                _ => {
                    stream.check_read(raw_size)?;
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
                    )?;
                    stream.skip(padded(raw_size)? - raw_size)?;
                }
            }
            pending |= kind != b'g';
            continue;
        }

        let attrs = std::mem::take(&mut next);
        let size = attrs.size.or(defaults.size).unwrap_or(raw_size);
        let name = attrs.name.as_ref().or(defaults.name.as_ref());
        let short_name;
        let (name, clipped) = if let Some(name) = name {
            (name.bytes.as_slice(), name.clipped)
        } else {
            short_name = header_name(&header);
            (short_name.as_slice(), false)
        };
        if name.is_empty() {
            return Err(Stop::Invalid);
        }
        let modified_ms = attrs.modified_ms.or(defaults.modified_ms).or_else(|| {
            let raw = &header[136..148];
            (!raw.iter().all(|&byte| matches!(byte, 0 | b' ')))
                .then(|| number(raw)?.checked_mul(1000)?.try_into().ok())
                .flatten()
        });
        if !index.push(name, clipped, size, modified_ms, kind == b'5')? {
            return Ok(true);
        }
        stream.skip(padded(size)?)?;
        pending = false;
    }
}

fn padded(size: u64) -> Parsed<u64> {
    let blocks = size.div_ceil(BLOCK);
    blocks.checked_mul(BLOCK).ok_or(Stop::Invalid)
}

pub(super) fn valid_header_prefix(prefix: &[u8]) -> bool {
    prefix
        .first_chunk::<{ BLOCK as usize }>()
        .is_some_and(|header| check_header(header).is_ok())
}

fn check_header(header: &[u8; BLOCK as usize]) -> Parsed<()> {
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
    name: Option<Name>,
    size: Option<u64>,
    modified_ms: Option<i64>,
}

struct Name {
    bytes: Vec<u8>,
    clipped: bool,
}

fn parse_pax(mut bytes: &[u8], attrs: &mut Attributes) -> Parsed<()> {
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
        match &field[..equal] {
            b"path" => {
                attrs.name = (!value.is_empty()).then(|| Name {
                    bytes: value[..value.len().min(RAW_NAME_BYTES)].to_vec(),
                    clipped: value.len() > RAW_NAME_BYTES,
                })
            }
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
            _ => {}
        }
    }
    Ok(())
}

fn decimal<T: std::str::FromStr>(bytes: &[u8]) -> Option<T> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

fn pax_time(bytes: &[u8]) -> Option<i64> {
    let (negative, data) = if let Some(data) = bytes.strip_prefix(b"-") {
        (true, data)
    } else {
        (false, bytes)
    };
    let mut parts = data.splitn(2, |&byte| byte == b'.');
    let seconds: i128 = decimal(parts.next()?)?;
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
    let time = seconds.checked_mul(1000)?.checked_add(ms)?;
    (if negative { -time } else { time }).try_into().ok()
}
