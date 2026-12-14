use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, Metadata};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Instant, SystemTime};

use crate::api::schema::{ChangeCheckout, ChangeKind, ChangeOpenResult};
use crate::platform::{git_job, named_file};
use crate::workspace::GitWorktreeInfo;

use super::super::{policy::Policy, Listing, PaneFiles};
use super::git_lane::{path_from_git, Command, Git};

mod patch;

pub(super) const FILE_LIMIT: usize = 500;
const REGULAR: &str = "100644";
const EXECUTABLE: &str = "100755";
const LINK: &str = "120000";
const SUBMODULE: &str = "160000";
const CONTENT_LIMIT: u64 = 128 * 1024 * 1024;

type Paths<T> = BTreeMap<PathBuf, T>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Query {
    List { count_only: bool },
    Open(PathBuf),
}

impl Query {
    pub(super) fn same_kind(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }
}

pub(super) struct Work {
    pub(super) repo: GitWorktreeInfo,
    pub(super) query: Query,
    pub(super) listing: Arc<Listing>,
    pub(super) checkout_id: String,
    pub(super) owner: Weak<PaneFiles>,
}

pub(super) enum Answer {
    Listed(Arc<Report>, bool),
    Opened(Box<ChangeOpenResult>),
    GitFailed(u64),
    Refused,
    Gone,
    Superseded,
}

#[derive(Clone)]
pub(super) struct Report {
    pub(super) checkout: ChangeCheckout,
    pub(super) rows: Vec<Row>,
    pub(super) total: usize,
    pub(super) hidden: usize,
    pub(super) took_ms: u64,
    pub(super) finished: Instant,
    pub(super) count_only: bool,
}

#[derive(Clone)]
pub(super) struct Row {
    pub(super) path: PathBuf,
    pub(super) from: Option<PathBuf>,
    pub(super) kind: ChangeKind,
    pub(super) counts: Option<(u64, u64)>,
    pub(super) binary: bool,
    pub(super) untracked: bool,
    pub(super) uncommitted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Object {
    mode: String,
    oid: String,
}

#[derive(Clone)]
struct Indexed {
    object: Object,
    stat: [u32; 6],
    stage: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Stamp {
    index_stat: [u32; 6],
    modified: Option<SystemTime>,
    size: u64,
    shape: u8,
}

impl Stamp {
    fn new(metadata: &Metadata) -> Self {
        Self {
            index_stat: git_job::index_stat(metadata),
            modified: metadata.modified().ok(),
            size: metadata.len(),
            shape: if metadata.is_symlink() {
                1
            } else if metadata.is_dir() {
                2
            } else if metadata.is_file() {
                3 + u8::from(git_job::executable(metadata))
            } else {
                0
            },
        }
    }

    pub(super) fn at(path: &Path) -> Option<Self> {
        Some(Self::new(&path.symlink_metadata().ok()?))
    }

    fn mode(&self) -> Option<&'static str> {
        match self.shape {
            1 => Some(LINK),
            2 => Some(SUBMODULE),
            3 => Some(REGULAR),
            4 => Some(EXECUTABLE),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) struct Cache {
    index: Option<(Option<Stamp>, Paths<Indexed>)>,
    tree: HashMap<String, Arc<Paths<Object>>>,
    report: Option<CachedReport>,
    patch: Option<CachedPatch>,
}

struct CachedReport {
    fingerprint: Arc<Fingerprint>,
    listing: Arc<Listing>,
    report: Arc<Report>,
}

struct CachedPatch {
    fingerprint: Arc<Fingerprint>,
    listing: Arc<Listing>,
    path: PathBuf,
    result: ChangeOpenResult,
}

#[derive(PartialEq, Eq)]
struct Fingerprint {
    head: Option<String>,
    branch: Option<String>,
    default: Option<(String, String)>,
    base: Option<String>,
    index: Option<Stamp>,
    files: Paths<Option<Stamp>>,
    untracked: BTreeSet<PathBuf>,
    submodules: Paths<Option<String>>,
    attributes: Option<Stamp>,
}

struct Snapshot {
    fingerprint: Arc<Fingerprint>,
    index: Paths<Indexed>,
    head: Arc<Paths<Object>>,
    base: Arc<Paths<Object>>,
}

struct Change {
    path: PathBuf,
    from: Option<PathBuf>,
    old: Option<Object>,
    new: Option<Side>,
    kind: ChangeKind,
    untracked: bool,
    uncommitted: bool,
}

struct Side {
    mode: String,
    source: Source,
}

enum Source {
    Object(String),
    Worktree(Stamp),
}

impl Work {
    pub(super) fn covers(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.listing, &other.listing)
            && (self.query == other.query
                || matches!(
                    (&self.query, &other.query),
                    (
                        Query::List { count_only: false },
                        Query::List { count_only: true }
                    )
                ))
    }

    pub(super) fn run(
        &self,
        git: &Git<'_>,
        cache: &mut Cache,
        partial: impl Fn(Arc<Report>),
    ) -> Answer {
        let start = Instant::now();
        match self.run_checked(git, cache, start, partial) {
            Ok(answer) => answer,
            Err(_) => Answer::GitFailed(ms(start.elapsed())),
        }
    }

    fn run_checked(
        &self,
        git: &Git<'_>,
        cache: &mut Cache,
        start: Instant,
        partial: impl Fn(Arc<Report>),
    ) -> io::Result<Answer> {
        let root = &self.repo.repo_root;
        let Some(policy) = self.listing.policy.get() else {
            return Ok(Answer::Refused);
        };
        let policy = &policy.policy;
        if let Query::Open(path) = &self.query {
            if !policy.allows_spelling(&root.join(path)) {
                return Ok(Answer::Refused);
            }
        }
        let snapshot = Snapshot::read(&self.repo, git, cache)?;
        match &self.query {
            Query::List { count_only } => {
                if let Some(cached) = &cache.report {
                    if cached.fingerprint == snapshot.fingerprint
                        && Arc::ptr_eq(&cached.listing, &self.listing)
                        && (*count_only || !cached.report.count_only)
                        && cached.report.rows.iter().all(|row| {
                            judge_names(
                                policy,
                                root,
                                &row.path,
                                row.from.as_deref(),
                                row.kind == ChangeKind::Submodule,
                            )
                            .is_ok()
                        })
                    {
                        return Ok(Answer::Listed(cached.report.clone(), true));
                    }
                }
                let (mut report, changes) = self.describe(git, policy, &snapshot, *count_only)?;
                if !changes.is_empty() {
                    report.took_ms = ms(start.elapsed());
                    partial(Arc::new(report.clone()));
                    let attributes = attributes(
                        git,
                        root,
                        changes.iter().map(|change| change.path.as_path()),
                    )?;
                    for (row, change) in report.rows.iter_mut().zip(changes) {
                        git.check()?;
                        let attribute = attributes.get(&row.path).copied().unwrap_or_default();
                        (row.binary, row.counts) =
                            patch::counts(git, root, policy, &change, attribute)?;
                    }
                }
                report.took_ms = ms(start.elapsed());
                report.finished = Instant::now();
                let report = Arc::new(report);
                cache.report = Some(CachedReport {
                    fingerprint: snapshot.fingerprint,
                    listing: self.listing.clone(),
                    report: report.clone(),
                });
                Ok(Answer::Listed(report, false))
            }
            Query::Open(path) => {
                let renames = snapshot.renames(git, root)?;
                let from = renames.get(path).map(PathBuf::as_path);
                let submodule = snapshot.is_submodule(path);
                if judge_names(policy, root, path, from, submodule).is_err() {
                    return Ok(Answer::Refused);
                }
                if let Some(cached) = &cache.patch {
                    if cached.path == *path
                        && cached.fingerprint == snapshot.fingerprint
                        && Arc::ptr_eq(&cached.listing, &self.listing)
                    {
                        return Ok(Answer::Opened(Box::new(cached.result.clone())));
                    }
                }
                let Some(change) = snapshot.change(git, root, path, from, Some(policy), true)?
                else {
                    return Ok(Answer::Gone);
                };
                let attributes = attributes(git, root, std::iter::once(path.as_path()))?;
                let attribute = attributes.get(path).copied().unwrap_or_default();
                let result = patch::open(git, root, policy, &change, attribute);
                if judge_names(policy, root, path, from, submodule).is_err() {
                    return Ok(Answer::Refused);
                }
                let result = result?;
                cache.patch = Some(CachedPatch {
                    fingerprint: snapshot.fingerprint,
                    listing: self.listing.clone(),
                    path: path.clone(),
                    result: result.clone(),
                });
                Ok(Answer::Opened(Box::new(result)))
            }
        }
    }

    fn describe(
        &self,
        git: &Git<'_>,
        policy: &Policy,
        snapshot: &Snapshot,
        count_only: bool,
    ) -> io::Result<(Report, Vec<Change>)> {
        let root = &self.repo.repo_root;
        let fingerprint = &snapshot.fingerprint;
        let default_branch = fingerprint.default.as_ref().map(|(name, _)| name.clone());
        let checkout = ChangeCheckout {
            id: self.checkout_id.clone(),
            name: root
                .file_name()
                .unwrap_or(root.as_os_str())
                .to_string_lossy()
                .into_owned(),
            branch: fingerprint.branch.clone(),
            on_default: default_branch.is_some() && default_branch == fingerprint.branch,
            default_branch,
        };
        let mut report = Report {
            checkout,
            rows: Vec::new(),
            total: 0,
            hidden: 0,
            took_ms: 0,
            finished: Instant::now(),
            count_only,
        };
        let renames = snapshot.renames(git, root)?;
        let sources: BTreeSet<_> = renames.values().collect();
        let mut paths: Vec<_> = fingerprint.files.keys().collect();
        paths.sort_unstable_by_key(|path| path.as_os_str());
        let mut changes = Vec::new();
        for path in paths {
            git.check()?;
            if sources.contains(path)
                || !snapshot.might_change(path, renames.get(path).map(PathBuf::as_path))
            {
                continue;
            }
            let from = renames.get(path).map(PathBuf::as_path);
            let allowed =
                judge_names(policy, root, path, from, snapshot.is_submodule(path)).is_ok();
            let Some(change) =
                snapshot.change(git, root, path, from, allowed.then_some(policy), false)?
            else {
                continue;
            };
            if !allowed {
                report.hidden += 1;
                continue;
            }
            report.total += 1;
            if !count_only && report.rows.len() < FILE_LIMIT {
                report.rows.push(Row {
                    path: change.path.clone(),
                    from: change.from.clone(),
                    kind: change.kind,
                    counts: None,
                    binary: false,
                    untracked: change.untracked,
                    uncommitted: change.uncommitted,
                });
                changes.push(change);
            }
        }
        Ok((report, changes))
    }
}

impl Snapshot {
    fn is_submodule(&self, path: &Path) -> bool {
        self.base
            .get(path)
            .is_some_and(|entry| entry.mode == SUBMODULE)
            || self
                .index
                .get(path)
                .is_some_and(|entry| entry.object.mode == SUBMODULE)
    }

    fn read(repo: &GitWorktreeInfo, git: &Git<'_>, cache: &mut Cache) -> io::Result<Self> {
        let root = &repo.repo_root;
        if cache.index.is_none() && required(git, root, Command::Verify, &[])? != b"true\n" {
            return Err(invalid());
        }
        let head = git
            .output(root, Command::Head, &[], None)?
            .map(oid)
            .transpose()?;
        let head_text = fs::read_to_string(repo.git_dir.join("HEAD"))?;
        let branch = head_text
            .trim()
            .strip_prefix("ref: refs/heads/")
            .map(str::to_owned);
        let refs = required(git, root, Command::Refs, &[])?;
        let origin = git.output(root, Command::OriginHead, &[], None)?;
        let configured = git
            .output(root, Command::Default, &[], None)?
            .map(|bytes| trim_text(&bytes).to_owned());
        let default = default_branch(
            &refs,
            configured.as_deref(),
            origin
                .as_deref()
                .and_then(|bytes| trim_text(bytes).strip_prefix("refs/remotes/origin/")),
        );
        let base = match (&head, &default) {
            (Some(head), Some((name, target)))
                if branch.as_deref() != Some(name) && head != target =>
            {
                git.output(root, Command::MergeBase, &[head, target], None)?
                    .map(oid)
                    .transpose()?
            }
            _ => head.clone(),
        };
        let index_stamp = Stamp::at(&repo.git_dir.join("index"));
        let index = if let Some((stamp, index)) = &cache.index {
            if *stamp == index_stamp {
                Some(index.clone())
            } else {
                None
            }
        } else {
            None
        };
        let index = match index {
            Some(index) => index,
            None => {
                let index = parse_index(&required(git, root, Command::Index, &[])?)?;
                cache.index = Some((index_stamp.clone(), index.clone()));
                index
            }
        };
        let head_tree = tree(git, root, cache, head.as_deref())?;
        let base_tree = tree(git, root, cache, base.as_deref())?;
        let mut untracked = BTreeSet::new();
        for bytes in required(git, root, Command::Untracked, &[])?
            .split(|&b| b == 0)
            .filter(|bytes| !bytes.is_empty())
        {
            // Git spells untracked nested repositories with a trailing slash.
            let path =
                path_from_git(bytes.strip_suffix(b"/").unwrap_or(bytes)).ok_or_else(invalid)?;
            untracked.insert(path);
        }
        let mut files = Paths::new();
        let mut submodules = Paths::new();
        for path in index
            .keys()
            .chain(untracked.iter())
            .chain(base_tree.keys())
            .chain(head_tree.keys())
        {
            if files.contains_key(path) {
                continue;
            }
            git.check()?;
            let absolute = root.join(path);
            let stamp = Stamp::at(&absolute);
            if index
                .get(path)
                .is_some_and(|entry| entry.object.mode == SUBMODULE)
                && stamp.as_ref().and_then(Stamp::mode) == Some(SUBMODULE)
            {
                let tip = if absolute.join(".git").exists() {
                    git.output(&absolute, Command::Head, &[], None)?
                        .map(oid)
                        .transpose()?
                } else {
                    None
                };
                submodules.insert(path.clone(), tip);
            }
            files.insert(path.clone(), stamp);
        }
        let attributes = Stamp::at(&repo.git_common_dir.join("info/attributes"));
        let fingerprint = Arc::new(Fingerprint {
            head,
            branch,
            default,
            base,
            index: index_stamp,
            files,
            untracked,
            submodules,
            attributes,
        });
        Ok(Self {
            fingerprint,
            index,
            head: head_tree,
            base: base_tree,
        })
    }

    fn object_side(&self, path: &Path) -> Option<Side> {
        let stamp = self.fingerprint.files.get(path)?.as_ref()?;
        let mode = stamp.mode()?;
        let indexed = self.index.get(path);
        let object = if mode == SUBMODULE {
            self.fingerprint
                .submodules
                .get(path)?
                .as_ref()
                .cloned()
                .or_else(|| indexed.map(|entry| entry.object.oid.clone()))
        } else {
            indexed
                .filter(|entry| {
                    entry.stat == stamp.index_stat
                        && entry.object.mode == mode
                        && entry.stat != [0; 6]
                })
                .map(|entry| entry.object.oid.clone())
        };
        Some(Side {
            mode: mode.to_owned(),
            source: object.map_or_else(|| Source::Worktree(stamp.clone()), Source::Object),
        })
    }

    fn might_change(&self, path: &Path, from: Option<&Path>) -> bool {
        let staged = self.index.get(path).map(|entry| &entry.object);
        let old = self.base.get(from.unwrap_or(path));
        let head = self.head.get(path);
        let current = self.object_side(path);
        from.is_some()
            || staged != head
            || !same_side(current.as_ref(), old)
            || !same_side(current.as_ref(), head)
    }

    fn renames(&self, git: &Git<'_>, root: &Path) -> io::Result<Paths<PathBuf>> {
        let mut renames = Paths::new();
        let Some(base) = &self.fingerprint.base else {
            return Ok(renames);
        };
        if !self.index.keys().any(|path| !self.base.contains_key(path))
            || !self.base.keys().any(|path| !self.index.contains_key(path))
        {
            return Ok(renames);
        }
        // Rename detection operates on objects in the base and index. Git
        // never opens working files or consults their conversion filters here.
        let output = required(git, root, Command::Renames, &[base, "--"])?;
        let mut records = output.split(|&byte| byte == 0);
        while let Some(status) = records.next().filter(|status| !status.is_empty()) {
            let path = records.next().and_then(path_from_git).ok_or_else(invalid)?;
            if status.starts_with(b"R") {
                let to = records.next().and_then(path_from_git).ok_or_else(invalid)?;
                if self.object_side(&path).is_none() && self.object_side(&to).is_some() {
                    renames.insert(to, path);
                }
            }
        }
        Ok(renames)
    }

    fn change(
        &self,
        git: &Git<'_>,
        root: &Path,
        path: &Path,
        from: Option<&Path>,
        policy: Option<&Policy>,
        read_working: bool,
    ) -> io::Result<Option<Change>> {
        let old = self.base.get(from.unwrap_or(path)).cloned();
        let head = self.head.get(path);
        let staged = self.index.get(path);
        let mut current = self.object_side(path);
        if read_working {
            if let (Some(side), Some(Some(stamp))) =
                (&mut current, self.fingerprint.files.get(path))
            {
                if side.mode != SUBMODULE {
                    side.source = Source::Worktree(stamp.clone());
                }
            }
        }
        let staged_changed = staged.map(|entry| &entry.object) != head
            || staged.is_some_and(|entry| entry.stage != 0);
        let untracked = self.fingerprint.untracked.contains(path);
        if let Some(policy) = policy {
            if let Some(
                side @ Side {
                    source: Source::Worktree(_),
                    ..
                },
            ) = &mut current
            {
                if let Some(reference) = staged.map(|entry| &entry.object).or(head).or(old.as_ref())
                {
                    if side.mode == reference.mode {
                        let bytes = side.bytes(git, root, path, Some(policy))?;
                        let hash = blob_hash(git, root, &bytes)?;
                        if hash == reference.oid {
                            side.source = Source::Object(hash);
                        }
                    }
                }
            }
        }
        let uncommitted = untracked || staged_changed || !same_side(current.as_ref(), head);
        if from.is_none() && same_side(current.as_ref(), old.as_ref()) {
            if staged_changed && staged.map(|entry| &entry.object) != old.as_ref() {
                current = staged.map(|entry| Side::from_object(&entry.object));
            } else {
                return Ok(None);
            }
        }
        let kind = if old.as_ref().is_some_and(|old| old.mode == SUBMODULE)
            || current.as_ref().is_some_and(|new| new.mode == SUBMODULE)
        {
            ChangeKind::Submodule
        } else if from.is_some() {
            ChangeKind::Renamed
        } else if old.is_none() {
            ChangeKind::New
        } else if current.is_none() {
            ChangeKind::Deleted
        } else {
            ChangeKind::Edited
        };
        Ok(Some(Change {
            path: path.to_path_buf(),
            from: from.map(Path::to_path_buf),
            old,
            new: current,
            kind,
            uncommitted,
            untracked,
        }))
    }
}

impl Side {
    fn from_object(object: &Object) -> Self {
        Self {
            mode: object.mode.clone(),
            source: Source::Object(object.oid.clone()),
        }
    }

    fn bytes(
        &self,
        git: &Git<'_>,
        root: &Path,
        path: &Path,
        policy: Option<&Policy>,
    ) -> io::Result<Vec<u8>> {
        match &self.source {
            Source::Object(oid) => required(git, root, Command::Blob, &[oid]),
            Source::Worktree(stamp) => {
                git.check()?;
                let absolute = root.join(path);
                let facts = policy
                    .map(|policy| judge(policy, &absolute, false))
                    .transpose()?
                    .flatten();
                if Stamp::at(&absolute).as_ref() != Some(stamp) {
                    return Err(invalid());
                }
                if self.mode == LINK {
                    let bytes = named_file::read_link(&absolute)?;
                    if Stamp::at(&absolute).as_ref() != Some(stamp) {
                        return Err(invalid());
                    }
                    return Ok(bytes);
                }
                let file = named_file::open_read(&absolute)?;
                let before = named_file::descriptor_facts(&file)?;
                if facts.is_some_and(|facts| facts != before)
                    || Stamp::new(&file.metadata()?) != *stamp
                {
                    return Err(invalid());
                }
                let mut bytes = Vec::new();
                (&file).take(CONTENT_LIMIT + 1).read_to_end(&mut bytes)?;
                if bytes.len() as u64 > CONTENT_LIMIT
                    || named_file::descriptor_facts(&file)? != before
                    || Stamp::at(&absolute).as_ref() != Some(stamp)
                {
                    return Err(invalid());
                }
                Ok(bytes)
            }
        }
    }
}

fn same_side(side: Option<&Side>, object: Option<&Object>) -> bool {
    match (side, object) {
        (None, None) => true,
        (
            Some(Side {
                mode,
                source: Source::Object(oid),
            }),
            Some(object),
        ) => *mode == object.mode && *oid == object.oid,
        _ => false,
    }
}

fn judge_names(
    policy: &Policy,
    root: &Path,
    path: &Path,
    from: Option<&Path>,
    submodule: bool,
) -> io::Result<()> {
    judge(policy, &root.join(path), submodule)?;
    if let Some(from) = from {
        judge(policy, &root.join(from), submodule)?;
    }
    Ok(())
}

fn judge(policy: &Policy, path: &Path, submodule: bool) -> io::Result<Option<named_file::Facts>> {
    let refused = || io::Error::from(io::ErrorKind::PermissionDenied);
    if !policy.allows_spelling(path) || !policy.allows_canonical(path) {
        return Err(refused());
    }
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_symlink() || (submodule && metadata.is_dir()) => {
            if path
                .parent()
                .and_then(|parent| {
                    parent
                        .canonicalize()
                        .ok()
                        .filter(|canonical| canonical == parent)
                })
                .is_none()
            {
                return Err(refused());
            }
            Ok(None)
        }
        Ok(_) => {
            let judged = policy.judge_open(path).map_err(|_| refused())?;
            if judged.canonical != path {
                return Err(refused());
            }
            Ok(Some(judged.facts))
        }
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) && named_file::is_missing_without_links(path) =>
        {
            Ok(None)
        }
        Err(_) => Err(refused()),
    }
}

fn default_branch(
    refs: &[u8],
    configured: Option<&str>,
    origin: Option<&str>,
) -> Option<(String, String)> {
    let mut locals = BTreeMap::new();
    for record in refs.split(|&b| b == b'\n') {
        let mut fields = record.split(|&b| b == 0);
        let name = std::str::from_utf8(fields.next().unwrap_or_default()).ok()?;
        let oid = std::str::from_utf8(fields.next().unwrap_or_default()).ok()?;
        if let Some(short) = name.strip_prefix("refs/heads/") {
            locals.insert(short, oid);
        }
    }
    [configured, origin, Some("main"), Some("master")]
        .into_iter()
        .flatten()
        .find_map(|name| {
            locals
                .get(name)
                .map(|oid| (name.to_owned(), (*oid).to_owned()))
        })
}

fn tree(
    git: &Git<'_>,
    root: &Path,
    cache: &mut Cache,
    id: Option<&str>,
) -> io::Result<Arc<Paths<Object>>> {
    let Some(id) = id else {
        return Ok(Arc::default());
    };
    if let Some(tree) = cache.tree.get(id) {
        return Ok(tree.clone());
    }
    if cache.tree.len() >= 4 {
        cache.tree.clear();
    }
    let mut result = Paths::new();
    for line in required(git, root, Command::Tree, &[id])?
        .split(|&b| b == 0)
        .filter(|line| !line.is_empty())
    {
        let tab = line
            .iter()
            .position(|&byte| byte == b'\t')
            .ok_or_else(invalid)?;
        let mut fields = trim_text(&line[..tab]).split(' ');
        let mode = fields.next().ok_or_else(invalid)?.to_owned();
        let oid = fields.nth(1).ok_or_else(invalid)?.to_owned();
        let path = path_from_git(&line[tab + 1..]).ok_or_else(invalid)?;
        result.insert(path, Object { mode, oid });
    }
    let result = Arc::new(result);
    cache.tree.insert(id.to_owned(), result.clone());
    Ok(result)
}

fn parse_index(mut bytes: &[u8]) -> io::Result<Paths<Indexed>> {
    let mut index = Paths::<Indexed>::new();
    while !bytes.is_empty() {
        let nul = bytes
            .iter()
            .position(|&byte| byte == 0)
            .ok_or_else(invalid)?;
        let tab = bytes[..nul]
            .iter()
            .position(|&byte| byte == b'\t')
            .ok_or_else(invalid)?;
        let mut fields = trim_text(&bytes[..tab]).split(' ');
        let mode = fields.next().ok_or_else(invalid)?.to_owned();
        let oid = fields.next().ok_or_else(invalid)?.to_owned();
        let stage = fields
            .next()
            .and_then(|field| field.parse().ok())
            .ok_or_else(invalid)?;
        let path = path_from_git(&bytes[tab + 1..nul]).ok_or_else(invalid)?;
        bytes = &bytes[nul + 1..];
        let mut stat = [0; 6];
        for line in 0..5 {
            let end = bytes
                .iter()
                .position(|&byte| byte == b'\n')
                .ok_or_else(invalid)?;
            let value = trim_text(&bytes[..end]);
            bytes = &bytes[end + 1..];
            let numbers: Vec<u32> = value
                .split(|character: char| !character.is_ascii_digit())
                .filter_map(|number| number.parse().ok())
                .collect();
            match (line, numbers.as_slice()) {
                (0, [seconds, nanos]) => stat[..2].copy_from_slice(&[*seconds, *nanos]),
                (1, [seconds, nanos]) => stat[2..4].copy_from_slice(&[*seconds, *nanos]),
                (2, [_, inode]) => stat[4] = *inode,
                (4, [size, ..]) => stat[5] = *size,
                _ => {}
            }
        }
        if !index.contains_key(&path) || stage == 2 {
            index.insert(
                path,
                Indexed {
                    object: Object { mode, oid },
                    stat,
                    stage,
                },
            );
        }
    }
    Ok(index)
}

fn blob_hash(git: &Git<'_>, root: &Path, bytes: &[u8]) -> io::Result<String> {
    oid(git
        .output(root, Command::Hash, &[], Some(bytes))?
        .ok_or_else(invalid)?)
}

#[derive(Clone, Copy, Default)]
enum DiffAttribute {
    #[default]
    Auto,
    Text,
    Binary,
}

fn attributes<'a>(
    git: &Git<'_>,
    root: &Path,
    paths: impl Iterator<Item = &'a Path>,
) -> io::Result<Paths<DiffAttribute>> {
    let mut input = Vec::new();
    for path in paths {
        input.extend_from_slice(path.as_os_str().as_encoded_bytes());
        input.push(0);
    }
    let output = git
        .output(root, Command::Attribute, &[], Some(&input))?
        .ok_or_else(invalid)?;
    let mut fields = output.split(|&byte| byte == 0);
    let mut result = Paths::new();
    while let Some(path) = fields.next().filter(|path| !path.is_empty()) {
        let path = path_from_git(path).ok_or_else(invalid)?;
        let attribute = match fields.nth(1).ok_or_else(invalid)? {
            b"set" => DiffAttribute::Text,
            b"unset" => DiffAttribute::Binary,
            _ => DiffAttribute::Auto,
        };
        result.insert(path, attribute);
    }
    Ok(result)
}

fn required(git: &Git<'_>, root: &Path, operation: Command, args: &[&str]) -> io::Result<Vec<u8>> {
    git.output(root, operation, args, None)?.ok_or_else(invalid)
}

fn oid(bytes: Vec<u8>) -> io::Result<String> {
    let oid = trim_text(&bytes);
    if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    Ok(oid.to_owned())
}

fn trim_text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap_or_default().trim()
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

pub(super) fn ms(duration: std::time::Duration) -> u64 {
    duration.as_millis().try_into().unwrap_or(u64::MAX)
}
