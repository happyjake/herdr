//! Git's tracked output and the addition of a single untracked file.
use std::io::{self, Read};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::platform::{git_job, named_file};

use super::fingerprint::{change_hash, index_fields, working_ids, Delta, WORKING_SIZE_LIMIT};
use super::{ChangeKind, ChangeOpenResult, Command, Git, Target};

const PATCH_LIMIT: usize = 1_048_576;
const BINARY_PROBE: usize = 8_000;
const CHUNK: usize = 32 * 1024;

pub(in crate::api::named_files::changes) fn committed(
    mut reader: impl Read,
    target: &Target,
    hash: String,
    binary: bool,
    from_commit: Option<String>,
    to_commit: Option<String>,
) -> io::Result<ChangeOpenResult> {
    let mut patch = Patch::default();
    let mut chunk = [0; CHUNK];
    loop {
        let n = reader.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        patch.push(&chunk[..n]);
    }
    let binary = binary
        || patch
            .prefix
            .split(|&b| b == b'\n')
            .any(|line| line.starts_with(b"Binary files "));
    Ok(patch.finish(
        target,
        hash,
        Rendered {
            binary,
            from_commit,
            to_commit,
        },
    ))
}

type Counts = Option<(u64, u64)>;

pub(super) fn tracked(
    git: &Git<'_>,
    root: &Path,
    target: &Target,
    base: &str,
    delta: &Delta,
    prove: bool,
) -> io::Result<Option<ChangeOpenResult>> {
    let submodule = target.kind == ChangeKind::Submodule;
    let (output, digest) = git
        .run(
            root,
            if prove {
                Command::CheckedPatch
            } else {
                Command::Patch
            },
            &target.diff_args(base),
            None,
            |mut stdout| {
                let mut output = Patch::default();
                let mut digest = submodule.then(Sha256::new);
                let mut chunk = [0; CHUNK];
                loop {
                    let size = stdout.read(&mut chunk)?;
                    if size == 0 {
                        return Ok((output, digest.map(Digest::finalize)));
                    }
                    if let Some(digest) = &mut digest {
                        digest.update(&chunk[..size]);
                    }
                    output.push(&chunk[..size]);
                }
            },
        )?
        .ok_or(io::ErrorKind::InvalidData)?;
    if output.bytes == 0 {
        return Ok(None);
    }
    if prove
        && !output
            .prefix
            .split(|&byte| byte == b'\n')
            .any(|line| index_fields(line).is_some_and(|ids| delta.proves(ids)))
    {
        return Ok(None);
    }
    let hash = if let Some(digest) = digest {
        change_hash(target, &[&digest])
    } else if target.kind == ChangeKind::New {
        added_file_hash(git, root, target, &delta.new_mode)?
    } else if delta.needs_content_id() {
        let ids = working_ids(git, root, base, [target.path.as_path()])?;
        delta.hash(target, ids.get(&target.path).map(String::as_str))
    } else {
        delta.hash(target, None)
    };
    let mut result = Rendered {
        binary: false,
        from_commit: None,
        to_commit: None,
    };
    for line in output.prefix.split(|&byte| byte == b'\n') {
        if line.starts_with(b"Binary files ") {
            result.binary = true;
        }
        if target.kind == ChangeKind::Submodule {
            if let Some(oid) = line.strip_prefix(b"-Subproject commit ") {
                result.from_commit = short_commit(oid);
            }
            if let Some(oid) = line.strip_prefix(b"+Subproject commit ") {
                result.to_commit = short_commit(oid);
            }
        }
    }
    Ok(Some(output.finish(target, hash, result)))
}

fn short_commit(oid: &[u8]) -> Option<String> {
    let short = oid.get(..7)?;
    short
        .iter()
        .all(u8::is_ascii_hexdigit)
        .then(|| String::from_utf8_lossy(short).into_owned())
}

pub(super) fn untracked_summary(
    git: &Git<'_>,
    root: &Path,
    target: &Target,
) -> io::Result<(bool, Counts, Option<String>)> {
    let mut input = Input::open(&root.join(&target.path))?;
    let mut chunk = [0; CHUNK];
    let probe = input.probe(&mut chunk[..BINARY_PROBE])?;
    let binary = chunk[..probe].contains(&0);
    if input.size > WORKING_SIZE_LIMIT {
        input.verify()?;
        return Ok((binary, None, None));
    }
    let mut lines = LineCount::default();
    let mut content = Sha256::new();
    let mut size = probe;
    loop {
        git.check()?;
        if size == 0 {
            break;
        }
        content.update(&chunk[..size]);
        if !binary {
            lines.count(&chunk[..size]);
        }
        size = input.read(&mut chunk)?;
    }
    input.verify()?;
    Ok((
        binary,
        (!binary).then(|| (lines.total(), 0)),
        Some(addition_hash(target, input.mode, &content.finalize())),
    ))
}

pub(super) fn untracked_open(
    git: &Git<'_>,
    root: &Path,
    target: &Target,
    render_patch: bool,
) -> io::Result<(ChangeOpenResult, bool)> {
    let mut input = Input::open(&root.join(&target.path))?;
    let mode = input.mode;
    let mut chunk = [0; CHUNK];
    let probe = input.probe(&mut chunk[..BINARY_PROBE])?;
    let binary = chunk[..probe].contains(&0);
    let mut content = Sha256::new();
    let mut addition = Addition::default();
    let mut size = probe;
    loop {
        git.check()?;
        let bytes = &chunk[..size];
        content.update(bytes);
        if render_patch && !binary {
            addition.push(bytes);
        }
        size = input.read(&mut chunk)?;
        if size == 0 {
            break;
        }
    }
    input.verify()?;
    let mut patch = Patch::default();
    let old = quoted("a/", &target.path);
    let new = quoted("b/", &target.path);
    let header = format!("diff --git {old} {new}\nnew file mode {mode}\n");
    let hash = addition_hash(target, mode, &content.finalize());
    if render_patch && !binary {
        patch.push(header.as_bytes());
        let lines = addition.lines.total();
        if lines > 0 {
            let range = if lines == 1 {
                "1".to_owned()
            } else {
                format!("1,{lines}")
            };
            let suffix = if !new.starts_with('"') && new.contains(' ') {
                "\t"
            } else {
                ""
            };
            patch.push(
                format!("--- /dev/null\n+++ {new}{suffix}\n@@ -0,0 +{range} @@\n").as_bytes(),
            );
            if addition.lines.unterminated {
                addition.body.push(b"\n\\ No newline at end of file\n");
            }
            patch.push(&addition.body.prefix);
            patch.bytes += addition.body.bytes - addition.body.prefix.len() as u64;
        }
    }
    let result = patch.finish(
        target,
        hash,
        Rendered {
            binary,
            from_commit: None,
            to_commit: None,
        },
    );
    Ok((result, mode == "120000"))
}

pub(super) fn added_file_hash(
    git: &Git<'_>,
    root: &Path,
    target: &Target,
    mode: &str,
) -> io::Result<String> {
    let mut input = Input::open(&root.join(&target.path))?;
    let mut content = Sha256::new();
    let mut chunk = [0; CHUNK];
    loop {
        git.check()?;
        let size = input.read(&mut chunk)?;
        if size == 0 {
            break;
        }
        content.update(&chunk[..size]);
    }
    input.verify()?;
    Ok(addition_hash(target, mode, &content.finalize()))
}

fn addition_hash(target: &Target, mode: &str, content: &[u8]) -> String {
    change_hash(target, &[mode.as_bytes(), content])
}

struct Input {
    path: std::path::PathBuf,
    bytes: InputBytes,
    size: u64,
    remaining: u64,
    mode: &'static str,
}

enum InputBytes {
    Regular(std::fs::File, named_file::Facts),
    Link(io::Cursor<Vec<u8>>),
}

impl Input {
    fn open(path: &Path) -> io::Result<Self> {
        let metadata = path.symlink_metadata()?;
        let (bytes, size, mode) = if metadata.is_symlink() {
            let target = named_file::read_link(path)?;
            let size = target.len() as u64;
            (InputBytes::Link(io::Cursor::new(target)), size, "120000")
        } else {
            let judged = named_file::inspect(path)?;
            let file = named_file::open_read(path)?;
            let facts = named_file::descriptor_facts(&file)?;
            if judged != facts {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let mode = if git_job::executable(&file.metadata()?) {
                "100755"
            } else {
                "100644"
            };
            (InputBytes::Regular(file, facts), facts.size, mode)
        };
        Ok(Self {
            path: path.to_path_buf(),
            bytes,
            size,
            remaining: size,
            mode,
        })
    }

    fn probe(&mut self, chunk: &mut [u8]) -> io::Result<usize> {
        let limit = (chunk.len() as u64).min(self.remaining) as usize;
        let mut filled = 0;
        while filled < limit {
            filled += self.read(&mut chunk[filled..limit])?;
        }
        Ok(filled)
    }

    fn read(&mut self, chunk: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            return Ok(0);
        }
        let limit = (chunk.len() as u64).min(self.remaining) as usize;
        let size = match &mut self.bytes {
            InputBytes::Regular(file, _) => file.read(&mut chunk[..limit])?,
            InputBytes::Link(target) => target.read(&mut chunk[..limit])?,
        };
        if size == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.remaining -= size as u64;
        Ok(size)
    }

    fn verify(&self) -> io::Result<()> {
        if let InputBytes::Regular(file, facts) = &self.bytes {
            if named_file::descriptor_facts(file)? != *facts
                || named_file::inspect(&self.path)? != *facts
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct LineCount {
    complete: u64,
    unterminated: bool,
}

impl LineCount {
    fn count(&mut self, bytes: &[u8]) {
        if let Some(last) = bytes.last() {
            self.complete += bytes.iter().filter(|&&byte| byte == b'\n').count() as u64;
            self.unterminated = *last != b'\n';
        }
    }

    fn total(&self) -> u64 {
        self.complete + u64::from(self.unterminated)
    }
}

#[derive(Default)]
struct Addition {
    lines: LineCount,
    body: Patch,
}

impl Addition {
    fn push(&mut self, bytes: &[u8]) {
        let mut start_line = !self.lines.unterminated;
        for line in bytes.split_inclusive(|&byte| byte == b'\n') {
            if start_line {
                self.body.push(b"+");
            }
            self.body.push(line);
            start_line = line.ends_with(b"\n");
        }
        self.lines.count(bytes);
    }
}

#[derive(Default)]
struct Patch {
    prefix: Vec<u8>,
    bytes: u64,
}

struct Rendered {
    binary: bool,
    from_commit: Option<String>,
    to_commit: Option<String>,
}

impl Patch {
    fn push(&mut self, bytes: &[u8]) {
        self.bytes += bytes.len() as u64;
        let retained = bytes.len().min(PATCH_LIMIT - self.prefix.len());
        self.prefix.extend_from_slice(&bytes[..retained]);
    }

    fn finish(mut self, target: &Target, hash: String, rendered: Rendered) -> ChangeOpenResult {
        let omitted = rendered.binary || target.kind == ChangeKind::Submodule;
        let truncated = !omitted && self.bytes > self.prefix.len() as u64;
        if truncated {
            let end = self
                .prefix
                .iter()
                .rposition(|&byte| byte == b'\n')
                .map_or(0, |offset| offset + 1);
            self.prefix.truncate(end);
        }
        ChangeOpenResult::Ready {
            path: target.path.to_string_lossy().into_owned(),
            kind: target.kind,
            patch: (!omitted).then(|| String::from_utf8_lossy(&self.prefix).into_owned()),
            bytes: if omitted { 0 } else { self.bytes },
            truncated,
            hash,
            binary: rendered.binary,
            from_commit: rendered.from_commit,
            to_commit: rendered.to_commit,
            age_ms: None,
            retry_ms: None,
        }
    }
}

pub(super) fn quoted(prefix: &str, path: &Path) -> String {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes
        .iter()
        .all(|&byte| matches!(byte, b' '..=b'~') && !matches!(byte, b'"' | b'\\'))
    {
        return format!("{prefix}{}", path.display());
    }
    let mut result = format!("\"{prefix}");
    for &byte in bytes {
        match byte {
            b'"' => result.push_str("\\\""),
            b'\\' => result.push_str("\\\\"),
            b'\t' => result.push_str("\\t"),
            b'\n' => result.push_str("\\n"),
            b'\r' => result.push_str("\\r"),
            0x07 => result.push_str("\\a"),
            0x08 => result.push_str("\\b"),
            0x0b => result.push_str("\\v"),
            0x0c => result.push_str("\\f"),
            b' '..=b'~' => result.push(char::from(byte)),
            _ => result.push_str(&format!("\\{byte:03o}")),
        }
    }
    result.push('"');
    result
}
