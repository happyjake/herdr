//! Resolve object names without Git's ref-name fallbacks.
use super::super::checkout::{invalid, oid};
use super::super::commits::{cut_subject, Commit};
use super::super::git_lane::{Command, Git};
use super::super::repository::Repository;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader, Read, Write};

const MAX_OBJECT_BYTES: usize = 128 * 1024 * 1024;
const COMMIT_PREFIX: usize = 128 * 1024;

pub(in crate::api::named_files::changes) struct Batch {
    // A missing key means no object matches. A key with no commit means
    // Git found an ambiguous prefix or a unique non-commit.
    pub(super) answers: HashMap<String, Option<Commit>>,
}

pub(in crate::api::named_files::changes) fn read(
    git: &Git<'_>,
    words: &[String],
) -> io::Result<Batch> {
    let mut prefixes: Vec<_> = words.iter().map(|word| word[..7].to_owned()).collect();
    prefixes.sort_unstable();
    prefixes.dedup();
    let args: Vec<_> = prefixes
        .iter()
        .map(|word| format!("--disambiguate={word}"))
        .collect();
    let args: Vec<_> = args.iter().map(OsStr::new).collect();
    let layout = git.named_layout(&args)?;
    let mut lines = layout.split(|&byte| byte == b'\n');
    let width = match lines.next() {
        Some(b"sha1") => 40,
        Some(b"sha256") => 64,
        _ => return Err(invalid()),
    };

    let mut candidates: HashMap<&str, HashSet<&str>> = HashMap::new();
    for line in lines.filter(|line| !line.is_empty()) {
        let object = oid(line)?;
        if object.len() != width {
            return Err(invalid());
        }
        candidates.entry(&object[..7]).or_default().insert(object);
    }

    let mut unique = HashMap::new();
    let mut answers = HashMap::new();
    for word in words {
        if word.len() > width {
            continue;
        }
        let Some(set) = candidates.get(&word[..7]) else {
            continue;
        };
        let mut matches = set.iter().copied().filter(|oid| oid.starts_with(word));
        if let Some(object) = matches.next() {
            if matches.next().is_some() {
                answers.insert(word.clone(), None);
            } else {
                let short_len = (7..width)
                    .find(|&len| {
                        set.iter()
                            .filter(|other| other.starts_with(&object[..len]))
                            .count()
                            == 1
                    })
                    .unwrap_or(width);
                unique.insert(word.clone(), (object, short_len));
            }
        }
    }

    if !unique.is_empty() {
        let objects: HashMap<_, _> = unique.values().copied().collect();
        let commits = git
            .batch(Command::NamedObjects, move |mut input, output| {
                let mut reader = BufReader::new(output);
                let mut commits = HashMap::new();
                let mut read = 0;
                for (object, short_len) in objects {
                    writeln!(input, "info {object}")?;
                    let (kind, size) = header(&mut reader, object)?;
                    if kind != "commit" {
                        continue;
                    }
                    read += size.min(MAX_OBJECT_BYTES);
                    if read > MAX_OBJECT_BYTES || size > MAX_OBJECT_BYTES {
                        return Err(invalid());
                    }
                    writeln!(input, "contents {object}")?;
                    if header(&mut reader, object)? != (kind, size) {
                        return Err(invalid());
                    }
                    let mut prefix = vec![0; size.min(COMMIT_PREFIX)];
                    reader.read_exact(&mut prefix)?;
                    let remaining = (size - prefix.len()) as u64;
                    if io::copy(&mut reader.by_ref().take(remaining), &mut io::sink())? != remaining
                    {
                        return Err(invalid());
                    }
                    let mut separator = [0];
                    reader.read_exact(&mut separator)?;
                    if separator != [b'\n'] {
                        return Err(invalid());
                    }
                    commits.insert(object.to_owned(), display(object, short_len, &prefix)?);
                }
                Ok((commits, false))
            })?
            .ok_or_else(invalid)?;
        for (word, (object, _)) in unique {
            answers.insert(word, commits.get(object).cloned());
        }
    }

    Ok(Batch { answers })
}

pub(in crate::api::named_files::changes) fn header(
    reader: &mut impl BufRead,
    object: &str,
) -> io::Result<(String, usize)> {
    let mut line = String::new();
    if reader.take(256).read_line(&mut line)? == 0 || !line.ends_with('\n') {
        return Err(invalid());
    }
    let mut fields = line.split_ascii_whitespace();
    if fields.next() != Some(object) {
        return Err(invalid());
    }
    let kind = fields.next().ok_or_else(invalid)?;
    if kind == "missing" {
        return Err(io::ErrorKind::NotFound.into());
    }
    let size = fields
        .next()
        .and_then(|value| value.parse().ok())
        .ok_or_else(invalid)?;
    Ok((kind.to_owned(), size))
}

fn display(oid: &str, short: usize, bytes: &[u8]) -> io::Result<Commit> {
    let split = bytes
        .windows(2)
        .position(|pair| pair == b"\n\n")
        .ok_or_else(invalid)?;
    let at = bytes[..split]
        .split(|&byte| byte == b'\n')
        .find_map(|line| {
            let committer = line.strip_prefix(b"committer ")?;
            std::str::from_utf8(committer.rsplit(|&byte| byte == b' ').nth(1)?)
                .ok()?
                .parse()
                .ok()
        })
        .ok_or_else(invalid)?;
    let body = String::from_utf8_lossy(&bytes[split + 2..]);
    let subject = body
        .lines()
        .skip_while(|line| line.trim_ascii().is_empty())
        .take_while(|line| !line.trim_ascii().is_empty())
        .map(str::trim_ascii_end)
        .collect::<Vec<_>>()
        .join(" ");
    Ok(Commit {
        oid: oid.to_owned(),
        short: oid[..short].to_owned(),
        at,
        subject: cut_subject(&subject),
    })
}

// The lane's default-branch command reads the repository's own config
// without includes. A reach judgment can read that same local setting
// without starting a Git process.
pub(super) fn local_setting(
    repo: &Repository,
    section: &str,
    key: &str,
) -> io::Result<Option<String>> {
    setting_at(&repo.common_dir.join("config"), section, key)
}

pub(in crate::api::named_files::changes) fn setting_at(
    path: &std::path::Path,
    section: &str,
    key: &str,
) -> io::Result<Option<String>> {
    let [value] = settings_at(path, section, [key])?;
    Ok(value)
}

pub(super) fn settings_at<const N: usize>(
    path: &std::path::Path,
    section: &str,
    keys: [&str; N],
) -> io::Result<[Option<String>; N]> {
    let mut found = std::array::from_fn(|_| None);
    match path.symlink_metadata() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(found),
        Ok(metadata) if metadata.is_file() => {}
        _ => return Err(invalid()),
    }
    let bytes = super::super::repository::read_metadata(path).map_err(|e| e.metadata_error())?;
    let config = String::from_utf8_lossy(&bytes);
    let mut in_section = false;
    let mut continued = String::new();
    for raw in config.lines() {
        if let Some(prefix) = raw.strip_suffix('\\') {
            continued.push_str(prefix);
            continue;
        }
        continued.push_str(raw);
        let line = continued.trim_ascii();
        if let Some(header) = line.strip_prefix('[') {
            in_section = header
                .split_once(']')
                .is_some_and(|(name, _)| name.trim_ascii().eq_ignore_ascii_case(section));
        } else if in_section {
            let (name, value) = line
                .split_once('=')
                .unwrap_or_else(|| (line.split([';', '#']).next().unwrap_or_default(), "true"));
            if let Some(at) = keys
                .iter()
                .position(|key| name.trim_ascii().eq_ignore_ascii_case(key))
            {
                found[at] = Some(config_value(value)?);
            }
        }
        continued.clear();
    }
    Ok(found)
}

fn config_value(raw: &str) -> io::Result<String> {
    let mut chars = raw.trim_ascii_start().chars();
    let mut value = String::new();
    let mut quoted = false;
    let mut end = 0;
    while let Some(ch) = chars.next() {
        match ch {
            '"' => quoted = !quoted,
            '#' | ';' if !quoted => break,
            '\\' => value.push(match chars.next() {
                Some('n') => '\n',
                Some('t') => '\t',
                Some('b') => '\u{0008}',
                Some(escape @ ('"' | '\\')) => escape,
                _ => return Err(invalid()),
            }),
            ch => value.push(ch),
        }
        if quoted || !ch.is_ascii_whitespace() {
            end = value.len();
        }
    }
    if quoted {
        return Err(invalid());
    }
    value.truncate(end);
    Ok(value)
}
