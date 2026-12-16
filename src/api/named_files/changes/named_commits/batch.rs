//! Resolve object names without Git's ref-name fallbacks.
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;

use crate::api::schema::CheckoutEntry;

use super::super::checkout::{default_rule, invalid, oid};
use super::super::commits::{cut_subject, Commit};
use super::super::git_lane::{Command, Git};
use super::super::repository::Repository;
use super::super::{checkout_id, checkouts};

const MAX_OBJECT_BYTES: usize = 128 * 1024 * 1024;
const COMMIT_PREFIX: usize = 128 * 1024;

pub(in crate::api::named_files::changes) struct Batch {
    pub(super) checkout: CheckoutEntry,
    // A missing key means no object matches. A key with no commit means
    // Git found an ambiguous prefix or a unique non-commit.
    pub(super) answers: HashMap<String, Option<Commit>>,
}

pub(in crate::api::named_files::changes) fn read(
    git: &Git<'_>,
    repo: &Repository,
    main: &Path,
    words: &[String],
) -> io::Result<Batch> {
    let configured = local_setting(repo, "land", "default")?;
    let mut prefixes: Vec<_> = words.iter().map(|word| word[..7].to_owned()).collect();
    prefixes.sort_unstable();
    prefixes.dedup();
    let args: Vec<_> = prefixes
        .iter()
        .map(|word| format!("--disambiguate={word}"))
        .collect();
    let args: Vec<_> = args
        .iter()
        .map(OsStr::new)
        .chain(
            [
                "--symbolic-full-name",
                "--branches",
                "--revs-only",
                "refs/remotes/origin/HEAD",
            ]
            .into_iter()
            .map(OsStr::new),
        )
        .collect();
    let layout = git.named_layout(&args)?;
    let mut lines = layout.split(|&byte| byte == b'\n');
    let width = match lines.next() {
        Some(b"sha1") => 40,
        Some(b"sha256") => 64,
        _ => return Err(invalid()),
    };

    let mut candidates: HashMap<&str, HashSet<&str>> = HashMap::new();
    let mut locals = HashMap::new();
    let mut origin = None;
    for line in lines.filter(|line| !line.is_empty()) {
        if let Some(branch) = line.strip_prefix(b"refs/heads/") {
            if let Ok(branch) = std::str::from_utf8(branch) {
                locals.insert(branch, ());
            }
        } else if let Some(branch) = line.strip_prefix(b"refs/remotes/origin/") {
            origin = std::str::from_utf8(branch).ok();
        } else {
            let object = oid(line)?;
            if object.len() != width {
                return Err(invalid());
            }
            candidates.entry(&object[..7]).or_default().insert(object);
        }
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

    let head = super::super::repository::read_metadata(&repo.git_dir.join("HEAD"))
        .map_err(|_| invalid())?;
    let branch = head
        .trim_ascii_end()
        .strip_prefix(b"ref: refs/heads/")
        .and_then(|branch| std::str::from_utf8(branch).ok())
        .map(str::to_owned);
    let default_branch =
        default_rule(configured.as_deref(), origin, &locals).map(|(branch, ())| branch.to_owned());
    let on_default = default_branch.is_some() && default_branch == branch;
    Ok(Batch {
        answers,
        checkout: CheckoutEntry {
            id: checkout_id(&repo.root),
            repo: checkouts::folder_name(main),
            name: checkouts::folder_name(&repo.root),
            branch,
            default_branch,
            on_default,
            own: false,
            main: repo.root == main,
            work: false,
            ahead: on_default.then_some(0),
            total: None,
            hidden: None,
        },
    })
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
// without includes. In a confirmation, the layout probe already supplies
// the refs, so only this local key remains to be read.
pub(super) fn local_setting(
    repo: &Repository,
    section: &str,
    key: &str,
) -> io::Result<Option<String>> {
    let path = repo.common_dir.join("config");
    match path.symlink_metadata() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Ok(metadata) if metadata.is_file() => {}
        _ => return Err(invalid()),
    }
    let bytes = super::super::repository::read_metadata(&path).map_err(|_| invalid())?;
    let config = String::from_utf8_lossy(&bytes);
    let mut in_section = false;
    let mut found = None;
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
            if let Some((name, value)) = line.split_once('=') {
                if name.trim_ascii().eq_ignore_ascii_case(key) {
                    found = Some(config_value(value)?);
                }
            } else if line
                .split([';', '#'])
                .next()
                .is_some_and(|name| name.trim_ascii().eq_ignore_ascii_case(key))
            {
                found = Some("true".into());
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
