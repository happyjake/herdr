//! Only conventional layouts have a bounded set of witnesses. Unusual
//! pointers, alternates, config includes and modules take normal admission.
use super::*;
use std::time::{Duration, Instant};

const PATH_LIMIT: usize = 4096;

#[derive(Default)]
pub(in crate::api::named_files) struct Projects {
    generation: u64,
    roots: HashMap<PathBuf, Arc<Project>>,
    paths: usize,
}

impl Projects {
    pub(in crate::api::named_files) fn get(
        &self,
        root: &Path,
        generation: u64,
    ) -> Option<Arc<Project>> {
        if self.generation != generation {
            return None;
        }
        self.roots.get(root).cloned()
    }

    pub(super) fn insert(&mut self, generation: u64, project: &Arc<Project>) {
        let Some(seen) = &project.seen else { return };
        if self.generation != generation || self.paths + seen.paths.len() > PATH_LIMIT {
            self.roots.clear();
            self.paths = 0;
            self.generation = generation;
        }
        self.paths += seen.paths.len();
        for root in &seen.members {
            self.roots.insert(root.clone(), project.clone());
        }
    }
}

#[derive(Debug)]
struct Stamp {
    path: PathBuf,
    directory: bool,
    facts: Option<named_file::Facts>,
}

impl Stamp {
    fn read(path: &Path, directory: bool) -> io::Result<Option<named_file::Facts>> {
        let stat = if directory {
            named_file::directory_facts
        } else {
            named_file::record_facts
        };
        match stat(path) {
            Ok(facts) => Ok(Some(facts)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

#[derive(Debug)]
pub(super) struct Observed {
    paths: Vec<Stamp>,
    members: Vec<PathBuf>,
    confirmed: Mutex<Instant>,
}

impl Observed {
    fn note(&mut self, path: &Path, directory: bool) -> Option<bool> {
        let facts = Stamp::read(path, directory).ok()?;
        self.paths.push(Stamp {
            path: path.into(),
            directory,
            facts,
        });
        Some(facts.is_some())
    }

    fn dir(&mut self, path: &Path) -> Option<()> {
        self.note(path, true)?.then_some(())
    }

    fn file(&mut self, path: &Path) -> Option<()> {
        self.note(path, false)?.then_some(())
    }

    fn metadata(&mut self, git: &Path) -> Option<()> {
        super::super::inner_links::observe_unlinked(git, |path, facts| {
            // The admin directory itself is already stamped before its records.
            if path != git {
                self.paths.push(Stamp {
                    path: path.into(),
                    directory: true,
                    facts,
                });
            }
        })
        .ok()
    }

    // Record both ends before judging the project. Be conservative about
    // spelling so a cached layout cannot depend on an unstamped alias.
    pub(super) fn observe(root: &Path, policy: &Policy) -> Option<Self> {
        let mut seen = Self {
            paths: Vec::new(),
            members: Vec::new(),
            confirmed: Mutex::new(Instant::now()),
        };
        let marker = root.join(".git");
        let common = if marker.symlink_metadata().ok()?.is_file() {
            let admin = pointer(policy, &marker, true).ok()?;
            if !admin.parent()?.ends_with("worktrees") {
                return None;
            }
            admin.parent()?.parent()?.to_owned()
        } else {
            marker
        };
        let main = common.parent()?;
        if !common.ends_with(".git") {
            return None;
        }
        seen.dir(main)?;
        seen.dir(&common)?;
        seen.members.push(main.to_owned());
        seen.file(&common.join("HEAD"))?;
        seen.file(&common.join("config"))?;
        let entries = common.join("worktrees");
        if seen.note(&entries, true)? {
            let dir = named_file::CheckedDirectory::open(&entries).ok()?;
            for (n, name) in dir.names().ok()?.take(257).enumerate() {
                if n == 256 {
                    return None;
                }
                let admin = entries.join(name);
                let back = admin.join("gitdir");
                seen.dir(&admin)?;
                seen.file(&back)?;
                let bytes = read_metadata(&back).ok()?;
                let marker = disk_path(trim_line_end(&bytes)).ok()?;
                if !marker.is_absolute() || !marker.ends_with(".git") {
                    return None;
                }
                let side = marker.parent()?;
                if !seen.note(side, true)? {
                    continue;
                }
                seen.file(&marker)?;
                seen.file(&admin.join("commondir"))?;
                seen.file(&admin.join("HEAD"))?;
                if present(&admin.join("config.worktree")).ok()?
                    || trim_line_end(&read_metadata(&admin.join("commondir")).ok()?) != b"../.."
                    || disk_path(
                        trim_line_end(&read_metadata(&marker).ok()?).strip_prefix(b"gitdir: ")?,
                    )
                    .ok()?
                        != admin
                    || side.canonicalize().ok()? != side
                {
                    return None;
                }
                if !policy.in_area(side) {
                    seen.metadata(&admin)?;
                }
                seen.members.push(side.to_owned());
            }
        }
        if !seen.members.iter().any(|member| member == root) {
            return None;
        }
        if seen.members.iter().any(|path| !policy.in_area(path)) {
            seen.metadata(&common)?;
        } else {
            seen.dir(&common.join("objects"))?;
            seen.note(&common.join("objects/info"), true)?;
        }
        // Stamp the enclosing directories before relying on absent records.
        for name in ["commondir", "config.worktree", "objects/info/alternates"] {
            if present(&common.join(name)).ok()? {
                return None;
            }
        }
        Some(seen)
    }

    pub(super) fn matches(&self, project: &Project, policy: &Policy) -> bool {
        // Only successful checks can authorize a stored sibling.
        project.bare.is_none()
            && !project.dynamic
            && self
                .members
                .iter()
                .filter(|path| !policy.in_area(path))
                .count()
                == project.roots.len()
            && project.roots.iter().all(|path| self.members.contains(path))
            && self.current()
    }

    pub(super) fn restrict(&mut self, root: &Path, added: &[PathBuf]) {
        if !added.is_empty() {
            // Local siblings need their own ownership and backlink check
            // before they can grant anything beyond the server area.
            self.members
                .retain(|member| member == root || added.contains(member));
        }
    }

    fn current(&self) -> bool {
        #[cfg(debug_assertions)]
        if let Some(file) = std::env::var_os("HERDR_TEST_REACH_CHECKS") {
            use std::io::Write as _;
            if let Ok(mut trace) = std::fs::OpenOptions::new().append(true).open(file) {
                let _ = writeln!(trace, "{}", self.paths.len());
            }
        }
        self.paths
            .iter()
            .all(|stamp| Stamp::read(&stamp.path, stamp.directory).ok() == Some(stamp.facts))
    }
}

impl Project {
    // Every caller can reuse a confirmation begun during its own
    // request. Only a proof that adds no authority may live longer.
    pub(in crate::api::named_files) fn fresh(&self, since: Instant, confirm: bool) -> bool {
        let Some(seen) = &self.seen else { return false };
        let checked = *seen
            .confirmed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if checked >= since {
            return true;
        }
        #[cfg(debug_assertions)]
        if std::env::var_os("HERDR_TEST_REACH_CHECKS").is_some() {
            return false;
        }
        self.roots.is_empty() && !confirm && checked.elapsed() < Duration::from_secs(2)
    }

    pub(in crate::api::named_files) fn current(&self) -> bool {
        self.seen.as_ref().is_some_and(|seen| {
            let since = Instant::now();
            if !seen.current() {
                return false;
            }
            *seen
                .confirmed
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = since;
            true
        })
    }
}
