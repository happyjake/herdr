//! Check only the Git metadata levels used by a checkout. Keep link names
//! by directory stamp, never a resolved target or an admission decision.
use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use super::{named_file, Policy, Why};
use named_file::{CheckedDirectory, DirectoryEntry, Facts};
use Why::GitElsewhere;

type Links = Arc<[OsString]>;
type Cache = HashMap<PathBuf, (Facts, Links)>;
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Mutex::default);

pub(super) fn check(dir: &Path, common: &Path, policy: &Policy) -> Result<(), Why> {
    let storage = Storage {
        dir,
        common,
        policy,
    };
    levels(common, |path| storage.level(path))?;
    if dir != common {
        levels(dir, |path| storage.level(path))?;
    }
    Ok(())
}

fn levels(
    git: &Path,
    mut level: impl FnMut(&Path) -> Result<Option<PathBuf>, Why>,
) -> Result<(), Why> {
    level(git)?.ok_or(GitElsewhere)?;
    if let Some(objects) = level(&git.join("objects"))? {
        level(&objects.join("info"))?;
        level(&objects.join("pack"))?;
    }
    level(&git.join("refs"))?;
    Ok(())
}

// A link's ultimate target can change without touching the entry or its
// parent. Leave any such layout on the full check above.
pub(super) fn observe_unlinked(
    git: &Path,
    mut record: impl FnMut(&Path, Option<Facts>),
) -> Result<(), Why> {
    levels(git, |path| {
        let stamp = match named_file::directory_facts(path) {
            Ok(stamp) if links(path, stamp)?.is_empty() => Some(stamp),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            _ => return Err(GitElsewhere),
        };
        record(path, stamp);
        Ok(stamp.map(|_| path.to_owned()))
    })
}

struct Storage<'a> {
    dir: &'a Path,
    common: &'a Path,
    policy: &'a Policy,
}

impl Storage<'_> {
    fn target(&self, path: &Path) -> Result<PathBuf, Why> {
        // Compare the same verified volume and marker spellings as admission.
        let target = self
            .policy
            .first_name(&path.canonicalize().map_err(|_| GitElsewhere)?);
        if !target.starts_with(self.common) && !target.starts_with(self.dir) {
            return Err(GitElsewhere);
        }
        Ok(target)
    }

    fn level(&self, path: &Path) -> Result<Option<PathBuf>, Why> {
        let (path, stamp) = match named_file::directory_facts(path) {
            Ok(stamp) => (path.to_owned(), stamp),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotADirectory => {
                let resolved = self.target(path)?;
                let stamp = named_file::directory_facts(&resolved).map_err(|_| GitElsewhere)?;
                (resolved, stamp)
            }
            Err(error) => return Err(error.into()),
        };
        for name in links(&path, stamp)?.iter() {
            self.target(&path.join(name))?;
        }
        Ok(Some(path))
    }
}

fn links(path: &Path, stamp: Facts) -> Result<Links, Why> {
    let cache = || CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, names)) = cache().get(path).filter(|(held, _)| *held == stamp) {
        return Ok(names.clone());
    }
    let dir = CheckedDirectory::open(path)?;
    // Git creates and renames lock files during a commit. Take a complete
    // snapshot of the same directory, never a mixture of two versions.
    for _ in 0..3 {
        let current = dir.stamp()?;
        if current.identity != stamp.identity {
            return Err(GitElsewhere);
        }
        let mut names = Vec::new();
        let mut vanished = false;
        for name in dir.names()? {
            match dir.entry(&name) {
                Ok(DirectoryEntry::Link) => names.push(name),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    vanished = true;
                    break;
                }
                Err(error) => return Err(error.into()),
            }
        }
        if vanished || dir.stamp()? != current || named_file::directory_facts(path)? != current {
            continue;
        }
        let names: Links = names.into();
        if names.len() <= 64 {
            let mut cache = cache();
            if cache.len() >= 512 {
                cache.clear();
            }
            cache.insert(path.to_owned(), (current, names.clone()));
        }
        return Ok(names);
    }
    Err(GitElsewhere)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn a_commit_between_stat_and_scan_still_checks_the_current_links() {
        let mut nonce = [0; 8];
        getrandom::fill(&mut nonce).unwrap();
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("metadata-{:016x}", u64::from_ne_bytes(nonce)));
        fs::create_dir(&dir).unwrap();
        let stamp = named_file::directory_facts(&dir).unwrap();
        fs::write(dir.join("index.lock"), "").unwrap();
        symlink("HEAD", dir.join("alias")).unwrap();
        let names = links(&dir, stamp);
        fs::remove_dir_all(dir).unwrap();
        assert_eq!(&*names.unwrap(), &[OsString::from("alias")]);
    }
}
