//! Packages: zips of one ending that say what they are in an entry inside.

pub(super) mod apk;
mod binary_xml;
pub(super) mod ipa;
pub(super) mod jar;
mod signing;

use std::io::{self, Read, Seek, SeekFrom};

use super::listing::{self, EntryPath};
use super::{display, Format, Malformed, Source};
use crate::api::named_files::archive::{self, zip, Entry, Parsed, Sink, Stop};
use crate::api::schema::{FormatInfo, InfoPart, InfoRow};

/// The most one entry of a package may inflate to, for its info.
const MAX_CONTENT_BYTES: u64 = 8 * 1024 * 1024;
/// The largest index an open looks through for the entry that makes a package.
const MAX_INDEX_BYTES: u64 = 8 * 1024 * 1024;

pub(super) fn matches(head: &[u8]) -> bool {
    head.starts_with(b"PK\x03\x04")
}

/// Whether a file holds the entry that `format` reads its info from. True for
/// a format that is no package, and `None` when the archive's index does not
/// read. This looks at the index alone, so it may run outside the helper.
pub(crate) fn has_manifest(format: &Format, file: impl Read + Seek, size: u64) -> Option<bool> {
    let wanted: fn(&[u8]) -> bool = match format.name {
        "apk" => apk::is_manifest,
        "ipa" => |name: &[u8]| ipa::app_folder(name).is_some(),
        "jar" => jar::is_manifest,
        _ => return Some(true),
    };
    let mut source = archive::Source::new(file, size, MAX_INDEX_BYTES);
    zip::find(&mut source, wanted).ok()
}

/// The file as its zip reader takes it. Every byte counts against the run.
struct Reading<'a> {
    source: &'a mut Source,
    at: u64,
}

impl Read for Reading<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let left = self.source.size.saturating_sub(self.at);
        let len = left.min(output.len() as u64);
        let bytes = self
            .source
            .bytes(self.at, len)
            .map_err(|Malformed| io::ErrorKind::Other)?;
        output[..bytes.len()].copy_from_slice(&bytes);
        self.at += len;
        Ok(bytes.len())
    }
}

impl Seek for Reading<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        // The zip reader names every place from the start.
        let SeekFrom::Start(at) = to else {
            return Err(io::ErrorKind::Unsupported.into());
        };
        self.at = at;
        Ok(at)
    }
}

/// Read from the file as a zip. What passes a limit is too large.
fn zipped<T>(
    source: &mut Source,
    read: impl FnOnce(archive::Source<'static, Reading<'_>>) -> Parsed<T>,
) -> Result<T, Malformed> {
    let size = source.size;
    let reading = Reading { source, at: 0 };
    match read(archive::Source::new(reading, size, u64::MAX)) {
        Ok(value) => Ok(value),
        Err(Stop::Limit) => Err(too_large(source)),
        Err(Stop::Invalid | Stop::Eof) => Err(Malformed),
    }
}

/// The refusal of a package whose info would take too much reading.
fn too_large(source: &mut Source) -> Malformed {
    source.overdrawn = true;
    Malformed
}

/// A file in the package that has something to tell.
struct Found {
    path: EntryPath,
    place: zip::Place,
}

impl Found {
    fn new(entry: &Entry<'_>, place: zip::Place) -> Parsed<Self> {
        let path = listing::entry_path(entry)?;
        Ok(Self { path, place })
    }
}

/// Look at every file in the index and its place, in the index's order, and
/// give the index's own count of its entries.
fn walk(
    source: &mut Source,
    each: impl FnMut(&Entry<'_>, zip::Place) -> Parsed<()>,
) -> Result<u64, Malformed> {
    struct Files<F> {
        each: F,
        next: Option<zip::Place>,
        total: u64,
    }

    impl<F: FnMut(&Entry<'_>, zip::Place) -> Parsed<()>> Sink for Files<F> {
        const NAME_BYTES: usize = listing::NAME_BYTES;

        fn total(&mut self, count: u64) {
            self.total = count;
        }

        fn place(&mut self, place: zip::Place) {
            self.next = Some(place);
        }

        fn push(&mut self, entry: Entry<'_>) -> Parsed<bool> {
            if let Some(place) = self.next.take().filter(|_| !entry.dir) {
                (self.each)(&entry, place)?;
            }
            Ok(true)
        }
    }

    let mut files = Files {
        each,
        next: None,
        total: 0,
    };
    zipped(source, |zip| zip::walk(zip, &mut files))?;
    Ok(files.total)
}

/// The content of an entry, which the info then comes from.
fn content(source: &mut Source, entry: Found) -> Result<Vec<u8>, Malformed> {
    let Found { path, place } = entry;
    source.tells_of(path)?;
    zipped(source, |mut zip| {
        zip::content(&mut zip, place, MAX_CONTENT_BYTES)
    })
}

/// The row that leads to the archive's own listing.
fn contents(total: u64) -> InfoRow {
    InfoRow::new("Contents", counted(total, "entry", "entries")).to("@entries")
}

fn counted(count: u64, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

fn stated(value: Option<String>) -> String {
    value.unwrap_or_else(|| "not stated".into())
}

fn info(title: &str, rows: Vec<InfoRow>) -> FormatInfo {
    FormatInfo {
        format: String::new(),
        title: title.into(),
        parts: vec![InfoPart::Rows { title: None, rows }],
        pages: Default::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One entry of a zip a test makes.
    pub(super) struct File<'a> {
        pub(super) name: &'a str,
        pub(super) bytes: &'a [u8],
        /// The size the index states, where that is not the real one.
        pub(super) size: Option<u32>,
        pub(super) method: u16,
        pub(super) flags: u16,
    }

    pub(super) fn file<'a>(name: &'a str, bytes: &'a [u8]) -> File<'a> {
        File {
            name,
            bytes,
            size: None,
            method: 8,
            flags: 0,
        }
    }

    /// A zip with `between` right before its index.
    pub(super) fn zip_of(files: &[File], between: &[u8]) -> Vec<u8> {
        let (mut bytes, mut index) = (Vec::new(), Vec::new());
        for file in files {
            let mut packed = file.bytes.to_vec();
            if file.method == 8 {
                let mut encoder =
                    flate2::write::DeflateEncoder::new(Vec::new(), Default::default());
                io::Write::write_all(&mut encoder, file.bytes).unwrap();
                packed = encoder.finish().unwrap();
            }
            let mut shared = vec![20, 0];
            shared.extend(file.flags.to_le_bytes());
            shared.extend(file.method.to_le_bytes());
            shared.extend([0; 8]);
            shared.extend((packed.len() as u32).to_le_bytes());
            let size = file.size.unwrap_or(file.bytes.len() as u32);
            shared.extend(size.to_le_bytes());
            shared.extend((file.name.len() as u16).to_le_bytes());
            shared.extend([0, 0]);
            index.extend(b"PK\x01\x02\x14\x03");
            index.extend(&shared);
            index.extend([0; 10]);
            index.extend((bytes.len() as u32).to_le_bytes());
            index.extend(file.name.as_bytes());
            bytes.extend(b"PK\x03\x04");
            bytes.extend(shared);
            bytes.extend(file.name.as_bytes());
            bytes.extend(packed);
        }
        bytes.extend(between);
        let start = bytes.len() as u32;
        let count = (files.len() as u16).to_le_bytes();
        bytes.extend(&index);
        bytes.extend(b"PK\x05\x06\0\0\0\0");
        bytes.extend([count, count].concat());
        bytes.extend((index.len() as u32).to_le_bytes());
        bytes.extend(start.to_le_bytes());
        bytes.extend([0, 0]);
        bytes
    }

    pub(super) fn source(bytes: Vec<u8>) -> Source {
        Source::new(io::Cursor::new(bytes)).unwrap()
    }

    /// The rows of an info's first part, as `label: value`.
    pub(super) fn rows(info: &FormatInfo) -> Vec<String> {
        let InfoPart::Rows { rows, .. } = &info.parts[0] else {
            panic!("{info:?}");
        };
        rows.iter()
            .map(|row| format!("{}: {}", row.label, row.value))
            .collect()
    }

    fn content_of(file: File) -> (Result<usize, Malformed>, bool) {
        let mut source = source(zip_of(&[file], b""));
        let mut found = None;
        let total = walk(&mut source, |entry, place| {
            found = Some(Found::new(entry, place)?);
            Ok(())
        });
        assert_eq!(total, Ok(1));
        let len = content(&mut source, found.unwrap()).map(|bytes| bytes.len());
        (len, source.overdrawn)
    }

    #[test]
    fn an_entry_inflates_to_eight_mebibytes_and_not_beyond() {
        const MOST: usize = 8 * 1024 * 1024;
        let zeros = vec![0; MOST + 1];
        assert_eq!(content_of(file("a", &zeros[1..])), (Ok(MOST), false));
        assert_eq!(content_of(file("a", &zeros)), (Err(Malformed), true));
        // One that states a small size is stopped where it passes the limit.
        for method in [0, 8] {
            let lying = File {
                size: Some(10),
                method,
                ..file("a", &zeros)
            };
            assert_eq!(content_of(lying), (Err(Malformed), true), "{method}");
        }
    }

    #[test]
    fn an_entry_that_does_not_read_whole_is_malformed() {
        assert_eq!(content_of(file("a", b"words")), (Ok(5), false));
        for size in [4, 6] {
            let lying = File {
                size: Some(size),
                ..file("a", b"words")
            };
            assert_eq!(content_of(lying), (Err(Malformed), false), "{size}");
        }
        for (method, flags) in [(9, 0), (8, 1)] {
            let locked = File {
                method,
                flags,
                ..file("a", b"words")
            };
            assert_eq!(content_of(locked), (Err(Malformed), false), "{method}");
        }
    }

    #[test]
    fn an_info_comes_from_a_bounded_number_of_entries() {
        let mut source = source(Vec::new());
        let entry = EntryPath {
            text: "a".into(),
            stored: None,
            spelling: None,
        };
        for _ in 0..32 {
            assert_eq!(source.tells_of(entry.clone()), Ok(()));
        }
        assert!(!source.overdrawn);
        assert_eq!(source.tells_of(entry), Err(Malformed));
        assert!(source.overdrawn);
    }

    #[test]
    fn what_a_package_reads_counts_against_the_run() {
        let mut source = source(zip_of(&[file("a", b""), file("b", b"")], b""));
        // Room for the longest read, the whole file, and not for all of them.
        source.left = source.size + 100;
        assert_eq!(walk(&mut source, |_, _| Ok(())), Err(Malformed));
        assert!(source.overdrawn);
    }
}
