//! One entry's bytes, taken out of an archive into memory.
//!
//! [`READERS`] names the containers whose entries open. Like the listings,
//! this runs only in the helper process.

use std::cell::Cell;
use std::io::{self, BufRead, BufReader, Cursor, Read as _};

use flate2::{Decompress, FlushDecompress, Status};
use serde::{Deserialize, Serialize};

use super::listing::{self, packed, within, INDEX_BYTES};
use super::Source;
use crate::api::named_files::archive::{self, tar, zip, Entry, Parsed, Sink, Stop};

/// How much is unpacked at a time. Nothing is sized by what an archive claims.
const PIECE_BYTES: usize = 64 * 1024;

/// An archive, and what is taken out of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Step {
    /// The word for the archive's container, as a listing gives it.
    pub(crate) container: String,
    /// The entry's path as [`listing::EntryPath::bytes`] gives it.
    pub(crate) path: Vec<u8>,
}

/// Why an entry's bytes are not handed over.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Unread {
    /// The entry holds more than may be read.
    TooLarge,
    Archive(Stop),
}

impl From<Stop> for Unread {
    fn from(stop: Stop) -> Self {
        Self::Archive(stop)
    }
}

impl From<io::Error> for Unread {
    fn from(error: io::Error) -> Self {
        Self::Archive(error.into())
    }
}

/// Reads the entry at a path, at most this many bytes of it.
type Reader = fn(Source, &[u8], u64) -> Result<Vec<u8>, Unread>;

/// Every container whose entries open.
const READERS: &[(&str, Reader)] = &[
    ("zip", |mut file, path, most| {
        let mut entry = Wanted::new(path, most);
        let index = archive::Source::new(&mut file.inner, file.size, INDEX_BYTES);
        zip::walk(index, &mut entry)?;
        entry.unzip(file)
    }),
    // Without an index the time limit is the only bound.
    ("tar", |file, path, most| {
        let file = archive::Source::new(file.inner, file.size, u64::MAX);
        untar(file, path, most, &Cell::new(false))
    }),
    ("tar.gz", |file, path, most| {
        let file = archive::Source::new(file.inner, file.size, u64::MAX);
        let stream = tar::Inflated::gzip(file, u64::MAX)?;
        untar(stream, path, most, &Cell::new(false))
    }),
    ("tar.zst", |file, path, most| {
        untar_packed(".zst", file, path, most)
    }),
    ("tar.xz", |file, path, most| {
        untar_packed(".xz", file, path, most)
    }),
    ("tar.bz2", |file, path, most| {
        untar_packed(".bz2", file, path, most)
    }),
    // A single file, the only entry. Its name is not in what is read here.
    ("gz", |file, _, most| unpack(".gz", file, most)),
    ("zst", |file, _, most| unpack(".zst", file, most)),
    ("xz", |file, _, most| unpack(".xz", file, most)),
    ("bz2", |file, _, most| unpack(".bz2", file, most)),
];

/// Follow the steps from the file on, each in what the one before it gave.
/// None of them may give more than `most` bytes.
pub(super) fn read(file: Source, steps: &[Step], most: u64) -> Result<Vec<u8>, Unread> {
    let (step, rest) = steps.split_first().ok_or(Stop::Invalid)?;
    let (_, reader) = READERS
        .iter()
        .find(|(container, _)| *container == step.container)
        .ok_or(Stop::Invalid)?;
    let bytes = reader(file, &step.path, most)?;
    if rest.is_empty() {
        return Ok(bytes);
    }
    read(Source::new(Cursor::new(bytes))?, rest, most)
}

/// Finds one entry in a walk. Of two at one path the later is the entry.
struct Wanted<'a> {
    path: &'a [u8],
    most: u64,
    /// Whether the entry the walk is at has the path.
    here: bool,
    /// Where a zip keeps the entry that comes next, and the wanted one.
    next: Option<zip::Place>,
    zipped: Option<zip::Place>,
    /// The size of a tar's entry in the archive, and what was read of it.
    stored: Option<u64>,
    bytes: Vec<u8>,
}

impl<'a> Wanted<'a> {
    fn new(path: &'a [u8], most: u64) -> Self {
        Self {
            path,
            most,
            here: false,
            next: None,
            zipped: None,
            stored: None,
            bytes: Vec::new(),
        }
    }

    fn unzip(self, mut file: Source) -> Result<Vec<u8>, Unread> {
        let place = self.zipped.ok_or(Stop::Invalid)?;
        if place.encrypted {
            return Err(Stop::Encrypted.into());
        }
        let mut packed = BufReader::new(zip::packed(&mut file.inner, &place)?);
        match place.method {
            0 if place.packed > self.most => Err(Unread::TooLarge),
            0 => {
                let mut bytes = Vec::new();
                packed.read_to_end(&mut bytes)?;
                Ok(bytes)
            }
            8 => inflate(packed, self.most),
            _ => Err(Stop::Invalid.into()),
        }
    }
}

impl Sink for Wanted<'_> {
    const NAME_BYTES: usize = listing::NAME_BYTES;

    fn push(&mut self, entry: Entry<'_>) -> Parsed<bool> {
        self.here = listing::entry_path(&entry)?.bytes() == self.path;
        if self.here {
            self.zipped = self.next;
        }
        Ok(true)
    }

    fn place(&mut self, place: zip::Place) {
        self.next = Some(place);
    }

    fn content(&mut self, stored: Option<u64>) -> Option<&mut Vec<u8>> {
        if !self.here {
            return None;
        }
        self.bytes.clear();
        self.stored = stored;
        (stored? <= self.most).then_some(&mut self.bytes)
    }
}

/// `short` says that the file ended, for a decoder that calls it damage.
fn untar(
    stream: impl tar::Stream,
    path: &[u8],
    most: u64,
    short: &Cell<bool>,
) -> Result<Vec<u8>, Unread> {
    let mut entry = Wanted::new(path, most);
    match packed::ended(tar::walk(stream, &mut entry), short) {
        // An archive that ends early still holds the entries before that.
        Ok(_) | Err(Stop::Eof) => {}
        Err(stop) => return Err(stop.into()),
    }
    match entry.stored {
        Some(stored) if stored > most => Err(Unread::TooLarge),
        Some(stored) if stored == entry.bytes.len() as u64 => Ok(entry.bytes),
        // Cut inside this entry, or stored in a way that is not read.
        _ => Err(Stop::Invalid.into()),
    }
}

fn untar_packed(ending: &str, file: Source, path: &[u8], most: u64) -> Result<Vec<u8>, Unread> {
    let (mut file, short) = (within(file, u64::MAX), Cell::new(false));
    let content = packed::whole(ending, &mut file, &short)?;
    let stream = tar::Inflated::new(content, u64::MAX);
    untar(stream, path, most, &short)
}

/// All of a single packed file. One that ends early is refused: nothing in a
/// read of its bytes could say that the rest is missing.
fn unpack(ending: &str, file: Source, most: u64) -> Result<Vec<u8>, Unread> {
    let budget = file.left;
    let (mut file, short) = (within(file, budget), Cell::new(false));
    let mut content = packed::whole(ending, &mut file, &short)?.take(most + 1);
    let mut bytes = Vec::new();
    content.read_to_end(&mut bytes)?;
    if bytes.len() as u64 > most {
        return Err(Unread::TooLarge);
    }
    Ok(bytes)
}

/// Everything a deflate stream holds. One that stops before its own end does
/// not read, which the decoders with a reader's interface do not tell.
fn inflate(mut packed: impl BufRead, most: u64) -> Result<Vec<u8>, Unread> {
    let mut stream = Decompress::new(false);
    let mut bytes = Vec::new();
    let mut piece = vec![0; PIECE_BYTES];
    loop {
        let input = packed.fill_buf()?;
        let (taken, given) = (stream.total_in(), stream.total_out());
        let status = stream
            .decompress(input, &mut piece, FlushDecompress::None)
            .map_err(|_| Stop::Invalid)?;
        let taken = (stream.total_in() - taken) as usize;
        let given = (stream.total_out() - given) as usize;
        packed.consume(taken);
        if (bytes.len() + given) as u64 > most {
            return Err(Unread::TooLarge);
        }
        bytes.extend_from_slice(&piece[..given]);
        if status == Status::StreamEnd {
            return Ok(bytes);
        }
        if taken == 0 && given == 0 {
            return Err(Stop::Invalid.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    fn packed(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::DeflateEncoder::new(Vec::new(), Default::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn a_deflate_stream_is_read_to_its_own_end() {
        let bytes: Vec<u8> = (0..200_000_u32)
            .map(|n| (n.wrapping_mul(n) >> 7) as u8)
            .collect();
        let whole = packed(&bytes);
        let size = bytes.len() as u64;
        assert_eq!(inflate(&whole[..], size).as_ref(), Ok(&bytes));
        assert_eq!(inflate(&whole[..], size - 1), Err(Unread::TooLarge));
        // The bytes before the cut are not passed off as the entry.
        for cut in [0, 1, whole.len() / 2, whole.len() - 1] {
            let read = inflate(&whole[..cut], size);
            assert_eq!(read, Err(Unread::Archive(Stop::Invalid)), "{cut}");
        }
        assert_eq!(inflate(&packed(b"")[..], 0), Ok(Vec::new()));
    }

    #[test]
    fn a_container_nobody_reads_is_refused() {
        let step = Step {
            container: "later".into(),
            path: b"a".to_vec(),
        };
        let file = || Source::new(Cursor::new(vec![0; 2048])).unwrap();
        for steps in [&[step][..], &[]] {
            assert_eq!(read(file(), steps, 10), Err(Unread::Archive(Stop::Invalid)));
        }
        // Every archive that is listed also opens, but for those listed by
        // name alone, whose files get no id.
        let names_only = listing::CONTAINERS
            .iter()
            .map(|container| container.name)
            .filter(|listed| READERS.iter().all(|(name, _)| name != listed));
        let names_only: Vec<_> = names_only.collect();
        assert_eq!(names_only, ["7z", "rar", "pkg", "deb", "dmg"]);
    }
}
