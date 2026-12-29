//! External grants need a complete set of witnesses at every use.
//! A local answer that adds no authority may be reused by time alone.
use super::*;
use std::time::{Duration, Instant};

const PATH_LIMIT: usize = 4096;

#[derive(Default)]
pub(in crate::api::named_files) struct Projects {
    generation: u64,
    roots: HashMap<PathBuf, Arc<Project>>,
    below: HashMap<PathBuf, (PathBuf, Instant)>,
    paths: usize,
    checking: std::collections::HashSet<PathBuf>,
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

    // A previous marker walk may only stand in for a local miss. A
    // positive answer always needs a new walk for nested repositories.
    pub(in crate::api::named_files) fn below(
        &self,
        folder: &Path,
        generation: u64,
    ) -> Option<(Arc<Project>, Instant)> {
        let (root, at) = self.below.get(folder)?;
        let project = self.get(root, generation)?;
        project.local_root()?;
        Some((project, *at))
    }

    pub(in crate::api::named_files) fn remember_folder(&mut self, folder: &Path, root: &Path) {
        if self.below.len() >= PATH_LIMIT {
            self.below.clear();
        }
        self.below
            .insert(folder.to_owned(), (root.to_owned(), Instant::now()));
    }

    pub(in crate::api::named_files) fn forget(&mut self, old: &Arc<Project>) {
        if let Some(seen) = &old.seen {
            for root in &seen.members {
                if self.roots.get(root).is_some_and(|p| Arc::ptr_eq(p, old)) {
                    self.roots.remove(root);
                }
            }
        }
    }

    pub(super) fn insert(&mut self, generation: u64, project: &Arc<Project>) {
        let Some(seen) = &project.seen else { return };
        let size = seen.paths.len().max(seen.members.len());
        if self.generation != generation || self.paths + size > PATH_LIMIT {
            self.roots.clear();
            self.below.clear();
            self.paths = 0;
            self.generation = generation;
        }
        self.paths += size;
        for root in &seen.members {
            self.roots.insert(root.clone(), project.clone());
        }
    }
}

// Distinct live folders can resolve to one project. Reserve the common
// directory only for the full check, without holding the lock over I/O.
pub(super) struct Checking<'a> {
    projects: &'a Mutex<Projects>,
    pub(super) common: PathBuf,
}

impl<'a> Checking<'a> {
    pub(super) fn begin(
        projects: &'a Mutex<Projects>,
        root: &Path,
        policy: &Policy,
    ) -> Option<Self> {
        let marker = root.join(".git");
        let common = if marker.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
            pointer(policy, &marker, true)
                .ok()
                .and_then(|admin| {
                    let parent = admin.parent()?;
                    if parent.ends_with("worktrees") {
                        parent.parent().map(Path::to_owned)
                    } else {
                        Some(admin)
                    }
                })
                .unwrap_or(marker)
        } else {
            marker
        };
        if !projects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .checking
            .insert(common.clone())
        {
            return None;
        }
        Some(Self { projects, common })
    }
}

impl Drop for Checking<'_> {
    fn drop(&mut self) {
        self.projects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .checking
            .remove(&self.common);
    }
}

// These pointers can only exclude a local sibling from the grant walk.
// Use one no-follow open per record. Unusual spellings and anything
// outside the server area still go through full admission.
pub(super) fn local_member(admin: &Path, policy: &Policy) -> Option<PathBuf> {
    fn record(path: &Path) -> Option<Vec<u8>> {
        let stamp = named_file::record_facts(path).ok()?;
        if stamp.size > super::super::METADATA_LIMIT {
            return None;
        }
        let file = named_file::open_read(path).ok()?;
        if named_file::descriptor_facts(&file).ok()? != stamp {
            return None;
        }
        let mut bytes = vec![0; stamp.size as usize];
        named_file::read_exact_at(&file, &mut bytes, 0).ok()?;
        (named_file::record_facts(path).ok()? == stamp).then_some(bytes)
    }
    let marker = disk_path(trim_line_end(&record(&admin.join("gitdir"))?)).ok()?;
    let side = marker.parent()?;
    if !marker.ends_with(".git") || !policy.in_area(side) || side.canonicalize().ok()? != side {
        return None;
    }
    let forward = record(&marker)?;
    let target = disk_path(trim_line_end(&forward).strip_prefix(b"gitdir: ")?).ok()?;
    (target == admin).then(|| side.to_owned())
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
    pub(super) fn local(members: Vec<PathBuf>) -> Self {
        Self {
            members,
            paths: Vec::new(),
            confirmed: Mutex::new(Instant::now()),
        }
    }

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
    pub(super) fn observe(
        root: &Path,
        policy: &Policy,
        common: &Path,
        local: &mut HashMap<PathBuf, PathBuf>,
    ) -> Option<Self> {
        let mut seen = Self::local(Vec::new());
        let main = common.parent()?;
        if !common.ends_with(".git") {
            return None;
        }
        seen.dir(main)?;
        seen.dir(common)?;
        seen.members.push(main.to_owned());
        seen.file(&common.join("HEAD"))?;
        seen.file(&common.join("config"))?;
        // Skip the worktree inventory for known unstampable layouts.
        // A successful inventory checks absence again under its stamps.
        if present(&common.join("config.worktree")).ok()?
            || present(&common.join("objects/info/alternates")).ok()?
        {
            return None;
        }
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
                if policy.in_area(side) && policy.in_area(&admin) && policy.in_area(common) {
                    // Keep checked local backlinks even if a later record
                    // makes the layout unsuitable for a stamped answer.
                    local.insert(admin, side.to_owned());
                } else {
                    seen.metadata(&admin)?;
                }
                seen.members.push(side.to_owned());
            }
        }
        if !seen.members.iter().any(|member| member == root) {
            return None;
        }
        if !policy.in_area(common) || seen.members.iter().any(|path| !policy.in_area(path)) {
            seen.metadata(common)?;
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
    pub(in crate::api::named_files) fn local_root(&self) -> Option<&Path> {
        if !self.roots.is_empty() || self.bare.is_some() {
            return None;
        }
        self.seen.as_ref()?.members.first().map(PathBuf::as_path)
    }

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
        if self.local_root().is_none() {
            return false;
        }
        // An explicit name can pick up a repaired external sibling.
        // Purely local, unstamped layouts have no cheap early check.
        let ttl = if seen.paths.is_empty() {
            if confirm && self.external_sibling {
                return false;
            }
            10
        } else if confirm {
            return false;
        } else {
            2
        };
        since.duration_since(checked) < Duration::from_secs(ttl)
    }

    pub(in crate::api::named_files) fn current(&self) -> bool {
        self.seen.as_ref().is_some_and(|seen| {
            let since = Instant::now();
            if seen.paths.is_empty() || !seen.current() {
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
