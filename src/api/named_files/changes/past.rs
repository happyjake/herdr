//! A line's last change, a file's history, and what one commit did to one
//! file.
use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};
use std::time::Instant;

use crate::api::schema::{
    ChangeListReason, CommitChange, CommitChangeKind, CommitChangeResult, HistoryCommit,
    PaneCommitChange, PaneCommitChangeParams, PaneFileHistory, PaneFileHistoryParams,
    PaneLineChange, PaneLineChangeParams, ResponseResult,
};
use crate::api::ApiRequestSender;
use crate::platform::named_file;

use super::super::policy::Policy;
use super::super::{PaneFiles, SharedNamedFiles};
use super::checkout::{self, invalid, ms, required, Answer, Query, Work};
use super::commits::{checkout_facts, cut_subject, wait, Commit, CommitEntry, Given, NoFacts};
use super::git_lane::{path_from_git, Command, Git, GitFailure, FAILED_READ_KEPT};
use super::repository::Repository;
use super::search::{history::Head, read_record, resolve_file, ResolvedFile};
use super::{
    checkout_id, failure, lookup_pane, remaining, reply, Context, PrepareError, HOLD, RETRY_MS,
};

const HISTORY: usize = 50;
const UNLANDED_READ: &str = "1000";
const PATCH_LIMIT: usize = 1_048_576;
const CHUNK: usize = 32 * 1024;

// A line's last change.

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::api::named_files::changes) struct LineQuery {
    path: PathBuf,
    line: u64,
    version: String,
    head: Head,
    branch: Option<String>,
    tip: Head,
}

pub(in crate::api::named_files::changes) enum Blamed {
    /// The working file is not the version the request was made for.
    Changed,
    /// Git holds no commit for the line: the file is new, untracked,
    /// staged only, or the repository has no commit yet.
    Uncommitted,
    Commit {
        commit: Commit,
        line_then: u64,
        path_then: PathBuf,
        landed: bool,
    },
}

/// Blames one line of the working file, its version checked before and
/// after git runs, then asks whether the default branch holds the commit.
pub(super) fn line(
    work: &Work,
    git: &Git<'_>,
    policy: &Policy,
    query: &LineQuery,
) -> io::Result<Answer> {
    let root = &work.repo.root;
    let working = root.join(&query.path);
    let unchanged =
        || work.access.working_version(policy, &working).as_deref() == Some(&query.version);
    let changed = || Ok(Answer::Blamed(Box::new(Blamed::Changed)));
    if !unchanged() {
        return changed();
    }
    let range = format!("{0},{0}", query.line);
    let args = [
        OsStr::new("-L"),
        OsStr::new(&range),
        OsStr::new("--"),
        query.path.as_os_str(),
    ];
    let output = match git.output(root, Command::Blame, &args, None) {
        Ok(output) => Some(output.ok_or_else(invalid)?),
        // HEAD does not hold the file, or no commit at all. Any other failure
        // says nothing of it.
        Err(error) if GitFailure::is_missing(&error) || query.head == Head::Unborn => None,
        Err(error) => return Err(error),
    };
    if !unchanged() {
        return changed();
    }
    // Git read the HEAD of the moment, and the answer is kept for this one.
    if Head::read(&work.repo)? != query.head {
        return Ok(Answer::Superseded);
    }
    let Some(output) = output else {
        return Ok(Answer::Blamed(Box::new(Blamed::Uncommitted)));
    };
    let blame = parse_blame(&output)?;
    if blame.oid.bytes().all(|byte| byte == b'0') {
        return Ok(Answer::Blamed(Box::new(Blamed::Uncommitted)));
    }
    let landed = match (&query.branch, &query.tip) {
        (None, _) | (_, Head::Unborn) => false,
        (Some(_), Head::Object(tip)) if *tip == blame.oid => true,
        (Some(branch), tip) => {
            let revision = tip.revision(branch);
            let args = [OsStr::new(&blame.oid), OsStr::new(&revision)];
            git.output(root, Command::IsAncestor, &args, None)?
                .is_some()
        }
    };
    Ok(Answer::Blamed(Box::new(Blamed::Commit {
        commit: Commit {
            short: blame.oid[..7].to_owned(),
            oid: blame.oid,
            subject: blame.subject,
            at: blame.at,
        },
        line_then: blame.line_then,
        path_then: blame.path_then,
        landed,
    })))
}

#[derive(Debug, PartialEq, Eq)]
struct Blame {
    oid: String,
    line_then: u64,
    subject: String,
    at: i64,
    path_then: PathBuf,
}

/// Reads git's porcelain blame of one line.
fn parse_blame(output: &[u8]) -> io::Result<Blame> {
    let mut lines = output.split(|&byte| byte == b'\n');
    let header = lines.next().ok_or_else(invalid)?;
    let mut fields = header.split(|&byte| byte == b' ');
    let oid = checkout::oid(fields.next().ok_or_else(invalid)?)?.to_owned();
    let line_then = std::str::from_utf8(fields.next().ok_or_else(invalid)?)
        .ok()
        .and_then(|line| line.parse().ok())
        .ok_or_else(invalid)?;
    let mut subject = None;
    let mut at = None;
    let mut path_then = None;
    for line in lines {
        if line.starts_with(b"\t") {
            break;
        }
        if let Some(text) = line.strip_prefix(b"summary ") {
            subject = Some(cut_subject(&String::from_utf8_lossy(text)));
        } else if let Some(time) = line.strip_prefix(b"committer-time ") {
            at = std::str::from_utf8(time)
                .ok()
                .and_then(|time| time.parse().ok());
        } else if let Some(name) = line.strip_prefix(b"filename ") {
            path_then = path_from_git(&unquote(name)?);
        }
    }
    Ok(Blame {
        oid,
        line_then,
        subject: subject.unwrap_or_default(),
        at: at.unwrap_or_default(),
        path_then: path_then.ok_or_else(invalid)?,
    })
}

/// A path as git prints it, with C-style quotes taken off.
fn unquote(name: &[u8]) -> io::Result<Vec<u8>> {
    let Some(quoted) = name
        .strip_prefix(b"\"")
        .and_then(|name| name.strip_suffix(b"\""))
    else {
        return Ok(name.to_vec());
    };
    let mut path = Vec::with_capacity(quoted.len());
    let mut bytes = quoted.iter().copied();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            path.push(byte);
            continue;
        }
        let escaped = bytes.next().ok_or_else(invalid)?;
        path.push(match escaped {
            b'a' => 0x07,
            b'b' => 0x08,
            b't' => b'\t',
            b'n' => b'\n',
            b'v' => 0x0b,
            b'f' => 0x0c,
            b'r' => b'\r',
            b'0'..=b'3' => {
                let mut value = u32::from(escaped - b'0');
                for _ in 0..2 {
                    let digit = bytes
                        .next()
                        .filter(u8::is_ascii_digit)
                        .ok_or_else(invalid)?;
                    value = value * 8 + u32::from(digit - b'0');
                }
                u8::try_from(value).map_err(|_| invalid())?
            }
            other => other,
        });
    }
    Ok(path)
}

// A file's history.

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::api::named_files::changes) struct FileLogQuery {
    path: PathBuf,
    head: Head,
    branch: Option<String>,
    tip: Head,
}

pub(in crate::api::named_files::changes) struct FileLog {
    commits: Vec<(Commit, PathBuf, bool)>,
    more: bool,
    took_ms: u64,
}

/// Reads the file's commits from HEAD, following a rename, then which of
/// them the default branch does not hold: at most two data commands.
pub(super) fn file_log(
    git: &Git<'_>,
    repo: &Repository,
    query: &FileLogQuery,
) -> io::Result<Answer> {
    let start = Instant::now();
    let root = &repo.root;
    let path = query.path.as_os_str();
    let head = match &query.head {
        Head::Object(oid) => Some(oid.clone()),
        Head::Reftable { .. } => Some("HEAD".to_owned()),
        Head::Unborn => None,
    };
    let (mut commits, more) = match &head {
        Some(head) => {
            let count = (HISTORY + 1).to_string();
            let args = [
                OsStr::new("-n"),
                OsStr::new(&count),
                OsStr::new(head),
                OsStr::new("--"),
                path,
            ];
            parse_file_log(
                &required(git, root, Command::FileLog, &args, None)?,
                &query.path,
            )?
        }
        None => (Vec::new(), false),
    };
    if commits.is_empty() {
        // Not committed yet: tracked or not, the file has no history.
        return Ok(Answer::FileLog(Box::new(FileLog {
            commits: Vec::new(),
            more: false,
            took_ms: ms(start.elapsed()),
        })));
    }
    let more = more || commits.len() > HISTORY;
    commits.truncate(HISTORY);
    let unlanded: Option<HashSet<String>> = match (&query.branch, &query.tip, &head) {
        (None, ..) | (_, Head::Unborn, _) => None,
        (Some(_), Head::Object(tip), Some(head)) if tip == head => Some(HashSet::new()),
        (Some(branch), tip, Some(head)) => {
            let range = format!("{}..{head}", tip.revision(branch));
            let mut paths: Vec<&Path> = commits.iter().map(|(_, path)| path.as_path()).collect();
            paths.sort_unstable();
            paths.dedup();
            let mut args = vec![
                OsStr::new("-n"),
                OsStr::new(UNLANDED_READ),
                OsStr::new(&range),
                OsStr::new("--"),
            ];
            args.extend(paths.iter().map(|path| path.as_os_str()));
            let output = required(git, root, Command::Unlanded, &args, None)?;
            Some(
                output
                    .split(|&byte| byte == b'\n')
                    .filter(|line| !line.is_empty())
                    .map(|line| checkout::oid(line).map(str::to_owned))
                    .collect::<io::Result<_>>()?,
            )
        }
        (Some(_), _, None) => None,
    };
    Ok(Answer::FileLog(Box::new(FileLog {
        commits: commits
            .into_iter()
            .map(|(commit, path)| {
                let landed = unlanded
                    .as_ref()
                    .is_some_and(|unlanded| !unlanded.contains(&commit.oid));
                (commit, path, landed)
            })
            .collect(),
        more,
        took_ms: ms(start.elapsed()),
    })))
}

/// Reads `RS oid US short US time US subject NUL`, then `LF` and each of
/// the commit's records, `status NUL path NUL [path NUL]`, for each commit.
/// Parses the log's commits, newest first, with the path the file had in
/// each, and whether git listed more commits than the history holds.
///
/// The pathspec also matches what lay under the path when it was a folder:
/// of a commit's records, the file's is the one whose path (the new one of
/// a rename or a copy) is the path followed, and a commit with records but
/// none of the file's is another file's. Below a rename the old path is
/// followed. Git's follow walks on into the file a copy came from: the
/// commit that made the copy is the last one read.
fn parse_file_log(output: &[u8], today: &Path) -> io::Result<(Vec<(Commit, PathBuf)>, bool)> {
    let mut commits: Vec<(Commit, PathBuf)> = Vec::new();
    let mut followed = today.to_path_buf();
    let mut listed = 0_usize;
    let mut rest = output;
    while let Some(record) = rest.strip_prefix(b"\x1e") {
        listed += 1;
        let header_end = record
            .iter()
            .position(|&byte| byte == 0)
            .ok_or_else(invalid)?;
        let mut fields = record[..header_end].splitn(4, |&byte| byte == 0x1f);
        let mut next = || fields.next().ok_or_else(invalid);
        let oid = checkout::oid(next()?)?.to_owned();
        let short = String::from_utf8_lossy(next()?).into_owned();
        let at = std::str::from_utf8(next()?)
            .ok()
            .and_then(|at| at.parse().ok())
            .ok_or_else(invalid)?;
        let subject = cut_subject(&String::from_utf8_lossy(next()?));
        rest = &record[header_end + 1..];
        rest = rest.strip_prefix(b"\n").unwrap_or(rest);
        let mut recorded = false;
        // The file's record: its status and, for a rename or a copy, the
        // path it came from.
        let mut own: Option<(u8, Option<PathBuf>)> = None;
        while !rest.is_empty() && !rest.starts_with(b"\x1e") {
            recorded = true;
            let mut fields = rest.splitn(4, |&byte| byte == 0);
            let status = fields.next().ok_or_else(invalid)?;
            let first = fields.next().ok_or_else(invalid)?;
            let mut used = status.len() + first.len() + 2;
            let kind = *status.first().ok_or_else(invalid)?;
            let (then, from) = if matches!(kind, b'R' | b'C') {
                let second = fields.next().ok_or_else(invalid)?;
                used += second.len() + 1;
                (second, Some(first))
            } else {
                (first, None)
            };
            rest = rest.get(used..).ok_or_else(invalid)?;
            if own.is_none() && path_from_git(then).ok_or_else(invalid)? == followed {
                let from = from
                    .map(|from| path_from_git(from).ok_or_else(invalid))
                    .transpose()?;
                own = Some((kind, from));
            }
        }
        if recorded && own.is_none() {
            continue;
        }
        commits.push((
            Commit {
                oid,
                short,
                subject,
                at,
            },
            followed.clone(),
        ));
        match own {
            Some((b'C', _)) => return Ok((commits, false)),
            Some((_, Some(from))) => followed = from,
            _ => {}
        }
    }
    if !rest.is_empty() {
        return Err(invalid());
    }
    Ok((commits, listed > HISTORY))
}

// One file in one commit.

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::api::named_files::changes) struct CommitPatchQuery {
    oid: String,
    path: PathBuf,
    /// Read without following the path: the file as the commit made it,
    /// never renamed or copied from another file.
    alone: bool,
}

pub(in crate::api::named_files::changes) struct CommitPatch {
    kind: CommitChangeKind,
    path: PathBuf,
    from: Option<PathBuf>,
    patch: Option<String>,
    bytes: u64,
    truncated: bool,
    binary: bool,
}

/// Reads what the commit did to the path against its first parent, its raw
/// line and its patch in one command.
pub(super) fn commit_patch(
    git: &Git<'_>,
    repo: &Repository,
    query: &CommitPatchQuery,
) -> io::Result<Answer> {
    let args = [
        OsStr::new(&query.oid),
        OsStr::new("--"),
        query.path.as_os_str(),
    ];
    let show = |operation| {
        git.run_until(&repo.root, operation, &args, None, |stdout| {
            // A copy is not read on: git is stopped at once.
            read_show(stdout, &query.path).map(|shown| {
                let copy = matches!(shown, Shown::Copy);
                (shown, copy)
            })
        })
    };
    let first = if query.alone {
        Command::CommitPatchAlone
    } else {
        Command::CommitPatch
    };
    let shown = match show(first) {
        // Following the path drew a file the commit added as a copy of
        // another file: it is read again without following it.
        Ok(Some(Shown::Copy)) => show(Command::CommitPatchAlone),
        shown => shown,
    };
    match shown {
        Ok(Some(Shown::Patch(patch))) => Ok(Answer::CommitPatch(Box::new(patch))),
        Ok(Some(Shown::Copy)) => Err(io::Error::other("a copy without following")),
        Ok(Some(Shown::Untouched)) => Ok(Answer::CommitPatch(Box::new(CommitPatch {
            kind: CommitChangeKind::None,
            path: query.path.clone(),
            from: None,
            patch: None,
            bytes: 0,
            truncated: false,
            binary: false,
        }))),
        Ok(None) => Err(invalid()),
        Err(error) if GitFailure::is_missing(&error) => Ok(Answer::CommitGone),
        Err(error) => Err(error),
    }
}

enum Shown {
    Untouched,
    /// Git drew the file as a copy of another one.
    Copy,
    Patch(CommitPatch),
}

/// Reads what git showed for `then`, the path the file had in the commit.
fn read_show(stdout: impl Read, then: &Path) -> io::Result<Shown> {
    let mut input = BufReader::new(stdout);
    // A path that was a folder at the first parent matches its children
    // too: of all the raw records, the one whose path is the path then is
    // the file's, and so are its diff sections. Git writes one section per
    // record, two for a record whose file changed kind (a link, a regular
    // file, a submodule): the old kind's removal, then the new kind's
    // creation.
    let mut chosen = None;
    let mut rank = 0_usize;
    let mut meta = Vec::new();
    let mut first = Vec::new();
    let mut second = Vec::new();
    while read_record(&mut input, &mut meta)? && !meta.is_empty() {
        if !meta.starts_with(b":") {
            return Err(invalid());
        }
        let fields: Vec<&[u8]> = meta.split(|&byte| byte == b' ').collect();
        let [old_mode, new_mode, _, _, status] = fields[..] else {
            return Err(invalid());
        };
        if !read_record(&mut input, &mut first)? {
            return Err(invalid());
        }
        let paired = matches!(status.first(), Some(b'R' | b'C'));
        if paired && !read_record(&mut input, &mut second)? {
            return Err(invalid());
        }
        let path = path_from_git(if paired { &second } else { &first }).ok_or_else(invalid)?;
        let sections = if kind_changed(old_mode, new_mode)? {
            2
        } else {
            1
        };
        if chosen.is_none() && path == then {
            let submodule = old_mode == &b":160000"[..] || new_mode == &b"160000"[..];
            let (kind, from) = match status.first() {
                Some(b'C') => return Ok(Shown::Copy),
                Some(b'R') => (
                    CommitChangeKind::Renamed,
                    Some(path_from_git(&first).ok_or_else(invalid)?),
                ),
                Some(b'A') => (CommitChangeKind::New, None),
                Some(b'D') => (CommitChangeKind::Deleted, None),
                _ => (CommitChangeKind::Edited, None),
            };
            let kind = if submodule {
                CommitChangeKind::Submodule
            } else {
                kind
            };
            chosen = Some((rank..rank + sections, kind, path, from, submodule));
        }
        rank += sections;
    }
    let Some((wanted, kind, path, from, submodule)) = chosen else {
        return Ok(Shown::Untouched);
    };
    // The patch follows the empty record, each section starting with a
    // `diff --git` line. Only the chosen record's sections are kept.
    let mut prefix = Vec::new();
    let mut bytes = 0_u64;
    let mut piece = Vec::new();
    let mut line_start = true;
    let mut section: Option<usize> = None;
    loop {
        piece.clear();
        let size = io::Read::take(&mut input, CHUNK as u64).read_until(b'\n', &mut piece)?;
        if size == 0 {
            break;
        }
        if line_start && piece.starts_with(b"diff --git ") {
            section = Some(section.map_or(0, |section| section + 1));
        }
        line_start = piece.ends_with(b"\n");
        if !section.is_some_and(|section| wanted.contains(&section)) {
            continue;
        }
        bytes += size as u64;
        let retained = size.min(PATCH_LIMIT - prefix.len());
        prefix.extend_from_slice(&piece[..retained]);
    }
    let binary = prefix
        .split(|&byte| byte == b'\n')
        .any(|line| line.starts_with(b"Binary files "));
    let omitted = binary || submodule;
    let truncated = !omitted && bytes > prefix.len() as u64;
    if truncated {
        let end = prefix
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(0, |offset| offset + 1);
        prefix.truncate(end);
    }
    // Whatever git's status said, the patch's own header names the path
    // then and the name it was renamed from, nothing else.
    if !header_names_only(&prefix, &path, from.as_deref()) {
        return Err(foreign());
    }
    Ok(Shown::Patch(CommitPatch {
        kind,
        path,
        from,
        patch: (!omitted).then(|| String::from_utf8_lossy(&prefix).into_owned()),
        bytes: if omitted { 0 } else { bytes },
        truncated,
        binary,
    }))
}

/// Whether a raw record's two modes are of different kinds of file, which
/// git shows as two sections. A mode of zero is a side without the file.
fn kind_changed(old: &[u8], new: &[u8]) -> io::Result<bool> {
    const KIND: u32 = 0o170_000;
    let mode = |text: &[u8]| {
        std::str::from_utf8(text)
            .ok()
            .and_then(|text| u32::from_str_radix(text, 8).ok())
            .ok_or_else(invalid)
    };
    let (old, new) = (mode(old.strip_prefix(b":").unwrap_or(old))?, mode(new)?);
    Ok(old != 0 && new != 0 && old & KIND != new & KIND)
}

/// Whether a `diff --git` line's two names are `a/` and `path` or `from`,
/// then `b/` and `path`. A name is C-quoted or raw, and a raw one may hold
/// spaces: every space is tried as the one between the two names.
fn diff_line_names_only(names: &[u8], path: &Path, from: Option<&Path>) -> bool {
    let names_one = |name: &[u8], prefix: &[u8], from: Option<&Path>| {
        let Ok(name) = unquote(name) else {
            return false;
        };
        name.strip_prefix(prefix)
            .and_then(path_from_git)
            .is_some_and(|name| name == path || Some(name.as_path()) == from)
    };
    names
        .iter()
        .enumerate()
        .filter(|(_, &byte)| byte == b' ')
        .any(|(space, _)| {
            names_one(&names[..space], b"a/", from) && names_one(&names[space + 1..], b"b/", None)
        })
}

/// A show output that names a path other than the file's own: never
/// answered.
fn foreign() -> io::Error {
    io::Error::other("the patch names another path")
}

/// Whether every path the header of each of the patch's sections names
/// (`diff --git`, `--- a/`, `+++ b/`, `rename from`, `rename to`,
/// `copy from`, `copy to`) is `path` or `from`. A section starts at a
/// `diff --git` line and its header ends at its first hunk; no line of a
/// hunk starts with `diff`.
pub(super) fn header_names_only(patch: &[u8], path: &Path, from: Option<&Path>) -> bool {
    let mut header = true;
    for line in patch.split(|&byte| byte == b'\n') {
        if let Some(names) = line.strip_prefix(b"diff --git ") {
            if !diff_line_names_only(names, path, from) {
                return false;
            }
            header = true;
            continue;
        } else if line.starts_with(b"@@") {
            header = false;
        }
        if !header {
            continue;
        }
        let named = if let Some(rest) = line
            .strip_prefix(b"--- ")
            .or_else(|| line.strip_prefix(b"+++ "))
        {
            if rest == b"/dev/null" {
                continue;
            }
            let rest = rest.strip_suffix(b"\t").unwrap_or(rest);
            let Ok(name) = unquote(rest) else {
                return false;
            };
            match name
                .strip_prefix(b"a/")
                .or_else(|| name.strip_prefix(b"b/"))
            {
                Some(name) => name.to_vec(),
                None => return false,
            }
        } else if let Some(rest) = [
            &b"rename from "[..],
            b"rename to ",
            b"copy from ",
            b"copy to ",
        ]
        .iter()
        .find_map(|prefix| line.strip_prefix(*prefix))
        {
            let Ok(name) = unquote(rest) else {
                return false;
            };
            name
        } else {
            continue;
        };
        let Some(named) = path_from_git(&named) else {
            return false;
        };
        if named != path && Some(named.as_path()) != from {
            return false;
        }
    }
    true
}

// The requests.

fn no_line_checkout(id: String, reason: ChangeListReason) -> String {
    reply(
        id,
        ResponseResult::PaneLineChange(PaneLineChange::Unavailable {
            checkout: None,
            reason,
        }),
    )
}

fn pending_line(id: String, line: u64) -> String {
    reply(
        id,
        ResponseResult::PaneLineChange(PaneLineChange::Pending {
            line,
            pending: true,
            retry_ms: RETRY_MS,
        }),
    )
}

fn table_of(context: &Context) -> Result<Arc<PaneFiles>, PrepareError> {
    context
        .table
        .upgrade()
        .filter(|table| !table.is_retired())
        .ok_or(PrepareError::Error("pane_not_found"))
}

/// The tips a request's answer holds for: HEAD and the default branch's.
fn tips(repo: &Repository, branch: Option<&str>) -> io::Result<(Head, Head)> {
    let head = Head::read(repo)?;
    let tip = match branch {
        Some(branch) => Head::branch(repo, branch)?,
        None => Head::Unborn,
    };
    Ok((head, tip))
}

/// Counts the working file's lines up to `line`: true when it has one.
fn has_line(path: &Path, line: u64) -> io::Result<bool> {
    if line == 0 {
        return Ok(false);
    }
    let mut file = named_file::open_read(path)?;
    let mut chunk = vec![0; CHUNK];
    let mut complete = 0_u64;
    let mut last = None;
    loop {
        let size = file.read(&mut chunk)?;
        if size == 0 {
            break;
        }
        complete += chunk[..size].iter().filter(|&&byte| byte == b'\n').count() as u64;
        last = chunk[..size].last().copied();
        if complete >= line {
            return Ok(true);
        }
    }
    let unterminated = last.is_some_and(|byte| byte != b'\n');
    Ok(complete + u64::from(unterminated) >= line)
}

pub(in crate::api) fn handle_line_change(
    id: String,
    params: PaneLineChangeParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    let deadline = Instant::now() + HOLD;
    let listing = shared.current();
    if !listing.config.enabled {
        return failure(id, "named_files_off");
    }
    let line = params.line;
    let resolver = {
        let listing = listing.clone();
        let api_tx = api_tx.clone();
        let access = shared.access.clone();
        let id = id.clone();
        move || {
            let context = lookup_pane(id, params.pane_id, &api_tx)?;
            let listing = context.listing(&listing);
            let table = table_of(&context)?;
            let file = resolve_file(&context, &table, &params.file_id, &listing)?;
            let policy = listing.policy.get().ok_or(PrepareError::Pending)?;
            let working = file.repo.root.join(&file.path);
            let version = match file.link_facts {
                Some(facts) => access.version(facts).ok(),
                None => access.working_version(&policy.policy, &working),
            }
            .ok_or(PrepareError::Error("file_gone"))?;
            if version != params.version {
                return Err(PrepareError::Error("file_changed"));
            }
            if !has_line(&working, params.line).map_err(|_| PrepareError::Error("file_gone"))? {
                return Err(PrepareError::Error("invalid_params"));
            }
            Ok((listing, context, table, file, version))
        }
    };
    let Some(receiver) = shared.changes.resolve(resolver) else {
        return failure(id, "changes_busy");
    };
    let (listing, context, table, file, version) = match receiver.recv_timeout(remaining(deadline))
    {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(PrepareError::NoCheckout(reason))) => return no_line_checkout(id, reason),
        Ok(Err(PrepareError::RepositoryRefused)) => {
            return no_line_checkout(id, ChangeListReason::NoCheckout)
        }
        Ok(Err(PrepareError::Api(response))) => return response,
        Ok(Err(PrepareError::Error(code))) => return failure(id, code),
        Ok(Err(PrepareError::Pending)) | Err(_) => return pending_line(id, line),
    };
    let ResolvedFile { repo, path, .. } = file;
    let checkout = match checkout_facts(shared, &listing, &context, &repo, deadline) {
        Ok(checkout) => checkout,
        Err(NoFacts::Pending) => return pending_line(id, line),
        Err(NoFacts::GitFailed(_)) => return failure(id, "git_failed"),
        Err(NoFacts::RepositoryRefused) => {
            return no_line_checkout(id, ChangeListReason::NoCheckout)
        }
    };
    let Ok((head, tip)) = tips(&repo, checkout.default_branch.as_deref()) else {
        return failure(id, "git_failed");
    };
    let submission = shared.changes.submit(Work {
        checkout_id: checkout.id.clone(),
        repo: repo.clone(),
        query: Query::Line(Box::new(LineQuery {
            path: path.clone(),
            line,
            version,
            head,
            branch: checkout.default_branch,
            tip,
        })),
        listing: listing.clone(),
        owner: context.table.clone(),
        access: shared.access.clone(),
    });
    let Some((ready, _)) = wait(submission, deadline) else {
        return pending_line(id, line);
    };
    if table.is_retired() {
        return failure(id, "pane_not_found");
    }
    let current = shared.current();
    if !current.config.enabled {
        return failure(id, "named_files_off");
    }
    // A reload while git ran: the client asks again under the new rules.
    if !listing.current_under(&current) {
        return pending_line(id, line);
    }
    let blamed = match ready.answer.as_ref() {
        Answer::Blamed(blamed) => blamed,
        Answer::GitFailed(_) => return failure(id, "git_failed"),
        Answer::RepositoryRefused => return no_line_checkout(id, ChangeListReason::NoCheckout),
        _ => return pending_line(id, line),
    };
    let result = match blamed.as_ref() {
        Blamed::Changed => return failure(id, "file_changed"),
        Blamed::Uncommitted => PaneLineChange::Uncommitted {
            line,
            uncommitted: true,
        },
        Blamed::Commit {
            commit,
            line_then,
            path_then,
            landed,
        } => {
            let mut commits = table.commits.lock().unwrap_or_else(PoisonError::into_inner);
            let given = Given {
                commit,
                path_then: Some((&path, path_then)),
            };
            let given = commits.give(&repo, &[given], false);
            let Some((commit_id, (short, subject, at))) = given
                .into_iter()
                .next()
                .and_then(|id| Some((id.clone(), commits.display(&id)?)))
            else {
                return pending_line(id, line);
            };
            PaneLineChange::Ready {
                line,
                commit: HistoryCommit {
                    id: commit_id,
                    short,
                    subject,
                    at,
                    landed: *landed,
                },
                line_then: *line_then,
            }
        }
    };
    reply(id, ResponseResult::PaneLineChange(result))
}

fn no_history(id: String, reason: ChangeListReason) -> String {
    reply(
        id,
        ResponseResult::PaneFileHistory(PaneFileHistory::Unavailable {
            checkout: None,
            commits: Vec::new(),
            more: false,
            partial: false,
            age_ms: 0,
            took_ms: 0,
            reason,
        }),
    )
}

fn pending_history(id: String) -> String {
    reply(
        id,
        ResponseResult::PaneFileHistory(PaneFileHistory::Listed {
            commits: None,
            more: None,
            partial: true,
            age_ms: 0,
            took_ms: 0,
            retry_ms: Some(RETRY_MS),
        }),
    )
}

pub(in crate::api) fn handle_file_history(
    id: String,
    params: PaneFileHistoryParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    let deadline = Instant::now() + HOLD;
    let listing = shared.current();
    if !listing.config.enabled {
        return failure(id, "named_files_off");
    }
    let resolver = {
        let listing = listing.clone();
        let api_tx = api_tx.clone();
        let id = id.clone();
        move || {
            let context = lookup_pane(id, params.pane_id, &api_tx)?;
            let listing = context.listing(&listing);
            let table = table_of(&context)?;
            let file = resolve_file(&context, &table, &params.file_id, &listing)?;
            Ok((listing, context, table, file))
        }
    };
    let Some(receiver) = shared.changes.resolve(resolver) else {
        return failure(id, "changes_busy");
    };
    let (listing, context, table, file) = match receiver.recv_timeout(remaining(deadline)) {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(PrepareError::NoCheckout(reason))) => return no_history(id, reason),
        Ok(Err(PrepareError::RepositoryRefused)) => {
            return no_history(id, ChangeListReason::NoCheckout)
        }
        Ok(Err(PrepareError::Api(response))) => return response,
        Ok(Err(PrepareError::Error(code))) => return failure(id, code),
        Ok(Err(PrepareError::Pending)) | Err(_) => return pending_history(id),
    };
    let ResolvedFile { repo, path, .. } = file;
    let checkout = match checkout_facts(shared, &listing, &context, &repo, deadline) {
        Ok(checkout) => checkout,
        Err(NoFacts::Pending) => return pending_history(id),
        Err(NoFacts::GitFailed(_)) => return failure(id, "git_failed"),
        Err(NoFacts::RepositoryRefused) => return no_history(id, ChangeListReason::NoCheckout),
    };
    let Ok((head, tip)) = tips(&repo, checkout.default_branch.as_deref()) else {
        return failure(id, "git_failed");
    };
    let submission = shared.changes.submit(Work {
        checkout_id: checkout.id.clone(),
        repo: repo.clone(),
        query: Query::FileLog(Box::new(FileLogQuery {
            path: path.clone(),
            head,
            branch: checkout.default_branch,
            tip,
        })),
        listing: listing.clone(),
        owner: context.table.clone(),
        access: shared.access.clone(),
    });
    let Some((ready, cached)) = wait(submission, deadline) else {
        return pending_history(id);
    };
    if table.is_retired() {
        return failure(id, "pane_not_found");
    }
    let current = shared.current();
    if !current.config.enabled {
        return failure(id, "named_files_off");
    }
    if !listing.current_under(&current) {
        return pending_history(id);
    }
    let log = match ready.answer.as_ref() {
        Answer::FileLog(log) => log,
        Answer::GitFailed(_) => return failure(id, "git_failed"),
        Answer::RepositoryRefused => return no_history(id, ChangeListReason::NoCheckout),
        _ => return pending_history(id),
    };
    let Some(policy) = listing.policy.get() else {
        return pending_history(id);
    };
    // The history ends where the file came from a name the rule refuses:
    // that commit and every older one are left out, judged at this request.
    let allowed = log
        .commits
        .iter()
        .take_while(|(_, then, _)| {
            checkout::allowed_in_commit(&policy.policy, &repo.root.join(then))
        })
        .count();
    let rows = &log.commits[..allowed];
    let more = log.more && allowed == log.commits.len();
    let given: Vec<_> = rows
        .iter()
        .map(|(commit, then, _)| Given {
            commit,
            path_then: Some((path.as_path(), then.as_path())),
        })
        .collect();
    let ids = table
        .commits
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .give(&repo, &given, true);
    let commits = rows
        .iter()
        .zip(ids)
        .map(|((commit, _, landed), id)| HistoryCommit {
            id,
            short: commit.short.clone(),
            subject: commit.subject.clone(),
            at: commit.at,
            landed: *landed,
        })
        .collect();
    reply(
        id,
        ResponseResult::PaneFileHistory(PaneFileHistory::Listed {
            commits: Some(commits),
            more: Some(more),
            partial: false,
            age_ms: if cached {
                ms(ready.finished.elapsed())
            } else {
                0
            },
            took_ms: log.took_ms,
            retry_ms: None,
        }),
    )
}

fn pending_commit(id: String, commit: String) -> String {
    reply(
        id,
        ResponseResult::PaneCommitChange(PaneCommitChange {
            id: commit,
            result: CommitChangeResult::Pending {
                pending: true,
                retry_ms: RETRY_MS,
            },
        }),
    )
}

fn commit_change(id: String, commit: String, change: CommitChange) -> String {
    reply(
        id,
        ResponseResult::PaneCommitChange(PaneCommitChange {
            id: commit,
            result: CommitChangeResult::Ready(Box::new(change)),
        }),
    )
}

fn untouched(path: &Path) -> CommitChange {
    CommitChange {
        path: path.to_string_lossy().into_owned(),
        kind: CommitChangeKind::None,
        from: None,
        patch: None,
        bytes: 0,
        truncated: false,
        binary: false,
    }
}

pub(in crate::api) fn handle_commit_change(
    id: String,
    params: PaneCommitChangeParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    let deadline = Instant::now() + HOLD;
    let listing = shared.current();
    if !listing.config.enabled {
        return failure(id, "named_files_off");
    }
    let commit = params.id.clone();
    let resolver = {
        let listing = listing.clone();
        let api_tx = api_tx.clone();
        let id = id.clone();
        move || {
            let context = lookup_pane(id, params.pane_id, &api_tx)?;
            let listing = context.listing(&listing);
            let table = table_of(&context)?;
            // The commit id is settled first, through the reach judgment.
            let entry: CommitEntry = table
                .commits
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .lookup(&params.id)
                .ok_or(PrepareError::Error("commit_unknown"))?;
            let policy = listing.policy.get().ok_or(PrepareError::Pending)?;
            let commit_repo =
                super::named_commits::reached_commit(&table, &context, &entry, &policy.policy)
                    .ok_or(PrepareError::Error("commit_unknown"))?;
            if super::commit_files::is_commit_file(&params.file_id) {
                let held = table
                    .commit_files
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .contains(&params.file_id);
                return Err(PrepareError::Error(if held {
                    "invalid_params"
                } else {
                    "change_unknown"
                }));
            }
            let file =
                resolve_file(&context, &table, &params.file_id, &listing).map_err(|error| {
                    match error {
                        PrepareError::NoCheckout(_) | PrepareError::RepositoryRefused => {
                            PrepareError::Error("file_unknown")
                        }
                        error => error,
                    }
                })?;
            let path_then = table
                .commits
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .path_then(&params.id, &file.repo.root, &file.path)
                .unwrap_or_else(|| file.path.clone());
            // The path then and today's path are judged at this request.
            let root = &file.repo.root;
            if !checkout::allowed_in_commit(&policy.policy, &root.join(&path_then))
                || !checkout::allowed(&policy.policy, &root.join(&file.path), false)
            {
                return Err(PrepareError::Error("file_refused"));
            }
            Ok((listing, context, table, entry, commit_repo, file, path_then))
        }
    };
    let Some(receiver) = shared.changes.resolve(resolver) else {
        return failure(id, "changes_busy");
    };
    let (listing, context, table, entry, repo, file, path_then) =
        match receiver.recv_timeout(remaining(deadline)) {
            Ok(Ok(prepared)) => prepared,
            Ok(Err(PrepareError::Api(response))) => return response,
            Ok(Err(PrepareError::Error(code))) => return failure(id, code),
            Ok(Err(_)) | Err(_) => return pending_commit(id, commit),
        };
    if file.repo.common_dir != repo.common_dir {
        // A file of another repository: the commit did not touch it.
        return commit_change(id, commit, untouched(&path_then));
    }
    // A file renamed from a name the rule refuses is read again as the
    // commit made it: without following, new, with its own lines.
    let mut alone = false;
    let ready = loop {
        let work = Work {
            checkout_id: checkout_id(&repo.root),
            repo: repo.clone(),
            query: Query::CommitPatch(Box::new(CommitPatchQuery {
                oid: entry.oid.clone(),
                path: path_then.clone(),
                alone,
            })),
            listing: listing.clone(),
            owner: context.table.clone(),
            access: shared.access.clone(),
        };
        let submission = shared.changes.submit(work.clone()).and_then(|submission| {
            let old_failure = submission.kept.as_ref().is_some_and(|ready| {
                matches!(
                    ready.answer.as_ref(),
                    Answer::CommitGone | Answer::GitFailed(_)
                ) && ready.finished.elapsed() >= FAILED_READ_KEPT
            });
            if old_failure {
                shared.changes.submit_uncached(work)
            } else {
                Some(submission)
            }
        });
        let Some((ready, _)) = wait(submission, deadline) else {
            return pending_commit(id, commit);
        };
        if table.is_retired() {
            return failure(id, "pane_not_found");
        }
        let current = shared.current();
        if !current.config.enabled {
            return failure(id, "named_files_off");
        }
        if !listing.current_under(&current) {
            return pending_commit(id, commit);
        }
        let from = match ready.answer.as_ref() {
            Answer::CommitPatch(patch) => patch.from.as_deref(),
            Answer::CommitGone | Answer::RepositoryRefused => return failure(id, "commit_gone"),
            Answer::GitFailed(_) => return failure(id, "git_failed"),
            _ => return pending_commit(id, commit),
        };
        // The name the file came from is judged at this request too.
        if let Some(from) = from {
            let Some(policy) = listing.policy.get() else {
                return pending_commit(id, commit);
            };
            if !checkout::allowed_in_commit(&policy.policy, &file.repo.root.join(from)) {
                if alone {
                    return failure(id, "file_refused");
                }
                alone = true;
                continue;
            }
        }
        break ready;
    };
    let Answer::CommitPatch(patch) = ready.answer.as_ref() else {
        return pending_commit(id, commit);
    };
    commit_change(
        id,
        commit,
        CommitChange {
            path: patch.path.to_string_lossy().into_owned(),
            kind: patch.kind,
            from: patch
                .from
                .as_ref()
                .map(|from| from.to_string_lossy().into_owned()),
            patch: patch.patch.clone(),
            bytes: patch.bytes,
            truncated: patch.truncated,
            binary: patch.binary,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_porcelain_blame_of_one_line_parses() {
        let oid = "a".repeat(40);
        let output = format!(
            "{oid} 2 4 1\nauthor A\ncommitter-time 17\nsummary edit beta\nprevious {oid} old.txt\n\
             filename \"sp\\303\\251cial\\tname\"\n\tBETA\n"
        );
        let blame = parse_blame(output.as_bytes()).unwrap();
        assert_eq!(blame.line_then, 2);
        assert_eq!(blame.subject, "edit beta");
        assert_eq!(blame.at, 17);
        assert_eq!(blame.path_then, PathBuf::from("spécial\tname"));
        assert!(parse_blame(b"zz 1 1 1\n").is_err());
    }

    #[test]
    fn a_file_log_follows_its_names() {
        let one = "1".repeat(40);
        let two = "2".repeat(40);
        let three = "3".repeat(40);
        let output = format!(
            "\x1e{one}\x1f1111111\x1f30\x1fthree\0\nM\0tale.txt\0\
             \x1e{two}\x1f2222222\x1f20\x1ftwo\0\nR070\0story.txt\0tale.txt\0\
             \x1e{three}\x1f3333333\x1f10\x1fone\0\nA\0story.txt\0"
        );
        let commits = parse_file_log(output.as_bytes(), Path::new("tale.txt"))
            .unwrap()
            .0;
        let paths: Vec<_> = commits.iter().map(|(_, path)| path.clone()).collect();
        assert_eq!(
            paths,
            [
                PathBuf::from("tale.txt"),
                PathBuf::from("tale.txt"),
                PathBuf::from("story.txt")
            ]
        );
        assert_eq!(commits[1].0.subject, "two");
        assert!(parse_file_log(b"\x1ezz\x1f1\x1f1\x1fs\0", Path::new("a")).is_err());
        // A copy is the last commit: what git lists after it is another
        // file's history.
        let copied = format!(
            "\x1e{one}\x1f1111111\x1f30\x1fcopy\0\nC090\0conf/.env\0sample.conf\0\
             \x1e{two}\x1f2222222\x1f20\x1fsecret\0\nA\0conf/.env\0"
        );
        let commits = parse_file_log(copied.as_bytes(), Path::new("sample.conf"))
            .unwrap()
            .0;
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].1, PathBuf::from("sample.conf"));
    }

    fn log_paths(output: &str, today: &str) -> Vec<(String, PathBuf)> {
        parse_file_log(output.as_bytes(), Path::new(today))
            .unwrap()
            .0
            .into_iter()
            .map(|(commit, path)| (commit.subject, path))
            .collect()
    }

    #[test]
    fn a_file_log_reads_every_record_of_a_commit_and_lists_only_the_files() {
        let one = "1".repeat(40);
        let two = "2".repeat(40);
        let three = "3".repeat(40);
        // A file where a folder stood: the commit that made it also deleted
        // the folder's children, and the folder's own commits are not the
        // file's.
        let output = format!(
            "\x1e{one}\x1f1111111\x1f30\x1ffile\0\nD\0gap/.env\0A\0gap\0D\0gap/one\0\
             \x1e{two}\x1f2222222\x1f20\x1fedit a child\0\nM\0gap/.env\0\
             \x1e{three}\x1f3333333\x1f10\x1ffolder\0\nA\0gap/.env\0A\0gap/one\0"
        );
        assert_eq!(
            log_paths(&output, "gap"),
            [("file".to_owned(), PathBuf::from("gap"))]
        );
    }

    #[test]
    fn a_commit_without_a_record_below_a_rename_takes_the_old_name() {
        let one = "1".repeat(40);
        let two = "2".repeat(40);
        let three = "3".repeat(40);
        let four = "4".repeat(40);
        let output = format!(
            "\x1e{one}\x1f1111111\x1f40\x1fedit\0\nM\0tale.txt\0\
             \x1e{two}\x1f2222222\x1f30\x1frename\0\nR090\0story.txt\0tale.txt\0\
             \x1e{three}\x1f3333333\x1f20\x1fmerge\0\
             \x1e{four}\x1f4444444\x1f10\x1fcreate\0\nA\0story.txt\0"
        );
        let paths: Vec<PathBuf> = log_paths(&output, "tale.txt")
            .into_iter()
            .map(|(_, path)| path)
            .collect();
        assert_eq!(
            paths,
            ["tale.txt", "tale.txt", "story.txt", "story.txt"].map(PathBuf::from)
        );
        // A file deleted and made again keeps both lives.
        let lives = format!(
            "\x1e{one}\x1f1111111\x1f30\x1fagain\0\nA\0f.txt\0\
             \x1e{two}\x1f2222222\x1f20\x1fdelete\0\nD\0f.txt\0\
             \x1e{three}\x1f3333333\x1f10\x1ffirst\0\nA\0f.txt\0"
        );
        assert_eq!(log_paths(&lives, "f.txt").len(), 3);
    }

    #[test]
    fn a_commit_patch_reads_its_raw_line_then_its_patch() {
        let raw = b":100644 100644 aaa bbb R070\0story.txt\0tale.txt\0\0diff --git a/story.txt b/tale.txt\n-beta\n+BETA\n";
        let Shown::Patch(patch) = read_show(&raw[..], Path::new("tale.txt")).unwrap() else {
            panic!("no patch")
        };
        assert_eq!(patch.kind, CommitChangeKind::Renamed);
        assert_eq!(patch.from, Some(PathBuf::from("story.txt")));
        assert_eq!(patch.path, PathBuf::from("tale.txt"));
        assert!(patch.patch.unwrap().starts_with("diff --git"));
        let binary = b":100644 100644 aaa bbb M\0b.bin\0\0diff --git a/b.bin b/b.bin\nBinary files a/b.bin and b/b.bin differ\n";
        let Shown::Patch(patch) = read_show(&binary[..], Path::new("b.bin")).unwrap() else {
            panic!("no patch")
        };
        assert!(patch.binary && patch.patch.is_none() && patch.bytes == 0);
        assert!(matches!(
            read_show(&b""[..], Path::new("a")).unwrap(),
            Shown::Untouched
        ));
    }

    #[test]
    fn of_several_records_the_path_thens_record_and_section_are_read() {
        let raw = b":100644 000000 aaa 000 D\0pages/one\0:000000 100644 000 bbb A\0pages\0:100644 000000 ccc 000 D\0pages/two\0\0\
diff --git a/pages/one b/pages/one\ndeleted file mode 100644\n--- a/pages/one\n+++ /dev/null\n@@ -1 +0,0 @@\n-one\n\
diff --git a/pages b/pages\nnew file mode 100644\n--- /dev/null\n+++ b/pages\n@@ -0,0 +1 @@\n+page\n\
diff --git a/pages/two b/pages/two\ndeleted file mode 100644\n--- a/pages/two\n+++ /dev/null\n@@ -1 +0,0 @@\n-two\n";
        let Shown::Patch(patch) = read_show(&raw[..], Path::new("pages")).unwrap() else {
            panic!("no patch")
        };
        assert_eq!(patch.kind, CommitChangeKind::New);
        let text = patch.patch.unwrap();
        assert_eq!(
            text,
            "diff --git a/pages b/pages\nnew file mode 100644\n--- /dev/null\n+++ b/pages\n@@ -0,0 +1 @@\n+page\n"
        );
        assert_eq!(patch.bytes, text.len() as u64);
    }

    #[test]
    fn a_type_change_is_two_sections_and_counts_as_two_before_a_later_record() {
        let raw = b":120000 100644 aaa bbb T\0early\0:120000 100644 ccc ddd T\0late\0\0\
diff --git a/early b/early\ndeleted file mode 120000\n--- a/early\n+++ /dev/null\n@@ -1 +0,0 @@\n-target\n\\ No newline at end of file\n\
diff --git a/early b/early\nnew file mode 100644\n--- /dev/null\n+++ b/early\n@@ -0,0 +1 @@\n+early text\n\
diff --git a/late b/late\ndeleted file mode 120000\n--- a/late\n+++ /dev/null\n@@ -1 +0,0 @@\n-elsewhere\n\\ No newline at end of file\n\
diff --git a/late b/late\nnew file mode 100644\n--- /dev/null\n+++ b/late\n@@ -0,0 +1 @@\n+late text\n";
        for (name, wanted) in [
            (
                "early",
                "diff --git a/early b/early\ndeleted file mode 120000\n--- a/early\n+++ /dev/null\n@@ -1 +0,0 @@\n-target\n\\ No newline at end of file\n\
diff --git a/early b/early\nnew file mode 100644\n--- /dev/null\n+++ b/early\n@@ -0,0 +1 @@\n+early text\n",
            ),
            (
                "late",
                "diff --git a/late b/late\ndeleted file mode 120000\n--- a/late\n+++ /dev/null\n@@ -1 +0,0 @@\n-elsewhere\n\\ No newline at end of file\n\
diff --git a/late b/late\nnew file mode 100644\n--- /dev/null\n+++ b/late\n@@ -0,0 +1 @@\n+late text\n",
            ),
        ] {
            let Shown::Patch(patch) = read_show(&raw[..], Path::new(name)).unwrap() else {
                panic!("no patch for {name}")
            };
            assert_eq!(patch.kind, CommitChangeKind::Edited);
            let text = patch.patch.unwrap();
            assert_eq!(text, wanted);
            assert_eq!(patch.bytes, text.len() as u64);
            assert!(!patch.truncated && !patch.binary);
        }
        // Either section binary makes the change binary.
        let binary = b":120000 100644 aaa bbb T\0a.bin\0\0\
diff --git a/a.bin b/a.bin\ndeleted file mode 120000\n--- a/a.bin\n+++ /dev/null\n@@ -1 +0,0 @@\n-target\n\
diff --git a/a.bin b/a.bin\nnew file mode 100644\nBinary files /dev/null and b/a.bin differ\n";
        let Shown::Patch(patch) = read_show(&binary[..], Path::new("a.bin")).unwrap() else {
            panic!("no patch")
        };
        assert!(patch.binary && patch.patch.is_none());
    }

    #[test]
    fn a_type_changes_second_section_naming_another_path_is_refused() {
        let raw = b":120000 100644 aaa bbb T\0a.txt\0\0\
diff --git a/a.txt b/a.txt\ndeleted file mode 120000\n--- a/a.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-target\n\
diff --git a/a.txt b/a.txt\nnew file mode 100644\n--- /dev/null\n+++ b/other.txt\n@@ -0,0 +1 @@\n+text\n";
        assert!(read_show(&raw[..], Path::new("a.txt")).is_err());
    }

    #[test]
    fn a_section_whose_diff_line_names_another_path_is_refused() {
        let a = Path::new("a.txt");
        // An empty file made and a binary one name their paths on the
        // `diff --git` line only.
        let empty = b":000000 100644 aaa bbb A\0a.txt\0\0\
diff --git a/other.txt b/other.txt\nnew file mode 100644\nindex 0000000..e69de29\n";
        assert!(read_show(&empty[..], a).is_err());
        let binary = b":000000 100644 aaa bbb A\0a.txt\0\0\
diff --git a/other.txt b/other.txt\nnew file mode 100644\nindex 0000000..1111111\nBinary files /dev/null and b/other.txt differ\n";
        assert!(read_show(&binary[..], a).is_err());
        let half = b":100644 100644 aaa bbb M\0a.txt\0\0\
diff --git a/other.txt b/a.txt\nindex 1111111..2222222 100644\n";
        assert!(read_show(&half[..], a).is_err());
        let renamed = b":100644 100644 aaa bbb R100\0old.txt\0a.txt\0\0\
diff --git a/other.txt b/a.txt\nsimilarity index 100%\nrename from old.txt\nrename to a.txt\n";
        assert!(read_show(&renamed[..], a).is_err());
        // The second section of a change of kind is read too.
        let second = b":120000 100644 aaa bbb T\0a.txt\0\0\
diff --git a/a.txt b/a.txt\ndeleted file mode 120000\n--- a/a.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-target\n\
diff --git a/other.txt b/other.txt\nnew file mode 100644\nindex 0000000..e69de29\n";
        assert!(read_show(&second[..], a).is_err());
    }

    #[test]
    fn a_diff_line_names_the_path_however_git_writes_it() {
        let cases: [(&[u8], &str); 5] = [
            (b"A\0a.txt\0\0diff --git a/a.txt b/a.txt\n", "a.txt"),
            (
                b"A\0sp ace b/x\0\0diff --git a/sp ace b/x b/sp ace b/x\n",
                "sp ace b/x",
            ),
            (b"A\0b/a\0\0diff --git a/b/a b/b/a\n", "b/a"),
            (
                b"A\0q\"t\nn\0\0diff --git \"a/q\\\"t\\nn\" \"b/q\\\"t\\nn\"\n",
                "q\"t\nn",
            ),
            (
                b"A\0\xc3\xa9 x\0\0diff --git \"a/\\303\\251 x\" \"b/\\303\\251 x\"\n",
                "\u{e9} x",
            ),
        ];
        for (tail, path) in cases {
            let mut raw = b":000000 100644 aaa bbb ".to_vec();
            raw.extend_from_slice(tail);
            raw.extend_from_slice(b"new file mode 100644\nindex 0000000..e69de29\n");
            let shown = read_show(&raw[..], Path::new(path)).unwrap();
            assert!(matches!(shown, Shown::Patch(_)), "{path:?}");
        }
        let renamed = b":100644 100644 aaa bbb R100\0old name\0a.txt\0\0\
diff --git a/old name b/a.txt\nsimilarity index 100%\nrename from old name\nrename to a.txt\n";
        let Shown::Patch(patch) = read_show(&renamed[..], Path::new("a.txt")).unwrap() else {
            panic!("no patch")
        };
        assert_eq!(patch.from, Some(PathBuf::from("old name")));
    }

    #[test]
    fn a_patch_whose_header_names_another_path_is_refused() {
        let third = b":100644 100644 aaa bbb M\0a.txt\0\0diff --git a/a.txt b/a.txt\n--- a/other.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-x\n+y\n";
        let a = Path::new("a.txt");
        assert!(read_show(&third[..], a).is_err());
        let copy = b":000000 100644 aaa bbb A\0a.txt\0\0diff --git a/a.txt b/a.txt\ncopy from secret.txt\n--- /dev/null\n+++ b/a.txt\n@@ -0,0 +1 @@\n+y\n";
        assert!(read_show(&copy[..], a).is_err());
        // Records of other paths only: the file was not touched.
        assert!(matches!(
            read_show(&third[..], Path::new("b.txt")).unwrap(),
            Shown::Untouched
        ));
        let quoted = b":100644 100644 aaa bbb M\0sp ace\0\0diff --git a/sp ace b/sp ace\n--- \"a/sp\\303\\251 ace\"\t\n+++ b/sp ace\t\n@@ -1 +1 @@\n-x\n+y\n";
        assert!(read_show(&quoted[..], Path::new("sp ace")).is_err());
        assert!(matches!(
            read_show(&quoted[..], Path::new("sp\u{e9} ace")).unwrap(),
            Shown::Untouched
        ));
        // A removed line that reads like a header is a line of the file.
        let own = b":100644 100644 aaa bbb M\0a.txt\0\0diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n--- a/other.txt\n+y\n";
        let Shown::Patch(patch) = read_show(&own[..], a).unwrap() else {
            panic!("no patch")
        };
        assert!(patch.patch.is_some());
        let spaced = b":100644 100644 aaa bbb M\0sp\xc3\xa9 ace\0\0diff --git \"a/sp\\303\\251 ace\" \"b/sp\\303\\251 ace\"\n--- \"a/sp\\303\\251 ace\"\t\n+++ \"b/sp\\303\\251 ace\"\t\n@@ -1 +1 @@\n-x\n+y\n";
        assert!(matches!(
            read_show(&spaced[..], Path::new("sp\u{e9} ace")).unwrap(),
            Shown::Patch(_)
        ));
    }
}
