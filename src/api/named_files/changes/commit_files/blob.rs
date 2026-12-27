use std::collections::VecDeque;
use std::io::{self, BufReader, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

#[path = "preview_jobs.rs"]
mod preview_jobs;
pub(super) use preview_jobs::PreviewKey;

use base64::{engine::general_purpose::STANDARD, Engine as _};

use crate::api::schema::{
    PaneFileChunkParams, PaneFileEdge, PaneFileInfo, PaneFileKind, PaneFileOpenParams,
    PaneFilePlace, ResponseResult,
};

use super::super::super::{open, policy::Policy, SharedNamedFiles};
use super::super::commits::ObjectStamp;
use super::super::git_lane::{Command, Git};
use super::super::named_commits::batch_header;
use super::super::{Answer, PrepareError};
use super::Entry;

const CACHE: usize = 16 * 1024 * 1024;
const PREVIEW_SIDE: usize = 1024 * 1024 + 8192;
const PREFIX: usize = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Slice {
    Preview(Option<PaneFilePlace>),
    Chunk(u64),
    Metadata,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::api::named_files::changes) struct BlobQuery {
    pub(super) oid: String,
    pub(super) commit: String,
    pub(super) root: PathBuf,
    pub(super) stamp: Option<ObjectStamp>,
    pub(super) slice: Slice,
}

pub(in crate::api::named_files::changes) struct Bytes {
    size: u64,
    start: u64,
    before_lines: u64,
    data: Vec<u8>,
    prefix: Vec<u8>,
    reservation: Option<Reservation>,
}

struct BlobData(Arc<Bytes>);

impl AsRef<[u8]> for BlobData {
    fn as_ref(&self) -> &[u8] {
        &self.0.data
    }
}

impl Bytes {
    pub(super) fn size(&self) -> u64 {
        self.size
    }

    fn whole(&self) -> bool {
        self.data.len() as u64 == self.size
    }

    fn cost(&self) -> usize {
        self.data.capacity() + self.prefix.capacity()
    }

    fn prefix(&self) -> &[u8] {
        if self.start == 0 {
            &self.data[..self.data.len().min(PREFIX)]
        } else {
            &self.prefix
        }
    }
}

#[derive(Default)]
pub(in crate::api::named_files::changes) struct BytesCache {
    kept: Mutex<Cache>,
    used: Arc<AtomicUsize>,
}

struct Reservation {
    used: Arc<AtomicUsize>,
    bytes: usize,
}

impl Reservation {
    fn shrink(&mut self, bytes: usize) {
        self.used.fetch_sub(self.bytes - bytes, Ordering::AcqRel);
        self.bytes = bytes;
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.used.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

#[derive(Default)]
struct Cache {
    files: VecDeque<Held>,
    previews: Vec<(PreviewKey, Arc<preview_jobs::Flight>)>,
}

enum Held {
    Blob(BlobQuery, Arc<Bytes>),
    Preview(PreviewKey, Arc<preview_jobs::Preview>),
}

impl BytesCache {
    fn reserve(&self, bytes: usize) -> Option<Reservation> {
        let mut cache = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            let allocated = self
                .used
                .fetch_update(Ordering::AcqRel, Ordering::Relaxed, |used| {
                    used.checked_add(bytes).filter(|&total| total <= CACHE)
                });
            if allocated.is_ok() {
                return Some(Reservation {
                    used: self.used.clone(),
                    bytes,
                });
            }
            cache.files.pop_front()?;
        }
    }

    pub(super) fn get(&self, query: &BlobQuery) -> Option<Arc<Bytes>> {
        let mut cache = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        let index = cache.files.iter().position(|entry| {
            matches!(entry, Held::Blob(held, bytes) if held.oid == query.oid
                && held.commit == query.commit
                && held.root == query.root
                && held.stamp == query.stamp
                && (query.slice == Slice::Metadata || held.slice == query.slice || bytes.whole()))
        })?;
        let entry = cache.files.remove(index)?;
        let Held::Blob(_, bytes) = &entry else {
            return None;
        };
        let bytes = bytes.clone();
        cache.files.push_back(entry);
        Some(bytes)
    }

    pub(in crate::api::named_files::changes) fn keep(&self, query: &BlobQuery, bytes: Arc<Bytes>) {
        let mut cache = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(index) = cache
            .files
            .iter()
            .position(|entry| matches!(entry, Held::Blob(held, _) if held == query))
        {
            cache.files.remove(index);
        }
        if cache.files.len() >= 2048 {
            cache.files.pop_front();
        }
        cache.files.push_back(Held::Blob(query.clone(), bytes));
    }
}

pub(in crate::api::named_files::changes) fn read_blob(
    git: &Git<'_>,
    query: &BlobQuery,
) -> io::Result<Answer> {
    let cache = git.commit_bytes();
    let bytes = git.batch(Command::CommitBlob, |mut input, output| {
        let mut read = BufReader::new(output);
        writeln!(input, "info {}", query.commit)?;
        let (kind, _) = match batch_header(&mut read, &query.commit) {
            // Git does not hold the commit. A missing blob, and a git that
            // cannot be started, fail with the same kind of error.
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((None, true)),
            header => header?,
        };
        if kind != "commit" {
            return Err(io::ErrorKind::InvalidData.into());
        }
        writeln!(input, "info {}", query.oid)?;
        let (kind, size) = batch_header(&mut read, &query.oid)?;
        if kind != "blob" {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let size = size as u64;
        if query.slice == Slice::Metadata {
            let metadata = Bytes {
                size,
                start: 0,
                before_lines: 0,
                data: Vec::new(),
                prefix: Vec::new(),
                reservation: None,
            };
            return Ok((Some(Arc::new(metadata)), false));
        }
        let requested = if size <= CACHE as u64 {
            size as usize
        } else {
            match query.slice {
                Slice::Chunk(_) => open::CHUNK_BYTES,
                Slice::Preview(_) => PREVIEW_SIDE * 6 + PREFIX * 2,
                Slice::Metadata => unreachable!(),
            }
        };
        let mut reservation = cache.reserve(requested).ok_or(io::ErrorKind::WouldBlock)?;
        writeln!(input, "contents {}", query.oid)?;
        drop(input);
        if batch_header(&mut read, &query.oid)? != (kind, size as usize) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut bytes = if size <= CACHE as u64 {
            let mut data = vec![0; size as usize];
            read.read_exact(&mut data)?;
            Bytes {
                size,
                start: 0,
                before_lines: 0,
                data,
                prefix: Vec::new(),
                reservation: None,
            }
        } else {
            region(&mut read, size, query.slice)?
        };
        let early = !bytes.whole();
        if !early {
            let mut separator = [0];
            read.read_exact(&mut separator)?;
            if separator != [b'\n'] {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        reservation.shrink(bytes.cost());
        bytes.reservation = Some(reservation);
        Ok((Some(Arc::new(bytes)), early))
    });
    match bytes {
        Ok(Some(Some(bytes))) => Ok(Answer::CommitBytes(bytes)),
        Ok(Some(None)) => Ok(Answer::CommitGone),
        Ok(None) => Err(io::ErrorKind::InvalidData.into()),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(Answer::Superseded),
        Err(error) => Err(error),
    }
}

fn region(mut read: impl Read, size: u64, slice: Slice) -> io::Result<Bytes> {
    let mut start = match slice {
        Slice::Chunk(offset) => offset.min(size),
        Slice::Preview(Some(PaneFilePlace::Edge(PaneFileEdge::End))) => {
            size.saturating_sub(PREVIEW_SIDE as u64)
        }
        Slice::Preview(Some(PaneFilePlace::FromByte { from_byte })) => {
            from_byte.min(size).saturating_sub(4)
        }
        Slice::Preview(Some(PaneFilePlace::BeforeByte { before_byte })) => {
            before_byte.min(size).saturating_sub(PREVIEW_SIDE as u64)
        }
        Slice::Preview(_) => 0,
        Slice::Metadata => unreachable!(),
    };
    if let Slice::Preview(Some(PaneFilePlace::Line { line })) = slice {
        return around_line(read, size, line.get());
    }
    let want = match slice {
        Slice::Chunk(_) => open::CHUNK_BYTES,
        Slice::Preview(_) => PREVIEW_SIDE * 2,
        Slice::Metadata => unreachable!(),
    };
    if !matches!(slice, Slice::Chunk(_)) && start < PREFIX as u64 {
        start = 0;
    }
    let mut prefix = Vec::new();
    let mut before_lines = 0;
    if start != 0 {
        if matches!(slice, Slice::Preview(_)) {
            prefix.resize(PREFIX, 0);
            read.read_exact(&mut prefix)?;
            before_lines += line_feeds(&prefix);
            before_lines += skip(&mut read, start - PREFIX as u64, true)?;
        } else {
            skip(&mut read, start, false)?;
        }
    }
    let mut data = vec![0; (size - start).min(want as u64) as usize];
    read.read_exact(&mut data)?;
    Ok(Bytes {
        size,
        start,
        before_lines,
        data,
        prefix,
        reservation: None,
    })
}

fn line_feeds(bytes: &[u8]) -> u64 {
    bytes.iter().filter(|&&b| b == b'\n').count() as u64
}

fn skip(input: &mut impl Read, count: u64, lines: bool) -> io::Result<u64> {
    let mut read = input.take(count);
    let mut buffer = [0; 32 * 1024];
    let mut found = 0;
    while read.limit() > 0 {
        let n = read.read(&mut buffer)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if lines {
            found += line_feeds(&buffer[..n]);
        }
    }
    Ok(found)
}

// Keep bounded context on each side of the requested line while reading
// the blob in one pass. A line past EOF displays the same tail as a disk file.
fn around_line(mut read: impl Read, size: u64, line: u64) -> io::Result<Bytes> {
    let mut prefix = vec![0; PREFIX];
    read.read_exact(&mut prefix)?;
    let mut before = VecDeque::from(prefix.clone());
    let mut before_lines = 0;
    let mut start = 0;
    let mut seen = 1 + line_feeds(&prefix);
    let mut after = Vec::new();
    let mut left = (size - PREFIX as u64).min(open::MAX_BYTES.saturating_sub(PREFIX as u64));
    let mut buffer = [0; 32 * 1024];
    while left > 0 {
        let len = buffer.len().min(left as usize);
        read.read_exact(&mut buffer[..len])?;
        for &byte in &buffer[..len] {
            if seen >= line {
                after.push(byte);
                if after.len() == PREVIEW_SIDE {
                    left = 0;
                    break;
                }
            } else {
                if before.len() >= PREVIEW_SIDE {
                    before_lines += u64::from(before.pop_front() == Some(b'\n'));
                    start += 1;
                }
                before.push_back(byte);
                seen += u64::from(byte == b'\n');
            }
            left -= 1;
        }
    }
    let mut data: Vec<_> = before.into();
    data.extend_from_slice(&after);
    Ok(Bytes {
        size,
        start,
        before_lines,
        data,
        prefix,
        reservation: None,
    })
}

pub(super) fn preview(
    id: String,
    shared: &SharedNamedFiles,
    policy: &Policy,
    entry: &Entry,
    params: &PaneFileOpenParams,
    version: String,
    bytes: Arc<Bytes>,
) -> Result<String, &'static str> {
    #[cfg(debug_assertions)]
    if let Some(log) = std::env::var_os("CHANGE_TEST_LOG")
        .filter(|_| std::env::var_os("HERDR_TEST_COMMIT_STALL_PREVIEW").is_some())
    {
        let log = PathBuf::from(log);
        if let Ok(mut count) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log.with_file_name("preview-renders"))
        {
            let _ = writeln!(count, "render");
        }
        let stall = log.with_file_name("stall-preview");
        while stall.exists() {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    let path = entry.root.join(&entry.row.target.path);
    let file = PaneFileInfo {
        prompt_picture: None,
        checkout: None,
        name: path
            .file_name()
            .ok_or("change_refused")?
            .to_string_lossy()
            .into_owned(),
        path: policy.display_path(&path),
        size: bytes.size,
        modified_ms: entry.at.saturating_mul(1000),
        version,
        kind: PaneFileKind::Other,
        media_type: "application/octet-stream".into(),
        exportable: bytes.size <= shared.access.max_bytes,
        format: None,
        info_first: false,
        model: None,
    };
    open::commit_preview(
        &id,
        &path,
        file,
        params,
        bytes.prefix(),
        bytes.start,
        bytes.before_lines,
        BlobData(bytes.clone()),
    )
}

pub(super) fn chunk(
    params: &PaneFileChunkParams,
    bytes: &Bytes,
    max_bytes: u64,
) -> Result<ResponseResult, PrepareError> {
    if bytes.size > max_bytes {
        return Err(PrepareError::Error("file_too_large"));
    }
    if params.offset > bytes.size
        || (params.offset != bytes.size && !params.offset.is_multiple_of(open::CHUNK_BYTES as u64))
    {
        return Err(PrepareError::Error("invalid_params"));
    }
    let start = params
        .offset
        .checked_sub(bytes.start)
        .and_then(|start| usize::try_from(start).ok())
        .ok_or(PrepareError::Pending)?;
    let len = (bytes.size - params.offset).min(open::CHUNK_BYTES as u64) as usize;
    let content = bytes
        .data
        .get(start..start + len)
        .ok_or(PrepareError::Pending)?;
    Ok(ResponseResult::PaneFileChunk {
        offset: params.offset,
        bytes_b64: STANDARD.encode(content),
        eof: params.offset + len as u64 == bytes.size,
    })
}
