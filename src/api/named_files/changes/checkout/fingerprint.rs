//! Identify both sides by Git's modes and full object ids.
use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader};
use std::path::Path;

use sha2::{Digest, Sha256};

use super::{invalid, oid, patch::quoted, Command, Git, Paths, Target};
use crate::api::schema::ChangeKind;

pub(super) const WORKING_SIZE_LIMIT: u64 = 8 * 1024 * 1024;
const ARGUMENT_BYTES: usize = 64 * 1024;

#[derive(Clone)]
pub(super) struct Delta {
    pub(super) old_mode: String,
    pub(super) new_mode: String,
    pub(super) old_id: String,
    pub(super) new_id: String,
}

impl Delta {
    pub(super) fn symbolic_link(&self) -> bool {
        self.old_mode == "120000" || self.new_mode == "120000"
    }

    pub(super) fn needs_content_id(&self) -> bool {
        self.new_mode != "000000" && zero(self.new_id.as_bytes())
    }

    pub(super) fn hash(&self, target: &Target, working_id: Option<&str>) -> String {
        let new_id = if self.needs_content_id() {
            working_id.unwrap_or(&self.old_id)
        } else {
            &self.new_id
        };
        change_hash(
            target,
            &[
                self.old_mode.as_bytes(),
                self.old_id.as_bytes(),
                self.new_mode.as_bytes(),
                new_id.as_bytes(),
            ],
        )
    }
}

pub(super) fn change_hash(target: &Target, parts: &[&[u8]]) -> String {
    let mut hash = Sha256::new();
    hash.update(b"herdr-change-v1");
    let kind = match target.kind {
        ChangeKind::Edited => b"edited".as_slice(),
        ChangeKind::New => b"new",
        ChangeKind::Deleted => b"deleted",
        ChangeKind::Renamed => b"renamed",
        ChangeKind::Submodule => b"submodule",
    };
    let from = target.from.as_deref().unwrap_or(Path::new(""));
    for part in [
        kind,
        target.path.as_os_str().as_encoded_bytes(),
        from.as_os_str().as_encoded_bytes(),
        // Preserve the framing of tracked changes without making an
        // addition's identity depend on how it entered the comparison.
        &[0],
    ]
    .into_iter()
    .chain(parts.iter().copied())
    {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    format!("{:x}", hash.finalize())
}

pub(super) fn working_ids<'a>(
    git: &Git<'_>,
    root: &Path,
    base: &str,
    paths: impl IntoIterator<Item = &'a Path>,
) -> io::Result<Paths<String>> {
    let mut ids = Paths::new();
    let mut args = vec![OsStr::new(base), OsStr::new("--")];
    let mut bytes = 0;
    for path in paths {
        let path = path.as_os_str();
        let cost = path.len() + std::mem::size_of::<usize>() + 1;
        if bytes + cost > ARGUMENT_BYTES && args.len() > 2 {
            ids.extend(read_ids(git, root, &args)?);
            args.truncate(2);
            bytes = 0;
        }
        args.push(path);
        bytes += cost;
    }
    if args.len() > 2 {
        ids.extend(read_ids(git, root, &args)?);
    }
    Ok(ids)
}

fn read_ids(git: &Git<'_>, root: &Path, args: &[&OsStr]) -> io::Result<Paths<String>> {
    git.run(root, Command::ContentIds, args, None, |stdout| {
        let mut input = BufReader::new(stdout);
        let mut record = Vec::new();
        let mut sections = std::collections::HashMap::new();
        // With index refresh disabled, Git's raw records may include stat
        // mismatches that have no patch. Match each patch to its own path.
        loop {
            let len = read_record(&mut input, &mut record, 0, 16 * 1024)?;
            if len <= 1 {
                break;
            }
            let mut fields = record.split(|&byte| byte == b' ');
            let old_id = oid(fields.nth(2).ok_or_else(invalid)?)?;
            let new_id = oid(fields.next().ok_or_else(invalid)?)?;
            let id = if zero(new_id.as_bytes()) {
                old_id.to_owned()
            } else {
                new_id.to_owned()
            };
            let len = read_record(&mut input, &mut record, 0, 16 * 1024)?;
            if len > record.len() {
                return Err(invalid());
            }
            let path = super::path_from_git(record.strip_suffix(b"\0").ok_or_else(invalid)?)
                .ok_or_else(invalid)?;
            let header = format!(
                "diff --git {} {}\n",
                quoted("a/", &path),
                quoted("b/", &path)
            );
            sections.insert(header.into_bytes(), (path, id));
        }
        let mut ids = Paths::new();
        let mut current = None;
        while read_record(&mut input, &mut record, b'\n', 128 * 1024)? > 0 {
            if record.starts_with(b"diff --git ") {
                if let Some((path, id)) = current.take() {
                    ids.insert(path, id);
                }
                current = Some(sections.get(&record).ok_or_else(invalid)?.clone());
            } else if let Some((_, id)) = &mut current {
                if let Some(index) = index_new_id(&record) {
                    *id = index.to_owned();
                }
            }
        }
        if let Some((path, id)) = current {
            ids.insert(path, id);
        }
        Ok(ids)
    })?
    .ok_or_else(invalid)
}

pub(super) fn index_new_id(line: &[u8]) -> Option<&str> {
    let (_, new, _) = index_fields(line)?;
    (!zero(new.as_bytes())).then_some(new)
}

pub(super) fn index_fields(line: &[u8]) -> Option<(&str, &str, Option<&str>)> {
    let line = std::str::from_utf8(line.strip_prefix(b"index ")?).ok()?;
    let mut fields = line.split_ascii_whitespace();
    let (old, new) = fields.next()?.split_once("..")?;
    Some((
        oid(old.as_bytes()).ok()?,
        oid(new.as_bytes()).ok()?,
        fields.next(),
    ))
}

impl Delta {
    pub(super) fn proves(&self, index: (&str, &str, Option<&str>)) -> bool {
        let (old, new, mode) = index;
        old == self.old_id && new == self.new_id && mode == Some(self.new_mode.as_str())
    }
}

fn zero(bytes: &[u8]) -> bool {
    bytes.iter().all(|&byte| byte == b'0')
}

/// Keep only the prefix while draining the entire record from Git.
pub(super) fn read_record(
    input: &mut impl BufRead,
    output: &mut Vec<u8>,
    delimiter: u8,
    limit: usize,
) -> io::Result<usize> {
    output.clear();
    let mut total = 0;
    loop {
        let chunk = input.fill_buf()?;
        if chunk.is_empty() {
            return Ok(total);
        }
        let end = chunk.iter().position(|&byte| byte == delimiter);
        let used = end.map_or(chunk.len(), |index| index + 1);
        let kept = used.min(limit - output.len());
        output.extend_from_slice(&chunk[..kept]);
        total += used;
        input.consume(used);
        if end.is_some() {
            return Ok(total);
        }
    }
}
