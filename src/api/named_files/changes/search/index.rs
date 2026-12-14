use std::io::{self, BufReader};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Instant;

use crate::api::schema::ChangeCheckout;
use crate::platform::named_file::{self, Facts};

use super::super::super::{policy::Policy, policy_cache::PolicySnapshot};
use super::super::checkout::{ms, Answer, Work};
use super::super::git_lane::{path_from_git, Command, Git};
use super::super::repository::Repository;
use super::read_record;

const PATH_LIMIT: usize = 200_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::api::named_files::changes) struct Stamp(Option<Facts>);

impl Stamp {
    pub(super) fn read(repo: &Repository) -> io::Result<Self> {
        facts(&repo.git_dir.join("index")).map(Self)
    }
}

pub(super) fn facts(path: &Path) -> io::Result<Option<Facts>> {
    let facts = path
        .canonicalize()
        .and_then(|path| named_file::inspect(&path));
    match facts {
        Ok(facts) => Ok(Some(facts)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(in crate::api::named_files::changes) struct Index {
    pub(in crate::api::named_files::changes) checkout: ChangeCheckout,
    pub(super) entries: Vec<Entry>,
    pub(super) truncated: bool,
    pub(super) took_ms: u64,
    allowed: Mutex<Option<Allowed>>,
}

pub(super) struct Entry {
    pub(super) path: Box<Path>,
    pub(super) folded: Box<str>,
}

struct Allowed {
    policy: Weak<PolicySnapshot>,
    entries: Arc<[bool]>,
}

impl Index {
    pub(super) fn locate(&self, path: &Path) -> Option<usize> {
        self.entries
            .binary_search_by(|entry| entry.path.as_os_str().cmp(path.as_os_str()))
            .ok()
    }

    pub(super) fn allowed(
        &self,
        repo: &Repository,
        policy: &Arc<PolicySnapshot>,
        check: impl Fn() -> io::Result<()>,
    ) -> io::Result<Arc<[bool]>> {
        {
            let cached = self.allowed.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(allowed) = cached
                .as_ref()
                .filter(|allowed| allowed.policy.ptr_eq(&Arc::downgrade(policy)))
            {
                return Ok(allowed.entries.clone());
            }
        }
        let mut entries = Vec::with_capacity(self.entries.len());
        for chunk in self.entries.chunks(128) {
            check()?;
            entries.extend(
                chunk
                    .iter()
                    .map(|entry| allowed_path(&policy.policy, &repo.root, &entry.path)),
            );
        }
        let entries: Arc<[bool]> = entries.into();
        *self.allowed.lock().unwrap_or_else(PoisonError::into_inner) = Some(Allowed {
            policy: Arc::downgrade(policy),
            entries: entries.clone(),
        });
        Ok(entries)
    }

    fn retained_bytes(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<Entry>()
            + self
                .entries
                .iter()
                .map(|entry| entry.path.as_os_str().len() + entry.folded.len())
                .sum::<usize>()
            + self.entries.len() * std::mem::size_of::<bool>()
    }
}

pub(super) fn allowed_path(policy: &Policy, root: &Path, path: &Path) -> bool {
    // Git's validated relative path is under the canonical checkout root.
    // Only the path is judged here. A named-file read checks the filesystem.
    policy.allows_canonical(&root.join(path))
}

pub(in crate::api::named_files::changes) fn read(
    work: &Work,
    git: &Git<'_>,
    stamp: Stamp,
) -> io::Result<Answer> {
    let start = Instant::now();
    let checkout = work.identify(git)?;
    git.publish_checkout(checkout.clone());
    let limit = path_limit();
    let (paths, truncated) = git
        .run(&work.repo.root, Command::Index, &[], None, |stdout| {
            let mut input = BufReader::new(stdout);
            let mut record = Vec::new();
            let mut paths = Vec::new();
            while read_record(&mut input, &mut record)? {
                if paths.len() == limit {
                    io::copy(&mut input, &mut io::sink())?;
                    return Ok((paths, true));
                }
                let path = path_from_git(&record).ok_or(io::ErrorKind::InvalidData)?;
                paths.push(path.into_boxed_path());
            }
            Ok((paths, false))
        })?
        .ok_or(io::ErrorKind::InvalidData)?;
    if Stamp::read(&work.repo)? != stamp {
        return Ok(Answer::Superseded);
    }
    let mut entries = Vec::with_capacity(paths.len());
    for path in paths {
        if entries.len() % 128 == 0 {
            git.check()?;
        }
        let folded = path.to_string_lossy().to_lowercase().into_boxed_str();
        entries.push(Entry { path, folded });
    }
    let mut index = Index {
        checkout,
        entries,
        truncated,
        took_ms: 0,
        allowed: Mutex::new(None),
    };
    let policy = work
        .listing
        .policy
        .get()
        .ok_or(io::ErrorKind::PermissionDenied)?;
    index.allowed(&work.repo, &policy, || git.check())?;
    index.took_ms = ms(start.elapsed());
    tracing::debug!(
        paths = index.entries.len(),
        bytes = index.retained_bytes(),
        "kept tracked paths"
    );
    Ok(Answer::Indexed(Box::new(index)))
}

fn path_limit() -> usize {
    #[cfg(debug_assertions)]
    if let Some(limit) = std::env::var_os("HERDR_TEST_SEARCH_PATH_LIMIT")
        .and_then(|value| value.to_str()?.parse::<usize>().ok())
    {
        return limit.clamp(1, PATH_LIMIT);
    }
    PATH_LIMIT
}
