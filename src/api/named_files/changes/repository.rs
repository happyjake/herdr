//! Resolve the places Git will use before admitting a checkout to the lane.
use std::collections::BTreeSet;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::platform::named_file;

use super::super::policy::{Policy, Refusal};

const METADATA_LIMIT: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy)]
pub(super) enum DiscoveryError {
    Missing,
    Refused,
    Invalid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Repository {
    pub(super) root: PathBuf,
    git_dir: PathBuf,
    common_dir: PathBuf,
    object_stores: BTreeSet<PathBuf>,
}

impl Repository {
    pub(super) fn discover(cwd: &Path, policy: &Policy) -> Result<Self, DiscoveryError> {
        for root in cwd.ancestors() {
            let marker = root.join(".git");
            match marker.symlink_metadata() {
                Ok(_) => return Self::resolve(root, policy),
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return Err(DiscoveryError::Invalid),
            }
        }
        Err(DiscoveryError::Missing)
    }

    pub(super) fn recheck(&self, policy: &Policy) -> io::Result<()> {
        match Self::resolve(&self.root, policy) {
            Ok(current) if current == *self => Ok(()),
            Err(DiscoveryError::Invalid) => Err(io::ErrorKind::InvalidData.into()),
            _ => Err(io::ErrorKind::PermissionDenied.into()),
        }
    }

    fn resolve(root: &Path, policy: &Policy) -> Result<Self, DiscoveryError> {
        let marker = place(policy, &root.join(".git"))?;
        let metadata = marker
            .symlink_metadata()
            .map_err(|_| DiscoveryError::Invalid)?;
        let git_dir = if metadata.is_dir() {
            marker
        } else {
            let text = read_metadata(&marker)?;
            let target = trim_line_end(&text)
                .strip_prefix(b"gitdir: ")
                .ok_or(DiscoveryError::Invalid)?;
            directory(policy, &root.join(disk_path(target)?))?
        };
        let common_dir = match optional_metadata(policy, &git_dir.join("commondir"))? {
            None => git_dir.clone(),
            Some(value) => directory(policy, &git_dir.join(disk_path(value.trim_ascii())?))?,
        };
        let mut object_stores = BTreeSet::new();
        let mut remaining = vec![directory(policy, &common_dir.join("objects"))?];
        while let Some(store) = remaining.pop() {
            if !object_stores.insert(store.clone()) {
                continue;
            }
            let Some(alternates) = optional_metadata(policy, &store.join("info/alternates"))?
            else {
                continue;
            };
            for line in alternates.split(|&byte| byte == b'\n') {
                if line.is_empty() || line.starts_with(b"#") {
                    continue;
                }
                let path = alternate_path(line)?;
                remaining.push(directory(policy, &store.join(path))?);
            }
        }
        Ok(Self {
            root: root.to_path_buf(),
            git_dir,
            common_dir,
            object_stores,
        })
    }
}

fn place(policy: &Policy, spelling: &Path) -> Result<PathBuf, DiscoveryError> {
    policy
        .judge_place(spelling)
        .map_err(|refusal| match refusal {
            Refusal::Refused => DiscoveryError::Refused,
            Refusal::Gone => DiscoveryError::Invalid,
        })
}

fn directory(policy: &Policy, spelling: &Path) -> Result<PathBuf, DiscoveryError> {
    let resolved = place(policy, spelling)?;
    match resolved.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => Ok(resolved),
        _ => Err(DiscoveryError::Invalid),
    }
}

fn optional_metadata(policy: &Policy, spelling: &Path) -> Result<Option<Vec<u8>>, DiscoveryError> {
    match spelling.symlink_metadata() {
        Ok(_) => read_metadata(&place(policy, spelling)?).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(DiscoveryError::Invalid),
    }
}

fn read_metadata(path: &Path) -> Result<Vec<u8>, DiscoveryError> {
    let expected = named_file::inspect(path).map_err(|_| DiscoveryError::Invalid)?;
    let file = named_file::open_read(path).map_err(|_| DiscoveryError::Invalid)?;
    if named_file::descriptor_facts(&file).map_err(|_| DiscoveryError::Invalid)? != expected {
        return Err(DiscoveryError::Invalid);
    }
    let mut bytes = Vec::new();
    (&file)
        .take(METADATA_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| DiscoveryError::Invalid)?;
    if bytes.len() as u64 > METADATA_LIMIT
        || named_file::descriptor_facts(&file).map_err(|_| DiscoveryError::Invalid)? != expected
        || named_file::inspect(path).map_err(|_| DiscoveryError::Invalid)? != expected
    {
        return Err(DiscoveryError::Invalid);
    }
    Ok(bytes)
}

fn trim_line_end(mut bytes: &[u8]) -> &[u8] {
    while matches!(bytes.last(), Some(b'\n' | b'\r')) {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

fn disk_path(bytes: &[u8]) -> Result<PathBuf, DiscoveryError> {
    if bytes.is_empty() || bytes.contains(&0) {
        return Err(DiscoveryError::Invalid);
    }
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStrExt as _;
        PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    };
    #[cfg(not(unix))]
    let path = PathBuf::from(std::str::from_utf8(bytes).map_err(|_| DiscoveryError::Invalid)?);
    Ok(path)
}

fn alternate_path(line: &[u8]) -> Result<PathBuf, DiscoveryError> {
    let Some(quoted) = line.strip_prefix(b"\"") else {
        return disk_path(line);
    };
    let mut bytes = Vec::new();
    let mut input = quoted.iter().copied();
    while let Some(byte) = input.next() {
        match byte {
            b'"' if input.next().is_none() => return disk_path(&bytes),
            b'"' => break,
            b'\\' => bytes.push(match input.next() {
                Some(b'a') => 7,
                Some(b'b') => 8,
                Some(b't') => b'\t',
                Some(b'n') => b'\n',
                Some(b'v') => 11,
                Some(b'f') => 12,
                Some(b'r') => b'\r',
                Some(byte @ (b'\\' | b'"')) => byte,
                Some(first @ b'0'..=b'3') => match (input.next(), input.next()) {
                    (Some(second @ b'0'..=b'7'), Some(third @ b'0'..=b'7')) => {
                        (first - b'0') * 64 + (second - b'0') * 8 + (third - b'0')
                    }
                    _ => return Err(DiscoveryError::Invalid),
                },
                _ => return Err(DiscoveryError::Invalid),
            }),
            byte => bytes.push(byte),
        }
    }
    Err(DiscoveryError::Invalid)
}
