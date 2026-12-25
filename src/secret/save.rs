//! Writes one line of a settings file that git does not carry.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{fchown, MetadataExt, OpenOptionsExt, PermissionsExt};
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
    PathEncoding,
    FileName,
    VariableName,
    OutsideProject,
    MissingFolder,
    NotRegular,
    NotUtf8,
    TooLarge,
    Duplicate,
    NonSimple(usize),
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
            Self::PathEncoding => "the path is not UTF-8",
            Self::FileName => "the file name is not allowed",
            Self::VariableName => "the name is not a variable name",
            Self::OutsideProject => "the file is outside the project",
            Self::MissingFolder => "the file's folder does not exist",
            Self::NotRegular => "the file is not a regular file",
            Self::NotUtf8 => "the file is not UTF-8",
            Self::TooLarge => "the file is larger than 1 MiB",
            Self::Duplicate => "the name is set on more than one line",
            Self::NonSimple(line) => {
                return write!(formatter, "line {line} is not a simple settings line");
            }
            Self::Tracked => "git tracks this file",
            Self::NotIgnored => "git does not ignore this file",
            Self::GitUnavailable => "git could not check this file",
            Self::Unreadable => "the file could not be read",
            Self::IncompatibleValue => "shell and Node cannot read this value the same way",
        })
    }
}

pub(crate) fn plan(requested: &Path, name: &str, cwd: &Path) -> Result<Plan, Refusal> {
    check_path_encoding(requested)?;
    check_path_encoding(cwd)?;
    if !settings_name(requested) {
        return Err(Refusal::FileName);
    }
    if !variable_name(name.as_bytes()) || name.len() > 64 {
        return Err(Refusal::VariableName);
    }
    let working_dir = cwd.canonicalize().map_err(|_| Refusal::MissingFolder)?;
    check_path_encoding(&working_dir)?;
    let checkout = git_root(&working_dir)?;
    let project = checkout.as_deref().unwrap_or(&working_dir);
    check_path_encoding(project)?;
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
        check_git(root, &file)?;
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
    let edit = find_edit(
        std::str::from_utf8(content).map_err(|_| Refusal::NotUtf8)?,
        name,
    )?;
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

fn check_path_encoding(path: &Path) -> Result<(), Refusal> {
    path.to_str().map(|_| ()).ok_or(Refusal::PathEncoding)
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
        check_path_encoding(&path)?;
        let name = path.file_name().ok_or(Refusal::OutsideProject)?;
        let folder = path.parent().ok_or(Refusal::MissingFolder)?;
        let folder = folder.canonicalize().map_err(|error| match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => Refusal::MissingFolder,
            _ => Refusal::Unreadable,
        })?;
        check_path_encoding(&folder)?;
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
                // Show the actual spelling on case-insensitive volumes.
                let file = file.canonicalize().map_err(|_| Refusal::Unreadable)?;
                check_path_encoding(&file)?;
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

fn check_git(root: &Path, file: &Path) -> Result<(), Refusal> {
    let relative = file
        .strip_prefix(root)
        .map_err(|_| Refusal::GitUnavailable)?;
    let mut query = OsString::from(":(literal,icase)");
    query.push(relative);
    match git_status(
        git_command(root)
            .args(["ls-files", "--error-unmatch", "--"])
            .arg(query),
    )? {
        0 => return Err(Refusal::Tracked),
        1 => (),
        _ => return Err(Refusal::GitUnavailable),
    }
    // check-ignore rejects literal pathspec magic. A leading ./ keeps a
    // colon in the path from being interpreted as magic.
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

struct Existing {
    version: Version,
    content: SecretBytes,
}

impl PartialEq for Existing {
    fn eq(&self, other: &Self) -> bool {
        self.version == other.version && self.content.bytes() == other.content.bytes()
    }
}

#[derive(PartialEq, Eq)]
struct Version {
    device: u64,
    inode: u64,
    mode: u32,
    uid: u32,
    gid: u32,
    changed: (i64, i64),
    modified: (i64, i64),
}

impl From<fs::Metadata> for Version {
    fn from(metadata: fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            mode: metadata.mode() & 0o7777,
            uid: metadata.uid(),
            gid: metadata.gid(),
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
    Ok(Existing { version, content })
}

enum Edit {
    Replace {
        start: usize,
        end: usize,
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

fn find_edit(content: &str, name: &str) -> Result<Edit, Refusal> {
    let mut replacement = None;
    let mut position = 0;
    let mut ending: &[u8] = b"\n";
    for (index, physical) in content.split_inclusive('\n').enumerate() {
        let crlf = physical.ends_with("\r\n");
        if physical.ends_with('\n') {
            ending = if crlf { b"\r\n" } else { b"\n" };
        }
        let line = physical
            .strip_suffix("\r\n")
            .or_else(|| physical.strip_suffix('\n'))
            .unwrap_or(physical);
        let statement = line.trim_start_matches([' ', '\t']);
        let invalid = || Refusal::NonSimple(index + 1);
        if statement.starts_with('\u{feff}') || statement.contains(['\r', '\0']) {
            return Err(invalid());
        }
        if !statement.is_empty() && !statement.starts_with('#') {
            let assignment = statement.strip_prefix("export ").unwrap_or(statement);
            let (key, value) = assignment
                .trim_start_matches([' ', '\t'])
                .split_once('=')
                .ok_or_else(invalid)?;
            if key.is_empty()
                || key
                    .chars()
                    .any(|c| c.is_whitespace() || "'\"`;&|<>()".contains(c))
            {
                return Err(invalid());
            }
            if key == name {
                let (value_len, comment) = simple_value(value).ok_or_else(invalid)?;
                if replacement.is_some() {
                    return Err(Refusal::Duplicate);
                }
                let start = position + line.len() - value.len();
                replacement = Some(Edit::Replace {
                    start,
                    end: start + value_len,
                    crlf: crlf && !comment,
                });
            } else if !simple_other_value(value, name) {
                return Err(invalid());
            }
        }
        position += physical.len();
    }
    if let Some(replacement) = replacement {
        return Ok(replacement);
    }
    let unterminated = !content.is_empty() && !content.ends_with('\n');
    Ok(Edit::Append {
        before: if unterminated { ending } else { b"" },
        after: if unterminated { b"" } else { ending },
    })
}

// Return the value's byte length and whether a comment follows it. Leave
// whitespace and comments in the file when replacing the value.
fn simple_value(value: &str) -> Option<(usize, bool)> {
    let end = if let Some(quote @ ('\'' | '"')) = value.chars().next() {
        let close = value[1..].find(quote)? + 1;
        if value[..close].ends_with('\\') {
            return None;
        }
        close + 1
    } else {
        let end = value.find([' ', '\t']).unwrap_or(value.len());
        let bare = &value[..end];
        if bare.ends_with('\\')
            || bare.contains(['\'', '"', '`', ';', '&', '|', '<', '>', '(', ')'])
        {
            return None;
        }
        end
    };
    let suffix = &value[end..];
    let comment = suffix.trim_start_matches([' ', '\t']);
    (comment.is_empty() || (comment.len() < suffix.len() && comment.starts_with('#')))
        .then_some((end, !comment.is_empty()))
}

fn simple_other_value(value: &str, name: &str) -> bool {
    if value.starts_with(['\'', '"']) {
        return simple_value(value).is_some();
    }
    let bare = value
        .match_indices([' ', '\t'])
        .find(|&(index, _)| value[index + 1..].starts_with('#'))
        .map_or(value, |(index, _)| &value[..index])
        .trim_end_matches([' ', '\t']);
    !bare.contains(['\'', '"', '`'])
        && !bare.ends_with('\\')
        && !bare
            .split(|c: char| c.is_whitespace() || ";&|<>()".contains(c))
            .any(|word| {
                word.strip_prefix(name)
                    .is_some_and(|rest| rest.starts_with('='))
            })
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
    let mut parts: Vec<&[u8]> = Vec::with_capacity(9);
    let (tail, crlf) = match current.edit {
        Edit::Replace { start, end, crlf } => {
            parts.push(&content[..start]);
            (&content[end..], crlf)
        }
        Edit::Append { before, after } => {
            parts.extend([content, before, name.as_bytes(), b"="]);
            (after, after == b"\r\n")
        }
    };
    let bytes = value.bytes();
    let quote = value_quote(bytes).map_err(SaveError::Refused)?;
    parts.extend([
        quote,
        bytes,
        quote,
        // Otherwise a POSIX shell takes the CR before LF as part of the value.
        if crlf { b" #" } else { b"" },
        tail,
    ]);
    if parts.iter().map(|part| part.len()).sum::<usize>() > MAX_BYTES {
        return Err(SaveError::Refused(Refusal::TooLarge));
    }
    let original = current.existing.as_ref().map(|file| &file.version);
    replace(&current.file, original, &parts).map_err(SaveError::Io)
}

fn value_quote(bytes: &[u8]) -> Result<&'static [u8], Refusal> {
    if bytes.ends_with(b"\\") {
        return Err(Refusal::IncompatibleValue);
    }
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

fn replace(path: &Path, original: Option<&Version>, parts: &[&[u8]]) -> io::Result<()> {
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(io::Error::other)?;
    let temporary =
        path.with_file_name(format!(".settings-{:032x}.tmp", u128::from_ne_bytes(nonce)));
    let mut staged = crate::platform::create_private_state_file(&temporary)?;
    let result = (|| {
        if let Some(original) = original {
            let current = staged.metadata()?;
            let uid = (current.uid() != original.uid).then_some(original.uid);
            let gid = (current.gid() != original.gid).then_some(original.gid);
            if uid.is_some() || gid.is_some() {
                fchown(&staged, uid, gid)?;
            }
        }
        for part in parts {
            staged.write_all(part)?;
        }
        let mode = original.map_or(0o600, |file| file.mode);
        staged.set_permissions(fs::Permissions::from_mode(mode))?;
        let current = staged.metadata()?;
        if current.mode() & 0o7777 != mode {
            return Err(io::Error::other("the file mode could not be preserved"));
        }
        if original.is_some_and(|seen| current.uid() != seen.uid || current.gid() != seen.gid) {
            return Err(io::Error::other(
                "the file owner or group could not be preserved",
            ));
        }
        staged.sync_all()?;
        crate::platform::replace_file(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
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

    const GIT_HOME: &str = "HERDR_TEST_SETTINGS_GIT_HOME";

    fn isolated_git_home(test: &str) -> Option<PathBuf> {
        if let Some(home) = std::env::var_os(GIT_HOME) {
            return Some(home.into());
        }
        let home = TestDir::new();
        fs::write(
            home.0.join(".gitconfig"),
            "[core]\n\texcludesFile = ~/global-ignore\n",
        )
        .unwrap();
        fs::write(home.0.join("global-ignore"), "").unwrap();
        let output = run_self(test)
            .env(GIT_HOME, &home.0)
            .env("HOME", &home.0)
            .env("XDG_CONFIG_HOME", &home.0)
            .output()
            .unwrap();
        assert!(output.status.success(), "isolated git test: {output:?}");
        None
    }

    fn fixture_git(dir: &Path, args: &[&str]) {
        let home = PathBuf::from(std::env::var_os(GIT_HOME).expect("isolated git home"));
        let output = git_command(dir)
            .env("GIT_EDITOR", "true")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"))
            .args(["-c", "core.editor=true"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }

    #[test]
    fn git_verdict_uses_the_real_destination() {
        if isolated_git_home("git_verdict_uses_the_real_destination").is_none() {
            return;
        }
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
        if isolated_git_home("refuses_unsuitable_files_and_assignments").is_none() {
            return;
        }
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
        fs::write(dir.0.join(".env.twice"), " KEY=a\nexport KEY=b\n").unwrap();
        for (file, message) in [
            (".env.folder", "the file is not a regular file"),
            (".env.fifo", "the file is not a regular file"),
            (".env.encoding", "the file is not UTF-8"),
            (".env.big", "the file is larger than 1 MiB"),
            (".env.twice", "the name is set on more than one line"),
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

    #[test]
    fn non_simple_settings_report_the_first_line_without_its_contents() {
        let dir = TestDir::new();
        let path = dir.0.join(".env");
        let mut failures = Vec::new();
        for (index, (body, bad_line)) in [
            (
                b"# header\napi.key='private\nKEY=inside\nend'\n".as_slice(),
                2,
            ),
            (b"A=one\nKEY=first SECOND=second\n", 2),
            (b"# header\nKEY=one\0two\n", 2),
            (b"# header\r\nKEY=one\rtwo\n", 2),
            (b"# header\nKEY=one\r", 2),
            (b"\xef\xbb\xbfKEY=one\n", 1),
            (b"# header\nKEY=one\\\ntwo\n", 2),
            (b"# header\nrun command\n", 2),
            (b"# header\nKEY='one' 'two'\n", 2),
            (b"# header\nKEY=one; run\n", 2),
            (b"# header\nexport OTHER=keep KEY=old\n", 2),
            (b"# header\nOTHER=1;KEY=old\n", 2),
            (b"# header\nOTHER=wide words `thing`\n", 2),
            (b"# header\nOTHER=wide words \\\n", 2),
        ]
        .into_iter()
        .enumerate()
        {
            fs::write(&path, body).unwrap();
            let actual = plan(&path, "KEY", &dir.0)
                .err()
                .map(|refusal| refusal.to_string());
            let expected = format!("line {bad_line} is not a simple settings line");
            if actual.as_deref() != Some(&expected) {
                failures.push((index, actual));
            }
        }
        assert!(
            failures.is_empty(),
            "incorrect refusal by case: {failures:?}"
        );
    }

    #[test]
    fn path_encoding_is_refused_before_other_file_checks() {
        let dir = TestDir::new();
        let path = Path::new(OsStr::from_bytes(b".env.\xff"));
        assert_eq!(
            plan(path, "KEY", &dir.0).unwrap_err().to_string(),
            "the path is not UTF-8"
        );

        let link = dir.0.join(".env");
        symlink(path, &link).unwrap();
        assert_eq!(
            plan(&link, "KEY", &dir.0).unwrap_err().to_string(),
            "the path is not UTF-8"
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
        if isolated_git_home("nested_repositories_and_linked_worktrees_use_their_own_git_rules")
            .is_none()
        {
            return;
        }
        let outer = TestDir::new();
        let origin = TestDir::new();
        initialized_checkout(&outer.0);
        initialized_checkout(&origin.0);
        fs::write(outer.0.join(".gitignore"), ".env\n").unwrap();
        let nested = outer.0.join("nested");
        fs::create_dir(&nested).unwrap();
        initialized_checkout(&nested);
        assert_eq!(
            plan(Path::new("nested/.env"), "KEY", &outer.0).unwrap_err(),
            Refusal::NotIgnored
        );
        fs::write(nested.join(".gitignore"), ".env\n").unwrap();
        assert!(plan(Path::new("nested/.env"), "KEY", &outer.0).is_ok());

        fixture_git(&outer.0, &["worktree", "add", "--detach", "-q", "linked"]);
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
        for child in ["linked", "sub"] {
            let checkout = outer.0.join(child);
            let file = checkout.join(".env");
            fs::write(checkout.join(".gitignore"), ".env\n").unwrap();
            assert_eq!(plan(&file, "KEY", &checkout).unwrap().project, checkout);
            assert!(plan(&file, "KEY", &outer.0).is_ok());
            fs::write(&file, "KEY=old\n").unwrap();
            fixture_git(&checkout, &["add", "-f", "--", ".env"]);
            assert_eq!(plan(&file, "KEY", &outer.0).unwrap_err(), Refusal::Tracked);
        }
    }

    #[test]
    fn inherited_git_variables_cannot_change_the_verdict() {
        if isolated_git_home("inherited_git_variables_cannot_change_the_verdict").is_none() {
            return;
        }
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
        if isolated_git_home("ignored_spelling_of_a_tracked_path_is_still_refused").is_none() {
            return;
        }
        let dir = TestDir::new();
        fixture_git(&dir.0, &["init", "-q"]);
        fixture_git(&dir.0, &["config", "--local", "core.ignoreCase", "true"]);
        fs::write(dir.0.join(".gitignore"), "mixed.env\n").unwrap();
        let tracked = dir.0.join("Mixed.env");
        fs::write(&tracked, "KEY=old\n").unwrap();
        fixture_git(&dir.0, &["add", "-f", "--", "Mixed.env"]);
        let spelling = dir.0.join("mixed.env");
        let intermediate = dir.0.join("moving");
        fs::rename(tracked, &intermediate).unwrap();
        fs::rename(intermediate, &spelling).unwrap();
        assert_eq!(spelling.canonicalize().unwrap(), spelling);
        assert_eq!(
            plan(&spelling, "KEY", &dir.0).unwrap_err(),
            Refusal::Tracked
        );
        fs::remove_file(&spelling).unwrap();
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
    fn git_global_excludes_can_allow_a_settings_file() {
        let Some(home) = isolated_git_home("git_global_excludes_can_allow_a_settings_file") else {
            return;
        };
        let dir = TestDir::new();
        fixture_git(&dir.0, &["init", "-q"]);
        let file = Path::new(".env.global");
        assert_eq!(plan(file, "KEY", &dir.0).unwrap_err(), Refusal::NotIgnored);
        fs::write(home.join("global-ignore"), ".env.global\n").unwrap();
        assert!(plan(file, "KEY", &dir.0).is_ok());
    }

    #[test]
    fn git_info_exclude_can_allow_a_settings_file() {
        if isolated_git_home("git_info_exclude_can_allow_a_settings_file").is_none() {
            return;
        }
        let dir = TestDir::new();
        fixture_git(&dir.0, &["init", "-q"]);
        let file = Path::new(".env.local");
        assert_eq!(plan(file, "KEY", &dir.0).unwrap_err(), Refusal::NotIgnored);
        fs::write(dir.0.join(".git/info/exclude"), ".env.local\n").unwrap();
        assert!(plan(file, "KEY", &dir.0).is_ok());
    }

    #[test]
    fn both_consumers_get_the_same_value_or_the_save_is_refused() {
        const NAME: &str = "HERDR_SAVE_FIXTURE";
        const NEIGHBORS: &str = "URL=https://example.invalid/?a=1&b=2\nTITLE=My shop\n";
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
                fs::write(&path, format!("{NEIGHBORS}export {NAME}=old{ending}")).unwrap();
                let planned = plan(&path, NAME, &dir.0).unwrap();
                commit(&planned, NAME, &password(&value)).unwrap();
                // The shell treats the final word of the bare title as a
                // command. Give that fixture command a no-op body.
                let shell = Command::new("/bin/sh")
                    .env_remove(NAME)
                    .args([
                        "-c",
                        "shop() { :; }; . \"$1\" && printf '%s' \"$HERDR_SAVE_FIXTURE\"",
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
        let before = fs::read(&path).unwrap();
        for value in [
            "case 'a\\b",
            "case 'a\"b",
            "case 'a$b",
            "case 'a`b",
            "case ending \\",
        ] {
            let planned = plan(&path, NAME, &dir.0).unwrap();
            assert!(matches!(
                commit(&planned, NAME, &password(value)),
                Err(SaveError::Refused(Refusal::IncompatibleValue))
            ));
            assert_eq!(fs::read(&path).unwrap(), before);
        }
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn replacement_preserves_the_existing_owner_and_group() {
        let dir = TestDir::new();
        let path = dir.0.join(".env");
        fs::write(&path, "KEY=original\n").unwrap();
        let initial = fs::metadata(&path).unwrap();
        let output = Command::new("id").arg("-G").output().unwrap();
        assert!(output.status.success());
        let groups = std::str::from_utf8(&output.stdout).unwrap();
        if let Some(group) = groups
            .split_whitespace()
            .map(|group| group.parse::<u32>().unwrap())
            .find(|&group| group != initial.gid())
        {
            std::os::unix::fs::chown(&path, None, Some(group)).unwrap();
        }
        let before = fs::metadata(&path).unwrap();
        let value = ["new", "value"].join("_");
        let observed = plan(&path, "KEY", &dir.0).unwrap();
        commit(&observed, "KEY", &password(&value)).unwrap();
        let after = fs::metadata(&path).unwrap();
        assert_eq!((after.uid(), after.gid()), (before.uid(), before.gid()));
    }

    #[test]
    fn a_changed_file_path_mode_or_git_verdict_stops_the_save() {
        if isolated_git_home("a_changed_file_path_mode_or_git_verdict_stops_the_save").is_none() {
            return;
        }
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
    fn an_unsettable_owner_leaves_the_old_file_and_no_staging_file() {
        let dir = TestDir::new();
        let path = dir.0.join(".env");
        let old = b"KEY=old\n";
        fs::write(&path, old).unwrap();
        let mut original = Version::from(fs::metadata(&path).unwrap());
        if original.uid == 0 {
            return;
        }
        original.uid = 0;
        let error = replace(&path, Some(&original), &[b"KEY=new\n"]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&path).unwrap(), old);
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn a_failed_rename_removes_the_staging_file() {
        let dir = TestDir::new();
        let destination = dir.0.join(".env");
        fs::create_dir(&destination).unwrap();
        assert!(replace(&destination, None, &[b"KEY=fixture\n"]).is_err());
        assert!(destination.is_dir());
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn replaces_in_place_and_keeps_line_endings_and_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TestDir::new();
        let path = dir.0.join(".env");
        let before_key = "# header\n\r\nNOTE.other='one # two'\r\nURL=https://example.invalid/?a=1&b=2\r\nTITLE=My shop\n";
        let after_key =
            "PUNCT=one; two | three < four > (five)\nOTHER=prefixKEY=stay # KEY=comment";
        fs::write(
            &path,
            format!("{before_key} export KEY='old # text'  # keep this note\r\n{after_key}"),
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
            format!("{before_key} export KEY={value}  # keep this note\r\n{after_key}").as_bytes()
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
            .ends_with(format!("{after_key}\nADDED={value}").as_bytes()));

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
    fn settings_file_names() {
        let dir = TestDir::new();
        for file in [
            ".env",
            ".env.prod",
            "local.env",
            ".dev.vars",
            ".dev.vars.prod",
        ] {
            assert!(plan(Path::new(file), "KEY", &dir.0).is_ok(), "{file}");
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
