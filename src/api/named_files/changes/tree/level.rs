use super::{index, CheckedDirectory, Child, DirectoryEntry, DiskLevel, Policy, LEVEL_LIMIT};
use std::collections::HashMap;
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
    let tracked: HashMap<_, _> = level
        .files
        .into_iter()
        .map(|name| (name, false))
        .chain(level.folders.into_iter().map(|name| (name, true)))
        .collect();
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
            policy.allows_canonical(&path)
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
            });
        }
    };
    for (at, name) in dir
        .names()?
        .filter(|name| !name.eq_ignore_ascii_case(".git"))
        .enumerate()
    {
        if at == index::PATH_LIMIT {
            result.truncated = true;
            break;
        }
        if !tracked.contains_key(Path::new(&name)) {
            judge(name.into(), None);
        }
    }
    for (name, folder) in tracked {
        judge(name, Some(folder));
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
