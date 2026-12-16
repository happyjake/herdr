use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::platform::named_file::{descriptor_facts, FileIdentity};

use super::audit::Audit;

const BUFFER: usize = 64 * 1024;
const LINE_LIMIT: usize = 16 * 1024 * 1024;
const CHECKPOINT_BYTES: usize = 64;

#[derive(Default)]
pub(super) struct Cursor {
    identity: Option<FileIdentity>,
    offset: u64,
    checkpoint: [u8; 32],
    skipping: bool,
}

impl Cursor {
    pub(super) fn is_new(&self) -> bool {
        self.identity.is_none()
    }
}

pub(super) struct Record {
    file: File,
    size: u64,
    identity: FileIdentity,
}

impl Record {
    pub(super) fn open(path: &Path, audit: &mut Audit) -> io::Result<Self> {
        let file = audit.open(path, false)?;
        let facts = descriptor_facts(&file)?;
        Ok(Self {
            file,
            size: facts.size,
            identity: facts.identity,
        })
    }

    pub(super) fn continues(&mut self, cursor: &Cursor, audit: &mut Audit) -> io::Result<bool> {
        Ok(cursor.identity == Some(self.identity)
            && self.size >= cursor.offset
            && (cursor.offset == 0 || self.checkpoint(cursor.offset, audit)? == cursor.checkpoint))
    }

    fn checkpoint(&mut self, offset: u64, audit: &mut Audit) -> io::Result<[u8; 32]> {
        let mut tail = [0; CHECKPOINT_BYTES];
        let length = offset.min(CHECKPOINT_BYTES as u64) as usize;
        self.file.seek(SeekFrom::Start(offset - length as u64))?;
        Counted::new(&mut self.file, audit).read_exact(&mut tail[..length])?;
        Ok(Sha256::digest(&tail[..length]).into())
    }

    pub(super) fn read(
        mut self,
        cursor: &mut Cursor,
        audit: &mut Audit,
        active: impl Fn() -> bool,
        mut line: impl FnMut(&[u8], &mut Audit),
    ) -> io::Result<()> {
        if cursor.offset == self.size {
            cursor.identity = Some(self.identity);
            return Ok(());
        }
        self.file.seek(SeekFrom::Start(cursor.offset))?;
        let mut offset = cursor.offset;
        let mut lines = Lines::new(
            Counted::new((&mut self.file).take(self.size - offset), audit),
            cursor.skipping,
        );
        let mut skipping = cursor.skipping;
        while active() {
            let before = lines.consumed;
            let next = lines.next(&active)?;
            let consumed = lines.consumed;
            match next {
                Line::Complete => {
                    if !lines.skipping {
                        line(&lines.line, lines.reader.get_mut().audit);
                    }
                    offset += consumed - before;
                    skipping = false;
                }
                Line::End => {
                    if lines.skipping {
                        offset += consumed - before;
                        skipping = true;
                    }
                    break;
                }
            }
        }
        if !active() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let checkpoint = if offset == cursor.offset {
            cursor.checkpoint
        } else {
            self.checkpoint(offset, audit)?
        };
        *cursor = Cursor {
            identity: Some(self.identity),
            offset,
            checkpoint,
            skipping,
        };
        Ok(())
    }
}

pub(super) struct Counted<'a, R> {
    inner: R,
    audit: &'a mut Audit,
    header: bool,
}

impl<'a, R> Counted<'a, R> {
    pub(super) fn new(inner: R, audit: &'a mut Audit) -> Self {
        Self {
            inner,
            audit,
            header: false,
        }
    }

    pub(super) fn header(inner: R, audit: &'a mut Audit) -> Self {
        Self {
            inner,
            audit,
            header: true,
        }
    }
}

impl<R: Read> Read for Counted<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buffer)?;
        if self.header {
            self.audit.read_header(n);
        } else {
            self.audit.read(n);
        }
        Ok(n)
    }
}

struct Lines<R> {
    reader: BufReader<R>,
    line: Vec<u8>,
    skipping: bool,
    consumed: u64,
    complete: bool,
}

#[derive(PartialEq, Eq)]
enum Line {
    Complete,
    End,
}

impl<R: Read> Lines<R> {
    fn new(reader: R, skipping: bool) -> Self {
        Self {
            reader: BufReader::with_capacity(BUFFER, reader),
            line: Vec::new(),
            skipping,
            consumed: 0,
            complete: false,
        }
    }

    fn next(&mut self, active: impl Fn() -> bool) -> io::Result<Line> {
        if self.complete {
            self.line.clear();
            self.skipping = false;
        }
        self.complete = false;
        loop {
            if !active() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let buffer = match self.reader.fill_buf() {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if buffer.is_empty() {
                return Ok(Line::End);
            }
            let newline = buffer.iter().position(|&byte| byte == b'\n');
            let payload = newline.unwrap_or(buffer.len());
            if !self.skipping {
                if self.line.len() + payload <= LINE_LIMIT {
                    self.line.extend_from_slice(&buffer[..payload]);
                } else {
                    self.skipping = true;
                    self.line.clear();
                }
            }
            let consumed = payload + usize::from(newline.is_some());
            self.consumed += consumed as u64;
            self.reader.consume(consumed);
            if newline.is_some() {
                self.complete = true;
                return Ok(Line::Complete);
            }
        }
    }
}
