use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader, Cursor, Read};
use std::sync::{Arc, Mutex};

use crate::api::schema::{ChangeHunks, ChangeKind, ChangeOpenResult};

use super::super::checkout::{self, invalid, oid, Target};
use super::super::commits::ObjectStamp;
use super::super::git_lane::{path_from_git, Command, Git};
use super::super::past::header_names_only;
use super::super::repository::Repository;
use super::super::Answer;
use super::{version, Entry};

#[derive(Debug)]
pub(in crate::api::named_files::changes) struct Files {
    pub(super) parent: Option<String>,
    pub(super) rows: Vec<Row>,
    pub(super) visibility: Mutex<super::Visibility>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Row {
    pub(super) target: Target,
    pub(super) binary: bool,
    pub(super) old: Option<String>,
    pub(super) new: Option<String>,
    pub(super) old_mode: String,
    pub(super) new_mode: String,
}

pub(in crate::api::named_files::changes) fn read_files(
    git: &Git<'_>,
    repo: &Repository,
    commit: &str,
) -> io::Result<Answer> {
    let raw = match git.output(
        &repo.root,
        Command::CommitFiles,
        &[OsStr::new(commit), OsStr::new("--")],
        None,
    ) {
        Ok(Some(raw)) => raw,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Answer::CommitGone),
        Err(error) => return Err(error),
        Ok(None) => return Err(invalid()),
    };
    parse_files(&raw).map(|files| Answer::CommitFiles(Arc::new(files)))
}

fn parse_files(raw: &[u8]) -> io::Result<Files> {
    if raw.is_empty() {
        return Ok(Files {
            parent: None,
            rows: Vec::new(),
            visibility: Mutex::default(),
        });
    }
    let mut records = raw.split(|&byte| byte == 0);
    let parent = records
        .next()
        .ok_or_else(invalid)?
        .split(|&byte| byte == b' ')
        .next()
        .filter(|parent| !parent.is_empty())
        .map(oid)
        .transpose()?
        .map(str::to_owned);
    let mut rows: Vec<Row> = Vec::new();
    let mut by_path = HashMap::new();
    while let Some(record) = records.next().filter(|record| !record.is_empty()) {
        let record = record.strip_prefix(b"\n").unwrap_or(record);
        if let Some(meta) = record.strip_prefix(b":") {
            let mut fields = meta.split(|&byte| byte == b' ');
            let mut next = || fields.next().ok_or_else(invalid);
            let old_mode = next()?;
            let new_mode = next()?;
            let old = content_id(next()?)?;
            let new = content_id(next()?)?;
            let status = *next()?.first().ok_or_else(invalid)?;
            let mut path = || records.next().and_then(path_from_git).ok_or_else(invalid);
            let from = (status == b'R').then(&mut path).transpose()?;
            let path = path()?;
            let kind = if [old_mode, new_mode].contains(&b"160000".as_slice()) {
                ChangeKind::Submodule
            } else {
                match status {
                    b'A' => ChangeKind::New,
                    b'D' => ChangeKind::Deleted,
                    b'R' => ChangeKind::Renamed,
                    b'M' | b'T' => ChangeKind::Edited,
                    _ => return Err(invalid()),
                }
            };
            by_path.insert(path.clone(), rows.len());
            rows.push(Row {
                target: Target {
                    path,
                    from,
                    kind,
                    untracked: false,
                },
                binary: false,
                old,
                new,
                old_mode: String::from_utf8_lossy(old_mode).into_owned(),
                new_mode: String::from_utf8_lossy(new_mode).into_owned(),
            });
        } else {
            let mut fields = record.splitn(3, |&byte| byte == b'\t');
            let added = fields.next().ok_or_else(invalid)?;
            fields.next().ok_or_else(invalid)?;
            let path = fields.next().ok_or_else(invalid)?;
            let path = if path.is_empty() {
                records.next().ok_or_else(invalid)?;
                records.next().ok_or_else(invalid)?
            } else {
                path
            };
            let path = path_from_git(path).ok_or_else(invalid)?;
            let row = &mut rows[*by_path.get(&path).ok_or_else(invalid)?];
            row.binary = row.target.kind != ChangeKind::Submodule && added == b"-";
        }
    }
    Ok(Files {
        parent,
        rows,
        visibility: Mutex::default(),
    })
}

fn content_id(bytes: &[u8]) -> io::Result<Option<String>> {
    let oid = oid(bytes)?;
    Ok(oid.bytes().any(|byte| byte != b'0').then(|| oid.to_owned()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::api::named_files::changes) struct PatchQuery {
    pub(super) entry: Entry,
    pub(super) hunks: bool,
    pub(super) stamp: Option<ObjectStamp>,
}

pub(in crate::api::named_files::changes) enum Diff {
    Patch(ChangeOpenResult),
    Hunks(ChangeHunks),
}

pub(in crate::api::named_files::changes) fn read_patch(
    git: &Git<'_>,
    repo: &Repository,
    query: &PatchQuery,
) -> io::Result<Answer> {
    let entry = &query.entry;
    let row = &entry.row;
    let hash = checkout::committed_hash(
        &row.target,
        &row.old_mode,
        &row.new_mode,
        row.old.as_deref(),
        row.new.as_deref(),
    );
    let from_commit = entry.parent.clone();
    let to_commit = Some(entry.commit.clone());
    let version = row
        .new
        .as_ref()
        .map(|oid| version(&entry.commit, oid, &row.target.path));
    let whole = matches!(row.target.kind, ChangeKind::New | ChangeKind::Deleted);
    if query.stamp == query.entry.stamp
        && (row.binary || row.target.kind == ChangeKind::Submodule || query.hunks && whole)
    {
        return Ok(Answer::CommitFilePatch(Box::new(if query.hunks {
            Diff::Hunks(checkout::committed_hunks(
                io::empty(),
                &row.target,
                hash,
                row.binary,
                version,
                from_commit,
                to_commit,
            )?)
        } else {
            let submodule = row.target.kind == ChangeKind::Submodule;
            Diff::Patch(checkout::committed_patch(
                io::empty(),
                &row.target,
                hash,
                row.binary,
                row.old.as_deref().filter(|_| submodule).and_then(short),
                row.new.as_deref().filter(|_| submodule).and_then(short),
            )?)
        })));
    }

    let mut args = Vec::new();
    if row.target.from.is_none() {
        args.push(OsStr::new("--no-renames"));
    }
    args.extend([OsStr::new(&entry.commit), OsStr::new("--")]);
    args.extend(row.target.from.as_deref().map(|path| path.as_os_str()));
    args.push(row.target.path.as_os_str());
    let read = git.run(
        &repo.root,
        Command::CommitFilePatch { hunks: query.hunks },
        &args,
        None,
        |stdout| {
            let stream = ExactPatch::new(stdout, &row.target);
            if query.hunks {
                checkout::committed_hunks(
                    stream,
                    &row.target,
                    hash,
                    row.binary,
                    version,
                    from_commit,
                    to_commit,
                )
                .map(Diff::Hunks)
            } else {
                let is_submodule = row.target.kind == ChangeKind::Submodule;
                checkout::committed_patch(
                    stream,
                    &row.target,
                    hash,
                    row.binary,
                    is_submodule
                        .then(|| row.old.as_deref().and_then(short))
                        .flatten(),
                    is_submodule
                        .then(|| row.new.as_deref().and_then(short))
                        .flatten(),
                )
                .map(Diff::Patch)
            }
        },
    );
    match read {
        Ok(Some(diff)) => Ok(Answer::CommitFilePatch(Box::new(diff))),
        Ok(None) => Err(invalid()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Answer::CommitGone),
        Err(error) => Err(error),
    }
}

fn short(oid: &str) -> Option<String> {
    oid.get(..7).map(str::to_owned)
}

// A literal Git path can also match children when the path was a folder on
// the other side. Pass on only sections whose own headers name this file.
struct ExactPatch<'a, R> {
    input: BufReader<R>,
    target: &'a Target,
    piece: Cursor<Vec<u8>>,
    line_start: bool,
    header: bool,
    matching: bool,
}

impl<'a, R: Read> ExactPatch<'a, R> {
    fn new(input: R, target: &'a Target) -> Self {
        Self {
            input: BufReader::new(input),
            target,
            piece: Cursor::new(Vec::new()),
            line_start: true,
            header: false,
            matching: false,
        }
    }
}

impl<R: Read> Read for ExactPatch<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.matching && self.piece.position() < self.piece.get_ref().len() as u64 {
                return self.piece.read(buf);
            }
            self.piece.set_position(0);
            let piece = self.piece.get_mut();
            piece.clear();
            if Read::take(&mut self.input, 32 * 1024).read_until(b'\n', piece)? == 0 {
                return Ok(0);
            }
            if self.line_start {
                let allowed = |line: &[u8]| {
                    header_names_only(line, &self.target.path, self.target.from.as_deref())
                };
                if piece.starts_with(b"diff --git ") {
                    self.matching = allowed(piece);
                    self.header = true;
                } else if piece.starts_with(b"@@ ") {
                    self.header = false;
                } else if self.matching && self.header && !allowed(piece) {
                    return Err(invalid());
                }
            }
            self.line_start = piece.ends_with(b"\n");
        }
    }
}
