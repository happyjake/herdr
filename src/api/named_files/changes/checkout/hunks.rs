//! Read Git's zero-context output without retaining added lines.
use std::ffi::OsStr;
use std::io::{self, BufReader, Read};
use std::path::Path;

use crate::api::schema::{ChangeHunk, ChangeHunks, ChangeKind, ChangeOpenResult};

use super::fingerprint::{index_fields, read_record, Delta};
use super::{invalid, number, Command, Git, Target};

const HUNK_LIMIT: usize = 2_000;
const REMOVED_LIMIT: usize = 1_048_576;

pub(super) fn tracked(
    git: &Git<'_>,
    root: &Path,
    target: &Target,
    base: &str,
    delta: &Delta,
    prove: bool,
) -> io::Result<Option<ChangeHunks>> {
    let whole = matches!(target.kind, ChangeKind::New | ChangeKind::Deleted);
    let symbolic_link = delta.symbolic_link();
    let mut args = target.diff_args(base);
    if matches!(target.kind, ChangeKind::Edited | ChangeKind::Renamed)
        && (delta.old_id == delta.new_id || delta.old_mode != delta.new_mode)
    {
        // A new name or mode alone has no binary marker in its patch. The id
        // of a working file whose mode changed is not known here.
        args.insert(0, OsStr::new("--numstat"));
    }
    let output = git
        .run(root, Command::Hunks, &args, None, |stdout| {
            parse(stdout, whole || symbolic_link)
        })?
        .ok_or_else(invalid)?;
    if !output.changed {
        return Ok(None);
    }
    let ids = output.index.as_ref().and_then(|line| index_fields(line));
    if prove && !ids.is_some_and(|ids| delta.proves(ids)) {
        return Ok(None);
    }
    let hash = if target.kind == ChangeKind::New {
        super::patch::added_file_hash(git, root, target, &delta.new_mode)?
    } else {
        delta.hash(
            target,
            ids.map(|(_, new, _)| new)
                .filter(|id| id.bytes().any(|byte| byte != b'0')),
        )
    };
    let mut result = empty(target, hash, output.binary, symbolic_link);
    if let Some(hunks) = result.hunks.as_mut() {
        *hunks = output.hunks;
        result.total = output.total;
        result.removed_bytes = output.removed_bytes;
        result.truncated = result.total > hunks.len() as u64 || output.removed_cut;
    }
    Ok(Some(result))
}

pub(super) fn from_patch(
    target: &Target,
    patch: ChangeOpenResult,
    symbolic_link: bool,
) -> Option<ChangeHunks> {
    let ChangeOpenResult::Ready {
        hash,
        binary,
        from_commit,
        to_commit,
        ..
    } = patch
    else {
        return None;
    };
    let mut result = empty(target, hash, binary, symbolic_link);
    result.from_commit = from_commit;
    result.to_commit = to_commit;
    Some(result)
}

pub(in crate::api::named_files::changes) fn committed(
    reader: impl Read,
    target: &Target,
    hash: String,
    binary: bool,
    version: Option<String>,
    from_commit: Option<String>,
    to_commit: Option<String>,
) -> io::Result<ChangeHunks> {
    let whole = matches!(target.kind, ChangeKind::New | ChangeKind::Deleted);
    let output = parse(reader, whole)?;
    let mut result = empty(target, hash, binary || output.binary, false);
    result.version = version;
    result.from_commit = from_commit;
    result.to_commit = to_commit;
    if let Some(hunks) = result.hunks.as_mut() {
        *hunks = output.hunks;
        result.total = output.total;
        result.removed_bytes = output.removed_bytes;
        result.truncated = result.total > hunks.len() as u64 || output.removed_cut;
    }
    Ok(result)
}

fn empty(target: &Target, hash: String, binary: bool, symbolic_link: bool) -> ChangeHunks {
    let text = !binary && !symbolic_link && target.kind != ChangeKind::Submodule;
    ChangeHunks {
        path: target.path.to_string_lossy().into_owned(),
        kind: target.kind,
        from: target
            .from
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        hash,
        version: None,
        hunks: text.then(Vec::new),
        total: 0,
        removed_bytes: 0,
        truncated: false,
        whole: text && matches!(target.kind, ChangeKind::New | ChangeKind::Deleted),
        binary,
        from_commit: None,
        to_commit: None,
    }
}

#[derive(Default)]
struct Output {
    changed: bool,
    binary: bool,
    index: Option<Vec<u8>>,
    hunks: Vec<ChangeHunk>,
    total: u64,
    removed_bytes: u64,
    removed_cut: bool,
}

impl Output {
    fn budget(&self) -> usize {
        REMOVED_LIMIT.saturating_sub(self.removed_bytes.min(REMOVED_LIMIT as u64) as usize)
    }

    fn finish(&mut self, hunk: Building) {
        self.total += 1;
        let budget = self.budget();
        self.removed_bytes += hunk.bytes;
        if self.hunks.len() == HUNK_LIMIT {
            return;
        }
        let mut ranges = hunk.ranges;
        if hunk.bytes > budget as u64 {
            ranges.removed_cut = true;
            self.removed_cut = true;
        } else if ranges.old_lines != 0 {
            ranges.removed = Some(String::from_utf8_lossy(&hunk.removed).into_owned());
        }
        self.hunks.push(ranges);
    }
}

struct Building {
    ranges: ChangeHunk,
    removed: Vec<u8>,
    bytes: u64,
    last: u8,
}

impl Building {
    fn start(line: &[u8]) -> io::Result<Self> {
        let mut fields = line.split(|&byte| byte == b' ');
        let old = fields.next().ok_or_else(invalid)?;
        let new = fields
            .next()
            .and_then(|field| field.strip_prefix(b"+"))
            .ok_or_else(invalid)?;
        let (old_start, old_lines) = range(old)?;
        let (new_start, new_lines) = range(new)?;
        Ok(Self {
            ranges: ChangeHunk {
                old_start,
                old_lines,
                new_start,
                new_lines,
                removed: None,
                old_no_newline: false,
                new_no_newline: false,
                removed_cut: false,
            },
            removed: Vec::new(),
            bytes: 0,
            last: 0,
        })
    }

    fn line(&mut self, line: &[u8], len: usize, budget: usize) {
        match line[0] {
            b'-' => {
                self.bytes += (len - 1) as u64;
                // Keep one extra byte in case Git adds a synthetic LF before
                // the no-newline marker.
                let kept = (line.len() - 1).min(budget + 1 - self.removed.len());
                self.removed.extend_from_slice(&line[1..1 + kept]);
            }
            b'\\' if self.last == b'-' => {
                self.ranges.old_no_newline = true;
                self.bytes -= 1;
                if let Ok(len) = usize::try_from(self.bytes) {
                    self.removed.truncate(len);
                }
            }
            b'\\' if self.last == b'+' => self.ranges.new_no_newline = true,
            _ => {}
        }
        self.last = line[0];
    }
}

fn range(field: &[u8]) -> io::Result<(u64, u64)> {
    let mut numbers = field.split(|&byte| byte == b',');
    let start = number(numbers.next().ok_or_else(invalid)?)?;
    let lines = numbers.next().map(number).transpose()?.unwrap_or(1);
    Ok((start, lines))
}

fn parse(reader: impl Read, whole: bool) -> io::Result<Output> {
    let mut input = BufReader::new(reader);
    let mut line = Vec::new();
    let mut output = Output::default();
    let mut current = None::<Building>;
    loop {
        let budget = output.budget();
        let retain = output.hunks.len() < HUNK_LIMIT;
        let len = read_record(
            &mut input,
            &mut line,
            b'\n',
            if retain { (budget + 2).max(256) } else { 256 },
        )?;
        if len == 0 || line.starts_with(b"diff --git ") || line.starts_with(b"@@ -") {
            if let Some(hunk) = current.take() {
                output.finish(hunk);
            }
        }
        if len == 0 {
            return Ok(output);
        }
        if line.starts_with(b"diff --git ") {
            output.changed = true;
        } else if let Some(header) = line.strip_prefix(b"@@ -") {
            if !whole {
                current = Some(Building::start(header)?);
            }
        } else if let Some(hunk) = &mut current {
            hunk.line(&line, len, if retain { budget } else { 0 });
        } else if index_fields(&line).is_some() {
            output.index = Some(line.clone());
        } else if line.starts_with(b"Binary files ")
            || (!output.changed && line.starts_with(b"-\t-\t"))
        {
            output.binary = true;
        }
    }
}
