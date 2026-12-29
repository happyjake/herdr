//! Only a live pane folder (including a started pane's) can add a project.
//! A printed name, an old id and a checkout's parent never grant a root.
//! A linked checkout and its admin record must name one another, with
//! commondir pointing to the main checkout. A module must point into its
//! enclosing project and core.worktree must point back. Object stores and
//! other Git pointers never grant roots. Home and drive roots never qualify.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use super::super::{
    git_lane::{external_config, ExternalConfig},
    named_commits::{bare_storage, setting_at},
};
use super::{
    disk_path, git_job, io, named_file, read_metadata, trim_line_end, DiscoveryError, Path,
    PathBuf, Policy, Repository,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::api::named_files) enum Why {
    TooWide,
    GitElsewhere,
    OtherOwner,
    Private,
    Unreadable,
}

use Why::*;

impl Why {
    pub(in crate::api::named_files) fn word(self) -> &'static str {
        match self {
            TooWide => "too_wide",
            GitElsewhere => "git_elsewhere",
            OtherOwner => "other_owner",
            Private => "private",
            Unreadable => "unreadable",
        }
    }
}

impl From<io::Error> for Why {
    fn from(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::NotFound {
            GitElsewhere
        } else {
            Unreadable
        }
    }
}

impl From<DiscoveryError> for Why {
    fn from(error: DiscoveryError) -> Self {
        match error {
            DiscoveryError::Invalid => Unreadable,
            _ => GitElsewhere,
        }
    }
}

// Cache only the conclusion that the server area already covers a
// checkout. Never cache a grant to a place outside it. Metadata changes to
// the checkout, the administration records or the object store end a hit.
#[derive(Debug, Default)]
pub(in crate::api::named_files) struct Ordinary {
    generation: u64,
    roots: HashMap<PathBuf, Arc<Observed>>,
    paths: usize,
}

#[derive(Debug, Default)]
struct Observed {
    directories: Vec<(PathBuf, named_file::Facts)>,
    files: Vec<(PathBuf, named_file::Facts)>,
}

impl Observed {
    fn directory(&mut self, path: &Path) -> Option<()> {
        self.directories
            .push((path.to_owned(), named_file::directory_facts(path).ok()?));
        Some(())
    }

    fn file(&mut self, path: &Path) -> Option<()> {
        self.files
            .push((path.to_owned(), named_file::inspect(path).ok()?));
        Some(())
    }

    fn current(&self) -> bool {
        self.directories
            .iter()
            .all(|(path, stamp)| named_file::directory_facts(path).ok().as_ref() == Some(stamp))
            && self
                .files
                .iter()
                .all(|(path, stamp)| named_file::inspect(path).ok().as_ref() == Some(stamp))
    }

    fn observe(root: &Path, policy: &Policy) -> Option<Self> {
        let mut seen = Self::default();
        seen.directory(root)?;
        let mut git = root.join(".git");
        if git.symlink_metadata().ok()?.is_file() {
            seen.file(&git)?;
            let admin = pointer(policy, &git, true).ok()?;
            if !policy.in_area(&admin)
                || policy.private_folder(&admin)
                || !admin.parent()?.ends_with("worktrees")
            {
                return None;
            }
            seen.directory(&admin)?;
            seen.file(&admin.join("commondir"))?;
            if present(&admin.join("config.worktree")).ok()? {
                return None;
            }
            git = pointer(policy, &admin.join("commondir"), false).ok()?;
            if !git.ends_with(".git") || !policy.in_area(&git) {
                return None;
            }
            seen.directory(git.parent()?)?;
        }
        seen.directory(&git)?;
        seen.directory(&git.join("objects"))?;
        seen.directory(&git.join("objects/info"))?;
        if present(&git.join("commondir")).ok()?
            || present(&git.join("objects/info/alternates")).ok()?
        {
            return None;
        }
        let linked = git.join("worktrees");
        if present(&linked).ok()? {
            seen.directory(&linked)?;
            for name in named_file::CheckedDirectory::open(&linked)
                .ok()?
                .names()
                .ok()?
                .take(256)
            {
                let record = linked.join(name).join("gitdir");
                seen.file(&record)?;
                // A backlink can be repaired without changing this record.
                // Never cache a miss for a sibling outside the server area.
                if !policy.in_area(&pointer(policy, &record, false).ok()?) {
                    return None;
                }
            }
        }
        Some(seen)
    }
}

fn owner(paths: &[&Path]) -> Result<(), Why> {
    git_job::owns_paths(paths)?.then_some(()).ok_or(OtherOwner)
}

fn eligible(root: &Path, policy: &Policy) -> Result<(), Why> {
    if policy.is_home(root) || git_job::drive_root(root)? {
        return Err(TooWide);
    }
    if crate::platform::named_file::system_volume(root) || policy.private_folder(root) {
        return Err(Private);
    }
    owner(&[root])
}

fn present(path: &Path) -> Result<bool, Why> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn pointer(policy: &Policy, path: &Path, marker: bool) -> Result<PathBuf, Why> {
    let text = read_metadata(path)?;
    let value = trim_line_end(&text);
    let target = if marker {
        value.strip_prefix(b"gitdir: ").ok_or(GitElsewhere)?
    } else {
        value
    };
    Ok(policy.first_name(
        &path
            .parent()
            .ok_or(GitElsewhere)?
            .join(disk_path(target)?)
            .canonicalize()?,
    ))
}

fn reverse(policy: &Policy, admin: &Path) -> Result<PathBuf, Why> {
    let file = pointer(policy, &admin.join("gitdir"), false)?;
    if !file.ends_with(".git")
        || !file.symlink_metadata()?.is_file()
        || pointer(policy, &file, true)? != admin
    {
        return Err(GitElsewhere);
    }
    Ok(file.parent().ok_or(GitElsewhere)?.to_owned())
}

fn worktree(policy: &Policy, config: &ExternalConfig, dir: &Path) -> Result<Option<PathBuf>, Why> {
    config
        .worktree
        .as_ref()
        .map(|path| {
            dir.join(path)
                .canonicalize()
                .map(|path| policy.first_name(&path))
                .map_err(Why::from)
        })
        .transpose()
}

fn check_common(root: &Path, common: &Path, policy: &Policy) -> Result<(), Why> {
    eligible(root, policy)?;
    if common != root.join(".git")
        || !common.symlink_metadata()?.is_dir()
        || present(&common.join("commondir"))?
    {
        return Err(GitElsewhere);
    }
    owner(&[common])?;
    Ok(())
}

fn linked(policy: &Policy, root: &Path, admin: &Path, common: &Path) -> Result<(), Why> {
    if admin
        .parent()
        .is_none_or(|parent| parent != common.join("worktrees"))
        || pointer(policy, &admin.join("commondir"), false)? != common
        || reverse(policy, admin)? != root
        || (policy.in_area(root)
            && policy.in_area(common)
            && setting_at(&admin.join("config.worktree"), "core", "worktree")?.is_some_and(
                |path| {
                    admin
                        .join(path)
                        .canonicalize()
                        .map(|path| policy.first_name(&path))
                        .as_deref()
                        .ok()
                        != Some(root)
                },
            ))
    {
        return Err(GitElsewhere);
    }
    owner(&[admin, &root.join(".git")])
}

fn module_parent(policy: &Policy, root: &Path, dir: &Path) -> Result<PathBuf, Why> {
    let mut parents = root.ancestors().skip(1);
    let (project, marker) = loop {
        let parent = parents.next().ok_or(GitElsewhere)?;
        let marker = parent.join(".git");
        if present(&marker)? {
            break (parent, marker);
        }
    };
    let storage = if marker.symlink_metadata()?.is_file() {
        pointer(policy, &marker, true)?
    } else {
        marker
    };
    if !dir.starts_with(storage.join("modules")) {
        return Err(GitElsewhere);
    }
    owner(&[dir])?;
    let config = external_config(root, dir, dir).map_err(|_| GitElsewhere)?;
    if config.bare || worktree(policy, &config, dir)?.as_deref() != Some(root) {
        return Err(GitElsewhere);
    }
    Ok(project.to_owned())
}

pub(super) fn check_layout(
    root: &Path,
    dir: &Path,
    common: &Path,
    policy: &Policy,
    config: &ExternalConfig,
) -> Result<(), Why> {
    if worktree(policy, config, dir)?.is_some_and(|path| path != root) {
        return Err(GitElsewhere);
    }
    if dir != common {
        linked(policy, root, dir, common)?;
        if config.bare {
            eligible(common, policy)?;
            if config.worktree.is_some() {
                return Err(GitElsewhere);
            }
            Ok(())
        } else {
            check_common(common.parent().ok_or(GitElsewhere)?, common, policy)
        }
    } else if dir == root.join(".git") {
        if config.bare {
            return Err(GitElsewhere);
        }
        check_common(root, common, policy)
    } else {
        let parent = module_parent(policy, root, dir)?;
        policy.judge_place(&parent).map_err(|_| GitElsewhere)?;
        eligible(&parent, policy)
    }
}

#[derive(Debug, Default)]
pub(in crate::api::named_files) struct Project {
    pub(in crate::api::named_files) roots: Vec<PathBuf>,
    pub(in crate::api::named_files) bare: Option<PathBuf>,
}

fn checked(root: &Path, policy: &Policy, project: &Project) -> Result<Repository, Why> {
    let mut scoped;
    let rules = if project.roots.is_empty() && project.bare.is_none() {
        policy
    } else {
        scoped = policy.with_roots(&project.roots);
        scoped.add_git_storage(project.bare.iter().cloned());
        &scoped
    };
    Repository::at(root, rules).map_err(Why::from)
}

fn project_roots(root: &Path, policy: &Policy) -> Result<Project, Why> {
    // Modules may be nested, including in a linked worktree. Each step
    // climbs to a strictly enclosing checkout with its own checked layout.
    let mut project = Project::default();
    let mut modules = Vec::new();
    let mut top = root.to_owned();
    let main = loop {
        eligible(&top, policy)?;
        let marker = top.join(".git");
        owner(&[&marker])?;
        let meta = marker.symlink_metadata()?;
        if meta.is_dir() {
            if !policy.in_area(&top) && present(&marker.join("commondir"))? {
                return Err(GitElsewhere);
            }
            break top.clone();
        }
        if !meta.is_file() {
            return Err(GitElsewhere);
        }
        let dir = pointer(policy, &marker, true)?;
        if policy.private_folder(&dir) {
            return Err(GitElsewhere);
        }
        let listed = policy.in_area(&top) && policy.in_area(&dir);
        if dir
            .parent()
            .is_some_and(|parent| parent.ends_with("worktrees"))
        {
            let common = pointer(policy, &dir.join("commondir"), false)?;
            // A worktree renamed by hand can still use the existing server
            // area. A missing old location never proves any additional root.
            if listed
                && policy.in_area(&common)
                && dir.parent() == Some(common.join("worktrees").as_path())
            {
                let record = read_metadata(&dir.join("gitdir"))?;
                let old = dir.join(disk_path(trim_line_end(&record))?);
                if old.ends_with(".git")
                    && matches!(policy.judge_place(&old), Err(super::Refusal::Gone))
                {
                    checked(&top, policy, &project)?;
                    return Ok(project);
                }
            }
            linked(policy, &top, &dir, &common)?;
            if policy.private_folder(&common) {
                return Err(GitElsewhere);
            }
            let bare = if listed && policy.in_area(&common) {
                bare_storage(&common)?
            } else {
                external_config(&top, &dir, &common)
                    .map_err(|_| GitElsewhere)?
                    .bare
            };
            if bare {
                eligible(&common, policy)?;
                project.bare = Some(common);
                break top.clone();
            }
            if common.ends_with(".git") {
                let main = common.parent().ok_or(GitElsewhere)?;
                check_common(main, &common, policy)?;
                break main.to_owned();
            }
        }
        // Preserve separate storage already allowed
        // by the server. It is not evidence for adding another root.
        if listed {
            break top.clone();
        }
        let parent = module_parent(policy, &top, &dir)?;
        modules.push(top);
        top = parent;
    };
    if !policy.in_area(&top) {
        project.roots.push(top.clone());
    }
    if main != top && !policy.in_area(&main) {
        project.roots.push(main.clone());
    }
    let repo = checked(&top, policy, &project)?;
    let common = if main != top {
        let main_repo = checked(&main, policy, &project)?;
        if repo.common_dir != main_repo.common_dir {
            return Err(GitElsewhere);
        }
        main_repo.common_dir
    } else {
        repo.common_dir
    };
    for module in modules.iter().rev() {
        checked(module, policy, &project)?;
    }
    if common != main.join(".git") && project.bare.as_ref() != Some(&common) {
        return Ok(project);
    }
    let entries = common.join("worktrees");
    if !present(&entries)? {
        return Ok(project);
    }
    let folder = named_file::CheckedDirectory::open(&entries)?;
    for name in folder.names()?.take(256) {
        let admin = entries.join(name);
        let Ok(side) = reverse(policy, &admin) else {
            continue;
        };
        if side == top
            || policy.in_area(&side)
            || eligible(&side, policy).is_err()
            || linked(policy, &side, &admin, &common).is_err()
        {
            continue;
        }
        project.roots.push(side.clone());
        if !checked(&side, policy, &project)
            .is_ok_and(|sibling| sibling.git_dir == admin && sibling.common_dir == common)
        {
            project.roots.pop();
        }
    }
    Ok(project)
}

pub(in crate::api::named_files) fn project(
    root: &Path,
    policy: &Policy,
    generation: u64,
    ordinary: &Mutex<Ordinary>,
) -> Result<Project, Why> {
    if !policy.in_area(root) {
        return project_roots(root, policy);
    }
    let held = {
        let cache = ordinary.lock().unwrap_or_else(PoisonError::into_inner);
        cache
            .roots
            .get(root)
            .filter(|_| cache.generation == generation)
            .cloned()
    };
    if held.is_some_and(|seen| seen.current()) {
        return Ok(Project::default());
    }
    let before = Observed::observe(root, policy);
    let project = match project_roots(root, policy) {
        Ok(project) => project,
        // A broken backlink cannot add a root. It does not supersede
        // discovery of a checkout already covered by the server.
        Err(_) if Repository::at(root, policy).is_ok() => return Ok(Project::default()),
        Err(why) => return Err(why),
    };
    if let Some(before) =
        before.filter(|seen| project.roots.is_empty() && project.bare.is_none() && seen.current())
    {
        let paths = before.directories.len() + before.files.len();
        let mut cache = ordinary.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.generation != generation || cache.paths + paths > 1024 {
            cache.roots.clear();
            cache.paths = 0;
            cache.generation = generation;
        }
        cache.paths += paths;
        if let Some(old) = cache.roots.insert(root.to_owned(), Arc::new(before)) {
            cache.paths -= old.directories.len() + old.files.len();
        }
    }
    Ok(project)
}
