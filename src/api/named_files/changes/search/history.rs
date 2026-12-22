use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};

use crate::platform::named_file::Facts;

use super::super::checkout::Answer;
use super::super::git_lane::{path_from_git, Command, Git};
use super::super::repository::Repository;
use super::{index, read_record};

const FILE_LIMIT: usize = 50;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::api::named_files::changes) enum Head {
    Object(String),
    Reftable { reference: String, tables: Facts },
    Unborn,
}

impl Head {
    pub(in crate::api::named_files::changes) fn read(repo: &Repository) -> io::Result<Self> {
        let value = read_ref(&repo.git_dir.join("HEAD"))?.ok_or(io::ErrorKind::NotFound)?;
        Self::follow(repo, value)
    }

    /// The tip of a local branch as the ref store on disk holds it: the
    /// loose ref, else the packed one, else the reftable's list of tables.
    /// `Unborn` when the branch does not exist.
    pub(in crate::api::named_files::changes) fn branch(
        repo: &Repository,
        branch: &str,
    ) -> io::Result<Self> {
        Self::follow(repo, format!("ref: refs/heads/{branch}"))
    }

    /// What names this tip of `branch` to git: the object id it was read
    /// as, or the branch itself when the ref store on disk gives no id.
    pub(in crate::api::named_files::changes) fn revision(&self, branch: &str) -> String {
        match self {
            Self::Object(id) => id.clone(),
            Self::Reftable { .. } | Self::Unborn => format!("refs/heads/{branch}"),
        }
    }

    fn follow(repo: &Repository, mut value: String) -> io::Result<Self> {
        for _ in 0..5 {
            if let Some(id) = object_id(&value) {
                return Ok(Self::Object(id.to_owned()));
            }
            let name = value
                .strip_prefix("ref: ")
                .ok_or(io::ErrorKind::InvalidData)?;
            if !name.starts_with("refs/")
                || Path::new(name)
                    .components()
                    .any(|part| !matches!(part, Component::Normal(_)))
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let directory = if ["refs/bisect/", "refs/worktree/", "refs/rewritten/"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
            {
                &repo.git_dir
            } else {
                &repo.common_dir
            };
            if let Some(loose) = read_ref(&directory.join(name))? {
                value = loose;
                continue;
            }
            if let Some(id) = packed_ref(&repo.common_dir.join("packed-refs"), name)? {
                return Ok(Self::Object(id));
            }
            if let Some(tables) = index::facts(&repo.common_dir.join("reftable/tables.list"))? {
                return Ok(Self::Reftable {
                    reference: name.to_owned(),
                    tables,
                });
            }
            return Ok(Self::Unborn);
        }
        Err(io::ErrorKind::InvalidData.into())
    }
}

pub(in crate::api::named_files::changes) fn read_ref(path: &Path) -> io::Result<Option<String>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut value = String::new();
    file.take(4097).read_to_string(&mut value)?;
    if value.len() > 4096 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    value.truncate(value.trim_end().len());
    Ok(Some(value))
}

fn object_id(value: &str) -> Option<&str> {
    (matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then_some(value)
}

fn packed_ref(path: &Path, name: &str) -> io::Result<Option<String>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut input = BufReader::new(file);
    let mut line = Vec::new();
    while input.read_until(b'\n', &mut line)? > 0 {
        if let Some(separator) = line.iter().position(|&byte| byte == b' ') {
            let (object, reference) = line.split_at(separator);
            if reference[1..].trim_ascii_end() == name.as_bytes() {
                let id = std::str::from_utf8(object)
                    .ok()
                    .and_then(object_id)
                    .ok_or(io::ErrorKind::InvalidData)?;
                return Ok(Some(id.to_owned()));
            }
        }
        line.clear();
    }
    Ok(None)
}

pub(in crate::api::named_files::changes) struct History {
    pub(super) paths: Vec<(PathBuf, u16)>,
}

pub(in crate::api::named_files::changes) fn read(
    git: &Git<'_>,
    repo: &Repository,
    source: &Path,
    head: &Head,
) -> io::Result<Answer> {
    let revision = match head {
        Head::Object(id) => id.as_str(),
        Head::Reftable { .. } => "HEAD",
        Head::Unborn => return Ok(Answer::History(Box::new(History { paths: Vec::new() }))),
    };
    let args = [OsStr::new(revision), OsStr::new("--"), source.as_os_str()];
    let paths = git
        .run(&repo.root, Command::History, &args, None, |stdout| {
            parse(BufReader::new(stdout), source)
        })?
        .ok_or(io::ErrorKind::InvalidData)?;
    if Head::read(repo)? != *head {
        return Ok(Answer::Superseded);
    }
    Ok(Answer::History(Box::new(History { paths })))
}

fn parse(mut input: impl BufRead, source: &Path) -> io::Result<Vec<(PathBuf, u16)>> {
    let mut record = Vec::new();
    let mut counts = HashMap::<PathBuf, u16>::new();
    if read_record(&mut input, &mut record)? {
        if !record.is_empty() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        while read_record(&mut input, &mut record)? {
            let merge = record.split(|&byte| byte == b' ').nth(1).is_some();
            let mut files = Vec::new();
            let mut count = 0;
            let mut first = true;
            let mut next_commit = false;
            while read_record(&mut input, &mut record)? {
                if record.is_empty() {
                    next_commit = true;
                    break;
                }
                let path = if first {
                    first = false;
                    record.strip_prefix(b"\n").unwrap_or(&record)
                } else {
                    &record
                };
                if path.is_empty() {
                    continue;
                }
                count += 1;
                if !merge && count <= FILE_LIMIT {
                    let path = path_from_git(path).ok_or(io::ErrorKind::InvalidData)?;
                    if path != source {
                        files.push(path);
                    }
                }
            }
            if !merge && count <= FILE_LIMIT {
                files.sort_unstable();
                files.dedup();
                for path in files {
                    *counts.entry(path).or_default() += 1;
                }
            }
            if !next_commit {
                break;
            }
        }
    }
    let mut paths: Vec<_> = counts.into_iter().collect();
    paths.sort_unstable_by(|(left, lc), (right, rc)| {
        rc.cmp(lc)
            .then_with(|| left.as_os_str().cmp(right.as_os_str()))
    });
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_changed_together_equally_often_follow_their_bytes() {
        let output = b"\0one\0\nsource.rs\0src/peer.rs\0src-test/peer.rs\0";
        let paths: Vec<_> = parse(&output[..], Path::new("source.rs"))
            .unwrap()
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        assert_eq!(
            paths,
            ["src-test/peer.rs", "src/peer.rs"].map(PathBuf::from)
        );
    }
}
