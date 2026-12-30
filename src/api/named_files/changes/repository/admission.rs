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
    Changing,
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
            Changing => unreachable!("unfinished checks have no blocked row"),
        }
    }
}

impl From<io::Error> for Why {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound => GitElsewhere,
            io::ErrorKind::WouldBlock => Changing,
            _ => Unreadable,
        }
    }
}

impl From<DiscoveryError> for Why {
    fn from(error: DiscoveryError) -> Self {
        match error {
            DiscoveryError::Invalid => Unreadable,
            DiscoveryError::Changing => Changing,
            _ => GitElsewhere,
        }
    }
}

mod cache;
pub(in crate::api::named_files) use cache::Projects;

fn owner(paths: &[&Path]) -> Result<(), Why> {
    git_job::owns_paths(paths)
        .map_err(DiscoveryError::observed)?
        .then_some(())
        .ok_or(OtherOwner)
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
    // A forward marker has already been seen. A missing back pointer on
    // the first look can instead be a permanently broken layout.
    let text = super::read_record(path, marker)?;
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
    verify_backlink(policy, admin, &file)
}

fn verify_backlink(policy: &Policy, admin: &Path, file: &Path) -> Result<PathBuf, Why> {
    if !file.ends_with(".git")
        || !file
            .symlink_metadata()
            .map_err(DiscoveryError::observed)?
            .is_file()
        || pointer(policy, file, true)? != admin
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
        || !common
            .symlink_metadata()
            .map_err(DiscoveryError::observed)?
            .is_dir()
        || present(&common.join("commondir"))?
    {
        return Err(GitElsewhere);
    }
    owner(&[common])?;
    Ok(())
}

pub(super) fn layout_in_area(policy: &Policy, root: &Path, dir: &Path, common: &Path) -> bool {
    policy.in_area(root) && policy.in_area(dir) && policy.in_area(common)
}

fn linked(policy: &Policy, root: &Path, admin: &Path, common: &Path) -> Result<(), Why> {
    if admin
        .parent()
        .is_none_or(|parent| parent != common.join("worktrees"))
        || pointer(policy, &admin.join("commondir"), false)? != common
        || reverse(policy, admin)? != root
        || (layout_in_area(policy, root, admin, common)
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
    let storage = if marker
        .symlink_metadata()
        .map_err(DiscoveryError::observed)?
        .is_file()
    {
        pointer(policy, &marker, true)?
    } else {
        marker
    };
    if !dir.starts_with(storage.join("modules")) {
        return Err(GitElsewhere);
    }
    owner(&[dir])?;
    let config = external_config(root, dir, dir).map_err(DiscoveryError::config_error)?;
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
    super::inner_links::check(dir, common, policy)?;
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
    seen: Option<cache::Observed>,
    pub(in crate::api::named_files) main: Option<Repository>,
    dynamic: bool,
    external_sibling: bool,
    pub(in crate::api::named_files) roots: Vec<PathBuf>,
    pub(in crate::api::named_files) bare: Option<PathBuf>,
}

fn checked(root: &Path, policy: &Policy, project: &mut Project) -> Result<Repository, Why> {
    let mut scoped;
    let rules = if project.roots.is_empty() && project.bare.is_none() {
        policy
    } else {
        scoped = policy.with_roots(&project.roots);
        scoped.add_git_storage(project.bare.iter().cloned());
        &scoped
    };
    let repo = Repository::at(root, rules).map_err(Why::from)?;
    project.dynamic |= repo
        .external
        .as_ref()
        .is_some_and(|config| config.includes || config.worktree.is_some());
    Ok(repo)
}

fn project_roots(
    root: &Path,
    policy: &Policy,
    members: &mut HashMap<PathBuf, PathBuf>,
) -> Result<Project, Why> {
    // Modules may be nested, including in a linked worktree. Each step
    // climbs to a strictly enclosing checkout with its own checked layout.
    let mut project = Project::default();
    let mut modules = Vec::new();
    let mut top = root.to_owned();
    let main = loop {
        eligible(&top, policy)?;
        let marker = top.join(".git");
        owner(&[&marker])?;
        let meta = marker
            .symlink_metadata()
            .map_err(DiscoveryError::observed)?;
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
        if dir
            .parent()
            .is_some_and(|parent| parent.ends_with("worktrees"))
        {
            let common = pointer(policy, &dir.join("commondir"), false)?;
            linked(policy, &top, &dir, &common)?;
            if policy.private_folder(&common) {
                return Err(GitElsewhere);
            }
            let bare = if layout_in_area(policy, &top, &dir, &common) {
                bare_storage(&common)?
            } else {
                external_config(&top, &dir, &common)
                    .map_err(DiscoveryError::config_error)?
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
        if policy.in_area(&top) && policy.in_area(&dir) {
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
    let repo = checked(&top, policy, &mut project)?;
    if repo.external.is_some()
        && repo.git_dir == repo.common_dir
        && repo.git_dir == top.join(".git")
    {
        project.main = Some(repo.clone());
    }
    let common = if main != top {
        let main_repo = checked(&main, policy, &mut project)?;
        if repo.common_dir != main_repo.common_dir {
            return Err(GitElsewhere);
        }
        if policy.in_area(&main) {
            members.insert(main_repo.git_dir.clone(), main.clone());
        }
        main_repo.common_dir
    } else {
        repo.common_dir
    };
    for module in modules.iter().rev() {
        checked(module, policy, &mut project)?;
    }
    if common != main.join(".git") && project.bare.as_ref() != Some(&common) {
        return Ok(project);
    }
    let entries = common.join("worktrees");
    if !present(&entries)? {
        return Ok(project);
    }
    let folder = named_file::CheckedDirectory::open(&entries).map_err(DiscoveryError::observed)?;
    for name in folder.names()?.take(256) {
        let admin = entries.join(name);
        if members.contains_key(&admin) {
            continue;
        }
        if policy.in_area(&common) {
            if let Some(side) = cache::local_member(&admin, policy) {
                if side != top {
                    members.insert(admin, side);
                }
                continue;
            }
        }
        let Some(marker) = sibling(pointer(policy, &admin.join("gitdir"), false))? else {
            continue;
        };
        project.external_sibling |= !policy.in_area(&marker);
        let Some(side) = sibling(verify_backlink(policy, &admin, &marker))? else {
            continue;
        };
        if side == top {
            continue;
        }
        if policy.in_area(&side) {
            members.insert(admin, side);
            continue;
        }
        if sibling(eligible(&side, policy))?.is_none()
            || sibling(linked(policy, &side, &admin, &common))?.is_none()
        {
            continue;
        }
        project.roots.push(side.clone());
        if !sibling(checked(&side, policy, &mut project))?
            .is_some_and(|sibling| sibling.git_dir == admin && sibling.common_dir == common)
        {
            project.roots.pop();
        }
    }
    Ok(project)
}

fn sibling<T>(result: Result<T, Why>) -> Result<Option<T>, Why> {
    match result {
        Err(Changing) => Err(Changing),
        other => Ok(other.ok()),
    }
}

pub(in crate::api::named_files) fn project(
    root: &Path,
    policy: &Policy,
    generation: u64,
    projects: &Mutex<Projects>,
    common: &Path,
) -> Result<Arc<Project>, Why> {
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("HERDR_TEST_PROJECT_WALKS") {
        use std::io::Write as _;
        if let Ok(mut log) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(log, "walk");
        }
    }
    let mut members = HashMap::new();
    let mut before = cache::Observed::observe(root, policy, common, &mut members);
    let mut project = match project_roots(root, policy, &mut members) {
        Ok(project) => project,
        Err(Changing) => return Err(Changing),
        // Broken backlinks cannot add roots or override configured discovery.
        Err(why) if policy.in_area(root) => {
            if let Err(error) = Repository::at(root, policy) {
                return Err(match error {
                    DiscoveryError::Changing => Changing,
                    _ => why,
                });
            }
            members.clear();
            before = None;
            Project::default()
        }
        Err(why) => return Err(why),
    };
    if let Some(mut seen) = before.filter(|seen| seen.matches(&project, policy)) {
        seen.restrict(root, &project.roots);
        project.seen = Some(seen);
    } else {
        project.main = None;
        if policy.in_area(root)
            && project.roots.is_empty()
            && project
                .bare
                .as_deref()
                .is_none_or(|storage| policy.in_area(storage))
        {
            // Store only the absence of any additional permission.
            project.bare = None;
            let mut aliases = vec![root.to_owned()];
            aliases.extend(members.into_values().filter(|member| member != root));
            project.seen = Some(cache::Observed::local(aliases));
        }
    }
    let project = Arc::new(project);
    if project.seen.is_some() {
        projects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(generation, &project);
    }
    Ok(project)
}
