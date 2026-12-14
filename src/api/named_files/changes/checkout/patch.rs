use std::io::{self, BufRead, BufReader};
use std::path::Path;

use sha2::{Digest, Sha256};

use super::{
    blob_hash, required, Change, ChangeKind, ChangeOpenResult, Command, DiffAttribute, Git, Policy,
    Side, Source, LINK,
};

const PATCH_LIMIT: usize = 1_048_576;
const BINARY_PROBE: usize = 8_000;

type Counts = (u64, u64);

pub(super) fn counts(
    git: &Git<'_>,
    root: &Path,
    policy: &Policy,
    change: &Change,
    attribute: DiffAttribute,
) -> io::Result<(bool, Option<Counts>)> {
    if change.kind == ChangeKind::Submodule {
        return Ok((false, None));
    }
    let sides = Sides::read(git, root, policy, change)?;
    if sides.binary(attribute) {
        return Ok((true, None));
    }
    let mut result = Patch::default();
    sides.diff(git, root, &mut result)?;
    Ok((false, Some((result.added, result.removed))))
}

pub(super) fn open(
    git: &Git<'_>,
    root: &Path,
    policy: &Policy,
    change: &Change,
    attribute: DiffAttribute,
) -> io::Result<ChangeOpenResult> {
    let old_oid = change.old.as_ref().map(|old| old.oid.as_str());
    let new_oid = change.new.as_ref().and_then(|new| match &new.source {
        Source::Object(oid) => Some(oid.as_str()),
        Source::Worktree(_) => None,
    });
    let path = change.path.to_string_lossy().into_owned();
    let kind = change.kind;
    if kind == ChangeKind::Submodule {
        return Ok(ChangeOpenResult::Ready {
            path,
            kind,
            patch: None,
            bytes: 0,
            truncated: false,
            hash: content_hash(change, old_oid, new_oid),
            binary: false,
            from_commit: old_oid.map(short),
            to_commit: new_oid.map(short),
        });
    }
    let sides = Sides::read(git, root, policy, change)?;
    let hashed = if new_oid.is_none() {
        sides
            .new
            .as_ref()
            .map(|bytes| blob_hash(git, root, bytes))
            .transpose()?
    } else {
        None
    };
    let new_oid = new_oid.or(hashed.as_deref());
    let hash = content_hash(change, old_oid, new_oid);
    if sides.binary(attribute) {
        return Ok(ChangeOpenResult::Ready {
            path,
            kind,
            patch: None,
            bytes: 0,
            truncated: false,
            hash,
            binary: true,
            from_commit: None,
            to_commit: None,
        });
    }
    let mut patch = Patch {
        keep: true,
        ..Patch::default()
    };
    let old_path = quoted("a/", change.from.as_deref().unwrap_or(&change.path));
    let new_path = quoted("b/", &change.path);
    patch.line(format!("diff --git {old_path} {new_path}\n").as_bytes());
    let old_mode = change.old.as_ref().map(|old| old.mode.as_str());
    let new_mode = change.new.as_ref().map(|new| new.mode.as_str());
    match (old_mode, new_mode) {
        (None, Some(mode)) => patch.line(format!("new file mode {mode}\n").as_bytes()),
        (Some(mode), None) => patch.line(format!("deleted file mode {mode}\n").as_bytes()),
        (Some(old), Some(new)) if old != new => {
            patch.line(format!("old mode {old}\nnew mode {new}\n").as_bytes());
        }
        _ => {}
    }
    if let Some(from) = &change.from {
        if old_oid == new_oid {
            patch.line(b"similarity index 100%\n");
        }
        patch.line(
            format!(
                "rename from {}\nrename to {}\n",
                quoted("", from),
                quoted("", &change.path)
            )
            .as_bytes(),
        );
    }
    if old_oid != new_oid {
        let old = old_oid.map_or_else(|| "0000000".to_owned(), short);
        let new = new_oid.map_or_else(|| "0000000".to_owned(), short);
        let mode = old_mode
            .filter(|mode| Some(*mode) == new_mode)
            .map_or_else(String::new, |mode| format!(" {mode}"));
        patch.line(format!("index {old}..{new}{mode}\n").as_bytes());
    }
    if sides.has_hunks() {
        let old = if sides.old.is_some() {
            &old_path
        } else {
            "/dev/null"
        };
        let new = if sides.new.is_some() {
            &new_path
        } else {
            "/dev/null"
        };
        patch.line(
            format!(
                "--- {old}{}\n+++ {new}{}\n",
                path_suffix(old),
                path_suffix(new)
            )
            .as_bytes(),
        );
        sides.diff(git, root, &mut patch)?;
    }
    let mut text = String::from_utf8_lossy(&patch.prefix).into_owned();
    let decoded_len = text.len();
    if text.len() > PATCH_LIMIT {
        let boundary = text.as_bytes()[..PATCH_LIMIT]
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(0, |pos| pos + 1);
        text.truncate(boundary);
    }
    Ok(ChangeOpenResult::Ready {
        path,
        kind,
        truncated: patch.bytes > patch.prefix.len() as u64 || text.len() < decoded_len,
        patch: Some(text),
        bytes: patch.bytes,
        hash,
        binary: false,
        from_commit: None,
        to_commit: None,
    })
}

struct Sides {
    old: Option<Vec<u8>>,
    new: Option<Vec<u8>>,
    link: bool,
}

impl Sides {
    fn read(git: &Git<'_>, root: &Path, policy: &Policy, change: &Change) -> io::Result<Self> {
        let old = change
            .old
            .as_ref()
            .map(|old| required(git, root, Command::Blob, &[&old.oid]))
            .transpose()?;
        let new = match change.new.as_ref() {
            Some(Side {
                source: Source::Object(oid),
                ..
            }) if change.old.as_ref().is_some_and(|old| &old.oid == oid) => old.clone(),
            Some(new) => Some(new.bytes(git, root, &change.path, Some(policy))?),
            None => None,
        };
        let link = change.old.as_ref().is_some_and(|old| old.mode == LINK)
            || change.new.as_ref().is_some_and(|new| new.mode == LINK);
        Ok(Self { old, new, link })
    }

    fn binary(&self, attribute: DiffAttribute) -> bool {
        if self.link {
            return false;
        }
        match attribute {
            DiffAttribute::Binary => return true,
            DiffAttribute::Text => return false,
            DiffAttribute::Auto => {}
        }
        self.old
            .iter()
            .chain(self.new.iter())
            .any(|bytes| bytes.iter().take(BINARY_PROBE).any(|&byte| byte == 0))
    }

    fn has_hunks(&self) -> bool {
        self.old.as_deref().unwrap_or_default() != self.new.as_deref().unwrap_or_default()
    }

    fn diff(&self, git: &Git<'_>, root: &Path, patch: &mut Patch) -> io::Result<()> {
        if !self.has_hunks() {
            return Ok(());
        }
        let (old, new) = (
            self.old.as_deref().unwrap_or_default(),
            self.new.as_deref().unwrap_or_default(),
        );
        match (old.is_empty(), new.is_empty()) {
            (true, false) => patch.whole_file(new, b'+'),
            (false, true) => patch.whole_file(old, b'-'),
            (false, false) => {
                let streamed = if git.supports_piped_diff(root)? {
                    git.run(
                        root,
                        Command::Diff,
                        &["/dev/fd/3", "-"],
                        Some(new),
                        Some(old),
                        |stdout| {
                            let mut output = Patch {
                                keep: patch.keep,
                                ..Patch::default()
                            };
                            let mut reader = BufReader::new(stdout);
                            let mut line = Vec::new();
                            let mut hunk = false;
                            while reader.read_until(b'\n', &mut line)? > 0 {
                                hunk |= line.starts_with(b"@@ ");
                                if hunk {
                                    output.hunk_line(&line);
                                }
                                line.clear();
                            }
                            Ok(output)
                        },
                    )
                } else {
                    Ok(None)
                };
                let mut body = match streamed {
                    Ok(Some(body)) if body.bytes > 0 => body,
                    Err(error) if error.kind() != io::ErrorKind::InvalidData => return Err(error),
                    // Git releases before pipe support cannot compare these
                    // inputs. Keep the comparison in memory on those hosts.
                    _ => compatibility_diff(git, old, new, patch.keep)?,
                };
                patch.added += body.added;
                patch.removed += body.removed;
                patch.bytes += body.bytes;
                let remaining = PATCH_LIMIT.saturating_sub(patch.prefix.len());
                if body.prefix.len() > remaining {
                    let boundary = body.prefix[..remaining]
                        .iter()
                        .rposition(|&byte| byte == b'\n')
                        .map_or(0, |pos| pos + 1);
                    body.prefix.truncate(boundary);
                }
                patch.prefix.extend(body.prefix);
            }
            (true, true) => {}
        }
        Ok(())
    }
}

fn compatibility_diff(git: &Git<'_>, old: &[u8], new: &[u8], keep: bool) -> io::Result<Patch> {
    let old: Vec<_> = old.split_inclusive(|&byte| byte == b'\n').collect();
    let new: Vec<_> = new.split_inclusive(|&byte| byte == b'\n').collect();
    let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let old_middle = &old[prefix..old.len() - suffix];
    let new_middle = &new[prefix..new.len() - suffix];
    let mut edits = Vec::new();
    edits.extend(old[..prefix].iter().map(|&line| (b' ', line)));
    let columns = new_middle.len() + 1;
    let cells = (old_middle.len() + 1).saturating_mul(columns);
    if cells <= 2_000_000 {
        let mut lengths = vec![0u32; cells];
        for (i, &a) in old_middle.iter().enumerate().rev() {
            git.check()?;
            for (j, &b) in new_middle.iter().enumerate().rev() {
                let k = i * columns + j;
                lengths[k] = if a == b {
                    lengths[k + columns + 1] + 1
                } else {
                    lengths[k + columns].max(lengths[k + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while let (Some(&a), Some(&b)) = (old_middle.get(i), new_middle.get(j)) {
            let k = i * columns + j;
            if a == b {
                edits.push((b' ', a));
                i += 1;
                j += 1;
            } else if lengths[k + columns] >= lengths[k + 1] {
                edits.push((b'-', a));
                i += 1;
            } else {
                edits.push((b'+', b));
                j += 1;
            }
        }
        edits.extend(old_middle[i..].iter().map(|&line| (b'-', line)));
        edits.extend(new_middle[j..].iter().map(|&line| (b'+', line)));
    } else {
        edits.extend(old_middle.iter().map(|&line| (b'-', line)));
        edits.extend(new_middle.iter().map(|&line| (b'+', line)));
    }
    edits.extend(old[old.len() - suffix..].iter().map(|&line| (b' ', line)));
    let mut patch = Patch {
        keep,
        ..Patch::default()
    };
    let mut changes = edits
        .iter()
        .enumerate()
        .filter_map(|(i, (sign, _))| (*sign != b' ').then_some(i))
        .peekable();
    let (mut cursor, mut old_line, mut new_line) = (0, 0, 0);
    while let Some(first) = changes.next() {
        git.check()?;
        let start = first.saturating_sub(3);
        let mut last = first;
        while changes.peek().is_some_and(|next| *next - last <= 7) {
            if let Some(next) = changes.next() {
                last = next;
            }
        }
        let end = (last + 4).min(edits.len());
        old_line += edits[cursor..start]
            .iter()
            .filter(|(sign, _)| *sign != b'+')
            .count();
        new_line += edits[cursor..start]
            .iter()
            .filter(|(sign, _)| *sign != b'-')
            .count();
        let old_count = edits[start..end]
            .iter()
            .filter(|(sign, _)| *sign != b'+')
            .count();
        let new_count = edits[start..end]
            .iter()
            .filter(|(sign, _)| *sign != b'-')
            .count();
        let range = |line, count| match count {
            0 => format!("{line},0"),
            1 => format!("{}", line + 1),
            _ => format!("{},{count}", line + 1),
        };
        patch.line(
            format!(
                "@@ -{} +{} @@\n",
                range(old_line, old_count),
                range(new_line, new_count)
            )
            .as_bytes(),
        );
        let mut line = Vec::new();
        for &(sign, content) in &edits[start..end] {
            patch.content_line(&mut line, sign, content);
        }
        old_line += old_count;
        new_line += new_count;
        cursor = end;
    }
    Ok(patch)
}

#[derive(Default)]
struct Patch {
    keep: bool,
    prefix: Vec<u8>,
    bytes: u64,
    added: u64,
    removed: u64,
}

impl Patch {
    fn line(&mut self, line: &[u8]) {
        if self.keep && self.bytes + line.len() as u64 <= PATCH_LIMIT as u64 {
            self.prefix.extend_from_slice(line);
        }
        self.bytes += line.len() as u64;
    }

    fn hunk_line(&mut self, line: &[u8]) {
        match line.first() {
            Some(b'+') => self.added += 1,
            Some(b'-') => self.removed += 1,
            _ => {}
        }
        self.line(line);
    }

    fn content_line(&mut self, line: &mut Vec<u8>, sign: u8, content: &[u8]) {
        line.push(sign);
        line.extend_from_slice(content);
        if !content.ends_with(b"\n") {
            line.push(b'\n');
        }
        self.hunk_line(line);
        if !content.ends_with(b"\n") {
            self.line(b"\\ No newline at end of file\n");
        }
        line.clear();
    }

    fn whole_file(&mut self, bytes: &[u8], sign: u8) {
        let lines = bytes.split_inclusive(|&byte| byte == b'\n');
        let count = lines.clone().count() as u64;
        if !self.keep {
            if sign == b'+' {
                self.added += count;
            } else {
                self.removed += count;
            }
            return;
        }
        let range = if count == 1 {
            "1".to_owned()
        } else {
            format!("1,{count}")
        };
        if sign == b'+' {
            self.added += count;
            self.line(format!("@@ -0,0 +{range} @@\n").as_bytes());
        } else {
            self.removed += count;
            self.line(format!("@@ -{range} +0,0 @@\n").as_bytes());
        }
        let mut line = Vec::new();
        for content in lines {
            line.push(sign);
            line.extend_from_slice(content);
            if !content.ends_with(b"\n") {
                line.push(b'\n');
            }
            self.line(&line);
            if !content.ends_with(b"\n") {
                self.line(b"\\ No newline at end of file\n");
            }
            line.clear();
        }
    }
}

fn short(oid: &str) -> String {
    oid.get(..7).unwrap_or(oid).to_owned()
}

fn content_hash(change: &Change, old: Option<&str>, new: Option<&str>) -> String {
    let mut hash = Sha256::new();
    for field in [
        change.path.as_os_str().as_encoded_bytes(),
        change
            .from
            .as_ref()
            .map_or(&[][..], |path| path.as_os_str().as_encoded_bytes()),
        old.unwrap_or_default().as_bytes(),
        new.unwrap_or_default().as_bytes(),
        change
            .old
            .as_ref()
            .map_or(&[][..], |side| side.mode.as_bytes()),
        change
            .new
            .as_ref()
            .map_or(&[][..], |side| side.mode.as_bytes()),
    ] {
        hash.update((field.len() as u64).to_be_bytes());
        hash.update(field);
    }
    format!("{:x}", hash.finalize())
}

fn path_suffix(path: &str) -> &str {
    if !path.starts_with('"') && path.contains(' ') {
        "\t"
    } else {
        ""
    }
}

fn quoted(prefix: &str, path: &Path) -> String {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes
        .iter()
        .all(|&byte| matches!(byte, b' '..=b'~') && !matches!(byte, b'"' | b'\\'))
    {
        return format!("{prefix}{}", path.display());
    }
    let mut quoted = format!("\"{prefix}");
    for &byte in bytes {
        match byte {
            b'"' => quoted.push_str("\\\""),
            b'\\' => quoted.push_str("\\\\"),
            b'\t' => quoted.push_str("\\t"),
            b'\n' => quoted.push_str("\\n"),
            b'\r' => quoted.push_str("\\r"),
            b' '..=b'~' => quoted.push(char::from(byte)),
            _ => quoted.push_str(&format!("\\{byte:03o}")),
        }
    }
    quoted.push('"');
    quoted
}
