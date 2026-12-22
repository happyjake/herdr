//! Files that can change the comparison or the conversion of worktree bytes.
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::platform::named_file::{self, Facts};

use super::Repository;

const REF_LIMIT: usize = 4_096;
const CONFIG_LIMIT: u64 = 64 * 1024;

#[derive(Clone, PartialEq, Eq)]
pub(in crate::api::named_files::changes) struct ComparisonStamp(BTreeMap<PathBuf, Option<Facts>>);

impl ComparisonStamp {
    pub(in crate::api::named_files::changes) fn read(repo: &Repository) -> Option<Self> {
        // The fast path needs a witness for the actual ref store. Other
        // layouts can still resolve the comparison through Git.
        if !missing(&repo.common_dir.join("reftable")) {
            return None;
        }
        let mut files = BTreeMap::new();
        for dir in [&repo.git_dir, &repo.common_dir] {
            for name in [
                "HEAD",
                "config",
                "config.worktree",
                "packed-refs",
                "shallow",
                "info/grafts",
            ] {
                let path = dir.join(name);
                files.insert(path.clone(), facts(&path).ok()?);
            }
            inspect_refs(&dir.join("refs"), &mut files, 0).ok()?;
        }
        Some(Self(files))
    }
}

fn inspect_refs(
    directory: &Path,
    files: &mut BTreeMap<PathBuf, Option<Facts>>,
    depth: usize,
) -> io::Result<()> {
    if depth > 32 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    match directory.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        _ => return Err(io::ErrorKind::InvalidData.into()),
    }
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if files.len() >= REF_LIMIT {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            inspect_refs(&path, files, depth + 1)?;
        } else {
            files.insert(path.clone(), facts(&path)?);
        }
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
pub(super) struct ConversionStamp(BTreeMap<PathBuf, Option<Facts>>);

impl ConversionStamp {
    pub(super) fn read(repo: &Repository) -> Option<Self> {
        let mut files = BTreeMap::new();
        for dir in [&repo.git_dir, &repo.common_dir] {
            for name in ["config", "config.worktree"] {
                let path = dir.join(name);
                let state = facts(&path).ok()?;
                if state.is_some() && !simple_config(&path, state?) {
                    return None;
                }
                files.insert(path, state);
            }
        }
        let index = repo.git_dir.join("index");
        files.insert(index.clone(), facts(&index).ok()?);
        let info_attrs = repo.common_dir.join("info/attributes");
        files.insert(info_attrs.clone(), facts(&info_attrs).ok()?);
        let config_home = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| crate::worktree::home_dir().map(|home| home.join(".config")))?;
        let attributes = config_home.join("git/attributes");
        let state = match attributes.canonicalize() {
            Ok(path) => facts(&path).ok()?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(_) => return None,
        };
        files.insert(attributes, state);
        Some(Self(files))
    }
}

// An arbitrary clean filter or included configuration can change output
// without changing the working file or its known attributes.
fn simple_config(path: &Path, state: Facts) -> bool {
    if state.size > CONFIG_LIMIT {
        return false;
    }
    let mut bytes = Vec::new();
    let Ok(file) = named_file::open_read(path) else {
        return false;
    };
    if file.take(CONFIG_LIMIT + 1).read_to_end(&mut bytes).is_err()
        || facts(path).ok() != Some(Some(state))
    {
        return false;
    }
    let text = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
    !["filter", "include", "attributesfile"]
        .iter()
        .any(|word| text.contains(word))
}

#[derive(PartialEq, Eq)]
pub(super) struct WorkingStamp {
    file: Facts,
    attributes: Vec<Option<Facts>>,
}

#[derive(PartialEq, Eq)]
pub(in crate::api::named_files::changes) struct HunkInputs {
    index: Option<Facts>,
    conversion: Option<ConversionStamp>,
    working: Option<WorkingStamp>,
}

impl HunkInputs {
    pub(in crate::api::named_files::changes) fn read(
        repo: &Repository,
        path: &Path,
    ) -> Option<Self> {
        Some(Self {
            index: facts(&repo.git_dir.join("index")).ok()?,
            conversion: ConversionStamp::read(repo),
            working: WorkingStamp::read(&repo.root, path),
        })
    }
}

impl WorkingStamp {
    pub(super) fn read(root: &Path, path: &Path) -> Option<Self> {
        let file = named_file::inspect(&root.join(path)).ok()?;
        let mut attributes = Vec::new();
        for folder in path.parent()?.ancestors() {
            attributes.push(facts(&root.join(folder).join(".gitattributes")).ok()?);
        }
        Some(Self { file, attributes })
    }
}

fn missing(path: &Path) -> bool {
    matches!(path.symlink_metadata(), Err(error) if error.kind() == io::ErrorKind::NotFound)
}

fn facts(path: &Path) -> io::Result<Option<Facts>> {
    match named_file::inspect(path) {
        Ok(facts) => Ok(Some(facts)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
