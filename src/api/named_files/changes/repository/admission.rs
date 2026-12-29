//! Only a live pane folder (including a started pane's) can add a project.
//! A printed name, an old id and a checkout's parent never grant a root.
//! A linked checkout and its admin record must name one another, with
//! commondir pointing to the main checkout. A module must point into its
//! enclosing project and core.worktree must point back. Object stores and
//! other Git pointers never grant roots. Home and drive roots never qualify.
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use super::super::named_commits::setting_at;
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

// A normal in-area checkout adds nothing. The directory stamps cover
// ownership, the marker and the appearance of any pointer needing a walk.
#[derive(Debug, Default)]
pub(in crate::api::named_files) struct Ordinary {
    generation: u64,
    roots: HashMap<PathBuf, [named_file::Facts; 4]>,
}

fn stamps(root: &Path) -> Option<[named_file::Facts; 4]> {
    let stamp = |path: &Path| named_file::directory_facts(path).ok();
    let git = root.join(".git");
    Some([
        stamp(root)?,
        stamp(&git)?,
        stamp(&git.join("objects"))?,
        stamp(&git.join("objects/info"))?,
    ])
}

fn owner(paths: &[&Path]) -> Result<(), Why> {
    git_job::owns_paths(paths)?.then_some(()).ok_or(OtherOwner)
}

fn eligible(root: &Path, policy: &Policy) -> Result<(), Why> {
    if policy.is_home(root) || git_job::drive_root(root)? {
        return Err(TooWide);
    }
    if policy.private_folder(root) {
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

fn pointer(path: &Path, marker: bool) -> Result<PathBuf, Why> {
    let text = read_metadata(path)?;
    let value = trim_line_end(&text);
    let target = if marker {
        value.strip_prefix(b"gitdir: ").ok_or(GitElsewhere)?
    } else {
        value
    };
    Ok(path
        .parent()
        .ok_or(GitElsewhere)?
        .join(disk_path(target)?)
        .canonicalize()?)
}

fn reverse(admin: &Path) -> Result<PathBuf, Why> {
    let file = pointer(&admin.join("gitdir"), false)?;
    if !file.ends_with(".git")
        || !file.symlink_metadata()?.is_file()
        || pointer(&file, true)? != admin
    {
        return Err(GitElsewhere);
    }
    Ok(file.parent().ok_or(GitElsewhere)?.to_owned())
}

fn configured(dir: &Path, file: &str) -> Result<Option<PathBuf>, Why> {
    let value = setting_at(&dir.join(file), "core", "worktree")?;
    value
        .map(|path| dir.join(path).canonicalize().map_err(Why::from))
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
    if !policy.in_area(root)
        && (configured(common, "config")?.is_some_and(|path| path != root)
            || configured(common, "config.worktree")?.is_some_and(|path| path != root))
    {
        return Err(GitElsewhere);
    }
    Ok(())
}

fn linked(root: &Path, admin: &Path, common: &Path) -> Result<(), Why> {
    if admin
        .parent()
        .is_none_or(|parent| parent != common.join("worktrees"))
        || pointer(&admin.join("commondir"), false)? != common
        || reverse(admin)? != root
        || configured(admin, "config.worktree")?.is_some_and(|path| path != root)
    {
        return Err(GitElsewhere);
    }
    owner(&[admin, &root.join(".git")])
}

fn module_parent(root: &Path, dir: &Path) -> Result<PathBuf, Why> {
    let project = dir
        .ancestors()
        .skip(1)
        .find(|path| path.ends_with(".git/modules"))
        .and_then(Path::parent)
        .and_then(Path::parent)
        .ok_or(GitElsewhere)?;
    if root == project
        || !root.starts_with(project)
        || configured(dir, "config")?.as_deref() != Some(root)
        || configured(dir, "config.worktree")?.is_some_and(|path| path != root)
    {
        return Err(GitElsewhere);
    }
    Ok(project.to_owned())
}

pub(super) fn check_layout(
    root: &Path,
    dir: &Path,
    common: &Path,
    policy: &Policy,
) -> Result<(), Why> {
    if dir != common {
        linked(root, dir, common)?;
        check_common(common.parent().ok_or(GitElsewhere)?, common, policy)
    } else if dir == root.join(".git") {
        check_common(root, common, policy)
    } else {
        let parent = module_parent(root, dir)?;
        check_common(&parent, &parent.join(".git"), policy)
    }
}

fn checked(root: &Path, policy: &Policy, roots: &[PathBuf]) -> Result<Repository, Why> {
    let scoped;
    let rules = if roots.is_empty() {
        policy
    } else {
        scoped = policy.with_roots(roots);
        &scoped
    };
    Repository::at(root, rules).map_err(Why::from)
}

fn project_roots(root: &Path, policy: &Policy) -> Result<Vec<PathBuf>, Why> {
    let marker = root.join(".git");
    eligible(root, policy)?;
    owner(&[&marker])?;
    let meta = marker.symlink_metadata()?;
    let mut roots = Vec::new();
    if !policy.in_area(root) {
        roots.push(root.to_owned());
    }
    let mut main = root.to_owned();
    if meta.is_file() {
        let dir = pointer(&marker, true)?;
        if policy.private_folder(&dir) {
            return Err(GitElsewhere);
        }
        if present(&dir.join("commondir"))? {
            let common = pointer(&dir.join("commondir"), false)?;
            if common.ends_with(".git") {
                linked(root, &dir, &common)?;
                main = common.parent().ok_or(GitElsewhere)?.to_owned();
                check_common(&main, &common, policy)?;
            } else if !policy.in_area(&common) || !policy.in_area(root) {
                return Err(GitElsewhere);
            }
        } else if !policy.in_area(&dir) || !policy.in_area(root) {
            main = module_parent(root, &dir)?;
            check_common(&main, &main.join(".git"), policy)?;
        }
        if main != root && !policy.in_area(&main) {
            roots.push(main.clone());
        }
    } else if !meta.is_dir() {
        return Err(GitElsewhere);
    } else if !policy.in_area(root) && present(&marker.join("commondir"))? {
        return Err(GitElsewhere);
    }
    let repo = checked(root, policy, &roots)?;
    let common = if main != root {
        checked(&main, policy, &roots)?.common_dir
    } else {
        repo.common_dir
    };
    if common != main.join(".git") {
        return Ok(roots);
    }
    let entries = common.join("worktrees");
    if !present(&entries)? {
        return Ok(roots);
    }
    let folder = named_file::CheckedDirectory::open(&entries)?;
    for name in folder.names()?.take(256) {
        let admin = entries.join(name);
        let Ok(side) = reverse(&admin) else { continue };
        if side == root
            || policy.in_area(&side)
            || eligible(&side, policy).is_err()
            || linked(&side, &admin, &common).is_err()
        {
            continue;
        }
        roots.push(side.clone());
        if !checked(&side, policy, &roots)
            .is_ok_and(|sibling| sibling.git_dir == admin && sibling.common_dir == common)
        {
            roots.pop();
        }
    }
    Ok(roots)
}

pub(in crate::api::named_files) fn project(
    root: &Path,
    policy: &Policy,
    generation: u64,
    ordinary: &Mutex<Ordinary>,
) -> Result<Vec<PathBuf>, Why> {
    let before = policy.in_area(root).then(|| stamps(root)).flatten();
    if let Some(stamps) = before {
        let cache = ordinary.lock().unwrap_or_else(PoisonError::into_inner);
        if generation == cache.generation && cache.roots.get(root) == Some(&stamps) {
            return Ok(Vec::new());
        }
    }
    let roots = project_roots(root, policy)?;
    if let Some(before) = before {
        if roots.is_empty()
            && !present(&root.join(".git/worktrees"))?
            && !present(&root.join(".git/commondir"))?
            && !present(&root.join(".git/objects/info/alternates"))?
            && stamps(root) == Some(before)
        {
            let mut cache = ordinary.lock().unwrap_or_else(PoisonError::into_inner);
            if cache.generation != generation || cache.roots.len() >= 256 {
                cache.roots.clear();
                cache.generation = generation;
            }
            cache.roots.insert(root.to_owned(), before);
        }
    }
    Ok(roots)
}
