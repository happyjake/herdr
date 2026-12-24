//! What a read of a named file reads: the file on disk, or a copy in memory
//! of an entry when the id names one inside an archive.

use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::file_info::compressed::{self, Compressed};
use crate::file_info::entry::Step;
use crate::file_info::helper::Input;
use crate::file_info::listing;
use crate::file_info::recognize_disk_image;
use crate::platform::named_file::{self, Facts};

use super::copies::EntryCopy;
use super::entries::EntryKey;
use super::{text, Failure, SNIFF_BYTES};

/// Which bytes a file held at one time. What is kept about a content, or of
/// it, is kept under this.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Revision {
    /// The file on disk. For an entry that is the outermost archive.
    pub(super) disk: Facts,
    /// The way into the archive. Empty for the file itself.
    pub(super) steps: Vec<Step>,
}

pub(super) struct OpenedFile {
    pub(super) disk: OnDisk,
    /// The entry this is of the file on disk.
    pub(super) entry: Option<Arc<EntryKey>>,
    pub(super) content: Body,
    pub(super) size: u64,
    pub(super) modified_ms: i64,
}

/// The judged file, open. A version is always this file's.
#[derive(Debug)]
pub(super) struct OnDisk {
    pub(super) path: PathBuf,
    pub(super) file: Arc<File>,
    pub(super) facts: Facts,
}

pub(super) enum Body {
    File(Arc<File>),
    Entry(Cursor<EntryCopy>),
}

impl OpenedFile {
    pub(super) fn sniff_prefix(&mut self) -> Result<Vec<u8>, Failure> {
        let len = self.size.min(SNIFF_BYTES as u64) as usize;
        text::read_at(&mut self.content, 0, len).map_err(|_| Failure::Refused)
    }

    /// Whether this is a disk image. It reads the file's end, and that only
    /// for a name that ends as an image's, so a request asks once.
    pub(super) fn is_disk_image(&self, path: &Path, prefix: &[u8]) -> bool {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        recognize_disk_image(&name, prefix, self.size, |bytes, at| {
            self.content.read_exact_at(bytes, at)
        })
        .is_some()
    }

    /// The tar or single file this is packed around, by its name's ending and
    /// first bytes.
    pub(super) fn compressed(&self, path: &Path, prefix: &[u8]) -> Option<Compressed> {
        compressed::recognize(&path.file_name()?.to_string_lossy(), prefix, self.size)
    }

    /// What is known of the file in a compressed one without unpacking it. A
    /// gzip keeps the size in its last bytes, which this reads.
    pub(super) fn inside(&self, compressed: &Compressed, prefix: &[u8]) -> listing::Facts {
        let mut last = [0; 4];
        let at = self.size.checked_sub(last.len() as u64);
        match at {
            Some(at)
                if compressed.packing.single == "gz"
                    && self.content.read_exact_at(&mut last, at).is_ok() =>
            {
                compressed::gzip_facts(prefix, self.size, last)
            }
            _ => listing::Facts::default(),
        }
    }

    pub(super) fn revision(&self) -> Revision {
        Revision {
            disk: self.disk.facts,
            steps: self.entry.as_ref().map_or_else(Vec::new, |key| key.steps()),
        }
    }

    /// The content for a helper process.
    pub(super) fn input(&self) -> Result<Input, Failure> {
        Ok(match &self.content {
            Body::File(file) => Input::File(file.try_clone().map_err(|_| Failure::Refused)?),
            Body::Entry(copy) => Input::Bytes(Box::new(copy.get_ref().clone())),
        })
    }
}

#[cfg(test)]
thread_local! {
    /// The place and length of the reads this thread made at a place.
    pub(super) static READS: std::cell::RefCell<Vec<(u64, usize)>> = const {
        std::cell::RefCell::new(Vec::new())
    };
}

impl Body {
    pub(super) fn read_exact_at(&self, bytes: &mut [u8], offset: u64) -> io::Result<()> {
        #[cfg(test)]
        READS.with_borrow_mut(|reads| reads.push((offset, bytes.len())));
        match self {
            Self::File(file) => named_file::read_exact_at(file, bytes, offset),
            Self::Entry(copy) => {
                let copy = copy.get_ref().as_ref();
                let start = usize::try_from(offset).unwrap_or(usize::MAX);
                let from = copy
                    .get(start..)
                    .and_then(|rest| rest.get(..bytes.len()))
                    .ok_or(io::ErrorKind::UnexpectedEof)?;
                bytes.copy_from_slice(from);
                Ok(())
            }
        }
    }
}

impl Read for Body {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::File(file) => file.read(bytes),
            Self::Entry(copy) => copy.read(bytes),
        }
    }
}

impl Seek for Body {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        match self {
            Self::File(file) => file.seek(to),
            Self::Entry(copy) => copy.seek(to),
        }
    }
}
