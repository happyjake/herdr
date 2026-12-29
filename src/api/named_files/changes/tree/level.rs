use super::{index, CheckedDirectory, Child, DirectoryEntry, DiskLevel, Policy, LEVEL_LIMIT};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

pub(super) fn all_files(
    absolute: &Path,
    spelling: Option<&Path>,
    index: &index::Index,
    relative: &Path,
    policy: &Policy,
) -> io::Result<DiskLevel> {
    let level = index.level(relative, None, None);
    let dir = CheckedDirectory::open(absolute)?;
    let stamp = dir.stamp()?;
    let mut result = DiskLevel {
        entries: Vec::new(),
        total: 0,
        hidden: 0,
        truncated: level.truncated,
        has_tracked: level.has_tracked,
        directory: None,
    };
    let mut tracked: HashMap<_, _> = level
        .files
        .into_iter()
        .map(|name| (name, false))
        .chain(level.folders.into_iter().map(|name| (name, true)))
        .collect();
    let mut allowed = policy.indexed_paths();
    let mut judge = |name: PathBuf, tracked_folder: Option<bool>| {
        if name.as_os_str().eq_ignore_ascii_case(".git") {
            return;
        }
        let untracked = tracked_folder.is_none();
        let folder = match dir.entry(name.as_os_str()) {
            Ok(DirectoryEntry::Folder) => true,
            Ok(DirectoryEntry::File) => false,
            Ok(DirectoryEntry::Link) if tracked_folder == Some(false) => false,
            Err(error)
                if tracked_folder == Some(false) && error.kind() == io::ErrorKind::NotFound =>
            {
                false
            }
            _ => return,
        };
        let path = absolute.join(&name);
        let alias = spelling.map(|root| root.join(&name));
        let visible = if folder {
            policy.allows_folder(&path, alias.as_deref().unwrap_or(&path))
        } else {
            allowed(&path, true)
                && alias
                    .as_deref()
                    .is_none_or(|path| policy.allows_spelling(path))
        };
        if !visible {
            result.hidden += 1;
        } else if !untracked || index.covers_name(relative, &name, folder) {
            result.entries.push(Child {
                name,
                folder,
                untracked,
                // A gitlink or a file replaced by a directory has no index children.
                disk_folder: folder && tracked_folder != Some(true),
            });
        }
    };
    let mut unmatched = Vec::new();
    for (at, name) in dir
        .names()?
        .filter(|name| !name.eq_ignore_ascii_case(".git"))
        .enumerate()
    {
        if at == index::PATH_LIMIT {
            result.truncated = true;
            break;
        }
        if let Some((path, folder)) = tracked.remove_entry(Path::new(&name)) {
            judge(path, Some(folder));
        } else if tracked.is_empty() {
            judge(name.into(), None);
        } else {
            unmatched.push(name);
        }
    }
    // Only an index spelling missing from the directory can be an alias.
    // Exact matches must not suppress a separately named hard link.
    let mut aliases = HashSet::new();
    for (name, folder) in tracked {
        if !unmatched.is_empty() {
            if let Ok(id) = dir.entry_identity(name.as_os_str()) {
                aliases.insert(id);
            }
        }
        judge(name, Some(folder));
    }
    for name in unmatched {
        if !aliases.is_empty()
            && dir
                .entry_identity(&name)
                .is_ok_and(|id| aliases.contains(&id))
        {
            continue;
        }
        judge(name.into(), None);
    }
    result.entries.sort_unstable_by(|a, b| {
        b.folder
            .cmp(&a.folder)
            .then_with(|| a.name.as_os_str().cmp(b.name.as_os_str()))
    });
    result.total = result.entries.len();
    result.truncated |= result.total > LEVEL_LIMIT;
    result.entries.truncate(LEVEL_LIMIT);
    if dir.stamp()? == stamp && CheckedDirectory::open(absolute)?.stamp()? == stamp {
        result.directory = Some(stamp);
    }
    Ok(result)
}
