pub(crate) mod tar;
pub(crate) mod zip;

pub(super) use tar::valid_header_prefix as valid_tar_header;

pub(super) use zip::holds as zip_holds;

use std::io::{self, Read, Seek, SeekFrom};

use crate::api::schema::{
    PaneFileArchive, PaneFileArchiveEntry, PaneFileArchiveFormat, PaneFileInfo, PaneFileKind,
    PaneFileListing,
};

use super::{encode_with, head, Details, Failure, MAX_INITIAL_REQUEST_BYTES};

const READ_BYTES: u64 = 16 * 1024 * 1024;
const ENTRY_COUNT: usize = 1000;
const ENTRY_JSON_BYTES: usize = 768 * 1024;
const NAME_BYTES: usize = 1024;
const MAX_EXACT_INTEGER: u64 = (1 << 53) - 1;
// A final UTF-8 character can span the display boundary.
const RAW_NAME_BYTES: usize = NAME_BYTES + 4;

type Format = PaneFileArchiveFormat;

impl Format {
    pub(super) fn media_type(self) -> &'static str {
        match self {
            Self::Zip => "application/zip",
            Self::Tar => "application/x-tar",
            Self::TarGz => "application/gzip",
            Self::Unknown => "application/octet-stream",
        }
    }

    /// The word clients see, which is also the container the helper lists.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Zip => "zip",
            Self::Tar => "tar",
            Self::TarGz => "tar.gz",
            Self::Unknown => "",
        }
    }
}

pub(super) fn preview(
    id: &str,
    mut file: PaneFileInfo,
    source: impl Read + Seek,
    prefix: &[u8],
    format: Format,
    listing: Option<PaneFileListing>,
) -> Result<(String, PaneFileKind), Failure> {
    let mut archive_file = file.clone();
    archive_file.kind = PaneFileKind::Archive;
    archive_file.media_type = format.media_type().into();
    let empty = PaneFileArchive {
        format,
        entries: Vec::new(),
        more: false,
    };
    let overhead = encode_with(
        id,
        archive_file.clone(),
        None,
        None,
        Details {
            archive: Some(empty),
            ..Details::default()
        },
    )?
    .len();
    let budget = ENTRY_JSON_BYTES.min(MAX_INITIAL_REQUEST_BYTES.saturating_sub(overhead + 2));
    if let Some(archive) = index(source, prefix, file.size, format, budget, listing.is_some()) {
        let reply = encode_with(
            id,
            archive_file,
            None,
            None,
            match listing {
                Some(_) => Details {
                    listing,
                    ..Details::default()
                },
                None => Details {
                    archive: Some(archive),
                    ..Details::default()
                },
            },
        )?;
        return Ok((reply, PaneFileKind::Archive));
    }
    file.kind = PaneFileKind::Other;
    // The reader walks the same index and would refuse it as well.
    file.format = None;
    let reply = encode_with(
        id,
        file,
        None,
        None,
        Details {
            head_b64: Some(head::encode(prefix)),
            ..Details::default()
        },
    )?;
    Ok((reply, PaneFileKind::Other))
}

fn index(
    reader: impl Read + Seek,
    prefix: &[u8],
    size: u64,
    format: Format,
    budget: usize,
    // Whether an archive that ends early is one all the same.
    cut: bool,
) -> Option<PaneFileArchive> {
    let source = Source {
        reader,
        prefix,
        size,
        left: READ_BYTES.checked_sub(prefix.len() as u64)?,
        position: 0,
    };
    let mut index = Index {
        entries: Vec::new(),
        budget,
    };
    let more = match match format {
        Format::Zip => zip::walk(source, &mut index),
        Format::Tar => tar::walk(source, &mut index),
        Format::TarGz => tar::Inflated::gzip(source, tar::INFLATED_BYTES)
            .and_then(|stream| tar::walk(stream, &mut index)),
        Format::Unknown => return None,
    } {
        Ok(more) => more,
        Err(Stop::Limit) => true,
        Err(Stop::Eof) if cut && !index.entries.is_empty() => true,
        Err(Stop::Invalid | Stop::Eof | Stop::Encrypted) => return None,
    };
    Some(PaneFileArchive {
        format,
        entries: index.entries,
        more,
    })
}

/// Why a walk ended before the archive did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    Invalid,
    Eof,
    Limit,
    /// The names are behind a password.
    Encrypted,
}

impl From<io::Error> for Stop {
    fn from(error: io::Error) -> Self {
        if is_limit(&error) {
            Self::Limit
        } else if error.kind() == io::ErrorKind::UnexpectedEof {
            Self::Eof
        } else {
            Self::Invalid
        }
    }
}

/// Whether a read was refused for its size. Some decoders wrap the error of
/// the file they read in one of their own.
fn is_limit(error: &(dyn std::error::Error + 'static)) -> bool {
    let wrapped = error.downcast_ref::<io::Error>();
    error.is::<ReadLimit>()
        || wrapped.is_some_and(|error| error.kind() == io::ErrorKind::OutOfMemory)
        || wrapped
            .and_then(|error| error.get_ref())
            .is_some_and(|error| is_limit(error))
        || error.source().is_some_and(is_limit)
}

#[derive(Debug)]
struct ReadLimit;

impl std::fmt::Display for ReadLimit {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.write_str("archive read limit")
    }
}

impl std::error::Error for ReadLimit {}

pub(crate) type Parsed<T> = Result<T, Stop>;

/// One entry as its archive writes it.
pub(crate) struct Entry<'a> {
    pub(crate) name: &'a str,
    /// The bytes the name was read from. They tell names apart whose text is
    /// the same, and divide into folders at the same places.
    pub(crate) stored: &'a [u8],
    /// The name separates its folders with backslashes.
    pub(crate) backslashes: bool,
    pub(crate) dir: bool,
    pub(crate) size: u64,
    pub(crate) packed: Option<u64>,
    pub(crate) modified_ms: Option<i128>,
}

/// Takes the entries a walk finds, in the archive's order.
pub(crate) trait Sink {
    /// How many bytes of a name are of use. A longer one may arrive cut.
    const NAME_BYTES: usize;

    /// The archive's own count of its entries, where it keeps one.
    fn total(&mut self, _count: u64) {}

    /// Whether the walk can end before it reads the next entry.
    fn full(&self) -> bool {
        false
    }

    /// Where a zip keeps the entry that comes next.
    fn place(&mut self, _place: zip::Place) {}

    /// Whether the entry was taken. The walk ends with one that was not.
    fn push(&mut self, entry: Entry<'_>) -> Parsed<bool>;

    /// Where to put the content of the entry just taken from a tar, which has
    /// this size there. No size says that it is stored in pieces, which are
    /// not put together.
    fn content(&mut self, _stored: Option<u64>) -> Option<&mut Vec<u8>> {
        None
    }
}

/// A file read within a limit.
pub(crate) struct Source<'a, R> {
    reader: R,
    prefix: &'a [u8],
    size: u64,
    left: u64,
    position: u64,
}

impl<R: Read + Seek> Source<'static, R> {
    pub(crate) fn new(reader: R, size: u64, limit: u64) -> Self {
        Self {
            reader,
            prefix: &[],
            size,
            left: limit,
            position: 0,
        }
    }
}

impl<R: Read + Seek> Source<'_, R> {
    pub(crate) fn size(&self) -> u64 {
        self.size
    }

    /// Where the next read starts that goes forward.
    pub(crate) fn seek_to(&mut self, at: u64) -> Parsed<()> {
        if at > self.size {
            return Err(Stop::Eof);
        }
        self.position = at;
        Ok(())
    }

    fn available(&self, at: u64) -> u64 {
        self.left
            .saturating_add((self.prefix.len() as u64).saturating_sub(at))
    }

    pub(crate) fn read_at(&mut self, at: u64, bytes: &mut [u8]) -> Parsed<()> {
        let end = at.checked_add(bytes.len() as u64).ok_or(Stop::Invalid)?;
        if end > self.size {
            return Err(Stop::Eof);
        }
        if bytes.len() as u64 > self.available(at) {
            return Err(Stop::Limit);
        }
        let mut copied = 0;
        if let Ok(start) = usize::try_from(at) {
            if let Some(cached) = self.prefix.get(start..) {
                copied = cached.len().min(bytes.len());
                bytes[..copied].copy_from_slice(&cached[..copied]);
            }
        }
        if copied < bytes.len() {
            self.reader.seek(SeekFrom::Start(at + copied as u64))?;
            self.left -= (bytes.len() - copied) as u64;
            self.reader.read_exact(&mut bytes[copied..])?;
        }
        self.position = end;
        Ok(())
    }
}

impl<R: Read + Seek> Read for Source<'_, R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let wanted = (self.size - self.position).min(output.len() as u64);
        let count = wanted.min(self.available(self.position)) as usize;
        if wanted != 0 && count == 0 {
            return Err(io::Error::other(ReadLimit));
        }
        self.read_at(self.position, &mut output[..count])
            .map_err(|stop| match stop {
                Stop::Invalid | Stop::Eof | Stop::Encrypted => {
                    io::Error::from(io::ErrorKind::UnexpectedEof)
                }
                Stop::Limit => io::Error::other(ReadLimit),
            })?;
        Ok(count)
    }
}

/// A number JSON readers keep whole.
pub(crate) fn exact(number: u64) -> Option<u64> {
    (number <= MAX_EXACT_INTEGER).then_some(number)
}

pub(crate) fn exact_time(ms: i128) -> Option<i64> {
    i64::try_from(ms)
        .ok()
        .filter(|ms| ms.unsigned_abs() <= MAX_EXACT_INTEGER)
}

struct Index {
    entries: Vec<PaneFileArchiveEntry>,
    budget: usize,
}

impl Sink for Index {
    const NAME_BYTES: usize = RAW_NAME_BYTES;

    fn full(&self) -> bool {
        self.entries.len() == ENTRY_COUNT
    }

    fn push(
        &mut self,
        Entry {
            name,
            dir,
            size,
            modified_ms,
            ..
        }: Entry<'_>,
    ) -> Parsed<bool> {
        if self.full() {
            return Ok(false);
        }
        let mut display = String::new();
        for ch in name.chars() {
            let ch = if ch.is_control()
                || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            {
                '\u{fffd}'
            } else {
                ch
            };
            if display.len() + ch.len_utf8() > NAME_BYTES {
                break;
            }
            display.push(ch);
        }
        let entry = PaneFileArchiveEntry {
            name: display,
            size: exact(size),
            modified_ms: modified_ms.and_then(exact_time),
            dir,
        };
        let bytes = serde_json::to_vec(&entry).map_err(|_| Stop::Invalid)?.len()
            + usize::from(!self.entries.is_empty());
        let Some(left) = self.budget.checked_sub(bytes) else {
            return Ok(false);
        };
        self.budget = left;
        self.entries.push(entry);
        Ok(true)
    }
}

#[cfg(test)]
mod tests;
