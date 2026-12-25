//! Writes one line of a settings file that git does not carry.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::password_request::{wipe, Password, SecretBytes};

const MAX_BYTES: usize = 1024 * 1024;

pub(crate) struct Plan {
    pub file: PathBuf,
    pub project: PathBuf,
    pub replaces: bool,
    pub creates: bool,
    requested: PathBuf,
    cwd: PathBuf,
    name: String,
    checkout: Option<PathBuf>,
    folder: (u64, u64),
    existing: Option<Existing>,
    edit: Edit,
}

impl std::fmt::Debug for Plan {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Plan")
            .field("file", &self.file)
            .field("project", &self.project)
            .field("replaces", &self.replaces)
            .field("creates", &self.creates)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    FileName,
    VariableName,
    OutsideProject,
    MissingFolder,
    NotRegular,
    NotUtf8,
    TooLarge,
    Duplicate,
    Multiline,
    Tracked,
    NotIgnored,
    GitUnavailable,
    Unreadable,
    IncompatibleValue,
}

#[derive(Debug)]
pub(crate) enum SaveError {
    Changed,
    Refused(Refusal),
    Io(io::Error),
}

impl std::fmt::Display for SaveError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Changed => formatter.write_str("the file changed"),
            Self::Refused(reason) => reason.fmt(formatter),
            Self::Io(error) => error.fmt(formatter),
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::FileName => "the file name is not allowed",
            Self::VariableName => "the name is not a variable name",
            Self::OutsideProject => "the file is outside the project",
            Self::MissingFolder => "the file's folder does not exist",
            Self::NotRegular => "the file is not a regular file",
            Self::NotUtf8 => "the file is not UTF-8",
            Self::TooLarge => "the file is larger than 1 MiB",
            Self::Duplicate => "the name is set on more than one line",
            Self::Multiline => "an assignment runs over several lines",
            Self::Tracked => "git tracks this file",
            Self::NotIgnored => "git does not ignore this file",
            Self::GitUnavailable => "git could not check this file",
            Self::Unreadable => "the file could not be read",
            Self::IncompatibleValue => "shell and Node cannot read this value the same way",
        })
    }
}

pub(crate) fn plan(requested: &Path, name: &str, cwd: &Path) -> Result<Plan, Refusal> {
    if !settings_name(requested) {
        return Err(Refusal::FileName);
    }
    if !variable_name(name.as_bytes()) || name.len() > 64 {
        return Err(Refusal::VariableName);
    }
    let working_dir = cwd.canonicalize().map_err(|_| Refusal::MissingFolder)?;
    let checkout = git_root(&working_dir)?;
    let project = checkout.as_deref().unwrap_or(&working_dir);
    let (file, metadata) = resolve_destination(working_dir.join(requested), project)?;
    if file.to_str().is_none() {
        return Err(Refusal::NotUtf8);
    }
    if metadata.as_ref().is_some_and(|seen| !seen.is_file()) {
        return Err(Refusal::NotRegular);
    }
    let folder = file.parent().ok_or(Refusal::MissingFolder)?;
    let destination_checkout = if folder == working_dir {
        checkout.clone()
    } else {
        git_root(folder)?
    };
    if let Some(root) = &destination_checkout {
        check_git(root, &file, metadata.is_none())?;
    }
    if !settings_name(&file) {
        return Err(Refusal::FileName);
    }
    let folder = fs::metadata(folder).map_err(|_| Refusal::MissingFolder)?;
    let existing = metadata
        .map(|metadata| read_existing(&file, metadata))
        .transpose()?;
    let content = existing
        .as_ref()
        .map_or(&[][..], |file| file.content.bytes());
    let edit = find_edit(content, name.as_bytes())?;
    Ok(Plan {
        file,
        project: project.to_path_buf(),
        replaces: matches!(edit, Edit::Replace { .. }),
        creates: existing.is_none(),
        requested: requested.to_path_buf(),
        cwd: cwd.to_path_buf(),
        name: name.to_owned(),
        checkout: destination_checkout,
        folder: (folder.dev(), folder.ino()),
        existing,
        edit,
    })
}

fn settings_name(file: &Path) -> bool {
    let Some(name) = file.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    (name.ends_with(".env")
        || name.starts_with(".env.")
        || name == ".dev.vars"
        || name.starts_with(".dev.vars."))
        && ![".example", ".sample", ".template", ".dist"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

fn resolve_destination(
    mut path: PathBuf,
    project: &Path,
) -> Result<(PathBuf, Option<fs::Metadata>), Refusal> {
    for _ in 0..40 {
        let name = path.file_name().ok_or(Refusal::OutsideProject)?;
        let folder = path.parent().ok_or(Refusal::MissingFolder)?;
        let folder = folder.canonicalize().map_err(|error| match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => Refusal::MissingFolder,
            _ => Refusal::Unreadable,
        })?;
        if !folder.starts_with(project) {
            return Err(Refusal::OutsideProject);
        }
        if !folder.is_dir() {
            return Err(Refusal::MissingFolder);
        }
        let file = folder.join(name);
        match fs::symlink_metadata(&file) {
            Ok(metadata) if metadata.is_symlink() => {
                path = folder.join(fs::read_link(file).map_err(|_| Refusal::Unreadable)?);
            }
            Ok(metadata) => {
                // On a case-insensitive volume the requested spelling need
                // not be the index entry's spelling.
                let file = file.canonicalize().map_err(|_| Refusal::Unreadable)?;
                if !file.starts_with(project) {
                    return Err(Refusal::OutsideProject);
                }
                return Ok((file, Some(metadata)));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((file, None)),
            Err(_) => return Err(Refusal::Unreadable),
        }
    }
    Err(Refusal::Unreadable)
}

fn git_command(cwd: &Path) -> Command {
    let mut git = crate::noninteractive_process::command("git");
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            git.env_remove(key);
        }
    }
    git.env("LC_ALL", "C")
        .args([
            "--no-optional-locks",
            "--no-pager",
            "-c",
            "core.fsmonitor=false",
            "-C",
        ])
        .arg(cwd)
        .stdin(Stdio::null());
    git
}

fn git_root(cwd: &Path) -> Result<Option<PathBuf>, Refusal> {
    match git_command(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()
    {
        Ok(output) if output.status.success() => {
            let path = output
                .stdout
                .strip_suffix(b"\n")
                .ok_or(Refusal::GitUnavailable)?;
            let path = Path::new(OsStr::from_bytes(path));
            if !path.is_absolute() {
                return Err(Refusal::GitUnavailable);
            }
            let root = path.canonicalize().map_err(|_| Refusal::GitUnavailable)?;
            if !cwd.starts_with(&root) {
                return Err(Refusal::GitUnavailable);
            }
            Ok(Some(root))
        }
        Ok(output) if output.stderr.starts_with(b"fatal: not a git repository") => no_checkout(cwd),
        Err(error) if error.kind() == io::ErrorKind::NotFound => no_checkout(cwd),
        _ => Err(Refusal::GitUnavailable),
    }
}

fn check_git(root: &Path, file: &Path, missing: bool) -> Result<(), Refusal> {
    require_untracked(root, file, missing)?;
    // An independent nested repository does not remove an existing entry
    // from an enclosing checkout. Only the closest repository's ignore
    // rules apply, but no enclosing index can already carry the file.
    let mut checkout = root.to_path_buf();
    while let Some(parent) = checkout.parent() {
        let Some(outer) = git_root(parent)? else {
            break;
        };
        require_untracked(&outer, file, missing)?;
        checkout = outer;
    }
    require_ignored(root, file)
}

fn no_checkout(cwd: &Path) -> Result<Option<PathBuf>, Refusal> {
    // A broken checkout or an unavailable git in one must not be mistaken
    // for a directory where the Git policy does not apply.
    for folder in cwd.ancestors() {
        if !matches!(fs::symlink_metadata(folder.join(".git")), Err(error) if error.kind() == io::ErrorKind::NotFound)
        {
            return Err(Refusal::GitUnavailable);
        }
    }
    Ok(None)
}

fn require_untracked(root: &Path, file: &Path, missing: bool) -> Result<(), Refusal> {
    let relative = file
        .strip_prefix(root)
        .map_err(|_| Refusal::GitUnavailable)?;
    let mut query = OsString::from(":(literal)");
    if missing {
        let config = git_command(root)
            .args(["config", "--bool", "--get", "core.ignoreCase"])
            .output()
            .map_err(|_| Refusal::GitUnavailable)?;
        match config.status.code() {
            Some(0) if config.stdout == b"true\n" => query = OsString::from(":(literal,icase)"),
            Some(0 | 1) => (),
            _ => return Err(Refusal::GitUnavailable),
        }
    }
    query.push(relative);
    match git_status(
        git_command(root)
            .args(["ls-files", "--error-unmatch", "--"])
            .arg(query),
    )? {
        0 => Err(Refusal::Tracked),
        1 => Ok(()),
        _ => Err(Refusal::GitUnavailable),
    }
}

#[derive(Debug)]
struct Existing {
    version: Version,
    content: SecretBytes,
}

impl PartialEq for Existing {
    fn eq(&self, other: &Self) -> bool {
        self.version == other.version && self.content.bytes() == other.content.bytes()
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Version {
    device: u64,
    inode: u64,
    mode: u32,
    changed: (i64, i64),
    modified: (i64, i64),
}

impl From<fs::Metadata> for Version {
    fn from(metadata: fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            mode: metadata.mode() & 0o7777,
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
        }
    }
}

fn read_existing(path: &Path, metadata: fs::Metadata) -> Result<Existing, Refusal> {
    if metadata.len() > MAX_BYTES as u64 {
        return Err(Refusal::TooLarge);
    }
    let mut content = SecretBytes::with_capacity(metadata.len() as usize);
    let version = Version::from(metadata);
    // A changed path must not make the read block on a pipe or follow a
    // newly introduced symlink.
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| Refusal::Unreadable)?;
    let opened = file.metadata().map_err(|_| Refusal::Unreadable)?;
    if !opened.is_file() || Version::from(opened) != version {
        return Err(Refusal::Unreadable);
    }
    let mut reader = (&file).take(MAX_BYTES as u64 + 1);
    let mut buffer = [0; 8192];
    let result = loop {
        match reader.read(&mut buffer) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                if content.write_all(&buffer[..n]).is_err() {
                    break Err(Refusal::Unreadable);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
            Err(_) => break Err(Refusal::Unreadable),
        }
    };
    wipe(&mut buffer);
    result?;
    if content.bytes().len() > MAX_BYTES {
        return Err(Refusal::TooLarge);
    }
    if file.metadata().map(Version::from).ok().as_ref() != Some(&version) {
        return Err(Refusal::Unreadable);
    }
    std::str::from_utf8(content.bytes()).map_err(|_| Refusal::NotUtf8)?;
    Ok(Existing { version, content })
}

#[derive(Debug)]
enum Edit {
    Replace {
        start: usize,
        end: usize,
        export: bool,
        crlf: bool,
    },
    Append {
        before: &'static [u8],
        after: &'static [u8],
    },
}

fn variable_name(name: &[u8]) -> bool {
    name.split_first().is_some_and(|(&first, rest)| {
        (first.is_ascii_alphabetic() || first == b'_') && rest.iter().copied().all(name_byte)
    })
}

fn name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn horizontal_space(mut bytes: &[u8]) -> &[u8] {
    while let [b' ' | b'\t', rest @ ..] = bytes {
        bytes = rest;
    }
    bytes
}

enum ValueEnd {
    Line,
    Comment(usize),
    Continued,
}

fn find_edit(content: &[u8], name: &[u8]) -> Result<Edit, Refusal> {
    let mut replacement = None;
    let mut position = 0;
    let mut ending: &[u8] = b"\n";
    let mut quotes = Vec::new();
    let mut continued = false;
    for physical in content.split_inclusive(|&byte| byte == b'\n') {
        let lf = physical.ends_with(b"\n");
        let crlf = physical.ends_with(b"\r\n");
        let line = &physical[..physical.len() - usize::from(lf) - usize::from(crlf)];
        if lf {
            ending = if crlf { b"\r\n" } else { b"\n" };
        }
        if continued {
            continued = matches!(value_end(line, &mut quotes), ValueEnd::Continued);
        } else if let Some((key, value, prefix, export)) = assignment(line) {
            let value_end = value_end(value, &mut quotes);
            continued = matches!(value_end, ValueEnd::Continued);
            if key == name {
                if continued {
                    return Err(Refusal::Multiline);
                }
                if replacement.is_some() {
                    return Err(Refusal::Duplicate);
                }
                let (end, crlf) = match value_end {
                    ValueEnd::Comment(start) => (
                        line.len() - value.len() + value[..start].trim_ascii_end().len(),
                        false,
                    ),
                    _ => (line.len(), crlf),
                };
                replacement = Some(Edit::Replace {
                    start: position + prefix,
                    end: position + end,
                    export,
                    crlf,
                });
            }
        }
        position += physical.len();
    }
    if let Some(replacement) = replacement {
        return Ok(replacement);
    }
    if continued {
        return Err(Refusal::Multiline);
    }
    let unterminated = !content.is_empty() && !content.ends_with(b"\n");
    Ok(Edit::Append {
        before: if unterminated { ending } else { b"" },
        after: if unterminated { b"" } else { ending },
    })
}

// Return the key, its value, and how much of the assignment's prefix can be
// copied unchanged. Node recognizes export followed by a literal space.
fn assignment(line: &[u8]) -> Option<(&[u8], &[u8], usize, bool)> {
    let text = horizontal_space(line);
    let mut words = text;
    let mut export = false;
    if let Some(rest) = text.strip_prefix(b"export") {
        if matches!(rest.first(), Some(b' ' | b'\t')) {
            words = horizontal_space(rest);
            export = !rest.starts_with(b" ");
        }
    }
    let end = words.iter().position(|&byte| !name_byte(byte))?;
    let (key, rest) = words.split_at(end);
    let value = horizontal_space(rest).strip_prefix(b"=")?;
    let prefix = line.len() - if export { text.len() } else { words.len() };
    variable_name(key).then_some((key, value, prefix, export))
}

fn value_end(mut value: &[u8], scopes: &mut Vec<u8>) -> ValueEnd {
    let length = value.len();
    let mut word_start = false;
    while let Some((&byte, rest)) = value.split_first() {
        value = rest;
        let top = scopes.last().copied();
        if top == Some(b'\'') {
            if byte == b'\'' {
                scopes.pop();
            }
        } else if byte == b'\\' {
            let Some((_, rest)) = value.split_first() else {
                return ValueEnd::Continued;
            };
            value = rest;
        } else if Some(byte) == top {
            scopes.pop();
        } else if top != Some(b'`') {
            let shell_word = top != Some(b'"');
            match byte {
                b'#' if word_start && !matches!(top, Some(b'"' | b'}')) => {
                    if scopes.is_empty() {
                        return ValueEnd::Comment(length - value.len() - 1);
                    }
                    break;
                }
                b'\'' | b'"' if shell_word => scopes.push(byte),
                b'`' => scopes.push(byte),
                b'$' if value.starts_with(b"(") => {
                    scopes.push(b')');
                    value = &value[1..];
                }
                b'$' if value.starts_with(b"{") => {
                    scopes.push(b'}');
                    value = &value[1..];
                }
                b'(' if top == Some(b')') => scopes.push(b')'),
                _ => (),
            }
        }
        word_start = matches!(byte, b' ' | b'\t');
    }
    if scopes.is_empty() {
        ValueEnd::Line
    } else {
        ValueEnd::Continued
    }
}

pub(crate) fn commit(plan: &Plan, name: &str, value: &Password) -> Result<(), SaveError> {
    let current = self::plan(&plan.requested, name, &plan.cwd).map_err(|_| SaveError::Changed)?;
    if name != plan.name
        || current.file != plan.file
        || current.project != plan.project
        || current.checkout != plan.checkout
        || current.folder != plan.folder
        || current.existing != plan.existing
    {
        return Err(SaveError::Changed);
    }
    let content = current
        .existing
        .as_ref()
        .map_or(&[][..], |file| file.content.bytes());
    let (head, tail, before, after, export, crlf) = match current.edit {
        Edit::Replace {
            start,
            end,
            export,
            crlf,
        } => (
            &content[..start],
            &content[end..],
            &[][..],
            &[][..],
            export,
            crlf,
        ),
        Edit::Append { before, after } => {
            (content, &[][..], before, after, false, after == b"\r\n")
        }
    };
    let bytes = value.bytes();
    let quote = value_quote(bytes).map_err(SaveError::Refused)?;
    let mut line = SecretBytes::with_capacity(name.len() + bytes.len() + 12);
    for part in [
        before,
        if export { b"export " } else { b"" },
        name.as_bytes(),
        b"=",
        quote,
        bytes,
        quote,
        // Otherwise a POSIX shell takes the CR before LF as part of the value.
        if crlf { b" #" } else { b"" },
        after,
    ] {
        line.write_all(part).map_err(SaveError::Io)?;
    }
    if head.len() + line.bytes().len() + tail.len() > MAX_BYTES {
        return Err(SaveError::Refused(Refusal::TooLarge));
    }
    let mode = current
        .existing
        .as_ref()
        .map_or(0o600, |file| file.version.mode);
    replace(&current.file, mode, &[head, line.bytes(), tail]).map_err(SaveError::Io)
}

fn value_quote(bytes: &[u8]) -> Result<&'static [u8], Refusal> {
    if bytes
        .iter()
        .all(|&byte| byte.is_ascii_alphanumeric() || b"_./+=:@%,-".contains(&byte))
    {
        Ok(b"")
    } else if !bytes.contains(&b'\'') {
        Ok(b"'")
    } else if bytes.iter().any(|byte| b"\\\"$`".contains(byte)) {
        // The backslashes needed inside shell double quotes are not decoded
        // the same way by Node's dotenv reader.
        Err(Refusal::IncompatibleValue)
    } else {
        Ok(b"\"")
    }
}

fn replace(path: &Path, mode: u32, parts: &[&[u8]]) -> io::Result<()> {
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(io::Error::other)?;
    let temporary =
        path.with_file_name(format!(".settings-{:032x}.tmp", u128::from_ne_bytes(nonce)));
    let mut staged = crate::platform::create_private_state_file(&temporary)?;
    let result = (|| {
        for part in parts {
            staged.write_all(part)?;
        }
        staged.set_permissions(fs::Permissions::from_mode(mode))?;
        if staged.metadata()?.mode() & 0o7777 != mode {
            return Err(io::Error::other("the file mode could not be preserved"));
        }
        staged.sync_all()?;
        crate::platform::replace_file(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

fn require_ignored(root: &Path, file: &Path) -> Result<(), Refusal> {
    let relative = file
        .strip_prefix(root)
        .map_err(|_| Refusal::GitUnavailable)?;
    // check-ignore rejects --literal-pathspecs. The leading ./ prevents a
    // colon in the first component from being interpreted as pathspec magic.
    match git_status(
        git_command(root)
            .args(["check-ignore", "--quiet", "--"])
            .arg(Path::new(".").join(relative)),
    )? {
        0 => Ok(()),
        1 => Err(Refusal::NotIgnored),
        _ => Err(Refusal::GitUnavailable),
    }
}

fn git_status(git: &mut Command) -> Result<i32, Refusal> {
    git.stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()
        .and_then(|status| status.code())
        .ok_or(Refusal::GitUnavailable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::process::Output;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "settings-save-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&dir).unwrap();
            Self(dir.canonicalize().unwrap())
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fixture_git(dir: &Path, args: &[&str]) -> Output {
        let mut git = Command::new("git");
        for (key, _) in std::env::vars_os() {
            if key.as_encoded_bytes().starts_with(b"GIT_") {
                git.env_remove(key);
            }
        }
        let output = git
            .env("GIT_EDITOR", "true")
            .args(["-c", "core.editor=true", "-C"])
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        output
    }

    #[test]
    fn git_verdict_uses_the_real_destination() {
        let dir = TestDir::new();
        let outside = TestDir::new();
        fixture_git(&dir.0, &["init", "-q"]);
        fs::write(dir.0.join(".gitignore"), ".env.*\n!*.visible.env\n").unwrap();
        fs::write(dir.0.join("tracked.env"), "KEY=old\n").unwrap();
        fixture_git(&dir.0, &["add", "--", "tracked.env"]);
        symlink("tracked.env", dir.0.join(".env.link")).unwrap();
        symlink(outside.0.join(".env"), dir.0.join(".env.out")).unwrap();
        symlink(".env.target", dir.0.join(".env.dangling")).unwrap();
        for (file, message) in [
            ("tracked.env", "git tracks this file"),
            ("some.visible.env", "git does not ignore this file"),
            (".env.link", "git tracks this file"),
            (".env.out", "the file is outside the project"),
            ("absent/.env", "the file's folder does not exist"),
        ] {
            let refusal = plan(Path::new(file), "KEY", &dir.0).unwrap_err();
            assert_eq!(format!("{refusal}"), message, "{file}");
        }
        let planned = plan(Path::new(".env.dangling"), "KEY", &dir.0).unwrap();
        assert_eq!(planned.file, dir.0.join(".env.target"));
        assert!(planned.creates);
    }

    #[test]
    fn refuses_unsuitable_files_and_assignments() {
        let dir = TestDir::new();
        fs::create_dir(dir.0.join(".env.folder")).unwrap();
        let fifo = Command::new("mkfifo")
            .arg(dir.0.join(".env.fifo"))
            .status()
            .unwrap();
        assert!(fifo.success());
        fs::write(dir.0.join(".env.encoding"), [0xff]).unwrap();
        fs::File::create(dir.0.join(".env.big"))
            .unwrap()
            .set_len(1024 * 1024 + 1)
            .unwrap();
        fs::write(dir.0.join(".env.twice"), " KEY=a\nexport KEY = b\n").unwrap();
        for (file, text) in [
            (".env.quoted", "export KEY='first\nsecond'\n"),
            (".env.backticks", "KEY=\x60first\nsecond\x60\n"),
            (".env.continued", "KEY=first\\\nsecond\n"),
            (".env.expansion", "KEY=\"${OTHER:-first\nsecond}\"\n"),
            (".env.substitution", "KEY=$(printf x\nprintf y)\n"),
        ] {
            fs::write(dir.0.join(file), text).unwrap();
        }
        for (file, message) in [
            (".env.folder", "the file is not a regular file"),
            (".env.fifo", "the file is not a regular file"),
            (".env.encoding", "the file is not UTF-8"),
            (".env.big", "the file is larger than 1 MiB"),
            (".env.twice", "the name is set on more than one line"),
            (".env.quoted", "an assignment runs over several lines"),
            (".env.backticks", "an assignment runs over several lines"),
            (".env.continued", "an assignment runs over several lines"),
            (".env.expansion", "an assignment runs over several lines"),
            (".env.substitution", "an assignment runs over several lines"),
        ] {
            let refusal = plan(Path::new(file), "KEY", &dir.0).unwrap_err();
            assert_eq!(refusal.to_string(), message, "{file}");
        }
        fixture_git(&dir.0, &["init", "-q"]);
        fs::write(dir.0.join(".git/config"), "[broken section\n").unwrap();
        assert_eq!(
            plan(Path::new(".env"), "KEY", &dir.0)
                .unwrap_err()
                .to_string(),
            "git could not check this file"
        );
    }

    fn password(word: &str) -> Password {
        let json = serde_json::value::to_raw_value(word).unwrap();
        Password::from_json(&json).unwrap()
    }

    fn initialized_checkout(dir: &Path) {
        fixture_git(dir, &["init", "-q", "-b", "main"]);
        fixture_git(dir, &["config", "--local", "user.name", "Fixture"]);
        fixture_git(
            dir,
            &["config", "--local", "user.email", "fixture@example.invalid"],
        );
        fixture_git(
            dir,
            &["commit", "--no-gpg-sign", "--allow-empty", "-qm", "initial"],
        );
    }

    #[test]
    fn nested_repositories_and_linked_worktrees_use_their_own_git_rules() {
        let outer = TestDir::new();
        let origin = TestDir::new();
        initialized_checkout(&outer.0);
        initialized_checkout(&origin.0);
        fs::write(outer.0.join(".gitignore"), ".env\n").unwrap();
        let nested = outer.0.join("nested");
        fs::create_dir(&nested).unwrap();
        let recorded = nested.join("recorded.env");
        fs::write(&recorded, "KEY=old\n").unwrap();
        fixture_git(&outer.0, &["add", "--", "nested/recorded.env"]);
        initialized_checkout(&nested);
        assert_eq!(
            plan(Path::new("nested/.env"), "KEY", &outer.0).unwrap_err(),
            Refusal::NotIgnored
        );
        fs::write(nested.join(".gitignore"), ".env\nrecorded.env\n").unwrap();
        assert!(plan(Path::new("nested/.env"), "KEY", &outer.0).is_ok());
        assert_eq!(
            plan(&recorded, "KEY", &nested).unwrap_err(),
            Refusal::Tracked
        );

        fixture_git(&outer.0, &["worktree", "add", "--detach", "-q", "linked"]);
        let linked = outer.0.join("linked");
        fs::write(linked.join(".gitignore"), ".env\n").unwrap();
        assert_eq!(
            plan(Path::new(".env"), "KEY", &linked).unwrap().project,
            linked
        );
        fs::write(linked.join(".env"), "KEY=old\n").unwrap();
        fixture_git(&linked, &["add", "-f", "--", ".env"]);
        assert_eq!(
            plan(Path::new("linked/.env"), "KEY", &outer.0).unwrap_err(),
            Refusal::Tracked
        );

        fixture_git(
            &outer.0,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                origin.0.to_str().unwrap(),
                "sub",
            ],
        );
        let sub = outer.0.join("sub");
        fs::write(sub.join(".gitignore"), ".env\n").unwrap();
        assert_eq!(plan(Path::new(".env"), "KEY", &sub).unwrap().project, sub);
        assert!(plan(Path::new("sub/.env"), "KEY", &outer.0).is_ok());
        fs::write(sub.join(".env"), "KEY=old\n").unwrap();
        fixture_git(&sub, &["add", "-f", "--", ".env"]);
        assert_eq!(
            plan(Path::new("sub/.env"), "KEY", &outer.0).unwrap_err(),
            Refusal::Tracked
        );
    }

    #[test]
    fn inherited_git_variables_cannot_change_the_verdict() {
        const FIXTURE: &str = "HERDR_TEST_SETTINGS_CHECKOUT";
        const NO_GIT: &str = "HERDR_TEST_SETTINGS_NO_GIT";
        if let Some(dir) = std::env::var_os(FIXTURE) {
            let dir = Path::new(&dir);
            if std::env::var_os(NO_GIT).is_some() {
                assert_eq!(
                    plan(Path::new(".env"), "KEY", dir).unwrap_err(),
                    Refusal::GitUnavailable
                );
                return;
            }
            assert_eq!(
                plan(Path::new("tracked.env"), "KEY", dir).unwrap_err(),
                Refusal::Tracked
            );
            assert!(plan(Path::new(".env"), "KEY", dir).is_ok());
            return;
        }
        let dir = TestDir::new();
        let other = TestDir::new();
        fixture_git(&dir.0, &["init", "-q"]);
        fixture_git(&other.0, &["init", "-q"]);
        fs::write(dir.0.join(".gitignore"), ".env\n").unwrap();
        fs::write(dir.0.join("tracked.env"), "KEY=old\n").unwrap();
        fixture_git(&dir.0, &["add", "--", "tracked.env"]);
        fs::write(other.0.join(".env"), "KEY=old\n").unwrap();
        fixture_git(&other.0, &["add", "--", ".env"]);
        let output = run_self("inherited_git_variables_cannot_change_the_verdict")
            .env(FIXTURE, &dir.0)
            .env("GIT_DIR", other.0.join(".git"))
            .env("GIT_WORK_TREE", &other.0)
            .env("GIT_INDEX_FILE", other.0.join(".git/index"))
            .output()
            .unwrap();
        assert!(output.status.success(), "git environment child: {output:?}");
        let output = run_self("inherited_git_variables_cannot_change_the_verdict")
            .env(FIXTURE, &dir.0)
            .env(NO_GIT, "1")
            .env("PATH", other.0.as_os_str())
            .output()
            .unwrap();
        assert!(output.status.success(), "missing git child: {output:?}");
    }

    #[test]
    fn ignored_spelling_of_a_tracked_path_is_still_refused() {
        let dir = TestDir::new();
        fixture_git(&dir.0, &["init", "-q"]);
        fixture_git(&dir.0, &["config", "--local", "core.ignoreCase", "true"]);
        fs::write(dir.0.join(".gitignore"), "mixed.env\n").unwrap();
        let tracked = dir.0.join("Mixed.env");
        fs::write(&tracked, "KEY=old\n").unwrap();
        fixture_git(&dir.0, &["add", "-f", "--", "Mixed.env"]);
        let spelling = dir.0.join("mixed.env");
        if spelling.exists() {
            assert_eq!(
                plan(&spelling, "KEY", &dir.0).unwrap_err(),
                Refusal::Tracked
            );
        }
        fs::remove_file(tracked).unwrap();
        assert_eq!(
            plan(&spelling, "KEY", &dir.0).unwrap_err(),
            Refusal::Tracked
        );
    }

    fn run_self(test: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", &format!("secret::save::tests::{test}")]);
        command
    }

    #[test]
    fn both_consumers_get_the_same_value_or_the_save_is_refused() {
        const NAME: &str = "HERDR_SAVE_FIXTURE";
        let dir = TestDir::new();
        let path = dir.0.join(".env");
        let has_node = match Command::new("node")
            .args(["-e", "if (!process.loadEnvFile) process.exit(1)"])
            .status()
        {
            Ok(status) => status.success(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => panic!("could not check for Node: {error}"),
        };
        let safe = [
            "plain_A9",
            "./+=:@%,-",
            " two words ",
            "a#b",
            "a'b",
            "a\"b",
            "$X",
            "a\\b",
            "a=b",
            "a`b",
            "a \\ # \" $ = b",
        ];
        for (index, ending) in ["\n", "\r\n", ""].into_iter().enumerate() {
            for (slot, part) in safe.iter().enumerate() {
                let value = format!("case{index}{slot}:{part}");
                fs::write(&path, format!("export {NAME}=old{ending}")).unwrap();
                let planned = plan(&path, NAME, &dir.0).unwrap();
                commit(&planned, NAME, &password(&value)).unwrap();
                let shell = Command::new("/bin/sh")
                    .env_remove(NAME)
                    .args([
                        "-c",
                        ". \"$1\" && printf '%s' \"$HERDR_SAVE_FIXTURE\"",
                        "sh",
                    ])
                    .arg(&path)
                    .output()
                    .unwrap();
                assert!(
                    shell.status.success() && shell.stdout == value.as_bytes(),
                    "shell disagrees in case {index}/{slot}"
                );
                if has_node {
                    let node = Command::new("node")
                        .env_remove(NAME)
                        .args(["-e", "process.loadEnvFile(process.argv[1]); process.stdout.write(process.env.HERDR_SAVE_FIXTURE ?? '');"])
                        .arg(&path)
                        .output()
                        .unwrap();
                    assert!(
                        node.status.success() && node.stdout == value.as_bytes(),
                        "Node disagrees in case {index}/{slot}"
                    );
                }
            }
        }
        for part in ['\\', '"', '$', '`'] {
            let value = format!("case '{part}");
            let before = fs::read(&path).unwrap();
            let planned = plan(&path, NAME, &dir.0).unwrap();
            assert!(matches!(
                commit(&planned, NAME, &password(&value)),
                Err(SaveError::Refused(Refusal::IncompatibleValue))
            ));
            assert_eq!(fs::read(&path).unwrap(), before);
        }
    }

    #[test]
    fn a_changed_file_path_mode_or_git_verdict_stops_the_save() {
        let dir = TestDir::new();
        fixture_git(&dir.0, &["init", "-q"]);
        let ignore = dir.0.join(".gitignore");
        fs::write(&ignore, ".env.*\n").unwrap();
        let one = dir.0.join(".env.one");
        let two = dir.0.join(".env.two");
        let link = dir.0.join(".env.link");
        fs::write(&one, "KEY=old\n").unwrap();
        fs::write(&two, "KEY=old\n").unwrap();
        fs::set_permissions(&one, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&one, &link).unwrap();
        for change in ["content", "mode", "target", "tracked", "ignored"] {
            let existing = plan(&link, "KEY", &dir.0).unwrap();
            match change {
                "content" => fs::write(&one, "KEY=new\n").unwrap(),
                "mode" => fs::set_permissions(&one, fs::Permissions::from_mode(0o640)).unwrap(),
                "target" => {
                    fs::remove_file(&link).unwrap();
                    symlink(&two, &link).unwrap();
                }
                "tracked" => {
                    fixture_git(&dir.0, &["add", "-f", "--", ".env.two"]);
                }
                "ignored" => {
                    fs::write(&ignore, "").unwrap();
                }
                _ => unreachable!(),
            }
            let before = [fs::read(&one).unwrap(), fs::read(&two).unwrap()];
            let value = ["not", "written"].join("_");
            assert!(
                matches!(
                    commit(&existing, "KEY", &password(&value)),
                    Err(SaveError::Changed)
                ),
                "{change}"
            );
            assert_eq!(
                [fs::read(&one).unwrap(), fs::read(&two).unwrap()],
                before,
                "{change}"
            );
            if change == "tracked" {
                // Return the destination to an ignored state for the next plan.
                fixture_git(&dir.0, &["rm", "--cached", "--", ".env.two"]);
            }
        }
    }

    #[test]
    fn partial_write_leaves_the_old_file_and_no_staging_file() {
        use std::os::unix::process::CommandExt;

        const FIXTURE: &str = "HERDR_TEST_SETTINGS_WRITE_LIMIT";
        if let Some(dir) = std::env::var_os(FIXTURE) {
            let planned = plan(Path::new(".env"), "KEY", Path::new(&dir)).unwrap();
            let value = ["longer", "than", "the", "limit"].join("_");
            assert!(
                matches!(commit(&planned, "KEY", &password(&value)), Err(SaveError::Io(error)) if error.raw_os_error() == Some(libc::EFBIG))
            );
            return;
        }
        let dir = TestDir::new();
        let path = dir.0.join(".env");
        let old = b"KEY=old\nKEEP=this\n";
        fs::write(&path, old).unwrap();
        let mut child = run_self("partial_write_leaves_the_old_file_and_no_staging_file");
        child.env(FIXTURE, &dir.0);
        // SAFETY: only process-local, async-signal-safe libc calls run between
        // fork and exec. The parent keeps its normal file size limit.
        unsafe {
            child.pre_exec(|| {
                let limit = libc::rlimit {
                    rlim_cur: 16,
                    rlim_max: 16,
                };
                if libc::signal(libc::SIGXFSZ, libc::SIG_IGN) == libc::SIG_ERR
                    || libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let output = child.output().unwrap();
        assert!(output.status.success(), "write limit child: {output:?}");
        assert_eq!(fs::read(&path).unwrap(), old);
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn replaces_in_place_and_keeps_line_endings_and_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TestDir::new();
        let path = dir.0.join(".env");
        fs::write(
            &path,
            "NOTE='one\nKEY=inside\nend'\r\n export KEY=old\r\nOTHER=stay",
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let observed = plan(&path, "KEY", &dir.0).unwrap();
        assert!(observed.replaces);
        assert!(!observed.creates);
        let value = ["fresh", "value"].join("=");
        commit(&observed, "KEY", &password(&value)).unwrap();
        assert_eq!(
            fs::read(&path).unwrap(),
            format!("NOTE='one\nKEY=inside\nend'\r\n export KEY={value} #\r\nOTHER=stay")
                .as_bytes()
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );

        let observed = plan(&path, "ADDED", &dir.0).unwrap();
        assert!(!observed.replaces);
        commit(&observed, "ADDED", &password(&value)).unwrap();
        assert!(fs::read(&path)
            .unwrap()
            .ends_with(format!("OTHER=stay\r\nADDED={value}").as_bytes()));

        let new_path = dir.0.join(".dev.vars");
        let observed = plan(&new_path, "KEY", &dir.0).unwrap();
        assert!(observed.creates);
        commit(&observed, "KEY", &password(&value)).unwrap();
        assert_eq!(
            fs::read(&new_path).unwrap(),
            format!("KEY={value}\n").as_bytes()
        );
        assert_eq!(
            fs::metadata(&new_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn a_replaced_assignment_keeps_its_inline_comment() {
        let dir = TestDir::new();
        let path = dir.0.join(".env");
        fs::write(&path, "export KEY='old # text'  # keep this note\r\n").unwrap();
        let planned = plan(&path, "KEY", &dir.0).unwrap();
        let value = ["new", "word"].join("_");
        commit(&planned, "KEY", &password(&value)).unwrap();
        assert_eq!(
            fs::read(&path).unwrap(),
            format!("export KEY={value}  # keep this note\r\n").as_bytes()
        );
    }

    #[test]
    fn settings_file_names() {
        let dir = TestDir::new();
        for file in [
            ".env",
            ".env.prod",
            "local.env",
            ".dev.vars",
            ".dev.vars.prod",
        ] {
            let plan = plan(Path::new(file), "KEY", &dir.0).unwrap_or_else(|why| {
                panic!("expected {file} to be accepted: {why:?}");
            });
            assert_eq!(plan.file, dir.0.join(file));
            assert_eq!(plan.project, dir.0);
            assert!(plan.creates);
            assert!(!plan.replaces);
        }
        for file in [
            "env",
            "ENV",
            "vars",
            ".envrc",
            "local.env.bak",
            ".dev.vars2",
            ".env.example",
            ".env.sample",
            ".env.template",
            ".env.dist",
            ".dev.vars.example",
            ".dev.vars.sample",
            ".dev.vars.template",
            ".dev.vars.dist",
        ] {
            assert_eq!(
                plan(Path::new(file), "KEY", &dir.0).unwrap_err(),
                Refusal::FileName,
                "{file}"
            );
        }
    }
}
