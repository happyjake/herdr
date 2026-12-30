//! Check only the Git metadata levels used by a checkout. Keep link names
//! by directory stamp, never a resolved target or an admission decision.
use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::{named_file, Policy, Why};
use named_file::{CheckedDirectory, DirectoryEntry, Facts};
use Why::{Changing, GitElsewhere};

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
            // An unstable cache observation falls through to full admission.
            Ok(stamp) if links(path, stamp, Instant::now())?.is_empty() => Some(stamp),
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
        let limit = Instant::now() + Duration::from_millis(50);
        for name in links(&path, stamp, limit)?.iter() {
            let link = path.join(name);
            if let Err(why) = self.target(&link) {
                return Err(match link.symlink_metadata() {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Changing,
                    Ok(meta) if !meta.is_symlink() => Changing,
                    _ => why,
                });
            }
        }
        Ok(Some(path))
    }
}

fn links(path: &Path, stamp: Facts, limit: Instant) -> Result<Links, Why> {
    let cache = || CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, names)) = cache().get(path).filter(|(held, _)| *held == stamp) {
        return Ok(names.clone());
    }
    let observed = |error: io::Error| match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => Changing,
        _ => error.into(),
    };
    let dir = CheckedDirectory::open(path).map_err(observed)?;
    // Git creates and renames lock files during a commit. Take a complete
    // snapshot of the same directory, never a mixture of two versions.
    let hold = super::WALK.get().map(|(end, _)| end);
    let deadline = hold.map_or(limit, |end| limit.min(end));
    loop {
        let current = dir.stamp()?;
        if current.identity != stamp.identity {
            return Err(Changing);
        }
        let mut names = Vec::new();
        let mut vanished = false;
        for name in dir.names()? {
            if hold.is_some_and(|end| Instant::now() >= end) {
                return Err(Changing);
            }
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
        #[cfg(debug_assertions)]
        if let Some(flag) = std::env::var_os("HERDR_TEST_GIT_CHURN").map(PathBuf::from) {
            if flag.parent() == Some(path) && flag.exists() {
                let lock = flag.with_extension("lock");
                if std::fs::create_dir(&lock).is_ok() {
                    let _ = std::fs::remove_dir(lock);
                }
            }
        }
        if vanished
            || dir.stamp()? != current
            || named_file::directory_facts(path).map_err(observed)? != current
        {
            if Instant::now() >= deadline {
                return Err(Changing);
            }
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
        let names = links(&dir, stamp, Instant::now());
        fs::remove_dir_all(dir).unwrap();
        assert_eq!(&*names.unwrap(), &[OsString::from("alias")]);
    }
}
