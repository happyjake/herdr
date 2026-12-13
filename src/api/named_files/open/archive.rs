mod tar;
mod zip;

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use crate::api::schema::{
    PaneFileArchive, PaneFileArchiveEntry, PaneFileArchiveFormat, PaneFileInfo, PaneFileKind,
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

pub(super) fn sniff(prefix: &[u8], path: &Path) -> Option<Format> {
    if prefix.starts_with(b"PK\x03\x04") || prefix.starts_with(b"PK\x05\x06") {
        Some(Format::Zip)
    } else if prefix.get(257..262) == Some(b"ustar") {
        Some(Format::Tar)
    } else if prefix.starts_with(b"\x1f\x8b")
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                let name = name.to_ascii_lowercase();
                name.ends_with(".tar.gz") || name.ends_with(".tgz")
            })
    {
        Some(Format::TarGz)
    } else {
        None
    }
}

pub(super) fn strong_signature(format: Format, prefix: &[u8]) -> bool {
    // A tar starts with the first entry name, which can resemble a media
    // signature. Conversely, media payloads can contain the tar magic.
    format != Format::Tar || tar::valid_header_prefix(prefix)
}

impl Format {
    fn media_type(self) -> &'static str {
        match self {
            Self::Zip => "application/zip",
            Self::Tar => "application/x-tar",
            Self::TarGz => "application/gzip",
            Self::Unknown => "application/octet-stream",
        }
    }
}

fn package(path: &Path) -> bool {
    path.extension().is_some_and(|ext| {
        ["docx", "xlsx", "pptx", "jar", "apk", "ipa", "epub"]
            .iter()
            .any(|suffix| ext.eq_ignore_ascii_case(suffix))
    })
}

pub(super) fn preview(
    id: &str,
    mut file: PaneFileInfo,
    source: File,
    prefix: &[u8],
    path: &Path,
    format: Format,
) -> Result<(String, PaneFileKind), Failure> {
    if format != Format::Zip || !package(path) {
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
        if let Some(archive) = index(source, prefix, file.size, format, budget) {
            let reply = encode_with(
                id,
                archive_file,
                None,
                None,
                Details {
                    archive: Some(archive),
                    ..Details::default()
                },
            )?;
            return Ok((reply, PaneFileKind::Archive));
        }
    }
    file.kind = PaneFileKind::Other;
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
        Format::TarGz => tar::walk(tar::Gzip::new(source), &mut index),
        Format::Unknown => return None,
    } {
        Ok(more) => more,
        Err(Stop::Limit) => true,
        Err(Stop::Invalid | Stop::Eof) => return None,
    };
    Some(PaneFileArchive {
        format,
        entries: index.entries,
        more,
    })
}

#[derive(Debug)]
enum Stop {
    Invalid,
    Eof,
    Limit,
}

impl From<io::Error> for Stop {
    fn from(error: io::Error) -> Self {
        if error.get_ref().is_some_and(|error| error.is::<ReadLimit>()) {
            Self::Limit
        } else if error.kind() == io::ErrorKind::UnexpectedEof {
            Self::Eof
        } else {
            Self::Invalid
        }
    }
}

#[derive(Debug)]
struct ReadLimit;

impl std::fmt::Display for ReadLimit {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.write_str("archive read limit")
    }
}

impl std::error::Error for ReadLimit {}

type Parsed<T> = Result<T, Stop>;

struct Source<'a, R> {
    reader: R,
    prefix: &'a [u8],
    size: u64,
    left: u64,
    position: u64,
}

impl<R: Read + Seek> Source<'_, R> {
    fn available(&self, at: u64) -> u64 {
        self.left + (self.prefix.len() as u64).saturating_sub(at)
    }

    fn read_at(&mut self, at: u64, bytes: &mut [u8]) -> Parsed<()> {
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
                Stop::Invalid | Stop::Eof => io::Error::from(io::ErrorKind::UnexpectedEof),
                Stop::Limit => io::Error::other(ReadLimit),
            })?;
        Ok(count)
    }
}

struct Index {
    entries: Vec<PaneFileArchiveEntry>,
    budget: usize,
}

impl Index {
    fn push(
        &mut self,
        name: &str,
        size: u64,
        modified_ms: Option<i128>,
        dir: bool,
    ) -> Parsed<bool> {
        if self.entries.len() == ENTRY_COUNT {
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
            size: (size <= MAX_EXACT_INTEGER).then_some(size),
            modified_ms: modified_ms
                .and_then(|ms| i64::try_from(ms).ok())
                .filter(|ms| ms.unsigned_abs() <= MAX_EXACT_INTEGER),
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
