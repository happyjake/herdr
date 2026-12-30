//! Resolve the places Git will use before admitting a checkout to the lane.
use std::collections::BTreeSet;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::platform::{git_job, named_file};

use super::super::policy::{Policy, Refusal};

mod admission;
mod inner_links;
pub(in crate::api::named_files) use admission::{project, Project, Projects, Why};

const METADATA_LIMIT: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy)]
pub(super) enum DiscoveryError {
    Missing,
    Refused,
    Invalid,
    Changing,
}

// A synchronous walk can visit several checkouts through optional witnesses.
// Remember an unfinished check even when the witness itself is skipped.
thread_local! {
    static WALK: std::cell::Cell<Option<(Instant, bool)>> = const { std::cell::Cell::new(None) };
}

pub(super) fn interrupted() -> bool {
    WALK.get().is_some_and(|(_, changed)| changed)
}

pub(in crate::api::named_files) struct Checks(Option<(Instant, bool)>);

impl Checks {
    pub(in crate::api::named_files) fn until(deadline: Instant) -> Self {
        let outer = WALK.get();
        let end = outer.map_or(deadline, |(end, _)| end.min(deadline));
        WALK.set(Some((end, false)));
        Self(outer)
    }

    pub(in crate::api::named_files) fn incomplete(&self) -> bool {
        interrupted()
    }
}

impl Drop for Checks {
    fn drop(&mut self) {
        WALK.set(self.0);
    }
}

impl DiscoveryError {
    fn changing() -> Self {
        if let Some((deadline, _)) = WALK.get() {
            WALK.set(Some((deadline, true)));
        }
        Self::Changing
    }

    pub(super) fn metadata_error(self) -> io::Error {
        match self {
            Self::Changing => io::ErrorKind::WouldBlock,
            _ => io::ErrorKind::InvalidData,
        }
        .into()
    }

    pub(super) fn config_error(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::WouldBlock => Self::changing(),
            _ => Self::Refused,
        }
    }

    fn observed(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::NotFound {
            Self::changing()
        } else {
            Self::Invalid
        }
    }

    fn after_lookup(self, path: &Path) -> Self {
        if matches!(path.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound) {
            Self::changing()
        } else {
            self
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::api::named_files) struct Repository {
    pub(in crate::api::named_files) root: PathBuf,
    pub(super) git_dir: PathBuf,
    pub(in crate::api::named_files) common_dir: PathBuf,
    pub(super) objects: PathBuf,
    pub(super) external: Option<std::sync::Arc<super::git_lane::ExternalConfig>>,
    common_record: Option<Vec<u8>>,
    object_stores: BTreeSet<PathBuf>,
}

impl Repository {
    pub(super) fn in_area(&self, policy: &Policy) -> bool {
        admission::layout_in_area(policy, &self.root, &self.git_dir, &self.common_dir)
    }

    // Work counts and lists judge only paths under this checkout. A
    // sibling's extra grants must not evict an in-area checkout's answers.
    pub(super) fn work_listing<'a>(
        &self,
        listing: &'a std::sync::Arc<super::Listing>,
    ) -> &'a std::sync::Arc<super::Listing> {
        listing
            .base
            .as_ref()
            .filter(|base| {
                self.external.is_none()
                    && base.policy.get().is_some_and(|snapshot| {
                        listing.server_generation == Some(snapshot.generation)
                            && self
                                .object_stores
                                .iter()
                                .all(|path| snapshot.policy.in_area(path))
                    })
            })
            .unwrap_or(listing)
    }

    pub(super) fn shares_checked_objects(&self, checked: &Self) -> bool {
        self.common_dir == checked.common_dir
            && self.objects == checked.objects
            && self.object_stores == checked.object_stores
    }

    /// Hints for locating witnesses after the reach limit has been filled.
    /// The caller still verifies any checkout it finds through a hint.
    pub(super) fn linked_roots(&self, policy: &Policy, limit: usize) -> Vec<PathBuf> {
        let Ok(folder) = directory(policy, &self.common_dir.join("worktrees")) else {
            return Vec::new();
        };
        let Ok(entries) = std::fs::read_dir(folder) else {
            return Vec::new();
        };
        entries
            .take(limit)
            .filter_map(|entry| {
                let admin = entry.ok()?.path();
                let record = optional_metadata(policy, &admin.join("gitdir")).ok()??;
                let marker = admin.join(disk_path(trim_line_end(&record)).ok()?);
                let root = marker.parent()?;
                place(policy, root).ok()
            })
            .collect()
    }

    #[cfg(test)]
    pub(super) fn for_test(root: &Path) -> Self {
        let git_dir = root.join(".git");
        Self {
            root: root.to_owned(),
            common_dir: git_dir.clone(),
            objects: git_dir.join("objects"),
            git_dir,
            external: None,
            common_record: None,
            object_stores: BTreeSet::new(),
        }
    }

    pub(super) fn discover(cwd: &Path, policy: &Policy) -> Result<Self, DiscoveryError> {
        for root in cwd.ancestors() {
            let marker = root.join(".git");
            match marker.symlink_metadata() {
                Ok(_) => {
                    let repo = Self::resolve(root, policy).map_err(|e| e.after_lookup(&marker))?;
                    let inside_metadata = |path: &Path| {
                        [&repo.git_dir, &repo.common_dir].into_iter().any(|dir| {
                            let inside_nested_checkout = |checkout: &Path| {
                                checkout != dir
                                    && checkout.starts_with(dir)
                                    && path.starts_with(checkout)
                            };
                            path.starts_with(dir)
                                && !inside_nested_checkout(root)
                                && !root
                                    .canonicalize()
                                    .is_ok_and(|root| inside_nested_checkout(&root))
                        })
                    };
                    return if inside_metadata(cwd)
                        || cwd.canonicalize().is_ok_and(|path| inside_metadata(&path))
                    {
                        Err(DiscoveryError::Missing)
                    } else {
                        Ok(repo)
                    };
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return Err(DiscoveryError::Invalid),
            }
        }
        Err(DiscoveryError::Missing)
    }

    /// The checkout whose root is `root`, judged as discovery judges one.
    pub(super) fn at(root: &Path, policy: &Policy) -> Result<Self, DiscoveryError> {
        Self::resolve(root, policy)
    }

    pub(super) fn recheck(&self, policy: &Policy) -> io::Result<()> {
        match Self::resolve(&self.root, policy) {
            Ok(current) if current == *self => Ok(()),
            Err(DiscoveryError::Changing) => Err(io::ErrorKind::WouldBlock.into()),
            Err(DiscoveryError::Invalid) => Err(io::ErrorKind::InvalidData.into()),
            _ => Err(io::ErrorKind::PermissionDenied.into()),
        }
    }

    pub(super) fn check_git_layout(&self, policy: &Policy, output: &[u8]) -> io::Result<()> {
        let mismatch = || io::Error::from(io::ErrorKind::PermissionDenied);
        let records = output.strip_suffix(b"\n").ok_or_else(mismatch)?;
        let mut records = records.split(|&byte| byte == b'\n');
        for expected in [&self.common_dir, &self.objects] {
            let record = records.next().ok_or_else(mismatch)?;
            #[cfg(windows)]
            let record = record.strip_suffix(b"\r").unwrap_or(record);
            let path = disk_path(record).map_err(|_| mismatch())?;
            if !path.is_absolute() || directory(policy, &path).map_err(|_| mismatch())? != *expected
            {
                return Err(mismatch());
            }
        }
        if records.next().is_some() {
            return Err(mismatch());
        }
        Ok(())
    }

    fn resolve(root: &Path, policy: &Policy) -> Result<Self, DiscoveryError> {
        if policy.is_home(root) || git_job::drive_root(root).unwrap_or(true) {
            return Err(DiscoveryError::Refused);
        }
        Self::resolve_storage(root, policy)
    }

    pub(super) fn resolve_storage(root: &Path, policy: &Policy) -> Result<Self, DiscoveryError> {
        let marker_path = root.join(".git");
        let marker = policy.judge_place(&marker_path).map_err(place_error)?;
        let metadata = marker
            .symlink_metadata()
            .map_err(DiscoveryError::observed)?;
        let git_dir = if metadata.is_dir() {
            marker
        } else {
            let text = read_metadata(&marker)?;
            let target = trim_line_end(&text)
                .strip_prefix(b"gitdir: ")
                .ok_or(DiscoveryError::Invalid)?;
            directory(policy, &root.join(disk_path(target)?))?
        };
        match git_dir.join("HEAD").symlink_metadata() {
            Ok(metadata) if metadata.is_file() || metadata.is_symlink() => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(DiscoveryError::Missing)
            }
            _ => return Err(DiscoveryError::Invalid),
        }
        // Git skips discovery's ownership check when given an explicit Git directory.
        if !git_job::owns_paths(&[root, &marker_path, &git_dir])
            .map_err(DiscoveryError::observed)?
        {
            return Err(DiscoveryError::Invalid);
        }
        let common_record = optional_metadata(policy, &git_dir.join("commondir"))?;
        let common_dir = match common_record.as_deref() {
            None => git_dir.clone(),
            Some(value) => directory(policy, &git_dir.join(disk_path(value.trim_ascii())?))?,
        };
        let objects = directory(policy, &common_dir.join("objects"))?;
        let mut object_stores = BTreeSet::new();
        let mut remaining = vec![objects.clone()];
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
                match policy.judge_place(&store.join(path)) {
                    Ok(path)
                        if path
                            .symlink_metadata()
                            .map_err(DiscoveryError::observed)?
                            .is_dir() =>
                    {
                        remaining.push(path);
                    }
                    Err(Refusal::Gone) => {}
                    Err(Refusal::Refused) => return Err(DiscoveryError::Refused),
                    Ok(_) => return Err(DiscoveryError::Invalid),
                }
            }
        }
        let external = if !admission::layout_in_area(policy, root, &git_dir, &common_dir) {
            let config = super::git_lane::external_config(root, &git_dir, &common_dir)
                .map_err(DiscoveryError::config_error)?;
            admission::check_layout(root, &git_dir, &common_dir, policy, &config).map_err(
                |why| match why {
                    Why::Changing => DiscoveryError::changing(),
                    _ => DiscoveryError::Refused,
                },
            )?;
            Some(config)
        } else {
            None
        };
        Ok(Self {
            external,
            root: root.to_path_buf(),
            git_dir,
            common_dir,
            objects,
            common_record,
            object_stores,
        })
    }
}

fn place(policy: &Policy, spelling: &Path) -> Result<PathBuf, DiscoveryError> {
    policy.judge_git_place(spelling).map_err(place_error)
}

fn place_error(refusal: Refusal) -> DiscoveryError {
    match refusal {
        Refusal::Refused => DiscoveryError::Refused,
        Refusal::Gone => DiscoveryError::Invalid,
    }
}

fn directory(policy: &Policy, spelling: &Path) -> Result<PathBuf, DiscoveryError> {
    let resolved = place(policy, spelling)?;
    match resolved.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => Ok(resolved),
        Err(error) => Err(DiscoveryError::observed(error)),
        _ => Err(DiscoveryError::Invalid),
    }
}

fn optional_metadata(policy: &Policy, spelling: &Path) -> Result<Option<Vec<u8>>, DiscoveryError> {
    match spelling.symlink_metadata() {
        Ok(_) => {
            let path = place(policy, spelling).map_err(|e| e.after_lookup(spelling))?;
            read_metadata(&path).map(Some)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(DiscoveryError::Invalid),
    }
}

pub(super) fn read_metadata(path: &Path) -> Result<Vec<u8>, DiscoveryError> {
    read_record(path, true)
}

fn read_record(path: &Path, observed: bool) -> Result<Vec<u8>, DiscoveryError> {
    let expected = named_file::inspect(path).map_err(|error| {
        if observed {
            DiscoveryError::observed(error)
        } else {
            DiscoveryError::Invalid
        }
    })?;
    let changed = |_| match named_file::record_facts(path) {
        Ok(now) if now != expected => DiscoveryError::changing(),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::InvalidInput
                    | io::ErrorKind::NotADirectory
            ) =>
        {
            DiscoveryError::changing()
        }
        _ => DiscoveryError::Invalid,
    };
    let file = named_file::open_read(path).map_err(changed)?;
    if named_file::descriptor_facts(&file).map_err(|_| DiscoveryError::Invalid)? != expected {
        return Err(DiscoveryError::changing());
    }
    let mut bytes = Vec::new();
    (&file)
        .take(METADATA_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(changed)?;
    if named_file::descriptor_facts(&file).map_err(|_| DiscoveryError::Invalid)? != expected
        || named_file::inspect(path).map_err(changed)? != expected
    {
        return Err(DiscoveryError::changing());
    }
    if bytes.len() as u64 > METADATA_LIMIT {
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

pub(super) fn disk_path(bytes: &[u8]) -> Result<PathBuf, DiscoveryError> {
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
