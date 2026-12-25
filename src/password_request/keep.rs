use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use sha2::{Digest as _, Sha256};

use super::PasswordKeepInfo;

pub(super) fn identity(parts: &[&str], grace: bool) -> PasswordKeepInfo {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    let digest = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hash.finalize());
    PasswordKeepInfo {
        id: format!("k1_{digest}"),
        grace,
    }
}

pub(super) fn project_folder(cwd: &Path) -> Option<PathBuf> {
    let cwd = cwd.canonicalize().ok()?;
    for folder in cwd.ancestors() {
        let marker = folder.join(".git");
        let metadata = match fs::symlink_metadata(&marker) {
            Ok(metadata) if metadata.is_symlink() => fs::metadata(&marker).ok()?,
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        return if metadata.is_dir() {
            Some(folder.to_owned())
        } else if metadata.is_file() {
            git_file_project(folder, &marker)
        } else {
            None
        };
    }
    Some(cwd)
}

fn git_file_project(folder: &Path, marker: &Path) -> Option<PathBuf> {
    let git_file = read_git_path(marker).ok()?;
    let gitdir = git_file
        .strip_prefix("gitdir: ")
        .filter(|path| !path.is_empty())?;
    let gitdir = folder.join(gitdir).canonicalize().ok()?;
    let common = match read_git_path(&gitdir.join("commondir")) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // Submodules and separate git directories also use a .git file.
            return gitdir.is_dir().then(|| folder.to_owned());
        }
        Ok(path) if !path.is_empty() => gitdir.join(path).canonicalize().ok()?,
        _ => return None,
    };
    // In an ordinary linked worktree Git keeps the private directory under
    // the main checkout's .git/worktrees and records a link back to this one.
    let backlink = gitdir.join(read_git_path(&gitdir.join("gitdir")).ok()?);
    if common.file_name()? != ".git"
        || gitdir.parent()? != common.join("worktrees")
        || backlink.file_name()? != ".git"
    {
        return None;
    }
    // A copy of the marker cannot claim the registered worktree's project.
    if backlink.parent()?.canonicalize().ok()? != folder {
        return Some(folder.to_owned());
    }
    // Linked worktrees of a bare .git directory also share its parent as their project.
    Some(common.parent()?.to_owned())
}

fn read_git_path(file: &Path) -> io::Result<String> {
    const LIMIT: u64 = 8192;
    if !fs::metadata(file)?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut text = String::new();
    File::open(file)?
        .take(LIMIT + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > LIMIT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    text.truncate(text.trim_end_matches(['\r', '\n']).len());
    Ok(text)
}
